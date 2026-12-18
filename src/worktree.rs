//! Gitkeeper-managed worktrees: the [`Worktree`] handle for a single
//! managed worktree and the [`ManagedWorktrees`] iterator over all of a
//! repository's managed worktrees.

use crate::auth::{approve, remote_callbacks};
use crate::gitkeeper::io_err_to_git2;
use crate::{BranchState, Result, branch_state, default_remote, porcelain_status_options};
use git2::Repository;
use std::path::{Path, PathBuf};

/// A gitkeeper-managed worktree: the [`git2::Worktree`] and the
/// repository checked out in it.
pub struct Worktree {
    worktree: git2::Worktree,
    repo: git2::Repository,
}

impl Worktree {
    /// Open the repository for the given worktree.
    pub(crate) fn open(worktree: git2::Worktree) -> Result<Worktree> {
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

    /// Stash the worktree's uncommitted tracked changes — the autostash step
    /// of the reparent rebuild, which matches [`crate::GitKeeper::pull`]'s —
    /// and report whether anything was stashed.
    ///
    /// Only tracked changes count: untracked and ignored files are left in
    /// place, matching the check `pull`'s autostash uses.
    pub(crate) fn stash_tracked_changes(&mut self) -> Result<bool> {
        let keep = git2::Status::WT_NEW.union(git2::Status::IGNORED);
        let dirty = self
            .repo
            .statuses(None)?
            .iter()
            .any(|entry| !entry.status().difference(keep).is_empty());
        if dirty {
            self.repo.stash_save2(&self.repo.signature()?, None, None)?;
        }
        Ok(dirty)
    }

    /// Pop the most recent stash back into this worktree — the restore step
    /// of the autostash. Fails when the stashed changes conflict with the
    /// current working tree, leaving the stash in the stash list.
    ///
    /// libgit2's `stash_pop` drops the stash even when the apply conflicts —
    /// it checks the conflict markers out and reports success — so the apply
    /// and the drop are split here: the stash is only dropped once the apply
    /// is clean, and a conflict leaves it recoverable from the stash list.
    pub(crate) fn stash_pop(&mut self) -> Result<()> {
        self.repo.stash_apply(0, None)?;
        if self.repo.index()?.has_conflicts() {
            return Err(git2::Error::new(
                git2::ErrorCode::Conflict,
                git2::ErrorClass::Stash,
                "the stashed changes conflict with the working tree",
            ));
        }
        self.repo.stash_drop(0)
    }

    /// How the branch this worktree is checked out on compares with its copy
    /// on `remote`.
    ///
    /// `None` when the worktree is on a detached `HEAD` (there is no branch to
    /// compare), otherwise the same states as [`crate::GitKeeper::sync_status`].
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
    /// let wt = gk.worktree_for_branch("feature")?;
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

        Ok(())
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
    /// A pick that conflicts is an error naming the commit and the conflicting
    /// paths. When a pick fails, the branch, index, and working tree are
    /// restored to their state before the call, discarding the picks already
    /// made, and the original error is returned.
    ///
    /// ```no_run
    /// # use gitkeeper::GitKeeper;
    /// # fn main() -> Result<(), git2::Error> {
    /// let gk = GitKeeper::discover(".")?;
    /// let wt = gk.worktree_for_branch("feature")?;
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
                if index.has_conflicts() {
                    // libgit2's cherrypick leaves the index conflicted and
                    // reports success; write_tree would then refuse with a
                    // boilerplate message naming neither commit nor paths.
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
                    let short = commit.as_object().short_id()?.as_str()?.to_string();
                    let summary = commit.summary()?.unwrap_or_default();
                    return Err(git2::Error::new(
                        git2::ErrorCode::Unmerged,
                        git2::ErrorClass::Index,
                        format!(
                            "cherry-picking {short} ({summary}) conflicts with the current head: {}",
                            paths.join(", ")
                        ),
                    ));
                }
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

        // libgit2's cherrypick leaves CHERRY_PICK_HEAD and MERGE_MSG behind
        // after a successful pick; clear them so the worktree does not look
        // like a cherry-pick is in progress.
        let _ = self.repo.cleanup_state();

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

    /// Remove this worktree: its entry, its working-tree directory, and the
    /// branch it is checked out on, its config section included.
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
        let branch_name = branch.name()?.map(str::to_owned);
        let mut opts = git2::WorktreePruneOptions::new();
        opts.valid(true).working_tree(true);
        self.worktree.prune(Some(&mut opts))?;
        branch.delete()?;
        // `Branch::delete` empties the branch's config section but leaves the
        // section header behind, unlike `git branch -D`.
        if let Some(name) = branch_name {
            remove_config_section_header(&self.repo, &name)?;
        }
        Ok(())
    }
}

