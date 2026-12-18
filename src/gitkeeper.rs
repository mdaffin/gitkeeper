//! The [`GitKeeper`] handle and its repository operations: branch creation,
//! worktree management, parent metadata, and remote sync.

use crate::auth::{approve, remote_callbacks};
use crate::worktree::{ManagedWorktrees, Worktree};
use crate::{
    BranchState, PullConflict, PullOutcome, ReparentOutcome, Result, UpdateOutcome, branch_state,
    default_remote, porcelain_status_options,
};
use git2::Repository;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Handle to a git repository and its gitkeeper-managed worktrees.
pub struct GitKeeper {
    inner: Repository,
}

impl GitKeeper {
    /// Discover the repository containing `path` (walking up to the root) and wrap it.
    pub fn discover(path: impl AsRef<Path>) -> Result<GitKeeper> {
        Ok(GitKeeper {
            inner: Repository::discover(path)?,
        })
    }

    /// Create a new branch and a gitkeeper-managed worktree for it.
    ///
    /// The branch `name` is created based on `from` and checked out in a
    /// worktree at `<data_dir>/<name>` — nested paths that cannot collide,
    /// since git forbids a branch and one extending its name with `/`. The
    /// worktree's admin name percent-encodes the branch name (`feature/foo`
    /// becomes `feature%2Ffoo`), since a worktree name cannot contain `/`.
    /// `from` is a branch name, not an arbitrary revision: it resolves to the
    /// local branch of that name if it exists, and otherwise to the branch of
    /// the same name on `remote`; with `None`, the base is `remote`'s default
    /// branch (`refs/remotes/<remote>/HEAD`). `remote` defaults to
    /// [`Self::default_remote`] when `None`.
    ///
    /// Records `branch.<name>.gk-base-commit` for the new branch, and
    /// `branch.<name>.gk-parent` when `from` is given, in the repository's
    /// local config. With `force`, an existing branch is replaced and its own
    /// worktree is reused — reset to the base reference, metadata updated to
    /// match. Without `force`, an existing branch or worktree is an error.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let gk = GitKeeper::discover(".")?;
    /// // `feature`, based on the default remote's default branch.
    /// gk.create("feature", None, None, false)?;
    /// // `feature/child`, stacked directly on `feature`.
    /// gk.create("feature/child", Some("feature"), None, false)?;
    /// // `hotfix`, based on `upstream`'s default branch even when another
    /// // remote is the default one.
    /// gk.create("hotfix", None, Some("upstream"), false)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn create(
        &self,
        name: &str,
        from: Option<&str>,
        remote: Option<&str>,
        force: bool,
    ) -> Result<Worktree> {
        let path = self.data_dir().join(name);

        let reference = match from {
            Some(from) => self.resolve_branch_ref(from, remote)?,
            None => format!(
                "refs/remotes/{}/HEAD",
                match remote {
                    Some(remote) => remote.to_string(),
                    None => self.default_remote()?,
                }
            ),
        };

        let base_commit = self.inner.revparse_single(&reference)?.peel_to_commit()?;

        if force {
            match self.worktree_for_branch(name) {
                Ok(worktree) => {
                    worktree.hard_reset_to(&reference)?;
                    // The branch's base has changed, so rewrite both keys:
                    // the parent set or cleared per `from`, and the new base
                    // commit in place of the stale bookmark.
                    self.set_parent(name, from)?;
                    self.set_base_commit(name, base_commit.id())?;
                    return Ok(worktree);
                }
                // No worktree has this branch yet: fall through and create one.
                Err(err) if err.code() == git2::ErrorCode::NotFound => {}
                Err(err) => return Err(err),
            }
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
            // The worktree path may be nested; ensure its parent exists.
            std::fs::create_dir_all(path.parent().ok_or_else(|| {
                io_err_to_git2(std::io::Error::other(
                    "worktree path has no parent directory",
                ))
            })?)
            .map_err(io_err_to_git2)?;

            let mut options = git2::WorktreeAddOptions::new();
            options.reference(Some(&branch_ref));
            let worktree =
                self.inner
                    .worktree(&worktree_admin_name(name), &path, Some(&options))?;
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

    /// Directory holding this repo's managed worktrees: `.git/gitkeeper` for a
    /// normal repo, or the parent repo's equivalent when in a worktree.
    pub fn data_dir(&self) -> PathBuf {
        self.inner.commondir().join("gitkeeper")
    }

    /// The worktree with `branch` checked out, failing with
    /// [`git2::ErrorCode::NotFound`] when no worktree has it — the lookup the
    /// operations that need a worktree start from.
    ///
    /// Git checks a branch out in at most one worktree, so there is at most
    /// one match. Worktrees with a detached or unborn `HEAD` are skipped:
    /// they have no branch to match. Every worktree of the repository is
    /// searched, not only the ones under [`Self::data_dir`], so a single-
    /// branch operation also reaches an externally placed worktree.
    pub fn worktree_for_branch(&self, branch: &str) -> Result<Worktree> {
        let names = self.inner.worktrees()?;
        for entry in names.iter() {
            // `iter()` yields `Ok(None)` only for out-of-range indices, which
            // cannot happen here; skipping keeps the loop total.
            let Some(name) = entry? else {
                continue;
            };
            let worktree = Worktree::open(self.inner.find_worktree(name)?)?;
            // The branch check is reduced to a `bool` in its own scope: the
            // `Branch` borrows the worktree and runs a destructor, so the
            // borrow must end before the worktree can be returned.
            let is_match = {
                let checked_out = match worktree.branch() {
                    Ok(branch) => branch,
                    // A detached (or unborn) worktree has no branch to match.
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
                checked_out.name()?.is_some_and(|name| name == branch)
            };
            if is_match {
                return Ok(worktree);
            }
        }
        Err(git2::Error::new(
            git2::ErrorCode::NotFound,
            git2::ErrorClass::Worktree,
            format!("branch `{branch}` has no worktree"),
        ))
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
        Ok(ManagedWorktrees::new(&self.inner, self.data_dir(), names))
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

    /// Iterator over commits reachable from `to` but not from `from` — the
    /// equivalent of `git log <from>..<to>`.
    ///
    /// `from` and `to` are full refnames or commit oids, not revision syntax
    /// like `HEAD~3` or shorthand branch names.
    pub fn commits_in_range<'repo>(
        &'repo self,
        from: &str,
        to: &str,
    ) -> Result<impl Iterator<Item = Result<git2::Commit<'repo>>>> {
        let from = self.rev_to_id(from)?;
        let to = self.rev_to_id(to)?;
        let mut walk = self.inner.revwalk()?;
        walk.push(to)?;
        walk.hide(from)?;
        Ok(walk.map(move |oid| self.inner.find_commit(oid?)))
    }

    /// Resolve a refname or commit oid to a commit id; a refname wins.
    fn rev_to_id(&self, rev: &str) -> Result<git2::Oid> {
        match self.inner.refname_to_id(rev) {
            Ok(id) => Ok(id),
            Err(err) => git2::Oid::from_str(rev).map_err(|_| err),
        }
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

    /// Whether `branch` is gitkeeper-managed: [`base_commit`] is recorded for
    /// it, the key [`Self::create`] writes for every branch it makes.
    pub fn is_managed(&self, branch: &str) -> Result<bool> {
        Ok(self.base_commit(branch)?.is_some())
    }

    /// The gitkeeper-managed branches that exist locally, sorted by name.
    ///
    /// A branch is managed when a `branch.<name>.gk-base-commit` key is set
    /// in the repository's config; keys for branches that no longer exist
    /// locally are skipped, so the result lists branches [`Self::create`] can
    /// still act on.
    pub fn managed_branches(&self) -> Result<Vec<String>> {
        let mut branches = BTreeSet::new();
        let config = self.inner.config()?;
        let mut entries = config.entries(None)?;
        while let Some(entry) = entries.next() {
            let name = entry?.name().unwrap_or_default().to_string();
            let Some(branch) = name
                .strip_prefix("branch.")
                .and_then(|rest| rest.strip_suffix(".gk-base-commit"))
            else {
                continue;
            };
            if branch.is_empty() {
                continue;
            }
            if self
                .inner
                .find_branch(branch, git2::BranchType::Local)
                .is_ok()
            {
                branches.insert(branch.to_string());
            }
        }
        Ok(branches.into_iter().collect())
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
    /// exists nowhere; the error names the branch and the missing parent.
    pub fn parent_ref(&self, branch: &str) -> Result<Option<String>> {
        let Some(parent) = self.parent(branch)? else {
            return Ok(None);
        };
        match self.resolve_branch_ref(&parent, None) {
            Ok(reference) => Ok(Some(reference)),
            Err(err) if err.code() == git2::ErrorCode::NotFound => Err(git2::Error::new(
                git2::ErrorCode::NotFound,
                git2::ErrorClass::Reference,
                format!(
                    "branch `{branch}` is stacked on `{parent}`, which could not be found as a local branch or on the default remote"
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
            // The worktree's admin name is the percent-encoded branch name,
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
        self.worktree_for_branch(branch)?.remove(force)?;
        for child in children {
            self.set_parent(&child, parent.as_deref())?;
        }
        Ok(())
    }

    /// Change the parent of the stacked branch `branch` to `onto`, then
    /// rebuild `branch` and the branches stacked on top of it onto the new
    /// parent.
    ///
    /// `onto` is a branch name, not a revision: it resolves like
    /// [`Self::create`]'s `from` — the local branch of that name if it exists,
    /// and otherwise the branch of the same name on the default remote
    /// ([`Self::default_remote`]). Nothing is fetched, so a stale remote
    /// reference resolves to whatever is locally known. `None` reparents onto
    /// the default branch, recorded by clearing `gk-parent` — the
    /// representation a branch created without `--from` has — and based on
    /// `refs/remotes/<default remote>/HEAD`.
    ///
    /// With `no_update`, only the parent metadata changes: `gk-parent` is
    /// rewritten after the same validation, and the history is left alone.
    /// Otherwise each branch of the subtree — `branch` and its descendants,
    /// parent-first — is rebuilt: its own commits (`gk-base-commit..branch`)
    /// are re-picked onto the new base and its `gk-base-commit` bookmark
    /// moves with them. Uncommitted changes to tracked files are stashed per
    /// branch and restored after its rebuild, like [`Self::pull`]; untracked
    /// and ignored files are left in place.
    ///
    /// Fails without changing anything when `branch` is not a managed branch,
    /// `onto` names no branch, `onto` is `branch` itself or one of its
    /// descendants, or a branch of the subtree has no recorded
    /// `gk-base-commit` — without the bookmark its own commits are undefined.
    /// A failure partway through the rebuild — a cherry-pick conflict —
    /// restores the branches already rebuilt to their original tips and
    /// `gk-parent` to its previous value. A stash that cannot be restored
    /// after a successful rebuild is reported with the branch kept rebuilt
    /// and the stash left in the stash list, like [`Self::pull`].
    ///
    /// Returns the parent as recorded and the branches whose history was
    /// rebuilt, so the caller can report it.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let gk = GitKeeper::discover(".")?;
    /// // Move `feature` (and whatever is stacked on it) onto `main`.
    /// gk.reparent("feature", Some("main"), false)?;
    /// // Move it onto the default branch instead.
    /// gk.reparent("feature", None, false)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn reparent(
        &self,
        branch: &str,
        onto: Option<&str>,
        no_update: bool,
    ) -> Result<ReparentOutcome> {
        // `branch` must be managed: the same NotFound error `remove` reports
        // for a branch with no worktree.
        self.worktree_for_branch(branch)?;

        // The new parent: the name as recorded. An explicit `onto` resolves
        // local-then-remote like `create`'s `from`, and fails before anything
        // changes when no branch has that name; `None` is the default branch,
        // recorded by clearing `gk-parent`.
        let (parent, onto_ref) = match onto {
            Some(name) => (
                Some(name.to_string()),
                Some(self.resolve_branch_ref(name, None)?),
            ),
            None => (None, None),
        };

        // `onto` must not be `branch` itself or a branch stacked on it: walk
        // up from `onto` through the recorded parents, guarded against
        // pre-existing cycles.
        if let Some(name) = onto {
            let mut seen = HashSet::new();
            let mut current = Some(name.to_string());
            while let Some(next) = current {
                if next == branch {
                    return Err(git2::Error::new(
                        git2::ErrorCode::Invalid,
                        git2::ErrorClass::Reference,
                        format!(
                            "cannot reparent {branch} onto {name}: {name} is {branch} \
                             itself or a branch stacked on it"
                        ),
                    ));
                }
                if !seen.insert(next.clone()) {
                    break;
                }
                current = self.parent(&next)?;
            }
        }

        if no_update {
            // Metadata only: the history is left alone.
            self.set_parent(branch, parent.as_deref())?;
            return Ok(ReparentOutcome {
                parent,
                rebuilt: Vec::new(),
            });
        }

        // Enumerate the subtree — `branch` and its descendants, parent-first —
        // and record each branch's original tip and bookmark before anything
        // is mutated, so deterministic failures change nothing and a failed
        // rebuild can be undone.
        let order = self.reparent_order(branch)?;
        let mut originals = Vec::with_capacity(order.len());
        for name in &order {
            let Some(base) = self.base_commit(name)? else {
                return Err(git2::Error::new(
                    git2::ErrorCode::Invalid,
                    git2::ErrorClass::Config,
                    format!(
                        "{name} has no gk-base-commit recorded, so its own commits \
                         cannot be identified for the rebuild"
                    ),
                ));
            };
            let tip = self.inner.refname_to_id(&format!("refs/heads/{name}"))?;
            originals.push((name.clone(), tip, base));
        }
        // The reference the rebuild is based on: the resolved `onto`, or
        // `refs/remotes/<default remote>/HEAD` for the default branch. Only
        // resolved here, so `no_update` needs no default remote.
        let base_ref = match onto_ref {
            Some(base_ref) => base_ref,
            None => format!("refs/remotes/{}/HEAD", self.default_remote()?),
        };
        let new_base = self.rev_to_id(&base_ref)?;
        let previous_parent = self.parent(branch)?;

        self.set_parent(branch, parent.as_deref())?;

        // Rebuild parent-first: each child's target is its parent's new tip.
        // A failed branch is restored by the helper below; the branches
        // rebuilt before it and the parent metadata are rolled back here,
        // best-effort, and the original error is what gets reported.
        let mut rebuilt = Vec::new();
        let mut base = new_base;
        for (index, (name, _, bookmark)) in originals.iter().enumerate() {
            match self.rebuild_branch_onto(name, *bookmark, base, false) {
                Ok(RebuildOutcome::Done(new_tip)) => {
                    rebuilt.push(name.clone());
                    base = new_tip;
                }
                Ok(RebuildOutcome::StashConflict(err)) => {
                    // The branch keeps its rebuilt history, but the walk
                    // stops here: its worktree is left with the stash-pop
                    // conflict markers.
                    return Err(err);
                }
                Err(err) => {
                    for (done, done_tip, done_bookmark) in &originals[..index] {
                        if let Ok(worktree) = self.worktree_for_branch(done) {
                            let _ = worktree.hard_reset_to(&done_tip.to_string());
                            let _ = self.set_base_commit(done, *done_bookmark);
                        }
                    }
                    let _ = self.set_parent(branch, previous_parent.as_deref());
                    return Err(err);
                }
            }
        }
        Ok(ReparentOutcome { parent, rebuilt })
    }

    /// A context-insensitive identity for the change `commit` makes: the
    /// paths, modes, and statuses its diff touches, plus the content of its
    /// added and removed lines — binary files contribute their blob ids
    /// instead. Unlike a patch-id this ignores surrounding context and line
    /// numbers, so a commit squash-merged after an unrelated change rewrote
    /// nearby lines still matches its own. A commit with more than one
    /// parent has no change of its own and is `None`.
    fn change_signature(&self, commit: &git2::Commit<'_>) -> Result<Option<Vec<u8>>> {
        if commit.parent_count() > 1 {
            return Ok(None);
        }
        let old_tree = match commit.parent_count() {
            0 => None,
            _ => Some(commit.parent(0)?.tree()?),
        };
        let diff = self
            .inner
            .diff_tree_to_tree(old_tree.as_ref(), Some(&commit.tree()?), None)?;

        // Collected per callback category and concatenated in a fixed order:
        // `foreach` interleaves the callbacks per delta, so the parts cannot
        // be appended to one buffer from three closures.
        let mut files: Vec<u8> = Vec::new();
        let mut binaries: Vec<u8> = Vec::new();
        let mut lines: Vec<u8> = Vec::new();
        {
            let mut file_cb = |delta: git2::DiffDelta<'_>, _: f32| -> bool {
                for file in [delta.old_file(), delta.new_file()] {
                    let path = file.path_bytes();
                    files.push(u8::from(path.is_some()));
                    if let Some(path) = path {
                        files.extend_from_slice(&(path.len() as u64).to_le_bytes());
                        files.extend_from_slice(path);
                    }
                    files.extend_from_slice(&i32::from(file.mode()).to_le_bytes());
                }
                files.push(match delta.status() {
                    git2::Delta::Unmodified => 0,
                    git2::Delta::Added => 1,
                    git2::Delta::Deleted => 2,
                    git2::Delta::Modified => 3,
                    git2::Delta::Renamed => 4,
                    git2::Delta::Copied => 5,
                    git2::Delta::Ignored => 6,
                    git2::Delta::Untracked => 7,
                    git2::Delta::Typechange => 8,
                    git2::Delta::Unreadable => 9,
                    git2::Delta::Conflicted => 10,
                });
                true
            };
            let mut binary_cb = |delta: git2::DiffDelta<'_>, _: git2::DiffBinary<'_>| -> bool {
                // The delta's blob ids stand in for the (unavailable) binary
                // content: equal oids are equal bytes.
                for id in [delta.old_file().id(), delta.new_file().id()] {
                    binaries.extend_from_slice(id.as_bytes());
                }
                true
            };
            let mut line_cb = |_: git2::DiffDelta<'_>,
                               _: Option<git2::DiffHunk<'_>>,
                               line: git2::DiffLine<'_>|
             -> bool {
                // Context lines carry the drift this signature must ignore;
                // the EOFNL markers are kept distinct so a change that only
                // differs in trailing-newline handling is not dropped.
                let tag = match line.origin_value() {
                    git2::DiffLineType::Addition => 1,
                    git2::DiffLineType::AddEOFNL => 2,
                    git2::DiffLineType::Deletion => 3,
                    git2::DiffLineType::DeleteEOFNL => 4,
                    _ => return true,
                };
                lines.push(tag);
                let content = line.content();
                lines.extend_from_slice(&(content.len() as u64).to_le_bytes());
                lines.extend_from_slice(content);
                true
            };
            diff.foreach(&mut file_cb, Some(&mut binary_cb), None, Some(&mut line_cb))?;
        }
        files.extend(binaries);
        files.extend(lines);
        Ok(Some(files))
    }

    /// The ids of the branch's own commits (`base..tip`) that are already in
    /// the parent's new history: change-equivalent to a commit in
    /// `merge_base(tip, new_base)..new_base`. Rebasing a branch upstream
    /// gives its commits new shas, so only the change they make identifies
    /// them; re-picking one onto `new_base` would conflict once the parent
    /// has touched the same region, so the rebuild drops it instead.
    fn already_applied(
        &self,
        base: git2::Oid,
        tip: git2::Oid,
        new_base: git2::Oid,
    ) -> Result<HashSet<String>> {
        let mut wanted: HashMap<Vec<u8>, String> = HashMap::new();
        for commit in self.commits_in_range(&base.to_string(), &tip.to_string())? {
            let commit = commit?;
            if let Some(sig) = self.change_signature(&commit)? {
                wanted.entry(sig).or_insert_with(|| commit.id().to_string());
            }
        }
        if wanted.is_empty() {
            return Ok(HashSet::new());
        }

        // Unrelated histories have no new range to compare against.
        let from = match self.inner.merge_base(tip, new_base) {
            Ok(from) => from,
            Err(err) if err.code() == git2::ErrorCode::NotFound => {
                return Ok(HashSet::new());
            }
            Err(err) => return Err(err),
        };
        let mut dropped = HashSet::new();
        for commit in self.commits_in_range(&from.to_string(), &new_base.to_string())? {
            let commit = commit?;
            let Some(sig) = self.change_signature(&commit)? else {
                continue;
            };
            if let Some(own) = wanted.get(&sig) {
                dropped.insert(own.clone());
                if dropped.len() == wanted.len() {
                    break;
                }
            }
        }
        Ok(dropped)
    }

    /// Rebuild `branch` onto `new_base`: stash its uncommitted tracked
    /// changes, reset the branch to `new_base`, re-pick its own commits
    /// (`base..branch`) oldest-first, and move the `gk-base-commit` bookmark
    /// to `new_base`; then restore the stash.
    ///
    /// Own commits that are change-equivalent to a commit in the parent's new
    /// history (see [`Self::already_applied`]) are dropped instead of
    /// re-picked; with `force`, all own commits are dropped and the branch
    /// collapses onto `new_base`.
    ///
    /// On a rebuild failure the branch is restored to its original tip and
    /// bookmark, and any stash taken is popped back onto it, best-effort, and
    /// the error is returned. (`cherry_pick` has already rolled its own picks
    /// back, so the worktree is at `new_base` when this starts.) A stash that
    /// conflicts with the rebuilt history is [`RebuildOutcome::StashConflict`]
    /// : the branch keeps its rebuilt history and the stash remains in the
    /// stash list.
    fn rebuild_branch_onto(
        &self,
        branch: &str,
        base: git2::Oid,
        new_base: git2::Oid,
        force: bool,
    ) -> Result<RebuildOutcome> {
        let mut worktree = self.worktree_for_branch(branch)?;
        let original_tip = self.inner.refname_to_id(&format!("refs/heads/{branch}"))?;

        // The branch's own commits, oldest-first: the revwalk's newest-first
        // order reversed.
        let mut own: Vec<String> = self
            .commits_in_range(&base.to_string(), &format!("refs/heads/{branch}"))?
            .map(|commit| commit.map(|commit| commit.id().to_string()))
            .collect::<Result<Vec<_>>>()?;
        own.reverse();

        if force {
            own.clear();
        } else {
            let dropped = self.already_applied(base, original_tip, new_base)?;
            own.retain(|id| !dropped.contains(id));
        }

        let stashed = worktree.stash_tracked_changes()?;

        let rebuilt = (|| -> Result<()> {
            worktree.hard_reset_to(&new_base.to_string())?;
            worktree.cherry_pick(own.iter())?;
            self.set_base_commit(branch, new_base)
        })();

        match rebuilt {
            Ok(()) => {
                if stashed && let Err(err) = worktree.stash_pop() {
                    return Ok(RebuildOutcome::StashConflict(git2::Error::new(
                        git2::ErrorCode::GenericError,
                        git2::ErrorClass::Stash,
                        format!(
                            "rebuilt {branch} but could not restore the stashed \
                             changes (they remain in the stash list): {}",
                            err.message()
                        ),
                    )));
                }
                let tip = self.inner.refname_to_id(&format!("refs/heads/{branch}"))?;
                Ok(RebuildOutcome::Done(tip))
            }
            Err(err) => {
                // Restore the branch to its original tip and bookmark and pop
                // the stash back onto it, best-effort: the original error is
                // what we report.
                let _ = worktree.hard_reset_to(&original_tip.to_string());
                let _ = self.set_base_commit(branch, base);
                if stashed {
                    let _ = worktree.stash_pop();
                }
                Err(err)
            }
        }
    }

    /// `branch` and its descendants, in depth-first parent-first order, for
    /// the reparent rebuild: a branch comes before its children, so each
    /// child can rebuild onto its parent's new tip. Guarded against
    /// pre-existing cycles in the recorded parents: each branch is visited at
    /// most once.
    fn reparent_order(&self, branch: &str) -> Result<Vec<String>> {
        fn collect(
            keeper: &GitKeeper,
            branch: &str,
            order: &mut Vec<String>,
            seen: &mut HashSet<String>,
        ) -> Result<()> {
            if !seen.insert(branch.to_string()) {
                return Ok(());
            }
            order.push(branch.to_string());
            for child in keeper.children(branch)? {
                collect(keeper, &child, order, seen)?;
            }
            Ok(())
        }

        let mut order = Vec::new();
        collect(self, branch, &mut order, &mut HashSet::new())?;
        Ok(order)
    }

    /// The managed branches ordered parent-first for [`Self::update`]: every
    /// branch comes after the managed branches it is stacked on, so each
    /// rebuilds onto its parent's new tip.
    ///
    /// The roots are the managed branches with no recorded parent, or whose
    /// parent is not managed itself. Cycles in the recorded parents cannot
    /// strand a branch: any branch left unvisited is appended in name order.
    fn update_order(&self) -> Result<Vec<String>> {
        let managed = self.managed_branches()?;
        let managed_set: HashSet<String> = managed.iter().cloned().collect();

        let mut children: HashMap<String, Vec<String>> = HashMap::new();
        let mut roots = Vec::new();
        for branch in &managed {
            match self.parent(branch)? {
                Some(parent) if managed_set.contains(&parent) => {
                    children.entry(parent).or_default().push(branch.clone());
                }
                _ => roots.push(branch.clone()),
            }
        }

        fn visit(
            branch: &str,
            children: &HashMap<String, Vec<String>>,
            order: &mut Vec<String>,
            seen: &mut HashSet<String>,
        ) {
            if !seen.insert(branch.to_string()) {
                return;
            }
            order.push(branch.to_string());
            if let Some(kids) = children.get(branch) {
                for child in kids {
                    visit(child.as_str(), children, order, seen);
                }
            }
        }

        let mut order = Vec::with_capacity(managed.len());
        let mut seen = HashSet::new();
        for root in &roots {
            visit(root, &children, &mut order, &mut seen);
        }
        for branch in &managed {
            if seen.insert(branch.clone()) {
                order.push(branch.clone());
            }
        }
        Ok(order)
    }

    /// Update the current branch from `remote` by rebasing the local commits
    /// on top of `refs/remotes/{remote}/{branch}` — the equivalent of
    /// `git pull --rebase --autostash`.
    ///
    /// The fetch prunes like `git fetch --prune`: a branch deleted on
    /// `remote` loses its `refs/remotes/{remote}/…` ref, so a stale ref never
    /// outlives the branch it tracks.
    ///
    /// Uncommitted changes to tracked files are stashed before the rebase and
    /// popped back afterwards; untracked and ignored files are left in place.
    /// Changes the stash cannot clear — a submodule whose HEAD moved, for
    /// instance — fail the pull with an error naming them, once the stashed
    /// changes are restored.
    ///
    /// Commits already applied upstream are skipped rather than rebased
    /// again; [`PullOutcome::Updated::skipped_commits`] counts them.
    ///
    /// This updates only the branch `HEAD` points at. A detached `HEAD` has
    /// no branch to update and is an error, as is a branch with no upstream
    /// on `remote`.
    ///
    /// When a commit cannot be applied cleanly, `on_conflict` — when given —
    /// is asked whether to drop it and continue: dropping skips the commit,
    /// like `git rebase --skip`, and is counted in
    /// [`PullOutcome::Updated::dropped_commits`]. Declining — or no handler —
    /// stops the pull: the branch, index, and working tree are restored to
    /// their state before the call (including any stashed changes), and an
    /// error naming the commit and the conflicting paths is returned. Every
    /// pull error names the branch it failed on.
    ///
    /// Returns which of [`PullOutcome::UpToDate`] or
    /// [`PullOutcome::Updated`] happened, so the caller can report it.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let mut gk = GitKeeper::discover(".")?;
    /// gk.pull("origin", None)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn pull(
        &mut self,
        remote: &str,
        mut on_conflict: Option<&mut dyn FnMut(&PullConflict) -> Result<bool>>,
    ) -> Result<PullOutcome> {
        let head = self.inner.head().map_err(|err| pull_error(None, err))?;
        if !head.is_branch() {
            return Err(git2::Error::new(
                git2::ErrorCode::Invalid,
                git2::ErrorClass::Reference,
                "cannot pull on a detached HEAD: there is no branch to update",
            ));
        }
        let branch = head
            .shorthand()
            .map_err(|err| pull_error(None, err))?
            .to_string();
        let head_id = head
            .peel_to_commit()
            .map_err(|err| pull_error(None, err))?
            .id();
        drop(head);

        let remote_name = remote;
        let mut remote = self
            .inner
            .find_remote(remote_name)
            .map_err(|err| pull_error(Some(&branch), err))?;
        let auth = remote_callbacks(
            self.inner
                .config()
                .map_err(|err| pull_error(Some(&branch), err))?,
        );
        let mut fetch = git2::FetchOptions::new();
        fetch.remote_callbacks(auth.callbacks);
        // Like the script's `git fetch --prune`: a branch deleted on the
        // remote must not leave a stale tracking ref behind.
        fetch.prune(git2::FetchPrune::On);
        remote
            .fetch::<&str>(&[], Some(&mut fetch), None)
            .map_err(|err| pull_error(Some(&branch), err))?;
        drop(remote);
        if let Some(credential) = auth.capture.resolved() {
            approve(
                &self
                    .inner
                    .config()
                    .map_err(|err| pull_error(Some(&branch), err))?,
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

        if head_id == upstream
            || self
                .inner
                .merge_base(head_id, upstream)
                .map_err(|err| pull_error(Some(&branch), err))?
                == upstream
        {
            return Ok(PullOutcome::UpToDate);
        }

        let keep = git2::Status::WT_NEW.union(git2::Status::IGNORED);
        let unstaged = |repo: &git2::Repository| -> Result<Vec<String>> {
            let statuses = repo
                .statuses(None)
                .map_err(|err| pull_error(Some(&branch), err))?;
            Ok(statuses
                .iter()
                .filter(|entry| !entry.status().difference(keep).is_empty())
                .map(|entry| String::from_utf8_lossy(entry.path_bytes()).into_owned())
                .collect())
        };

        let mut stashed = false;
        if !unstaged(&self.inner)?.is_empty() {
            self.inner
                .stash_save2(
                    &self
                        .inner
                        .signature()
                        .map_err(|err| pull_error(Some(&branch), err))?,
                    None,
                    None,
                )
                .map_err(|err| pull_error(Some(&branch), err))?;
            stashed = true;
            // The rebase refuses to start while the worktree differs from the
            // index, and stashing cannot clear everything — a submodule whose
            // HEAD moved, for one. Name the leftovers instead of letting the
            // rebase's boilerplate "unstaged changes exist in workdir" surface.
            let leftover = unstaged(&self.inner)?;
            if !leftover.is_empty() {
                let _ = self.inner.stash_pop(0, None);
                return Err(git2::Error::new(
                    git2::ErrorCode::Unmerged,
                    git2::ErrorClass::Rebase,
                    format!(
                        "cannot pull {branch}: stashing cannot clear {}, \
                         which would block the rebase",
                        leftover.join(", ")
                    ),
                ));
            }
        }

        // The branch's own commits, oldest-first: the revwalk's newest-first
        // order reversed. Those change-equivalent to a commit upstream added
        // are dropped rather than re-picked (see `already_applied`); the rest
        // are cherry-picked onto the upstream tip below.
        let mut own: Vec<git2::Oid> = self
            .commits_in_range(&upstream.to_string(), &head_id.to_string())?
            .map(|commit| commit.map(|commit| commit.id()))
            .collect::<Result<Vec<_>>>()?;
        own.reverse();
        let applied = self.already_applied(upstream, head_id, upstream)?;
        let total = own.len();
        own.retain(|id| !applied.contains(&id.to_string()));
        let skipped = total - own.len();

        // The branch's head while replaying, as an oid: holding a `Commit`
        // here would borrow `self.inner` for the rest of the function and
        // block the mutable borrows the restore paths below need.
        let mut head = upstream;
        // Move the branch onto the upstream tip: HEAD is on the branch, so
        // the ref follows it. The commit is scoped to this block so its
        // borrow of `self.inner` ends before the restore paths below, which
        // need it mutably.
        {
            let upstream_commit = self
                .inner
                .find_commit(upstream)
                .map_err(|err| pull_error(Some(&branch), err))?;
            self.inner
                .reset(upstream_commit.as_object(), git2::ResetType::Hard, None)
                .map_err(|err| pull_error(Some(&branch), err))?;
        }

        let mut dropped = 0;
        let replayed = (|| -> Result<()> {
            for id in &own {
                if cancelled() {
                    return Err(cancelled_error());
                }
                let commit = self.inner.find_commit(*id)?;
                self.inner.cherrypick(&commit, None)?;

                let mut index = self.inner.index()?;
                if index.has_conflicts() {
                    let conflict = pull_conflict(&self.inner, commit.id(), &index)?;
                    let drop_it = match on_conflict.as_mut() {
                        Some(handler) => handler(&conflict)?,
                        None => false,
                    };
                    if !drop_it {
                        return Err(pull_conflict_error(&conflict));
                    }
                    dropped += 1;
                    // Discard the conflicted pick: a hard reset to the current
                    // head clears the index conflicts.
                    let head_commit = self.inner.find_commit(head)?;
                    self.inner
                        .reset(head_commit.as_object(), git2::ResetType::Hard, None)?;
                    continue;
                }
                let tree_id = index.write_tree()?;
                let head_commit = self.inner.find_commit(head)?;
                if tree_id == head_commit.tree()?.id() {
                    // Already applied content: skip rather than make an empty
                    // commit.
                    continue;
                }

                let tree = self.inner.find_tree(tree_id)?;
                let oid = self.inner.commit(
                    Some("HEAD"),
                    &commit.author(),
                    &self.inner.signature()?,
                    commit.message()?,
                    &tree,
                    &[&head_commit],
                )?;
                head = oid;
            }
            Ok(())
        })();

        // libgit2's cherrypick leaves CHERRY_PICK_HEAD and MERGE_MSG behind
        // after a successful pick; clear them so the repo does not look like
        // a cherry-pick is in progress.
        let _ = self.inner.cleanup_state();

        match replayed {
            Ok(()) => {
                if stashed && let Err(err) = self.inner.stash_pop(0, None) {
                    return Err(git2::Error::new(
                        git2::ErrorCode::GenericError,
                        git2::ErrorClass::Stash,
                        format!(
                            "updated {branch} but could not restore the stashed changes \
                                 (they remain in the stash list): {}",
                            err.message()
                        ),
                    ));
                }

                Ok(PullOutcome::Updated {
                    branch,
                    remote: remote_name.to_string(),
                    skipped_commits: skipped,
                    dropped_commits: dropped,
                })
            }
            Err(err) => {
                // Restore the branch and worktree to the head the pull started
                // from, then the stashed changes (best-effort).
                if let Ok(orig) = self.inner.find_commit(head_id) {
                    let _ = self
                        .inner
                        .reset(orig.as_object(), git2::ResetType::Hard, None);
                }
                if stashed {
                    let _ = self.inner.stash_pop(0, None);
                }
                Err(pull_error(Some(&branch), err))
            }
        }
    }

    /// Update the default branch from `remote`, then rebuild every
    /// gitkeeper-managed branch on top of its parent's new tip, so branches
    /// track new commits, amendments, and merges on the default branch.
    ///
    /// `branches` limits the update to the named branches — matched exactly,
    /// not their descendants — which are rebuilt parent-first after the
    /// default branch. A name that is not a managed branch fails before
    /// anything changes. An empty slice updates every managed branch.
    ///
    /// The default branch is the target of `refs/remotes/<remote>/HEAD`;
    /// `remote` defaults to [`Self::default_remote`]. The pull rebases
    /// `HEAD`, so `HEAD` must be on the default branch — anywhere else is an
    /// error, before anything changes.
    ///
    /// The managed branches ([`Self::managed_branches`]) are then rebuilt
    /// parent-first. A branch whose parent has moved — its tip differs from
    /// the recorded `gk-base-commit` bookmark — is re-picked onto the
    /// parent's new tip, with its uncommitted changes stashed and restored
    /// like [`Self::pull`]; a branch whose parent has not moved is left
    /// alone. A branch that fails (a conflict, a parent that exists nowhere,
    /// no worktree) is recorded in [`UpdateOutcome::failed`] and its
    /// descendants are skipped; the remaining branches still update.
    ///
    /// Commits the branch has of its own that are already in the parent's new
    /// history — change-equivalent to one of its commits, as when the branch
    /// was rebased or squash-merged upstream — are dropped from the rebuild
    /// instead of re-picked. With `force`, every one of the branch's own
    /// commits is dropped and the branch collapses onto the parent's tip.
    ///
    /// With `prune`, a branch that holds no commits of its own is removed
    /// with [`Self::remove_and_reparent`] and its children are reparented
    /// onto its parent. Two ways a branch qualifies: it is already empty —
    /// its tip equals its `gk-base-commit` bookmark — or the rebuild leaves
    /// its tip on the parent's, every commit it held being in the parent's
    /// history. An already empty branch is pruned even with `force`, since
    /// removing it drops no commits; a branch a forced rebuild collapsed
    /// onto the parent is not, since a forced collapse drops commits without
    /// proving the work merged upstream. The default branch is never
    /// pruned. The removal is never forced — a branch that cannot be removed
    /// (a dirty worktree, say) is recorded in [`UpdateOutcome::failed`] and
    /// its descendants are skipped.
    ///
    /// The pull's conflict handler, if any, is passed through to
    /// [`Self::pull`]: it decides whether a conflicting commit is dropped and
    /// the update continues. Branch rebuilds do not consult it — a rebuild
    /// that conflicts fails into [`UpdateOutcome::failed`].
    ///
    /// With [`cancel_update_on_ctrl_c`]'s handler installed, Ctrl+C cancels
    /// the update at its next check point: the pull restores the branch it
    /// was updating, and the cancellation is reported as an error.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let mut gk = GitKeeper::discover(".")?;
    /// gk.update(None, &[], false, false, None)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn update(
        &mut self,
        remote: Option<&str>,
        branches: &[String],
        force: bool,
        prune: bool,
        on_conflict: Option<&mut dyn FnMut(&PullConflict) -> Result<bool>>,
    ) -> Result<UpdateOutcome> {
        let remote_name = match remote {
            Some(remote) => remote.to_string(),
            None => self.default_remote()?,
        };

        let head_ref = self
            .inner
            .find_reference(&format!("refs/remotes/{remote_name}/HEAD"))
            .map_err(|err| {
                if err.code() == git2::ErrorCode::NotFound {
                    git2::Error::new(
                        git2::ErrorCode::NotFound,
                        git2::ErrorClass::Reference,
                        format!(
                            "remote `{remote_name}` has no default branch: \
                             refs/remotes/{remote_name}/HEAD does not exist"
                        ),
                    )
                } else {
                    err
                }
            })?;
        let prefix = format!("refs/remotes/{remote_name}/");
        let Some(default_branch) = head_ref
            .symbolic_target()?
            .and_then(|target| target.strip_prefix(&prefix))
            .map(str::to_string)
        else {
            return Err(git2::Error::new(
                git2::ErrorCode::NotFound,
                git2::ErrorClass::Reference,
                format!("remote `{remote_name}` has no default branch"),
            ));
        };
        drop(head_ref);

        let current = self.current_branch()?;
        if current != default_branch {
            return Err(git2::Error::new(
                git2::ErrorCode::Invalid,
                git2::ErrorClass::Reference,
                format!(
                    "cannot update on `{current}`: the default branch of \
                     `{remote_name}` is `{default_branch}`"
                ),
            ));
        }

        let order = self.update_order()?;
        let selected: Vec<String> = if branches.is_empty() {
            order
        } else {
            for name in branches {
                if !order.iter().any(|branch| branch == name) {
                    return Err(git2::Error::new(
                        git2::ErrorCode::NotFound,
                        git2::ErrorClass::Reference,
                        format!(
                            "no managed branch `{name}`: see `gk status` for the branches gitkeeper manages"
                        ),
                    ));
                }
            }
            // The managed order filtered in place, so the selection keeps
            // its parent-first order.
            order
                .into_iter()
                .filter(|branch| branches.iter().any(|name| name == branch))
                .collect()
        };

        let pull = self.pull(&remote_name, on_conflict)?;
        if cancelled() {
            return Err(cancelled_error());
        }
        let default_tip = self
            .inner
            .refname_to_id(&format!("refs/heads/{default_branch}"))
            .map_err(|err| {
                git2::Error::new(
                    err.code(),
                    err.class(),
                    format!(
                        "branch {default_branch} is missing after the pull: {}",
                        err.message()
                    ),
                )
            })?;

        let mut updated = Vec::new();
        let mut up_to_date = Vec::new();
        let mut pruned = Vec::new();
        let mut failed: Vec<(String, git2::Error)> = Vec::new();
        let mut failed_names: HashSet<String> = HashSet::new();

        for branch in selected {
            if cancelled() {
                return Err(cancelled_error());
            }
            let result = (|| -> Result<UpdateStep> {
                if let Some(parent) = self.parent(&branch)?
                    && failed_names.contains(&parent)
                {
                    return Err(git2::Error::new(
                        git2::ErrorCode::Invalid,
                        git2::ErrorClass::Reference,
                        format!("skipped: its parent `{parent}` failed to update"),
                    ));
                }

                let base = match self.parent_ref(&branch)? {
                    Some(reference) => self.inner.refname_to_id(&reference)?,
                    None => default_tip,
                };

                let Some(bookmark) = self.base_commit(&branch)? else {
                    return Err(git2::Error::new(
                        git2::ErrorCode::Invalid,
                        git2::ErrorClass::Config,
                        format!("{branch} has no gk-base-commit recorded"),
                    ));
                };
                if prune && branch != default_branch {
                    let tip = self.inner.refname_to_id(&format!("refs/heads/{branch}"))?;
                    if tip == bookmark {
                        return Ok(UpdateStep::Empty);
                    }
                }
                if base == bookmark {
                    return Ok(UpdateStep::UpToDate);
                }
                self.rebuild_branch_onto(&branch, bookmark, base, force)
                    .map(|outcome| UpdateStep::Rebuilt(base, outcome))
            })();

            match result {
                Ok(UpdateStep::UpToDate) => up_to_date.push(branch),
                Ok(UpdateStep::Empty) => {
                    // The branch holds no commits of its own: nothing to keep.
                    match self.remove_and_reparent(&branch, false) {
                        Ok(()) => pruned.push(branch),
                        Err(err) => {
                            failed.push((branch.clone(), err));
                            failed_names.insert(branch);
                        }
                    }
                }
                Ok(UpdateStep::Rebuilt(base, RebuildOutcome::Done(tip)))
                    if prune && !force && branch != default_branch && tip == base =>
                {
                    // The rebuild kept every unmerged commit and still landed
                    // on the parent: the branch's work is all merged upstream.
                    match self.remove_and_reparent(&branch, false) {
                        Ok(()) => pruned.push(branch),
                        Err(err) => {
                            failed.push((branch.clone(), err));
                            failed_names.insert(branch);
                        }
                    }
                }
                Ok(UpdateStep::Rebuilt(_, RebuildOutcome::Done(_))) => updated.push(branch),
                Ok(UpdateStep::Rebuilt(_, RebuildOutcome::StashConflict(err))) | Err(err) => {
                    failed.push((branch.clone(), err));
                    failed_names.insert(branch);
                }
            }
        }

        Ok(UpdateOutcome {
            pull,
            updated,
            up_to_date,
            pruned,
            failed,
        })
    }

    /// Resolve a branch name to a full refname, local branch first.
    ///
    /// `name` is a branch name, not a revision: a sha, `HEAD~1`, or a full
    /// refname is not accepted. The local branch wins over a remote branch
    /// of the same name; otherwise the branch of that name on `remote` is
    /// used (`refs/remotes/<remote>/<name>`), where `<remote>` is `remote`
    /// or, when it is `None`, [`Self::default_remote`].
    ///
    /// Fails with [`git2::ErrorCode::NotFound`] when neither a local nor a
    /// remote branch with this name exists.
    fn resolve_branch_ref(&self, name: &str, remote: Option<&str>) -> Result<String> {
        let local = format!("refs/heads/{name}");
        // Any error means "no such branch", not just NotFound: a malformed
        // name must not leak a different error code.
        if self.inner.refname_to_id(&local).is_ok() {
            return Ok(local);
        }
        let remote = match remote {
            Some(remote) => remote.to_string(),
            None => self.default_remote()?,
        };
        let remote_ref = format!("refs/remotes/{remote}/{name}");
        if self.inner.refname_to_id(&remote_ref).is_ok() {
            return Ok(remote_ref);
        }
        Err(git2::Error::new(
            git2::ErrorCode::NotFound,
            git2::ErrorClass::Reference,
            format!("no branch `{name}`: looked for {local} and {remote_ref}"),
        ))
    }
}

/// Set when Ctrl+C asks the update to cancel: the check points abort at the
/// next safe moment instead of the signal killing the process mid-operation.
static CANCELLED: AtomicBool = AtomicBool::new(false);

/// Make Ctrl+C cancel a running update: the signal no longer kills the
/// process — it raises [`CANCELLED`], and the update's check points abort at
/// the next safe moment, restoring the repository and reporting the
/// cancellation. The CLI installs this for `gk update`; if a handler is
/// already installed, Ctrl+C keeps its current behaviour.
pub fn cancel_update_on_ctrl_c() {
    let _ = ctrlc::set_handler(|| CANCELLED.store(true, Ordering::SeqCst));
}

/// Whether Ctrl+C has asked to cancel: [`GitKeeper::update`]'s check points —
/// and its conflict prompt — stop at the next one.
pub fn cancelled() -> bool {
    #[cfg(test)]
    if CANCELLED_THIS_THREAD.with(|cancelled| cancelled.get()) {
        return true;
    }
    CANCELLED.load(Ordering::SeqCst)
}

#[cfg(test)]
thread_local! {
    /// Test-only cancellation flag: a cancel test arms it for its own thread,
    /// so it does not race with the pull/update calls of tests running in
    /// parallel.
    static CANCELLED_THIS_THREAD: std::cell::Cell<bool> = std::cell::Cell::new(false);
}

/// Test-only: make [`cancelled`] report `true` on this thread until the
/// returned guard drops — even if the test panics.
#[cfg(test)]
fn arm_cancellation() -> CancelGuard {
    CANCELLED_THIS_THREAD.with(|cancelled| cancelled.set(true));
    CancelGuard
}

#[cfg(test)]
struct CancelGuard;

#[cfg(test)]
impl Drop for CancelGuard {
    fn drop(&mut self) {
        CANCELLED_THIS_THREAD.with(|cancelled| cancelled.set(false));
    }
}

/// The error a cancelled update reports.
fn cancelled_error() -> git2::Error {
    git2::Error::new(
        git2::ErrorCode::User,
        git2::ErrorClass::Callback,
        "update cancelled",
    )
}

/// Describe the conflicts in `index` as a [`PullConflict`]: the short id and
/// summary of the commit being applied, and the paths that conflict.
fn pull_conflict(
    repo: &Repository,
    commit_id: git2::Oid,
    index: &git2::Index,
) -> Result<PullConflict> {
    let mut paths: Vec<String> = Vec::new();
    for conflict in index.conflicts()? {
        let conflict = conflict?;
        let path = conflict
            .their
            .or(conflict.our)
            .or(conflict.ancestor)
            .map(|entry| String::from_utf8_lossy(&entry.path).into_owned());
        if let Some(path) = path.filter(|path| !paths.contains(path)) {
            paths.push(path);
        }
    }
    let commit = repo.find_commit(commit_id)?;
    let short = commit.as_object().short_id()?.as_str()?.to_string();
    let summary = commit.summary()?.unwrap_or_default().to_string();
    Ok(PullConflict {
        commit: short,
        summary,
        paths,
    })
}

/// The error a pull reports when a commit conflicts and the handler declines
/// to drop it: the commit and the conflicting paths. The pull's error
/// wrapping names the branch.
fn pull_conflict_error(conflict: &PullConflict) -> git2::Error {
    git2::Error::new(
        git2::ErrorCode::Unmerged,
        git2::ErrorClass::Rebase,
        format!(
            "rebasing {} ({}) conflicts: {}",
            conflict.commit,
            conflict.summary,
            conflict.paths.join(", ")
        ),
    )
}

/// Name the branch in a raw [`GitKeeper::pull`] error, keeping its code and
/// class. `branch` is `None` while the branch is not known yet, e.g. when
/// HEAD itself cannot be read.
fn pull_error(branch: Option<&str>, err: git2::Error) -> git2::Error {
    let what = match branch {
        Some(branch) => format!("cannot pull {branch}"),
        None => "cannot pull".to_string(),
    };
    git2::Error::new(
        err.code(),
        err.class(),
        format!("{what}: {}", err.message()),
    )
}

/// The outcome of rebuilding one branch of a reparent onto a new base.
enum RebuildOutcome {
    /// The branch was rebuilt and any stashed changes restored; the value is
    /// the branch's new tip.
    Done(git2::Oid),
    /// The branch was rebuilt, but its stashed changes conflict with the
    /// rebuilt history and remain in the stash list; the error is what the
    /// whole reparent reports.
    StashConflict(git2::Error),
}

/// What one branch's turn in the update loop came to.
enum UpdateStep {
    /// The parent has not moved; rebuilding would only rewrite shas.
    UpToDate,
    /// The branch holds no commits of its own — a `--prune` candidate,
    /// never the default branch.
    Empty,
    /// The branch was rebuilt onto its parent's new tip: the tip it was
    /// rebuilt onto, and the rebuild's outcome.
    Rebuilt(git2::Oid, RebuildOutcome),
}

/// The config key holding the parent branch name of `branch`. The branch
/// name goes into the key verbatim — a name containing `/` is stored
/// unchanged; only _worktree_ admin names are encoded (`/` → `%2F`).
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

/// The admin name for a worktree checking out `branch`: the branch name with
/// `/` and `%` percent-encoded (`feature/foo` becomes `feature%2Ffoo`).
///
/// Admin names may not contain `/`, and encoding `%` first keeps the mapping
/// injective: `a/b` and a literal `a%2Fb` encode differently.
fn worktree_admin_name(branch: &str) -> String {
    branch.replace('%', "%25").replace('/', "%2F")
}

#[cfg(test)]
mod worktree_admin_name_tests {
    use super::worktree_admin_name;

    #[test]
    fn slash_free_names_are_unchanged() {
        assert_eq!(worktree_admin_name("feature"), "feature");
        assert_eq!(worktree_admin_name("feature-foo"), "feature-foo");
    }

    #[test]
    fn slashes_are_encoded() {
        assert_eq!(worktree_admin_name("feature/foo"), "feature%2Ffoo");
        assert_eq!(worktree_admin_name("a/b/c"), "a%2Fb%2Fc");
    }

    #[test]
    fn percent_is_encoded_first_so_encoding_is_injective() {
        assert_eq!(worktree_admin_name("a%2Fb"), "a%252Fb");
        assert_ne!(worktree_admin_name("a/b"), worktree_admin_name("a%2Fb"));
        assert_eq!(worktree_admin_name("100%"), "100%25");
    }
}

/// Wrap an [`std::io::Error`] in a [`git2::Error`], since this module's
/// functions report git2 errors uniformly.
pub(crate) fn io_err_to_git2(err: std::io::Error) -> git2::Error {
    git2::Error::new(
        git2::ErrorCode::GenericError,
        git2::ErrorClass::Os,
        err.to_string(),
    )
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

        repo.keeper().create("feature", None, None, false).unwrap();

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

        repo.keeper().create("feature", None, None, false).unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "upstream/main"]),
            "the new branch is based on the default remote's default branch"
        );
    }

    #[test]
    fn bases_on_the_given_remote_when_from_is_omitted() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.add_remote("upstream", "main");
        // Move upstream/main ahead of origin/main so the two candidate bases
        // differ; the default remote is origin (it wins among remotes with a
        // HEAD ref), so only an explicit `upstream` picks the newer base.
        repo.write_file("upstream-only.txt", "newer");
        repo.commit_all("upstream-only commit");
        repo.git_run(&["push", "-q", "upstream", "main"]);

        repo.keeper()
            .create("feature", None, Some("upstream"), false)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "upstream/main"]),
            "with a remote given, the base is that remote's default branch"
        );
        assert_ne!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "upstream/main is ahead of origin/main; the default remote is not used"
        );
    }

    #[test]
    fn resolves_from_against_the_given_remote() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.add_remote("upstream", "main");
        // `topic` exists only on upstream: neither as a local branch nor on
        // origin, the default remote.
        repo.git_run(&["branch", "topic"]);
        repo.git_run(&["push", "-q", "upstream", "topic"]);
        repo.git_run(&["branch", "-D", "topic"]);
        repo.git_run(&["fetch", "-q", "upstream"]);

        repo.keeper()
            .create("feature", Some("topic"), Some("upstream"), false)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature"]),
            repo.git_stdout(&["rev-parse", "upstream/topic"]),
            "`from` resolves against the given remote when it is not a local branch"
        );

        // Without the remote, `topic` exists neither locally nor on origin,
        // so the creation fails naming both refs it looked for.
        let err = repo
            .keeper()
            .create("feature2", Some("topic"), None, false)
            .unwrap_err();
        assert!(
            err.to_string().contains(
                "no branch `topic`: looked for refs/heads/topic and refs/remotes/origin/topic"
            ),
            "expected a not-found error naming the branch and both refs, got: {err}"
        );
    }

    #[test]
    fn bases_on_local_from_when_from_is_given() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("local-only.txt", "unpushed");
        repo.commit_all("unpushed local commit");

        repo.keeper()
            .create("feature", Some("main"), None, false)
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

        let err = repo
            .keeper()
            .create("feature", None, None, false)
            .unwrap_err();
        assert!(
            err.to_string().contains("exists"),
            "expected an 'already exists' error, got: {err}"
        );
    }

    #[test]
    fn errors_when_the_worktree_already_exists() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("feature", None, None, false).unwrap();

        let err = repo
            .keeper()
            .create("feature", None, None, false)
            .unwrap_err();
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
            .create("feature", Some("main"), None, false)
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

        repo.keeper().create("feature", None, None, false).unwrap();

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
        // base. Branch deletion removes the branch's whole `branch.<name>.*`
        // section (and renaming moves it to the new name), so stale keys can
        // only come from hand-written config, which `create` must not inherit.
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

        repo.keeper().create("feature", None, None, false).unwrap();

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
            .create("feature/foo", Some("main"), None, false)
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
        // Occupy the nested path `feature/foo` would use with an unrelated
        // worktree, so create fails at worktree creation, not branch creation.
        repo.add_unmanaged_worktree(".git/gitkeeper/feature/foo", "occupant");

        let err = repo
            .keeper()
            .create("feature/foo", None, None, false)
            .unwrap_err();
        assert!(err.to_string().contains("exists"), "got: {err}");
        assert!(
            !repo.has_branch("feature/foo"),
            "the newly-created branch must be rolled back when worktree creation fails"
        );
        assert!(
            repo.has_branch("occupant"),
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
        let wt = repo.keeper().create("feature", None, None, false).unwrap();
        let wt_path = wt.path().to_path_buf();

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

        let again = repo.keeper().create("feature", None, None, true).unwrap();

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
                .create("feature", Some("does-not-exist"), None, false)
                .is_err(),
            "basing on a branch with no origin/<branch> must fail"
        );
    }

    #[test]
    fn errors_when_there_is_no_remote() {
        let repo = TestRepo::new("main"); // no origin

        assert!(
            repo.keeper().create("feature", None, None, false).is_err(),
            "with no origin, the default base (refs/remotes/origin/HEAD) cannot be resolved"
        );
    }

    #[test]
    fn supports_multi_segment_branch_names() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper()
            .create("feature/foo", None, None, false)
            .unwrap();

        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature/foo"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the multi-segment branch is based on the remote default branch"
        );
        let wt = repo.path().join(".git/gitkeeper/feature/foo");
        assert!(
            wt.join(".git").exists(),
            "worktree is checked out at data_dir()/feature/foo"
        );
        assert!(
            repo.keeper().managed_worktrees().unwrap().any(|wt| wt
                .unwrap()
                .name()
                .unwrap()
                .unwrap()
                == "feature%2Ffoo"),
            "the worktree is listed by managed_worktrees() under its encoded admin name"
        );
    }

    #[test]
    fn slashed_and_flattened_branches_coexist() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        let slashed = repo
            .keeper()
            .create("feature/foo", None, None, false)
            .unwrap();
        let flattened = repo
            .keeper()
            .create("feature-foo", None, None, false)
            .unwrap();

        assert_ne!(
            slashed.path(),
            flattened.path(),
            "the two branches get distinct worktree paths"
        );
        assert_eq!(
            slashed.path(),
            &repo.path().join(".git/gitkeeper/feature/foo"),
            "the slashed branch's worktree lives at the nested path"
        );
        assert_eq!(
            flattened.path(),
            &repo.path().join(".git/gitkeeper/feature-foo")
        );
        assert!(
            repo.keeper().worktree_for_branch("feature/foo").is_ok(),
            "the slashed branch resolves via worktree_for_branch"
        );
        assert_eq!(
            repo.keeper()
                .worktree_for_branch("feature-foo")
                .unwrap()
                .path(),
            flattened.path(),
            "the flattened branch resolves to its own worktree, not the nested one"
        );

        // The admin name stays slash-free, so `git worktree list` enumerates
        // the worktree and the `worktrees/<name>/HEAD` revspec (used by
        // `status`) resolves to the branch's tip.
        assert_eq!(slashed.name().unwrap().unwrap(), "feature%2Ffoo");
        let listed = repo.git_stdout(&["worktree", "list", "--porcelain"]);
        assert!(
            listed.contains(".git/gitkeeper/feature/foo"),
            "git enumerates the nested worktree: {listed}"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "worktrees/feature%2Ffoo/HEAD"]),
            repo.git_stdout(&["rev-parse", "refs/heads/feature/foo"]),
            "the encoded admin name resolves as a revspec"
        );
    }

    #[test]
    fn force_reuses_the_branchs_own_worktree_not_one_sharing_its_old_name() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        // The old flattening collided these two branches on one worktree name.
        let flattened = repo
            .keeper()
            .create("feature-foo", None, None, false)
            .unwrap();
        let flattened_path = flattened.path().to_path_buf();
        repo.git_run(&[
            "-C",
            flattened_path.to_str().unwrap(),
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "feature-foo work",
        ]);
        let tip_before = repo.git_stdout(&["rev-parse", "refs/heads/feature-foo"]);

        repo.keeper()
            .create("feature/foo", None, None, true)
            .unwrap();

        assert!(
            repo.keeper().worktree_for_branch("feature-foo").is_ok(),
            "the feature-foo worktree survives the force-create"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/feature-foo"]),
            tip_before,
            "the feature-foo branch keeps its own commit"
        );
        assert!(
            repo.keeper().worktree_for_branch("feature/foo").is_ok(),
            "the force-created branch gets its own worktree"
        );
    }

    #[test]
    fn from_within_a_managed_worktree_creates_under_the_parent_data_dir() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wta = repo.add_worktree("wta");

        let gk = GitKeeper::discover(&wta).unwrap();
        gk.create("feature", None, None, false).unwrap();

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
            .create("feature", Some("topic"), None, false)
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

        repo.write_file("local-only.txt", "unpushed");
        repo.commit_all("unpushed local commit");
        repo.git_run(&["branch", "-f", "topic", "HEAD"]);

        repo.keeper()
            .create("feature", Some("topic"), None, false)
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
                .create("feature", Some(value), None, false)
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
            .create("feature", Some("topic"), None, false)
            .unwrap();
        let wt_path = wt.path().to_path_buf();

        repo.write_file("topic-advance.txt", "newer");
        repo.commit_all("topic moves ahead");
        repo.git_run(&["branch", "-f", "topic", "HEAD"]);

        repo.keeper()
            .create("feature", Some("topic"), None, true)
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
            .create("feature", Some("topic"), None, false)
            .unwrap();
        repo.keeper()
            .create("feature", Some("main"), None, true)
            .unwrap();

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
            .create("feature", Some("topic"), None, false)
            .unwrap();
        repo.keeper().create("feature", None, None, true).unwrap();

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
        // Mark the start of the range with a branch.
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

    #[test]
    fn commits_in_range_accepts_a_commit_oid_as_the_start() {
        let repo = TestRepo::new("main");
        repo.write_file("a.txt", "1");
        repo.commit_all("first");
        // A recorded base commit is an oid, not a refname.
        let base = repo.git_stdout(&["rev-parse", "HEAD"]);
        repo.write_file("b.txt", "2");
        repo.commit_all("second");

        let gk = repo.keeper();
        let summaries: Vec<String> = gk
            .commits_in_range(&base, "HEAD")
            .unwrap()
            .map(|c| {
                c.unwrap()
                    .summary()
                    .unwrap()
                    .expect("commit has a summary")
                    .to_string()
            })
            .collect();
        assert_eq!(summaries, vec!["second"]);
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
        repo.git_run(&["remote", "set-head", "--delete", "one"]);
        repo.git_run(&["remote", "set-head", "--delete", "two"]);

        assert!(repo.keeper().default_remote().is_err());
    }

    #[test]
    fn worktree_considers_its_own_branch_not_the_main_worktrees() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.add_remote("upstream", "main");
        let wt = repo.keeper().create("feature", None, None, false).unwrap();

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
        let wt = repo.keeper().create("feature", None, None, false).unwrap();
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

        gk.set_parent("feature", Some("other")).unwrap();
        assert_eq!(gk.parent("feature").unwrap().as_deref(), Some("other"));

        gk.set_parent("feature", None).unwrap();
        assert_eq!(gk.parent("feature").unwrap(), None);
    }

    #[test]
    fn set_parent_unset_is_noop() {
        let repo = TestRepo::new("main");
        let gk = repo.keeper();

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

        repo.write_file("b.txt", "2");
        repo.commit_all("third");
        let other = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();
        gk.set_base_commit("feature", other).unwrap();
        assert_eq!(gk.base_commit("feature").unwrap(), Some(other));

        gk.set_parent("feature", Some("main")).unwrap();
        gk.clear_parent_metadata("feature").unwrap();
        assert_eq!(gk.parent("feature").unwrap(), None);
        assert_eq!(gk.base_commit("feature").unwrap(), None);
    }

    #[test]
    fn clear_parent_metadata_noop_when_absent() {
        let repo = TestRepo::new("main");
        let gk = repo.keeper();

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
        gk.set_parent("feature/foo", Some("main")).unwrap();
        assert_eq!(gk.parent("feature/foo").unwrap().as_deref(), Some("main"));
        gk.set_base_commit("feature/foo", oid).unwrap();
        assert_eq!(gk.base_commit("feature/foo").unwrap(), Some(oid));
    }

    #[test]
    fn is_managed_follows_the_base_commit_key() {
        let repo = TestRepo::new("main");
        let gk = repo.keeper();

        assert!(!gk.is_managed("feature").unwrap(), "no key, not managed");

        gk.set_parent("feature", Some("main")).unwrap();
        assert!(
            !gk.is_managed("feature").unwrap(),
            "gk-parent alone does not make a branch managed"
        );

        gk.set_base_commit("feature", git2::Oid::ZERO_SHA1).unwrap();
        assert!(gk.is_managed("feature").unwrap());

        gk.clear_parent_metadata("feature").unwrap();
        assert!(!gk.is_managed("feature").unwrap());
    }

    #[test]
    fn managed_branches_lists_managed_branches_that_exist_locally_sorted() {
        let repo = TestRepo::new("main");
        let oid = git2::Oid::ZERO_SHA1.to_string();

        let gk = repo.keeper();
        for name in ["zed", "feature/foo", "v1.2"] {
            gk.set_base_commit(name, git2::Oid::ZERO_SHA1).unwrap();
            repo.git_run(&["branch", name]);
        }
        repo.git_run(&["config", "branch.ghost.gk-base-commit", &oid]);
        repo.git_run(&["config", "branch.unmanaged.gk-parent", "main"]);

        assert_eq!(
            gk.managed_branches().unwrap(),
            ["feature/foo", "v1.2", "zed"],
            "sorted, names with `/` and `.` kept whole"
        );
    }

    #[test]
    fn invalid_base_commit_is_an_error() {
        let repo = TestRepo::new("main");
        repo.git_run(&["config", "branch.feature.gk-base-commit", "not-an-oid"]);

        let gk = repo.keeper();
        let err = gk.base_commit("feature").unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::Invalid);
    }

    const IN_CHILD_MARKER: &str = "GITKEEPER_TEST_IN_CHILD";

    // Runs `body` in a re-exec'd child with `HOME` and `XDG_CONFIG_HOME`
    // pointed at fresh temp dirs, so global-config writes land somewhere
    // observable instead of the real `~/.gitconfig`. The environment is
    // deliberately not mutated in-process: `set_var` is `unsafe` in edition
    // 2024, it races with the other tests running in parallel threads, and
    // libgit2 caches sysdir state.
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
        run_with_clean_global_config(
            "gitkeeper::parent_metadata_tests::writes_land_in_local_config",
            || {
                let repo = TestRepo::new("main");
                let oid = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();
                let oid_str = oid.to_string();
                let gk = repo.keeper();

                gk.set_parent("feature", Some("main")).unwrap();
                gk.set_base_commit("feature", oid).unwrap();

                let local = std::fs::read_to_string(repo.path().join(".git/config")).unwrap();
                assert!(
                    local.contains("gk-parent = main"),
                    "local config is missing `gk-parent`:\n{local}"
                );
                assert!(
                    local.contains(&format!("gk-base-commit = {oid_str}")),
                    "local config is missing `gk-base-commit`:\n{local}"
                );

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

                gk.set_parent("feature", None).unwrap();
                let local = std::fs::read_to_string(repo.path().join(".git/config")).unwrap();
                assert!(
                    !local.contains("gk-parent"),
                    "`gk-parent` is still present after unset:\n{local}"
                );
                assert_eq!(gk.parent("feature").unwrap(), None);
            },
        );
    }

    #[test]
    fn local_write_shadows_global_value() {
        run_with_clean_global_config(
            "gitkeeper::parent_metadata_tests::local_write_shadows_global_value",
            || {
                let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
                std::fs::write(
                    home.join(".gitconfig"),
                    "[branch \"feature\"]\n\tgk-parent = global-parent\n",
                )
                .unwrap();

                let repo = TestRepo::new("main");
                let gk = repo.keeper();

                gk.set_parent("feature", Some("local-parent")).unwrap();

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
    fn missing_parent_names_the_branch_and_parent() {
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
        for expected in ["feature", "ghost"] {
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
    fn stack_returns_only_direct_children() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();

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
            .create("feature", Some("main"), None, false)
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
            .create("feature/nested", Some("main"), None, false)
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
        repo.keeper()
            .create("zeta", Some("main"), None, false)
            .unwrap();
        repo.keeper()
            .create("alpha", Some("main"), None, false)
            .unwrap();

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
            .create("feature", Some("main"), None, false)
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
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();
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
        repo.keeper().create("A", None, None, false).unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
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
        repo.keeper()
            .create("other", Some("main"), None, false)
            .unwrap();
        repo.keeper()
            .create("feature", Some("main"), None, false)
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
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();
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
    fn a_missing_worktree_is_a_not_found_error() {
        let repo = TestRepo::new("main");

        let err = repo
            .keeper()
            .remove_and_reparent("ghost", false)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::NotFound);
        assert_eq!(
            err.message(),
            "branch `ghost` has no worktree",
            "the message names the branch, not a stale libgit2 error"
        );
        assert_eq!(
            repo.keeper().children("main").unwrap(),
            Vec::<String>::new(),
            "nothing changed: no panic, no config writes"
        );
    }

    #[test]
    fn one_failure_does_not_stop_the_others() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("bad", Some("main"), None, false)
            .unwrap();
        repo.keeper()
            .create("badchild", Some("bad"), None, false)
            .unwrap();
        repo.keeper()
            .create("good", Some("main"), None, false)
            .unwrap();
        repo.keeper()
            .create("goodchild", Some("good"), None, false)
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
mod pull_tests {
    use crate::testutil::TestRepo;
    use crate::{PullConflict, PullOutcome};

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

    /// Push `contents` as the new remote `main` on top of `base`, then return
    /// to local `main`.
    fn push_remote_commit(repo: &TestRepo, base: &str, file: &str, contents: &str, msg: &str) {
        repo.git_run(&["switch", "-q", "-c", "remote-work", base]);
        repo.write_file(file, contents);
        repo.git_run(&["add", file]);
        repo.git_run(&["commit", "-q", "-m", msg]);
        repo.git_run(&["push", "-q", "origin", "remote-work:refs/heads/main"]);
        repo.git_run(&["switch", "-q", "main"]);
        repo.git_run(&["branch", "-q", "-D", "remote-work"]);
    }

    #[test]
    fn pull_fast_forward_updates_branch_and_worktree() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        advance_remote(&repo, "HEAD", "remote.txt", "remote commit");

        let mut keeper = repo.keeper();
        keeper.pull("origin", None).unwrap();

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
        keeper.pull("origin", None).unwrap();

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
    fn pull_success_leaves_no_cherry_pick_state_behind() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");

        // A remote commit on top of the base commit, not the local one, so
        // the pull replays the local commit onto it.
        advance_remote(&repo, "main~1", "remote.txt", "remote commit");

        let outcome = repo.keeper().pull("origin", None).unwrap();
        assert!(
            matches!(outcome, PullOutcome::Updated { .. }),
            "the pull replayed the local commit"
        );

        let gitdir = repo.git_stdout(&["rev-parse", "--absolute-git-dir"]);
        for state in ["CHERRY_PICK_HEAD", "MERGE_MSG"] {
            assert!(
                !std::path::Path::new(&gitdir).join(state).exists(),
                "{state} is left behind after a successful pull"
            );
        }
    }

    #[test]
    fn pull_autostash_restores_uncommitted_changes() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        std::fs::write(repo.path().join("README.md"), "## WIP (uncommitted)").unwrap();
        std::fs::write(repo.path().join("untracked.txt"), "leave me").unwrap();

        advance_remote(&repo, "HEAD", "remote.txt", "remote commit");

        let mut keeper = repo.keeper();
        keeper.pull("origin", None).unwrap();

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
    fn pull_failure_names_changes_stash_cannot_clear() {
        let mut repo = TestRepo::new("main");
        let sub = TestRepo::new("main");

        repo.git_run(&[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            sub.path().to_str().unwrap(),
            "sub",
        ]);
        repo.commit_all("add submodule");
        repo.add_origin("main");

        advance_remote(&repo, "HEAD", "remote.txt", "remote commit");

        // An unstaged change the stash can sweep away, and a submodule whose
        // clone has moved past the recorded gitlink, which it cannot.
        repo.write_file("README.md", "## Project (uncommitted)");
        std::fs::write(repo.path().join("sub/s.txt"), "new").unwrap();
        repo.git_run(&["-C", "sub", "config", "user.email", "s@example.com"]);
        repo.git_run(&["-C", "sub", "config", "user.name", "S"]);
        repo.git_run(&["-C", "sub", "add", "-A"]);
        repo.git_run(&["-C", "sub", "commit", "-q", "-m", "sub commit"]);

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", None).unwrap_err();
        assert!(
            err.message().contains("sub") && err.message().contains("main"),
            "the error names the branch and the leftover path: {}",
            err.message()
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("README.md")).unwrap(),
            "## Project (uncommitted)",
            "the stashed change is restored"
        );
        assert!(
            !repo.path().join(".git/rebase-apply").exists()
                && !repo.path().join(".git/rebase-merge").exists(),
            "no rebase is left in progress"
        );
        assert!(
            repo.git_stdout(&["stash", "list"]).is_empty(),
            "the stash is popped"
        );
    }

    #[test]
    fn pull_conflict_aborts_and_restores_state() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", None).unwrap_err();
        let msg = err.message();
        assert!(msg.contains("main"), "the error names the branch: {msg}");
        assert!(
            msg.contains("x.txt"),
            "the error names the conflicting path: {msg}"
        );
        assert!(
            msg.contains("local commit"),
            "the error names the rebased commit: {msg}"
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

        std::fs::write(repo.path().join("README.md"), "## WIP (uncommitted)").unwrap();

        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", None).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("main") && msg.contains("x.txt"),
            "the error names the branch and the conflicting path: {msg}"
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
    fn pull_conflict_handler_drops_and_continues() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local one");
        repo.commit_all("local one");
        repo.write_file("x.txt", "local two");
        repo.commit_all("local two");
        repo.write_file("y.txt", "local three");
        repo.commit_all("local three");

        // A remote commit touching the same file: the first two local commits
        // conflict with it, the third does not.
        advance_remote(&repo, "main~3", "x.txt", "remote commit");

        let mut seen: Vec<PullConflict> = Vec::new();
        let mut handler = |conflict: &PullConflict| {
            seen.push(conflict.clone());
            Ok(true)
        };

        let mut keeper = repo.keeper();
        let outcome = keeper.pull("origin", Some(&mut handler)).unwrap();

        assert!(
            matches!(
                outcome,
                PullOutcome::Updated {
                    skipped_commits: 0,
                    dropped_commits: 2,
                    ..
                }
            ),
            "both conflicting commits are dropped, got: {outcome:?}"
        );
        assert_eq!(
            seen.iter()
                .map(|conflict| conflict.summary.as_str())
                .collect::<Vec<_>>(),
            ["local one", "local two"],
            "the handler sees each conflicting commit, oldest first"
        );
        assert!(
            seen.iter()
                .all(|conflict| conflict.paths == ["x.txt".to_string()]),
            "the handler sees the conflicting paths: {seen:?}"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s"]),
            "local three\nremote commit\ninitial",
            "only the clean commit is replayed"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("x.txt")).unwrap(),
            "remote content",
            "the dropped commits' changes do not survive"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("y.txt")).unwrap(),
            "local three",
            "the clean commit's change survives"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn pull_conflict_handler_declining_restores_state() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let mut handler = |conflict: &PullConflict| {
            assert_eq!(conflict.summary, "local commit");
            Ok(false)
        };

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", Some(&mut handler)).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("main") && msg.contains("x.txt") && msg.contains("local commit"),
            "the error names the branch, the commit, and the path: {msg}"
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
    }

    #[test]
    fn pull_cancels_when_cancelled() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let _cancel = super::arm_cancellation();
        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", None).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("update cancelled"),
            "the pull reports the cancellation, got: {msg}"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the branch is back where it started"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn pull_conflict_handler_error_stops_the_pull() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("x.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        advance_remote(&repo, "main~1", "x.txt", "remote commit");

        let mut handler = |_: &PullConflict| {
            Err(git2::Error::new(
                git2::ErrorCode::GenericError,
                git2::ErrorClass::Callback,
                "handler said no",
            ))
        };

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", Some(&mut handler)).unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("main") && msg.contains("handler said no"),
            "the error names the branch and the handler's failure: {msg}"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the branch is back where it started"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn pull_errors_when_no_upstream_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["switch", "-q", "-c", "feature"]);

        let mut keeper = repo.keeper();
        let err = keeper.pull("origin", None).unwrap_err();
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
        let err = keeper.pull("origin", None).unwrap_err();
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
            keeper.pull("origin", None).is_err(),
            "with no origin there is nothing to pull from"
        );
    }

    #[test]
    fn pull_noop_when_up_to_date() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        let mut keeper = repo.keeper();
        keeper.pull("origin", None).unwrap();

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

        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        let mut keeper = repo.keeper();
        keeper.pull("origin", None).unwrap();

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

    #[test]
    fn pull_prunes_tracking_refs_of_branches_deleted_on_the_remote() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        // Two extra branches on origin; `gone` is then deleted server-side,
        // the way a branch disappears once merged upstream. A push --delete
        // would also drop the local tracking ref, hiding the staleness.
        repo.git_run(&["branch", "topic"]);
        repo.git_run(&["branch", "gone"]);
        repo.git_run(&["push", "-q", "origin", "topic", "gone"]);
        repo.origin_git_run(&["branch", "-D", "gone"]);

        let refs_before = repo.git_stdout(&["for-each-ref", "--format=%(refname:short)"]);
        assert!(
            refs_before.lines().any(|line| line == "origin/gone"),
            "origin/gone exists before the pull"
        );

        let mut keeper = repo.keeper();
        keeper.pull("origin", None).unwrap();

        let refs = repo.git_stdout(&["for-each-ref", "--format=%(refname:short)"]);
        assert!(
            !refs.lines().any(|line| line == "origin/gone"),
            "the tracking ref of the branch deleted upstream is pruned, got: {refs}"
        );
        assert!(
            refs.lines().any(|line| line == "origin/topic"),
            "the tracking ref of the branch still on the remote stays"
        );
    }

    #[test]
    fn pull_skips_a_commit_already_squashed_into_upstream() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");
        let head_before = repo.git_stdout(&["rev-parse", "HEAD"]);

        // Squash-merged upstream: same content, different sha.
        push_remote_commit(
            &repo,
            "main~1",
            "local.txt",
            "local content",
            "squashed local commit",
        );

        let mut keeper = repo.keeper();
        let outcome = keeper.pull("origin", None).unwrap();

        assert!(
            matches!(
                outcome,
                PullOutcome::Updated {
                    skipped_commits: 1,
                    ..
                }
            ),
            "the applied commit is skipped once, got: {outcome:?}"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            repo.git_stdout(&["rev-parse", "origin/main"]),
            "the branch moves to the upstream tip"
        );
        assert_ne!(
            repo.git_stdout(&["rev-parse", "HEAD"]),
            head_before,
            "the branch actually moved"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s"]),
            "squashed local commit\ninitial",
            "the local commit is not replayed on top"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("local.txt")).unwrap(),
            "local content",
            "the change survives"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn pull_skips_only_the_commits_already_upstream() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.write_file("local.txt", "local content");
        repo.commit_all("local commit");
        repo.write_file("new.txt", "new content");
        repo.commit_all("second local commit");

        // Only the first commit was squashed upstream; the second is new work.
        push_remote_commit(
            &repo,
            "main~2",
            "local.txt",
            "local content",
            "squashed local commit",
        );

        let mut keeper = repo.keeper();
        let outcome = keeper.pull("origin", None).unwrap();

        assert!(
            matches!(
                outcome,
                PullOutcome::Updated {
                    skipped_commits: 1,
                    ..
                }
            ),
            "only the applied commit is skipped, got: {outcome:?}"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s"]),
            "second local commit\nsquashed local commit\ninitial",
            "the unapplied commit is replayed on top of the remote history"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("local.txt")).unwrap(),
            "local content",
            "the squashed change survives"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join("new.txt")).unwrap(),
            "new content",
            "the new commit's change survives"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }
}

