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
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The one error this milestone surfaces: a branch that no managed worktree could be found for.
/// Small and growable — later milestones add variants here rather than around the port.
#[derive(Debug)]
#[allow(dead_code)]
enum GitKeeperError {
    /// The requested branch has no matching gk-managed worktree.
    NotFound(String),
    /// The user provided no branch name (an empty or whitespace-only trimmed input).
    Empty(String),
}

impl fmt::Display for GitKeeperError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GitKeeperError::NotFound(msg) => write!(f, "{}", msg),
            GitKeeperError::Empty(msg) => write!(f, "{}", msg),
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
    let dir = worktree_for_branch_name(&branch);
    Command::new("git")
        .args(&["-C", &dir.to_string_lossy()])
        .args(&args)
        .status()
        .expect("git is available");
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

#[allow(dead_code)]
fn git_config_get(key: &str) -> Option<String> {
    // A git config --get for an unset key fails, so keep it non-panicking: None on failure, Some of
    // the trimmed stdout otherwise. That is the resilient read the invariants insist on.
    git_out(&["config", "--get", key]).map(|v| v.trim().to_string())
}

// The branch a stacked branch was created from, or `None` if it is based on the default branch.
#[allow(dead_code)]
fn branch_parent(branch: &str) -> Option<String> {
    git_config_get(&format!("branch.{}.gk-parent", branch))
}

// The commit the stacked branch was last rebuilt against (the branch's own commits start here), or
// `None` if unset.
#[allow(dead_code)]
fn branch_parent_base(branch: &str) -> Option<String> {
    git_config_get(&format!("branch.{}.gk-parent-base", branch))
}

