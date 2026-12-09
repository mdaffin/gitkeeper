//! Manage stacked branches across the gitkeeper worktrees of a git repository:
//! discover a repository, create and enumerate its worktrees, and track each
//! branch's parent and remote sync state.

pub mod auth;
pub mod color;

#[cfg(test)]
mod testutil;
use crate::auth::{approve, remote_callbacks};
use git2::Repository;
use std::path::{Path, PathBuf};
type Result<T> = std::result::Result<T, git2::Error>;

/// Wrap an [`std::io::Error`] in a [`git2::Error`], since this module's
/// functions report git2 errors uniformly.
fn io_err_to_git2(err: std::io::Error) -> git2::Error {
    git2::Error::new(
        git2::ErrorCode::GenericError,
        git2::ErrorClass::Os,
        err.to_string(),
    )
}

/// An error gitkeeper reports to the user: a [`git2::Error`] whose message is
/// written in red when the stderr terminal supports colors.
///
/// Commands return this so their failures stand out from the data they print;
/// any [`git2::Error`] converts into it with `?` or `.into()`.
#[derive(Debug)]
pub struct Error(git2::Error);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // defcmd reports errors with the alternate Display (`{:#}`), so the
        // detailed form gets the same treatment as the plain one.
        let message = if f.alternate() {
            format!("{:#}", self.0)
        } else {
            self.0.to_string()
        };
        write!(f, "{}", color::red_stderr(message))
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

