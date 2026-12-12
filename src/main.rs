//! Port of the `./gk` Nushell script: every `#[command]` function is a subcommand whose
//! signature is the command line, so the CLI shape matches `gk`. The script's `main <name>`
//! defs become subcommands of defcmd's root `main`: `fn cherry_pick` is invoked as
//! `gk cherry-pick`.
#![warn(missing_docs)]

use defcmd::command;
use dialoguer::{Input, MultiSelect, Select};
use gitkeeper::{BranchState, GitKeeper, PullOutcome};

mod color;

/// The default entry point: with no subcommand, runs `status`.
#[command]
fn main(
    /// The remote whose default branch is used as the base, defaults to the
    /// repo's default remote
    #[flag(-r)]
    remote: Option<String>,
) -> Result<(), Error> {
    status(remote)
}

/// Display all gitkeeper worktrees and which commits each one holds
#[command]
fn status(
    /// The remote whose default branch is used as the base, defaults to the
    /// repo's default remote
    #[flag(-r)]
    remote: Option<String>,
) -> Result<(), Error> {
    fn print_commits(repo: &GitKeeper, from: &str, to: &str) -> Result<(), Error> {
        for commit in repo.commits_in_range(from, to)? {
            let commit = commit?;
            println!(
                "{}: {}",
                color::yellow(commit.as_object().short_id()?.as_str()?),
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
    println!("{}", header(&repo.current_branch()?, &notes, None));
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
        // The checked-out branch, if any; a detached HEAD has none.
        let branch = match worktree.branch() {
            Ok(branch) => branch.name()?.map(str::to_string),
            Err(err) if err.code() == git2::ErrorCode::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        // The branch this one is stacked on, if any.
        let parent = match &branch {
            Some(branch) => repo.parent(branch)?,
            None => None,
        };
        // Show only the branch's own commits: from its recorded base commit
        // to its head, or the remote head without one.
        let base = match &branch {
            Some(branch) => repo.base_commit(branch)?,
            None => None,
        };
        let from = match base {
            Some(base) => base.to_string(),
            None => remote_head.clone(),
        };
        let notes = branch_notes(
            worktree.is_dirty()?,
            worktree.sync_status(&worktree_remote)?,
            true,
        );
        println!("\n{}", header(worktree_name, &notes, parent.as_deref()));
        print_commits(&repo, &from, &format!("worktrees/{worktree_name}/HEAD"))?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
/// Pick commits and apply them on a branch.
///
/// ```console
/// $ gk cherry-pick -b my-branch <commit>...
/// ```
#[command]
fn cherry_pick(
    /// The branch to cherry-pick onto
    #[flag(-b)]
    branch: Option<String>,
    /// Force branch creation and pushing
    #[flag(-f)]
    force: bool,
    /// Base the new branch on this branch name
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
    /// Commits to cherry-pick. If omitted then an interactive list is shown to select them.
    #[rest]
    commits: Vec<String>,
) -> Result<(), Error> {
    // Fail loudly on the deferred flags before anything else, so a failing
    // invocation discovers nothing, prompts for nothing, and creates nothing.
    let mut deferred: Vec<&str> = Vec::new();
    if push {
        deferred.push("--push");
    }
    if pr {
        deferred.push("--pr");
    }
    if draft {
        deferred.push("--draft");
    }
    if no_web {
        deferred.push("--no-web");
    }
    if stacked_prs {
        deferred.push("--stacked-prs");
    }
    if !deferred.is_empty() {
        unimplemented!(
            "gk cherry-pick: {} not yet implemented; GitHub/PR support is deferred and --push is not wired up; only picking commits onto a branch (-b, -f, -s, -c, and explicit commits) is supported",
            deferred.join(", ")
        );
    }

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
    // its own it is a no-op.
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
            .map_err(err_to_error)?;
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
) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;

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
    let suffix = if force { " (force)" } else { "" };
    println!(
        "{}",
        color::green(format!("pushed {branch} to {remote}{suffix}"))
    );
    Ok(())
}

/// Add a new branch and worktree that is managed by gitkeeper
#[command]
fn create(
    /// The name of the branch to create
    branch: String,
    /// The branch name to base the new one on: the local branch of that name if it exists, otherwise the branch of the same name on the default remote
    #[flag]
    from: Option<String>,
    /// Force recreation of the branch/worktree if they already exist
    #[flag(-f)]
    force: bool,
) -> Result<(), Error> {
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
) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;
    if empty {
        unimplemented!(
            "gk remove: --empty (remove all empty branches and worktrees) is not yet implemented; only `gk remove [-f] <branch>...` is supported, removing the named branches"
        );
    }
    // Read each branch's recorded parent up front: the ordering needs them,
    // and a config read failure must fail loudly rather than be swallowed.
    let mut parents = std::collections::HashMap::new();
    for name in &branch {
        parents.insert(name.clone(), repo.parent(name)?);
    }
    let mut failed: Vec<String> = Vec::new();
    for name in removal_order(&branch, |name| parents.get(name).cloned().flatten()) {
        let result = repo.remove_and_reparent(&name, force);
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
        // The aggregate error carries every per-branch failure, so defcmd
        // prints each one exactly once.
        return Err(git2::Error::new(
            git2::ErrorCode::GenericError,
            git2::ErrorClass::Worktree,
            format!(
                "{} of {} worktree(s) failed to remove:\n{}",
                failed.len(),
                branch.len(),
                failed.join("\n")
            ),
        )
        .into());
    }
    Ok(())
}

/// Update the current branch of the main worktree from the remote by rebasing
/// its commits on top of it — the equivalent of `git pull --rebase --autostash`.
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
) -> Result<(), Error> {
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
    match repo.pull(&remote)? {
        PullOutcome::UpToDate => println!("{}", color::cyan("already up to date")),
        PullOutcome::Updated { branch, remote } => println!(
            "{}",
            color::green(format!("updated {branch} from {remote}/{branch}"))
        ),
    }
    Ok(())
}

// Deferred commands (not yet implemented).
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
) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!(
        "gk pr: GitHub pull-request support is not yet implemented; the whole command is deferred, including --base, --draft, --no-web, and --force-with-lease"
    );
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
) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!(
        "gk reparent: changing a stacked branch's parent, and rebuilding it afterwards, is not yet implemented; the whole command is deferred, including --onto, --no-update, --push, and --force"
    );
    Ok(())
}

