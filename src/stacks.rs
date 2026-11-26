//! The stacked-branch graph domain: the `gk-parent`/`gk-parent-base` config keys, the
//! parent/depth/descendant walks over the stacked graph, and branch + worktree creation with the
//! stacked metadata. It builds on `git.rs` (the shell-out primitives) and the crate-root
//! default-branch resolver.

use std::fmt;

use crate::git::{git_config_get, git_out};

/// Errors reported by the branch helpers: no worktree for the branch, an empty branch name, or a
/// `gk-parent` cycle in the stacked-branch chain.
#[derive(Debug)]
pub enum GitKeeperError {
    /// The requested branch has no matching gk-managed worktree.
    NotFound(String),
    /// The user provided no branch name (an empty or whitespace-only trimmed input).
    Empty(String),
    /// A branch's `gk-parent` chain contains a cycle.
    Cycle(String),
}

impl fmt::Display for GitKeeperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitKeeperError::NotFound(msg) => write!(f, "{}", msg),
            GitKeeperError::Empty(msg) => write!(f, "{}", msg),
            GitKeeperError::Cycle(msg) => write!(f, "{}", msg),
        }
    }
}

/// The pure helper behind default_branch: resolve `refs/remotes/<remote>/HEAD` to its branch name,
/// e.g. `origin/main` — exactly `git symbolic-ref "refs/remotes/<remote>/HEAD" --short`. Kept separate
/// from the #[command] wrapper so it can be unit-tested against a hand-built symbolic-ref value
/// (returns whatever that call would print, no git run here).
pub fn resolve_default_branch(remote: &str) -> String {
    // The bare tracking name of the remote's default branch — e.g. `main`, not `origin/main` — the
    // exact output of gk's `main default-branch` (`git symbolic-ref refs/remotes/remote/HEAD` with
    // the `refs/remotes/remote/` prefix stripped). This is a display/label value: the `status`
    // header, the `default-branch` command output, `update`'s `upstream` name (re-prefixed to
    // `remote/{upstream}` = `origin/main` before its range is built), and `rebase`'s default pull
    // ref. A stack-based range, a `git cherry`/`git log` base, or a `git worktree add` base needs the
    // `origin/main` shape instead; those callers use `remote_default_branch`, not this.
    // The empty-string fallback only fires when no remote HEAD is configured; anything else would
    // re-prefix to a bogus `origin/origin` ref, so it fails loudly instead of masking the misconfig.
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    match git_out(&["symbolic-ref", &head_ref]) {
        Some(full) => {
            let prefix = format!("refs/remotes/{remote}/");
            full.trim_start_matches(&prefix).trim().to_string()
        }
        None => String::new(),
    }
}

/// The branch a stacked branch was created from, or `None` if it is based on the default branch.
pub fn branch_parent(branch: &str) -> Option<String> {
    git_config_get(&format!("branch.{}.gk-parent", branch))
}

/// The commit the stacked branch was last rebuilt against (the branch's own commits start here), or
/// `None` if unset.
pub fn branch_parent_base(branch: &str) -> Option<String> {
    git_config_get(&format!("branch.{}.gk-parent-base", branch))
}

/// The ref to compare/rebase a stacked branch against: the local parent if it exists as a branch,
/// else `origin/<parent>` — mirrors the script exactly. `None` if the branch is not stacked.
pub fn parent_ref(branch: &str) -> Option<String> {
    let parent = branch_parent(branch)?;
    if git_out(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{}", parent),
    ])
    .is_some()
    {
        Some(parent)
    } else {
        Some(format!("origin/{}", parent))
    }
}