impl From<git2::Error> for Error {
    fn from(error: git2::Error) -> Self {
        Error(error)
    }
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

/// The config key holding the parent branch name of `branch`. The branch
/// name goes into the key verbatim — a name containing `/` is stored
/// unchanged; only _worktree_ names have `/` replaced by `-`.
fn parent_key(branch: &str) -> String {
    format!("branch.{branch}.gk-parent")
}

/// The config key holding the base commit of `branch`; the branch name goes
/// in verbatim, as for [`parent_key`].
fn base_commit_key(branch: &str) -> String {
    format!("branch.{branch}.gk-base-commit")
}

/// Delete `key` from `config`, tolerating its absence: libgit2 reports
/// `GIT_ENOTFOUND` for a key that does not exist, and unsetting something
/// that is already unset is a no-op rather than an error.
fn remove_key_tolerating_missing(config: &mut git2::Config, key: &str) -> Result<()> {
    match config.remove(key) {
        Ok(()) => Ok(()),
        Err(err) if err.code() == git2::ErrorCode::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Handle to a git repository and its gitkeeper-managed worktrees.
pub struct GitKeeper {
    inner: Repository,
}

/// A gitkeeper-managed worktree: the [`git2::Worktree`] and the
/// repository checked out in it.
pub struct Worktree {
    worktree: git2::Worktree,
    repo: git2::Repository,
}

impl GitKeeper {
    /// Discover the repository containing `path` (walking up to the root) and wrap it.
    pub fn discover(path: impl AsRef<Path>) -> Result<GitKeeper> {
        Ok(GitKeeper {
            inner: Repository::discover(path)?,
        })
    }

    /// Directory holding this repo's managed worktrees: `.git/gitkeeper` for a
    /// normal repo, or the parent repo's equivalent when in a worktree.
    pub fn data_dir(&self) -> PathBuf {
        self.inner.commondir().join("gitkeeper")
    }

    /// The name of the branch `HEAD` points at, or `"HEAD"` when detached.
    pub fn current_branch(&self) -> Result<String> {
        let head = self.inner.head()?;
        Ok(head.shorthand()?.to_string())
    }

    /// Whether the current worktree has uncommitted changes or untracked files
    /// — the equivalent of `git status --porcelain` being non-empty.
    ///
    /// Ignored files do not count, just as `git status` does not list them.
    pub fn is_dirty(&self) -> Result<bool> {
        Ok(!self
            .inner
            .statuses(Some(&mut porcelain_status_options()))?
            .is_empty())
    }

    /// How the current branch compares with its copy on `remote`.
    ///
    /// `None` when `HEAD` is detached or unborn (there is no branch to
    /// compare), otherwise [`BranchState::NotPushed`] when the remote has no
    /// branch with the current branch's name, or the ahead/behind counts when
    /// it does.
    pub fn sync_status(&self, remote: &str) -> Result<Option<BranchState>> {
        let head = match self.inner.head() {
            Ok(head) if head.is_branch() => head,
            _ => return Ok(None),
        };
        let branch = head.shorthand()?.to_string();
        branch_state(&self.inner, &branch, remote)
    }

    /// The default remote for the current branch.
    ///
    /// Considers the current branch's upstream (`branch.<name>.remote`)
    /// first, then the same repository-level signals as
    /// [`Worktree::default_remote`]. A detached or unborn `HEAD` has no
    /// branch, so the lookup starts from the repository-level signals.
    pub fn default_remote(&self) -> Result<String> {
        let head = match self.inner.head() {
            Ok(head) => head,
            Err(err) => {
                if matches!(
                    err.code(),
                    git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
                ) {
                    return default_remote(&self.inner, None);
                } else {
                    return Err(err);
                }
            }
        };
        let branch = if head.is_branch() {
            Some(head.shorthand()?.to_string())
        } else {
            None
        };
        default_remote(&self.inner, branch.as_deref())
    }

    /// Resolve a branch name to a full refname, local branch first.
    ///
    /// `name` is a branch name, not a revision: a sha, `HEAD~1`, or a full
    /// refname is not accepted. The local branch wins over a remote branch
    /// of the same name; otherwise the branch of that name on the default
    /// remote is used (`refs/remotes/<remote>/<name>` where `<remote>` is
    /// [`Self::default_remote`]).
    ///
    /// Fails with [`git2::ErrorCode::NotFound`] when neither a local nor a
    /// remote branch with this name exists.
    fn resolve_branch_ref(&self, name: &str) -> Result<String> {
        let local = format!("refs/heads/{name}");
        // Any error means "no such branch", not just NotFound: a malformed
        // name must not leak a different error code.
        if self.inner.refname_to_id(&local).is_ok() {
            return Ok(local);
        }
        let remote = format!("refs/remotes/{}/{}", self.default_remote()?, name);
        if self.inner.refname_to_id(&remote).is_ok() {
            return Ok(remote);
        }
        Err(git2::Error::new(
            git2::ErrorCode::NotFound,
            git2::ErrorClass::Reference,
            format!("no branch `{name}`: looked for {local} and {remote}"),
        ))
    }

    /// The full refname of the branch `branch` is stacked on, or `None` when no
    /// parent is recorded for it — the case for a branch based on the default
    /// branch.
    ///
    /// A recorded parent is a branch name, resolved local-then-remote exactly
    /// like [`Self::create`]'s `from`: the local branch of that name wins, and
    /// otherwise the branch of the same name on the default remote
    /// ([`Self::default_remote`]) is used.
    ///
    /// Fails with [`git2::ErrorCode::NotFound`] when the recorded parent
    /// exists nowhere; the error names the branch, the missing parent, and
    /// points at `gk reparent`.
    pub fn parent_ref(&self, branch: &str) -> Result<Option<String>> {
        let Some(parent) = self.parent(branch)? else {
            return Ok(None);
        };
        match self.resolve_branch_ref(&parent) {
            Ok(reference) => Ok(Some(reference)),
            Err(err) if err.code() == git2::ErrorCode::NotFound => Err(git2::Error::new(
                git2::ErrorCode::NotFound,
                git2::ErrorClass::Reference,
                format!(
                    "branch `{branch}` is stacked on `{parent}`, which could not be found as a local branch or on the default remote; use `gk reparent` to point it at a branch that does exist"
                ),
            )),
            Err(err) => Err(err),
        }
    }

    /// The managed branches stacked directly on `branch`, sorted by name.
    ///
    /// A branch with no children — or one that is not managed at all, having
    /// no worktree and no recorded parent — yields an empty `Vec` rather than
    /// an error.
    ///
    /// Only direct children are returned, not grandchildren: a branch stacked
    /// on one of `branch`'s children is not included.
    pub fn children(&self, branch: &str) -> Result<Vec<String>> {
        let mut children = Vec::new();
        for worktree in self.managed_worktrees()? {
            let worktree = worktree?;
            // The worktree's name is the branch name with `/` replaced by `-`,
            // so the config key cannot be derived from it; the checked-out
            // branch's name is the branch name the key uses.
            let checked_out = match worktree.branch() {
                Ok(branch) => branch,
                // A detached (or unborn) worktree has no branch to look up.
                Err(err)
                    if matches!(
                        err.code(),
                        git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let Some(name) = checked_out.name()? else {
                // A branch with no name has nothing to look up.
                continue;
            };
            // `parent` reads the repository's local config, the same file
            // every worktree shares.
            if self.parent(name)?.as_deref() == Some(branch) {
                children.push(name.to_string());
            }
        }
        // Worktree iteration order is not guaranteed stable, so sort by branch
        // name for a deterministic result.
        children.sort();
        Ok(children)
    }

    /// Remove the managed branch `branch`, then reparent its children onto
    /// the branch's own parent.
    ///
    /// The removed branch's recorded parent is read, and its children
    /// enumerated, before the removal — once the worktree is pruned and the
    /// branch deleted, both are gone. After a successful removal each child's
    /// `gk-parent` is set to the removed branch's parent, or unset when the
    /// removed branch had none, so the child falls back to the default branch.
    /// The child's `gk-base-commit` is kept: it is a bookmark in the child's
    /// own history and stays valid across a reparent.
    ///
    /// A failed removal — a dirty worktree without `force`, or no managed
    /// worktree — leaves the children's metadata untouched.
    pub fn remove_and_reparent(&self, branch: &str, force: bool) -> Result<()> {
        // Read before the removal: `Worktree::remove` deletes the branch and
        // with it the `branch.<name>.gk-parent` key, and once the worktree is
        // pruned the branch is no longer anyone's child.
        let parent = self.parent(branch)?;
        let children = self.children(branch)?;
        let worktree_name = branch.replace('/', "-");
        self.managed_worktree(&worktree_name)?.remove(force)?;
        for child in children {
            self.set_parent(&child, parent.as_deref())?;
        }
        Ok(())
    }

    /// Create a new branch and a gitkeeper-managed worktree for it.
    ///
    /// The branch `name` is created based on `from` and checked out in a
    /// worktree under [`Self::data_dir`], with `/` in the name replaced by
    /// `-`. `from` is a branch name, not an arbitrary revision: it resolves
    /// to the local branch of that name if it exists, and otherwise to the
    /// branch of the same name on the default remote; with `None`, the base
    /// is the default remote's default branch (`refs/remotes/<remote>/HEAD`
    /// where `<remote>` is [`Self::default_remote`]).
    ///
    /// Records `branch.<name>.gk-base-commit` for the new branch, and
    /// `branch.<name>.gk-parent` when `from` is given, in the repository's
    /// local config. With `force`, an existing branch is replaced and an
    /// existing worktree is reused: its branch and working tree are reset to
    /// the base reference and the recorded metadata is updated to match.
    /// Without `force`, an existing branch or worktree is an error.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let gk = GitKeeper::discover(".")?;
    /// // `feature`, based on the default remote's default branch.
    /// gk.create("feature", None, false)?;
    /// // `feature/child`, stacked directly on `feature`.
    /// gk.create("feature/child", Some("feature"), false)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn create(&self, name: &str, from: Option<&str>, force: bool) -> Result<Worktree> {
        let worktree_name = name.replace("/", "-");
        let path = self.data_dir().join(&worktree_name);

        let reference = match from {
            Some(from) => self.resolve_branch_ref(from)?,
            None => format!("refs/remotes/{}/HEAD", self.default_remote()?),
        };

        let base_commit = self.inner.revparse_single(&reference)?.peel_to_commit()?;

        if force {
            match self.managed_worktree(&worktree_name) {
                Ok(worktree) => {
                    worktree.hard_reset_to(&reference)?;
                    // The branch's base has changed, so rewrite both keys:
                    // the parent set or cleared per `from`, and the new base
                    // commit in place of the stale bookmark.
                    self.set_parent(name, from)?;
                    self.set_base_commit(name, base_commit.id())?;
                    return Ok(worktree);
                }
                Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                Err(err) => return Err(err),
            };
        }

        // Remember whether we created a new branch, so that if the worktree then
        // fails to be created we roll the branch back instead of leaving it
        // orphaned. A branch that already existed (only possible with `force`)
        // is intentionally left as-is.
        let new_branch = self
            .inner
            .find_branch(name, git2::BranchType::Local)
            .is_err();
        let branch_ref = self
            .inner
            .branch(name, &base_commit, force)?
            .into_reference();

        let result = (|| {
            std::fs::create_dir_all(self.data_dir()).map_err(io_err_to_git2)?;

            let mut options = git2::WorktreeAddOptions::new();
            options.reference(Some(&branch_ref));
            let worktree = self.inner.worktree(&worktree_name, &path, Some(&options))?;
            Worktree::open(worktree)
        })();

        match result {
            Ok(worktree) => {
                // Record the parent metadata only once the worktree exists,
                // so a failed worktree creation cannot leave orphaned keys
                // behind on the rollback path below.
                self.set_parent(name, from)?;
                self.set_base_commit(name, base_commit.id())?;
                Ok(worktree)
            }
            Err(err) => {
                if new_branch {
                    // Best-effort cleanup; the original error is what we report.
                    let _ = self
                        .inner
                        .find_branch(name, git2::BranchType::Local)
                        .and_then(|mut b| b.delete());
                }
                Err(err)
            }
        }
    }

    /// Load a worktree by name.
    ///
    /// Fails with [`git2::ErrorCode::NotFound`] when no worktree has this
    /// name.
    pub fn managed_worktree(&self, name: &str) -> Result<Worktree> {
        let worktree = self.inner.find_worktree(name)?;
        Worktree::open(worktree)
    }

    /// Iterate over this repo's gitkeeper-managed worktrees (those checked out
    /// under [`Self::data_dir`]); other worktrees are filtered out.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// # let gk = GitKeeper::discover(".")?;
    /// for worktree in gk.managed_worktrees()? {
    ///     let worktree = worktree?;
    ///     println!("{}", worktree.name()?.unwrap_or_default());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn managed_worktrees<'repo>(&'repo self) -> Result<ManagedWorktrees<'repo>> {
        let names = self.inner.worktrees()?;
        let len = names.len();
        Ok(ManagedWorktrees {
            repo: &self.inner,
            data_dir: self.data_dir(),
            names,
            len,
            pos: 0,
        })
    }

    /// Iterator over commits reachable from `to` but not from `from` — the
    /// equivalent of `git log <from>..<to>`.
    ///
    /// `from` and `to` must be full refnames (e.g. `refs/heads/main`,
    /// `HEAD`), not revision syntax like `HEAD~3` or shorthand branch names.
    pub fn commits_in_range<'repo>(
        &'repo self,
        from: &str,
        to: &str,
    ) -> Result<impl Iterator<Item = Result<git2::Commit<'repo>>>> {
        let from = self.inner.refname_to_id(from)?;
        let to = self.inner.refname_to_id(to)?;
        let mut walk = self.inner.revwalk()?;
        walk.push(to)?;
        walk.hide(from)?;
        Ok(walk.map(move |oid| self.inner.find_commit(oid?)))
    }

    /// The name of the branch `branch` is stacked on, from the config key
    /// `branch.<name>.gk-parent`, or `None` when no parent is recorded —
    /// which is the case for a branch based on the default branch.
    pub fn parent(&self, branch: &str) -> Result<Option<String>> {
        let config = self.inner.config()?;
        match config.get_string(&parent_key(branch)) {
            Ok(parent) => Ok(Some(parent)),
            Err(err) if err.code() == git2::ErrorCode::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Record `parent` as the branch `branch` is stacked on, under the config
    /// key `branch.<name>.gk-parent`, overwriting any previous value. `None`
    /// unsets the key; unsetting a branch that has no parent is a no-op.
    pub fn set_parent(&self, branch: &str, parent: Option<&str>) -> Result<()> {
        let mut config = self.inner.config()?;
        match parent {
            Some(parent) => config.set_str(&parent_key(branch), parent),
            None => remove_key_tolerating_missing(&mut config, &parent_key(branch)),
        }
    }

    /// The commit `branch` was based on, from the config key
    /// `branch.<name>.gk-base-commit`, or `None` when no base commit is
    /// recorded.
    ///
    /// The stored value is a bookmark in _this_ branch's own history, marking
    /// where its own commits start — the commit the branch was actually based
    /// on — not the parent's current tip. The branch's own commits are
    /// exactly `gk-base-commit..branch`, and the bookmark survives the parent
    /// being rewritten. A stored value that is not a valid commit oid is an
    /// error, not `None`: a corrupt bookmark must not masquerade as "unset".
    pub fn base_commit(&self, branch: &str) -> Result<Option<git2::Oid>> {
        let config = self.inner.config()?;
        let key = base_commit_key(branch);
        let value = match config.get_string(&key) {
            Ok(value) => value,
            Err(err) if err.code() == git2::ErrorCode::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        git2::Oid::from_str(&value).map(Some).map_err(|_| {
            git2::Error::new(
                git2::ErrorCode::Invalid,
                git2::ErrorClass::Config,
                format!("{branch}: {key} is not a valid commit oid: {value}"),
            )
        })
    }

    /// Record `oid` as the commit `branch` was based on, under the config key
    /// `branch.<name>.gk-base-commit`, overwriting any previous value.
    pub fn set_base_commit(&self, branch: &str, oid: git2::Oid) -> Result<()> {
        let mut config = self.inner.config()?;
        config.set_str(&base_commit_key(branch), &oid.to_string())
    }

    /// Remove both parent-metadata keys of `branch` (`gk-parent` and
    /// `gk-base-commit`). A no-op when the branch has neither.
    pub fn clear_parent_metadata(&self, branch: &str) -> Result<()> {
        let mut config = self.inner.config()?;
        remove_key_tolerating_missing(&mut config, &parent_key(branch))?;
        remove_key_tolerating_missing(&mut config, &base_commit_key(branch))
    }

    /// Update the current branch from `remote` by rebasing the local commits
    /// on top of `refs/remotes/{remote}/{branch}` — the equivalent of
    /// `git pull --rebase --autostash`.
    ///
    /// Uncommitted changes to tracked files are stashed before the rebase and
    /// popped back afterwards; untracked and ignored files are left in place.
    ///
    /// This updates only the branch `HEAD` points at. A detached `HEAD` has
    /// no branch to update and is an error, as is a branch with no upstream
    /// on `remote`.
    ///
    /// When a rebased commit cannot be applied cleanly, the rebase is
    /// aborted, the branch, index, and working tree are restored to their
    /// state before the call (including any stashed changes), and the
    /// original error is returned.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let mut gk = GitKeeper::discover(".")?;
    /// gk.pull("origin")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn pull(&mut self, remote: &str) -> Result<()> {
        let head = self.inner.head()?;
        if !head.is_branch() {
            return Err(git2::Error::new(
                git2::ErrorCode::Invalid,
                git2::ErrorClass::Reference,
                "cannot pull on a detached HEAD: there is no branch to update",
            ));
        }
        let branch = head.shorthand()?.to_string();
        let head_id = head.peel_to_commit()?.id();
        drop(head);

        let remote_name = remote;
        let mut remote = self.inner.find_remote(remote_name)?;
        let auth = remote_callbacks(self.inner.config()?);
        let mut fetch = git2::FetchOptions::new();
        fetch.remote_callbacks(auth.callbacks);
        remote.fetch::<&str>(&[], Some(&mut fetch), None)?;
        drop(remote);
        if let Some(credential) = auth.capture.resolved() {
            approve(
                &self.inner.config()?,
                &credential.url,
                &credential.username,
                &credential.password,
            );
        }

        let upstream = self
            .inner
            .refname_to_id(&format!("refs/remotes/{remote_name}/{branch}"))
            .map_err(|err| {
                if err.code() == git2::ErrorCode::NotFound {
                    git2::Error::new(
                        git2::ErrorCode::NotFound,
                        git2::ErrorClass::Reference,
                        format!("no upstream branch: {remote_name}/{branch} does not exist"),
                    )
                } else {
                    err
                }
            })?;

        if head_id == upstream || self.inner.merge_base(head_id, upstream)? == upstream {
            println!("{}", color::cyan("already up to date"));
            return Ok(());
        }

        let mut stashed = false;
        let keep = git2::Status::WT_NEW.union(git2::Status::IGNORED);
        let dirty = self
            .inner
            .statuses(None)?
            .iter()
            .any(|entry| !entry.status().difference(keep).is_empty());
        if dirty {
            self.inner
                .stash_save2(&self.inner.signature()?, None, None)?;
            stashed = true;
        }

        let head_ref = self.inner.find_reference(&format!("refs/heads/{branch}"))?;
        let head_commit = self.inner.reference_to_annotated_commit(&head_ref)?;
        drop(head_ref);
        let upstream_commit = self.inner.find_annotated_commit(upstream)?;
        let result = Self::run_rebase(&self.inner, head_commit, upstream_commit);

        match result {
            Ok(()) => {
                if stashed && let Err(err) = self.inner.stash_pop(0, None) {
                    return Err(git2::Error::new(
                        git2::ErrorCode::GenericError,
                        git2::ErrorClass::Stash,
                        format!(
                            "updated {branch} but could not restore the stashed changes \
                                 (they remain in the stash list): {err}"
                        ),
                    ));
                }

                println!(
                    "{}",
                    color::green(format!("updated {branch} from {remote_name}/{branch}"))
                );
                Ok(())
            }
            Err(err) => {
                // The rebase was already aborted inside `run_rebase`, so the
                // branch and worktree are back at the original head. Restore
                // the stashed changes (best-effort).
                if stashed {
                    let _ = self.inner.stash_pop(0, None);
                }
                Err(err)
            }
        }
    }

    /// Run a rebase moving `head_commit` onto `upstream_commit`, committing
    /// each rebased operation in turn. On any failure the rebase is aborted
    /// and the original error is returned.
    ///
    /// The annotated commits are passed by value: libgit2 copies what it needs
    /// into the new rebase, so they (and their borrows of the repository)
    /// drop when this function returns, releasing the repository before the
    /// caller mutates it for the stash.
    fn run_rebase<'repo>(
        repo: &'repo Repository,
        head_commit: git2::AnnotatedCommit<'repo>,
        upstream_commit: git2::AnnotatedCommit<'repo>,
    ) -> Result<()> {
        let mut rebase = repo.rebase(
            Some(&head_commit),
            Some(&upstream_commit),
            Some(&upstream_commit),
            Some(&mut git2::RebaseOptions::new()),
        )?;

        let committer = repo.signature()?;
        let finished = (|| {
            while let Some(op) = rebase.next() {
                // `RebaseOperation` borrows the rebase, so read what we need
                // out of it before committing the patch.
                let is_exec = op?.kind() == Some(git2::RebaseOperationType::Exec);
                if !is_exec {
                    rebase.commit(None, &committer, None)?;
                }
            }
            rebase.finish(None)
        })();

        if finished.is_err() {
            // Explicitly abort: dropping the rebase does not clean up its
            // state.
            let _ = rebase.abort();
        }
        finished
    }
}

impl Worktree {
    /// Open the repository for the given worktree.
    fn open(worktree: git2::Worktree) -> Result<Worktree> {
        let repo = git2::Repository::open_from_worktree(&worktree)?;
        Ok(Worktree { repo, worktree })
    }

    /// The name of the worktree, or `None` if it has no name.
    pub fn name(&self) -> Result<Option<&str>> {
        self.worktree.name()
    }

    /// The path to the worktree.
    pub fn path(&self) -> &Path {
        self.worktree.path()
    }

    /// The branch the worktree has checked out.
    ///
    /// Fails when the worktree is on a detached `HEAD`, which has no local
    /// branch.
    pub fn branch(&self) -> Result<git2::Branch<'_>> {
        self.repo
            .find_branch(self.repo.head()?.shorthand()?, git2::BranchType::Local)
    }

    /// The default remote for the branch this worktree has checked out.
    ///
    /// Considers the branch's upstream (`branch.<name>.remote`) first, then
    /// `remote.pushDefault`, a remote with a `refs/remotes/<name>/HEAD` ref
    /// (set by `git clone` or `git remote set-head`), and the sole remote
    /// when there is exactly one. Fails with [`git2::ErrorCode::NotFound`]
    /// when none applies.
    ///
    /// A detached worktree has no branch, so the lookup starts from the
    /// repository-level signals.
    pub fn default_remote(&self) -> Result<String> {
        let branch = match self.branch() {
            Ok(branch) => branch.name()?.map(str::to_string),
            // A detached (or unborn) worktree has no branch to look up.
            Err(err)
                if matches!(
                    err.code(),
                    git2::ErrorCode::NotFound | git2::ErrorCode::UnbornBranch
                ) =>
            {
                None
            }
            Err(err) => return Err(err),
        };
        default_remote(&self.repo, branch.as_deref())
    }

    /// Whether the worktree has uncommitted changes or untracked files — the
    /// equivalent of `git status --porcelain` being non-empty.
    ///
    /// Ignored files do not count, just as `git status` does not list them.
    pub fn is_dirty(&self) -> Result<bool> {
        Ok(!self
            .repo
            .statuses(Some(&mut porcelain_status_options()))?
            .is_empty())
    }

    /// How the branch this worktree is checked out on compares with its copy
    /// on `remote`.
    ///
    /// `None` when the worktree is on a detached `HEAD` (there is no branch to
    /// compare), otherwise the same states as [`GitKeeper::sync_status`].
    pub fn sync_status(&self, remote: &str) -> Result<Option<BranchState>> {
        let branch = match self.branch() {
            // `name()` borrows the temporary branch, so convert to an owned
            // String inside the arm.
            Ok(branch) => branch.name()?.map(str::to_string),
            // A detached worktree has no branch to compare.
            Err(err) if err.code() == git2::ErrorCode::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let Some(branch) = branch else {
            return Ok(None);
        };
        branch_state(&self.repo, &branch, remote)
    }

    /// Reset this worktree's branch to point at `reference` and restore the
    /// index and working tree to match it — the equivalent of
    /// `git reset --hard <ref>`.
    ///
    /// Untracked and ignored files are left alone.
    pub fn hard_reset_to(&self, reference: &str) -> Result<()> {
        let commit = self.repo.revparse_single(reference)?.peel_to_commit()?;
        self.repo
            .reset(commit.as_object(), git2::ResetType::Hard, None)
    }

    /// Cherry-pick the given commits onto this worktree, in the order given.
    ///
    /// Each commit is applied to the worktree and then committed on top of
    /// the current `HEAD`, reusing the commit's original message and author;
    /// the committer is taken from the environment. A pick that results in
    /// no changes (e.g. the commit is already applied) is skipped rather than
    /// creating an empty commit.
    ///
    /// Returns the ids of the new commits, in the order they were created.
    /// When a pick fails, the branch, index, and working tree are restored
    /// to their state before the call, discarding the picks already made,
    /// and the original error is returned.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let gk = GitKeeper::discover(".")?;
    /// let wt = gk.managed_worktree("feature")?;
    /// // Pick main's tip onto this worktree's branch.
    /// let picked = wt.cherry_pick(["refs/heads/main"])?;
    /// # let _ = picked;
    /// # Ok(())
    /// # }
    /// ```
    pub fn cherry_pick(
        &self,
        commits: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Vec<git2::Oid>> {
        let original_head = self.repo.head()?.peel_to_commit()?;
        let original = original_head.id();
        let mut head = original_head;
        let mut picked = Vec::new();

        let result = (|| {
            for rev in commits {
                let commit = self.repo.revparse_single(rev.as_ref())?.peel_to_commit()?;
                self.repo.cherrypick(&commit, None)?;

                let mut index = self.repo.index()?;
                let tree_id = index.write_tree()?;
                if tree_id == head.tree()?.id() {
                    // Already applied, so skip rather than make an empty commit.
                    continue;
                }

                let tree = self.repo.find_tree(tree_id)?;
                let message = commit.message()?;
                let oid = self.repo.commit(
                    Some("HEAD"),
                    &commit.author(),
                    &self.repo.signature()?,
                    message,
                    &tree,
                    &[&head],
                )?;
                picked.push(oid);
                head = self.repo.find_commit(oid)?;
            }
            Ok(picked)
        })();

        match result {
            Ok(picked) => Ok(picked),
            Err(err) => {
                // Best-effort rollback; the original error is what we report.
                if let Ok(commit) = self.repo.find_commit(original) {
                    let _ = self
                        .repo
                        .reset(commit.as_object(), git2::ResetType::Hard, None);
                }
                Err(err)
            }
        }
    }

    /// Remove this worktree: its entry, its working-tree directory, and the
    /// branch it is checked out on.
    ///
    /// Without `force`, this refuses when the worktree has uncommitted
    /// changes or untracked files — like `git worktree remove` with or
    /// without `--force`.
    pub fn remove(self, force: bool) -> Result<()> {
        if !force && !self.repo.statuses(None)?.is_empty() {
            return Err(git2::Error::new(
                git2::ErrorCode::GenericError,
                git2::ErrorClass::Worktree,
                format!(
                    "cannot remove {}: the worktree has uncommitted changes or untracked files; use force to remove it anyway",
                    self.worktree.name()?.unwrap_or_default()
                ),
            ));
        }

        let mut branch = self.branch()?;
        let mut opts = git2::WorktreePruneOptions::new();
        opts.valid(true).working_tree(true);
        self.worktree.prune(Some(&mut opts))?;
        branch.delete()?;
        Ok(())
    }

    /// Push this worktree's branch to `remote`, setting it as the branch's
    /// upstream — the equivalent of `git push --set-upstream <remote> <branch>`.
    ///
    /// With `force`, the push behaves like `git push --force-with-lease`: it is
    /// refused when the remote branch no longer matches the commit recorded in
    /// `refs/remotes/{remote}/{branch}`. Without `force`, the server rejects
    /// any push that would clobber newer commits.
    ///
    /// Pushes the branch the worktree is checked out on; a detached worktree has
    /// no branch and so cannot be pushed.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let gk = GitKeeper::discover(".")?;
    /// let wt = gk.managed_worktree("feature")?;
    /// wt.push("origin", false)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn push(&self, remote: &str, force: bool) -> Result<()> {
        let name = self
            .branch()?
            .name()?
            .ok_or_else(|| {
                git2::Error::new(
                    git2::ErrorCode::Invalid,
                    git2::ErrorClass::Reference,
                    "the worktree has no branch to push (detached HEAD)",
                )
            })?
            .to_string();

        let remote_name = remote;
        let mut remote = self.repo.find_remote(remote_name)?;
        let refspec = if force {
            format!("+refs/heads/{name}:refs/heads/{name}")
        } else {
            format!("refs/heads/{name}:refs/heads/{name}")
        };
        let mut auth = remote_callbacks(self.repo.config()?);
        if force {
            let expected = self
                .repo
                .refname_to_id(&format!("refs/remotes/{remote_name}/{name}"))
                .ok();
            let lease_name = name.clone();
            let lease_remote = remote_name.to_string();
            auth.callbacks.push_negotiation(move |updates| {
                let stale = updates.iter().any(|update| match expected {
                    Some(expected) => update.src() != expected,
                    None => !update.src().is_zero(),
                });
                if stale {
                    return Err(git2::Error::new(
                        git2::ErrorCode::GenericError,
                        git2::ErrorClass::Reference,
                        format!(
                            "cannot push {lease_name} to {lease_remote}: the remote branch has moved since the last fetch (stale info); fetch {lease_remote} and try again"
                        ),
                    ));
                }
                Ok(())
            });
        }
        let mut push = git2::PushOptions::new();
        push.remote_callbacks(auth.callbacks);
        remote.push(&[refspec], Some(&mut push))?;
        drop(remote);
        if let Some(credential) = auth.capture.resolved() {
            approve(
                &self.repo.config()?,
                &credential.url,
                &credential.username,
                &credential.password,
            );
        }

        // Record the upstream, like `git push --set-upstream <remote> <name>`.
        let mut config = self.repo.config()?;
        config.set_str(&format!("branch.{name}.remote"), remote_name)?;
        config.set_str(
            &format!("branch.{name}.merge"),
            &format!("refs/heads/{name}"),
        )?;

        let message = if force {
            format!("pushed {name} to {remote_name} (force)")
        } else {
            format!("pushed {name} to {remote_name}")
        };
        println!("{}", color::green(message));
        Ok(())
    }
}

impl std::fmt::Debug for Worktree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worktree")
            .field("name", &self.worktree.name().ok().flatten())
            .field("path", &self.worktree.path())
            .finish()
    }
}