/// Remove the `[branch "<branch>"]` section header from the repository's
/// config file.
///
/// [`git2::Branch::delete`] removes the section's keys, but libgit2's config
/// writer keeps the section header line when its last key goes, and libgit2
/// has no API to remove a section header
/// (<https://github.com/libgit2/libgit2/issues/5901>); git's writer drops
/// empty sections, so `git branch -D` leaves nothing behind. Only the header
/// line exactly as git and libgit2 write it is removed — a hand-edited header
/// in another spelling is left alone.
fn remove_config_section_header(repo: &Repository, branch: &str) -> Result<()> {
    let path = repo.commondir().join("config");
    let Ok(contents) = std::fs::read(&path) else {
        // No config file: no section to remove.
        return Ok(());
    };
    let header = config_section_header(branch);
    let mut cleaned = Vec::with_capacity(contents.len());
    for line in contents.split_inclusive(|byte| *byte == b'\n') {
        let mut end = line.len();
        if end > 0 && line[end - 1] == b'\n' {
            end -= 1;
        }
        if &line[..end] != header {
            cleaned.extend_from_slice(line);
        }
    }
    if cleaned != contents {
        std::fs::write(&path, cleaned).map_err(io_err_to_git2)?;
    }
    Ok(())
}

/// The config file line of the `[branch "<branch>"]` section header, as git
/// and libgit2 write it: the subsection quoted, `"` and `\` escaped.
fn config_section_header(branch: &str) -> Vec<u8> {
    let mut header = Vec::with_capacity(branch.len() + 16);
    header.extend_from_slice(b"[branch \"");
    for &byte in branch.as_bytes() {
        if byte == b'"' || byte == b'\\' {
            header.push(b'\\');
        }
        header.push(byte);
    }
    header.extend_from_slice(b"\"]");
    header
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
/// produced by [`crate::GitKeeper::managed_worktrees`].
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

impl<'repo> ManagedWorktrees<'repo> {
    /// Build the iterator over the managed worktrees of `repo`, from its
    /// worktree list `names`; worktrees outside `data_dir` are skipped.
    pub(crate) fn new(
        repo: &'repo Repository,
        data_dir: PathBuf,
        names: git2::string_array::StringArray,
    ) -> Self {
        let len = names.len();
        Self {
            repo,
            data_dir,
            names,
            len,
            pos: 0,
        }
    }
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
mod worktree_tests {
    use crate::worktree::config_section_header;
    use crate::{GitKeeper, Worktree, testutil::TestRepo};

    fn created(repo: &mut TestRepo, name: &str) -> Worktree {
        repo.add_origin("main");
        repo.keeper().create(name, None, None, false).unwrap()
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
    fn name_is_the_encoded_branch_name_for_multi_segment_branches() {
        let mut repo = TestRepo::new("main");
        let wt = created(&mut repo, "feature/foo");

        assert_eq!(wt.name().unwrap().unwrap(), "feature%2Ffoo");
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
    fn remove_deletes_the_config_keys_of_the_removed_branch() {
        let repo = TestRepo::new("main");
        let wt = repo
            .keeper()
            .create("feature", Some("main"), None, false)
            .unwrap();
        let config = git2::Repository::open(repo.path())
            .unwrap()
            .config()
            .unwrap();
        assert!(
            config.get_string("branch.feature.gk-parent").is_ok()
                && config.get_string("branch.feature.gk-base-commit").is_ok(),
            "test setup: both metadata keys are recorded before removal"
        );

        wt.remove(false).unwrap();

        let config = git2::Repository::open(repo.path())
            .unwrap()
            .config()
            .unwrap();
        for key in ["branch.feature.gk-parent", "branch.feature.gk-base-commit"] {
            assert_eq!(
                config.get_string(key).unwrap_err().code(),
                git2::ErrorCode::NotFound,
                "{key} is gone with the branch"
            );
        }
    }

    #[test]
    fn remove_deletes_the_config_section_header_of_the_removed_branch() {
        let repo = TestRepo::new("main");
        let wt = repo
            .keeper()
            .create("feature/a", Some("main"), None, false)
            .unwrap();
        let config_path = repo.path().join(".git/config");
        let before = std::fs::read_to_string(&config_path).unwrap();
        assert!(
            before
                .lines()
                .any(|line| line.trim() == r#"[branch "feature/a"]"#),
            "test setup: the section header is in the config before removal"
        );

        wt.remove(false).unwrap();

        let after = std::fs::read_to_string(&config_path).unwrap();
        let expected: Vec<&str> = before
            .lines()
            .filter(|line| {
                !line.trim().starts_with(r#"[branch "feature/a"]"#)
                    && !line.trim().starts_with("gk-parent")
                    && !line.trim().starts_with("gk-base-commit")
            })
            .collect();
        assert_eq!(
            after.lines().collect::<Vec<_>>(),
            expected,
            "only the branch's config section is removed"
        );
    }

    #[test]
    fn config_section_header_escapes_the_subsection() {
        assert_eq!(
            String::from_utf8(config_section_header("feature/a")).unwrap(),
            r#"[branch "feature/a"]"#
        );
        assert_eq!(
            String::from_utf8(config_section_header(r#"we"ird\path"#)).unwrap(),
            r#"[branch "we\"ird\\path"]"#
        );
    }

    // `Branch::delete` removes the section's keys, but libgit2's config
    // writer keeps the section header line when its last key goes — which is
    // why `Worktree::remove` removes the orphaned header itself.
    #[test]
    fn branch_delete_removes_the_config_keys_but_keeps_the_section_header() {
        let repo = TestRepo::new("main");
        let oid = git2::Oid::from_str(&repo.git_stdout(&["rev-parse", "HEAD"])).unwrap();

        let git_repo = git2::Repository::open(repo.path()).unwrap();
        let commit = git_repo.find_commit(oid).unwrap();
        let mut branch = git_repo.branch("topic", &commit, false).unwrap();
        {
            let mut config = git_repo.config().unwrap();
            config.set_str("branch.topic.gk-parent", "main").unwrap();
            config
                .set_str("branch.topic.gk-base-commit", &oid.to_string())
                .unwrap();
            assert!(
                config.get_string("branch.topic.gk-parent").is_ok()
                    && config.get_string("branch.topic.gk-base-commit").is_ok(),
                "test setup: both keys are set before deletion"
            );
        }

        branch.delete().unwrap();

        let config = git2::Repository::open(repo.path())
            .unwrap()
            .config()
            .unwrap();
        for key in ["branch.topic.gk-parent", "branch.topic.gk-base-commit"] {
            assert_eq!(
                config.get_string(key).unwrap_err().code(),
                git2::ErrorCode::NotFound,
                "{key} is gone with the branch"
            );
        }

        let config_file = std::fs::read_to_string(repo.path().join(".git/config")).unwrap();
        assert!(
            config_file
                .lines()
                .any(|line| line.trim() == r#"[branch "topic"]"#),
            "libgit2 leaves the empty section header behind, got:\n{config_file}"
        );
    }

    #[test]
    fn remove_only_affects_that_worktree() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let a = repo
            .keeper()
            .create("feature/a", None, None, false)
            .unwrap();
        let b = repo
            .keeper()
            .create("feature/b", None, None, false)
            .unwrap();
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
        assert_eq!(names, vec!["feature%2Fb".to_string()]);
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
mod sync_status_tests {
    use crate::testutil::TestRepo;
    use crate::{BranchState, GitKeeper, Worktree};

    fn created(repo: &mut TestRepo) -> Worktree {
        repo.add_origin("main");
        repo.keeper().create("feature", None, None, false).unwrap()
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
mod push_tests {
    use crate::testutil::TestRepo;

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
        let wt = repo.keeper().create("feature", None, None, false).unwrap();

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
    fn push_pushes_to_and_records_the_given_remote() {
        let mut repo = TestRepo::new("main");
        repo.add_remote("origin", "main");
        repo.add_remote("upstream", "main");
        let wt = repo.keeper().create("feature", None, None, false).unwrap();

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

    #[test]
    fn push_force_overwrites_an_ahead_remote_branch() {
        let mut repo = TestRepo::new("main");
        repo.add_origin("main");
        let wt = repo.keeper().create("feature", None, None, false).unwrap();
        let local_feature = repo.git_stdout(&["rev-parse", "refs/heads/feature"]);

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
        let wt = repo.keeper().create("feature", None, None, false).unwrap();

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
        let wt = repo.keeper().create("feature", None, None, false).unwrap();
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
        let wt = repo.keeper().create("feature", None, None, false).unwrap();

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
}

#[cfg(test)]
mod cherry_pick_tests {
    use crate::testutil::TestRepo;

    fn created(repo: &mut TestRepo) -> crate::Worktree {
        repo.add_origin("main");
        repo.keeper().create("feature", None, None, false).unwrap()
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
    fn cherry_pick_leaves_no_cherry_pick_state_behind() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

        repo.write_file("x.txt", "1");
        repo.commit_all("first");
        let first = repo.git_stdout(&["rev-parse", "HEAD"]);

        worktree.cherry_pick([&first]).unwrap();

        let gitdir = repo.git_stdout(&["-C", wt, "rev-parse", "--absolute-git-dir"]);
        for state in ["CHERRY_PICK_HEAD", "MERGE_MSG"] {
            assert!(
                !std::path::Path::new(&gitdir).join(state).exists(),
                "{state} is left in the worktree's gitdir after a successful pick"
            );
        }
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
    fn cherry_pick_works_on_a_dirty_worktree() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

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

    #[test]
    fn cherry_pick_rolls_back_partial_picks_when_a_later_one_conflicts() {
        let mut repo = TestRepo::new("main");
        let worktree = created(&mut repo);
        let wt = worktree.path().to_str().unwrap();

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
        // The conflict must fail the run and say which commit and paths
        // conflicted; the rollback below only makes sense if the run failed.
        let err = worktree.cherry_pick([&a, &b]).unwrap_err();
        assert!(
            err.message().contains("x.txt"),
            "the conflict names the conflicting path: {}",
            err.message()
        );
        assert!(
            err.message().contains("B: conflicts"),
            "the conflict names the commit: {}",
            err.message()
        );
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
}

#[cfg(test)]
mod reset_to_tests {
    use crate::testutil::TestRepo;

    fn created_feature_wt(repo: &mut TestRepo) -> crate::Worktree {
        repo.add_origin("main");
        repo.keeper().create("feature", None, None, false).unwrap()
    }

    #[test]
    fn reset_to_moves_branch_and_worktree_to_reference() {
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