#[cfg(test)]
mod reparent_tests {
    use crate::ReparentOutcome;
    use crate::testutil::TestRepo;

    /// Write `file` in `branch`'s managed worktree and commit it there.
    fn commit_in_worktree(repo: &TestRepo, branch: &str, file: &str, contents: &str, msg: &str) {
        let dir = format!(".git/gitkeeper/{branch}");
        repo.write_file(format!("{dir}/{file}"), contents);
        repo.git_run(&["-C", dir.as_str(), "add", file]);
        repo.git_run(&["-C", dir.as_str(), "commit", "-q", "-m", msg]);
    }

    #[test]
    fn no_update_changes_only_the_parent_metadata() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");
        commit_in_worktree(&repo, "C", "c.txt", "C content", "c commit");
        let b_tip = repo.git_stdout(&["rev-parse", "refs/heads/B"]);
        let b_base = repo.keeper().base_commit("B").unwrap();
        let c_tip = repo.git_stdout(&["rev-parse", "refs/heads/C"]);
        let c_base = repo.keeper().base_commit("C").unwrap();

        let outcome = repo.keeper().reparent("B", Some("main"), true).unwrap();

        assert_eq!(
            outcome,
            ReparentOutcome {
                parent: Some("main".to_string()),
                rebuilt: Vec::new(),
            },
            "the parent is recorded and nothing is rebuilt"
        );
        assert_eq!(
            repo.keeper().parent("B").unwrap(),
            Some("main".to_string()),
            "gk-parent is rewritten"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/B"]),
            b_tip,
            "the history is left alone"
        );
        assert_eq!(
            repo.keeper().base_commit("B").unwrap(),
            b_base,
            "the bookmark is left alone"
        );
        assert_eq!(
            repo.keeper().parent("C").unwrap(),
            Some("B".to_string()),
            "descendants are untouched"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/C"]),
            c_tip,
            "a descendant's history is left alone"
        );
        assert_eq!(
            repo.keeper().base_commit("C").unwrap(),
            c_base,
            "a descendant's bookmark is left alone"
        );
    }

    #[test]
    fn reparent_without_onto_clears_the_parent() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();

        let outcome = repo.keeper().reparent("A", None, true).unwrap();

        assert_eq!(outcome.parent, None);
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            None,
            "gk-parent is cleared, the default-branch representation"
        );
    }

    #[test]
    fn reparent_rejects_an_unmanaged_branch() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();

        let err = repo
            .keeper()
            .reparent("ghost", Some("main"), false)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::NotFound);
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            Some("main".to_string()),
            "nothing changed"
        );
    }

    #[test]
    fn reparent_rejects_an_unknown_onto() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        let a_tip = repo.git_stdout(&["rev-parse", "refs/heads/A"]);

        let err = repo
            .keeper()
            .reparent("A", Some("nope"), false)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::NotFound);
        assert!(
            err.message().contains("no branch"),
            "the error names the branch it could not resolve: {}",
            err.message()
        );
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            Some("main".to_string()),
            "nothing changed"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            a_tip,
            "the history is untouched"
        );
    }

    #[test]
    fn reparent_rejects_onto_itself_or_a_descendant() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();

        for onto in ["A", "B", "C"] {
            let err = repo.keeper().reparent("A", Some(onto), false).unwrap_err();
            assert_eq!(
                err.code(),
                git2::ErrorCode::Invalid,
                "onto {onto} — itself or a descendant — must be rejected"
            );
        }
        let err = repo.keeper().reparent("A", Some("B"), false).unwrap_err();
        assert!(
            err.message().contains("stacked on it"),
            "the error explains the cycle: {}",
            err.message()
        );
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            Some("main".to_string()),
            "nothing changed"
        );
    }

    #[test]
    fn reparent_rejects_a_subtree_branch_missing_its_bookmark() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        let a_tip = repo.git_stdout(&["rev-parse", "refs/heads/A"]);
        repo.git_run(&["config", "--unset", "branch.B.gk-base-commit"]);

        let err = repo
            .keeper()
            .reparent("A", Some("main"), false)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::Invalid);
        assert!(
            err.message().contains("no gk-base-commit"),
            "the error names the branch without a bookmark: {}",
            err.message()
        );
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            Some("main".to_string()),
            "validation happens before anything is mutated"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            a_tip,
            "the history is untouched"
        );
    }

    #[test]
    fn reparent_rebuilds_the_stack_onto_the_new_parent() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");
        commit_in_worktree(&repo, "C", "c.txt", "C content", "c commit");

        repo.keeper()
            .create("newbase", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(&repo, "newbase", "n.txt", "newbase content", "n commit");
        let newbase_tip = repo.git_stdout(&["rev-parse", "refs/heads/newbase"]);

        let outcome = repo.keeper().reparent("A", Some("newbase"), false).unwrap();

        assert_eq!(
            outcome,
            ReparentOutcome {
                parent: Some("newbase".to_string()),
                rebuilt: vec!["A".to_string(), "B".to_string(), "C".to_string()],
            },
            "the parent is recorded and the whole subtree is rebuilt, parent-first"
        );
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            Some("newbase".to_string())
        );
        assert_eq!(
            repo.keeper().parent("B").unwrap(),
            Some("A".to_string()),
            "the stack below A keeps pointing at it"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "a commit\nn commit\ninitial",
            "the own commit is re-picked on the new base"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/B"]),
            "b commit\na commit\nn commit\ninitial",
            "the child is rebuilt on the parent's new tip"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/C"]),
            "c commit\nb commit\na commit\nn commit\ninitial"
        );
        assert_eq!(
            repo.keeper()
                .base_commit("A")
                .unwrap()
                .map(|base| base.to_string()),
            Some(newbase_tip),
            "the bookmark moves with the rebuilt commits"
        );
        assert_eq!(
            repo.keeper()
                .base_commit("B")
                .unwrap()
                .map(|base| base.to_string()),
            Some(repo.git_stdout(&["rev-parse", "refs/heads/A"])),
            "the child's bookmark is the parent's new tip"
        );
        assert_eq!(
            repo.keeper()
                .base_commit("C")
                .unwrap()
                .map(|base| base.to_string()),
            Some(repo.git_stdout(&["rev-parse", "refs/heads/B"]))
        );
        assert!(
            repo.path().join(".git/gitkeeper/A/a.txt").exists(),
            "the worktree reflects the rebuilt history"
        );
    }

    #[test]
    fn reparent_skips_commits_already_in_the_new_base() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(&repo, "A", "same.txt", "same content", "a commit");

        repo.keeper()
            .create("newbase", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(
            &repo,
            "newbase",
            "same.txt",
            "same content",
            "newbase commit",
        );
        let newbase_tip = repo.git_stdout(&["rev-parse", "refs/heads/newbase"]);

        let outcome = repo.keeper().reparent("A", Some("newbase"), false).unwrap();

        assert_eq!(outcome.rebuilt, vec!["A".to_string()]);
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            newbase_tip,
            "the already-applied commit is skipped, not duplicated"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "newbase commit\ninitial"
        );
        assert_eq!(
            repo.keeper()
                .base_commit("A")
                .unwrap()
                .map(|base| base.to_string()),
            Some(newbase_tip)
        );
    }

    #[test]
    fn reparent_an_empty_branch_onto_a_new_base() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();

        repo.keeper()
            .create("newbase", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(&repo, "newbase", "n.txt", "newbase content", "n commit");
        let newbase_tip = repo.git_stdout(&["rev-parse", "refs/heads/newbase"]);

        let outcome = repo.keeper().reparent("A", Some("newbase"), false).unwrap();

        assert_eq!(outcome.rebuilt, vec!["A".to_string()]);
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            newbase_tip,
            "a branch with no own commits just moves onto the new base"
        );
        assert_eq!(
            repo.keeper()
                .base_commit("A")
                .unwrap()
                .map(|base| base.to_string()),
            Some(newbase_tip)
        );
    }

    #[test]
    fn reparent_autostashes_uncommitted_changes_and_restores_them() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        repo.keeper()
            .create("newbase", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(&repo, "newbase", "n.txt", "newbase content", "n commit");

        // An uncommitted tracked change and an untracked file in A's worktree.
        repo.write_file(".git/gitkeeper/A/a.txt", "dirty content");
        repo.write_file(".git/gitkeeper/A/untracked.txt", "stay put");

        repo.keeper().reparent("A", Some("newbase"), false).unwrap();

        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "a commit\nn commit\ninitial",
            "the rebuild happened"
        );
        assert!(
            repo.path().join(".git/gitkeeper/A/untracked.txt").exists(),
            "untracked files stay put"
        );
        assert_eq!(
            std::fs::read_to_string(repo.path().join(".git/gitkeeper/A/a.txt")).unwrap(),
            "dirty content",
            "the stashed change is restored after the rebuild"
        );
        assert_eq!(
            repo.git_stdout(&["-C", ".git/gitkeeper/A", "diff", "--name-only"]),
            "a.txt",
            "the restored change is unstaged, like after a stash pop"
        );
    }

    #[test]
    fn a_stash_pop_conflict_reports_the_rebuilt_branch() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        repo.keeper()
            .create("newbase", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(
            &repo,
            "newbase",
            "README.md",
            "newbase readme",
            "newbase commit",
        );

        // A dirty change to README.md, the file the new base also changes.
        repo.write_file(".git/gitkeeper/A/README.md", "dirty readme");

        let err = repo
            .keeper()
            .reparent("A", Some("newbase"), false)
            .unwrap_err();

        assert_eq!(err.code(), git2::ErrorCode::GenericError);
        assert!(
            err.message().contains("could not restore the stashed"),
            "the error reports the unrestored stash: {}",
            err.message()
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "a commit\nnewbase commit\ninitial",
            "the branch keeps its rebuilt history"
        );
        assert!(
            !repo.git_stdout(&["stash", "list"]).is_empty(),
            "the stash remains in the stash list"
        );
        assert!(
            repo.git_stdout(&["-C", ".git/gitkeeper/A", "status", "--porcelain"])
                .contains("README.md"),
            "the conflict is left in the worktree"
        );
    }

    #[test]
    fn a_cherry_pick_conflict_rolls_back_the_whole_subtree() {
        let repo = TestRepo::new("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        repo.keeper().create("C", Some("B"), None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");
        commit_in_worktree(&repo, "C", "c.txt", "C content", "c commit");
        let a_tip = repo.git_stdout(&["rev-parse", "refs/heads/A"]);
        let b_tip = repo.git_stdout(&["rev-parse", "refs/heads/B"]);
        let c_tip = repo.git_stdout(&["rev-parse", "refs/heads/C"]);
        // B was created from A before A had commits, so the original
        // bookmarks are captured rather than assumed.
        let a_base = repo.keeper().base_commit("A").unwrap();
        let b_base = repo.keeper().base_commit("B").unwrap();

        // The new base adds the file C's commit adds, with different content:
        // C's pick conflicts after A and B were already rebuilt.
        repo.keeper()
            .create("newbase", Some("main"), None, false)
            .unwrap();
        commit_in_worktree(
            &repo,
            "newbase",
            "c.txt",
            "newbase content",
            "newbase commit",
        );

        let err = repo
            .keeper()
            .reparent("A", Some("newbase"), false)
            .unwrap_err();

        // libgit2's cherrypick leaves the index conflicted and reports success;
        // the wrapper reports the conflict as Unmerged, naming the commit and
        // the conflicting paths — the same error gk cherry-pick gives.
        assert_eq!(err.code(), git2::ErrorCode::Unmerged);
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            a_tip,
            "the rebuilt ancestors are restored to their original tips"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/B"]),
            b_tip,
            "the rebuilt ancestor is restored"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/C"]),
            c_tip,
            "the failed branch is restored"
        );
        assert_eq!(
            repo.keeper().base_commit("A").unwrap(),
            a_base,
            "the bookmarks are restored"
        );
        assert_eq!(
            repo.keeper().base_commit("B").unwrap(),
            b_base,
            "the ancestor's bookmark is restored"
        );
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            Some("main".to_string()),
            "gk-parent is restored"
        );
        assert!(
            repo.git_stdout(&["-C", ".git/gitkeeper/A", "status", "--porcelain"])
                .is_empty(),
            "the restored worktree is clean"
        );
    }

    #[test]
    fn reparent_without_onto_rebuilds_onto_the_default_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper()
            .create("A", Some("main"), None, false)
            .unwrap();
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");

        // Advance the default branch and push it, so the remote default
        // moves ahead of the stack.
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().reparent("A", None, false).unwrap();

        assert_eq!(
            outcome,
            ReparentOutcome {
                parent: None,
                rebuilt: vec!["A".to_string(), "B".to_string()],
            }
        );
        assert_eq!(
            repo.keeper().parent("A").unwrap(),
            None,
            "gk-parent is cleared, the default-branch representation"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "a commit\nmain commit\ninitial",
            "the stack is rebuilt onto the default branch"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/B"]),
            "b commit\na commit\nmain commit\ninitial"
        );
    }
}