/// [`Iterator`] over the gitkeeper-managed worktrees of a repository,
/// produced by [`GitKeeper::managed_worktrees`].
///
/// Yields one [`Worktree`] per item (wrapped in `Result`); worktrees
/// outside the data dir are skipped.
pub struct ManagedWorktrees<'repo> {
    repo: &'repo Repository,
    data_dir: PathBuf,
    names: git2::string_array::StringArray,
    len: usize,
    pos: usize,
}

impl Iterator for ManagedWorktrees<'_> {
    type Item = Result<Worktree>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.len {
            let entry = self.names.get(self.pos);
            self.pos += 1;
            let name = match entry {
                Ok(Some(name)) => name,
                Ok(None) => unreachable!("index out of range"),
                Err(e) => return Some(Err(e)),
            };
            let worktree = match self.repo.find_worktree(name) {
                Ok(worktree) => worktree,
                Err(err) => return Some(Err(err)),
            };
            if worktree.path().starts_with(&self.data_dir) {
                let repo = match git2::Repository::open_from_worktree(&worktree) {
                    Ok(repo) => repo,
                    Err(err) => return Some(Err(err)),
                };
                return Some(Ok(Worktree { repo, worktree }));
            }
        }
        None
    }
}

#[cfg(test)]
mod basic_tests {
    use crate::GitKeeper;
    use crate::testutil::{Branch, TestRepo};
    use quickcheck_macros::quickcheck;

    #[quickcheck]
    fn current_branch_matches_active_branch(branch: Branch) {
        let repo = TestRepo::new(branch.as_ref());
        assert_eq!(repo.keeper().current_branch().unwrap(), branch.as_ref());
    }

    #[quickcheck]
    fn current_branch_matches_active_branch_when_not_on_default(branch: Branch) {
        let repo = TestRepo::new(if branch.as_ref() != "main" {
            "main"
        } else {
            "master"
        });
        repo.git_run(&["switch", "-c", branch.as_ref()]);
        assert_eq!(repo.keeper().current_branch().unwrap(), branch.as_ref());
    }

    #[test]
    fn data_dir_lies_under_commondir() {
        let repo = TestRepo::new("main");
        let data_dir = repo.keeper().data_dir();
        assert_eq!(data_dir, repo.path().join(".git/gitkeeper"));
    }

    #[test]
    fn data_dir_from_within_a_managed_worktree_points_at_parent_repo() {
        let repo = TestRepo::new("main");
        let wta = repo.add_worktree("wta");

        let gk = GitKeeper::discover(&wta).unwrap();
        assert_eq!(gk.data_dir(), repo.path().join(".git/gitkeeper"));
    }

    #[test]
    fn current_branch_from_within_a_managed_worktree_is_the_worktree_branch() {
        let repo = TestRepo::new("main");
        let wta = repo.add_worktree("wta");

        let gk = GitKeeper::discover(&wta).unwrap();
        assert_eq!(gk.current_branch().unwrap(), "wta");
    }

    #[test]
    fn discover_fails_outside_a_repository() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(GitKeeper::discover(tmp.path()).is_err());
    }

    #[test]
    fn discover_from_nested_subdirectory_finds_parent_repo() {
        let repo = TestRepo::new("main");
        let wt = repo.add_worktree("wta");
        let nested = wt.join("deep/nested/dir");
        std::fs::create_dir_all(&nested).unwrap();

        let gk = GitKeeper::discover(&nested).unwrap();
        assert_eq!(gk.data_dir(), repo.path().join(".git/gitkeeper"));
        assert_eq!(gk.current_branch().unwrap(), "wta");
    }

    #[test]
    fn current_branch_is_head_when_detached() {
        let repo = TestRepo::new("main");
        repo.git_run(&["switch", "--detach"]);
        assert_eq!(
            repo.keeper().current_branch().unwrap(),
            "HEAD",
            "current_branch() reports \"HEAD\" on a detached head, like `git rev-parse --abbrev-ref HEAD`"
        );
    }
}

#[cfg(test)]
mod create_branch_tests {
    use crate::GitKeeper;
    use crate::testutil::TestRepo;

    #[test]
    fn creates_branch_and_worktree_from_remote_default_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("feature", None, false).unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the new branch is based on the remote default branch"
        );
        let wt = repo.path().join(".git/gitkeeper/feature");
        assert!(
            wt.join(".git").exists(),
            "worktree is checked out at data_dir()/feature"
        );
        assert!(
            repo.keeper().managed_worktrees().unwrap().any(|wt| wt
                .unwrap()
                .name()
                .unwrap()
                .unwrap()
                == "feature"),
            "the new worktree is listed by managed_worktrees()"
        );
        let gk = GitKeeper::discover(&wt).unwrap();
        assert_eq!(
            gk.current_branch().unwrap(),
            "feature",
            "the worktree is checked out on the new branch"
        );
    }

    #[test]
    fn creates_branch_and_worktree_from_a_non_origin_default_remote() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main"); // no remote named `origin` at all

        repo.keeper().create("feature", None, false).unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "upstream/main"]),
            "the new branch is based on the default remote's default branch"
        );
    }

    #[test]
    fn bases_on_local_from_when_from_is_given() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        // A local commit on main that has NOT been pushed to origin.
        repo.write_file("local-only.txt", "unpushed");
        repo.commit_all("unpushed local commit");

        repo.keeper()
            .create("feature", Some("main"), false)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "refs/heads/main"]),
            "`from` is resolved directly, so the new branch tracks the local branch"
        );
        assert_ne!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "local main is ahead of origin/main; `from` is not remapped to origin/<from>"
        );
    }

    #[test]
    fn errors_when_the_branch_already_exists() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["branch", "feature"]); // branch exists, no worktree

        let err = repo.keeper().create("feature", None, false).unwrap_err();
        assert!(
            err.to_string().contains("exists"),
            "expected an 'already exists' error, got: {err}"
        );
    }

    #[test]
    fn errors_when_the_worktree_already_exists() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("feature", None, false).unwrap();

        let err = repo.keeper().create("feature", None, false).unwrap_err();
        assert!(
            err.to_string().contains("exists"),
            "expected an 'already exists' error, got: {err}"
        );
    }

    #[test]
    fn records_parent_and_base_commit_when_from_is_given() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper()
            .create("feature", Some("main"), false)
            .unwrap();

        assert_eq!(
            repo.keeper().parent("feature").unwrap().as_deref(),
            Some("main"),
            "the parent is recorded as the branch name given, not the resolved refname"
        );
        assert_eq!(
            repo.keeper().base_commit("feature").unwrap(),
            Some(git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "refs/heads/main"])).unwrap()),
            "the base commit is the commit `feature` was created at"
        );
    }

    #[test]
    fn records_base_commit_without_from() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("feature", None, false).unwrap();

        assert_eq!(
            repo.keeper().parent("feature").unwrap(),
            None,
            "a branch based on the default branch has no recorded parent"
        );
        assert_eq!(
            repo.keeper().base_commit("feature").unwrap(),
            Some(
                git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "refs/remotes/origin/HEAD"]))
                    .unwrap()
            ),
            "the base commit is the commit `feature` was created at"
        );
    }

    #[test]
    fn stale_parent_is_cleared_when_recreating_without_from() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        // Leave stale keys behind, pointing at a commit that is not the default
        // base: git does not delete `branch.<name>.*` when a branch is deleted,
        // so keys can outlive the branch they describe.
        repo.git_run(&["branch", "topic"]);
        repo.write_file("topic-only.txt", "topic");
        repo.commit_all("topic moves ahead");
        repo.git_run(&["branch", "-f", "topic", "HEAD"]);
        let stale_oid = repo.git_stdout(&["rev-parse", "refs/heads/topic"]);
        assert_ne!(
            stale_oid,
            repo.git_stdout(&["rev-parse", "refs/remotes/origin/HEAD"]),
            "test setup: the stale bookmark must differ from the fresh base"
        );
        repo.git_run(&["config", "branch.feature.gk-parent", "topic"]);
        repo.git_run(&["config", "branch.feature.gk-base-commit", &stale_oid]);

        // The branch `feature` does not exist, so this takes the fresh-create
        // path with the stale keys left behind.
        repo.keeper().create("feature", None, false).unwrap();

        assert_eq!(
            repo.keeper().parent("feature").unwrap(),
            None,
            "a fresh create without `from` clears a stale parent"
        );
        assert_eq!(
            repo.keeper().base_commit("feature").unwrap(),
            Some(
                git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "refs/remotes/origin/HEAD"]))
                    .unwrap()
            ),
            "a fresh create overwrites the stale base commit"
        );
    }

    #[test]
    fn slashed_branch_name_records_keys_under_branch_name() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper()
            .create("feature/foo", Some("main"), false)
            .unwrap();

        assert_eq!(
            repo.keeper().parent("feature/foo").unwrap().as_deref(),
            Some("main")
        );
        assert_eq!(
            repo.keeper().base_commit("feature/foo").unwrap(),
            Some(git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "refs/heads/main"])).unwrap())
        );
        assert_eq!(
            repo.keeper().parent("feature-foo").unwrap(),
            None,
            "the keys live under the branch name, not the mangled worktree name"
        );
        assert_eq!(repo.keeper().base_commit("feature-foo").unwrap(), None);
    }

    #[test]
    fn removes_new_branch_when_worktree_creation_fails() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        // Occupy the `feature-foo` worktree name with a different branch so the
        // next create (which flattens to the same name) fails at worktree creation
        // rather than at branch creation.
        repo.keeper().create("feature-foo", None, false).unwrap();

        let err = repo
            .keeper()
            .create("feature/foo", None, false)
            .unwrap_err();
        assert!(err.to_string().contains("exists"), "got: {err}");
        assert!(
            !repo.has_branch("feature/foo"),
            "the newly-created branch must be rolled back when worktree creation fails"
        );
        assert!(
            repo.has_branch("feature-foo"),
            "a pre-existing branch must be left alone"
        );
        assert_eq!(
            repo.keeper().parent("feature/foo").unwrap(),
            None,
            "a failed worktree creation leaves no parent key behind"
        );
        assert_eq!(
            repo.keeper().base_commit("feature/foo").unwrap(),
            None,
            "a failed worktree creation leaves no base-commit key behind"
        );
    }

    #[test]
    fn force_reuses_and_resets_an_existing_worktree() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, false).unwrap();
        let wt_path = wt.path().to_path_buf();

        // Move the worktree's branch past origin/main, then dirty it.
        repo.git_run(&[
            "-C",
            wt_path.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "ahead",
        ]);
        std::fs::write(wt_path.join("README.md"), "## Modified (uncommitted)").unwrap();

        let again = repo.keeper().create("feature", None, true).unwrap();

        assert_eq!(
            again.path(),
            wt_path,
            "the existing worktree is reused, not recreated"
        );
        assert_eq!(
            repo.git_stdout(&["-C", wt_path.to_str().unwrap(), "rev-parse", "HEAD"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the branch is reset to the base reference"
        );
        assert!(
            repo.git_stdout(&["-C", wt_path.to_str().unwrap(), "status", "--porcelain"])
                .is_empty(),
            "the working tree is restored to match the reference"
        );
    }

    #[test]
    fn errors_when_from_has_no_remote_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        assert!(
            repo.keeper()
                .create("feature", Some("does-not-exist"), false)
                .is_err(),
            "basing on a branch with no origin/<branch> must fail"
        );
    }

    #[test]
    fn errors_when_there_is_no_remote() {
        let repo = TestRepo::new("main"); // no origin

        assert!(
            repo.keeper().create("feature", None, false).is_err(),
            "with no origin, the default base (refs/remotes/origin/HEAD) cannot be resolved"
        );
    }

    #[test]
    fn supports_multi_segment_branch_names() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("feature/foo", None, false).unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature/foo"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the multi-segment branch is based on the remote default branch"
        );
        let wt = repo.path().join(".git/gitkeeper/feature-foo");
        assert!(
            wt.join(".git").exists(),
            "worktree is checked out at data_dir()/feature-foo"
        );
        assert!(
            repo.keeper().managed_worktrees().unwrap().any(|wt| wt
                .unwrap()
                .name()
                .unwrap()
                .unwrap()
                == "feature-foo"),
            "the worktree is listed by managed_worktrees() with `/` replaced by `-`"
        );
    }

    #[test]
    fn from_within_a_managed_worktree_creates_under_the_parent_data_dir() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wta = repo.add_worktree("wta");

        let gk = GitKeeper::discover(&wta).unwrap();
        gk.create("feature", None, false).unwrap();

        let expected = repo.path().join(".git/gitkeeper/feature");
        assert!(
            expected.join(".git").exists(),
            "worktree is created under the parent repo's data dir, not inside the worktree"
        );
    }

    #[test]
    fn bases_on_remote_branch_when_local_is_absent() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main"); // no remote named `origin`
        repo.git_run(&["branch", "topic"]);
        repo.git_run(&["push", "-q", "upstream", "topic"]);
        repo.git_run(&["fetch", "-q", "upstream"]);
        repo.git_run(&["branch", "-D", "topic"]); // only the remote copy remains

        repo.keeper()
            .create("feature", Some("topic"), false)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "refs/remotes/upstream/topic"]),
            "a branch that exists only on the default remote is the base"
        );
    }

    #[test]
    fn local_branch_wins_over_remote_of_same_name() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main");
        repo.git_run(&["branch", "topic"]);
        repo.git_run(&["push", "-q", "upstream", "topic"]);
        repo.git_run(&["fetch", "-q", "upstream"]);

        // Move the local branch past the remote copy of the same name.
        repo.write_file("local-only.txt", "unpushed");
        repo.commit_all("unpushed local commit");
        repo.git_run(&["branch", "-f", "topic", "HEAD"]);

        repo.keeper()
            .create("feature", Some("topic"), false)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "refs/heads/topic"]),
            "the local branch wins over the remote branch of the same name"
        );
        assert_ne!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "refs/remotes/upstream/topic"]),
            "local and remote point at different commits; the local one is used"
        );
    }

    #[test]
    fn rejects_values_that_are_not_branch_names() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        // A second commit, so `HEAD~1` would resolve under revparse semantics.
        repo.write_file("second.txt", "second");
        repo.commit_all("second commit");

        let sha = repo.git_stdout(&["rev-parse", "HEAD"]);
        for value in [sha.as_str(), "HEAD~1", "does-not-exist"] {
            let err = repo
                .keeper()
                .create("feature", Some(value), false)
                .unwrap_err();
            assert_eq!(
                err.code(),
                git2::ErrorCode::NotFound,
                "`{value}` is not a branch name, so it must be rejected with NotFound"
            );
        }
    }

    #[test]
    fn force_resets_to_resolved_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["branch", "topic"]);

        let wt = repo
            .keeper()
            .create("feature", Some("topic"), false)
            .unwrap();
        let wt_path = wt.path().to_path_buf();

        // Advance the local `topic` past where `feature` was based.
        repo.write_file("topic-advance.txt", "newer");
        repo.commit_all("topic moves ahead");
        repo.git_run(&["branch", "-f", "topic", "HEAD"]);

        repo.keeper()
            .create("feature", Some("topic"), true)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["-C", wt_path.to_str().unwrap(), "rev-parse", "HEAD"]),
            repo.git_stdout(&["rev-parse", "refs/heads/topic"]),
            "the force path resets the worktree's branch to the resolved branch"
        );
    }

    #[test]
    fn force_updates_metadata_when_from_changes() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        // Put `topic` at the initial commit, then move `main` ahead of it, so
        // that the base rewrite on the force path is observable.
        repo.git_run(&["branch", "topic"]);
        repo.write_file("second.txt", "second");
        repo.commit_all("second commit");

        repo.keeper()
            .create("feature", Some("topic"), false)
            .unwrap();
        repo.keeper().create("feature", Some("main"), true).unwrap();

        assert_eq!(
            repo.keeper().parent("feature").unwrap().as_deref(),
            Some("main"),
            "the force path updates the parent to the new `from`"
        );
        assert_eq!(
            repo.keeper().base_commit("feature").unwrap(),
            Some(git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "refs/heads/main"])).unwrap()),
            "the force path rewrites the base commit to the new base"
        );
    }

    #[test]
    fn force_clears_parent_when_from_is_none() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["branch", "topic"]);

        repo.keeper()
            .create("feature", Some("topic"), false)
            .unwrap();
        repo.keeper().create("feature", None, true).unwrap();

        assert_eq!(
            repo.keeper().parent("feature").unwrap(),
            None,
            "the force path clears the parent when `from` is not given"
        );
        assert_eq!(
            repo.keeper().base_commit("feature").unwrap(),
            Some(
                git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "refs/remotes/origin/HEAD"]))
                    .unwrap()
            ),
            "the force path rewrites the base commit"
        );
    }
}

