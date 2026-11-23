//! Port of the `./gk` Nushell script, using defcmd where every `#[command]` function is a
//! subcommand whose signature is the command line.
//!
//! This file declares the top-level command signatures so their command-line shape matches `gk`.
//! In the script the public commands are the `main <name>` defs; since defcmd's root is implied,
//! `main cherry-pick` here becomes `#[command("cherry-pick")]` and is invoked as `gk cherry-pick`.
//! The bodies are `unimplemented!()` until their milestone implements them.
#![warn(missing_docs)]

use defcmd::command;

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The one error this milestone surfaces: a branch that no managed worktree could be found for.
/// Small and growable — later milestones add variants here rather than around the port.
#[derive(Debug)]
#[allow(dead_code)]
enum GitKeeperError {
    /// The requested branch has no matching gk-managed worktree.
    NotFound(String),
}

impl fmt::Display for GitKeeperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitKeeperError::NotFound(msg) => write!(f, "{}", msg),
        }
    }
}

/// The default entry point. Calls `main status`.
#[command]
fn main() {
    status()
}

/// Display all gitkeeper worktrees with which commits are on them
#[command]
fn status() {
    unimplemented!()
}

/// The default branch for the given remote
#[command]
fn default_branch(
    /// The remote the branch belongs to
    remote: String,
) {
    unimplemented!()
}

/// Pick commits from master and apply them on a branch
#[command]
fn cherry_pick(
    /// The branch to cherry-pick onto
    #[flag(-b)]
    branch: Option<String>,
    /// Force branch creation and pushing
    #[flag]
    force: bool,
    /// Base the new branch on this one allowing stacked PRs in gh
    #[flag(-s)]
    stack: Option<String>,
    /// Create the branch and worktree before doing the cherry-pick
    #[flag(-c)]
    create_branch: bool,
    /// Push the branch to the remote
    #[flag(-p)]
    push: bool,
    /// Push the branch and create a github pr
    #[flag]
    pr: bool,
    /// Create the github pr as a draft
    #[flag]
    draft: bool,
    /// Create the github pr directly instead of opening it in the browser
    #[flag]
    no_web: bool,
    /// Create a branch and PR for each commit, each based on the one before, instead of using a single branch
    #[flag]
    stacked_prs: bool,
    /// List of commits to cherry pick. If omitted then an interactive list is given to select the branches.
    #[rest]
    commits: Vec<String>,
) {
    unimplemented!()
}

/// Push a branch that is managed by gitkeeper to the remote
#[command]
fn push(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// Push with --force-with-lease
    #[flag(-f)]
    force: bool,
) {
    unimplemented!()
}

/// Push a branch that is managed by gitkeeper and create a github pr for it
#[command]
fn pr(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// The branch the PR targets, defaults to the branch it is stacked on
    #[flag]
    base: Option<String>,
    /// Push with --force-with-lease
    #[flag(-f)]
    force: bool,
    /// Create the PR as a draft
    #[flag]
    draft: bool,
    /// Create the PR directly instead of opening it in the browser
    #[flag]
    no_web: bool,
) {
    unimplemented!()
}

/// Add a new branch and worktree that is managed by gitkeeper
#[command]
fn create(branch: String) {
    unimplemented!()
}

/// Remove a branch and worktree that is managed by gitkeeper
#[command]
fn remove(
    /// Remove all empty branches and worktrees
    #[flag(-e)]
    empty: bool,
    /// Force deletion of the branches, even if they contain unmerged commits or the worktree is dirty
    #[flag(-f)]
    force: bool,
    /// Specific branches to remove
    #[rest]
    branch: Vec<String>,
) {
    unimplemented!()
}

/// Change the branch a stacked branch is based on, then rebuild it and the branches stacked on it
#[command]
fn reparent(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// The new parent branch, defaults to the default branch
    #[flag]
    onto: Option<String>,
    /// Only change the parent, leave rebuilding the branches to `gk update`
    #[flag]
    no_update: bool,
    /// Push each rebuilt branch to the remote with --force-with-lease
    #[flag(-p)]
    push: bool,
    /// Rebuild branches even if they have commits that are not on main, dropping those commits
    #[flag(-f)]
    force: bool,
) {
    unimplemented!()
}

/// List gk managed branches
#[command]
fn list() {
    for wt in worktree_list() {
        println!("{}", wt.branch);
    }
}