#[cfg(test)]
mod update_tests {
    use crate::PullOutcome;
    use crate::testutil::TestRepo;

    fn commit_in_worktree(repo: &TestRepo, branch: &str, file: &str, contents: &str, msg: &str) {
        let dir = format!(".git/gitkeeper/{branch}");
        repo.write_file(format!("{dir}/{file}"), contents);
        repo.git_run(&["-C", dir.as_str(), "add", file]);
        repo.git_run(&["-C", dir.as_str(), "commit", "-q", "-m", msg]);
    }

    #[test]
    fn a_branch_tracks_an_amended_default_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(
            matches!(outcome.pull, PullOutcome::UpToDate),
            "local main is already at origin/main"
        );
        assert_eq!(outcome.updated, ["A"]);
        assert!(outcome.up_to_date.is_empty());
        assert!(outcome.failed.is_empty());
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "a commit\namended main commit\ninitial",
            "A's own commit is re-picked onto the amended base"
        );
        let main_tip = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "main"])).unwrap();
        assert_eq!(
            repo.keeper().base_commit("A").unwrap(),
            Some(main_tip),
            "the bookmark moves to the new base"
        );
    }

    #[test]
    fn rebuild_leaves_no_cherry_pick_state_behind() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();
        assert_eq!(outcome.updated, ["A"], "A is rebuilt onto the amended base");

        let gitdir =
            repo.git_stdout(&["-C", ".git/gitkeeper/A", "rev-parse", "--absolute-git-dir"]);
        for state in ["CHERRY_PICK_HEAD", "MERGE_MSG"] {
            assert!(
                !std::path::Path::new(&gitdir).join(state).exists(),
                "{state} is left in the worktree's gitdir after a successful rebuild"
            );
        }
    }

    #[test]
    fn a_branch_is_skipped_when_its_parent_has_not_moved() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        let tip_before = repo.git_stdout(&["rev-parse", "refs/heads/A"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(matches!(outcome.pull, PullOutcome::UpToDate));
        assert_eq!(outcome.up_to_date, ["A"]);
        assert!(outcome.updated.is_empty());
        assert!(outcome.failed.is_empty());
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            tip_before,
            "the branch is not touched"
        );
    }

    #[test]
    fn update_stops_when_cancelled() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        let main_tip = repo.git_stdout(&["rev-parse", "main"]);
        let a_tip = repo.git_stdout(&["rev-parse", "refs/heads/A"]);

        let _cancel = super::arm_cancellation();
        let err = repo
            .keeper()
            .update(None, &[], false, false, None)
            .unwrap_err();
        let msg = err.message();
        assert!(
            msg.contains("update cancelled"),
            "the update reports the cancellation, got: {msg}"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "main"]),
            main_tip,
            "main is untouched"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            a_tip,
            "no branch is rebuilt"
        );
        assert!(
            repo.git_stdout(&["status", "--porcelain"]).is_empty(),
            "the worktree is left clean"
        );
    }

    #[test]
    fn children_follow_their_parents() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert_eq!(
            outcome.updated,
            ["A", "B"],
            "parents rebuild before children"
        );
        assert!(outcome.failed.is_empty());
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/B"]),
            "b commit\na commit\namended main commit\ninitial"
        );
    }

    #[test]
    fn update_errors_when_head_is_not_the_default_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.git_run(&["switch", "-q", "-c", "elsewhere"]);

        let err = repo
            .keeper()
            .update(None, &[], false, false, None)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::Invalid);
        let msg = err.message();
        assert!(msg.contains("cannot update on `elsewhere`"), "{msg}");
        assert!(
            msg.contains("the default branch of `origin` is `main`"),
            "{msg}"
        );
    }

    #[test]
    fn unmanaged_branches_are_untouched() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        repo.add_unmanaged_worktree("loose-wt", "loose");
        repo.write_file("loose-wt/l.txt", "loose content");
        repo.git_run(&["-C", "loose-wt", "add", "l.txt"]);
        repo.git_run(&["-C", "loose-wt", "commit", "-q", "-m", "loose commit"]);
        let loose_tip = repo.git_stdout(&["rev-parse", "refs/heads/loose"]);

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();
        assert_eq!(outcome.updated, ["A"]);
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/loose"]),
            loose_tip,
            "the unmanaged branch is not in the registry, so not updated"
        );
    }

    #[test]
    fn a_conflict_fails_the_branch_and_skips_its_descendants() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("f.txt", "base");
        repo.commit_all("base content");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "f.txt", "A version", "a commit");
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");
        let a_tip = repo.git_stdout(&["rev-parse", "refs/heads/A"]);
        let b_tip = repo.git_stdout(&["rev-parse", "refs/heads/B"]);

        repo.write_file("f.txt", "main version");
        repo.git_run(&["commit", "-q", "--amend", "-a", "-m", "amended base"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(outcome.updated.is_empty());
        assert!(outcome.up_to_date.is_empty());
        assert_eq!(outcome.failed.len(), 2, "A fails, B is skipped after it");
        assert_eq!(outcome.failed[0].0, "A");
        assert_eq!(outcome.failed[1].0, "B");
        assert!(
            outcome.failed[1].1.message().contains("skipped"),
            "{}",
            outcome.failed[1].1.message()
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            a_tip,
            "the failed branch keeps its history"
        );
        assert_eq!(repo.git_stdout(&["rev-parse", "refs/heads/B"]), b_tip);
    }

    #[test]
    fn a_branch_whose_parent_is_missing_fails() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let head = repo.git_stdout(&["rev-parse", "HEAD"]);
        repo.git_run(&["branch", "B"]);
        repo.git_run(&["config", "branch.B.gk-parent", "ghost"]);
        repo.git_run(&["config", "branch.B.gk-base-commit", &head]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(outcome.updated.is_empty());
        assert!(outcome.up_to_date.is_empty());
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, "B");
        let msg = outcome.failed[0].1.message();
        assert!(msg.contains("ghost"), "{msg}");
    }

    #[test]
    fn a_managed_branch_without_a_worktree_fails_alongside_updated_ones() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        repo.git_run(&["branch", "C"]);
        let head = repo.git_stdout(&["rev-parse", "HEAD"]);
        repo.git_run(&["config", "branch.C.gk-base-commit", &head]);

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert_eq!(outcome.updated, ["A"], "the healthy branch still updates");
        assert!(outcome.up_to_date.is_empty());
        assert_eq!(outcome.failed.len(), 1);
        assert_eq!(outcome.failed[0].0, "C");
        let msg = outcome.failed[0].1.message();
        assert!(msg.contains("has no worktree"), "{msg}");
    }

    #[test]
    fn a_branch_squash_merged_into_its_parent_collapses_onto_the_parent() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        // Squash-merged into main: A's own commit is already applied there.
        repo.write_file("a.txt", "A content");
        repo.commit_all("squashed a commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(matches!(outcome.pull, PullOutcome::UpToDate));
        assert_eq!(outcome.updated, ["A"]);
        assert!(outcome.failed.is_empty());
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "squashed a commit\ninitial",
            "A's commit is already in main, so A collapses onto main's tip"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            repo.git_stdout(&["rev-parse", "main"]),
            "A sits at main's tip"
        );
    }

    #[test]
    fn update_drops_a_commit_already_rebase_merged_into_its_parent() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("f.txt", "base");
        repo.commit_all("base content");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "f.txt", "A version", "a commit");

        // Rebase-merged into main: the same change lands upstream under a new
        // sha, and a later main commit extends the same region — re-picking
        // A's commit onto the new tip would conflict.
        repo.write_file("f.txt", "A version");
        repo.commit_all("squashed a commit");
        repo.write_file("f.txt", "A version\nmain extends the region");
        repo.commit_all("main extends the region");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.updated, ["A"]);
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "main extends the region\nsquashed a commit\nbase content\ninitial",
            "the rebase-merged commit is dropped instead of re-picked"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            repo.git_stdout(&["rev-parse", "main"]),
            "A collapses onto main's tip"
        );
    }

    #[test]
    fn update_drops_a_commit_squashed_upstream_next_to_reformatted_lines() {
        // Minimal fixture: a paragraph A rewrites, an adjacent table an
        // unrelated commit reformats, and trailing content A drops.
        const BASE: &str = r"## update

p1
p2
p3
p4

| t1 |
| t2 |

z1
";
        const THEIRS: &str = r"## update

q1
q2
q3
q4
q5
q6

| t1 |
| t2 |
";
        const REFORMAT: &str = r"## update

p1
p2
p3
p4

| T1 |
| T2 |

z1
";
        const FINAL: &str = r"## update

q1
q2
q3
q4
q5
q6

| T1 |
| T2 |
";

        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("README.md", BASE);
        repo.commit_all("base content");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "README.md", THEIRS, "a commit");

        // Merged out of order: the reformat lands on main before the squash,
        // so the squashed commit's diff carries different context lines.
        // Re-picking A's commit onto the new tip conflicts, so the squash
        // must be recognised as the same change and the commit dropped.
        repo.write_file("README.md", REFORMAT);
        repo.commit_all("reformat the table");
        repo.write_file("README.md", FINAL);
        repo.commit_all("squashed a commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(
            outcome.pruned,
            ["A"],
            "the squashed commit is dropped and A empties"
        );
        assert!(!repo.has_branch("A"), "the merged branch is removed");
    }

    #[test]
    fn update_keeps_a_branch_only_commit_when_another_is_dropped() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("f.txt", "base");
        repo.commit_all("base content");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "f.txt", "A version", "a commit");
        commit_in_worktree(&repo, "A", "second.txt", "second content", "second commit");

        // The first commit is rebase-merged into main and the region is
        // extended there; the second commit exists only on A.
        repo.write_file("f.txt", "A version");
        repo.commit_all("squashed a commit");
        repo.write_file("f.txt", "A version\nmain extends the region");
        repo.commit_all("main extends the region");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, false, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.updated, ["A"]);
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "second commit\nmain extends the region\nsquashed a commit\nbase content\ninitial",
            "only the already-merged commit is dropped; the branch-only commit survives"
        );
    }

    #[test]
    fn update_force_drops_the_branchs_own_commits() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        commit_in_worktree(&repo, "A", "b.txt", "B content", "b commit");

        // main moves after A was created, so A has to be rebuilt.
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], true, false, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.updated, ["A"]);
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "main commit\ninitial",
            "force drops the commits that are only on the branch"
        );
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/A"]),
            repo.git_stdout(&["rev-parse", "main"]),
            "A sits at main's tip"
        );
    }

    #[test]
    fn update_prune_removes_a_branch_whose_work_is_merged() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        // Squash-merged into main: A's own commit is already applied there.
        repo.write_file("a.txt", "A content");
        repo.commit_all("squashed a commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.pruned, ["A"]);
        assert!(outcome.updated.is_empty());
        assert!(!repo.has_branch("A"), "the merged branch is removed");
    }

    #[test]
    fn update_prune_keeps_a_branch_with_unmerged_commits() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("f.txt", "base");
        repo.commit_all("base content");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "f.txt", "A version", "a commit");
        commit_in_worktree(&repo, "A", "second.txt", "second content", "second commit");

        // The first commit is rebase-merged into main and the region is
        // extended there; the second commit exists only on A.
        repo.write_file("f.txt", "A version");
        repo.commit_all("squashed a commit");
        repo.write_file("f.txt", "A version\nmain extends the region");
        repo.commit_all("main extends the region");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert!(outcome.pruned.is_empty(), "A still holds a commit");
        assert_eq!(outcome.updated, ["A"]);
        assert!(repo.has_branch("A"));
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/A"]),
            "second commit\nmain extends the region\nsquashed a commit\nbase content\ninitial"
        );
    }

    #[test]
    fn update_prune_reparents_the_children_of_a_pruned_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        commit_in_worktree(&repo, "B", "b.txt", "B content", "b commit");

        // A's commit is squash-merged into main; B's is not.
        repo.write_file("a.txt", "A content");
        repo.commit_all("squashed a commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.pruned, ["A"]);
        assert_eq!(outcome.updated, ["B"], "B is rebuilt after A's removal");
        assert!(!repo.has_branch("A"));
        assert_eq!(
            repo.keeper().parent("B").unwrap(),
            None,
            "B falls back to the default branch"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/B"]),
            "b commit\nsquashed a commit\nmain commit\ninitial"
        );
    }

    #[test]
    fn update_prune_removes_a_branch_squashed_into_one_upstream_commit() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        commit_in_worktree(&repo, "A", "b.txt", "B content", "b commit");

        // Both commits are squash-merged into a single upstream commit: no
        // patch-id matches, but every re-pick is already applied, so the
        // branch lands on the parent and is pruned.
        repo.write_file("a.txt", "A content");
        repo.write_file("b.txt", "B content");
        repo.commit_all("squashed both commits");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.pruned, ["A"]);
        assert!(!repo.has_branch("A"));
    }

    #[test]
    fn update_prune_never_removes_a_forced_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");

        // main moves after A was created, so A has to be rebuilt.
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], true, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert!(
            outcome.pruned.is_empty(),
            "a forced rebuild collapses the branch by dropping its commits, \
             which is not the same as the work being merged"
        );
        assert!(repo.has_branch("A"));
    }

    #[test]
    fn update_prune_removes_an_already_empty_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        // A is created but never committed on, and its parent has not moved.
        repo.keeper().create("A", None, None, false).unwrap();

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.pruned, ["A"]);
        assert!(outcome.up_to_date.is_empty());
        assert!(!repo.has_branch("A"), "the empty branch is removed");
    }

    #[test]
    fn update_prune_removes_an_already_empty_branch_when_the_parent_moves() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("A", None, None, false).unwrap();

        // main moves, so A is rebuilt; with no commits of its own it lands
        // on the parent and is pruned.
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.pruned, ["A"]);
        assert!(!repo.has_branch("A"), "the empty branch is removed");
    }

    #[test]
    fn update_prune_removes_an_already_empty_branch_even_when_forced() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        repo.keeper().create("A", None, None, false).unwrap();

        // main moves, so A would be rebuilt; force drops its — zero — own
        // commits, and pruning an empty branch loses nothing.
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        let outcome = repo.keeper().update(None, &[], true, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert_eq!(outcome.pruned, ["A"]);
        assert!(!repo.has_branch("A"), "the empty branch is removed");
    }

    #[test]
    fn update_prune_never_removes_the_default_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");

        // The default branch is normally not managed; mark it managed and
        // empty anyway — --prune must not remove it.
        let tip = repo.git_stdout(&["rev-parse", "refs/heads/main"]);
        repo.git_run(&["config", "branch.main.gk-base-commit", &tip]);

        let outcome = repo.keeper().update(None, &[], false, true, None).unwrap();

        assert!(outcome.failed.is_empty(), "{:?}", outcome.failed);
        assert!(outcome.pruned.is_empty());
        assert!(repo.has_branch("main"), "the default branch stays");
    }

    #[test]
    fn update_rebuilds_only_the_selected_branches() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        repo.keeper().create("B", None, None, false).unwrap();
        commit_in_worktree(&repo, "B", "b.txt", "b content", "b commit");
        let b_tip = repo.git_stdout(&["rev-parse", "refs/heads/B"]);

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo
            .keeper()
            .update(None, &["A".to_string()], false, false, None)
            .unwrap();

        assert_eq!(outcome.updated, ["A"]);
        assert!(outcome.up_to_date.is_empty());
        assert!(outcome.failed.is_empty());
        assert_eq!(
            repo.git_stdout(&["rev-parse", "refs/heads/B"]),
            b_tip,
            "the unselected branch is not touched"
        );
    }

    #[test]
    fn update_orders_the_selection_parent_first() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.write_file("main.txt", "main content");
        repo.commit_all("main commit");
        repo.git_run(&["push", "-q", "origin", "main"]);

        repo.keeper().create("A", None, None, false).unwrap();
        commit_in_worktree(&repo, "A", "a.txt", "A content", "a commit");
        repo.keeper().create("B", Some("A"), None, false).unwrap();
        commit_in_worktree(&repo, "B", "b.txt", "b content", "b commit");

        repo.git_run(&["commit", "-q", "--amend", "-m", "amended main commit"]);
        repo.git_run(&["push", "-q", "-f", "origin", "main"]);

        let outcome = repo
            .keeper()
            .update(
                None,
                &["B".to_string(), "A".to_string()],
                false,
                false,
                None,
            )
            .unwrap();

        assert_eq!(
            outcome.updated,
            ["A", "B"],
            "the selection keeps the managed parent-first order"
        );
        assert_eq!(
            repo.git_stdout(&["log", "--format=%s", "refs/heads/B"]),
            "b commit\na commit\namended main commit\ninitial"
        );
    }

    #[test]
    fn update_errors_on_a_branch_that_is_not_managed() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        repo.keeper().create("A", None, None, false).unwrap();

        let err = repo
            .keeper()
            .update(None, &["nope".to_string()], false, false, None)
            .unwrap_err();
        assert_eq!(err.code(), git2::ErrorCode::NotFound);
        let msg = err.message();
        assert!(msg.contains("nope"), "{msg}");
        assert!(msg.contains("gk status"), "{msg}");
        assert!(repo.has_branch("A"), "nothing changed");
    }
}

