//! Token resolution and the octocrab client shared by `gk auth login`, `gk pr`,
//! `gk cherry-pick --pr`, and `gk status`.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{ContextCompat, Report, Result, WrapErr, bail};
use http::{StatusCode, Uri};
use octocrab::{Error as OctocrabError, Octocrab};
use serde_json::{Value, json};

use crate::color;

/// gitkeeper's GitHub App client ID. Public information, so it is baked in
/// like gh's; the app is registered at <https://github.com/settings/apps/new>
/// with device flow and user authorization during installation enabled.
const CLIENT_ID: &str = "Iv23liuC5VkUEWCkROVT";

/// The host logins are stored for.
const HOST: &str = "github.com";

/// A GitHub repository: its owner and name, without the `.git` suffix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub owner: String,
    pub name: String,
}

/// The GitHub repository a remote URL points at. Understands the `https://`
/// and scp-like (`git@host:path`) forms; only `github.com` remotes are
/// supported.
pub fn parse_remote(url: &str) -> Result<Repo> {
    let (host, path) = match url.split_once("://") {
        Some((_, rest)) => {
            let rest = rest.split_once('@').map_or(rest, |(_, rest)| rest);
            rest.split_once('/')
                .with_context(|| format!("cannot read a GitHub repository from {url}"))?
        }
        None => url
            .split_once('@')
            .map_or(url, |(_, rest)| rest)
            .split_once(':')
            .with_context(|| format!("cannot read a GitHub repository from {url}"))?,
    };
    if host != HOST {
        bail!("only {HOST} remotes are supported, not {host}");
    }
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.rsplitn(2, '/');
    match (parts.next(), parts.next()) {
        (Some(name), Some(owner)) if !name.is_empty() && !owner.is_empty() => Ok(Repo {
            owner: owner.to_owned(),
            name: name.to_owned(),
        }),
        _ => bail!("cannot read a GitHub repository from {url}"),
    }
}

/// Run the device-flow login: show a one-time code for the user to enter at
/// GitHub, poll until they authorize, and store the resulting token.
pub fn login() -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(login_async())
}

async fn login_async() -> Result<()> {
    if CLIENT_ID.is_empty() {
        bail!(
            "gitkeeper has no GitHub App client ID; set CLIENT_ID in src/github.rs to the \
             client ID of an app with device flow enabled"
        );
    }
    // The device-flow endpoints live on github.com itself, not api.github.com,
    // and only answer with JSON when asked for it.
    let crab = Octocrab::builder()
        .base_uri("https://github.com")?
        .add_header(http::header::ACCEPT, "application/json".to_owned())
        .build()?;

    let codes = post_json(
        &crab,
        "/login/device/code",
        &json!({ "client_id": CLIENT_ID, "scope": "offline_access" }),
    )
    .await?;
    let device_code = codes["device_code"]
        .as_str()
        .context("GitHub returned no device code")?;
    let user_code = codes["user_code"]
        .as_str()
        .context("GitHub returned no user code")?;
    let verification_uri = codes["verification_uri"]
        .as_str()
        .context("GitHub returned no verification URL")?;
    let mut interval = Duration::from_secs(codes["interval"].as_u64().unwrap_or(5).max(1));
    let deadline =
        Instant::now() + Duration::from_secs(codes["expires_in"].as_u64().unwrap_or(900));

    println!("Open {verification_uri} and enter your one-time code: {user_code}");
    open_browser(verification_uri);

    loop {
        tokio::time::sleep(interval).await;
        let value = post_json(
            &crab,
            "/login/oauth/access_token",
            &json!({
                "client_id": CLIENT_ID,
                "device_code": device_code,
                "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
            }),
        )
        .await?;
        match value["error"].as_str() {
            None => {
                let token = value["access_token"]
                    .as_str()
                    .context("GitHub returned no access token")?;
                let user = username(token).await?;
                save_token(&hosts_path()?, hosts_entry(&user, &value))?;
                println!("{} Logged in as {user}", color::green("✓"));
                return Ok(());
            }
            Some("authorization_pending") => {}
            Some("slow_down") => interval += Duration::from_secs(5),
            Some("expired_token") => bail!("the one-time code expired; run `gk auth login` again"),
            Some("access_denied") => bail!("login declined on GitHub"),
            Some(other) => bail!("GitHub rejected the login: {other}"),
        }
        if Instant::now() >= deadline {
            bail!("the one-time code expired; run `gk auth login` again");
        }
    }
}

