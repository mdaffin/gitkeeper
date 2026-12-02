//! Port of the `./gk` Nushell script, using defcmd where every `#[command]` function is a
//! subcommand whose signature is the command line.
//!
//! This file declares the top-level command signatures so their command-line shape matches `gk`.
//! In the script the public commands are the `main <name>` defs; since defcmd's root is implied,
//! `main cherry-pick` here becomes `#[command("cherry-pick")]` and is invoked as `gk cherry-pick`.
//! The bodies are `unimplemented!()` until their milestone implements them.
#![warn(missing_docs)]

use defcmd::command;
use dialoguer::{Input, MultiSelect, Select};
use gitkeeper::{BranchState, GitKeeper};

/// The default entry point. Calls `main status`.
#[command]
fn main(
    /// The remote whose default branch is used as the base, defaults to the
    /// repo's default remote
    #[flag(-r)]
    remote: Option<String>,
) -> Result<(), git2::Error> {
    status(remote)
}

/// Display all gitkeeper worktrees with which commits are on them
#[command]
fn status(
    /// The remote whose default branch is used as the base, defaults to the
    /// repo's default remote
    #[flag(-r)]
    remote: Option<String>,
) -> Result<(), git2::Error> {
    fn print_commits(repo: &GitKeeper, from: &str, to: &str) -> Result<(), git2::Error> {
        for commit in repo.commits_in_range(from, to)? {
            let commit = commit?;
            println!(
                "{}: {}",
                commit.as_object().short_id()?.as_str()?,
                commit.summary()?.unwrap_or_default()
            );
        }
        Ok(())
    }

    let repo = GitKeeper::discover(".")?;
    // The remote for the main section: what was given, or the repo's default.
    let main_remote = match &remote {
        Some(remote) => remote.clone(),
        None => repo.default_remote()?,
    };
    let remote_head = format!("refs/remotes/{main_remote}/HEAD");

    // The main branch is not meant to be pushed, so its push state is not
    // reported.
    let notes = branch_notes(repo.is_dirty()?, repo.sync_status(&main_remote)?, false);
    println!("==== {}{} ====", repo.current_branch()?, notes);
    print_commits(&repo, &remote_head, "HEAD")?;

    // TODO fetch PR status and other branch details

    for worktree in repo.managed_worktrees()? {
        let worktree = worktree?;
        let worktree_name = worktree.name()?.unwrap_or_default();
        let worktree_remote = match &remote {
            Some(remote) => remote.clone(),
            // Without an explicit remote, compare against the worktree's own
            // branch remote, the same remote `gk push` would push to.
            None => worktree.default_remote()?,
        };
        let notes = branch_notes(
            worktree.is_dirty()?,
            worktree.sync_status(&worktree_remote)?,
            true,
        );
        println!("\n==== {worktree_name}{notes} ====");
        print_commits(
            &repo,
            &remote_head,
            &format!("worktrees/{worktree_name}/HEAD"),
        )?;
    }

    Ok(())
}

/// The short status notes for a branch header, like `gk` prints: uncommitted
/// changes and how the branch sits against its remote copy.
///
/// Empty when there is nothing to report, otherwise the notes joined with
/// `", "` in brackets, e.g. ` [dirty, pushed]`.
///
/// `report_push_state` controls whether the pushed / not-pushed states are
/// noted: worktrees are the branches meant to be pushed, so the state is
/// useful there, while the main branch is not meant to be pushed and the
/// state is just noise. Ahead/behind counts are always reported, but a zero
/// side is omitted: ` [ahead 1]` rather than ` [ahead 1, behind 0]`.
fn branch_notes(dirty: bool, sync: Option<BranchState>, report_push_state: bool) -> String {
    let mut notes = Vec::new();
    if dirty {
        notes.push("dirty".to_string());
    }
    let sync_note = match sync {
        // A detached `HEAD` has no branch to compare, so there is nothing to
        // say.
        None => None,
        Some(BranchState::NotPushed) if report_push_state => Some("not pushed".to_string()),
        Some(BranchState::AheadBehind { ahead, behind })
            if report_push_state && ahead == 0 && behind == 0 =>
        {
            Some("pushed".to_string())
        }
        Some(BranchState::AheadBehind { ahead, behind }) if ahead > 0 || behind > 0 => {
            let mut parts = Vec::new();
            if ahead > 0 {
                parts.push(format!("ahead {ahead}"));
            }
            if behind > 0 {
                parts.push(format!("behind {behind}"));
            }
            Some(parts.join(", "))
        }
        // The main branch is not meant to be pushed, so its pushed and
        // not-pushed states are not reported.
        _ => None,
    };
    if let Some(note) = sync_note {
        notes.push(note);
    }
    if notes.is_empty() {
        String::new()
    } else {
        format!(" [{}]", notes.join(", "))
    }
}

