//! Git-style credential and certificate handling for fetch and push.
//!
//! When a remote asks for credentials, gitkeeper resolves them in this order:
//!
//! 1. `credential.helper`: the configured helpers — at the URL level, the
//!    `protocol://host` level, and the global key, in that order, up to an
//!    empty value that clears the list from that point on — are run in
//!    turn, each fed the credential accumulated so far on stdin; a helper
//!    overwrites each field it emits, and resolution succeeds once both a
//!    username and a password are known. Credential configuration and
//!    helpers apply to `http` and `https` URLs only, as in git.
//! 2. `ssh://` and scp-like (`user@host:path`) URLs: the ssh-agent, with
//!    the username taken from the URL. Git never credential-prompts for
//!    ssh, so a URL without a username fails instead of prompting.
//! 3. An interactive prompt for the username and password — unless
//!    `GIT_TERMINAL_PROMPT` is set to a falsy value (`0`, `false`, `no`,
//!    `off`, or empty), in which case resolution fails with an
//!    authentication error instead of prompting; a value that parses as
//!    neither a boolean nor an integer is an error, as in git.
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
//! default — key absent — is to verify).
//!
//! ## SSH host keys
//!
//! An ssh remote's host key is checked against `~/.ssh/known_hosts` and
//! `/etc/ssh/ssh_known_hosts`, as git does: hashed entries, wildcard and
//! negated patterns, and `[host]:port` entries (matched hostname-blind,
//! the transport reporting no port) are understood. A recorded key that
//! matches passes; one that differs fails the transfer without prompting;
//! an unknown host prompts to accept it — unless `GIT_TERMINAL_PROMPT`
//! disables prompting — and acceptance appends a plain entry to
//! `~/.ssh/known_hosts`.
//!
//! ## Approving a credential
//!
//! After a successful fetch or push, each configured helper is run with the
//! `store` verb — git's client-side `approve` maps to the helper's `store`
//! operation — and the credential the transfer used, so that, e.g.,
//! `git credential-store` remembers it. When a transport replays a
//! challenge whose credential was rejected, the rejected credential is run
//! through the helpers with the `erase` verb and a new one resolved, as
//! git does when a credential is rejected; if the same credential comes
//! back, the transfer fails.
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
//!
//! [`remote_callbacks`] builds the credentials and certificate-check
//! callbacks for a fetch or push, remembering the credential a transfer
//! used so that [`approve`] can hand it to the helpers.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use git2::cert::CertHostkey;
use git2::{CertificateCheckStatus, Config, Cred, Error, ErrorClass, ErrorCode, RemoteCallbacks};

