//! Git-style credential resolution for fetch and push.
//!
//! When a remote asks for credentials, gitkeeper resolves them in this order:
//!
//! 1. A configured username/password pair — a **gitkeeper extension**. Real
//!    git does not read passwords from the configuration: its credential
//!    callback only knows `credential.helper`, `credential.username`,
//!    `credential.usehttppath` and a few related keys, and otherwise asks a
//!    helper or the terminal. Gitkeeper additionally accepts a
//!    `credential.<url>.username` and `credential.<url>.password` pair, or
//!    the same pair at `credential.<protocol>://<host>`, with both parts
//!    present at the same level and the exact-URL level beating the host
//!    level. As a convenience extension it wins over the helper chain below.
//! 2. `credential.helper`: each configured helper is run with the username
//!    from the URL or the configuration on stdin and must produce both a
//!    username and a password.
//! 3. `ssh://` and scp-like (`user@host:path`) URLs: the ssh-agent, with the
//!    username taken from the URL or the configuration.
//! 4. An interactive prompt for the username and password — unless
//!    `GIT_TERMINAL_PROMPT` is set to a falsy value (`0`, `false`, `no`,
//!    `off`, or empty), in which case resolution fails with an
//!    authentication error instead of prompting.
//!
//! The username a helper or prompt uses is, in order: the username embedded
//! in the URL, `credential.<url>.username`,
//! `credential.<protocol>://<host>.username`, or `credential.username`.
//!
//! [`remote_callbacks`] installs this resolution as the credentials callback
//! of a fetch or push.

use std::collections::HashSet;

use git2::{Config, Cred, Error, ErrorClass, ErrorCode, RemoteCallbacks};

/// Resolve a credential for `url` in git's order of precedence: a configured
/// username/password pair, a `credential.helper`, the ssh-agent (for `ssh://`
/// and scp-like URLs), or an interactive prompt.
///
/// `username_from_url` is the username embedded in the URL, if any. When no
/// source applies and `may_prompt` is false, an [`ErrorCode::Auth`] error is
/// returned.
pub fn resolve_credentials(
    config: &Config,
    url: &str,
    username_from_url: Option<&str>,
    may_prompt: bool,
) -> Result<Cred, Error> {
    // A configured pair: both parts at the same level.
    if let Some((username, password)) = config_pair(config, url) {
        return Cred::userpass_plaintext(&username, &password);
    }

    // The username to seed the helper and prompt with, if no helper
    // supplies one: from the URL, or the configuration.
    let username = username_from_url
        .map(str::to_string)
        .or_else(|| config_username(config, url));

    // git2 runs each configured helper with the username on stdin; it
    // succeeds only when a helper supplies both parts.
    if let Ok(cred) = Cred::credential_helper(config, url, username.as_deref()) {
        return Ok(cred);
    }

    if is_ssh(url) {
        return match username {
            Some(username) => Cred::ssh_key_from_agent(&username),
            None if may_prompt => Cred::username(&prompt_username(None, url)?),
            None => Err(no_credentials(url)),
        };
    }

    if may_prompt {
        let username = prompt_username(username.as_deref(), url)?;
        let password = prompt_password(url)?;
        return Cred::userpass_plaintext(&username, &password);
    }

    Err(no_credentials(url))
}

/// A configured username/password pair for `url`: the exact-URL level, then
/// `protocol://host`. Both parts must be present at the same level; a level
/// with only one of them is skipped.
fn config_pair(config: &Config, url: &str) -> Option<(String, String)> {
    for base in credential_bases(url) {
        let username = config
            .get_string(&format!("credential.{base}.username"))
            .ok();
        let password = config
            .get_string(&format!("credential.{base}.password"))
            .ok();
        if let (Some(username), Some(password)) = (username, password) {
            return Some((username, password));
        }
    }
    None
}

