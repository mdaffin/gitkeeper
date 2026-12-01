//! Port of the `./gk` Nushell script, using defcmd where every `#[command]` function is a
//! subcommand whose signature is the command line.
//!
//! This file declares the top-level command signatures so their command-line shape matches `gk`.
//! In the script the public commands are the `main <name>` defs; since defcmd's root is implied,
//! `main cherry-pick` here becomes `#[command("cherry-pick")]` and is invoked as `gk cherry-pick`.
//! The bodies are `unimplemented!()` until their milestone implements them.
#![warn(missing_docs)]

use defcmd::command;
use gitkeeper::GitKeeper;

/// The default entry point. Calls `main status`.
#[command]
fn main(
    /// The remote whose default branch is used as the base
    #[flag(-r)]
    #[default("origin")]
    remote: String,
) -> Result<(), git2::Error> {
    status(remote)
}

/// Display all gitkeeper worktrees with which commits are on them
#[command]
fn status(
    /// The remote whose default branch is used as the base
    #[flag(-r)]
    #[default("origin")]
    remote: String,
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
    let remote_head = format!("refs/remotes/{remote}/HEAD");

    println!("==== {} ====", repo.current_branch()?);
    print_commits(&repo, &remote_head, "HEAD")?;

    // TODO fetch PR status and other branch details

    for worktree in repo.managed_worktrees()? {
        let worktree = worktree?;
        let worktree_name = worktree.name()?.unwrap_or_default();
        println!("\n==== {} ====", worktree_name);
        print_commits(
            &repo,
            &remote_head,
            &format!("worktrees/{worktree_name}/HEAD"),
        )?;
    }

    Ok(())
}

#[allow(unused)]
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
    Ok(())
}

#[allow(unused)]
/// Push a branch that is managed by gitkeeper to the remote
#[command]
fn push(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// Push with --force-with-lease
    #[flag(-f)]
    force: bool,
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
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

#[allow(unused)]
/// Add a new branch and worktree that is managed by gitkeeper
#[command]
fn create(
    /// The name of the branch to create
    branch: String,
    /// The branch to base the new one ontop of
    #[flag]
    from: Option<String>,
    /// Force recreation of the branch/worktree if they already exist
    #[flag]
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

#[allow(unused)]
/// List gk managed branches
#[command]
fn list() -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
    Ok(())
}

#[allow(unused)]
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
    Ok(())
}

#[allow(unused)]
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
) -> Result<(), git2::Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!();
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
