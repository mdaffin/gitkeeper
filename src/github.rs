//! Token resolution and the octocrab client shared by `gk auth login`, `gk pr`,
//! `gk cherry-pick --pr`, and `gk status`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use color_eyre::eyre::{ContextCompat, Result, bail};
use http::Uri;
use octocrab::Octocrab;
use serde_json::{Value, json};

use crate::color;

/// gitkeeper's GitHub App client ID. Public information, so it is baked in
/// like gh's; the app is registered at <https://github.com/settings/apps/new>
/// with device flow and user authorization during installation enabled.
const CLIENT_ID: &str = "Iv23liuC5VkUEWCkROVT";

/// The host logins are stored for.
const HOST: &str = "github.com";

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
/// issued one, and the user it belongs to.
fn hosts_entry(user: &str, response: &Value) -> Value {
    let mut entry = serde_json::Map::new();
    entry.insert("user".into(), json!(user));
    entry.insert("token".into(), json!(response["access_token"]));
    if let Some(refresh_token) = response["refresh_token"].as_str() {
        entry.insert("refresh_token".into(), json!(refresh_token));
    }
    Value::Object(entry)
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

/// Best effort: no browser to open is not a failed login.
fn open_browser(url: &str) {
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
}
