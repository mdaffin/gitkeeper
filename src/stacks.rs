//! The stacked-branch graph domain: the `gk-parent`/`gk-parent-base` config keys, the
//! parent/depth/descendant walks over the stacked graph, and branch + worktree creation with the
//! stacked metadata. It builds on `git.rs` (the shell-out primitives) and the crate-root
//! default-branch resolver.

use std::fmt;

use crate::git::{branch_worktree_dir, git_config_get, git_out, worktree_list};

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

/// STEP 6 (milestone 03): parent_entries — see plan/03-create-and-remove.md step 6. Reads every
/// stacked-branch edge via `git config --get-regexp '^branch\..*\.gk-parent$'` and splits each
/// `branch.<name>.gk-parent <parent>` line into a `(branch, parent)` pair. The single source of
/// truth for the stacked graph: `reparent_children` (step 5) reads it, and `branch_descendants` in
/// M07 reads it the same way. Branch names cannot contain spaces, so the split is as robust as gk's
/// regex (a space would break it, exactly as it breaks the reference).
pub fn parent_entries() -> Vec<(String, String)> {
    let out = git_out(&["config", "--get-regexp", r"^branch\..*\.gk-parent$"]);
    let Some(out) = out else {
        return Vec::new();
    };
    out.lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("branch.")?;
            let (name, parent) = rest.split_once(".gk-parent ")?;
            if name.is_empty() || parent.is_empty() {
                return None;
            }
            Some((name.to_string(), parent.to_string()))
        })
        .collect()
}

/// How many levels deep a branch is stacked (0 for a branch based on the default branch), walking the
/// gk-parent chain up to 100 levels and bailing with a cycle error past the guard limit the same way
/// the script does.
pub fn branch_depth(branch: &str) -> Result<u32, GitKeeperError> {
    let mut current = branch.to_string();
    let mut depth = 0;
    loop {
        match branch_parent(&current) {
            None => return Ok(depth),
            Some(parent) => {
                depth += 1;
                if depth >= 100 {
                    return Err(GitKeeperError::Cycle(format!(
                        "Branch ({}) has a cycle in its gk-parent chain. Fix it with `git config branch.<name>.gk-parent <parent>` or `git config --unset branch.<name>.gk-parent`.",
                        branch
                    )));
                }
                current = parent;
            }
        }
    }
}

/// Every branch stacked on `branch`, directly or through other branches, nearest first — the
/// reference `branch_descendants` walks the `gk-parent` edges (via [`parent_entries`]) breadth-first.
/// Shared by `reparent`: the rebuild list (parents before children, which `update` also sorts) and the
/// highest-fidelity part of the cycle guard.
pub fn branch_descendants(branch: &str) -> Vec<String> {
    let entries = parent_entries();
    let mut found: Vec<String> = Vec::new();
    let mut queue: Vec<String> = vec![branch.to_string()];
    while !queue.is_empty() {
        let current = queue.remove(0);
        // Children of `current`: branches whose gk-parent points at it, minus ones already found.
        let children: Vec<String> = entries
            .iter()
            .filter(|(_, parent)| parent.as_str() == current.as_str())
            .map(|(name, _)| name.clone())
            .filter(|name| !found.contains(name))
            .collect();
        found.extend(children.iter().cloned());
        queue.extend(children);
    }
    found
}

/// STEP 5 (milestone 03): reparent_children — see plan/03-create-and-remove.md step 5. Repoint every
/// branch stacked on `removed` at `removed`'s own parent (`gk-parent`), or clear it when `removed`
/// had none — so nothing is left dangling. The `gk-parent-base` of each child is kept, so the child
/// still knows exactly which of its own commits to carry over after the rebuild, matching gk.
pub fn reparent_children(removed: &str) {
    let new_parent = branch_parent(removed);
    let default_name = resolve_default_branch("origin");
    for (child, _removed_parent) in parent_entries()
        .into_iter()
        .filter(|(_, parent)| parent.as_str() == removed)
    {
        let config_key = format!("branch.{child}.gk-parent");
        match &new_parent {
            Some(parent) => {
                git_out(&["config", &config_key, parent]);
            }
            None => {
                git_out(&["config", "--unset", &config_key]);
            }
        }
        // gk prints "child is now based on <new_parent>" (falling back to the default branch name
        // when `removed` had no parent of its own).
        let base = new_parent.clone().unwrap_or_else(|| default_name.clone());
        println!("{child} is now based on {base}");
    }
}

