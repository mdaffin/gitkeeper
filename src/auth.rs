//! Git-style credential and certificate handling for fetch and push.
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
//! 2. `credential.helper`: the configured helpers — at the URL level, the
//!    `protocol://host` level, and the global key, in that order, up to an
//!    empty value that clears the list from that point on — are run in
//!    turn, each fed the credential accumulated so far on stdin; a helper
//!    overwrites each field it emits, and resolution succeeds once both a
//!    username and a password are known.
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
//! ## The credential scope
//!
//! The URL a credential is addressed by — in the configuration, on a
//! helper's stdin, and in the prompts — is, by default (as in git), only
//! the scheme and authority of an `http` or `https` URL: the path is part
//! of the scope only when `credential.useHttpPath` (at the URL level, the
//! `protocol://host` level, or globally) is `true`. Other URL forms keep
//! their path, as in git: scp-like (`user@host:path`) URLs and non-http(s)
//! schemes such as `git://`.
//!
//! ## TLS verification
//!
//! For https remotes, certificate verification is skipped when
//! `GIT_SSL_NO_VERIFY` is set — to any value, even empty or `0` (as in git,
//! where the variable's mere presence decides); when it is unset,
//! `http.sslVerify` decides, with `false` at the exact-URL level, the
//! `protocol://host` level, or globally disabling verification (the
//! default — key absent — is to verify). SSH host keys are passed through
//! without a check: libgit2's ssh transport performs no host-key
//! verification of its own.
//!
//! ## Approving a credential
//!
//! After a successful fetch or push, each configured helper is run with the
//! `store` verb — git's client-side `approve` maps to the helper's `store`
//! operation — and the credential the transfer used, so that, e.g.,
//! `git credential-store` remembers it. A failed transfer never runs
//! `erase`; gitkeeper leaves that to the user.
//!
//! ## Notes on helper execution
//!
//! * Every helper is run through `sh -c "<command> <verb>"`, as git runs
//!   all credential helpers through the shell; a helper value is expanded
//!   to `git credential-<name>` unless it is an absolute path or carries
//!   the `!` prefix (which is stripped), as in git's `credential_do`.
//! * A helper one-liner that contains `;` or `#` must be quoted in the
//!   configuration: the configuration parser (libgit2's, as git's own)
//!   truncates an unquoted value at the first `;` (and at `#`), so an
//!   unquoted `helper = !f() { …; … }; f` would be read as `!f() { …`.
//! * The helper's stdin is terminated by a blank line, as git's is
//!   (libgit2's built-in helper omits it).
//! * For an X.509 certificate the transport passes only the hostname, so
//!   the per-host `http.<protocol>://<host>.sslVerify` lookup assumes the
//!   `https` scheme — the one gitkeeper's https remotes use.
//! * A failed transfer never runs the helpers' `erase` verb; git runs it
//!   when a credential is rejected.
//!
//! [`remote_callbacks`] builds the credentials and certificate-check
//! callbacks for a fetch or push, remembering the credential a transfer
//! used so that [`approve`] can hand it to the helpers.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use git2::{CertificateCheckStatus, Config, Cred, Error, ErrorClass, ErrorCode, RemoteCallbacks};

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
    resolve(config, url, username_from_url, may_prompt).map(|resolved| resolved.cred)
}

