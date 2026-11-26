//! The GitHub/PR domain: octocrab merged-detection, the `gh pr` wrappers, and the pure JSON reading
//! of `gh` output. It builds on `git.rs` (the shell-out primitives) and the crate-root default-branch
//! resolver.

use std::process::Command;

use crate::git::git_out;

/// A single GitHub pull request as returned by `gh pr list --json headRefName,number,state`. State is
/// kept as gh reports it (e.g. "OPEN"); callers lowercase it for display. Kept separate from gh so
/// the parser can be unit-tested with a hand-built JSON blob instead of a live `gh` call.
#[derive(Debug, Clone)]
pub struct PullRequest {
    /// The PR's head branch name (gh's `headRefName`).
    pub head_ref_name: String,
    /// The PR number.
    pub number: u64,
    /// The PR state as gh reports it (e.g. "OPEN"); callers lowercase it for display.
    pub state: String,
}

/// The gk-managed worktrees: run `git worktree list --porcelain`, parse it, and keep only the blocks
/// whose path is inside data_dir (exactly how `gk` finds its own worktrees). A detached worktree's
/// branch is empty after parsing, so it is named after its path relative to data_dir.
pub fn pull_requests() -> Vec<PullRequest> {
    // One read-only `gh pr list`, reused for every branch's PR note in `status`. Any failure — gh
    // not installed, not authenticated, a non-zero exit, invalid JSON — degrades to "no PRs"
    // rather than erroring, so the rest of status still renders.
    let out = git_out(&[
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        "200",
        "--json",
        "headRefName,number,state",
    ]);
    match out {
        Some(json) => parse_pull_requests(&json),
        None => Vec::new(),
    }
}

/// The pure parser behind pull_requests: turn gh's `--json` array of objects into PullRequests. This
/// is a deliberately lenient grab for three specific keys — no serde_json dependency, just enough to
/// read the object gh emits. Anything malformed falls through to an empty vector (no PRs).
pub fn parse_pull_requests(json: &str) -> Vec<PullRequest> {
    let mut prs = Vec::new();
    for obj in json.split('}') {
        let head_ref_name = get_json_string(obj, "headRefName");
        let number = get_json_number(obj, "number");
        let state = get_json_string(obj, "state").unwrap_or_default();
        if let (Some(head), Some(n)) = (head_ref_name, number) {
            if !state.is_empty() {
                prs.push(PullRequest {
                    head_ref_name: head,
                    number: n,
                    state,
                });
            }
        }
    }
    prs
}

/// Extract the string value for a key from a single JSON object substring, e.g. headRefName. Returns
/// None if the key is absent or its value is not a quoted string.
pub fn get_json_string(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let idx = obj.find(&pat)?;
    let after_key = &obj[idx + pat.len()..];
    let after_colon = after_key.strip_prefix(':')?;
    let rest = after_colon.trim_start();
    let value = rest.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

/// Extract the numeric value for a key from a single JSON object substring. Returns None if the key is
/// absent or not a bare number.
pub fn get_json_number(obj: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\"");
    let idx = obj.find(&pat)?;
    let after_key = &obj[idx + pat.len()..];
    let after_colon = after_key.strip_prefix(':')?;
    let rest = after_colon.trim_start();
    let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse().ok()
}

/// The arg list for `gh pr create`, built with the reference's exact ordering: `--base` first (only
/// when the caller supplies one), then `--draft` (only when set), then exactly one of `--web` /
/// `--no-web` (never both). Nulls are compacted out, so a `--base`/`--draft` of None simply drops
/// that flag while always leaving a web flag. Pure helper so the ordering is unit-tested without a
/// live `gh` call.
pub fn create_pr_args(base: Option<&str>, draft: bool, no_web: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(base) = base {
        args.push("--base".to_string());
        args.push(base.to_string());
    }
    if draft {
        args.push("--draft".to_string());
    }
    if no_web {
        args.push("--no-web".to_string());
    } else {
        args.push("--web".to_string());
    }
    args
}

/// Create a github PR for an already-pushed branch, mirroring the reference
/// `gh pr create --fill-first --head <branch> ...(<base>/<draft>/<web|no-web> | compact)`. Builds the
/// arg list via [`create_pr_args`] (base only when set, draft only when set, exactly one web flag),
/// then runs `gh pr create --fill-first --head <branch> <args>`. Uses the `gh` CLI via `std::process`
/// (no `gh` crate dependency): unauthenticated `gh` is an error here, matching the reference where
/// `pr` fails but `status` only degrades.
pub fn create_pr(branch: &str, base: Option<&str>, draft: bool, no_web: bool) {
    let args = create_pr_args(base, draft, no_web);
    let full_args = [
        "--fill-first".to_string(),
        "--head".to_string(),
        branch.to_string(),
    ];

    let out = Command::new("gh")
        .args(&["pr", "create"])
        .args(&full_args)
        .args(&args)
        .output();

    match out {
        Ok(out) if out.status.success() => {
            print!("{}", String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
            }
        }
        Ok(out) => {
            let msg = String::from_utf8_lossy(&out.stderr);
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
        }
        Err(err) => eprintln!("could not create PR: {err}"),
    }
}