#[cfg(test)]
mod worktree_for_branch_tests {
    use crate::testutil::TestRepo;

    #[test]
    fn a_slashed_branch_is_found() {
        let repo = TestRepo::new("main");
        let created = repo
            .keeper()
            .create("feature/foo", Some("main"), None, false)
            .unwrap();

        let found = repo
            .keeper()
            .worktree_for_branch("feature/foo")
            .expect("the worktree created for the branch");
        assert_eq!(found.path(), created.path());
        assert_eq!(
            found.branch().unwrap().name().unwrap(),
            Some("feature/foo"),
            "the lookup matched the branch the worktree checks out"
        );
    }

    #[test]
    fn an_unmanaged_branch_has_no_worktree() {
        let repo = TestRepo::new("main");
        repo.git_run(&["branch", "lonely"]);

        let err = repo.keeper().worktree_for_branch("lonely").unwrap_err();
        assert_eq!(
            err.code(),
            git2::ErrorCode::NotFound,
            "a branch no worktree checks out has no worktree"
        );
        let err = repo.keeper().worktree_for_branch("ghost").unwrap_err();
        assert_eq!(
            err.code(),
            git2::ErrorCode::NotFound,
            "a branch that does not exist has no worktree"
        );
    }

    #[test]
    fn a_detached_worktree_is_skipped() {
        let repo = TestRepo::new("main");
        let path = repo.add_worktree("wip");
        repo.git_run(&["-C", path.to_str().unwrap(), "checkout", "-q", "--detach"]);
        assert!(repo.has_branch("wip"), "detaching keeps the branch");

        let err = repo.keeper().worktree_for_branch("wip").unwrap_err();
        assert_eq!(
            err.code(),
            git2::ErrorCode::NotFound,
            "a detached worktree has no branch to match, so the branch resolves to no worktree"
        );
    }

    #[test]
    fn a_legacy_flattened_worktree_is_found_by_its_branch() {
        let repo = TestRepo::new("main");
        // As an older gitkeeper would have left it: the flattened path and
        // admin name, checking out `feature/foo`.
        let path = repo.add_unmanaged_worktree(".git/gitkeeper/feature-foo", "feature/foo");

        let err = repo
            .keeper()
            .worktree_for_branch("feature-foo")
            .unwrap_err();
        assert_eq!(
            err.code(),
            git2::ErrorCode::NotFound,
            "the flattened worktree name matches no branch"
        );
        let found = repo
            .keeper()
            .worktree_for_branch("feature/foo")
            .expect("the legacy worktree");
        assert_eq!(found.path(), &path);
        assert_eq!(
            found.name().unwrap().unwrap(),
            "feature-foo",
            "the legacy worktree keeps its flattened admin name"
        );
    }
}