#[allow(unused)]
/// Pick commits from master and apply them on a branch
#[command]
fn cherry_pick(
    /// The branch to cherry-pick onto
    #[flag(-b)]
    branch: Option<String>,
    /// Force branch creation and pushing
    #[flag(-f)]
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;

    // Resolve the target branch. Without `-b`: create a new one (typed name)
    // when `--create-branch` is set, otherwise pick an existing managed branch.
    let branch = match branch {
        Some(branch) => branch,
        None => {
            let prompt = if create_branch {
                prompt_new_branch_name()?
            } else {
                prompt_branch(&repo)?
            };
            match prompt {
                Some(branch) => branch,
                None => return Ok(()),
            }
        }
    };

    // Acquire the worktree: create the branch + worktree (base = `--stack`, else
    // the default branch) when `--create-branch` is set, otherwise use the
    // existing managed worktree. `--force` only applies to the create path; on
    // its own it is a no-op (its push `--force-with-lease` role is unimplemented).
    let worktree = if create_branch {
        repo.create(&branch, stack.as_deref(), force)?
    } else {
        let worktree_name = branch.replace('/', "-");
        repo.managed_worktree(&worktree_name)?
    };

    // When no commits are given, list the commits on the current branch that are
    // ahead of the default remote's default branch and let the user choose which
    // to pick.
    let commits = if commits.is_empty() {
        let default_branch = format!("refs/remotes/{}/HEAD", repo.default_remote()?);
        let commits: Vec<git2::Commit> = repo
            .commits_in_range(&default_branch, "HEAD")?
            .collect::<Result<Vec<_>, _>>()?;
        if commits.is_empty() {
            println!("No commits to select. They might already be on the branch '{branch}'.");
            return Ok(());
        }

        let items = commits
            .iter()
            .map(|commit| {
                let short = commit.as_object().short_id()?.as_str()?.to_string();
                let summary = commit.summary()?.unwrap_or_default();
                Ok(format!("{short} {summary}"))
            })
            .collect::<Result<Vec<String>, git2::Error>>()?;

        let selected = MultiSelect::new()
            .items(items)
            .with_prompt("Select the commits to cherry-pick")
            .interact_opt()
            .map_err(err_to_git2)?;
        let selected = match selected {
            Some(selected) if !selected.is_empty() => selected,
            _ => {
                // The user cancelled (Esc/q) or selected nothing.
                println!("No commits selected.");
                return Ok(());
            }
        };

        // The list is newest-first, so apply the selection in chronological
        // (oldest-first) order.
        let ids = commits
            .iter()
            .map(|commit| commit.id().to_string())
            .collect::<Vec<_>>();
        reorder_selected(&ids, &selected)
    } else {
        commits
    };

    worktree.cherry_pick(&commits)?;
    Ok(())
}

/// Push a branch that is managed by gitkeeper to the remote
#[command]
fn push(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// Force the push, overwriting the remote branch even if it has moved
    #[flag(-f)]
    force: bool,
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;

    // Without `-b`, ask which managed branch to push.
    let branch = match branch {
        Some(branch) => branch,
        None => match prompt_branch(&repo)? {
            Some(branch) => branch,
            None => return Ok(()),
        },
    };
    let worktree_name = branch.replace('/', "-");
    let worktree = repo.managed_worktree(&worktree_name)?;
    let remote = worktree.default_remote()?;
    worktree.push(&remote, force)?;
    Ok(())
}

#[allow(unused)]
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
    Ok(())
}

