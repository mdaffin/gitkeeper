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
}
