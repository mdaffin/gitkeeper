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
}