/// Add a new branch and worktree that is managed by gitkeeper
#[command]
fn create(
    /// The name of the branch to create
    branch: String,
    /// The branch to base the new one ontop of
    #[flag]
    from: Option<String>,
    /// Force recreation of the branch/worktree if they already exist
    #[flag(-f)]
    force: bool,
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    repo.create(&branch, from.as_deref(), force)?;
    Ok(())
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    if empty {
        unimplemented!();
    }
    let mut failed: Vec<String> = Vec::new();
    for name in &branch {
        let worktree_name = name.replace('/', "-");
        let result = repo
            .managed_worktree(&worktree_name)
            .and_then(|worktree| worktree.remove(force));
        // TODO needs support for reparenting the child branches
        if let Err(err) = result {
            let detail = if err.code() == git2::ErrorCode::NotFound {
                "no such managed worktree or branch".to_string()
            } else {
                err.to_string()
            };
            failed.push(format!("could not remove {name}: {detail}"));
        }
    }
    if !failed.is_empty() {
        for line in &failed {
            eprintln!("{line}");
        }
        return Err(git2::Error::new(
            git2::ErrorCode::GenericError,
            git2::ErrorClass::Worktree,
            format!(
                "{} of {} worktree(s) failed to remove",
                failed.len(),
                branch.len()
            ),
        ));
    }
    Ok(())
}

#[allow(unused)]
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
    Ok(())
}

/// Update the current branch of the main worktree from the remote by rebasing
/// its commits on top of it — the equivalent of `git pull --rebase --autostash`.
///
/// This milestone only supports the bare form (no branch arguments, no flags);
/// the flags and branch selection belong to a later milestone.
#[command]
fn update(
    /// Update main and these branches only, defaults to all branches
    #[rest]
    branch: Vec<String>,
    /// The remote the branch belongs to, defaults to the repo's default remote
    #[flag(-r)]
    remote: Option<String>,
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
) -> Result<(), git2::Error> {
    if !branch.is_empty() || interactive || force || push || prune {
        unimplemented!(
            "gk update: only `gk update [-r <remote>]` is supported; branch selection, --interactive, --force, --push, and --prune are not yet implemented"
        );
    }
    let mut repo = GitKeeper::discover(".")?;
    let remote = match remote {
        Some(remote) => remote,
        None => repo.default_remote()?,
    };
    repo.pull(&remote)?;
    Ok(())
}

#[allow(unused)]
/// Run the git command in the worktree associated with the given branch
#[command]
fn run_in(branch: String, #[rest] args: Vec<String>) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
    Ok(())
}

/// Wrap an error in a [`git2::Error`], so the interactive commit selection
/// reports failures like the rest of this command.
fn err_to_git2<E: std::fmt::Display>(err: E) -> git2::Error {
    git2::Error::new(
        git2::ErrorCode::GenericError,
        git2::ErrorClass::Os,
        err.to_string(),
    )
}

/// Reorder `selected` (indices into a newest-first `items` list) so the picks
/// come back oldest-first — the order they should be cherry-picked.
fn reorder_selected<T: Clone>(items: &[T], selected: &[usize]) -> Vec<T> {
    let mut idx = selected.to_vec();
    idx.sort_unstable();
    let mut picked = idx.iter().map(|&i| items[i].clone()).collect::<Vec<_>>();
    picked.reverse();
    picked
}

/// The branch a managed worktree is checked out on, or its worktree name when
/// the worktree is on a detached `HEAD` and so has no branch.
fn worktree_branch(worktree: &gitkeeper::Worktree) -> String {
    // `branch.name()` borrows the temporary branch, so convert to an owned
    // String inside the closure.
    let branch_name = worktree
        .branch()
        .and_then(|branch| {
            let name = branch.name()?;
            Ok(name.map(str::to_string))
        })
        .ok()
        .flatten();
    if let Some(name) = branch_name {
        return name;
    }
    worktree
        .name()
        .ok()
        .flatten()
        .unwrap_or_default()
        .to_string()
}