/// POST `body` as JSON to `route` and read the JSON response, failing on a
/// non-success status.
async fn post_json(crab: &Octocrab, route: &str, body: &Value) -> Result<Value> {
    let response = crab._post(route.parse::<Uri>()?, Some(body)).await?;
    if !response.status().is_success() {
        bail!("GitHub returned {}", response.status());
    }
    let text = crab.body_to_string(response).await?;
    Ok(serde_json::from_str(&text)?)
}

/// The GitHub login the token belongs to.
async fn username(token: &str) -> Result<String> {
    let crab = Octocrab::builder()
        .personal_token(token.to_owned())
        .build()?;
    Ok(crab.current().user().await?.login)
}

/// The API client for the stored login, refreshed when its token has expired.
/// `GITHUB_TOKEN` or `GH_TOKEN` is the headless fallback.
pub async fn client() -> Result<Octocrab> {
    let token = resolve_token().await?;
    Ok(Octocrab::builder().personal_token(token).build()?)
}

/// Run `f` against the stored login's client. When the API rejects the token
/// with a 401 — its expiry bookkeeping can be stale — refresh the login and
/// retry once.
pub async fn authorized<F, Fut, T>(f: F) -> Result<T>
where
    F: Fn(Octocrab) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let crab = client().await?;
    match f(crab).await {
        Err(err) if is_unauthorized(&err) => {
            if let Some(entry) = stored_entry()? {
                if let Some(refresh_token) = entry["refresh_token"].as_str() {
                    let token = refresh(refresh_token).await?;
                    return f(Octocrab::builder().personal_token(token).build()?).await;
                }
                return Err(
                    err.wrap_err("the stored GitHub token has expired; run `gk auth login` again")
                );
            }
            Err(err)
        }
        result => result,
    }
}

/// Whether the error is GitHub rejecting the token.
fn is_unauthorized(err: &Report) -> bool {
    let Some(OctocrabError::GitHub { source, .. }) = err.downcast_ref::<OctocrabError>() else {
        return false;
    };
    source.status_code == StatusCode::UNAUTHORIZED
}

async fn resolve_token() -> Result<String> {
    if let Some(entry) = stored_entry()? {
        let expired = entry["expires_at"]
            .as_i64()
            .is_some_and(|expires_at| expires_at <= unix_now());
        if !expired {
            if let Some(token) = entry["token"].as_str() {
                return Ok(token.to_owned());
            }
        } else if let Some(refresh_token) = entry["refresh_token"].as_str() {
            return refresh(refresh_token).await;
        } else {
            bail!("the stored GitHub token has expired; run `gk auth login` again");
        }
    }
    for var in ["GITHUB_TOKEN", "GH_TOKEN"] {
        if let Some(token) = std::env::var(var).ok().filter(|token| !token.is_empty()) {
            return Ok(token);
        }
    }
    bail!("not logged in to GitHub; run `gk auth login` or set GITHUB_TOKEN");
}

/// The stored entry for [`HOST`], if the hosts file has one.
fn stored_entry() -> Result<Option<Value>> {
    let hosts: Value = std::fs::read_to_string(hosts_path()?)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    Ok(hosts.get(HOST).cloned())
}