#[cfg(test)]
mod reset_to_tests {
    use crate::testutil::TestRepo;

    fn created_feature_wt(repo: &mut TestRepo) -> crate::Worktree {
        repo.add_origin("main");
        repo.keeper().create("feature", None, false).unwrap()
    }

    #[test]
    fn reset_to_moves_branch_and_worktree_to_reference() {
        let mut repo = TestRepo::new("main");
        let worktree = created_feature_wt(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        // Advance the branch past origin/main, then leave a dirty tracked file.
        repo.git_run(&[
            "-C",
            wt,
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "local ahead",
        ]);
        std::fs::write(
            worktree.path().join("README.md"),
            "## Modified (uncommitted)",
        )
        .unwrap();

        worktree.hard_reset_to("origin/main").unwrap();

        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the branch (via HEAD) is reset to origin/main"
        );
        assert!(
            repo.git_stdout(&["-C", wt, "status", "--porcelain"])
                .is_empty(),
            "the working tree is restored to match the reference"
        );
    }

    #[test]
    fn reset_to_accepts_full_refname() {
        let mut repo = TestRepo::new("main");
        let worktree = created_feature_wt(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        repo.git_run(&[
            "-C",
            wt,
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "local ahead",
        ]);
        repo.git_run(&["branch", "base", "origin/main"]);

        worktree.hard_reset_to("refs/heads/base").unwrap();

        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "a full refname is accepted as the reference"
        );
    }

    #[test]
    fn reset_to_leaves_untracked_files_alone() {
        let mut repo = TestRepo::new("main");
        let worktree = created_feature_wt(&mut repo);
        let wt_path = worktree.path().to_path_buf();
        let wt = wt_path.to_str().unwrap();

        repo.git_run(&[
            "-C",
            wt,
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "local ahead",
        ]);
        std::fs::write(wt_path.join("untracked.txt"), "keep me").unwrap();

        worktree.hard_reset_to("origin/main").unwrap();

        assert!(
            wt_path.join("untracked.txt").exists(),
            "untracked files survive a hard reset"
        );
    }

    #[test]
    fn reset_to_errors_when_reference_does_not_resolve() {
        let mut repo = TestRepo::new("main");
        let worktree = created_feature_wt(&mut repo);

        assert!(
            worktree.hard_reset_to("refs/heads/does-not-exist").is_err(),
            "an unresolvable reference must fail"
        );
    }
}

#[cfg(test)]
mod cherry_pick_tests {
    use crate::testutil::TestRepo;

    /// Create a feature worktree based on origin/main (as of now) and return it.
    fn created(repo: &mut TestRepo) -> crate::Worktree {
        repo.add_origin("main");
        repo.keeper().create("feature", None, false).unwrap()
    }

    #[test]
    fn cherry_pick_applies_commits_in_the_order_given() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        // Two commits on main that the worktree's branch does not have,
        // touching the same file so the resulting content reveals the order.
        repo.write_file("x.txt", "1");
        repo.commit_all("first");
        repo.write_file("x.txt", "2");
        repo.commit_all("second");

        let first = repo.git_stdout(&["rev-parse", "HEAD~1"]);
        let second = repo.git_stdout(&["rev-parse", "HEAD"]);
        let picked = worktree.cherry_pick([&first, &second]).unwrap();

        assert_eq!(picked.len(), 2, "one new commit per picked commit");
        assert_eq!(
            repo.git_stdout(&["-C", wt, "log", "--format=%s", "-2", "--reverse"]),
            "first\nsecond",
            "the two new commits are applied in the order given"
        );
        assert_eq!(
            std::fs::read_to_string(worktree.path().join("x.txt")).unwrap(),
            "2",
            "the last-applied commit wins"
        );
        assert!(
            repo.git_stdout(&["-C", wt, "status", "--porcelain"])
                .is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn cherry_pick_returns_the_new_commit_ids_in_order() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        repo.write_file("b.txt", "2");
        repo.commit_all("second");

        let base = repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]);
        let first = repo.git_stdout(&["rev-parse", "HEAD~1"]);
        let second = repo.git_stdout(&["rev-parse", "HEAD"]);
        let picked = worktree.cherry_pick([&first, &second]).unwrap();

        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]),
            picked[1].to_string(),
            "the last new commit is the worktree's HEAD"
        );
        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD~1"]),
            picked[0].to_string(),
            "the first new commit is below HEAD"
        );
        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD~2"]),
            base,
            "the first new commit is parented on the previous head"
        );
    }

    #[test]
    fn cherry_pick_reuses_original_message_and_author() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        repo.write_file("a.txt", "1");
        repo.commit_all("the original message");

        let commit = repo.git_stdout(&["rev-parse", "HEAD"]);
        worktree.cherry_pick([&commit]).unwrap();

        assert_eq!(
            repo.git_stdout(&["-C", wt, "log", "--format=%s", "-1"]),
            "the original message",
            "the picked commit reuses the original message"
        );
        assert_eq!(
            repo.git_stdout(&["-C", wt, "log", "--format=%ae", "-1"]),
            "test@example.com",
            "the picked commit reuses the original author"
        );
    }

    #[test]
    fn cherry_pick_accepts_abbreviated_and_full_shas() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        repo.write_file("b.txt", "2");
        repo.commit_all("second");

        let abbrev = repo.git_stdout(&["rev-parse", "--short=7", "HEAD~1"]);
        let full = repo.git_stdout(&["rev-parse", "HEAD"]);
        let picked = worktree.cherry_pick([&abbrev, &full]).unwrap();

        assert_eq!(picked.len(), 2, "both abbreviated and full shas resolve");
        assert!(
            repo.git_stdout(&["-C", wt, "status", "--porcelain"])
                .is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn cherry_pick_skips_commits_that_are_already_applied() {
        let mut repo = TestRepo::new("main");
        // Both commits are on main and pushed before the worktree is created,
        // so the worktree's branch already contains them.
        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        repo.write_file("b.txt", "2");
        repo.commit_all("second");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();
        let head_before = repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]);

        let first = repo.git_stdout(&["rev-parse", "HEAD~1"]);
        let second = repo.git_stdout(&["rev-parse", "HEAD"]);
        let picked = worktree.cherry_pick([&first, &second]).unwrap();

        assert!(picked.is_empty(), "already-applied commits are skipped");
        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]),
            head_before,
            "skipped commits do not move the head"
        );
    }

    #[test]
    fn cherry_pick_skips_applied_but_applies_new_ones() {
        let mut repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        repo.write_file("b.txt", "2");
        repo.commit_all("second");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        // A third commit lands on main after the worktree was created.
        repo.write_file("c.txt", "3");
        repo.commit_all("third");

        let first = repo.git_stdout(&["rev-parse", "HEAD~2"]);
        let second = repo.git_stdout(&["rev-parse", "HEAD~1"]);
        let third = repo.git_stdout(&["rev-parse", "HEAD"]);
        let picked = worktree.cherry_pick([&first, &second, &third]).unwrap();

        assert_eq!(picked.len(), 1, "only the new commit is picked");
        assert_eq!(
            repo.git_stdout(&["-C", wt, "log", "--format=%s", "-1"]),
            "third",
            "the new commit lands on top"
        );
        assert!(worktree.path().join("c.txt").exists());
    }

    #[test]
    fn cherry_pick_rolls_back_partial_picks_when_a_later_one_conflicts() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        // The worktree's branch owns x.txt; commit B on main also adds it,
        // so picking B conflicts. Commit A does not touch x.txt.
        std::fs::write(worktree.path().join("x.txt"), "feature").unwrap();
        repo.git_run(&["-C", wt, "add", "x.txt"]);
        repo.git_run(&["-C", wt, "commit", "-q", "-m", "local x"]);
        let local = repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]);

        repo.write_file("a.txt", "1");
        repo.commit_all("A: clean");
        repo.write_file("x.txt", "main");
        repo.commit_all("B: conflicts");

        let a = repo.git_stdout(&["rev-parse", "HEAD~1"]);
        let b = repo.git_stdout(&["rev-parse", "HEAD"]);
        // The conflict must fail the run; the exact error class is
        // libgit2's business, so we assert failure here and the rollback
        // below (which only makes sense if the run actually failed).
        assert!(worktree.cherry_pick([&a, &b]).is_err());
        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]),
            local,
            "the head is back where it started, so the successfully-picked commit A is rolled back with the rest"
        );
        assert!(
            !worktree.path().join("a.txt").exists(),
            "the rolled-back pick leaves no files behind"
        );
        assert_eq!(
            std::fs::read_to_string(worktree.path().join("x.txt")).unwrap(),
            "feature",
            "the worktree's files are restored"
        );
        assert!(
            repo.git_stdout(&["-C", wt, "status", "--porcelain"])
                .is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn cherry_pick_errors_when_a_commit_cannot_be_resolved() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();
        let head_before = repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]);

        assert!(worktree.cherry_pick(["does-not-exist"]).is_err());
        assert_eq!(
            repo.git_stdout(&["-C", wt, "rev-parse", "HEAD"]),
            head_before,
            "a failed run leaves the head untouched"
        );
    }

    #[test]
    fn cherry_pick_works_on_a_dirty_worktree() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        // Uncommitted local work the pick does not touch.
        std::fs::write(worktree.path().join("local.txt"), "wip").unwrap();

        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        let commit = repo.git_stdout(&["rev-parse", "HEAD"]);

        worktree.cherry_pick([&commit]).unwrap();

        assert!(
            worktree.path().join("local.txt").exists(),
            "unrelated local work is left alone"
        );
        assert_eq!(
            repo.git_stdout(&["-C", wt, "log", "--format=%s", "-1"]),
            "first"
        );
    }
}

#[cfg(test)]
mod worktree_tests {
    use crate::{GitKeeper, Worktree, testutil::TestRepo};

    fn created(repo: &mut TestRepo, name: &str) -> Worktree {
        repo.add_origin("main");
        repo.keeper().create(name, None, false).unwrap()
    }

    fn branch_exists(repo: &TestRepo, branch: &str) -> bool {
        let out = std::process::Command::new("git")
            .args(["rev-parse", &format!("refs/heads/{branch}")])
            .current_dir(repo.path())
            .output()
            .unwrap();
        out.status.success()
    }

    #[test]
    fn name_and_path_point_at_the_created_worktree() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");

        assert_eq!(wt.name().unwrap().unwrap(), "feature");
        assert_eq!(
            wt.path(),
            repo.path().join(".git/gitkeeper/feature"),
            "path is data_dir()/name"
        );
    }

    #[test]
    fn name_is_the_flattened_name_for_multi_segment_branches() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature/foo");

        assert_eq!(wt.name().unwrap().unwrap(), "feature-foo");
    }

    #[test]
    fn branch_is_the_branch_the_worktree_is_checked_out_on() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");

        assert_eq!(
            wt.branch().unwrap().name().unwrap().unwrap(),
            "feature",
            "branch() returns the worktree's local branch"
        );
    }

    #[test]
    fn branch_errors_when_the_worktree_is_detached() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");
        repo.git_run(&["-C", wt.path().to_str().unwrap(), "switch", "--detach"]);

        let wt = GitKeeper::discover(wt.path())
            .unwrap()
            .managed_worktrees()
            .unwrap()
            .map(|w| w.unwrap())
            .find(|w| w.name().unwrap().unwrap() == "feature")
            .unwrap();

        assert!(
            wt.branch().is_err(),
            "a detached worktree has no local branch"
        );
    }

    #[test]
    fn remove_deletes_the_branch_worktree_and_its_directory() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");
        let path = wt.path().to_path_buf();

        wt.remove(false).unwrap();

        assert!(!path.exists(), "the worktree directory is removed");
        assert!(
            !branch_exists(&repo, "feature"),
            "the worktree's branch is deleted"
        );
        let names: Vec<String> = repo
            .keeper()
            .managed_worktrees()
            .unwrap()
            .map(|w| w.unwrap().name().unwrap().unwrap().to_string())
            .collect();
        assert!(names.is_empty(), "the worktree is no longer listed");
    }

    #[test]
    fn remove_only_affects_that_worktree() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let a = repo.keeper().create("feature/a", None, false).unwrap();
        let b = repo.keeper().create("feature/b", None, false).unwrap();
        let b_path = b.path().to_path_buf();

        a.remove(false).unwrap();

        assert!(b_path.exists(), "a sibling worktree's directory survives");
        assert!(
            branch_exists(&repo, "feature/b"),
            "a sibling worktree's branch survives"
        );
        let names: Vec<String> = repo
            .keeper()
            .managed_worktrees()
            .unwrap()
            .map(|w| w.unwrap().name().unwrap().unwrap().to_string())
            .collect();
        assert_eq!(names, vec!["feature-b".to_string()]);
    }

    #[test]
    fn remove_the_current_worktree() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");
        let gk = GitKeeper::discover(wt.path()).unwrap();
        let wt = gk
            .managed_worktrees()
            .unwrap()
            .map(|w| w.unwrap())
            .find(|w| w.name().unwrap().unwrap() == "feature")
            .unwrap();

        wt.remove(false).unwrap();

        assert!(
            !branch_exists(&repo, "feature"),
            "removing the current worktree still deletes its branch"
        );
        let names: Vec<String> = repo
            .keeper()
            .managed_worktrees()
            .unwrap()
            .map(|w| w.unwrap().name().unwrap().unwrap().to_string())
            .collect();
        assert!(names.is_empty(), "the worktree is gone from the list");
    }

    #[test]
    fn remove_refuses_a_dirty_worktree_without_force() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");
        let path = wt.path().to_path_buf();
        std::fs::write(path.join("README.md"), "uncommitted").unwrap();

        let err = wt.remove(false).unwrap_err();

        assert!(
            err.to_string().to_lowercase().contains("uncommitted"),
            "the error explains why removal was refused, got: {err}"
        );
        assert!(path.exists(), "the worktree directory survives");
        assert!(branch_exists(&repo, "feature"), "the branch survives");
    }

    #[test]
    fn remove_force_removes_a_dirty_worktree() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature");
        let path = wt.path().to_path_buf();
        std::fs::write(path.join("README.md"), "uncommitted").unwrap();
        std::fs::write(path.join("untracked.txt"), "untracked").unwrap();

        wt.remove(true).unwrap();

        assert!(!path.exists(), "the worktree directory is removed");
        assert!(
            !branch_exists(&repo, "feature"),
            "the branch is deleted even though the worktree was dirty"
        );
    }
}

#[cfg(test)]
mod managed_worktrees_tests {
    use crate::GitKeeper;
    use crate::testutil::TestRepo;