/// Credentials and certificate-check callbacks that authenticate the way git
/// does, using `config` for the configured credentials, helpers, and TLS
/// settings.
///
/// Install `auth.callbacks` on `FetchOptions` or `PushOptions` with
/// `remote_callbacks`; the callbacks own `config`, so they outlive the
/// options they are installed on.
pub(crate) fn remote_callbacks(config: Config) -> Auth {
    // `Rc` (not `Arc`): the callbacks only require a `'static` capture, never
    // `Send`, and `git2::Config` is neither `Send` nor `Sync`, so an `Arc`
    // would just trip `clippy::arc_with_non_send_sync`.
    let config = Rc::new(config);
    let slot: Arc<Mutex<Option<Captured>>> = Arc::default();
    let mut callbacks = RemoteCallbacks::new();

    let config_creds = Rc::clone(&config);
    let slot_creds = Arc::clone(&slot);
    let mut last_attempt: Option<LastAttempt> = None;
    callbacks.credentials(move |url, username_from_url, _allowed_types| {
        resolve_and_capture(
            &config_creds,
            &slot_creds,
            &mut last_attempt,
            url,
            username_from_url,
        )
    });

    let config_cert = Rc::clone(&config);
    callbacks.certificate_check(move |cert, hostname| {
        if let Some(hostkey) = cert.as_hostkey() {
            return check_ssh_hostkey(hostkey, hostname);
        }
        if ssl_no_verify(
            std::env::var("GIT_SSL_NO_VERIFY").ok().as_deref(),
            &config_cert,
            &format!("https://{hostname}"),
        ) {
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

/// Remember a credential the way git does after a successful transfer: run
/// every configured helper for `url` with the `store` verb — git's
/// client-side `approve` maps to the helper's `store` operation — feeding
/// it the username and password. A helper that fails, or that is missing,
/// is ignored (as in git). When a transport replays a challenge whose
/// credential was rejected, the credential callback runs the helpers with
/// the `erase` verb itself before resolving a new credential.
pub(crate) fn approve(config: &Config, url: &str, username: &str, password: &str) {
    store_or_erase(config, url, username, password, "store");
}

/// Run every configured helper for `url` with `verb` — `store` after a
/// successful transfer, `erase` when a credential is rejected — feeding it
/// the username and password. A helper that fails, or that is missing, is
/// ignored (as in git); with no helper configured this does nothing.
fn store_or_erase(config: &Config, url: &str, username: &str, password: &str, verb: &str) {
    let scope = scope_url(config, url);
    let parts = url_parts(&scope);
    for cmd in helper_commands(config, &scope) {
        let _ = run_helper_cmd(&cmd, &parts, Some(username), Some(password), verb);
    }
}

/// A configured authentication setup for one fetch or push: git-style
/// credential resolution as the credentials callback, a certificate check
/// honoring `GIT_SSL_NO_VERIFY` and `http.sslVerify` for https and
/// `~/.ssh/known_hosts` for ssh, and a record of the credential the
/// transfer used.
///
/// Install `callbacks` on `FetchOptions` or `PushOptions` with
/// `remote_callbacks`; once the transfer succeeds, read
/// [`Capture::resolved`] and pass the credential to [`approve`] so the
/// configured helpers remember it.
pub(crate) struct Auth {
    /// The callbacks; move them onto the fetch or push options.
    pub(crate) callbacks: RemoteCallbacks<'static>,
    /// The credential the transfer used; clone it before moving `callbacks`
    /// if the handle must outlive the move.
    pub(crate) capture: Capture,
}

/// The credential a transfer used: the transport `url` the credentials
/// callback was asked for, and the username/password pair it was resolved
/// with.
#[derive(Clone, Debug)]
pub(crate) struct Captured {
    /// The transport URL the credentials callback was asked for.
    pub(crate) url: String,
    /// The username the transfer used.
    pub(crate) username: String,
    /// The password the transfer used.
    pub(crate) password: String,
}

/// A shared handle to the credential a transfer used. It is `Clone`, so it
/// can be kept when `Auth::callbacks` is moved onto the fetch or push
/// options, and read afterwards.
#[derive(Clone, Debug)]
pub(crate) struct Capture {
    slot: Arc<Mutex<Option<Captured>>>,
}

impl Capture {
    /// The credential the transfer used — the last one the credentials
    /// callback resolved — or `None` when no username/password credential
    /// was resolved (an ssh-agent transfer, or a transfer that never asked
    /// for one).
    pub(crate) fn resolved(&self) -> Option<Captured> {
        self.slot.lock().ok()?.clone()
    }
}

/// Resolve the credential for `url` as the credentials callback does, and
/// record the username/password pair it carries (if any) for [`approve`].
///
/// `last_attempt` is the credential handed out for the challenge the
/// transport is replaying, if any. Both libgit2 transports re-invoke the
/// callback for a challenge that already failed — the ssh transport loops
/// while authentication keeps returning `GIT_EAUTH`, the http transport
/// replays after a 401 — so on a replay the rejected credential is erased
/// from the helpers and a new one resolved; if resolution hands back the
/// rejected credential again (for ssh, `None == None`), the callback fails
/// with an [`ErrorCode::Auth`] error instead of presenting the same,
/// deterministic credential forever.
fn resolve_and_capture(
    config: &Config,
    captured: &Mutex<Option<Captured>>,
    last_attempt: &mut Option<LastAttempt>,
    url: &str,
    username_from_url: Option<&str>,
) -> Result<Cred, Error> {
    let replay = last_attempt.as_ref().is_some_and(|last| {
        last.url == url && last.username_from_url.as_deref() == username_from_url
    });
    let rejected = if replay { last_attempt.take() } else { None };
    if let Some((username, password)) = rejected.as_ref().and_then(|last| last.userpass.as_ref()) {
        store_or_erase(config, url, username, password, "erase");
    }

    let resolved = resolve(config, url, username_from_url, !prompt_disabled()?)?;
    if replay
        && rejected
            .as_ref()
            .is_some_and(|last| last.userpass == resolved.userpass)
    {
        return Err(Error::new(
            ErrorCode::Auth,
            ErrorClass::Callback,
            format!(
                "authentication failed for '{url}': the credential was rejected \
                 and no further credential is available"
            ),
        ));
    }
    *last_attempt = Some(LastAttempt {
        url: url.to_string(),
        username_from_url: username_from_url.map(str::to_string),
        userpass: resolved.userpass.clone(),
    });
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

/// The credential for `url`, resolved in git's order of precedence, plus —
/// when it is a username/password pair — that pair, remembered so
/// [`approve`] can hand it to the helpers after a successful transfer.
fn resolve(
    config: &Config,
    url: &str,
    username_from_url: Option<&str>,
    may_prompt: bool,
) -> Result<Resolved, Error> {
    let scope = scope_url(config, url);

    if is_ssh(url) {
        // Git never credential-prompts for ssh: the credential comes from
        // the ssh-agent, addressed by the username in the URL.
        let username = username_from_url.ok_or_else(|| no_ssh_username(&scope))?;
        return Ok(Resolved {
            cred: Cred::ssh_key_from_agent(username)?,
            userpass: None,
        });
    }

    if !is_http(url) {
        // libgit2 only asks for credentials over http(s) and ssh, and git
        // resolves credentials for no other protocol.
        return Err(Error::new(
            ErrorCode::Auth,
            ErrorClass::Callback,
            format!(
                "no credential applies to '{url}': only http(s) and ssh URLs are authenticated"
            ),
        ));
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
struct Resolved {
    cred: Cred,
    userpass: Option<(String, String)>,
}

/// The credential handed out for one transport challenge: the challenge
/// itself — the URL and the username from it — and the username/password
/// pair handed out, if any.
struct LastAttempt {
    url: String,
    username_from_url: Option<String>,
    userpass: Option<(String, String)>,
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

/// The configuration levels to look for credentials at, most specific first:
/// the exact URL, then `protocol://host` (scp-like URLs as `ssh://host`).
///
/// TODO: git matches credential config with urlmatch — wildcards, partial
/// hosts, and every matching level applied in config order, last one wins —
/// whereas these bases cover only the exact URL and `proto://host`.
fn credential_bases(url: &str) -> Vec<String> {
    let mut bases = Vec::with_capacity(2);
    bases.push(url.to_string());
    if let Some((proto, host)) = proto_host(url) {
        bases.push(format!("{proto}://{host}"));
    }
    bases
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

/// Whether `url` uses http: the `http` or `https` scheme — the only
/// protocols git resolves credentials for, so the only ones that consult
/// credential configuration and helpers.
fn is_http(url: &str) -> bool {
    url.split_once("://").is_some_and(|(proto, _)| {
        proto.eq_ignore_ascii_case("http") || proto.eq_ignore_ascii_case("https")
    })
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
            commands.push(match &value {
                v if v.starts_with('!') => v[1..].to_string(),
                v if v.starts_with('/') || v.starts_with('\\') => v.to_string(),
                v => format!("git credential-{v}"),
            });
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

/// Whether the `GIT_TERMINAL_PROMPT` environment variable disables terminal
/// prompting, parsed as git's `git_env_bool` does: unset keeps prompting
/// enabled; empty, `false`, `no` or `off` disables it; `true`, `yes` or `on`
/// keeps it enabled; any other integer is truthy when nonzero; anything
/// else is a hard error, as in git.
pub fn prompt_disabled() -> Result<bool, Error> {
    let Some(value) = std::env::var("GIT_TERMINAL_PROMPT").ok() else {
        return Ok(false);
    };
    let disabled = match value.to_ascii_lowercase().as_str() {
        "" | "false" | "no" | "off" => true,
        "true" | "yes" | "on" => false,
        // git falls back to an integer parse: C `strtol` semantics —
        // leading whitespace allowed, trailing garbage rejected.
        _ => match value.trim_start().parse::<i64>() {
            Ok(number) => number == 0,
            Err(_) => {
                return Err(Error::new(
                    ErrorCode::User,
                    ErrorClass::Callback,
                    format!("bad boolean environment value '{value}' for 'GIT_TERMINAL_PROMPT'"),
                ));
            }
        },
    };
    Ok(disabled)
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
pub fn prompt_failed(err: dialoguer::Error) -> Error {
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
             (GIT_TERMINAL_PROMPT): set credential.username, or a credential.helper"
        ),
    )
}

/// The error returned for an ssh URL with no username in it: git never
/// credential-prompts for ssh, and the ssh-agent key is addressed by
/// username.
fn no_ssh_username(url: &str) -> Error {
    Error::new(
        ErrorCode::Auth,
        ErrorClass::Callback,
        format!(
            "no username for '{url}': ssh authentication uses an ssh-agent key \
             addressed by username, and the username must come from the URL"
        ),
    )
}

/// Whether TLS certificate verification should be skipped for `url`, given
/// `GIT_SSL_NO_VERIFY` (`Some` when set, `None` when unset): a defined
/// variable decides on its own — set to any value, even empty (as in git,
/// where the variable's mere presence is what counts); when it is unset,
/// `http.sslVerify` decides.
fn ssl_no_verify(env_value: Option<&str>, config: &Config, url: &str) -> bool {
    if env_value.is_some()
        || credential_bases(url).into_iter().any(|base| {
            config
                .get_bool(&format!("http.{base}.sslVerify"))
                .is_ok_and(|flag| !flag)
        })
    {
        return true;
    }
    config.get_bool("http.sslVerify").is_ok_and(|flag| !flag)
}

/// Check an ssh remote's host key against the known_hosts files, as git
/// does: a recorded key that matches passes, one that differs fails the
/// transfer without prompting, and an unknown host prompts to accept it —
/// unless prompting is disabled — and acceptance is recorded in
/// `~/.ssh/known_hosts`.
fn check_ssh_hostkey(
    hostkey: &CertHostkey<'_>,
    hostname: &str,
) -> Result<CertificateCheckStatus, Error> {
    let Some(blob) = hostkey.hostkey() else {
        return Err(Error::new(
            ErrorCode::Certificate,
            ErrorClass::Callback,
            format!("the transport did not provide the host key for '{hostname}'"),
        ));
    };
    match lookup_hostkey(&read_known_hosts(&known_hosts_files()), hostname, blob) {
        HostkeyVerdict::Match => Ok(CertificateCheckStatus::CertificateOk),
        HostkeyVerdict::Mismatch => Err(Error::new(
            ErrorCode::Certificate,
            ErrorClass::Callback,
            format!(
                "the host key for '{hostname}' does not match the one recorded in \
                 known_hosts; remove the stale entry with `ssh-keygen -R {hostname}` \
                 and try again"
            ),
        )),
        HostkeyVerdict::Unknown => {
            if prompt_disabled()? {
                return Err(Error::new(
                    ErrorCode::Certificate,
                    ErrorClass::Callback,
                    format!(
                        "the host key for '{hostname}' is not in known_hosts and \
                         terminal prompting is disabled (GIT_TERMINAL_PROMPT)"
                    ),
                ));
            }
            let fingerprint = format!(
                "SHA256:{}",
                base64_encode(&sha256(blob)).trim_end_matches('=')
            );
            let key_type = hostkey
                .hostkey_type()
                .map_or("Unknown", |key_type| key_type.short_name());
            let accept = dialoguer::Confirm::new()
                .with_prompt(format!(
                    "The authenticity of host '{hostname}' can't be established. \
                     {key_type} key fingerprint is {fingerprint}. \
                     Are you sure you want to continue connecting?"
                ))
                .default(false)
                .interact()
                .map_err(prompt_failed)?;
            if !accept {
                return Err(Error::new(
                    ErrorCode::Certificate,
                    ErrorClass::Callback,
                    format!("the host key for '{hostname}' was not accepted"),
                ));
            }
            record_hostkey(hostname, hostkey, blob);
            Ok(CertificateCheckStatus::CertificateOk)
        }
    }
}

/// Record an accepted host key as a plain entry in `~/.ssh/known_hosts`,
/// creating the directory when needed. A failure to record is warned about
/// and otherwise ignored — the transfer proceeds.
fn record_hostkey(hostname: &str, hostkey: &CertHostkey<'_>, blob: &[u8]) {
    let Some(path) = user_known_hosts() else {
        eprintln!("warning: no home directory, the host key for '{hostname}' was not recorded");
        return;
    };
    let Some(key_type) = hostkey.hostkey_type() else {
        eprintln!(
            "warning: the host key type for '{hostname}' is unknown, \
             the key was not recorded"
        );
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let entry = format!(
        "{} {} {}\n",
        hostname.to_lowercase(),
        key_type.name(),
        base64_encode(blob)
    );
    let appended = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| file.write_all(entry.as_bytes()));
    if let Err(err) = appended {
        eprintln!(
            "warning: could not record the host key for '{hostname}' in '{}': {err}",
            path.display()
        );
    }
}

/// The known_hosts files consulted for a host key: the user's, then the
/// system-wide one, as OpenSSH does.
fn known_hosts_files() -> Vec<PathBuf> {
    let mut files = Vec::with_capacity(2);
    if let Some(path) = user_known_hosts() {
        files.push(path);
    }
    files.push(PathBuf::from("/etc/ssh/ssh_known_hosts"));
    files
}

/// `~/.ssh/known_hosts`, when the home directory is known.
fn user_known_hosts() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".ssh").join("known_hosts"))
}

/// A parsed known_hosts entry: the host pattern field — possibly hashed,
/// possibly a comma-separated list — and the decoded key blob.
struct HostkeyEntry {
    pattern: String,
    blob: Vec<u8>,
}

/// Read the known_hosts files, skipping lines that are blank, comments,
/// markers, or do not parse.
fn read_known_hosts(files: &[PathBuf]) -> Vec<HostkeyEntry> {
    let mut entries = Vec::new();
    for file in files {
        let Ok(contents) = fs::read(file) else {
            continue;
        };
        for line in contents.split(|byte| *byte == b'\n') {
            if let Ok(line) = str::from_utf8(line) {
                entries.extend(parse_known_hosts_line(line));
            }
        }
    }
    entries
}

/// Parse one known_hosts line — `[marker ]hosts keytype base64blob` — into
/// an entry; `None` for blank lines, comments, marker lines (`@revoked`,
/// `@cert-authority`), and lines without a host, a key type, and a
/// decodable key blob.
fn parse_known_hosts_line(line: &str) -> Option<HostkeyEntry> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with('@') {
        return None;
    }
    let mut fields = line.split_whitespace();
    let pattern = fields.next()?.to_string();
    fields.next()?;
    let blob = base64_decode(fields.next()?)?;
    Some(HostkeyEntry { pattern, blob })
}

/// The outcome of matching a host key against the known_hosts entries: a
/// recorded key equal to the presented one, entries for the host without
/// it, or no entries for the host at all.
#[derive(Debug, PartialEq)]
enum HostkeyVerdict {
    Match,
    Mismatch,
    Unknown,
}

/// Match `blob` against the entries whose host pattern matches `hostname`
/// (compared case-insensitively, as OpenSSH does): a recorded key equal to
/// it is a [`HostkeyVerdict::Match`], host-matching entries without it are
/// a [`HostkeyVerdict::Mismatch`], and no host-matching entry is
/// [`HostkeyVerdict::Unknown`].
fn lookup_hostkey(entries: &[HostkeyEntry], hostname: &str, blob: &[u8]) -> HostkeyVerdict {
    let mut matched_host = false;
    for entry in entries {
        if !host_matches(&entry.pattern, hostname) {
            continue;
        }
        if entry.blob == blob {
            return HostkeyVerdict::Match;
        }
        matched_host = true;
    }
    if matched_host {
        HostkeyVerdict::Mismatch
    } else {
        HostkeyVerdict::Unknown
    }
}

/// Whether a known_hosts host pattern matches `hostname`, compared
/// case-insensitively. Hashed entries are compared by HMAC-SHA1 over the
/// lowercased hostname; plain entries by OpenSSH's pattern list.
fn host_matches(pattern: &str, hostname: &str) -> bool {
    let hostname = hostname.to_lowercase();
    match pattern.strip_prefix("|1|") {
        Some(hashed) => hashed_host_matches(hashed, &hostname),
        None => pattern_matches_list(pattern, &hostname),
    }
}

/// Whether a hashed host pattern — the `|1|salt|digest` form, salt and
/// digest both base64 — matches the lowercased `hostname`: the digest is
/// the HMAC-SHA1 of the hostname under the decoded salt, which must be 20
/// bytes, as OpenSSH writes it.
fn hashed_host_matches(hashed: &str, hostname: &str) -> bool {
    let Some((salt_b64, digest_b64)) = hashed.split_once('|') else {
        return false;
    };
    let Some(salt) = base64_decode(salt_b64) else {
        return false;
    };
    if salt.len() != 20 {
        return false;
    }
    digest_b64 == base64_encode(&hmac_sha1(&salt, hostname.as_bytes()))
}

/// Whether a comma-separated pattern list matches `hostname`, as OpenSSH's
/// `match_pattern_list` does: a negated (`!`) pattern that matches rejects
/// the hostname outright, otherwise a positive match accepts it. Each
/// pattern is matched case-insensitively, with a port stripped from it —
/// the transport reports no port, so `[host]:port` entries match
/// hostname-blind.
fn pattern_matches_list(patterns: &str, hostname: &str) -> bool {
    let mut matched = false;
    for raw in patterns.split(',') {
        let pattern = strip_port(raw).to_lowercase();
        if pattern.is_empty() {
            continue;
        }
        if let Some(negated) = pattern.strip_prefix('!') {
            if glob_match(negated, hostname) {
                return false;
            }
        } else if glob_match(&pattern, hostname) {
            matched = true;
        }
    }
    matched
}

/// Strip a port from a host pattern: `[host]:port` and `[addr]:port`
/// reduce to the bracketed part, a bare `[addr]` drops its brackets (the
/// hostname the transport reports never carries them), and `host:port`
/// reduces to the host.
fn strip_port(pattern: &str) -> &str {
    if let Some(inner) = pattern.strip_prefix('[') {
        return inner.split_once(']').map_or(pattern, |(inner, _)| inner);
    }
    pattern.split_once(':').map_or(pattern, |(host, _)| host)
}

/// Whether OpenSSH's `match_pattern` glob — `*` matches any run of
/// characters, `?` any one — matches `s`.
fn glob_match(pattern: &str, s: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let s: Vec<char> = s.chars().collect();
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < s.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == s[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, t));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|char| *char == '*')
}

/// SHA-1 of `data`, as OpenSSH hashes hostnames for hashed known_hosts
/// entries.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h = [
        0x67452301u32,
        0xefcdab89,
        0x98badcfe,
        0x10325476,
        0xc3d2e1f0,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, word) in w.into_iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut digest = [0u8; 20];
    for (slot, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        slot.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// SHA-256 of `data`, for the host-key fingerprint the accept prompt shows.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h = [
        0x6a09e667u32,
        0xbb67ae85,
        0x3c6ef372,
        0xa54ff53a,
        0x510e527f,
        0x9b05688c,
        0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());
    for block in message.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes(block[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for (i, word) in w.into_iter().enumerate() {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(value);
        }
    }
    let mut digest = [0u8; 32];
    for (slot, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        slot.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// HMAC-SHA1 of `data` under `key`, as OpenSSH's hashed known_hosts
/// entries are keyed.
fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        key_block[..20].copy_from_slice(&sha1(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = Vec::with_capacity(BLOCK + data.len());
    let mut opad = Vec::with_capacity(BLOCK + 20);
    for byte in key_block {
        ipad.push(byte ^ 0x36);
        opad.push(byte ^ 0x5c);
    }
    ipad.extend_from_slice(data);
    let inner = sha1(&ipad);
    opad.extend_from_slice(&inner);
    sha1(&opad)
}

/// The base64 alphabet known_hosts keys and salts use.
const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encode `data` as base64, with `=` padding, as known_hosts writes it.
fn base64_encode(data: &[u8]) -> String {
    let mut encoded = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let mut bits = 0u32;
        for (i, byte) in chunk.iter().enumerate() {
            bits |= u32::from(*byte) << (16 - 8 * i);
        }
        encoded.push(BASE64[(bits >> 18) as usize & 0x3f] as char);
        encoded.push(BASE64[(bits >> 12) as usize & 0x3f] as char);
        encoded.push(if chunk.len() > 1 {
            BASE64[(bits >> 6) as usize & 0x3f] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            BASE64[bits as usize & 0x3f] as char
        } else {
            '='
        });
    }
    encoded
}

/// Decode `encoded` from base64, as known_hosts stores keys and salts;
/// `None` for a character outside the alphabet. Padding ends the input.
fn base64_decode(encoded: &str) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(encoded.len() / 4 * 3);
    let mut bits = 0u32;
    let mut bits_left = 0;
    for byte in encoded.bytes() {
        if byte == b'=' {
            break;
        }
        bits = (bits << 6) | u32::from(b64_value(byte)?);
        bits_left += 6;
        if bits_left >= 8 {
            bits_left -= 8;
            decoded.push((bits >> bits_left) as u8);
        }
    }
    Some(decoded)
}

/// The 6-bit value of a base64 character, or `None` outside the alphabet.
fn b64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git2::{Config, ConfigLevel, CredentialType, ErrorCode};
    use std::path::Path;
    use std::sync::Mutex;

    const URL: &str = "https://example.com/repo.git";

    fn test_config(settings: &[(&str, &str)]) -> (Config, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::new().unwrap();
        config
            .add_file(&tmp.path().join("config"), ConfigLevel::App, false)
            .unwrap();
        for (key, value) in settings {
            config.set_str(key, value).unwrap();
        }
        (config, tmp)
    }

    fn helper_that_touches(marker: &Path, username: &str, password: Option<&str>) -> String {
        let mut body = format!("touch {}", marker.display());
        body.push_str(&format!("; echo username={username}"));
        if let Some(password) = password {
            body.push_str(&format!("; echo password={password}"));
        }
        // POSIX sh requires `;` or `&` before a closing `}` of a brace group.
        format!("!f() {{ {body}; }}; f")
    }

    fn helper_oracle(expected_username: &str) -> String {
        format!(
            "!f() {{ if grep -q '^username={expected_username}$'; then \
             echo username={expected_username}; echo password=oraclepassword; fi }}; f"
        )
    }

    fn test_config_raw(contents: &str) -> (Config, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config");
        std::fs::write(&path, contents).unwrap();
        let mut config = Config::new().unwrap();
        config.add_file(&path, ConfigLevel::App, false).unwrap();
        (config, tmp)
    }

    fn helper_recorder(out_dir: &Path) -> String {
        format!(
            "!f() {{ echo \"$1\" > {}; cat > {}; }}; f",
            out_dir.join("verb").display(),
            out_dir.join("stdin").display()
        )
    }

    fn helper_path_oracle(expect_path: Option<&str>) -> String {
        match expect_path {
            Some(path) => format!(
                "!f() {{ if grep -q '^path={path}$'; then \
                 echo username=oracleuser; echo password=oraclepassword; fi }}; f"
            ),
            None => {
                let s = "!f() { if ! grep -q '^path='; then \
                         echo username=oracleuser; echo password=oraclepassword; fi }; f";
                s.to_string()
            }
        }
    }

    fn assert_userpass(cred: &git2::Cred) {
        assert_eq!(
            cred.credtype(),
            CredentialType::USER_PASS_PLAINTEXT.bits(),
            "expected a username/password credential"
        );
    }

    fn assert_ssh_key(cred: &git2::Cred) {
        assert_eq!(
            cred.credtype(),
            CredentialType::SSH_KEY.bits(),
            "expected an ssh-agent key credential"
        );
    }

    #[test]
    fn helper_receives_exact_username_over_host() {
        let (config, _) = test_config(&[
            (
                "credential.https://example.com/repo.git.username",
                "exactuser",
            ),
            ("credential.https://example.com.username", "hostuser"),
            ("credential.useHttpPath", "true"),
            ("credential.helper", &helper_oracle("exactuser")),
        ]);

        let cred = resolve(&config, URL, None, false)
            .expect("the helper matched the exact-level username")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn helper_receives_host_username_fallback() {
        let (config, _) = test_config(&[
            ("credential.https://example.com.username", "hostuser"),
            ("credential.helper", &helper_oracle("hostuser")),
        ]);

        let cred = resolve(&config, URL, None, false)
            .expect("the helper matched the host-level username")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn helper_pair_is_used() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[(
            "credential.helper",
            &helper_that_touches(&marker, "helperuser", Some("helperpassword")),
        )]);

        let cred = resolve(&config, URL, None, false).unwrap().cred;
        assert_userpass(&cred);
        assert!(
            marker.exists(),
            "the helper must run when no pair is configured"
        );
    }

    #[test]
    fn helper_username_alone_falls_through() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[(
            "credential.helper",
            &helper_that_touches(&marker, "helperuser", None),
        )]);

        let err = resolve(&config, URL, None, false)
            .err()
            .expect("a username without a password is not a credential");
        assert_eq!(err.code(), ErrorCode::Auth);
        assert!(
            marker.exists(),
            "the helper ran and supplied only a username"
        );
    }

    #[test]
    fn no_credentials_when_prompting_disabled() {
        let (config, _) = test_config(&[]);

        let err = resolve(&config, URL, None, false)
            .err()
            .expect("no credentials and no prompting");
        assert_eq!(err.code(), ErrorCode::Auth);
        assert!(
            err.message().contains("GIT_TERMINAL_PROMPT"),
            "the error should point at the environment variable: {}",
            err.message()
        );
    }

    #[test]
    fn ssh_url_uses_agent_key() {
        let (config, _) = test_config(&[]);

        let cred = resolve(
            &config,
            "ssh://git@example.com/repo.git",
            Some("git"),
            false,
        )
        .unwrap()
        .cred;
        assert_ssh_key(&cred);
    }

    #[test]
    fn scp_like_url_uses_agent_key() {
        let (config, _) = test_config(&[]);

        let cred = resolve(
            &config,
            "git@example.com:gitkeeper/repo.git",
            Some("git"),
            false,
        )
        .unwrap()
        .cred;
        assert_ssh_key(&cred);
    }

    #[test]
    fn ssh_without_username_errors() {
        let (config, _) = test_config(&[]);

        // Git never credential-prompts for ssh, so the missing username is
        // an error whether or not prompting would otherwise be allowed.
        for may_prompt in [false, true] {
            let err = resolve(&config, "ssh://example.com/repo.git", None, may_prompt)
                .err()
                .expect("no username to authenticate with");
            assert_eq!(err.code(), ErrorCode::Auth);
        }
    }

    #[test]
    fn replayed_ssh_challenge_fails() {
        let (config, _) = test_config(&[]);
        let captured = Mutex::default();
        let mut last_attempt = None;

        resolve_and_capture(
            &config,
            &captured,
            &mut last_attempt,
            "ssh://git@example.com/repo.git",
            Some("git"),
        )
        .expect("the first attempt hands out the agent key");

        let err = resolve_and_capture(
            &config,
            &captured,
            &mut last_attempt,
            "ssh://git@example.com/repo.git",
            Some("git"),
        )
        .err()
        .expect("a replayed ssh challenge must fail with an authentication error");
        assert_eq!(err.code(), ErrorCode::Auth);
    }

    #[test]
    fn replayed_challenge_erases_the_rejected_credential() {
        let dir = tempfile::tempdir().unwrap();
        let password_file = dir.path().join("password");
        std::fs::write(&password_file, "first").unwrap();
        // The helper hands out the stored password, and `erase` replaces
        // it — the state a real store leaves behind after a rejection.
        let helper = format!(
            "!f() {{ if [ \"$1\" = erase ]; then echo second > {}; \
             else echo username=alice; echo password=$(cat {}); fi; }}; f",
            password_file.display(),
            password_file.display(),
        );
        let (config, _) = test_config(&[("credential.helper", &helper)]);
        let captured = Mutex::default();
        let mut last_attempt = None;

        resolve_and_capture(&config, &captured, &mut last_attempt, URL, None)
            .expect("the first attempt hands out the stored credential");
        resolve_and_capture(&config, &captured, &mut last_attempt, URL, None)
            .expect("the replay resolves the credential erase left behind");

        let captured = captured
            .lock()
            .unwrap()
            .clone()
            .expect("a userpass credential was captured");
        assert_eq!(captured.username, "alice");
        assert_eq!(
            captured.password, "second",
            "the rejected credential was erased and the new one handed out"
        );
    }

    #[test]
    fn replayed_challenge_with_a_static_helper_fails() {
        let (config, _) = test_config(&[(
            "credential.helper",
            "!f() { echo username=alice; echo password=s3cret; }; f",
        )]);
        let captured = Mutex::default();
        let mut last_attempt = None;

        resolve_and_capture(&config, &captured, &mut last_attempt, URL, None)
            .expect("the first attempt hands out the helper's credential");

        let err = resolve_and_capture(&config, &captured, &mut last_attempt, URL, None)
            .err()
            .expect("the same credential coming back must fail");
        assert_eq!(err.code(), ErrorCode::Auth);
    }

    #[test]
    fn https_url_with_user_and_port_is_not_scp_like() {
        let (config, _) = test_config(&[]);

        let err = resolve(
            &config,
            "https://user@example.com:443/repo.git",
            Some("user"),
            false,
        )
        .err()
        .expect("an https URL with a port must not be treated as scp-like/ssh");
        assert_eq!(err.code(), ErrorCode::Auth);
    }

    #[test]
    fn userless_scp_like_routes_to_agent() {
        let (config, _) = test_config(&[]);

        let cred = resolve(&config, "localhost:2022/repo.git", Some("git"), false)
            .expect("a userless scp-like URL must be treated as ssh")
            .cred;
        assert_ssh_key(&cred);
    }

    #[test]
    fn userless_scp_like_without_username_errors() {
        let (config, _) = test_config(&[]);

        let err = resolve(&config, "localhost:2022/repo.git", None, false)
            .err()
            .expect("no username and no prompting means no ssh credential");
        assert_eq!(err.code(), ErrorCode::Auth);
    }

    #[test]
    fn url_username_beats_configured_username_for_helper() {
        let (config, _) = test_config(&[
            ("credential.username", "configuser"),
            ("credential.helper", &helper_oracle("urluser")),
        ]);

        let cred = resolve(&config, URL, Some("urluser"), false)
            .expect("the helper received the URL-embedded username")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn approve_feeds_the_credential_to_the_helper() {
        let out = tempfile::tempdir().unwrap();
        let (config, _) = test_config(&[("credential.helper", &helper_recorder(out.path()))]);

        approve(&config, URL, "alice", "s3cret");

        assert_eq!(
            std::fs::read_to_string(out.path().join("verb")).unwrap(),
            "store\n"
        );
        let stdin = std::fs::read_to_string(out.path().join("stdin")).unwrap();
        for line in [
            "protocol=https",
            "host=example.com",
            "username=alice",
            "password=s3cret",
        ] {
            assert!(stdin.contains(&format!("{line}\n")), "{line} in: {stdin}");
        }
        assert!(
            !stdin.contains("path="),
            "the path is out of the scope by default: {stdin}"
        );
        assert!(
            stdin.ends_with('\n'),
            "the request is blank-line terminated: {stdin}"
        );

        let out = tempfile::tempdir().unwrap();
        let (config, _) = test_config(&[
            ("credential.useHttpPath", "true"),
            ("credential.helper", &helper_recorder(out.path())),
        ]);

        approve(&config, URL, "alice", "s3cret");

        let stdin = std::fs::read_to_string(out.path().join("stdin")).unwrap();
        assert!(
            stdin.contains("path=repo.git\n"),
            "the path is in the scope when useHttpPath is true: {stdin}"
        );
    }

    #[test]
    fn approve_is_a_noop_without_helpers() {
        let (config, _) = test_config(&[]);

        approve(&config, URL, "alice", "s3cret");
    }

    #[test]
    fn approve_runs_every_helper_and_ignores_failures() {
        let out = tempfile::tempdir().unwrap();
        let first = out.path().join("first-ran");
        let second = out.path().join("second-ran");
        // The helper values are quoted in the file: libgit2 truncates an
        // unquoted value at `;`, so the shell one-liners must be quoted to
        // survive the round trip (as `set_str` would do).
        let raw = format!(
            "[credential]\n\thelper = \"!f() {{ touch {first}; exit 1; }}; f\"\n\
             \thelper = \"!f() {{ touch {second}; }}; f\"\n",
            first = first.display(),
            second = second.display(),
        );
        let (config, _) = test_config_raw(&raw);

        approve(&config, URL, "alice", "s3cret");

        assert!(first.exists(), "the first helper ran");
        assert!(
            second.exists(),
            "a failing helper must not stop the remaining ones"
        );
    }

    #[test]
    fn multiple_helpers_are_tried_in_order() {
        let (config, _) = test_config_raw(
            "[credential]\n\thelper = !true\n\
             \thelper = \"!f() { echo username=second; echo password=secondpw; }; f\"\n",
        );

        let cred = resolve(&config, URL, None, false)
            .expect("the second helper supplies both parts")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn an_empty_helper_value_clears_the_list() {
        let out = tempfile::tempdir().unwrap();
        let first = out.path().join("first-ran");
        let after = out.path().join("after-ran");
        let raw = format!(
            "[credential]\n\
             \thelper = \"!f() {{ touch {first}; echo username=first; }}; f\"\n\
             \thelper =\n\
             \thelper = \"!f() {{ touch {after}; echo password=thirdpw; }}; f\"\n",
            first = first.display(),
            after = after.display(),
        );
        let (config, _) = test_config_raw(&raw);

        let err = resolve(&config, URL, None, false)
            .err()
            .expect("a username without a password is not a credential");
        assert_eq!(err.code(), ErrorCode::Auth);
        assert!(first.exists(), "a helper before the empty value ran");
        assert!(
            !after.exists(),
            "a helper after the empty value must not run"
        );
    }

    #[test]
    fn later_helpers_receive_the_accumulated_credential() {
        let out = tempfile::tempdir().unwrap();
        let second_stdin = out.path().join("second-stdin");
        let raw = format!(
            "[credential]\n\
             \thelper = \"!f() {{ echo password=secret; }}; f\"\n\
             \thelper = \"!f() {{ cat > {second_stdin}; echo username=second; }}; f\"\n",
            second_stdin = second_stdin.display(),
        );
        let (config, _) = test_config_raw(&raw);

        let cred = resolve(&config, URL, None, false)
            .expect("the helpers together supply both parts")
            .cred;
        assert_userpass(&cred);

        let captured = Mutex::default();
        let mut last_attempt = None;
        resolve_and_capture(&config, &captured, &mut last_attempt, URL, None)
            .expect("the helpers together supply both parts");
        let captured = captured
            .lock()
            .unwrap()
            .clone()
            .expect("a userpass credential was captured");
        assert_eq!(captured.username, "second");
        assert_eq!(captured.password, "secret");

        let stdin = std::fs::read_to_string(second_stdin).unwrap();
        assert!(
            stdin.contains("password=secret\n"),
            "the second helper received the accumulated password: {stdin}"
        );
    }

    #[test]
    fn ssl_no_verify_env_decides() {
        for value in ["1", "true", "", "0", "false", "banana"] {
            let (config, _) = test_config(&[]);
            assert!(
                ssl_no_verify(Some(value), &config, URL),
                "set to {value:?} must skip verification"
            );
        }

        let (config, _) = test_config(&[("http.sslVerify", "true")]);
        assert!(ssl_no_verify(Some("0"), &config, URL));

        let (config, _) = test_config(&[]);
        assert!(!ssl_no_verify(None, &config, URL));
    }

    #[test]
    fn ssl_no_verify_from_config() {
        let (config, _) = test_config(&[]);
        assert!(!ssl_no_verify(None, &config, URL));

        let (config, _) = test_config(&[("http.sslVerify", "true")]);
        assert!(!ssl_no_verify(None, &config, URL));

        let (config, _) = test_config(&[("http.https://example.com/repo.git.sslVerify", "false")]);
        assert!(ssl_no_verify(None, &config, "https://example.com/repo.git"));
        assert!(!ssl_no_verify(
            None,
            &config,
            "https://example.com/other.git"
        ));

        let (config, _) = test_config(&[("http.https://example.com.sslVerify", "false")]);
        assert!(ssl_no_verify(None, &config, "https://example.com/repo.git"));
        assert!(ssl_no_verify(
            None,
            &config,
            "https://example.com:8443/repo.git"
        ));
        assert!(!ssl_no_verify(
            None,
            &config,
            "https://other.example.com/repo.git"
        ));

        let (config, _) = test_config(&[("http.sslVerify", "false")]);
        assert!(ssl_no_verify(None, &config, URL));

        let (config, _) = test_config_raw("[http]\n\tsslVerify = banana\n");
        assert!(!ssl_no_verify(None, &config, URL));
    }

    #[test]
    fn use_http_path_defaults_to_false() {
        let (config, _) = test_config(&[("credential.helper", &helper_path_oracle(None))]);

        let cred = resolve(&config, URL, None, false)
            .expect("the helper saw no path= line on stdin")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn use_http_path_true_keeps_the_path() {
        let (config, _) = test_config(&[
            ("credential.useHttpPath", "true"),
            ("credential.helper", &helper_path_oracle(Some("repo.git"))),
        ]);

        let cred = resolve(&config, URL, None, false)
            .expect("the helper saw path=repo.git on stdin")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn use_http_path_false_strips_the_path() {
        let (config, _) = test_config(&[
            ("credential.useHttpPath", "false"),
            (
                "credential.https://example.com.helper",
                &helper_path_oracle(None),
            ),
        ]);

        let cred = resolve(&config, URL, None, false)
            .expect("the helper saw no path= line on stdin")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn use_http_path_true_at_the_url_level() {
        let (config, _) = test_config(&[
            ("credential.useHttpPath", "false"),
            (
                "credential.https://example.com/repo.git.useHttpPath",
                "true",
            ),
            (
                "credential.https://example.com.helper",
                &helper_path_oracle(None),
            ),
        ]);

        let err = resolve(&config, URL, None, false)
            .err()
            .expect("the no-path helper fails when the path is in scope");
        assert_eq!(err.code(), ErrorCode::Auth);

        let url = "https://example.com/other.git";
        let cred = resolve(&config, url, None, false)
            .expect("the path is out of scope for the other URL")
            .cred;
        assert_userpass(&cred);
    }

    #[test]
    fn git_urls_get_no_credential() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[(
            "credential.helper",
            &helper_that_touches(&marker, "helperuser", Some("helperpassword")),
        )]);

        let err = resolve(&config, "git://example.com/group/repo.git", None, false)
            .err()
            .expect("git:// URLs have no credential resolution");
        assert_eq!(err.code(), ErrorCode::Auth);
        assert!(!marker.exists(), "helpers do not run for git:// URLs");
    }

    #[test]
    fn scp_like_urls_do_not_run_helpers() {
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[(
            "credential.helper",
            &helper_that_touches(&marker, "helperuser", Some("helperpassword")),
        )]);

        let cred = resolve(
            &config,
            "git@example.com:gitkeeper/repo.git",
            Some("git"),
            false,
        )
        .expect("the ssh-agent supplies the credential")
        .cred;
        assert_ssh_key(&cred);
        assert!(!marker.exists(), "helpers do not run for ssh URLs");
    }

    #[test]
    fn capture_records_the_resolved_userpass() {
        let (config, _) = test_config(&[(
            "credential.helper",
            "!f() { echo username=hostuser; echo password=hostpassword; }; f",
        )]);
        let captured = Mutex::default();
        let mut last_attempt = None;

        let cred = resolve_and_capture(&config, &captured, &mut last_attempt, URL, None).unwrap();
        assert_userpass(&cred);

        let captured = captured
            .lock()
            .unwrap()
            .clone()
            .expect("a userpass credential was captured");
        assert_eq!(captured.url, URL);
        assert_eq!(captured.username, "hostuser");
        assert_eq!(captured.password, "hostpassword");
    }

    #[test]
    fn capture_stays_empty_for_ssh_credentials() {
        let (config, _) = test_config(&[]);
        let captured = Mutex::default();
        let mut last_attempt = None;

        let cred = resolve_and_capture(
            &config,
            &captured,
            &mut last_attempt,
            "ssh://git@example.com/repo.git",
            Some("git"),
        )
        .unwrap();
        assert_ssh_key(&cred);
        assert!(
            captured.lock().unwrap().is_none(),
            "an ssh credential has nothing to approve"
        );
    }

    #[test]
    fn auth_starts_with_no_captured_credential() {
        let (config, _) = test_config(&[]);

        let auth = remote_callbacks(config);
        assert!(auth.capture.resolved().is_none());
    }

    fn to_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn known_hosts_lines_parse() {
        let entry = parse_known_hosts_line("example.com ssh-rsa aGVsbG8=").unwrap();
        assert_eq!(entry.pattern, "example.com");
        assert_eq!(entry.blob, b"hello");

        for line in [
            "",
            "   ",
            "# a comment",
            "@revoked example.com ssh-rsa aGVsbG8=",
            "@cert-authority *.example.com ssh-rsa aGVsbG8=",
            "example.com",
            "example.com ssh-rsa",
            "example.com ssh-rsa not-base64!",
        ] {
            assert!(
                parse_known_hosts_line(line).is_none(),
                "{line:?} must be skipped"
            );
        }
    }

    #[test]
    fn known_hosts_lookup_verdicts() {
        let entries = vec![HostkeyEntry {
            pattern: "example.com".to_string(),
            blob: b"the key".to_vec(),
        }];
        assert_eq!(
            lookup_hostkey(&entries, "example.com", b"the key"),
            HostkeyVerdict::Match
        );
        assert_eq!(
            lookup_hostkey(&entries, "example.com", b"other"),
            HostkeyVerdict::Mismatch
        );
        assert_eq!(
            lookup_hostkey(&entries, "other.com", b"the key"),
            HostkeyVerdict::Unknown
        );
        assert_eq!(
            lookup_hostkey(&[], "example.com", b"the key"),
            HostkeyVerdict::Unknown
        );
    }

    #[test]
    fn hashed_known_hosts_entries() {
        // Vectors generated with a fixed salt, bytes 0x00..=0x13.
        let salt = "AAECAwQFBgcICQoLDA0ODxAREhM=";
        let entries = vec![
            HostkeyEntry {
                pattern: format!("|1|{salt}|nnUK16ANsXd3hL31YfAkGOluSjU="),
                blob: b"the key".to_vec(),
            },
            HostkeyEntry {
                pattern: format!("|1|{salt}|vzGmECfdWVVqfNcSfrJJxMT1JFk="),
                blob: b"the key".to_vec(),
            },
        ];
        assert_eq!(
            lookup_hostkey(&entries, "example.com", b"the key"),
            HostkeyVerdict::Match
        );
        // Matching is case-insensitive, as OpenSSH does it.
        assert_eq!(
            lookup_hostkey(&entries, "EXAMPLE.COM", b"the key"),
            HostkeyVerdict::Match
        );
        assert_eq!(
            lookup_hostkey(&entries, "example.com", b"other"),
            HostkeyVerdict::Mismatch
        );
        assert_eq!(
            lookup_hostkey(&entries, "other.com", b"the key"),
            HostkeyVerdict::Match
        );
        assert_eq!(
            lookup_hostkey(&entries, "other.org", b"the key"),
            HostkeyVerdict::Unknown
        );

        // A salt that is not 20 bytes never matches, as OpenSSH's
        // `extract_salt` requires.
        let short_salt = base64_encode(&[0u8; 19]);
        assert!(!host_matches(
            &format!("|1|{short_salt}|nnUK16ANsXd3hL31YfAkGOluSjU="),
            "example.com"
        ));
    }

    #[test]
    fn pattern_lists_and_negation() {
        assert!(pattern_matches_list("*.example.com", "www.example.com"));
        assert!(!pattern_matches_list("*.example.com", "example.org"));
        assert!(pattern_matches_list("example.com", "example.com"));
        assert!(pattern_matches_list("www?.example.com", "www1.example.com"));
        assert!(!pattern_matches_list("www?.example.com", "www.example.com"));
        // A negated pattern beats a positive one, as in OpenSSH.
        assert!(!pattern_matches_list(
            "!bad.example.com,*.example.com",
            "bad.example.com"
        ));
        assert!(pattern_matches_list(
            "!bad.example.com,*.example.com",
            "good.example.com"
        ));
        // Case-insensitive, and port entries match hostname-blind.
        assert!(pattern_matches_list("EXAMPLE.COM", "example.com"));
        assert!(pattern_matches_list("[example.com]:2222", "example.com"));
    }

    #[test]
    fn strip_port_variants() {
        assert_eq!(strip_port("host"), "host");
        assert_eq!(strip_port("host:2222"), "host");
        assert_eq!(strip_port("[host]:2222"), "host");
        assert_eq!(strip_port("[::1]"), "::1");
        assert_eq!(strip_port("[::1]:22"), "::1");
        assert_eq!(strip_port("["), "[");
    }

    #[test]
    fn glob_star_and_question() {
        assert!(glob_match("*", ""));
        assert!(glob_match("ex*le", "example"));
        assert!(glob_match("*e", "example"));
        assert!(!glob_match("*x", "example"));
        assert!(glob_match("ex?mple", "example"));
        assert!(!glob_match("ex??mple", "example"));
        assert!(!glob_match("example", "example.org"));
    }

    #[test]
    fn hash_and_base64_vectors() {
        assert_eq!(
            to_hex(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            to_hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            to_hex(&sha1(&[b'a'; 100])),
            "7f9000257a4918d7072655ea468540cdcbd42e0c"
        );
        assert_eq!(
            to_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            to_hex(&sha256(&[b'a'; 200])),
            "c2a908d98f5df987ade41b5fce213067efbcc21ef2240212a41e54b5e7c28ae5"
        );
        // RFC 2202 cases 1 and 6 — the second has a key over the block size.
        assert_eq!(
            to_hex(&hmac_sha1(b"Jefe", b"what do ya want for nothing?")),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
        assert_eq!(
            to_hex(&hmac_sha1(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "90d0dace1c1bdc957339307803160335bde6df2b"
        );

        assert_eq!(base64_encode(b"abc"), "YWJj");
        assert_eq!(base64_encode(&[0u8; 20]), "AAAAAAAAAAAAAAAAAAAAAAAAAAA=");
        assert_eq!(base64_decode("YWJj").unwrap(), b"abc");
        assert_eq!(
            base64_decode("AAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap().len(),
            20
        );
        assert!(base64_decode("not base64!").is_none());
        for len in 0..=40 {
            let data: Vec<u8> = (0..len).collect();
            assert_eq!(base64_decode(&base64_encode(&data)).unwrap(), data);
        }
    }
}