/// Ask the user which managed branch to cherry-pick onto, listing the branches
/// of the managed worktrees. Returns the chosen branch, or `None` when there is
/// no branch to pick or the user cancels — both reported as "nothing to do".
fn prompt_branch(repo: &GitKeeper) -> Result<Option<String>, git2::Error> {
    let mut branches: Vec<String> = Vec::new();
    for worktree in repo.managed_worktrees()? {
        branches.push(worktree_branch(&worktree?));
    }

    if branches.is_empty() {
        println!(
            "No branches to cherry-pick onto. Create one first with `gitkeeper create <name>`."
        );
        return Ok(None);
    }

    let selection = Select::new()
        .items(branches.clone())
        .with_prompt("Select the branch to cherry-pick onto")
        .interact_opt()
        .map_err(err_to_git2)?;
    match selection {
        Some(index) => Ok(Some(branches.swap_remove(index))),
        None => {
            // The user cancelled (Esc/q).
            println!("No branch selected.");
            Ok(None)
        }
    }
}

/// Prompt the user to type the name of a new branch to create. Returns the
/// entered name, or `None` when it comes back blank.
fn prompt_new_branch_name() -> Result<Option<String>, git2::Error> {
    let name = Input::<String>::new()
        .with_prompt("Branch name")
        .interact_text()
        .map_err(err_to_git2)?;
    let name = name.trim().to_string();
    if name.is_empty() {
        println!("No branch name given.");
        return Ok(None);
    }
    Ok(Some(name))
}

#[cfg(test)]
mod tests {
    use super::{branch_notes, reorder_selected};
    use gitkeeper::BranchState;

    fn ahead_behind(ahead: usize, behind: usize) -> BranchState {
        BranchState::AheadBehind { ahead, behind }
    }

    #[test]
    fn worktree_notes_cover_dirty_and_push_state() {
        // Worktrees are meant to be pushed, so their push state is reported.
        assert_eq!(branch_notes(false, None, true), "");
        assert_eq!(branch_notes(true, None, true), " [dirty]");
        assert_eq!(
            branch_notes(false, Some(BranchState::NotPushed), true),
            " [not pushed]"
        );
        assert_eq!(
            branch_notes(true, Some(BranchState::NotPushed), true),
            " [dirty, not pushed]"
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 0)), true),
            " [pushed]"
        );
        assert_eq!(
            branch_notes(true, Some(ahead_behind(1, 2)), true),
            " [dirty, ahead 1, behind 2]"
        );
    }

    #[test]
    fn worktree_notes_omit_the_zero_side_of_ahead_behind() {
        assert_eq!(
            branch_notes(false, Some(ahead_behind(1, 0)), true),
            " [ahead 1]"
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 3)), true),
            " [behind 3]"
        );
        assert_eq!(
            branch_notes(true, Some(ahead_behind(2, 0)), true),
            " [dirty, ahead 2]"
        );
    }

    #[test]
    fn main_notes_hide_the_push_state() {
        // The main branch is not meant to be pushed, so its push state is
        // noise: only dirty and non-zero ahead/behind counts are reported.
        assert_eq!(branch_notes(false, None, false), "");
        assert_eq!(branch_notes(true, None, false), " [dirty]");
        assert_eq!(branch_notes(false, Some(BranchState::NotPushed), false), "");
        assert_eq!(branch_notes(false, Some(ahead_behind(0, 0)), false), "");
        assert_eq!(
            branch_notes(false, Some(ahead_behind(1, 0)), false),
            " [ahead 1]"
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 3)), false),
            " [behind 3]"
        );
        assert_eq!(
            branch_notes(true, Some(ahead_behind(1, 2)), false),
            " [dirty, ahead 1, behind 2]"
        );
    }

    /// `items` is newest-first (as `commits_in_range` returns it); the result
    /// must be oldest-first so the picks replay in the order they were made.
    #[test]
    fn selected_is_replayed_in_chronological_order() {
        let items = vec!["newest", "middle", "oldest"];
        // dialoguer returns selected indices ascending, but the order must not
        // depend on how they arrive.
        assert_eq!(reorder_selected(&items, &[0, 2]), vec!["oldest", "newest"]);
        assert_eq!(reorder_selected(&items, &[2, 0]), vec!["oldest", "newest"]);
        // A contiguous selection preserves relative chronological order.
        assert_eq!(
            reorder_selected(&items, &[0, 1, 2]),
            vec!["oldest", "middle", "newest"]
        );
        assert_eq!(reorder_selected(&items, &[1]), vec!["middle"]);
        assert_eq!(reorder_selected(&items, &[]), Vec::<&str>::new());
    }
}