#[allow(unused)]
/// Run the git command in the worktree associated with the given branch
#[command]
fn run_in(branch: String, #[rest] args: Vec<String>) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;
    unimplemented!(
        "gk run-in: running a git command inside a branch's worktree is not yet implemented; the whole command is deferred (it takes no flags)"
    );
    Ok(())
}

/// A short status note for a branch header: uncommitted changes, and how the
/// branch sits against its remote copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    /// The worktree has uncommitted changes or untracked files.
    Dirty,
    /// The branch has not been pushed to its remote.
    NotPushed,
    /// The branch is fully in sync with its remote copy.
    Pushed,
    /// The branch has local commits its remote copy does not have.
    Ahead(usize),
    /// The branch's remote copy has commits it does not have.
    Behind(usize),
}

impl Note {
    /// The note with its color: dirty red, out of sync yellow, in sync green.
    fn rendered(&self) -> String {
        let text = self.text();
        let styled = match self {
            Note::Dirty => color::red(text),
            Note::NotPushed | Note::Ahead(_) | Note::Behind(_) => color::yellow(text),
            Note::Pushed => color::green(text),
        };
        styled.to_string()
    }

    /// The note's text, e.g. `"ahead 1"`.
    fn text(&self) -> String {
        match self {
            Note::Dirty => "dirty".to_string(),
            Note::NotPushed => "not pushed".to_string(),
            Note::Pushed => "pushed".to_string(),
            Note::Ahead(n) => format!("ahead {n}"),
            Note::Behind(n) => format!("behind {n}"),
        }
    }
}