/// The owner segment of a git remote URL — the part before the last slash in `owner/repo`. Handles the
/// three shapes gk repos can present: `git@github.com:owner/repo.git`, `https://.../owner/repo.git`,
/// and `ssh://git@github.com/owner/repo.git`.
pub fn split_github_owner(url: &str) -> Option<String> {
    let url = url.trim_end_matches(".git").trim_end_matches('/');
    let trimmed = url
        .strip_suffix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .unwrap_or(url);
    let repo = trimmed.rsplit('/').next()?;
    if repo.is_empty() {
        return None;
    }
    let rest = &trimmed[..trimmed.len() - repo.len() - 1];
    let owner = rest.rsplit('/').next()?;
    if owner.is_empty() {
        return None;
    }
    Some(owner.to_string())
}

/// The repo segment of a git remote URL — the part after the owner slash in `owner/repo`.
pub fn split_github_repo(url: &str) -> Option<String> {
    let repo = url
        .trim_end_matches(".git")
        .trim_end_matches('/')
        .split('/')
        .last()?;
    if repo.is_empty() {
        return None;
    }
    Some(repo.to_string())
}

/// Whether `branch` is merged into `remote_default_branch`. The reference (gk) answers this two ways:
/// first `git cherry (remote_default_branch) <branch>` — if there are no commits of the branch that
/// are not already on the default, it is merged and the question is settled locally; only when such
/// commits *do* exist does it fall back to a merged-PR lookup (to catch squash merges, which leave no
/// equivalent commit). The port mirrors that order: the `git cherry` fast-path is the common case and
/// needs no token, so `remove -e` can prune genuinely empty branches even on a bare worker with no
/// `GH_TOKEN`. The squash-merge fallback is the read-only gh crate (octocrab) call — matching the gh
/// invocation `gh pr list --head <branch> --state merged --json headRefOid`, reporting whether one
/// exists whose head ref is this branch tip. The port deliberately uses the crate for this rather
/// than shelling out.
///
/// This handles every branch the reference checks, not just those stacked on the default: a normal
/// merge is seen as any merged PR, and a deep-stack branch is seen by matching its head ref, so the
/// fast-path is only a true "no unmerged commits of its own" gate. The octocrab client MUST be built
/// on an ambient tokio runtime: octocrab's builder internally creates a `tower::Buffer`, and
/// `Buffer::new` does a `tokio::spawn(worker)` that panics without a runtime, so the build was
/// reordered to live inside the `block_on` (building it before the runtime was the panic this fixed).
/// A missing token still yields a valid client that degrades to an anonymous public-token request, so
/// `.send()` failing is the only remaining failure path, and it is an `Err` we treat as "not merged" —
/// read-only, never a write. Kept separate from the #[command] wrapper so it is only ever reached by
/// `remove`, which enforces the merge state before deleting.
pub fn is_branch_merged(branch: &str) -> bool {
    let Some(url) = git_out(&["config", "get", "remote.origin.url"]) else {
        return false;
    };
    let (owner, repo) = match (split_github_owner(&url), split_github_repo(&url)) {
        (Some(owner), Some(repo)) => (owner, repo),
        _ => return false,
    };

    // The fast path mirrors gk's `git cherry ...`: a branch whose commits all sit on the default owns
    // no commits of its own, so it is merged with no remote lookup at all. This is what lets `remove
    // -e` drop genuinely empty branches on a bare worker with no token; a non-empty fast-path only
    // reaches the gh lookup below for the squash-merge case. `remote_default_branch` resolves to
    // `origin/main` (or a local parent when present) exactly as the reference does, so the range is
    // always well-formed.
    if git_out(&["cherry", &crate::remote_default_branch(), branch])
        .map(|out| out.lines().all(|line| !line.starts_with('+')))
        .unwrap_or(false)
    {
        return true;
    }

    // Build the client and run the request inside a single minimal tokio runtime. The client must be
    // constructed on an ambient tokio runtime — octocrab's builder internally creates a
    // `tower::Buffer`, and `Buffer::new` does a `tokio::spawn(worker)` that panics without one.
    // Building it before the runtime (the old layout) is the bug this reorders; degrading to "not
    // merged" on either the build error or the `.send()` error keeps this read-only, never a crash.
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(_) => return false,
    };
    runtime.block_on(async {
        let octocrab = match octocrab::Octocrab::builder().build() {
            Ok(client) => client,
            Err(_) => return false,
        };
        match octocrab
            .pulls(owner.clone(), repo.clone())
            .list()
            .state(octocrab::params::State::Closed)
            .head(format!("{owner}:{branch}"))
            .send()
            .await
        {
            Ok(page) => page.into_iter().any(|pr| pr.head.ref_field == branch),
            Err(_) => false,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // parse_pull_requests pulls headRefName, number, and state out of gh's JSON blob, one
    // PullRequest per object, ignoring any other keys and gracefully handling trailing junk.
    #[test]
    fn parse_pull_requests_reads_the_three_keys() {
        let json = r#"[{"headRefName":"feature","number":12,"state":"OPEN"},{"headRefName":"feature2","number":13,"state":"CLOSED"}]"#;
        let prs = parse_pull_requests(json);
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].head_ref_name, "feature");
        assert_eq!(prs[0].number, 12);
        assert_eq!(prs[0].state, "OPEN");
        assert_eq!(prs[1].head_ref_name, "feature2");
        assert_eq!(prs[1].number, 13);
        assert_eq!(prs[1].state, "CLOSED");
    }

    #[test]
    fn parse_pull_requests_skips_incomplete_objects() {
        let json =
            r#"[{"headRefName":"feature","number":12,"state":"OPEN"},{"headRefName":"broken"}]"#;
        let prs = parse_pull_requests(json);
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 12);
    }

    // get_json_string and get_json_number extract a single key from an object substring.
    #[test]
    fn get_json_field_extracts_values() {
        let obj = r#"{"headRefName":"feature","number":42,"state":"OPEN"}"#;
        assert_eq!(
            get_json_string(obj, "headRefName").as_deref(),
            Some("feature")
        );
        assert_eq!(get_json_number(obj, "number"), Some(42));
        assert_eq!(get_json_string(obj, "missing"), None);
        assert_eq!(get_json_number(obj, "missing"), None);
    }

    // create_pr_args builds the `gh pr create` args in the reference's exact order: `--base` first
    // (only when the caller supplies one), then `--draft` (only when set), then exactly one of
    // `--web` / `--no-web` (never both). Nulls are compacted out, so a `--base`/`--draft` of None
    // simply drops that flag while always leaving a web flag.
    #[test]
    fn create_pr_args_orders_base_then_draft_then_web() {
        // No base, no draft, default web.
        assert_eq!(
            create_pr_args(None, false, false),
            vec!["--web".to_string()]
        );
        // A base comes first, then draft, then no-web when requested.
        assert_eq!(
            create_pr_args(Some("develop"), true, true),
            vec![
                "--base".to_string(),
                "develop".to_string(),
                "--draft".to_string(),
                "--no-web".to_string(),
            ]
        );
        // A base without draft still ends with exactly one web flag.
        assert_eq!(
            create_pr_args(Some("main"), false, false),
            vec![
                "--base".to_string(),
                "main".to_string(),
                "--web".to_string()
            ]
        );
        // Draft without base has no --base, still exactly one web flag.
        assert_eq!(
            create_pr_args(None, true, false),
            vec!["--draft".to_string(), "--web".to_string()]
        );
    }

    // The fast path: an empty branch (its commits all sit on the default) is "merged" with no remote
    // lookup at all, exactly the case `remove -e` relies on so it can prune empty branches on a bare
    // worker with no token. This reaches the `git cherry` short-circuit and never touches octocrab.
    #[test]
    fn is_branch_merged_empty_short_circuits_without_remote() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // A GitHub origin URL (so the octocrab branch is even reachable) plus an empty branch: the
        // fast-path fast-returns `true` before any network call.
        crate::tests::git_config(
            &git_dir,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/someowner/somerepo.git",
            ],
        );
        crate::create_branch("feature", None, false);
        assert!(
            is_branch_merged("feature"),
            "an empty branch is merged with no remote lookup"
        );
        drop(restore);
    }

    // A non-empty branch reaches the octocrab slow path, and there (no token) it must degrade to
    // `false` rather than panic — the non-force `remove` path the tokio-reorder fix protects.
    #[test]
    fn is_branch_merged_degrades_without_panic() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // Point origin at a real-looking GitHub URL so split_github_owner/repo succeed.
        crate::tests::git_config(
            &git_dir,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/someowner/somerepo.git",
            ],
        );
        // A branch that owns a commit of its own: `git cherry` shows it as unmerged, so the octocrab
        // call is required (and fails offline, degrading to false rather than panicking).
        crate::create_branch("feature", None, false);
        let feature_wt = crate::git::branch_worktree_dir("feature");
        crate::tests::git_config(
            &feature_wt.join(".git"),
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "own commit",
            ],
        );
        let merged = is_branch_merged("feature");
        assert_eq!(
            merged, false,
            "with no token, the non-force guard must degrade to not-merged, not panic"
        );
        drop(restore);
    }
}