/// A configured username for `url`: the exact-URL level, then
/// `protocol://host`, then the global `credential.username`.
fn config_username(config: &Config, url: &str) -> Option<String> {
    for base in credential_bases(url) {
        if let Ok(username) = config.get_string(&format!("credential.{base}.username")) {
            return Some(username);
        }
    }
    config.get_string("credential.username").ok()
}

/// The configuration levels to look for credentials at, most specific first:
/// the exact URL, then `protocol://host` (scp-like URLs as `ssh://host`).
fn credential_bases(url: &str) -> Vec<String> {
    let mut bases = Vec::with_capacity(2);
    bases.push(url.to_string());
    if let Some((proto, host)) = proto_host(url) {
        bases.push(format!("{proto}://{host}"));
    }
    bases
}

/// The `protocol` and `host` of `url`, if it has one, with the username and
/// port stripped: `https://user@example.com:8443/repo` gives
/// `("https", "example.com")`. Scp-like URLs count as `("ssh", "host")`.
fn proto_host(url: &str) -> Option<(String, String)> {
    if let Some((proto, authority)) = url.split_once("://") {
        return Some((proto.to_lowercase(), host_of(authority)?));
    }
    // Scp-like (`user@host:path` or `host:path`): the host is everything
    // before the first `:`, after any `user@`.
    if is_scp_like(url) {
        let host = url.split(':').next()?.split('@').next_back()?;
        return (!host.is_empty()).then(|| ("ssh".to_string(), host.to_string()));
    }
    None
}