/// Exchange `refresh_token` for a fresh token pair, store it, and return the
/// new access token.
async fn refresh(refresh_token: &str) -> Result<String> {
    let crab = Octocrab::builder()
        .base_uri("https://github.com")?
        .add_header(http::header::ACCEPT, "application/json".to_owned())
        .build()?;
    let value = post_json(
        &crab,
        "/login/oauth/access_token",
        &json!({
            "client_id": CLIENT_ID,
            "refresh_token": refresh_token,
            "grant_type": "refresh_token",
        }),
    )
    .await
    .context("refreshing the GitHub token failed; run `gk auth login` again")?;
    let token = value["access_token"]
        .as_str()
        .context("GitHub returned no access token")?;
    let user = stored_entry()?
        .and_then(|entry| entry["user"].as_str().map(str::to_owned))
        .unwrap_or_default();
    save_token(&hosts_path()?, hosts_entry(&user, &value))?;
    Ok(token.to_owned())
}

/// The stored logins: `$XDG_CONFIG_HOME/gitkeeper/hosts.json`, falling back
/// to `~/.config/gitkeeper/hosts.json`.
fn hosts_path() -> Result<PathBuf> {
    let config = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            let home = std::env::var_os("HOME").context("$HOME is not set")?;
            PathBuf::from(home).join(".config")
        }
    };
    Ok(config.join("gitkeeper").join("hosts.json"))
}

/// The entry stored for a login: the token, its refresh token when the app
/// issued one, when the token expires, and the user it belongs to.
fn hosts_entry(user: &str, response: &Value) -> Value {
    let mut entry = serde_json::Map::new();
    entry.insert("user".into(), json!(user));
    entry.insert("token".into(), json!(response["access_token"]));
    if let Some(refresh_token) = response["refresh_token"].as_str() {
        entry.insert("refresh_token".into(), json!(refresh_token));
    }
    if let Some(expires_in) = response["expires_in"].as_i64() {
        entry.insert(
            "expires_at".into(),
            json!(unix_now().saturating_add(expires_in)),
        );
    }
    Value::Object(entry)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_secs() as i64)
        .unwrap_or_default()
}

/// Store `entry` for [`HOST`], keeping any other hosts in the file, readable
/// and writable by their owner alone.
fn save_token(path: &Path, entry: Value) -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let mut hosts = std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({}));
    hosts[HOST] = entry;

    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut file = std::fs::File::create(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(serde_json::to_string_pretty(&hosts)?.as_bytes())?;
    Ok(())
}

/// Whether `head` — a branch name in `repo` — has an open pull request.
pub async fn has_open_pr(crab: &Octocrab, repo: &Repo, head: &str) -> Result<bool> {
    let pulls = crab
        .pulls(repo.owner.as_str(), repo.name.as_str())
        .list()
        .state(octocrab::params::State::Open)
        .head(format!("{}:{head}", repo.owner))
        .send()
        .await?;
    Ok(!pulls.items.is_empty())
}

/// Open a pull request for `head` against `base` in `repo`, unless one is
/// already open for the branch, and print its URL. Returns the URL.
pub async fn open_pr(
    crab: &Octocrab,
    repo: &Repo,
    head: &str,
    base: &str,
    title: &str,
    body: Option<&str>,
    draft: bool,
) -> Result<String> {
    let existing = crab
        .pulls(repo.owner.as_str(), repo.name.as_str())
        .list()
        .state(octocrab::params::State::Open)
        .head(format!("{}:{head}", repo.owner))
        .send()
        .await?;
    if let Some(pr) = existing.items.first() {
        let url = pr
            .html_url
            .as_ref()
            .context("GitHub returned no PR URL")?
            .to_string();
        println!("PR already open: {url}");
        return Ok(url);
    }

    let pulls = crab.pulls(repo.owner.as_str(), repo.name.as_str());
    let mut create = pulls.create(title, head, base);
    if draft {
        create = create.draft(true);
    }
    if let Some(body) = body {
        create = create.body(body);
    }
    let pr = create.send().await?;
    let url = pr
        .html_url
        .as_ref()
        .context("GitHub returned no PR URL")?
        .to_string();
    println!("{} Opened PR #{}: {url}", color::green("✓"), pr.number);
    Ok(url)
}

