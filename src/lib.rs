//! Manage stacked branches across the gitkeeper worktrees of a git repository:
//! discover a repository, create and enumerate its worktrees, and track each
//! branch's parent and remote sync state.

mod gitkeeper;
mod worktree;
pub use gitkeeper::{GitKeeper, cancel_update_on_ctrl_c, cancelled};
pub use worktree::{ManagedWorktrees, Worktree};
pub(crate) mod auth;
pub use auth::{prompt_disabled, prompt_failed};

use git2::Repository;
type Result<T> = std::result::Result<T, git2::Error>;

/// How a local branch compares with its copy on a remote — the equivalent of
/// `git rev-list --left-right --count <branch>...<remote>/<branch>`, as
/// reported by [`GitKeeper::sync_status`] and [`Worktree::sync_status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchState {
    /// The remote has no branch with this name, so the branch has not been
    /// pushed.
    NotPushed,
    /// The branch exists on the remote, with `ahead` local commits the remote
    /// does not have and `behind` remote commits the local branch does not.
    AheadBehind { ahead: usize, behind: usize },
}

impl BranchState {
    /// Whether the branch is fully in sync with its remote copy: everything
    /// local has been pushed and the remote has nothing new.
    pub fn is_in_sync(&self) -> bool {
        matches!(
            self,
            BranchState::AheadBehind {
                ahead: 0,
                behind: 0
            }
        )
    }
}

/// Compare `branch` with `refs/remotes/{remote}/{branch}`: how many commits
/// each side has that the other does not.
///
/// `None` when the local branch does not exist (e.g. a detached `HEAD` has no
/// branch to compare); [`BranchState::NotPushed`] when the branch exists
/// locally but the remote has no branch with that name.
fn branch_state(repo: &Repository, branch: &str, remote: &str) -> Result<Option<BranchState>> {
    let local = match repo.refname_to_id(&format!("refs/heads/{branch}")) {
        Ok(oid) => oid,
        Err(_) => return Ok(None),
    };
    let remote_id = match repo.refname_to_id(&format!("refs/remotes/{remote}/{branch}")) {
        Ok(oid) => oid,
        // The branch exists locally but the remote has no copy of it.
        Err(_) => return Ok(Some(BranchState::NotPushed)),
    };
    // Each side counts the commits reachable from itself but not the other,
    // like `git rev-list --left-right --count`.
    let mut walk = repo.revwalk()?;
    walk.push(local)?;
    walk.hide(remote_id)?;
    let ahead = walk.count();

    let mut walk = repo.revwalk()?;
    walk.push(remote_id)?;
    walk.hide(local)?;
    let behind = walk.count();

    Ok(Some(BranchState::AheadBehind { ahead, behind }))
}

/// What [`GitKeeper::pull`] did to the current branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    /// The branch already contained everything from the remote.
    UpToDate,
    /// The branch was rebased onto `{remote}/{branch}`.
    Updated {
        /// The branch that was updated.
        branch: String,
        /// The remote it was updated from.
        remote: String,
        /// Commits skipped because their patches are already upstream.
        skipped_commits: usize,
        /// Commits dropped after conflicting, because the pull's conflict
        /// handler said to drop them; always 0 without one.
        dropped_commits: usize,
    },
}

/// A commit a pull could not apply cleanly, what the conflict handler is
/// asked about. Returning `true` drops the commit and continues, like
/// `git rebase --skip`; declining — or a handler error — stops the pull,
/// which restores the branch and fails with the conflict named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullConflict {
    /// The conflicting commit's short id.
    pub commit: String,
    /// The conflicting commit's summary line.
    pub summary: String,
    /// The paths that conflict.
    pub paths: Vec<String>,
}