/// Update the main branch, then rebuild every gitkeeper branch by re-cherry-picking its commits from it
#[command]
fn update(
    /// Update main and these branches only, defaults to all branches
    #[rest]
    branch: Vec<String>,
    /// The remote the branch belongs to
    #[flag(-r)]
    #[default("origin")]
    remote: String,
    /// Make a list of commits and let the user modify these before rebasing main
    #[flag(-i)]
    interactive: bool,
    /// Rebuild branches even if they have commits that are not on main, dropping those commits
    #[flag(-f)]
    force: bool,
    /// Push each updated branch to the remote with --force-with-lease
    #[flag(-p)]
    push: bool,
    /// Remove branches that are empty or already merged upstream instead of updating them
    #[flag]
    prune: bool,
) {
    unimplemented!()
}

/// Rebase the main worktree onto an upstream branch
#[command]
fn rebase(
    /// The branch to rebase onto
    #[flag(-b)]
    branch: Option<String>,
    /// The remote the branch belongs to
    #[flag(-r)]
    #[default("origin")]
    remote: String,
    /// Make a list of commits and let the user modify these before rebasing
    #[flag(-i)]
    interactive: bool,
) {
    unimplemented!()
}

/// Run the git command in the worktree associated with the given branch
#[command]
fn run_in(branch: String, #[rest] args: Vec<String>) {
    unimplemented!()
}

/// Run `git <args>` and return the trimmed stdout, or `None` if it exits non-zero or is not run
/// inside a repository. Every primitive below shares this so missing-repo / failure handling stays
/// uniform — a `None` here is a normal, non-panic outcome.
#[allow(dead_code)]
fn git_out(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Where gk keeps its worktrees: `<git-common-dir>/gitkeeper`. Uses the common git dir so it is the
/// same path from inside any worktree, and it must be exact — `worktree_list` filters on it to find
/// its own worktrees.
#[allow(dead_code)]
fn data_dir() -> String {
    let git_common_dir = git_out(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .expect("data_dir: not inside a git repository");
    PathBuf::from(git_common_dir)
        .join("gitkeeper")
        .to_string_lossy()
        .into_owned()
}

// Where the worktree for `branch` lives: `<data_dir>/<branch>`, exactly how gk lays its branches out.
#[allow(dead_code)]
fn branch_worktree_dir(branch: &str) -> PathBuf {
    PathBuf::from(data_dir()).join(branch)
}

// Find the gk-managed worktree for `branch` inside a pre-fetched set (defaulting to a fresh
// `worktree_list`, so several lookups still hit git only once). Returns the first match, or a
// `GitKeeperError::NotFound` that points the user at `gk list` — the same help the reference gives.
#[allow(dead_code)]
fn get_worktree_for(
    branch: &str,
    worktrees: Option<&Vec<Worktree>>,
) -> Result<Worktree, GitKeeperError> {
    let set = worktrees.cloned().unwrap_or_else(worktree_list);
    set.into_iter()
        .find(|wt| wt.branch == branch)
        .ok_or_else(|| {
            GitKeeperError::NotFound(format!(
                "no worktree for branch '{}'; run `gk list` to see managed branches",
                branch
            ))
        })
}

// A single row of `git worktree list --porcelain`: the worktree's path, the short SHA of its HEAD,
// and the branch name gk assigns it (empty for a detached worktree, filled in from its path in
// worktree_list).
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct Worktree {
    worktree: PathBuf,
    commit: String,
    branch: String,
}

// The first 7 characters of a full commit hash, matching `gk`'s `str substring 0..<7`.
fn take_short_hash(full: &str) -> String {
    let len = 7.min(full.len());
    full[..len].to_string()
}

// The pure parser behind worktree_list: turn the porcelain output of
// `git worktree list --porcelain` into Worktrees. No git is run here so it can be unit-tested with a
// hand-built string. A detached worktree (no `branch` line) has an empty branch, left to be filled
// in — from its path within the data dir — by worktree_list.
#[allow(dead_code)]
fn parse_worktree_porcelain(input: &str) -> Vec<Worktree> {
    input
        .split("\n\n")
        .map(|block| block.trim())
        .filter(|block| !block.is_empty())
        .filter_map(|block| {
            let mut worktree: Option<PathBuf> = None;
            let mut commit = String::new();
            let mut branch = String::new();
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("worktree ") {
                    worktree = Some(PathBuf::from(rest));
                } else if let Some(rest) = line.strip_prefix("HEAD ") {
                    commit = take_short_hash(rest);
                } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
                    branch = rest.to_string();
                }
            }
            let worktree = worktree?;
            Some(Worktree {
                worktree,
                commit,
                branch,
            })
        })
        .collect()
}