/// The credential for `url`, resolved in git's order of precedence, plus —
/// when it is a username/password pair — that pair, remembered so
/// [`approve`] can hand it to the helpers after a successful transfer.
pub(crate) fn resolve(
    config: &Config,
    url: &str,
    username_from_url: Option<&str>,
    may_prompt: bool,
) -> Result<Resolved, Error> {
    let scope = scope_url(config, url);

    // A configured pair: both parts at the same level.
    if let Some((username, password)) = config_pair(config, &scope) {
        return Ok(Resolved {
            cred: Cred::userpass_plaintext(&username, &password)?,
            userpass: Some((username, password)),
        });
    }

    // The username to seed the helper and prompt with, if no helper
    // supplies one: from the URL, or the configuration.
    let username = username_from_url
        .map(str::to_string)
        .or_else(|| config_username(config, &scope));

    // The configured helpers, in order; a helper supplies the missing
    // parts, and resolution succeeds when both parts are known.
    if let Some((username, password)) = helper_get(config, &scope, username.as_deref()) {
        return Ok(Resolved {
            cred: Cred::userpass_plaintext(&username, &password)?,
            userpass: Some((username, password)),
        });
    }

    if is_ssh(url) {
        return Ok(match username {
            Some(username) => Resolved {
                cred: Cred::ssh_key_from_agent(&username)?,
                userpass: None,
            },
            None if may_prompt => Resolved {
                cred: Cred::username(&prompt_username(None, &scope)?)?,
                userpass: None,
            },
            None => return Err(no_credentials(&scope)),
        });
    }

    if may_prompt {
        let username = prompt_username(username.as_deref(), &scope)?;
        let password = prompt_password(&scope)?;
        return Ok(Resolved {
            cred: Cred::userpass_plaintext(&username, &password)?,
            userpass: Some((username, password)),
        });
    }

    Err(no_credentials(&scope))
}

/// The outcome of [`resolve`]: the credential itself plus, when it is a
/// username/password pair, that pair.
pub(crate) struct Resolved {
    cred: Cred,
    userpass: Option<(String, String)>,
}

/// The credential a transfer used: the transport `url` the credentials
/// callback was asked for, and the username/password pair it was resolved
/// with.
#[derive(Clone, Debug)]
pub struct Captured {
    /// The transport URL the credentials callback was asked for.
    pub url: String,
    /// The username the transfer used.
    pub username: String,
    /// The password the transfer used.
    pub password: String,
}

/// A shared handle to the credential a transfer used. It is `Clone`, so it
/// can be kept when `Auth::callbacks` is moved onto the fetch or push
/// options, and read afterwards.
#[derive(Clone, Debug)]
pub struct Capture {
    slot: Arc<Mutex<Option<Captured>>>,
}

impl Capture {
    /// The credential the transfer used — the last one the credentials
    /// callback resolved — or `None` when no username/password credential
    /// was resolved (an ssh-agent transfer, or a transfer that never asked
    /// for one).
    pub fn resolved(&self) -> Option<Captured> {
        self.slot.lock().ok()?.clone()
    }
}

/// A configured authentication setup for one fetch or push: git-style
/// credential resolution as the credentials callback, plus a certificate
/// check honoring `GIT_SSL_NO_VERIFY` and `http.sslVerify`, and a record
/// of the credential the transfer used.
///
/// Install `callbacks` on `FetchOptions` or `PushOptions` with
/// `remote_callbacks`; once the transfer succeeds, read
/// [`Capture::resolved`] and pass the credential to [`approve`] so the
/// configured helpers remember it.
pub struct Auth {
    /// The callbacks; move them onto the fetch or push options.
    pub callbacks: RemoteCallbacks<'static>,
    /// The credential the transfer used; clone it before moving `callbacks`
    /// if the handle must outlive the move.
    pub capture: Capture,
}