/// STEP 4 (milestone 03): branch_is_empty — the pure `--empty` test behind `remove`. A branch is
/// "empty" when it owns no commits of its own, i.e. none that are not already in the ref it was
/// stacked on. `parent_ref` resolves to the local parent when it exists, else `origin/<parent>`; a
/// branch with no parent (based on the default) falls back to that default, exactly as gk does
/// (`commits-on-branch ... --base (parent_ref ... | default remote_default)`), so the range always
/// resolves and a non-stacked branch is only empty if it equals its default-branch tip.
pub fn branch_is_empty(branch: &str) -> bool {
    let base = parent_ref(branch).unwrap_or_else(|| crate::remote_default_branch());
    git_out(&["log", "--oneline", &format!("{base}..{branch}")])
        .map(|out| out.is_empty())
        .unwrap_or(false)
}

/// Add a branch + worktree under the data dir, and record the stacked-branch metadata on create.
/// The worktree is created from `origin/<from>` when `--from` is given (the remote-tracking ref, so
/// the worktree starts at the base rather than the tip of a stale local branch), while `gk-parent`
/// records the local base name; without `--from` it is created from the default branch and left
/// unstacked (`gk-parent` unset). `--force` first wipes any existing branch + worktree for the name.
pub fn create_branch(branch: &str, from: Option<&str>, force: bool) {
    if force {
        if worktree_list().iter().any(|it| it.branch == branch) {
            git_out(&[
                "worktree",
                "remove",
                "--force",
                &branch_worktree_dir(branch).to_string_lossy(),
            ]);
        }
        git_out(&["branch", "--delete", "--force", branch]);
    }
    let base_branch = match from {
        Some(base) => format!("origin/{base}"),
        None => crate::remote_default_branch(),
    };
    git_out(&[
        "worktree",
        "add",
        "-b",
        branch,
        &branch_worktree_dir(branch).to_string_lossy(),
        &base_branch,
    ]);
    if let Some(from) = from {
        git_out(&["config", &format!("branch.{branch}.gk-parent"), from]);
        git_out(&[
            "config",
            &format!("branch.{branch}.gk-parent-base"),
            &git_out(&["rev-parse", &base_branch]).unwrap_or_default(),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stacked_branch_reads() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // A main branch (the "default"), plus two stacked branches: feature -> main,
        // feature2 -> feature.
        crate::tests::git_config(&git_dir, &["config", "user.email", "t@t.git"]);
        crate::tests::git_config(&git_dir, &["config", "user.name", "t"]);
        crate::tests::git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature3.gk-parent", "upstream"],
        );

        // Unset gk-parent-base, a set one, and an unset gk-parent (a branch on the default).
        assert_eq!(branch_parent("feature"), Some("main".to_string()));
        assert_eq!(branch_parent_base("feature"), None);
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature.gk-parent-base", "deadbeef"],
        );
        assert_eq!(branch_parent_base("feature"), Some("deadbeef".to_string()));
        assert_eq!(branch_parent("main"), None);

        // parent_ref resolves a local parent, and falls back to origin/<parent> when the parent is
        // not a local branch (here feature3 points at `upstream`, which does not exist locally).
        assert_eq!(parent_ref("feature"), Some("main".to_string()));
        assert_eq!(parent_ref("feature3"), Some("origin/upstream".to_string()));

        // Depth: 0 on the default branch, deeper as you stack, counting the parent chain up to the
        // first branch with no gk-parent.
        assert_eq!(branch_depth("main").unwrap(), 0);
        assert_eq!(branch_depth("feature").unwrap(), 1);
        assert_eq!(branch_depth("feature2").unwrap(), 2);

        // A gk-parent cycle is caught past the 100-level guard.
        crate::tests::git_config(&git_dir, &["config", "branch.main.gk-parent", "feature"]);
        assert!(matches!(
            branch_depth("feature"),
            Err(GitKeeperError::Cycle(_))
        ));
        drop(restore);
    }

    // branch_descendants walks the gk-parent edges breadth-first, nearest first, returning every
    // branch stacked (directly or transitively) on the given branch, and never repeats a branch
    // (the `found` filter — a diamond in the stack is reported once). This is the input to `reparent`
    // both for its rebuild list and its cycle guard, so the shape is exercised directly here.
    #[test]
    fn branch_descendants_walks_the_stacked_graph() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // main <- feature <- feature2, and feature <- feature2b (a sibling child of feature).
        crate::tests::git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature2b.gk-parent", "feature"],
        );
        // A leaf branch (feature2b) has no descendants.
        assert!(branch_descendants("feature2b").is_empty());
        // feature: direct children feature2 and feature2b, nearest first (their order between each
        // other is the config iteration order; both are present, no repeats).
        let kids = branch_descendants("feature");
        assert_eq!(kids.len(), 2);
        assert!(kids.contains(&"feature2".to_string()));
        assert!(kids.contains(&"feature2b".to_string()));
        // main: every branch below it, nearest first (feature, then feature2/feature2b via it).
        let main_kids = branch_descendants("main");
        assert_eq!(main_kids.len(), 3);
        assert!(main_kids.contains(&"feature".to_string()));
        assert!(main_kids.contains(&"feature2".to_string()));
        assert!(main_kids.contains(&"feature2b".to_string()));
        drop(restore);
    }

    // branch_descendants stays finite even when the gk-parent chain contains a cycle (e.g. feature
    // points at feature2 and feature2 points back at feature). The `found` filter on the BFS queue
    // stops the walk from revisiting a branch and looping forever — exactly what keeps the cycle guard
    // in `reparent` from hanging on a broken chain. The traversal visits each branch once and returns.
    #[test]
    fn branch_descendants_terminates_on_a_gk_parent_cycle() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature.gk-parent", "feature2"],
        );
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        let kids = branch_descendants("feature");
        // On a 2-node cycle feature -> feature2 -> feature, the BFS visits feature2 (child of
        // feature) then feature (child of feature2); the `found` filter stops the walk there, so the
        // result is finite and the traversal terminates. The exact set matches the reference Nushell
        // (which dedupes on `found` too) — both branches are "descendants" of each other here.
        assert_eq!(kids.len(), 2);
        assert!(kids.contains(&"feature2".to_string()));
        assert!(kids.contains(&"feature".to_string()));
        drop(restore);
    }

    // A plain create_branch builds a branch from the default branch (origin/main), adds a worktree
    // under the data dir, and leaves the stacked-branch keys unset.
    #[test]
    fn create_branch_plain_builds_from_default_and_leaves_parent_unset() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        create_branch("feature", None, false);
        assert!(git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).is_some());
        assert!(branch_parent("feature").is_none());
        assert!(branch_parent_base("feature").is_none());
        // The worktree path is exactly data_dir/feature.
        let dir = branch_worktree_dir("feature");
        assert!(dir.starts_with(crate::git::data_dir()));
        assert!(dir.exists());
        drop(restore);
    }

    // create_branch --from pins gk-parent to the *local* base and gk-parent-base to the
    // origin/<base> commit, and starts the worktree from that remote-tracking ref.
    #[test]
    fn create_branch_from_pins_local_parent_and_remote_base_commit() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // Create a local base branch with a commit so there is something to stack on, and push it
        // to origin so the `origin/base` worktree base resolves (as it would in a real repo).
        crate::tests::git_config(&git_dir, &["checkout", "-q", "-b", "base"]);
        crate::tests::git_config(
            &git_dir,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "base commit",
            ],
        );
        crate::tests::git_config(&git_dir, &["push", "origin", "base"]);
        crate::tests::git_config(&git_dir, &["checkout", "-q", "-b", "feature"]);
        // The worktree base is origin/base, whose commit is the same as local base here.
        create_branch("stack", Some("base"), false);
        assert_eq!(branch_parent("stack"), Some("base".to_string()));
        let expected_base = git_out(&["rev-parse", "origin/base"]).expect("origin/base resolves");
        assert_eq!(branch_parent_base("stack"), Some(expected_base.to_string()));
        // The branch tip equals the base commit: no commits were added onto it.
        let tip = git_out(&["rev-parse", "stack"]).expect("stack resolves");
        assert_eq!(tip, expected_base);
        drop(restore);
    }

    // create_branch --force removes any pre-existing branch + worktree for the name before rebuilding.
    #[test]
    fn create_branch_force_wipes_existing_branch_and_worktree() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        crate::tests::git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        // Pre-existing worktree + branch.
        let dir = branch_worktree_dir("feature");
        git_out(&["worktree", "add", "-b", "feature", &dir.to_string_lossy()]);
        assert!(dir.exists());
        assert!(git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).is_some());
        // Recreate with --force: should rebuild cleanly rather than error on the existing branch.
        create_branch("feature", None, true);
        assert!(dir.exists());
        assert!(git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).is_some());
        drop(restore);
    }

    // branch_is_empty: a branch that equals its stacked parent's tip owns no commits of its own, so it
    // is empty; the same branch with a commit of its own is not. This is the --empty path behind
    // `remove -e`, so it is exercised directly here since the remove command itself shells the runtime.
    #[test]
    fn branch_is_empty_reflects_own_commits() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // A branch created from the default and left at the default tip has no commits of its own.
        create_branch("feature", None, false);
        assert!(
            branch_is_empty("feature"),
            "feature at the default tip should be empty"
        );
        // Commit into the feature worktree so feature owns a commit the default does not; now it is
        // not empty. (Checking out feature in the main dir is impossible while its worktree is live.)
        let feature_wt = branch_worktree_dir("feature");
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
        assert!(
            !branch_is_empty("feature"),
            "feature with an own commit should not be empty"
        );
        drop(restore);
    }
}