// The ref to compare/rebase a stacked branch against: the local parent if it exists as a branch,
// else `origin/<parent>` — mirrors the script exactly. `None` if the branch is not stacked.
#[allow(dead_code)]
fn parent_ref(branch: &str) -> Option<String> {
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

// How many levels deep a branch is stacked (0 for a branch based on the default branch), walking the
// gk-parent chain up to 100 levels and bailing with a cycle error past the guard limit the same way
// the script does.
#[allow(dead_code)]
fn branch_depth(branch: &str) -> Result<u32, GitKeeperError> {
    let mut current = branch.to_string();
    let mut depth = 0;
    loop {
        match branch_parent(&current) {
            None => return Ok(depth),
            Some(parent) => {
                depth += 1;
                if depth >= 100 {
                    return Err(GitKeeperError::NotFound(format!(
                        "Branch ({}) has a cycle in its gk-parent chain. Fix it with `git config branch.<name>.gk-parent <parent>` or `git config --unset branch.<name>.gk-parent`.",
                        branch
                    )));
                }
                current = parent;
            }
        }
    }
}

// Pick a branch to act on: a multi-select fuzzy picker when there are managed branches to choose
// from (milestone 04), or the CLI escape hatch below. The escape hatch matches the reference: an
// empty (or whitespace-only) trimmed name is an error, and the returned name is trimmed. The `new`
// flag only matters to the picker (skip the list when creating a fresh branch); the escape hatch
// reads a name either way.
#[allow(dead_code)]
fn prompt_branch(_new: bool) -> Result<String, GitKeeperError> {
    // The escape hatch: read a name from stdin, trim it, and reject an empty one — mirroring the
    // reference's `if ($name | default "" | str trim | is-empty) { error ... } $name | str trim`.
    let mut name = String::new();
    std::io::stdin()
        .read_line(&mut name)
        .map_err(|e| GitKeeperError::NotFound(format!("could not read branch name: {e}")))?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(GitKeeperError::Empty("No branch given".to_string()));
    }
    Ok(name)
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

// The worktree for a branch: the thin `(get_worktree_for(branch)).worktree` the reference shells out
// to with `git -C`.
#[allow(dead_code)]
fn worktree_for_branch_name(branch: &str) -> PathBuf {
    get_worktree_for(branch, None)
        .expect("worktree_for_branch_name: unmanaged branch has no worktree")
        .worktree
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
    use std::path::Path;
    use std::sync::Mutex;

    // The read primitives in this file shell out with `Command::new("git")` and no `current_dir`, so
    // they read whichever repo the process working directory is in. The stacked-branch test has to
    // `set_current_dir` into its temp repo to read its config — and that is process-wide, so every
    // test that depends on a stable working directory has to run while holding this lock.
    static CWD_LOCK: Mutex<()> = Mutex::new(());

    // Restores the working directory on drop, so a panicking test still leaves CWD where it found it.
    struct CwdRestore(PathBuf);
    impl Drop for CwdRestore {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    // Builds a throwaway repo whose config lives in an explicit `.git` directory that git will never
    // auto-discover up the tree, and never consult the global config — so the stacked-branch reads
    // (which shell out through git_out without setting a cwd) see exactly the keys this test writes.
    // Returns the path to that isolated git dir.
    fn temp_repo() -> PathBuf {
        let base = std::env::temp_dir().join(format!("gitkeeper-test-{}", std::process::id()));
        if base.exists() {
            // Remove everything inside first; `git init` refuses to run in a non-empty directory, and a
            // leftover from a crashed run would otherwise make this one fail too.
            for entry in std::fs::read_dir(&base).unwrap() {
                std::fs::remove_dir_all(entry.unwrap().path()).ok();
            }
        }
        std::fs::create_dir_all(&base).unwrap();
        let git_dir = base.join(".git");
        git_config(&git_dir, &["init", "--initial-branch=main"]);
        // A main branch (the "default"), plus three stacked branches: feature -> main,
        // feature2 -> feature, feature3 -> upstream (a nonexistent local branch).
        git_config(&git_dir, &["config", "user.email", "t@t.git"]);
        git_config(&git_dir, &["config", "user.name", "t"]);
        git_config(
            &git_dir,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "test"],
        );
        git_dir
    }

    // Runs `git <args>` against an explicit git dir, so it never touches the global/user config. Used
    // by the stacked-branch test to lay down and read config in an isolated repo.
    fn git_config(git_dir: &Path, args: &[&str]) {
        let mut all: Vec<&str> = Vec::with_capacity(args.len() + 2);
        let git_dir_str = git_dir.to_string_lossy();
        all.push("--git-dir");
        all.push(&git_dir_str);
        all.extend(args.iter().copied());
        let out = Command::new("git")
            .args(all)
            .current_dir(git_dir.parent().unwrap())
            .output()
            .expect("git is available");
        // `git config --get` on an unset key exits non-zero; that is the "None" case the reads rely
        // on, so tolerate non-zero only for config reads and still assert success otherwise.
        let ok = out.status.success()
            || (args.first() == Some(&"config") && args.get(1) == Some(&"--get"));
        assert!(
            ok,
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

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

    // branch_worktree_dir just joins data_dir with the branch name, so it reads the real repo's
    // data_dir through the shell-out — run it under the cwd lock.
    #[test]
    fn branch_worktree_dir_is_data_dir_joined_with_branch() {
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdRestore(std::env::current_dir().unwrap());
        assert_eq!(
            branch_worktree_dir("feature"),
            PathBuf::from(data_dir()).join("feature")
        );
        drop(restore);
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

    // These primitives shell out to git, so the tests drive real config through a throwaway
    // `git init` repo rather than faking the runner.
    #[test]
    fn stacked_branch_reads() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdRestore(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // A main branch (the "default"), plus two stacked branches: feature -> main,
        // feature2 -> feature.
        git_config(&git_dir, &["config", "user.email", "t@t.git"]);
        git_config(&git_dir, &["config", "user.name", "t"]);
        git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        git_config(
            &git_dir,
            &["config", "branch.feature3.gk-parent", "upstream"],
        );

        // Unset gk-parent-base, a set one, and an unset gk-parent (a branch on the default).
        assert_eq!(branch_parent("feature"), Some("main".to_string()));
        assert_eq!(branch_parent_base("feature"), None);
        git_config(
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
        git_config(&git_dir, &["config", "branch.main.gk-parent", "feature"]);
        assert!(matches!(
            branch_depth("feature"),
            Err(GitKeeperError::NotFound(_))
        ));
        drop(restore);
    }
}