    #[test]
    fn managed_worktrees_are_listed_from_within_a_managed_worktree() {
        let repo = TestRepo::new("main");
        repo.add_worktree("wta");
        let wtb = repo.add_worktree("wtb");

        let gk = GitKeeper::discover(&wtb).unwrap();
        let mut found: Vec<String> = gk
            .managed_worktrees()
            .unwrap()
            .map(|wt| wt.unwrap().name().unwrap().unwrap().to_string())
            .collect();
        found.sort();
        assert_eq!(found, vec!["wta".to_string(), "wtb".to_string()]);
    }

    #[test]
    fn no_worktrees_yields_nothing() {
        let repo = TestRepo::new("main");
        let collected: Vec<_> = repo.keeper().managed_worktrees().unwrap().collect();
        assert!(collected.is_empty(), "expected no managed worktrees");
    }

    #[test]
    fn managed_worktrees_with_managed_and_unmanaged_present() {
        let repo = TestRepo::new("main");
        let managed_worktrees = ["wta", "wtb", "wtc"].map(|name| repo.add_worktree(name));
        let unmanaged_worktrees = [
            repo.add_unmanaged_worktree("ext", "feature"),
            repo.add_unmanaged_worktree("foo", "foo"),
            repo.add_unmanaged_worktree("baz", "asd"),
            repo.add_unmanaged_worktree("bar", "bar"),
        ];

        let mut found_worktrees: Vec<String> = repo
            .keeper()
            .managed_worktrees()
            .unwrap()
            .filter_map(|wt| wt.unwrap().name().unwrap().map(|s| s.to_string()))
            .collect();
        found_worktrees.sort();

        let unmanaged_names: Vec<String> = unmanaged_worktrees
            .iter()
            .map(|u| u.file_name().unwrap().to_string_lossy().into_owned())
            .collect();

        assert!(
            found_worktrees
                .iter()
                .all(|name| !unmanaged_names.contains(name)),
            "unmanaged external worktrees {unmanaged_names:?} should be filtered out"
        );

        let mut managed_names: Vec<String> = managed_worktrees
            .iter()
            .map(|u| u.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        managed_names.sort();
        assert_eq!(
            found_worktrees, managed_names,
            "managed external worktrees {managed_names:?} should all be returned with no extras"
        );

        let data_dir = repo.keeper().data_dir();
        for w in repo.keeper().managed_worktrees().unwrap() {
            let w = w.unwrap();
            assert!(
                w.path().starts_with(&data_dir),
                "returned worktree is not under data_dir()"
            );
        }
    }

    #[test]
    fn worktree_under_gitkeeper_prefixed_sibling_dir_is_not_managed() {
        let repo = TestRepo::new("main");
        repo.add_worktree("wta");
        // Shares the "gitkeeper" string prefix with data_dir(), but is a different
        // path component: it must not match component-wise.
        repo.add_unmanaged_worktree(".git/gitkeeper-evil/thing", "evil");

        let found: Vec<String> = repo
            .keeper()
            .managed_worktrees()
            .unwrap()
            .map(|wt| wt.unwrap().name().unwrap().unwrap().to_string())
            .collect();
        assert_eq!(found, vec!["wta".to_string()]);
    }
}

#[cfg(test)]
mod commits_in_range_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn commits_in_range_is_empty_when_from_equals_to() {
        let repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        repo.write_file("b.txt", "2");
        repo.commit_all("second");

        let gk = repo.keeper();
        let commits: Vec<_> = gk.commits_in_range("HEAD", "HEAD").unwrap().collect();
        assert!(commits.is_empty(), "range with from == to must be empty");
    }

    #[test]
    fn commits_in_range_lists_only_commits_unique_to_to_newest_first() {
        let repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        repo.write_file("b.txt", "2");
        repo.commit_all("second");
        repo.write_file("c.txt", "3");
        repo.commit_all("third");
        // `commits_in_range` only accepts full refnames, so mark the start
        // of the range with a branch.
        repo.git_run(&["branch", "base", "HEAD~3"]);

        let gk = repo.keeper();
        let summaries: Vec<String> = gk
            .commits_in_range("refs/heads/base", "HEAD")
            .unwrap()
            .map(|c| {
                c.unwrap()
                    .summary()
                    .unwrap()
                    .expect("commit has a summary")
                    .to_string()
            })
            .collect();
        assert_eq!(summaries, vec!["third", "second", "first"]);
    }

    #[test]
    fn commits_in_range_excludes_commits_only_on_from() {
        let repo = TestRepo::new("main");
        repo.git_run(&["switch", "-q", "-c", "side"]);
        repo.write_file("side.txt", "1");
        repo.commit_all("on side");
        repo.git_run(&["switch", "-q", "main"]);
        repo.write_file("main.txt", "1");
        repo.commit_all("on main");

        let gk = repo.keeper();
        let only_on_main: Vec<String> = gk
            .commits_in_range("refs/heads/side", "refs/heads/main")
            .unwrap()
            .map(|c| {
                c.unwrap()
                    .summary()
                    .unwrap()
                    .expect("commit has a summary")
                    .to_string()
            })
            .collect();
        assert_eq!(only_on_main, vec!["on main"]);

        let only_on_side: Vec<String> = gk
            .commits_in_range("refs/heads/main", "refs/heads/side")
            .unwrap()
            .map(|c| {
                c.unwrap()
                    .summary()
                    .unwrap()
                    .expect("commit has a summary")
                    .to_string()
            })
            .collect();
        assert_eq!(only_on_side, vec!["on side"]);
    }

    #[test]
    fn commits_in_range_errors_when_refname_does_not_exist() {
        let repo = TestRepo::new("main");
        assert!(
            repo.keeper()
                .commits_in_range("worktrees/nonexistent/HEAD", "HEAD")
                .is_err()
        );
        assert!(
            repo.keeper()
                .commits_in_range("refs/remotes/origin/HEAD", "HEAD")
                .is_err()
        );
    }

    #[test]
    fn commits_in_range_with_worktree_ref() {
        let repo = TestRepo::new("main");
        let wt = repo.add_worktree("wta");
        let wt_str = wt.to_str().unwrap();
        repo.git_run(&["-C", wt_str, "commit", "--allow-empty", "-q", "-m", "extra"]);

        let gk = repo.keeper();
        let commits: Vec<_> = gk
            .commits_in_range("HEAD", "worktrees/wta/HEAD")
            .unwrap()
            .map(|c| c.unwrap())
            .collect();
        assert_eq!(commits.len(), 1);
        assert_eq!(
            commits[0].summary().unwrap().expect("commit has a summary"),
            "extra"
        );
    }
}

#[cfg(test)]
mod default_remote_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn discovers_a_single_remote_that_is_not_named_origin() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main");

        assert_eq!(repo.keeper().default_remote().unwrap(), "upstream");
    }

    #[test]
    fn prefers_origin_when_several_remotes_have_a_default_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main");
        repo.add_remote("origin", "main");

        assert_eq!(repo.keeper().default_remote().unwrap(), "origin");
    }

    #[test]
    fn branch_upstream_wins() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.add_remote("upstream", "main");
        repo.git_run(&["config", "branch.main.remote", "upstream"]);

        assert_eq!(
            repo.keeper().default_remote().unwrap(),
            "upstream",
            "the current branch's upstream wins over the repository-level signals"
        );
    }

    #[test]
    fn push_default_wins_over_default_branch_refs() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.add_remote("upstream", "main");
        repo.git_run(&["config", "remote.pushDefault", "upstream"]);

        assert_eq!(repo.keeper().default_remote().unwrap(), "upstream");
    }

    #[test]
    fn errors_when_there_are_no_remotes() {
        let repo = TestRepo::new("main");

        assert!(repo.keeper().default_remote().is_err());
    }

    #[test]
    fn errors_when_no_signal_applies() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("one", "main");
        repo.add_remote("two", "main");
        // Remove both default-branch refs, leaving two remotes and no signal.
        repo.git_run(&["remote", "set-head", "--delete", "one"]);
        repo.git_run(&["remote", "set-head", "--delete", "two"]);

        assert!(repo.keeper().default_remote().is_err());
    }

    #[test]
    fn worktree_considers_its_own_branch_not_the_main_worktrees() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.add_remote("upstream", "main");
        let wt = repo.keeper().create("feature", None, false).unwrap();

        repo.git_run(&["config", "branch.main.remote", "upstream"]);
        repo.git_run(&["config", "branch.feature.remote", "origin"]);

        assert_eq!(
            repo.keeper().default_remote().unwrap(),
            "upstream",
            "the main worktree's current branch decides its default remote"
        );
        assert_eq!(
            wt.default_remote().unwrap(),
            "origin",
            "the worktree's own branch decides its default remote"
        );
    }

    #[test]
    fn detached_main_worktree_falls_back_to_repository_signals() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.git_run(&["switch", "--detach"]);

        assert_eq!(
            repo.keeper().default_remote().unwrap(),
            "origin",
            "with no branch, the repository-level signals decide"
        );
    }

    #[test]
    fn detached_worktree_falls_back_to_repository_signals() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        let wt = repo.keeper().create("feature", None, false).unwrap();
        repo.git_run(&["-C", wt.path().to_str().unwrap(), "switch", "--detach"]);

        assert_eq!(
            wt.default_remote().unwrap(),
            "origin",
            "with no branch, the repository-level signals decide"
        );
    }

    #[test]
    fn unborn_head_falls_back_to_repository_signals() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        // Delete the branch while HEAD still points at it, leaving an unborn HEAD.
        repo.git_run(&["update-ref", "-d", "refs/heads/main"]);

        assert_eq!(
            repo.keeper().default_remote().unwrap(),
            "origin",
            "with no commits yet, the repository-level signals decide"
        );
    }
}

#[cfg(test)]
mod parent_metadata_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn parent_round_trips() {
        let repo = TestRepo::new("main");
        let gk = repo.keeper();

        assert_eq!(gk.parent("feature").unwrap(), None);

        gk.set_parent("feature", Some("main")).unwrap();
        assert_eq!(gk.parent("feature").unwrap().as_deref(), Some("main"));

        // Overwriting replaces the previous value.
        gk.set_parent("feature", Some("other")).unwrap();
        assert_eq!(gk.parent("feature").unwrap().as_deref(), Some("other"));

        // Unsetting reads back as `None`.
        gk.set_parent("feature", None).unwrap();
        assert_eq!(gk.parent("feature").unwrap(), None);
    }

    #[test]
    fn set_parent_unset_is_noop() {
        let repo = TestRepo::new("main");
        let gk = repo.keeper();

        // The branch never had a parent; unsetting must not error.
        gk.set_parent("feature", None).unwrap();
        assert_eq!(gk.parent("feature").unwrap(), None);
    }

    #[test]
    fn base_commit_round_trips() {
        let repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("second");
        let oid = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();

        let gk = repo.keeper();
        assert_eq!(gk.base_commit("feature").unwrap(), None);

        gk.set_base_commit("feature", oid).unwrap();
        assert_eq!(gk.base_commit("feature").unwrap(), Some(oid));

        // Overwriting replaces the previous value.
        repo.write_file("b.txt", "2");
        repo.commit_all("third");
        let other = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();
        gk.set_base_commit("feature", other).unwrap();
        assert_eq!(gk.base_commit("feature").unwrap(), Some(other));

        // Clearing removes both keys.
        gk.set_parent("feature", Some("main")).unwrap();
        gk.clear_parent_metadata("feature").unwrap();
        assert_eq!(gk.parent("feature").unwrap(), None);
        assert_eq!(gk.base_commit("feature").unwrap(), None);
    }

    #[test]
    fn clear_parent_metadata_noop_when_absent() {
        let repo = TestRepo::new("main");
        let gk = repo.keeper();

        // A branch with neither key: clearing is a no-op, not an error.
        gk.clear_parent_metadata("feature").unwrap();
        assert_eq!(gk.parent("feature").unwrap(), None);
        assert_eq!(gk.base_commit("feature").unwrap(), None);
    }

    #[test]
    fn metadata_survives_reopen() {
        let repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("second");
        let oid = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();

        {
            let gk = repo.keeper();
            gk.set_parent("feature", Some("main")).unwrap();
            gk.set_base_commit("feature", oid).unwrap();
        }

        // A freshly discovered keeper reads both keys back, proving the
        // writes reached disk.
        let gk = repo.keeper();
        assert_eq!(gk.parent("feature").unwrap().as_deref(), Some("main"));
        assert_eq!(gk.base_commit("feature").unwrap(), Some(oid));
    }

    #[test]
    fn slashed_branch_name_stored_as_is() {
        let repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("second");
        let oid = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();

        let gk = repo.keeper();
        // A branch name containing `/` goes into the key unchanged; only
        // worktree names get `/` replaced by `-`.
        gk.set_parent("feature/foo", Some("main")).unwrap();
        assert_eq!(gk.parent("feature/foo").unwrap().as_deref(), Some("main"));
        gk.set_base_commit("feature/foo", oid).unwrap();
        assert_eq!(gk.base_commit("feature/foo").unwrap(), Some(oid));
    }

    #[test]
    fn invalid_base_commit_is_an_error() {
        let repo = TestRepo::new("main");
        // Shelling out to `git` for setup is allowed in tests.
        repo.git_run(&["config", "branch.feature.gk-base-commit", "not-an-oid"]);

        let gk = repo.keeper();
        // A corrupt bookmark is an error, not `None`.
        let err = gk.base_commit("feature").unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::Invalid);
    }

    /// Env var that marks a re-exec'd child process. When it is set, a test
    /// runs its body directly instead of re-exec'ing.
    const IN_CHILD_MARKER: &str = "GITKEEPER_TEST_IN_CHILD";

    /// Run `body` in a child process whose `HOME` and `XDG_CONFIG_HOME` point
    /// at fresh temp dirs, so that anything written to a global config lands
    /// somewhere observable instead of the developer's real `~/.gitconfig`.
    ///
    /// The environment is deliberately not mutated in-process: `set_var` is
    /// `unsafe` in edition 2024, it races with the other tests running in
    /// parallel threads, and libgit2 caches sysdir state. Instead, when the
    /// marker is unset this re-execs the test binary with `--exact <test_name>`
    /// and the marker set; the child sees the marker and runs `body` directly.
    fn run_with_clean_global_config(test_name: &str, body: impl FnOnce()) {
        if std::env::var_os(IN_CHILD_MARKER).is_some() {
            body();
            return;
        }

        let home = tempfile::tempdir().unwrap();
        let xdg = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new(exe)
            .args(["--exact", test_name])
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", xdg.path())
            .env(IN_CHILD_MARKER, "1")
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn child test `{test_name}`: {e}"));

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success(),
            "child test `{test_name}` failed:\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        );
        // Guard against the child silently running zero tests (e.g. a stale
        // `test_name` after a rename): require that exactly one test passed.
        assert!(
            stdout.contains("1 passed;"),
            "child test `{test_name}` did not run:\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
        );
    }

    #[test]
    fn writes_land_in_local_config() {
        run_with_clean_global_config("parent_metadata_tests::writes_land_in_local_config", || {
            let repo = TestRepo::new("main");
            let oid = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();
            let oid_str = oid.to_string();
            let gk = repo.keeper();

            gk.set_parent("feature", Some("main")).unwrap();
            gk.set_base_commit("feature", oid).unwrap();

            // Both keys landed in the repository's local config.
            let local = std::fs::read_to_string(repo.path().join(".git/config")).unwrap();
            assert!(
                local.contains("gk-parent = main"),
                "local config is missing `gk-parent`:\n{local}"
            );
            assert!(
                local.contains(&format!("gk-base-commit = {oid_str}")),
                "local config is missing `gk-base-commit`:\n{local}"
            );

            // Nothing leaked into a global config: with `HOME` and
            // `XDG_CONFIG_HOME` pointed at fresh temp dirs, neither global
            // config file should have been created at all.
            let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
            let xdg = std::path::PathBuf::from(std::env::var("XDG_CONFIG_HOME").unwrap());
            assert!(
                !home.join(".gitconfig").exists(),
                "`$HOME/.gitconfig` was created"
            );
            assert!(
                !xdg.join("git/config").exists(),
                "`$XDG_CONFIG_HOME/git/config` was created"
            );

            // Unsetting removes the parent key from the local file.
            gk.set_parent("feature", None).unwrap();
            let local = std::fs::read_to_string(repo.path().join(".git/config")).unwrap();
            assert!(
                !local.contains("gk-parent"),
                "`gk-parent` is still present after unset:\n{local}"
            );
            assert_eq!(gk.parent("feature").unwrap(), None);
        });
    }

    #[test]
    fn local_write_shadows_global_value() {
        run_with_clean_global_config(
            "parent_metadata_tests::local_write_shadows_global_value",
            || {
                // Pre-write a value for the same key into the global config.
                let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
                std::fs::write(
                    home.join(".gitconfig"),
                    "[branch \"feature\"]\n\tgk-parent = global-parent\n",
                )
                .unwrap();

                let repo = TestRepo::new("main");
                let gk = repo.keeper();

                gk.set_parent("feature", Some("local-parent")).unwrap();

                // Reads consult every level, highest priority first, so the
                // value just written to the local config wins over the global one.
                assert_eq!(
                    gk.parent("feature").unwrap().as_deref(),
                    Some("local-parent"),
                    "the local write did not shadow the global value"
                );
            },
        );
    }
}