/// Best effort: no browser to open is not a failed login.
pub fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(target_os = "macos"))]
    let program = "xdg-open";
    let _ = Command::new(program)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_token_round_trips_through_the_hosts_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        let entry = hosts_entry(
            "mdaffin",
            &json!({"access_token": "ghu_secret", "refresh_token": "ghr_secret"}),
        );
        save_token(&path, entry).unwrap();

        let hosts: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(hosts[HOST]["user"], json!("mdaffin"));
        assert_eq!(hosts[HOST]["token"], json!("ghu_secret"));
        assert_eq!(hosts[HOST]["refresh_token"], json!("ghr_secret"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn save_token_keeps_other_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.json");
        std::fs::write(&path, r#"{"gitlab.example.com":{"token":"glpat"}}"#).unwrap();
        save_token(
            &path,
            hosts_entry("mdaffin", &json!({"access_token": "ghu_secret"})),
        )
        .unwrap();

        let hosts: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(hosts["gitlab.example.com"]["token"], json!("glpat"));
        assert_eq!(hosts[HOST]["token"], json!("ghu_secret"));
    }

    #[test]
    fn hosts_entry_omits_a_missing_refresh_token() {
        let entry = hosts_entry("mdaffin", &json!({"access_token": "ghu_secret"}));
        assert!(entry.get("refresh_token").is_none());
        assert_eq!(entry["token"], json!("ghu_secret"));
    }

    #[test]
    fn hosts_entry_records_the_expiry_when_github_gives_one() {
        let before = unix_now();
        let entry = hosts_entry(
            "mdaffin",
            &json!({"access_token": "ghu_secret", "expires_in": 28800}),
        );
        let expires_at = entry["expires_at"].as_i64().unwrap();
        assert!(expires_at >= before + 28800);

        let entry = hosts_entry("mdaffin", &json!({"access_token": "ghu_secret"}));
        assert!(entry.get("expires_at").is_none());
    }

    #[test]
    fn is_unauthorized_detects_a_rejected_token() {
        let err = github_error(401, r#"{"message":"Bad credentials"}"#);
        assert!(is_unauthorized(&err));
    }

    #[test]
    fn is_unauthorized_ignores_other_errors() {
        // A 403 is a permissions problem, not a dead token.
        let err = github_error(403, r#"{"message":"Forbidden"}"#);
        assert!(!is_unauthorized(&err));

        // An error that did not come from the API.
        let err = Report::from(std::io::Error::other("connection reset"));
        assert!(!is_unauthorized(&err));
    }

    /// A real octocrab API error for `status` and body, as the transport
    /// builds it from a response.
    fn github_error(status: u16, body: &'static str) -> Report {
        use octocrab::OctoBody;

        use http_body_util::combinators::BoxBody;

        let response = http::Response::builder()
            .status(status)
            .body(BoxBody::new(OctoBody::from(body)))
            .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        Report::from(
            runtime
                .block_on(octocrab::map_github_error(response))
                .unwrap_err(),
        )
    }

    #[test]
    fn parse_remote_reads_the_repository_from_the_usual_url_forms() {
        for url in [
            "git@github.com:mdaffin/gitkeeper.git",
            "ssh://git@github.com/mdaffin/gitkeeper.git",
            "https://github.com/mdaffin/gitkeeper.git",
            "https://github.com/mdaffin/gitkeeper",
        ] {
            assert_eq!(
                parse_remote(url).unwrap(),
                Repo {
                    owner: "mdaffin".to_string(),
                    name: "gitkeeper".to_string(),
                },
                "{url}"
            );
        }
    }

    #[test]
    fn parse_remote_rejects_other_hosts_and_unreadable_urls() {
        assert!(parse_remote("git@gitlab.com:mdaffin/gitkeeper.git").is_err());
        assert!(parse_remote("https://gitlab.com/mdaffin/gitkeeper.git").is_err());
        assert!(parse_remote("https://github.com/mdaffin").is_err());
        assert!(parse_remote("nonsense").is_err());
    }
}