/// Remember a credential the way git does after a successful transfer: run
/// every configured helper for `url` with the `store` verb — git's
/// client-side `approve` maps to the helper's `store` operation — feeding
/// it the username and password. A helper that fails, or that is missing,
/// is ignored (as in git); with no helper configured this does nothing.
/// Gitkeeper never runs `erase` — a failed transfer is left to the user.
pub fn approve(config: &Config, url: &str, username: &str, password: &str) {
    let scope = scope_url(config, url);
    let parts = url_parts(&scope);
    for cmd in helper_commands(config, &scope) {
        let _ = run_helper_cmd(&cmd, &parts, Some(username), Some(password), "store");
    }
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

/// The credential scope for `url`: the URL itself, or — when
/// `credential.useHttpPath` is false and the URL is `http` or `https` (as
/// in git, where the strip is gated to those protocols) — only its scheme
/// and authority. Scp-like URLs, and non-http(s) URLs such as `git://`,
/// always keep their path.
fn scope_url(config: &Config, url: &str) -> String {
    if use_http_path(config, url) {
        return url.to_string();
    }
    if let Some((proto, rest)) = url.split_once("://")
        && (proto.eq_ignore_ascii_case("http") || proto.eq_ignore_ascii_case("https"))
    {
        let authority = rest.split('/').next().unwrap_or(rest);
        return format!("{proto}://{authority}");
    }
    url.to_string()
}

/// Whether the URL path is part of the credential scope for `url`:
/// `credential.<url>.useHttpPath`, then
/// `credential.<protocol>://<host>.useHttpPath`, then
/// `credential.useHttpPath`; git's default is `false` — the path is dropped
/// from the scope unless the user opts in with `credential.useHttpPath =
/// true`.
fn use_http_path(config: &Config, url: &str) -> bool {
    for base in credential_bases(url) {
        if let Ok(flag) = config.get_bool(&format!("credential.{base}.useHttpPath")) {
            return flag;
        }
    }
    if let Ok(flag) = config.get_bool("credential.useHttpPath") {
        return flag;
    }
    false
}

/// The protocol and host of `url`, if it has one, with the username and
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

/// All configured credential helpers for `scope` — the URL level, the
/// `protocol://host` level, and the global key, in that order — with each
/// value transformed, up to an empty value: an empty `credential.helper`
/// clears the helper list from that point on (as in git). Multiple values
/// at one level (a multivar) are all kept.
fn helper_commands(config: &Config, scope: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::with_capacity(3);
    for base in credential_bases(scope) {
        let key = format!("credential.{base}.helper");
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys.push("credential.helper".to_string());

    let mut commands = Vec::new();
    'helpers: for key in keys {
        for value in entry_values(config, &key) {
            if value.is_empty() {
                break 'helpers;
            }
            commands.push(transform_helper(&value));
        }
    }
    commands
}

/// All the values of `key` in `config` (a multivar), in configuration
/// order; a valueless entry (a bare `key` line) counts as an empty string,
/// as in git.
fn entry_values(config: &Config, key: &str) -> Vec<String> {
    let Ok(mut entries) = config.entries(None) else {
        return Vec::new();
    };
    let mut values = Vec::new();
    while let Some(Ok(entry)) = entries.next() {
        if !entry.name().is_ok_and(|name| name == key) {
            continue;
        }
        if entry.has_value()
            && let Ok(value) = entry.value()
        {
            values.push(value.to_string());
        } else {
            values.push(String::new());
        }
    }
    values
}

/// Transform a configured `credential.helper` value into a command: a
/// `!`-prefixed value is used as-is (minus the `!`), an absolute path is
/// used as-is, anything else is a built-in name (`store`, `cache`, ...)
/// expanded to `git credential-<name>`. (An empty value is not transformed
/// but ends the helper list; see [`helper_commands`].)
fn transform_helper(cmd: &str) -> String {
    match cmd {
        s if s.starts_with('!') => s[1..].to_string(),
        s if s.starts_with('/') || s.starts_with('\\') => s.to_string(),
        s => format!("git credential-{s}"),
    }
}

/// Run the configured helpers for `scope` with the `get` verb, seeded with
/// `username`: each helper receives the credential accumulated so far (as
/// in git's `credential_read`/`credential_write`), and each field it emits
/// overwrites the accumulated one; `Some` is returned once both a username
/// and a password are known. A failing helper contributes nothing (as in
/// git).
fn helper_get(config: &Config, scope: &str, username: Option<&str>) -> Option<(String, String)> {
    let mut username = username.map(str::to_string);
    let mut password = None;
    let parts = url_parts(scope);
    for cmd in helper_commands(config, scope) {
        let (u, p) = run_helper_cmd(
            &cmd,
            &parts,
            username.as_deref(),
            password.as_deref(),
            "get",
        );
        if let Some(u) = u {
            username = Some(u);
        }
        if let Some(p) = p {
            password = Some(p);
        }
        if username.is_some() && password.is_some() {
            break;
        }
    }
    match (username, password) {
        (Some(username), Some(password)) => Some((username, password)),
        _ => None,
    }
}

/// The `protocol`, `host` (with any port), and `path` of `url`, as a
/// credential helper receives them on stdin. Scp-like URLs count as `ssh`
/// with the path after the first `:`; an IPv6 literal keeps its brackets.
fn url_parts(url: &str) -> (Option<String>, Option<String>, Option<String>) {
    if let Some((proto, rest)) = url.split_once("://") {
        let (authority, path) = match rest.split_once('/') {
            Some((authority, path)) if !path.is_empty() => (authority, Some(path.to_string())),
            _ => (rest, None),
        };
        let host = authority.split('@').next_back().unwrap_or("");
        return (
            Some(proto.to_lowercase()),
            (!host.is_empty()).then(|| host.to_string()),
            path,
        );
    }
    if let Some((head, path)) = url.split_once(':')
        && !path.is_empty()
    {
        let host = head.split('@').next_back().unwrap_or("");
        return (
            Some("ssh".to_string()),
            (!host.is_empty()).then(|| host.to_string()),
            Some(path.to_string()),
        );
    }
    (None, None, None)
}

/// Run `cmd` as `sh -c "<cmd> <verb>"`, feeding `protocol=`, `host=`,
/// `path=` (if any), `username=` (if known), and `password=` (if given) on
/// stdin, blank-line terminated, and parse the `username=`/`password=`
/// lines of its stdout. Every I/O error is ignored (as in git): a failing
/// or missing helper simply contributes nothing.
fn run_helper_cmd(
    cmd: &str,
    url_parts: &(Option<String>, Option<String>, Option<String>),
    username: Option<&str>,
    password: Option<&str>,
    verb: &str,
) -> (Option<String>, Option<String>) {
    let mut stdin = String::new();
    if let Some(protocol) = url_parts.0.as_deref() {
        let _ = writeln!(stdin, "protocol={protocol}");
    }
    if let Some(host) = url_parts.1.as_deref() {
        let _ = writeln!(stdin, "host={host}");
    }
    if let Some(path) = url_parts.2.as_deref() {
        let _ = writeln!(stdin, "path={path}");
    }
    if let Some(username) = username {
        let _ = writeln!(stdin, "username={username}");
    }
    if let Some(password) = password {
        let _ = writeln!(stdin, "password={password}");
    }
    let _ = writeln!(stdin);

    let mut child = match Command::new("sh")
        .arg("-c")
        .arg(format!("{cmd} {verb}"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(_) => return (None, None),
    };
    if let Some(mut handle) = child.stdin.take() {
        let _ = handle.write_all(stdin.as_bytes());
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(_) => return (None, None),
    };
    if !output.status.success() {
        return (None, None);
    }
    parse_helper_output(&output.stdout)
}

/// Parse the `username=`/`password=` lines of a helper's stdout; the last
/// occurrence of each wins, as in libgit2's helper.
fn parse_helper_output(output: &[u8]) -> (Option<String>, Option<String>) {
    let mut username = None;
    let mut password = None;
    for line in output.split(|b| *b == b'\n') {
        let mut parts = line.splitn(2, |b| *b == b'=');
        let key = parts.next().unwrap_or_default();
        let Some(value) = parts.next() else {
            continue;
        };
        match key {
            b"username" => username = Some(String::from_utf8_lossy(value).into_owned()),
            b"password" => password = Some(String::from_utf8_lossy(value).into_owned()),
            _ => {}
        }
    }
    (username, password)
}

/// Whether TLS certificate verification should be skipped for `url`, given
/// `GIT_SSL_NO_VERIFY` (`Some` when set, `None` when unset): a defined
/// variable decides on its own — set to any value, even empty (as in git,
/// where the variable's mere presence is what counts); when it is unset,
/// `http.sslVerify` decides.
pub(crate) fn ssl_no_verify(env: Option<&str>, config: &Config, url: &str) -> bool {
    if env.is_some() {
        return true;
    }
    config_ssl_no_verify(config, url)
}

/// [`ssl_no_verify`] with `GIT_SSL_NO_VERIFY` read from the environment:
/// set to any value (even empty) counts as set, as in git.
pub(crate) fn ssl_no_verify_enabled(config: &Config, url: &str) -> bool {
    match std::env::var("GIT_SSL_NO_VERIFY") {
        Ok(value) => ssl_no_verify(Some(&value), config, url),
        Err(_) => ssl_no_verify(None, config, url),
    }
}

/// The configuration's say on TLS verification for `url`:
/// `http.sslVerify` at the exact-URL level, the
/// `http.<protocol>://<host>` level, or globally; a `false` at any level
/// disables verification (as in git), and the default — the key absent —
/// is to verify.
fn config_ssl_no_verify(config: &Config, url: &str) -> bool {
    for base in credential_bases(url) {
        if config
            .get_bool(&format!("http.{base}.sslVerify"))
            .is_ok_and(|flag| !flag)
        {
            return true;
        }
    }
    config.get_bool("http.sslVerify").is_ok_and(|flag| !flag)
}

/// Prompt for the username, pre-filled with `default` when there is one.
fn prompt_username(default: Option<&str>, url: &str) -> Result<String, Error> {
    let mut prompt = dialoguer::Input::<String>::new().with_prompt(format!("Username for '{url}'"));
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

/// Resolve the credential for `url` as the credentials callback does, record
/// the username/password pair it carries (if any) for [`approve`], and
/// guard against libgit2's ssh retry loop with `gate`.
pub(crate) fn resolve_and_capture(
    config: &Config,
    captured: &Mutex<Option<Captured>>,
    gate: &mut CredentialGate,
    url: &str,
    username_from_url: Option<&str>,
) -> Result<Cred, Error> {
    gate.record(url, username_from_url)?;
    let resolved = resolve(config, url, username_from_url, prompting_allowed())?;
    if let Some((username, password)) = resolved.userpass
        && let Ok(mut slot) = captured.lock()
    {
        *slot = Some(Captured {
            url: url.to_string(),
            username,
            password,
        });
    }
    Ok(resolved.cred)
}

/// Credentials and certificate-check callbacks that authenticate the way git
/// does, using `config` for the configured credentials, helpers, and TLS
/// settings.
///
/// Install `auth.callbacks` on `FetchOptions` or `PushOptions` with
/// `remote_callbacks`; the callbacks own `config`, so they outlive the
/// options they are installed on:
///
/// ```no_run
/// # use gitkeeper::auth::{approve, remote_callbacks};
/// # fn main() -> Result<(), git2::Error> {
/// # let repo = git2::Repository::init(".")?;
/// # let mut remote = repo.find_remote("origin")?;
/// let auth = remote_callbacks(repo.config()?);
/// let mut fetch = git2::FetchOptions::new();
/// fetch.remote_callbacks(auth.callbacks);
/// remote.fetch::<&str>(&[], Some(&mut fetch), None)?;
/// if let Some(credential) = auth.capture.resolved() {
///     approve(&repo.config()?, &credential.url, &credential.username, &credential.password);
/// }
/// # Ok(())
/// # }
/// ```
pub fn remote_callbacks(config: Config) -> Auth {
    // `Rc` (not `Arc`): the callbacks only require a `'static` capture, never
    // `Send`, and `git2::Config` is neither `Send` nor `Sync`, so an `Arc`
    // would just trip `clippy::arc_with_non_send_sync`.
    let config = Rc::new(config);
    let slot: Arc<Mutex<Option<Captured>>> = Arc::default();
    let mut callbacks = RemoteCallbacks::new();

    let config_creds = Rc::clone(&config);
    let slot_creds = Arc::clone(&slot);
    let mut gate = CredentialGate::new();
    callbacks.credentials(move |url, username_from_url, _allowed_types| {
        resolve_and_capture(
            &config_creds,
            &slot_creds,
            &mut gate,
            url,
            username_from_url,
        )
    });

    let config_cert = Rc::clone(&config);
    callbacks.certificate_check(move |cert, hostname| {
        if cert.as_x509().is_none() {
            // An SSH host key: libgit2 performs no host-key verification of
            // its own, so this passes it through unchecked.
            return Ok(CertificateCheckStatus::CertificatePassthrough);
        }
        // The transport passes the hostname, not the URL; an X.509
        // certificate over gitkeeper's transports is an https one.
        if ssl_no_verify_enabled(&config_cert, &format!("https://{hostname}")) {
            Ok(CertificateCheckStatus::CertificateOk)
        } else {
            Ok(CertificateCheckStatus::CertificatePassthrough)
        }
    });

    Auth {
        callbacks,
        capture: Capture { slot },
    }
}