/// A section header of the status output: `==== branch [note, ...] (from
/// parent) ====`, the branch in bold and each note in its color.
fn header(branch: &str, notes: &[Note], parent: Option<&str>) -> String {
    let mut header = format!("==== {}", color::bold(branch));
    if !notes.is_empty() {
        let notes = notes
            .iter()
            .map(Note::rendered)
            .collect::<Vec<_>>()
            .join(", ");
        header.push_str(&format!(" [{notes}]"));
    }
    if let Some(parent) = parent {
        header.push_str(&format!(" (from {parent})"));
    }
    header.push_str(" ====");
    header
}

/// The status notes for a branch header, in order, e.g. `[dirty, pushed]`;
/// empty when there is nothing to report.
///
/// `report_push_state` selects whether the pushed / not-pushed states are
/// noted: worktrees are meant to be pushed, so the state is useful there,
/// while the main branch is not meant to be pushed and the state is noise.
/// Ahead/behind counts are always reported, with a zero side omitted:
/// `ahead 1`, not `ahead 1, behind 0`.
fn branch_notes(dirty: bool, sync: Option<BranchState>, report_push_state: bool) -> Vec<Note> {
    let mut notes = Vec::new();
    if dirty {
        notes.push(Note::Dirty);
    }
    match sync {
        // A detached `HEAD` has no branch to compare, so there is nothing to
        // say.
        None => {}
        Some(BranchState::NotPushed) if report_push_state => notes.push(Note::NotPushed),
        Some(BranchState::AheadBehind { ahead, behind })
            if report_push_state && ahead == 0 && behind == 0 =>
        {
            notes.push(Note::Pushed)
        }
        Some(BranchState::AheadBehind { ahead, behind }) if ahead > 0 || behind > 0 => {
            if ahead > 0 {
                notes.push(Note::Ahead(ahead));
            }
            if behind > 0 {
                notes.push(Note::Behind(behind));
            }
        }
        // The main branch is not meant to be pushed, so its pushed and
        // not-pushed states are not reported.
        _ => {}
    }
    notes
}