#[cfg(test)]
mod parent_ref_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn no_parent_is_none() {
        let repo = TestRepo::new("main");

        // No remote is configured at all, so this also pins that resolving a
        // branch without a recorded parent never consults one.
        assert_eq!(
            repo.keeper().parent_ref("feature").unwrap(),
            None,
            "a branch based on the default branch has no parent ref"
        );
    }

    #[test]
    fn resolves_local_parent() {
        let repo = TestRepo::new("main");
        repo.git_run(&["branch", "topic"]);
        repo.keeper().set_parent("feature", Some("topic")).unwrap();

        assert_eq!(
            repo.keeper().parent_ref("feature").unwrap().as_deref(),
            Some("refs/heads/topic"),
            "a parent that exists locally resolves to the local branch; no remote is \
             configured, so the local hit must come before any remote lookup"
        );
    }

    #[test]
    fn resolves_remote_only_parent() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main"); // no remote named `origin`
        repo.git_run(&["branch", "topic"]);
        repo.git_run(&["push", "-q", "upstream", "topic"]);
        repo.git_run(&["fetch", "-q", "upstream"]);
        repo.git_run(&["branch", "-D", "topic"]); // only the remote copy remains
        repo.keeper().set_parent("feature", Some("topic")).unwrap();

        assert_eq!(
            repo.keeper().parent_ref("feature").unwrap().as_deref(),
            Some("refs/remotes/upstream/topic"),
            "a parent that exists only on the default remote resolves there"
        );
    }

    #[test]
    fn missing_parent_names_the_branch_and_suggests_reparent() {
        let mut repo = TestRepo::new("main");
        // A default remote exists, so the failure is about the missing parent
        // and not about a missing remote.
        repo.add_origin("main");
        repo.keeper().set_parent("feature", Some("ghost")).unwrap();

        let err = repo.keeper().parent_ref("feature").unwrap_err();
        assert_eq!(
            err.code(),
            git2::ErrorCode::NotFound,
            "a parent found nowhere must be reported with NotFound"
        );
        let message = err.message();
        for expected in ["feature", "ghost", "reparent"] {
            assert!(
                message.contains(expected),
                "the missing-parent error must mention `{expected}`, got: {message}"
            );
        }
    }

    #[test]
    fn local_parent_wins_over_remote_of_same_name() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("upstream", "main");
        repo.git_run(&["branch", "topic"]);
        repo.git_run(&["push", "-q", "upstream", "topic"]);
        repo.git_run(&["fetch", "-q", "upstream"]);

        // Move the local branch past the remote copy of the same name.
        repo.write_file("local-only.txt", "unpushed");
        repo.commit_all("unpushed local commit");
        repo.git_run(&["branch", "-f", "topic", "HEAD"]);
        repo.keeper().set_parent("feature", Some("topic")).unwrap();

        assert_eq!(
            repo.keeper().parent_ref("feature").unwrap().as_deref(),
            Some("refs/heads/topic"),
            "the local branch wins over the remote branch of the same name, which points \
             at a different commit"
        );
    }
}

#[cfg(test)]
mod children_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn chain_returns_only_direct_children() {
        let repo = TestRepo::new("main");
        repo.keeper().create("A", Some("main"), false).unwrap();
        repo.keeper().create("B", Some("A"), false).unwrap();
        repo.keeper().create("C", Some("B"), false).unwrap();

        assert_eq!(
            repo.keeper().children("A").unwrap(),
            vec!["B".to_string()],
            "B is stacked directly on A"
        );
        assert_eq!(
            repo.keeper().children("B").unwrap(),
            vec!["C".to_string()],
            "C is stacked directly on B"
        );
        assert_eq!(
            repo.keeper().children("C").unwrap(),
            Vec::<String>::new(),
            "C has no children stacked on it"
        );
    }

    #[test]
    fn managed_branch_without_children_is_empty() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("feature", Some("main"), false)
            .unwrap();

        assert_eq!(
            repo.keeper().children("feature").unwrap(),
            Vec::<String>::new(),
            "a leaf branch has nothing stacked on it"
        );
    }

    #[test]
    fn unmanaged_branch_is_empty() {
        let repo = TestRepo::new("main");

        assert_eq!(
            repo.keeper().children("ghost").unwrap(),
            Vec::<String>::new(),
            "a branch that is not managed at all yields an empty Vec, not an error"
        );
    }

    #[test]
    fn stale_parent_without_worktree_is_ignored() {
        let repo = TestRepo::new("main");
        repo.keeper().set_parent("ghost", Some("main")).unwrap();

        assert_eq!(
            repo.keeper().children("main").unwrap(),
            Vec::<String>::new(),
            "a gk-parent for a branch with no managed worktree is not a live child"
        );
    }

    #[test]
    fn slashed_child_name_is_found() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("feature/nested", Some("main"), false)
            .unwrap();

        assert_eq!(
            repo.keeper().children("main").unwrap(),
            vec!["feature/nested".to_string()],
            "the branch name keeps its `/`, not the mangled worktree name \
             `feature-nested`"
        );
    }

    #[test]
    fn children_are_sorted() {
        let repo = TestRepo::new("main");
        repo.keeper().create("zeta", Some("main"), false).unwrap();
        repo.keeper().create("alpha", Some("main"), false).unwrap();

        assert_eq!(
            repo.keeper().children("main").unwrap(),
            vec!["alpha".to_string(), "zeta".to_string()],
            "children are sorted by name, not creation or iteration order"
        );
    }

    #[test]
    fn detached_managed_worktree_is_skipped() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("feature", Some("main"), false)
            .unwrap();
        repo.git_run(&["-C", ".git/gitkeeper/feature", "checkout", "-q", "--detach"]);

        assert_eq!(
            repo.keeper().children("main").unwrap(),
            Vec::<String>::new(),
            "a detached managed worktree is skipped, not a confusing failure"
        );
    }
}

#[cfg(test)]
mod remove_reparent_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn removing_a_middle_branch_reparents_its_child() {
        let repo = TestRepo::new("main");
        repo.keeper().create("A", Some("main"), false).unwrap();
        repo.keeper().create("B", Some("A"), false).unwrap();
        repo.keeper().create("C", Some("B"), false).unwrap();
        let c_base = repo.keeper().base_commit("C").unwrap();

        repo.keeper().remove_and_reparent("B", false).unwrap();

        assert!(!repo.has_branch("B"), "the removed branch is gone");
        assert_eq!(
            repo.keeper().parent("C").unwrap(),
            Some("A".to_string()),
            "C is reparented to the removed branch's own parent"
        );
        assert_eq!(
            repo.keeper().base_commit("C").unwrap(),
            c_base,
            "C's base commit is a bookmark in its own history and is kept"
        );
        assert_eq!(
            repo.keeper().children("A").unwrap(),
            vec!["C".to_string()],
            "C is now stacked directly on A"
        );
    }

    #[test]
    fn removing_a_branch_without_a_parent_unsets_its_children_parent() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("A", None, false).unwrap();
        repo.keeper().create("B", Some("A"), false).unwrap();
        let b_base = repo.keeper().base_commit("B").unwrap();

        repo.keeper().remove_and_reparent("A", false).unwrap();

        assert!(!repo.has_branch("A"), "the removed branch is gone");
        assert_eq!(
            repo.keeper().parent("B").unwrap(),
            None,
            "B's parent is unset, so B falls back to the default branch"
        );
        assert_eq!(
            repo.keeper().base_commit("B").unwrap(),
            b_base,
            "B's base commit is kept"
        );
    }

    #[test]
    fn removing_a_childless_branch_writes_no_metadata() {
        let repo = TestRepo::new("main");
        repo.keeper().create("other", Some("main"), false).unwrap();
        repo.keeper()
            .create("feature", Some("main"), false)
            .unwrap();
        let other_parent = repo.keeper().parent("other").unwrap();
        let other_base = repo.keeper().base_commit("other").unwrap();

        repo.keeper().remove_and_reparent("feature", false).unwrap();

        assert!(!repo.has_branch("feature"), "the removed branch is gone");
        assert_eq!(
            repo.keeper().parent("feature").unwrap(),
            None,
            "deleting the branch removed its whole config section"
        );
        assert_eq!(
            repo.keeper().base_commit("feature").unwrap(),
            None,
            "the branch's base commit is gone with it"
        );
        assert_eq!(
            repo.keeper().parent("other").unwrap(),
            other_parent,
            "a sibling's metadata is untouched"
        );
        assert_eq!(
            repo.keeper().base_commit("other").unwrap(),
            other_base,
            "a sibling's base commit is untouched"
        );
    }

    #[test]
    fn a_dirty_worktree_without_force_leaves_children_untouched() {
        let repo = TestRepo::new("main");
        repo.keeper().create("A", Some("main"), false).unwrap();
        repo.keeper().create("B", Some("A"), false).unwrap();
        repo.keeper().create("C", Some("B"), false).unwrap();
        let c_base = repo.keeper().base_commit("C").unwrap();
        repo.write_file(".git/gitkeeper/B/dirty.txt", "x");

        let err = repo.keeper().remove_and_reparent("B", false).unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::GenericError);
        assert!(repo.has_branch("B"), "the refused removal leaves B alone");
        assert_eq!(
            repo.keeper().parent("C").unwrap(),
            Some("B".to_string()),
            "C still points at B, which still exists"
        );
        assert_eq!(repo.keeper().base_commit("C").unwrap(), c_base);

        repo.keeper().remove_and_reparent("B", true).unwrap();

        assert!(!repo.has_branch("B"), "the forced removal succeeds");
        assert_eq!(
            repo.keeper().parent("C").unwrap(),
            Some("A".to_string()),
            "the force path reaches the same reparenting"
        );
    }

    #[test]
    fn a_missing_managed_worktree_is_a_not_found_error() {
        let repo = TestRepo::new("main");

        let err = repo
            .keeper()
            .remove_and_reparent("ghost", false)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::NotFound);
        assert_eq!(
            repo.keeper().children("main").unwrap(),
            Vec::<String>::new(),
            "nothing changed: no panic, no config writes"
        );
    }

    #[test]
    fn one_failure_does_not_stop_the_others() {
        let repo = TestRepo::new("main");
        repo.keeper().create("bad", Some("main"), false).unwrap();
        repo.keeper()
            .create("badchild", Some("bad"), false)
            .unwrap();
        repo.keeper().create("good", Some("main"), false).unwrap();
        repo.keeper()
            .create("goodchild", Some("good"), false)
            .unwrap();
        let goodchild_base = repo.keeper().base_commit("goodchild").unwrap();
        repo.write_file(".git/gitkeeper/bad/dirty.txt", "x");

        let err = repo.keeper().remove_and_reparent("bad", false).unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::GenericError);
        assert_eq!(
            repo.keeper().parent("badchild").unwrap(),
            Some("bad".to_string()),
            "the failed removal leaves its child pointing at the branch that survives"
        );

        repo.keeper().remove_and_reparent("good", false).unwrap();

        assert!(!repo.has_branch("good"));
        assert_eq!(
            repo.keeper().parent("goodchild").unwrap(),
            Some("main".to_string()),
            "goodchild is reparented to good's parent"
        );
        assert_eq!(
            repo.keeper().base_commit("goodchild").unwrap(),
            goodchild_base,
            "goodchild's base commit is kept"
        );
    }
}

#[cfg(test)]
mod push_tests {
    use crate::testutil::TestRepo;

    /// The sha of a branch as seen on `remote`, read with `ls-remote`.
    fn remote_sha(repo: &TestRepo, remote: &str, name: &str) -> String {
        repo.git_stdout(&["ls-remote", remote, &format!("refs/heads/{name}")])
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    }

    #[test]
    fn push_creates_remote_branch_and_sets_upstream() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, false).unwrap();

        wt.push("origin", false).unwrap();

        assert_eq!(
            remote_sha(&repo, "origin", "feature"),
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            "origin/feature should equal the local branch"
        );
        assert_eq!(
            repo.git_stdout(&["config", "branch.feature.remote"]),
            "origin",
            "the upstream remote is recorded"
        );
        assert_eq!(
            repo.git_stdout(&["config", "branch.feature.merge"]),
            "refs/heads/feature",
            "the upstream merge ref is recorded"
        );
    }

    #[test]
    fn push_force_overwrites_an_ahead_remote_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, false).unwrap();
        let local_feature = repo.git_stdout(&["rev-parse", "refs/heads/feature"]);

        // Put origin/feature ahead of local feature so a plain push is non-fast-forward.
        repo.write_file("origin-extra.txt", "ahead");
        repo.commit_all("origin-only commit");
        let ahead = repo.git_stdout(&["rev-parse", "main"]);
        repo.git_run(&["push", "-q", "origin", "main:refs/heads/feature"]);
        assert_eq!(remote_sha(&repo, "origin", "feature"), ahead);

        let _ = wt.push("origin", false);
        assert_eq!(
            remote_sha(&repo, "origin", "feature"),
            ahead,
            "a non-force push must leave an ahead remote branch untouched"
        );

        repo.git_run(&["fetch", "-q", "origin"]);

        wt.push("origin", true).unwrap();
        assert_eq!(
            remote_sha(&repo, "origin", "feature"),
            local_feature,
            "force push overwrites the remote branch"
        );
    }

    #[test]
    fn push_force_creates_a_new_remote_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, false).unwrap();

        wt.push("origin", true).unwrap();

        assert_eq!(
            remote_sha(&repo, "origin", "feature"),
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            "the force push creates the remote branch"
        );
    }

    #[test]
    fn push_force_refuses_when_the_remote_moved_since_the_last_fetch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, false).unwrap();
        wt.push("origin", false).unwrap();
        let local_feature = repo.git_stdout(&["rev-parse", "refs/heads/feature"]);

        // A raw push from this repo updates the tracking ref too, so pin it
        // back to the commit we last saw.
        repo.write_file("origin-extra.txt", "ahead");
        repo.commit_all("origin-only commit");
        let ahead = repo.git_stdout(&["rev-parse", "main"]);
        repo.git_run(&["push", "-q", "origin", "main:refs/heads/feature"]);
        repo.git_run(&[
            "update-ref",
            "refs/remotes/origin/feature",
            local_feature.as_str(),
        ]);

        let err = wt.push("origin", true).unwrap_err();
        assert!(
            err.message().contains("stale info"),
            "expected a stale-info rejection, got: {err}"
        );
        assert_eq!(
            remote_sha(&repo, "origin", "feature"),
            ahead,
            "the refused push must leave the remote branch untouched"
        );
    }

    #[test]
    fn push_force_refuses_when_the_remote_exists_but_the_tracking_ref_does_not() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, false).unwrap();

        repo.write_file("origin-extra.txt", "remote only");
        repo.commit_all("origin-only commit");
        let ahead = repo.git_stdout(&["rev-parse", "main"]);
        repo.git_run(&["push", "-q", "origin", "main:refs/heads/feature"]);
        repo.git_run(&["update-ref", "-d", "refs/remotes/origin/feature"]);

        let err = wt.push("origin", true).unwrap_err();
        assert!(
            err.message().contains("stale info"),
            "expected a stale-info rejection, got: {err}"
        );
        assert_eq!(
            remote_sha(&repo, "origin", "feature"),
            ahead,
            "the refused push must leave the remote branch untouched"
        );
    }

    #[test]
    fn push_pushes_to_and_records_the_given_remote() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.add_remote("upstream", "main");
        let wt = repo.keeper().create("feature", None, false).unwrap();

        wt.push("upstream", false).unwrap();

        assert_eq!(
            remote_sha(&repo, "upstream", "feature"),
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            "upstream/feature should equal the local branch"
        );
        assert!(
            !repo
                .git_stdout(&["ls-remote", "origin"])
                .contains("refs/heads/feature"),
            "origin/feature must not be created"
        );
        assert_eq!(
            repo.git_stdout(&["config", "branch.feature.remote"]),
            "upstream",
            "the upstream remote is recorded"
        );
    }
}