// The gk-managed worktrees: run `git worktree list --porcelain`, parse it, and keep only the blocks
// whose path is inside data_dir (exactly how `gk` finds its own worktrees). A detached worktree's
// branch is empty after parsing, so it is named after its path relative to data_dir.
#[allow(dead_code)]
fn worktree_list() -> Vec<Worktree> {
    let data_dir = data_dir();
    let data_dir_path = Path::new(&data_dir);
    let raw = git_out(&["worktree", "list", "--porcelain"]).unwrap_or_default();
    filter_and_name(&raw, data_dir_path)
}

// The pure filter+name step behind worktree_list: drop every block whose worktree path is not under
// data_dir, then give each detached worktree its synthetic branch (its path relative to data_dir).
// Kept separate from worktree_list so it can be unit-tested with a hand-built porcelain string.
#[allow(dead_code)]
fn filter_and_name(porcelain: &str, data_dir: &Path) -> Vec<Worktree> {
    parse_worktree_porcelain(porcelain)
        .into_iter()
        .filter(|wt| wt.worktree.starts_with(data_dir))
        .map(|wt| {
            let branch = if wt.branch.is_empty() {
                wt.worktree
                    .strip_prefix(data_dir)
                    .map(|rel| rel.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                wt.branch
            };
            Worktree { branch, ..wt }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The pure parser records the branch a block declares and the short HEAD hash; a detached block
    // (no `branch` line) is left with an empty branch for worktree_list to fill in.
    #[test]
    fn parses_managed_and_detached_blocks() {
        let porcelain = "\
worktree /tmp/gktest/gitkeeper/feature
HEAD abc1234567890
branch refs/heads/feature

worktree /tmp/gktest/gitkeeper/detached1
HEAD fedcba0987654
";
        let parsed = parse_worktree_porcelain(porcelain);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].branch, "feature");
        assert_eq!(parsed[0].commit, "abc1234");
        assert!(parsed[1].branch.is_empty());
    }

    // A non-gk worktree (outside data_dir) is dropped; the managed branch keeps its name; the
    // detached block is given its synthetic branch — the path relative to data_dir.
    #[test]
    fn filter_and_name_keeps_managed_fills_detached_drops_foreign() {
        let data_dir = "/tmp/gktest/gitkeeper";
        let porcelain = "\
worktree /tmp/gktest/gitkeeper/feature
HEAD abc1234567890
branch refs/heads/feature

worktree /tmp/gktest/gitkeeper/detached1
HEAD fedcba0987654

worktree /tmp/other/foo
HEAD 1111111111111
branch refs/heads/ignored
";
        let result = filter_and_name(porcelain, Path::new(data_dir));
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].branch, "feature");
        assert_eq!(result[1].branch, "detached1");
    }

    // branch_worktree_dir is just data_dir joined with the branch name.
    #[test]
    fn branch_worktree_dir_is_data_dir_joined_with_branch() {
        assert_eq!(
            branch_worktree_dir("feature"),
            PathBuf::from(data_dir()).join("feature")
        );
    }

    // get_worktree_for finds a managed branch and errors on one outside the set (defaulting to a
    // live worktree_list).
    #[test]
    fn get_worktree_for_finds_and_errors() {
        let built = vec![
            Worktree {
                worktree: PathBuf::from("/tmp/x/gitkeeper/feature"),
                commit: "abc1234".to_string(),
                branch: "feature".to_string(),
            },
            Worktree {
                worktree: PathBuf::from("/tmp/x/gitkeeper/detached1"),
                commit: "fedcba0".to_string(),
                branch: "detached1".to_string(),
            },
        ];
        let found = get_worktree_for("feature", Some(&built)).unwrap();
        assert_eq!(found.commit, "abc1234");
        assert!(matches!(
            get_worktree_for("ghost", Some(&built)),
            Err(GitKeeperError::NotFound(_))
        ));
    }
}