/// Ask the user which managed branch to cherry-pick onto, listing the branches
/// of the managed worktrees. Returns the chosen branch, or `None` when there is
/// no branch to pick or the user cancels — both reported as "nothing to do".
fn prompt_branch(repo: &GitKeeper) -> Result<Option<String>, Error> {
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
        .map_err(err_to_error)?;
    match selection {
        Some(index) => Ok(Some(branches.swap_remove(index))),
        None => {
            // The user cancelled (Esc/q).
            println!("No branch selected.");
            Ok(None)
        }
    }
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

/// Prompt the user to type the name of a new branch to create. Returns the
/// entered name, or `None` when it comes back blank.
fn prompt_new_branch_name() -> Result<Option<String>, Error> {
    let name = Input::<String>::new()
        .with_prompt("Branch name")
        .interact_text()
        .map_err(err_to_error)?;
    let name = name.trim().to_string();
    if name.is_empty() {
        println!("No branch name given.");
        return Ok(None);
    }
    Ok(Some(name))
}

/// Wrap an error in an [`Error`], so interactive prompts report
/// failures like the rest of the CLI.
fn err_to_error<E: std::fmt::Display>(err: E) -> Error {
    git2::Error::new(
        git2::ErrorCode::GenericError,
        git2::ErrorClass::Os,
        err.to_string(),
    )
    .into()
}

/// Return the items at `selected` (indices into a newest-first `items` list),
/// oldest-first — the order they should be cherry-picked.
fn reorder_selected<T: Clone>(items: &[T], selected: &[usize]) -> Vec<T> {
    let mut idx = selected.to_vec();
    idx.sort_unstable();
    let mut picked = idx.iter().map(|&i| items[i].clone()).collect::<Vec<_>>();
    picked.reverse();
    picked
}

/// Order the requested branch names for removal so that, within the requested
/// set, a child comes before its parent: removing the child first reparents
/// its children while the parent still exists, and removing the parent
/// afterwards converges rather than leaving a dangling intermediate.
///
/// `parent_of` reports each name's recorded parent. A name is orderable once
/// no other remaining name is stacked on it; the first such name, in the given
/// order, is taken next. A cycle cannot be fully ordered — pathological
/// metadata, not constructible through the CLI alone — so the rest keeps the
/// given order rather than panicking.
fn removal_order(names: &[String], parent_of: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut remaining: Vec<String> = names.to_vec();
    let mut ordered = Vec::new();
    while let Some(pos) = remaining.iter().position(|name| {
        // Orderable once nothing still remaining is stacked on it: those
        // members must be removed first.
        !remaining
            .iter()
            .any(|other| other != name && parent_of(other).as_deref() == Some(name.as_str()))
    }) {
        ordered.push(remaining.remove(pos));
    }
    // Whatever is left is in a cycle: keep the given order, don't panic.
    ordered.extend(remaining);
    ordered
}

/// An error the CLI reports to the user: a [`git2::Error`] whose message is
/// written in red when the stderr terminal supports colors.
///
/// Commands return this so their failures stand out from the data they print;
/// any [`git2::Error`] converts into it with `?` or `.into()`.
#[derive(Debug)]
struct Error(git2::Error);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", color::red_stderr(self.0.to_string()))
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

#[cfg(test)]
mod tests {
    use super::{Note, branch_notes, header, removal_order, reorder_selected};
    use gitkeeper::BranchState;

    fn ahead_behind(ahead: usize, behind: usize) -> BranchState {
        BranchState::AheadBehind { ahead, behind }
    }

    #[test]
    fn worktree_notes_cover_dirty_and_push_state() {
        // Worktrees are meant to be pushed, so their push state is reported.
        assert_eq!(branch_notes(false, None, true), Vec::<Note>::new());
        assert_eq!(branch_notes(true, None, true), vec![Note::Dirty]);
        assert_eq!(
            branch_notes(false, Some(BranchState::NotPushed), true),
            vec![Note::NotPushed]
        );
        assert_eq!(
            branch_notes(true, Some(BranchState::NotPushed), true),
            vec![Note::Dirty, Note::NotPushed]
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 0)), true),
            vec![Note::Pushed]
        );
        assert_eq!(
            branch_notes(true, Some(ahead_behind(1, 2)), true),
            vec![Note::Dirty, Note::Ahead(1), Note::Behind(2)]
        );
    }

    #[test]
    fn worktree_notes_omit_the_zero_side_of_ahead_behind() {
        assert_eq!(
            branch_notes(false, Some(ahead_behind(1, 0)), true),
            vec![Note::Ahead(1)]
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 3)), true),
            vec![Note::Behind(3)]
        );
        assert_eq!(
            branch_notes(true, Some(ahead_behind(2, 0)), true),
            vec![Note::Dirty, Note::Ahead(2)]
        );
    }

    #[test]
    fn main_notes_hide_the_push_state() {
        // The main branch is not meant to be pushed, so its push state is
        // noise: only dirty and non-zero ahead/behind counts are reported.
        assert_eq!(branch_notes(false, None, false), Vec::<Note>::new());
        assert_eq!(branch_notes(true, None, false), vec![Note::Dirty]);
        assert_eq!(
            branch_notes(false, Some(BranchState::NotPushed), false),
            Vec::<Note>::new()
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 0)), false),
            Vec::<Note>::new()
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(1, 0)), false),
            vec![Note::Ahead(1)]
        );
        assert_eq!(
            branch_notes(false, Some(ahead_behind(0, 3)), false),
            vec![Note::Behind(3)]
        );
        assert_eq!(
            branch_notes(true, Some(ahead_behind(1, 2)), false),
            vec![Note::Dirty, Note::Ahead(1), Note::Behind(2)]
        );
    }

    #[test]
    fn note_texts_read_like_the_old_gk_output() {
        assert_eq!(Note::Dirty.text(), "dirty");
        assert_eq!(Note::NotPushed.text(), "not pushed");
        assert_eq!(Note::Pushed.text(), "pushed");
        assert_eq!(Note::Ahead(1).text(), "ahead 1");
        assert_eq!(Note::Behind(3).text(), "behind 3");
    }

    #[test]
    fn header_keeps_the_plain_layout_when_color_is_disabled() {
        console::set_colors_enabled(false);
        assert_eq!(header("main", &[], None), "==== main ====");
        assert_eq!(
            header("bar", &[Note::Dirty, Note::Ahead(1), Note::Behind(2)], None),
            "==== bar [dirty, ahead 1, behind 2] ===="
        );
    }

    #[test]
    fn header_names_the_parent_of_a_stacked_branch() {
        console::set_colors_enabled(false);
        assert_eq!(
            header("bat", &[Note::NotPushed], Some("foo")),
            "==== bat [not pushed] (from foo) ===="
        );
        assert_eq!(header("bat", &[], Some("foo")), "==== bat (from foo) ====");
    }

    #[test]
    fn selected_is_replayed_in_chronological_order() {
        let items = vec!["newest", "middle", "oldest"];
        // dialoguer returns selected indices ascending, but the order must not
        // depend on how they arrive.
        assert_eq!(reorder_selected(&items, &[0, 2]), vec!["oldest", "newest"]);
        assert_eq!(reorder_selected(&items, &[2, 0]), vec!["oldest", "newest"]);
        assert_eq!(
            reorder_selected(&items, &[0, 1, 2]),
            vec!["oldest", "middle", "newest"]
        );
        assert_eq!(reorder_selected(&items, &[1]), vec!["middle"]);
        assert_eq!(reorder_selected(&items, &[]), Vec::<&str>::new());
    }

    #[test]
    fn chain_removal_orders_children_before_parents() {
        let parents = |name: &str| match name {
            "B" => Some("A".to_string()),
            "C" => Some("B".to_string()),
            _ => None,
        };
        let two = removal_order(&["A".to_string(), "B".to_string()], parents);
        assert_eq!(
            two,
            vec!["B".to_string(), "A".to_string()],
            "the child comes before the parent it is stacked on"
        );
        let three = removal_order(
            &["A".to_string(), "B".to_string(), "C".to_string()],
            parents,
        );
        assert_eq!(
            three,
            vec!["C".to_string(), "B".to_string(), "A".to_string()],
            "a three-branch chain orders from the leaf down"
        );
    }

    #[test]
    fn independent_branches_keep_the_given_order() {
        let parents = |name: &str| match name {
            "x" | "y" | "z" => Some("main".to_string()),
            _ => None,
        };
        let names = vec!["x".to_string(), "y".to_string(), "z".to_string()];
        assert_eq!(
            removal_order(&names, parents),
            names,
            "parents outside the set block nothing, so the given order holds"
        );
        let interleaved = vec![
            "x".to_string(),
            "A".to_string(),
            "B".to_string(),
            "y".to_string(),
        ];
        let chain_parents = |name: &str| match name {
            "B" => Some("A".to_string()),
            _ => Some("main".to_string()),
        };
        assert_eq!(
            removal_order(&interleaved, chain_parents),
            vec![
                "x".to_string(),
                "B".to_string(),
                "A".to_string(),
                "y".to_string()
            ],
            "A waits for its child B; x and y are unaffected"
        );
    }

    #[test]
    fn cycles_keep_the_given_order_without_panicking() {
        let cycle_parents = |name: &str| match name {
            "A" => Some("B".to_string()),
            "B" => Some("A".to_string()),
            _ => None,
        };
        let cycle = removal_order(&["A".to_string(), "B".to_string()], cycle_parents);
        assert_eq!(
            cycle,
            vec!["A".to_string(), "B".to_string()],
            "a two-branch cycle returns the given order, no panic"
        );
        let self_parents = |name: &str| match name {
            "X" => Some("X".to_string()),
            _ => None,
        };
        let self_loop = removal_order(&["X".to_string()], self_parents);
        assert_eq!(
            self_loop,
            vec!["X".to_string()],
            "a self-loop does not deadlock: the member is never blocked by itself"
        );
    }
}