#[cfg(test)]
mod sync_status_tests {
    use crate::testutil::TestRepo;
    use crate::{BranchState, GitKeeper, Worktree};

    /// Create a feature worktree based on origin/main (as of now) and return it.
    fn created(repo: &mut TestRepo) -> Worktree {
        repo.add_origin("main");
        repo.keeper().create("feature", None, false).unwrap()
    }

    #[test]
    fn unpushed_branch_is_not_pushed() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);

        assert_eq!(
            wt.sync_status("origin").unwrap(),
            Some(BranchState::NotPushed),
            "a branch the remote does not have is not pushed"
        );
    }

    #[test]
    fn pushed_branch_is_in_sync() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);

        wt.push("origin", false).unwrap();

        assert_eq!(
            wt.sync_status("origin").unwrap(),
            Some(BranchState::AheadBehind {
                ahead: 0,
                behind: 0
            }),
            "a freshly pushed branch is in sync; note this also requires the push \
             to leave a refs/remotes/origin/feature tracking ref behind"
        );
    }

    #[test]
    fn local_commits_after_the_push_count_as_ahead() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);
        wt.push("origin", false).unwrap();
        let wt_str = wt.path().to_str().unwrap();
        repo.git_run(&["-C", wt_str, "commit", "--allow-empty", "-q", "-m", "ahead"]);
        repo.git_run(&[
            "-C",
            wt_str,
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "ahead again",
        ]);

        assert_eq!(
            wt.sync_status("origin").unwrap(),
            Some(BranchState::AheadBehind {
                ahead: 2,
                behind: 0
            }),
            "the two local commits count as ahead"
        );
    }

    #[test]
    fn remote_commits_beyond_the_push_count_as_behind() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);
        wt.push("origin", false).unwrap();

        // A commit landing on origin/feature without moving the local branch.
        repo.git_run(&["switch", "-q", "-c", "advance", "origin/feature"]);
        repo.write_file("remote.txt", "remote content");
        repo.commit_all("remote commit");
        repo.git_run(&["push", "-q", "origin", "advance:refs/heads/feature"]);
        repo.git_run(&["switch", "-q", "main"]);
        repo.git_run(&["branch", "-q", "-D", "advance"]);
        repo.git_run(&["fetch", "-q", "origin"]);

        assert_eq!(
            wt.sync_status("origin").unwrap(),
            Some(BranchState::AheadBehind {
                ahead: 0,
                behind: 1
            }),
            "the remote-only commit counts as behind"
        );
    }

    #[test]
    fn diverged_branch_is_ahead_and_behind() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);
        wt.push("origin", false).unwrap();
        let wt_str = wt.path().to_str().unwrap();
        repo.git_run(&["-C", wt_str, "commit", "--allow-empty", "-q", "-m", "ahead"]);

        repo.git_run(&["switch", "-q", "-c", "advance", "origin/feature"]);
        repo.write_file("remote.txt", "remote content");
        repo.commit_all("remote commit");
        repo.git_run(&["push", "-q", "origin", "advance:refs/heads/feature"]);
        repo.git_run(&["switch", "-q", "main"]);
        repo.git_run(&["branch", "-q", "-D", "advance"]);
        repo.git_run(&["fetch", "-q", "origin"]);

        assert_eq!(
            wt.sync_status("origin").unwrap(),
            Some(BranchState::AheadBehind {
                ahead: 1,
                behind: 1
            }),
            "one commit on each side counts as ahead and behind"
        );
    }

    #[test]
    fn detached_worktree_has_no_branch_to_compare() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);
        repo.git_run(&["-C", wt.path().to_str().unwrap(), "switch", "--detach"]);

        let gk = GitKeeper::discover(wt.path()).unwrap();
        let wt = gk
            .managed_worktrees()
            .unwrap()
            .map(|wt| wt.unwrap())
            .next()
            .unwrap();

        assert_eq!(
            wt.sync_status("origin").unwrap(),
            None,
            "a detached worktree has no branch and so no sync status"
        );
    }

    #[test]
    fn gitkeeper_sync_status_is_for_the_current_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        // An unpushed local commit on main.
        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");

        let gk = repo.keeper();
        assert_eq!(
            gk.sync_status("origin").unwrap(),
            Some(BranchState::AheadBehind {
                ahead: 1,
                behind: 0
            }),
            "the current branch (main) is compared against origin/main"
        );
    }

    #[test]
    fn detached_head_has_no_sync_status() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["switch", "--detach"]);

        assert_eq!(
            repo.keeper().sync_status("origin").unwrap(),
            None,
            "a detached HEAD has no branch to compare"
        );
    }

    #[test]
    fn is_dirty_reflects_uncommitted_and_untracked_files() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);
        let path = wt.path().to_path_buf();

        assert!(!wt.is_dirty().unwrap(), "a fresh worktree is clean");

        std::fs::write(path.join("README.md"), "uncommitted").unwrap();
        assert!(
            wt.is_dirty().unwrap(),
            "a modified tracked file counts as dirty"
        );
    }

    #[test]
    fn is_dirty_counts_untracked_files_like_porcelain_status() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo);

        std::fs::write(wt.path().join("untracked.txt"), "new").unwrap();

        assert!(
            wt.is_dirty().unwrap(),
            "an untracked file counts as dirty, like `git status --porcelain`"
        );
    }

    #[test]
    fn ignored_files_do_not_count_as_dirty() {
        let repo = TestRepo::new("main");

        repo.write_file(".gitignore", "ignored.log\n");
        repo.commit_all("add gitignore");
        repo.write_file("ignored.log", "junk");

        assert!(
            !repo.keeper().is_dirty().unwrap(),
            "ignored files must not count as dirty, like `git status`"
        );

        repo.write_file("untracked.log", "new");
        assert!(
            repo.keeper().is_dirty().unwrap(),
            "untracked files must still count as dirty, like `git status`"
        );
    }

    #[test]
    fn gitkeeper_is_dirty_reflects_the_main_worktree() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        assert!(!repo.keeper().is_dirty().unwrap(), "a fresh repo is clean");

        std::fs::write(repo.path().join("README.md"), "uncommitted").unwrap();
        assert!(
            repo.keeper().is_dirty().unwrap(),
            "uncommitted changes are dirty"
        );
    }
}

#[cfg(test)]
mod pull_tests {
    use crate::testutil::TestRepo;

    /// Advance `origin/main` by one commit on top of `base` (a rev on the
    /// current branch), without moving the local main branch and without
    /// touching uncommitted work in the working tree: commit the new file on
    /// a throwaway side branch and push it to the remote main ref, like a
    /// commit landing on the remote elsewhere.
    fn advance_remote(repo: &TestRepo, base: &str, file: &str, msg: &str) {
        repo.git_run(&["switch", "-q", "-c", "advance", base]);
        repo.write_file(file, "remote content");
        // Stage only the new file: `commit_all` would also sweep in any
        // uncommitted changes the test has left in the working tree.
        repo.git_run(&["add", file]);
        repo.git_run(&["commit", "-q", "-m", msg]);
        repo.git_run(&["push", "-q", "origin", "advance:refs/heads/main"]);
        repo.git_run(&["switch", "-q", "main"]);
        repo.git_run(&["branch", "-q", "-D", "advance"]);
    }

    #[test]
    fn pull_fast_forward_updates_branch_and_worktree() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        advance_remote(&repo, "HEAD", "remote.txt", "remote commit");

        let mut keeper = repo.keeper();
        keeper.pull("origin").unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the branch is fast-forwarded to origin/main"
        );
        assert_ne!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the branch actually moved"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("remote.txt")).unwrap(),
            "remote content",
            "the worktree is synced to the new head"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s"]),
            "remote commit\ninitial",
            "the history is the remote's, with nothing replayed on top"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn pull_rebase_diverged_history() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        // A remote commit on top of the base commit, not the local one.
        advance_remote(&repo, "main~1", "remote.txt", "remote commit");

        let mut keeper = repo.keeper();
        keeper.pull("origin").unwrap();

        assert_eq!(
            repo.git_stdout(&["log", "--format=%s"]),
            "local commit\nremote commit\ninitial",
            "the local commit is replayed on top of the remote commit"
        );
        assert_ne!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the local commit is rebased into a new commit"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("local.txt")).unwrap(),
            "local content",
            "the local change survives the rebase"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("remote.txt")).unwrap(),
            "remote content",
            "the remote change is present"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn pull_autostash_restores_uncommitted_changes() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        // Uncommitted work: a modified tracked file and an untracked file.
        std::fs::write(repo.path().join("README.md"), "## WIP (uncommitted)").unwrap();
        std::fs::write(repo.path().join("untracked.txt"), "leave me").unwrap();

        advance_remote(&repo, "HEAD", "remote.txt", "remote commit");

        let mut keeper = repo.keeper();
        keeper.pull("origin").unwrap();

        assert_eq!(
            std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
            "## WIP (uncommitted)",
            "the stashed change is restored to the worktree"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("untracked.txt")).unwrap(),
            "leave me",
            "untracked files are left in place"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("remote.txt")).unwrap(),
            "remote content",
            "the remote commit is applied"
        );
        assert!(
            repo.git_stdout(&["stash", "list"]).is_empty(),
            "the stash is popped, leaving an empty stash list"
        );
        let status = repo.git_stdout(&["status", "--porcelain"]);
        assert!(
            status.lines().any(|line| line.ends_with("README.md")),
            "the restored change shows as a modification, status: {status:?}"
        );
    }

    #[test]
    fn pull_conflict_aborts_and_restores_state() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        // The remote commit adds the same file, so replaying the local commit
        // on top of it conflicts.
        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let mut keeper = repo.keeper();
        assert!(
            keeper.pull("origin").is_err(),
            "a conflicting rebase must fail"
        );

        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the branch is back where it started"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("x.txt")).unwrap(),
            "local content",
            "the worktree is restored"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
        assert!(
            !repo.path().join(".git/rebase-apply").exists()
                && !repo.path().join(".git/rebase-merge").exists(),
            "no rebase state is left behind"
        );
    }

    #[test]
    fn pull_conflict_with_dirty_tree_restores_stash() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        // Uncommitted work the rebase does not touch.
        std::fs::write(repo.path().join("README.md"), "## WIP (uncommitted)").unwrap();

        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let mut keeper = repo.keeper();
        assert!(
            keeper.pull("origin").is_err(),
            "a conflicting rebase must fail"
        );

        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the branch is back where it started"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("x.txt")).unwrap(),
            "local content",
            "the worktree is restored"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
            "## WIP (uncommitted)",
            "the stashed change is restored to the worktree"
        );
        assert!(
            repo.git_stdout(&["stash", "list"]).is_empty(),
            "the stash is popped back on failure"
        );
    }

    #[test]
    fn pull_errors_when_no_upstream_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["switch", "-q", "-c", "feature"]);

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin").unwrap_err();
        assert!(
            err.to_string().contains("no upstream branch"),
            "the error names the missing upstream, got: {err}"
        );
    }

    #[test]
    fn pull_errors_when_detached() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["switch", "--detach"]);

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin").unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("detached"),
            "the error explains the detached head, got: {err}"
        );
    }

    #[test]
    fn pull_errors_when_no_remote() {
        let repo = TestRepo::new("main"); // no origin
        let mut keeper = repo.keeper();
        assert!(
            keeper.pull("origin").is_err(),
            "with no origin there is nothing to pull from"
        );
    }

    #[test]
    fn pull_noop_when_up_to_date() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        let mut keeper = repo.keeper();
        keeper.pull("origin").unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "nothing moves when the branch is up to date"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is untouched"
        );
    }

    #[test]
    fn pull_noop_when_local_ahead() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        // An unpushed local commit: origin/main is behind local main.
        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        let mut keeper = repo.keeper();
        keeper.pull("origin").unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "a branch ahead of its upstream is up to date and left untouched"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s"]),
            "local commit\ninitial",
            "the local commit is not needlessly rebased"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is untouched"
        );
    }
}

#[cfg(test)]
mod auth_tests {
    use crate::auth::{
        CredentialGate, approve, prompt_disabled, remote_callbacks, resolve, resolve_and_capture,
        ssl_no_verify,
    };
    use git2::{Config, ConfigLevel, CredentialType, ErrorCode};
    use std::path::Path;
    use std::sync::Mutex;

    const URL: &str = "https://example.com/repo.git";

    /// A hermetic configuration: a fresh [`Config`] holding a single temp
    /// file with the given `key = value` settings, so the real user's
    /// configuration is never read.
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

    /// An inline `credential.helper` value that touches `marker` when it
    /// runs, then prints the given username and, optionally, password — a
    /// marker proving the helper was (or was not) reached.
    fn helper_that_touches(marker: &Path, username: &str, password: Option<&str>) -> String {
        let mut body = format!("touch {}", marker.display());
        body.push_str(&format!("; echo username={username}"));
        if let Some(password) = password {
            body.push_str(&format!("; echo password={password}"));
        }
        // POSIX sh requires `;` or `&` before a closing `}` of a brace group.
        format!("!f() {{ {body}; }}; f")
    }

    /// An inline `credential.helper` value that only prints a password when
    /// the `username=` line on its stdin matches `expected_username` — an
    /// oracle proving which username gitkeeper handed to the helper.
    fn helper_oracle(expected_username: &str) -> String {
        format!(
            "!f() {{ if grep -q '^username={expected_username}$'; then \
             echo username={expected_username}; echo password=oraclepassword; fi }}; f"
        )
    }

    /// A hermetic configuration written to the file as-is, so that multiple
    /// `credential.helper` entries (a multivar) can coexist — `set_str`
    /// would collapse them into one.
    fn test_config_raw(contents: &str) -> (Config, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config");
        std::fs::write(&path, contents).unwrap();
        let mut config = Config::new().unwrap();
        config.add_file(&path, ConfigLevel::App, false).unwrap();
        (config, tmp)
    }

    /// An inline `credential.helper` that records its verb and the full
    /// request on its stdin — an oracle for the helper protocol (`get` and
    /// `store`).
    fn helper_recorder(out_dir: &Path) -> String {
        format!(
            "!f() {{ echo \"$1\" > {}; cat > {}; }}; f",
            out_dir.join("verb").display(),
            out_dir.join("stdin").display()
        )
    }

    /// An oracle helper that succeeds only when its stdin matches
    /// `expect_path`: `Some(path)` requires a `path=` line with exactly
    /// that path; `None` requires that no `path=` line at all.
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
    fn configured_pair_beats_incomplete_host_level_and_helper() {
        // Bind the tempdir: dropping it would delete the marker's parent.
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[
            (
                "credential.https://example.com/repo.git.username",
                "exactuser",
            ),
            (
                "credential.https://example.com/repo.git.password",
                "exactpassword",
            ),
            // An incomplete host level: a username without a password.
            ("credential.https://example.com.username", "hostuser"),
            // The exact-URL level is in scope only because the path is
            // part of the credential scope (useHttpPath defaults to false).
            ("credential.useHttpPath", "true"),
            (
                "credential.helper",
                &helper_that_touches(&marker, "helperuser", Some("helperpassword")),
            ),
        ]);