/// What [`GitKeeper::reparent`] did to a stacked branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReparentOutcome {
    /// The new parent branch name as recorded, or `None` when the branch was
    /// reparented onto the default branch (no `gk-parent` recorded — the
    /// representation a branch created without `--from` has).
    pub parent: Option<String>,
    /// The branches whose history was rebuilt, parent-first: the reparented
    /// branch itself followed by its descendants in depth-first order. Empty
    /// when the rebuild was skipped (`no_update`).
    pub rebuilt: Vec<String>,
}

/// What [`GitKeeper::update`] did: the pull of the default branch, then every
/// gitkeeper-managed branch rebuilt onto its (moved) parent, skipped, pruned,
/// or failed.
#[derive(Debug)]
pub struct UpdateOutcome {
    /// The pull of the default branch from the remote.
    pub pull: PullOutcome,
    /// The branches whose history was rebuilt onto their parent's new tip,
    /// parent-first.
    pub updated: Vec<String>,
    /// The branches whose parent has not moved, so rebuilding would only
    /// rewrite shas; skipped.
    pub up_to_date: Vec<String>,
    /// The branches `--prune` removed because they hold no commits of their
    /// own — already empty, or emptied by the rebuild with everything they
    /// held now in their parent's history. Their children were reparented
    /// onto their parent. The default branch is never pruned. Empty without
    /// `prune`.
    pub pruned: Vec<String>,
    /// The branches that could not be rebuilt, or could not be pruned after
    /// rebuilding, each with the error reported for it. A failed branch's
    /// descendants are not rebuilt either and are listed here too. The failed
    /// branches keep the history they had — one that fails to be pruned keeps
    /// its rebuilt history.
    pub failed: Vec<(String, git2::Error)>,
}

/// Resolve the default remote of a repository.
///
/// The signals consulted, in order:
///
/// 1. `branch.<branch>.remote` — the branch's upstream (when `branch` is given).
/// 2. `remote.pushDefault` — git's explicit default remote.
/// 3. A remote with a `refs/remotes/<name>/HEAD` ref, as set by `git clone`
///    or `git remote set-head`; `origin` wins when several have one.
/// 4. The sole remote, when there is exactly one.
///
/// Fails with [`git2::ErrorCode::NotFound`] when none of the signals applies.
fn default_remote(repo: &Repository, branch: Option<&str>) -> Result<String> {
    if let Some(branch) = branch {
        let key = format!("branch.{branch}.remote");
        if let Ok(name) = repo.config()?.get_string(&key) {
            return Ok(name);
        }
    }
    if let Ok(name) = repo.config()?.get_string("remote.pushDefault") {
        return Ok(name);
    }
    let remotes: Vec<String> = repo
        .remotes()?
        .iter()
        .filter_map(|name| name.ok().flatten())
        .map(str::to_string)
        .collect();
    let with_head: Vec<&String> = remotes
        .iter()
        .filter(|name| {
            repo.refname_to_id(&format!("refs/remotes/{name}/HEAD"))
                .is_ok()
        })
        .collect();
    if let Some(name) = with_head.iter().find(|name| **name == "origin") {
        return Ok(name.to_string());
    }
    if with_head.len() == 1 {
        return Ok(with_head[0].to_string());
    }
    if remotes.len() == 1 {
        return Ok(remotes[0].clone());
    }
    Err(git2::Error::new(
        git2::ErrorCode::NotFound,
        git2::ErrorClass::Config,
        "no default remote found: add a remote, set its default branch \
         (`git remote set-head <remote> <branch>`), or set `remote.pushDefault`",
    ))
}

/// Status options matching `git status --porcelain`: modified and untracked
/// files are reported, but ignored files are not.
///
/// `Repository::statuses(None)` — the tempting default — reports ignored
/// files too, and the initialized default omits untracked ones, so neither
/// matches `git status`.
fn porcelain_status_options() -> git2::StatusOptions {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true);
    opts.include_ignored(false);
    opts.recurse_untracked_dirs(true);
    opts
}

#[cfg(test)]
mod testutil;
