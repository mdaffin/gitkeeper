//! Discover git repositories and enumerate the gitkeeper worktrees they manage.

use git2::Repository;
use std::path::{Path, PathBuf};
type Result<T> = std::result::Result<T, git2::Error>;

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

    /// Create a new branch/worktree managed by gitkeeper.
    pub fn create_branch(&self, name: &str, from: Option<&str>, force: bool) -> Result<()> {
        if force {
            unimplemented!();
        }
        let path = self.data_dir().join(name);

        let from = from
            .map(|from| self.inner.find_reference(from))
            .transpose()?;
        let mut options = git2::WorktreeAddOptions::new();
        options.reference(from.as_ref());
        self.inner.worktree(name, &path, Some(&options))?;
        Ok(())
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
}

/// [`Iterator`] over the gitkeeper-managed worktrees of a repository,
/// produced by [`GitKeeper::managed_worktrees`].
///
/// Yields one `git2::Worktree` per item (wrapped in `Result`); worktrees
/// outside the data dir are skipped.
pub struct ManagedWorktrees<'repo> {
    repo: &'repo Repository,
    data_dir: PathBuf,
    names: git2::string_array::StringArray,
    len: usize,
    pos: usize,
}

impl Iterator for ManagedWorktrees<'_> {
    type Item = Result<git2::Worktree>;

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
                err => return Some(err),
            };
            if worktree.path().starts_with(&self.data_dir) {
                return Some(Ok(worktree));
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
    use crate::GitKeeper;
    use crate::testutil::{Branch, TestRepo};
    use quickcheck_macros::quickcheck;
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