        let cred = resolve(&config, URL, None, false).unwrap().cred;
        assert_userpass(&cred);
        assert!(
            !marker.exists(),
            "the helper must not run when a pair is configured"
        );
    }

    #[test]
    fn configured_pair_at_host_level() {
        // Bind the tempdir: dropping it would delete the marker's parent.
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[
            ("credential.https://example.com.username", "hostuser"),
            ("credential.https://example.com.password", "hostpassword"),
            (
                "credential.helper",
                &helper_that_touches(&marker, "helperuser", Some("helperpassword")),
            ),
        ]);

        // A non-standard port keeps the exact-URL key distinct from the host.
        let url = "https://example.com:8443/repo.git";
        let cred = resolve(&config, url, None, false).unwrap().cred;
        assert_userpass(&cred);
        assert!(
            !marker.exists(),
            "the helper must not run when a pair is configured"
        );
    }

    #[test]
    fn configured_pair_skips_incomplete_exact_level() {
        // Bind the tempdir: dropping it would delete the marker's parent.
        let marker_dir = tempfile::tempdir().unwrap();
        let marker = marker_dir.path().join("helper-ran");
        let (config, _) = test_config(&[
            // An incomplete exact level: a username without a password.
            (
                "credential.https://example.com/repo.git.username",
                "exactuser",
            ),
            ("credential.https://example.com.username", "hostuser"),
            ("credential.https://example.com.password", "hostpassword"),
            // The exact-URL level is in scope only because the path is
            // part of the credential scope (useHttpPath defaults to false).
            ("credential.useHttpPath", "true"),
            (
                "credential.helper",
                &helper_that_touches(&marker, "helperuser", Some("helperpassword")),
            ),
        ]);

        let cred = resolve(&config, URL, None, false).unwrap().cred;
        assert_userpass(&cred);
        assert!(
            !marker.exists(),
            "the helper must not run when a pair is configured"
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
            // The exact-URL level is in scope only because the path is
            // part of the credential scope (useHttpPath defaults to false).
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
        // Bind the tempdir: dropping it would delete the marker's parent.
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
        // Bind the tempdir: dropping it would delete the marker's parent.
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
    fn git_terminal_prompt_values_that_disable_prompting() {
        // Falsy values (case-insensitive, surrounding whitespace ignored).
        assert!(prompt_disabled(""));
        assert!(prompt_disabled("0"));
        assert!(prompt_disabled("false"));
        assert!(prompt_disabled("FALSE"));
        assert!(prompt_disabled("no"));
        assert!(prompt_disabled("OFF"));
        assert!(prompt_disabled(" False "));
        // Truthy values keep prompting enabled.
        assert!(!prompt_disabled("1"));
        assert!(!prompt_disabled("true"));
        assert!(!prompt_disabled("yes"));
        assert!(!prompt_disabled("on"));
        // An unrecognized non-empty value is treated as enabled (lenient;
        // git would abort with a parse error here).
        assert!(!prompt_disabled("banana"));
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
    fn ssh_username_from_host_config() {
        let (config, _) = test_config(&[("credential.ssh://example.com.username", "git")]);

        let cred = resolve(&config, "ssh://example.com/repo.git", None, false)
            .unwrap()
            .cred;
        assert_ssh_key(&cred);
    }

    /// An IPv6 literal host (`[::1]`) is kept whole when deriving the
    /// `protocol://host` configuration level, so `credential.ssh://[::1].*` is
    /// found. (F5)
    #[test]
    fn ssh_ipv6_host_uses_host_config() {
        let (config, _) = test_config(&[("credential.ssh://[::1].username", "git")]);

        let cred = resolve(&config, "ssh://[::1]:2222/repo.git", None, false)
            .unwrap()
            .cred;
        assert_ssh_key(&cred);
    }

    #[test]
    fn ssh_username_from_global_config() {
        let (config, _) = test_config(&[("credential.username", "git")]);

        let cred = resolve(&config, "ssh://example.com/repo.git", None, false)
            .unwrap()
            .cred;
        assert_ssh_key(&cred);
    }

    #[test]
    fn ssh_without_username_and_prompting_disabled_errors() {
        let (config, _) = test_config(&[]);

        let err = resolve(&config, "ssh://example.com/repo.git", None, false)
            .err()
            .expect("no username to authenticate with");
        assert_eq!(err.code(), ErrorCode::Auth);
    }

    /// libgit2's ssh transport re-invokes the credentials callback while
    /// authentication keeps failing (`GIT_EAUTH`), so a deterministic
    /// callback would spin forever. The first attempt for a
    /// `(url, username)` pair is allowed through; a retry for the same pair —
    /// exactly what the retry loop does — must return a definitive error
    /// instead. (F1)
    #[test]
    fn gate_breaks_ssh_retry_loop() {
        let mut gate = CredentialGate::new();

        // The first attempt is recorded and allowed through.
        gate.record("ssh://git@example.com/repo.git", Some("git"))
            .expect("the first attempt is recorded, not an error");

        // A retry for the same (url, username) fails, breaking the loop.
        let err = gate
            .record("ssh://git@example.com/repo.git", Some("git"))
            .expect_err("a repeated attempt must fail with an authentication error");
        assert_eq!(err.code(), ErrorCode::Auth);

        // A different username is a fresh attempt and is allowed through.
        gate.record("ssh://git@example.com/repo.git", Some("other"))
            .expect("a different username is a new attempt");
    }

    /// An `https` URL with a port and a `user@` must not be misrouted to the
    /// ssh-agent as if it were scp-like. With prompting disabled and no
    /// credentials, it must fail rather than yield an ssh-key credential. (F3)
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

    /// A userless scp-like URL (`host:path`) routes to the ssh-agent, as
    /// libgit2 and git accept it. (F3)
    #[test]
    fn userless_scp_like_routes_to_agent() {
        let (config, _) = test_config(&[]);

        let cred = resolve(&config, "localhost:2022/repo.git", Some("git"), false)
            .expect("a userless scp-like URL must be treated as ssh")
            .cred;
        assert_ssh_key(&cred);
    }

    /// A userless scp-like URL with no username and prompting disabled fails
    /// with an authentication error (it is not silently handed to the agent).
    #[test]
    fn userless_scp_like_without_username_errors() {
        let (config, _) = test_config(&[]);

        let err = resolve(&config, "localhost:2022/repo.git", None, false)
            .err()
            .expect("no username and no prompting means no ssh credential");
        assert_eq!(err.code(), ErrorCode::Auth);
    }

    /// The username embedded in the URL beats a configured
    /// `credential.username` when seeding a helper: the helper must receive
    /// the URL's username on stdin. (F6)
    #[test]
    fn url_username_beats_configured_username_for_helper() {
        let (config, _) = test_config(&[
            ("credential.username", "configuser"),
            ("credential.helper", &helper_oracle("urluser")),
        ]);

        // The oracle only emits a password if it saw `username=urluser` on
        // stdin; if the configured username won instead it would emit nothing
        // and resolution would fall through to an error.
        let cred = resolve(&config, URL, Some("urluser"), false)
            .expect("the helper received the URL-embedded username")
            .cred;
        assert_userpass(&cred);
    }

    /// `approve` runs the helper with the `store` verb and the full
    /// credential request — protocol, host, username, and password — on
    /// stdin, blank-line terminated; the path is part of the scope only
    /// when `credential.useHttpPath` is `true` (git drops it by default).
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

        // With `credential.useHttpPath = true` the path is in scope.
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

    /// `approve` does nothing (and does not fail) when no helper is
    /// configured.
    #[test]
    fn approve_is_a_noop_without_helpers() {
        let (config, _) = test_config(&[]);

        approve(&config, URL, "alice", "s3cret");
    }

    /// Every configured helper (a multivar) is run for `approve`, in
    /// configuration order, and one that fails does not stop the rest.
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

    /// Helpers are tried in order (URL level, host level, global) and the
    /// first to complete the credential wins; one that supplies nothing
    /// contributes nothing.
    #[test]
    fn multiple_helpers_are_tried_in_order() {
        // The second helper's value is quoted in the file (libgit2 truncates
        // an unquoted value at `;`); `!true` has no special characters.
        let (config, _) = test_config_raw(
            "[credential]\n\thelper = !true\n\
             \thelper = \"!f() { echo username=second; echo password=secondpw; }; f\"\n",
        );

        let cred = resolve(&config, URL, None, false)
            .expect("the second helper supplies both parts")
            .cred;
        assert_userpass(&cred);
    }

    /// An empty `credential.helper` value clears the helper list from that
    /// point on (as in git): a helper listed before it still runs, one
    /// listed after it never runs.
    #[test]
    fn an_empty_helper_value_clears_the_list() {
        let out = tempfile::tempdir().unwrap();
        let first = out.path().join("first-ran");
        let after = out.path().join("after-ran");
        // The one-liner values are quoted in the file: the configuration
        // parser (libgit2's, as git's own) truncates an unquoted value at
        // the first `;` or `#`.
        let raw = format!(
            "[credential]\n\
             \thelper = \"!f() {{ touch {first}; echo username=first; }}; f\"\n\
             \thelper =\n\
             \thelper = \"!f() {{ touch {after}; echo password=thirdpw; }}; f\"\n",
            first = first.display(),
            after = after.display(),
        );
        let (config, _) = test_config_raw(&raw);

        // The first helper supplies only a username; the helper after the
        // empty value must not run to complete the credential.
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

    /// Each helper receives the credential accumulated so far on stdin, as
    /// in git's `credential_read`/`credential_write`: a field emitted by an
    /// earlier helper is forwarded to the next one, and each field a helper
    /// emits overwrites the accumulated one.
    #[test]
    fn later_helpers_receive_the_accumulated_credential() {
        let out = tempfile::tempdir().unwrap();
        let second_stdin = out.path().join("second-stdin");
        // The one-liner values are quoted in the file: the configuration
        // parser (libgit2's, as git's own) truncates an unquoted value at
        // the first `;` or `#`.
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

        // The username comes from the second helper, the password from the
        // first: each helper's output overwrites per field.
        let captured = Mutex::default();
        let mut gate = CredentialGate::new();
        resolve_and_capture(&config, &captured, &mut gate, URL, None)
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

    /// `GIT_SSL_NO_VERIFY` decides by mere presence, as in git's plain
    /// `getenv` truthiness: set to any value — even empty, `0`, `false`, or
    /// garbage — skips verification, whatever the configuration says; only
    /// a truly unset variable keeps it.
    #[test]
    fn ssl_no_verify_env_decides() {
        // Set to any value skips verification.
        for value in ["1", "true", "", "0", "false", "banana"] {
            let (config, _) = test_config(&[]);
            assert!(
                ssl_no_verify(Some(value), &config, URL),
                "set to {value:?} must skip verification"
            );
        }

        // Even against a configuration that would keep verification on.
        let (config, _) = test_config(&[("http.sslVerify", "true")]);
        assert!(ssl_no_verify(Some("0"), &config, URL));

        // Unset: the configuration decides (default: verify).
        let (config, _) = test_config(&[]);
        assert!(!ssl_no_verify(None, &config, URL));
    }

    /// With the variable unset, `http.sslVerify` decides: the default (key
    /// absent) is to verify, and `false` at the exact-URL level, the
    /// `protocol://host` level, or globally disables verification.
    #[test]
    fn ssl_no_verify_from_config() {
        // Default: the key absent keeps verification on.
        let (config, _) = test_config(&[]);
        assert!(!ssl_no_verify(None, &config, URL));

        // An explicit `true` keeps verification on.
        let (config, _) = test_config(&[("http.sslVerify", "true")]);
        assert!(!ssl_no_verify(None, &config, URL));

        // A `false` at any level disables it, starting with the exact-URL
        // level, which matches only that URL.
        let (config, _) = test_config(&[("http.https://example.com/repo.git.sslVerify", "false")]);
        assert!(ssl_no_verify(None, &config, "https://example.com/repo.git"));
        assert!(!ssl_no_verify(
            None,
            &config,
            "https://example.com/other.git"
        ));

        // The `protocol://host` level matches only that host (and ignores
        // the port).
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

        // The global key.
        let (config, _) = test_config(&[("http.sslVerify", "false")]);
        assert!(ssl_no_verify(None, &config, URL));

        // A value that is not a boolean is treated as absent (verify).
        let (config, _) = test_config_raw("[http]\n\tsslVerify = banana\n");
        assert!(!ssl_no_verify(None, &config, URL));
    }

    /// `credential.useHttpPath` defaults to false (git's default): the path
    /// leaves the scope, so the helper receives no `path=` line.
    #[test]
    fn use_http_path_defaults_to_false() {
        let (config, _) = test_config(&[("credential.helper", &helper_path_oracle(None))]);

        let cred = resolve(&config, URL, None, false)
            .expect("the helper saw no path= line on stdin")
            .cred;
        assert_userpass(&cred);
    }

    /// With `credential.useHttpPath = true` the path is part of the scope:
    /// the helper receives the `path=` line.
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

    /// With `credential.useHttpPath = false` the path leaves the scope: the
    /// helper receives no `path=` line, and is now found at the
    /// scheme-and-authority level.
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

    /// The flag is looked up at the exact-URL level too, where it beats the
    /// global key: with `credential.useHttpPath = false` globally, a
    /// `credential.<url>.useHttpPath = true` keeps the path for that URL
    /// only.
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

        // The URL-level `true` keeps the path in scope for repo.git, so
        // the host-level helper, which expects no `path=` line, fails it.
        let err = resolve(&config, URL, None, false)
            .err()
            .expect("the no-path helper fails when the path is in scope");
        assert_eq!(err.code(), ErrorCode::Auth);

        // A different path on the same host falls back to the global
        // `false` (path stripped), so the no-path helper resolves it.
        let url = "https://example.com/other.git";
        let cred = resolve(&config, url, None, false)
            .expect("the path is out of scope for the other URL")
            .cred;
        assert_userpass(&cred);
    }

    /// The path strip is gated to `http`/`https` (as in git's
    /// `proto_is_http`): a `git://` URL keeps its path in the scope even
    /// with `credential.useHttpPath = false`.
    #[test]
    fn git_url_keeps_its_path_even_with_use_http_path_false() {
        let (config, _) = test_config(&[
            ("credential.useHttpPath", "false"),
            (
                "credential.helper",
                &helper_path_oracle(Some("group/repo.git")),
            ),
        ]);

        let url = "git://example.com/group/repo.git";
        let cred = resolve(&config, url, None, false)
            .expect("the helper saw the git:// path on stdin")
            .cred;
        assert_userpass(&cred);
    }

    /// Scp-like URLs keep their path in the scope even with
    /// `credential.useHttpPath = false` — as in git, whose strip is gated
    /// to `http`/`https`: the helper still receives the `path=` line.
    #[test]
    fn scp_like_urls_keep_their_path() {
        let (config, _) = test_config(&[
            ("credential.useHttpPath", "false"),
            (
                "credential.helper",
                &helper_path_oracle(Some("gitkeeper/repo.git")),
            ),
        ]);

        let url = "git@example.com:gitkeeper/repo.git";
        let cred = resolve(&config, url, Some("git"), false)
            .expect("the helper saw the scp-like path on stdin")
            .cred;
        assert_userpass(&cred);
    }

    /// The credentials callback records the resolved username/password pair
    /// (and its transport URL) for `approve`.
    #[test]
    fn capture_records_the_resolved_userpass() {
        let (config, _) = test_config(&[
            ("credential.https://example.com.username", "hostuser"),
            ("credential.https://example.com.password", "hostpassword"),
        ]);
        let captured = Mutex::default();
        let mut gate = CredentialGate::new();

        let cred = resolve_and_capture(&config, &captured, &mut gate, URL, None).unwrap();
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

    /// An ssh-agent credential carries no username/password to approve, so
    /// the capture stays empty.
    #[test]
    fn capture_stays_empty_for_ssh_credentials() {
        let (config, _) = test_config(&[]);
        let captured = Mutex::default();
        let mut gate = CredentialGate::new();

        let cred = resolve_and_capture(
            &config,
            &captured,
            &mut gate,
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

    /// A freshly built `Auth` has not captured a credential yet.
    #[test]
    fn auth_starts_with_no_captured_credential() {
        let (config, _) = test_config(&[]);

        let auth = remote_callbacks(config);
        assert!(auth.capture.resolved().is_none());
    }
}