/// The host part after `://`, with the path, username (`user@`) and port
/// (`:port`) stripped. An IPv6 literal (`[::1]`) is kept whole.
fn host_of(authority: &str) -> Option<String> {
    let authority = authority.split('/').next()?;
    let authority = authority.split('@').next_back()?;
    // IPv6 literal: keep the `[...]` and drop any `:port` after it.
    if let Some(rest) = authority.strip_prefix('[') {
        if let Some((inner, _)) = rest.split_once(']') {
            return (!inner.is_empty()).then(|| format!("[{inner}]"));
        }
        return None;
    }
    let host = authority.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

/// Whether `url` uses ssh: the `ssh` scheme or scp-like syntax.
fn is_ssh(url: &str) -> bool {
    url.split_once("://")
        .is_some_and(|(proto, _)| proto.eq_ignore_ascii_case("ssh"))
        || is_scp_like(url)
}

/// Whether `url` is in scp-like syntax (`user@host:path` or the userless
/// `host:path`), as in `git@github.com:rust-lang/git2-rs.git`.
///
/// libgit2 only parses scp-like when the string is not a scheme URL, so a
/// `://` anywhere disqualifies it — otherwise things like
/// `https://user@host:443/repo` would be misrouted to the ssh-agent.
fn is_scp_like(url: &str) -> bool {
    if url.contains("://") {
        return false;
    }
    // The first colon after the host separates it from the path; the path
    // must be non-empty.
    url.split_once(':')
        .is_some_and(|(_, path)| !path.is_empty())
}

/// Prompt for the username, pre-filled with `default` when there is one.
fn prompt_username(default: Option<&str>, url: &str) -> Result<String, Error> {
    let mut prompt = dialoguer::Input::<String>::new()
        .with_prompt(format!("Username for '{url}'"));
    if let Some(default) = default {
        prompt = prompt.default(default.to_string());
    }
    prompt.interact_text().map_err(prompt_failed)
}

/// Prompt for the password; it is never echoed.
fn prompt_password(url: &str) -> Result<String, Error> {
    dialoguer::Password::new()
        .with_prompt(format!("Password for '{url}'"))
        .interact()
        .map_err(prompt_failed)
}

/// Map a failed interactive prompt to a git2 error.
fn prompt_failed(err: dialoguer::Error) -> Error {
    Error::new(
        ErrorCode::User,
        ErrorClass::Callback,
        format!("interactive prompt failed: {err}"),
    )
}

/// The error returned when no credential source applies and prompting is
/// disabled.
fn no_credentials(url: &str) -> Error {
    Error::new(
        ErrorCode::Auth,
        ErrorClass::Callback,
        format!(
            "no credentials found for '{url}' and terminal prompting is disabled \
             (GIT_TERMINAL_PROMPT): set credential.username and credential.password, \
             or a credential.helper"
        ),
    )
}

/// Whether interactive prompts are allowed: `GIT_TERMINAL_PROMPT` set to a
/// falsy value (`0`, `false`, `no`, `off`, or empty) disables them, as in
/// git.
pub(crate) fn prompting_allowed() -> bool {
    match std::env::var("GIT_TERMINAL_PROMPT") {
        Ok(value) => !prompt_disabled(&value),
        Err(_) => true,
    }
}

/// Whether a `GIT_TERMINAL_PROMPT` value disables terminal prompting.
///
/// Mirrors git's `git_parse_maybe_bool`: the trimmed value is disabled when
/// it is empty, `0`, `false`, `no` or `off` (case-insensitive). `1`, `true`,
/// `yes`, `on` keep prompting enabled. git treats an unrecognized non-empty
/// value as a hard error (it aborts); gitkeeper is deliberately lenient and
/// treats such garbage as *enabled*, so a misconfigured environment still
/// falls back to prompting rather than dying.
pub(crate) fn prompt_disabled(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// Remembers which `(url, username)` credential attempts have already been
/// made, so that a retry — libgit2's ssh transport re-invokes the credentials
/// callback in a loop while authentication keeps returning
/// `GIT_EAUTH` (no agent, empty agent, rejected key) — breaks out with a
/// definitive error instead of presenting the same, deterministic credential
/// forever and spinning the CPU.
///
/// The first call for a `(url, username)` pair is allowed through; a second
/// call for the same pair (i.e. the first attempt already failed) returns an
/// [`ErrorCode::Auth`] error. Only an `Err` from the callback stops libgit2's
/// retry loop: a returned credential, even a rejected one, is retried.
#[derive(Default)]
pub(crate) struct CredentialGate {
    attempted: HashSet<(String, Option<String>)>,
}

impl CredentialGate {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Allow an attempt for `(url, username)` to proceed, or fail if this exact
    /// attempt has already been made (a retry after a failure).
    pub(crate) fn record(&mut self, url: &str, username: Option<&str>) -> Result<(), Error> {
        let key = (url.to_string(), username.map(str::to_string));
        if self.attempted.contains(&key) {
            return Err(Error::new(
                ErrorCode::Auth,
                ErrorClass::Callback,
                format!(
                    "authentication failed for '{url}': a previous credential was rejected \
                     and no further credential is available"
                ),
            ));
        }
        self.attempted.insert(key);
        Ok(())
    }
}

/// Credentials callbacks that resolve credentials the way git does, using
/// `config` for the configured credentials and helpers.
///
/// Install them on `FetchOptions` or `PushOptions` with `remote_callbacks`.
/// The callbacks own `config`, so they outlive the options they are
/// installed on:
///
/// ```no_run
/// # use gitkeeper::auth::remote_callbacks;
/// # fn main() -> Result<(), git2::Error> {
/// # let repo = git2::Repository::init(".")?;
/// let mut remote = repo.find_remote("origin")?;
/// let mut fetch = git2::FetchOptions::new();
/// fetch.remote_callbacks(remote_callbacks(repo.config()?));
/// # Ok(())
/// # }
/// ```
pub fn remote_callbacks(config: Config) -> RemoteCallbacks<'static> {
    let mut callbacks = RemoteCallbacks::new();
    let mut gate = CredentialGate::new();
    callbacks.credentials(move |url, username_from_url, _allowed_types| {
        gate.record(url, username_from_url)?;
        resolve_credentials(&config, url, username_from_url, prompting_allowed())
    });
    callbacks
}
