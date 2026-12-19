//! Port of the `./gk` Nushell script: every `#[command]` function is a subcommand whose
//! signature is the command line, so the CLI shape matches `gk`. The script's `main <name>`
//! defs become subcommands of defcmd's root `main`: `fn cherry_pick` is invoked as
//! `gk cherry-pick`.
#![warn(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::process::{Command, ExitCode};

use console::{Key, Term};
use defcmd::command;
use dialoguer::{Input, MultiSelect, Select};
use gitkeeper::{
    BranchState, GitKeeper, PullConflict, PullOutcome, cancel_update_on_ctrl_c, cancelled,
    prompt_disabled, prompt_failed,
};

mod color;
mod github;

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
    println!("{}", header(None, &repo.current_branch()?, &notes));
    print_commits(&repo, &remote_head, "HEAD")?;

    // TODO fetch PR status and other branch details

    // Gather every managed worktree into a section before printing anything:
    // the stack layout needs the whole parent/child picture, not the
    // iteration order the worktrees happen to come in.
    let mut sections: Vec<StatusSection> = Vec::new();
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
        sections.push(StatusSection {
            // A stacked branch shows under its branch name, matching what
            // `git branch` lists; a detached worktree has no branch, so it
            // keeps its worktree name.
            name: branch.clone().unwrap_or_else(|| worktree_name.to_string()),
            parent,
            managed: branch.is_some(),
            notes,
            from,
            head: format!("worktrees/{worktree_name}/HEAD"),
        });
    }

    // Order the sections into stacks and solos, then print each under a blank
    // line.
    let metas: Vec<SectionMeta> = sections
        .iter()
        .map(|section| SectionMeta {
            name: &section.name,
            parent: section.parent.as_deref(),
            managed: section.managed,
        })
        .collect();
    for planned in plan_sections(&metas) {
        let section = &sections[planned.index];
        println!(
            "\n{}",
            header(planned.id.as_deref(), &section.name, &section.notes)
        );
        print_commits(&repo, &section.from, &section.head)?;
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
    /// The remote to base a new branch on, list commits against, and push to.
    /// Defaults to the repo's default remote for the list and branch creation,
    /// and the branch's own remote for the push
    #[flag(-r)]
    remote: Option<String>,
    /// Force branch creation and pushing
    #[flag(-f)]
    force: bool,
    /// Base the new branch on this branch name
    #[flag(-F)]
    from: Option<String>,
    /// Create a branch for each commit, each stacked on the one before, instead of using a single branch
    #[flag]
    stacked: bool,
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
    /// Commits to cherry-pick. If omitted then an interactive list is shown to select them.
    #[rest]
    commits: Vec<String>,
) -> Result<(), Error> {
    if pr || draft || no_web || stacked {
        unimplemented!(
            "gk cherry-pick: GitHub pull-request support is not yet implemented; --pr (which implies a push), --draft, --no-web, and --stacked are deferred"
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
                prompt_branch(&repo, "cherry-pick onto")?
            };
            match prompt {
                Some(branch) => branch,
                None => return Ok(()),
            }
        }
    };

    // Acquire the worktree: create the branch + worktree (base = `--from`,
    // else the `-r` remote's default branch, else the default remote's) when
    // `--create-branch` is set, otherwise use the existing managed worktree.
    // `--force` applies to both paths: it recreates an existing branch on
    // create, and pushes with `--force-with-lease` below.
    let worktree = if create_branch {
        repo.create(&branch, from.as_deref(), remote.as_deref(), force)?
    } else {
        repo.worktree_for_branch(&branch)?
    };

    // When no commits are given, list the commits on the current branch that are
    // ahead of the default branch of the `-r` remote — or of the repo's default
    // remote when none is given — and let the user choose which to pick.
    let commits = if commits.is_empty() {
        let list_remote = match &remote {
            Some(remote) => remote.clone(),
            None => repo.default_remote()?,
        };
        let default_branch = format!("refs/remotes/{list_remote}/HEAD");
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

    // Push the branch when asked, to the `-r` remote or to the worktree
    // branch's own default remote: `--force` makes the push a
    // `--force-with-lease`, matching the create path above.
    if push {
        let push_remote = match &remote {
            Some(remote) => remote.clone(),
            None => worktree.default_remote()?,
        };
        worktree.push(&push_remote, force)?;
        let suffix = if force { " (force)" } else { "" };
        println!(
            "{}",
            color::green(format!("pushed {branch} to {push_remote}{suffix}"))
        );
    }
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
    /// The remote to push to, defaults to the branch's own remote
    #[flag(-r)]
    remote: Option<String>,
) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;

    let branch = match branch {
        Some(branch) => branch,
        None => match prompt_branch(&repo, "push")? {
            Some(branch) => branch,
            None => return Ok(()),
        },
    };
    let worktree = repo.worktree_for_branch(&branch)?;
    // The push target: what was given with `-r`, or the worktree branch's
    // own default remote — the one the branch is pushed to without `-r`.
    let remote = match remote {
        Some(remote) => remote,
        None => worktree.default_remote()?,
    };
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
    /// The branch name to base the new one on: the local branch of that name if it exists, otherwise the branch of the same name on `-r` or the default remote
    #[flag(-F)]
    from: Option<String>,
    /// The remote whose default branch is the base, or that `--from` resolves
    /// against; defaults to the repo's default remote
    #[flag(-r)]
    remote: Option<String>,
    /// Force recreation of the branch/worktree if they already exist
    #[flag(-f)]
    force: bool,
) -> Result<(), Error> {
    let repo = GitKeeper::discover(".")?;
    repo.create(&branch, from.as_deref(), remote.as_deref(), force)?;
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
    // `--empty` adds every managed branch that holds no commits of its own
    // to the set to remove; a branch named and empty is removed once.
    let mut targets = branch;
    if empty {
        for name in empty_branches(&repo)? {
            if !targets.contains(&name) {
                targets.push(name);
            }
        }
    }
    // Read each branch's recorded parent up front: the ordering needs them,
    // and a config read failure must fail loudly rather than be swallowed.
    let mut parents = std::collections::HashMap::new();
    for name in &targets {
        parents.insert(name.clone(), repo.parent(name)?);
    }
    let mut failed: Vec<String> = Vec::new();
    for name in removal_order(&targets, |name| parents.get(name).cloned().flatten()) {
        let result = repo.remove_and_reparent(&name, force);
        if let Err(err) = result {
            let detail = if err.code() == git2::ErrorCode::NotFound {
                "no such managed worktree or branch".to_string()
            } else {
                err.message().to_string()
            };
            failed.push(format!("{}: {detail}", color::bold_stderr(&name)));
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
                targets.len(),
                failed.join("\n")
            ),
        )
        .into());
    }
    Ok(())
}

/// Update the default branch from the remote, then rebuild every
/// gitkeeper-managed branch on top of its (new) parent, so branches track
/// changes, amendments, and merges on the default branch. Passing branch
/// names limits the update to those branches and the default branch.
///
/// ```console
/// $ gk update
/// $ gk update my-branch
/// ```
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
    /// Remove branches that hold no commits of their own — already empty, or emptied by the update with their work merged upstream. The default branch is never removed
    #[flag]
    prune: bool,
) -> Result<(), Error> {
    if interactive {
        unimplemented!(
            "gk update: --interactive is not yet implemented; `gk update` rebases main without interaction"
        );
    }
    let mut repo = GitKeeper::discover(".")?;
    // Ctrl+C cancels the update at its next safe point, restoring the
    // repository, instead of killing the process mid-operation.
    cancel_update_on_ctrl_c();
    // On a terminal, offer to drop a commit that conflicts and continue;
    // anywhere else — or with prompting disabled — the pull fails with the
    // conflict named, as before.
    let prompt = std::io::stdin().is_terminal() && !prompt_disabled()?;
    let outcome = if prompt {
        // The handler shows conflict details, so it needs its own handle:
        // `repo` is borrowed mutably by `update`.
        let detail_repo = git2::Repository::discover(".")?;
        let mut handler = move |conflict: &PullConflict| -> Result<bool, git2::Error> {
            prompt_drop_conflict(&detail_repo, conflict)
        };
        repo.update(remote.as_deref(), &branch, force, prune, Some(&mut handler))?
    } else {
        repo.update(remote.as_deref(), &branch, force, prune, None)?
    };

    match outcome.pull {
        PullOutcome::UpToDate => println!("{}", color::cyan("already up to date")),
        PullOutcome::Updated {
            branch,
            remote,
            skipped_commits,
            dropped_commits,
        } => {
            let mut line = format!("updated {branch} from {remote}/{branch}");
            let mut notes: Vec<String> = Vec::new();
            if skipped_commits > 0 {
                let plural = if skipped_commits == 1 {
                    "commit"
                } else {
                    "commits"
                };
                notes.push(format!(
                    "skipped {skipped_commits} {plural} already in upstream"
                ));
            }
            if dropped_commits > 0 {
                let plural = if dropped_commits == 1 {
                    "commit"
                } else {
                    "commits"
                };
                notes.push(format!("dropped {dropped_commits} conflicting {plural}"));
            }
            if !notes.is_empty() {
                line.push_str(&format!(" ({})", notes.join(", ")));
            }
            println!("{}", color::green(line));
        }
    }
    for name in &outcome.updated {
        println!("{}", color::green(format!("updated {name}")));
    }
    for name in &outcome.up_to_date {
        println!("{}", color::cyan(format!("{name} already up to date")));
    }
    for name in &outcome.pruned {
        println!("{}", color::green(format!("pruned {name}")));
    }

    let mut push_failed: Vec<String> = Vec::new();
    if push {
        for name in &outcome.updated {
            if cancelled() {
                return Err(err_to_error("update cancelled"));
            }
            let result = repo.worktree_for_branch(name).and_then(|worktree| {
                let push_remote = match &remote {
                    Some(remote) => remote.clone(),
                    None => worktree.default_remote()?,
                };
                worktree.push(&push_remote, true).map(|()| push_remote)
            });
            match result {
                Ok(push_remote) => println!(
                    "{}",
                    color::green(format!("pushed {name} to {push_remote} (force)"))
                ),
                Err(err) => {
                    push_failed.push(format!("{}: {}", color::bold_stderr(name), err.message()))
                }
            }
        }
    }

    let mut problems: Vec<String> = Vec::new();
    if !outcome.failed.is_empty() {
        let total = outcome.updated.len()
            + outcome.up_to_date.len()
            + outcome.pruned.len()
            + outcome.failed.len();
        let failed: Vec<String> = outcome
            .failed
            .iter()
            .map(|(name, err)| format!("{}: {}", color::bold_stderr(name), err.message()))
            .collect();
        problems.push(format!(
            "{} of {total} branch(es) failed to update:\n{}",
            failed.len(),
            failed.join("\n")
        ));
    }
    if !push_failed.is_empty() {
        problems.push(format!(
            "{} branch(es) failed to push:\n{}",
            push_failed.len(),
            push_failed.join("\n")
        ));
    }
    if !problems.is_empty() {
        return Err(git2::Error::new(
            git2::ErrorCode::GenericError,
            git2::ErrorClass::Worktree,
            problems.join("\n"),
        )
        .into());
    }
    Ok(())
}

/// Change the branch a stacked branch is based on, then rebuild it and the
/// branches stacked on it.
///
/// ```console
/// $ gk reparent -b my-branch --onto new-base
/// ```
#[command]
fn reparent(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// The remote to push the rebuilt branches to, defaults to each branch's own remote
    #[flag(-r)]
    remote: Option<String>,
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
    if force {
        unimplemented!(
            "gk reparent: --force (rebuild even if the branch has commits that are not on main, dropping them) is not yet implemented; the rebuild re-picks the branch's own commits without dropping any"
        );
    }
    if push && no_update {
        return Err(err_to_error(
            "gk reparent: --push with --no-update is not supported; pushing a branch whose history did not change is meaningless",
        ));
    }
    let repo = GitKeeper::discover(".")?;

    let branch = match branch {
        Some(branch) => branch,
        None => match prompt_branch(&repo, "reparent")? {
            Some(branch) => branch,
            None => return Ok(()),
        },
    };

    let outcome = repo.reparent(&branch, onto.as_deref(), no_update)?;
    let parent = outcome.parent.as_deref().unwrap_or("the default branch");
    println!(
        "{}",
        color::green(format!("reparented {branch} onto {parent}"))
    );

    // Push the rebuilt branches when asked: the rewrite makes the remote
    // copies stale, so the push is a --force-with-lease. `-r` overrides the
    // target; otherwise each branch is pushed to its own default remote.
    if push {
        for rebuilt in &outcome.rebuilt {
            let worktree = repo.worktree_for_branch(rebuilt)?;
            let push_remote = match &remote {
                Some(remote) => remote.clone(),
                None => worktree.default_remote()?,
            };
            worktree.push(&push_remote, true)?;
            println!(
                "{}",
                color::green(format!("pushed {rebuilt} to {push_remote} (force)"))
            );
        }
    }
    Ok(())
}

/// Run a command inside the worktree associated with the given branch
#[command]
fn run_in(
    /// The branch whose worktree the command runs in
    branch: String,
    /// The command to run and its arguments. The first word is the program,
    /// so a git command names it explicitly (`git log`). The words after it
    /// are passed through as they are, so the command's own flags need no
    /// `--`
    #[rest(passthrough)]
    args: Vec<String>,
) -> Result<ExitCode, Error> {
    let Some((command, args)) = args.split_first() else {
        return Err(err_to_error("no command given"));
    };
    let repo = GitKeeper::discover(".")?;
    let worktree = repo.worktree_for_branch(&branch)?;

    // Run the command with the worktree as the working directory, so it acts
    // on the branch's checkout just as `git -C <worktree>` would for git, and
    // pass its exit code through so callers can tell success from failure. A
    // command killed by a signal has no exit code, so that counts as failure.
    let status = Command::new(command)
        .args(args)
        .current_dir(worktree.path())
        .status()
        .map_err(|err| err_to_error(format!("failed to run {command}: {err}")))?;
    Ok(match status.code() {
        Some(code) => ExitCode::from(code as u8),
        None => ExitCode::FAILURE,
    })
}

// Deferred commands (not yet implemented).
#[allow(unused)]
/// Push a branch that is managed by gitkeeper and create a github pr for it
#[command]
fn pr(
    /// Prompted for if not given
    #[flag(-b)]
    branch: Option<String>,
    /// The remote to push the branch to, defaults to the branch's own remote
    #[flag(-r)]
    remote: Option<String>,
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
        "gk pr: GitHub pull-request support is not yet implemented; the whole command is deferred, including --base, --draft, --no-web, --remote, and --force-with-lease"
    );
    Ok(())
}

// Deferred commands (not yet implemented).
#[allow(unused)]
/// Log in to GitHub for the PR features
#[command("auth login")]
fn auth_login() -> Result<(), Error> {
    unimplemented!(
        "gk auth login: GitHub authentication is not yet implemented; the login flow — device flow plus token storage — is deferred"
    )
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

/// A section header of the status output. A branch in a multi-branch stack gets
/// its stack ID as a dim prefix between the `====` rails:
/// `==== S1.1 · branch [note, ...] ====`. A solo branch and main have no ID:
/// `==== branch [note, ...] ====`. The branch is bold and each note in its
/// color.
fn header(id: Option<&str>, name: &str, notes: &[Note]) -> String {
    let prefix = match id {
        Some(id) => format!("{} · ", color::dim(id)),
        None => String::new(),
    };
    let mut header = format!("==== {prefix}{}", color::bold(name));
    if !notes.is_empty() {
        let notes = notes
            .iter()
            .map(Note::rendered)
            .collect::<Vec<_>>()
            .join(", ");
        header.push_str(&format!(" [{notes}]"));
    }
    header.push_str(" ====");
    header
}

/// One managed worktree's slice of the `status` output, gathered before the
/// sections are ordered into stacks.
struct StatusSection {
    /// The name shown in the header: the checked-out branch name, or the
    /// worktree name when the HEAD is detached and there is no branch.
    name: String,
    /// The branch this one is stacked on, from `gk-parent`, if any.
    parent: Option<String>,
    /// Whether the worktree has a checked-out branch. A detached HEAD does not,
    /// so it carries no parent metadata and prints as a solo section.
    managed: bool,
    /// The status notes for the header.
    notes: Vec<Note>,
    /// The start of the commit range to show.
    from: String,
    /// The ref whose commits are shown, `worktrees/<name>/HEAD`.
    head: String,
}

/// The stacking-relevant view of a [`StatusSection`], for [`plan_sections`].
struct SectionMeta<'a> {
    /// The section's displayed name: a branch name, or a worktree name.
    name: &'a str,
    /// The recorded parent branch name, if any.
    parent: Option<&'a str>,
    /// Whether this is a managed branch (has a branch) rather than a detached
    /// worktree.
    managed: bool,
}

/// A section in the ordered `status` output: where it sits and its stack ID.
struct Planned {
    /// Index into the input sections this section prints.
    index: usize,
    /// The stack ID (`a1`, `a2`, `a2a1`, …) for a branch in a multi-branch
    /// stack, or `None` for a solo branch, a detached worktree, or main.
    id: Option<String>,
}

/// Order the status sections into stacks and solos.
///
/// A **stack root** is a managed branch with no recorded parent, or one whose
/// recorded parent has no managed worktree; its subtree — the root plus every
/// branch stacked on it, directly or transitively — is one **stack**. Stacks
/// print depth-first, a branch's section after its parent's, with stacks and
/// siblings sorted alphabetically by name. A stack of two or more branches gets
/// lettered IDs: stacks are lettered `a`, `b`, … in root order (solos consume no
/// letter) and the root is `<letter>1`; a branch's only child continues the stack
/// by stepping the number up (`a1` → `a2`), while a branch with several children
/// forks, each child opening a lettered lineage — `a2a1`, `a2b1`, … — numbered
/// from 1. Solo branches (a root with no children) and detached worktrees get no
/// ID.
///
/// Solos print before all stacks, keeping the lettered structure contiguous.
///
/// `gk-parent` metadata can in principle form a cycle; this never panics — the
/// depth-first walk stops revisiting a branch, and any branch unreachable from a
/// root (a cycle member) is broken out and printed as a solo.
fn plan_sections(metas: &[SectionMeta]) -> Vec<Planned> {
    // The managed branches, by input index, and the set of their names.
    let managed: Vec<usize> = (0..metas.len()).filter(|&i| metas[i].managed).collect();
    let managed_names: HashSet<&str> = managed.iter().map(|&i| metas[i].name).collect();

    // Direct children of each managed branch, keyed by the parent's name and
    // sorted by the child's name for a deterministic order.
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    for &i in &managed {
        if let Some(parent) = metas[i].parent {
            if managed_names.contains(parent) {
                children.entry(parent).or_default().push(i);
            }
        }
    }
    for kids in children.values_mut() {
        kids.sort_by_key(|&i| metas[i].name);
    }

    // Stack roots: managed branches with no recorded parent, or whose recorded
    // parent has no managed worktree.
    let mut roots: Vec<usize> = managed
        .iter()
        .filter(|&&i| match metas[i].parent {
            None => true,
            Some(parent) => !managed_names.contains(parent),
        })
        .copied()
        .collect();
    roots.sort_by_key(|&i| metas[i].name);

    // Reachability from the roots, to break cycles: a branch whose recorded
    // parents never land on a root is in a cycle and must be printed some
    // other way.
    let mut reached = HashSet::new();
    let mut queue: Vec<usize> = roots.clone();
    while let Some(i) = queue.pop() {
        if !reached.insert(i) {
            continue;
        }
        if let Some(kids) = children.get(metas[i].name) {
            queue.extend(kids.iter().copied());
        }
    }

    // Solos: roots with no children, branches stranded in a cycle, and detached
    // worktrees. They print first, sorted by name, with no ID.
    let mut solos: Vec<usize> = roots
        .iter()
        .filter(|&&root| !children.contains_key(metas[root].name))
        .copied()
        .collect();
    solos.extend(managed.iter().filter(|&&i| !reached.contains(&i)).copied());
    solos.extend((0..metas.len()).filter(|&i| !metas[i].managed));
    solos.sort_by_key(|&i| metas[i].name);

    let mut planned: Vec<Planned> = Vec::new();
    for index in solos {
        planned.push(Planned { index, id: None });
    }

    // Stacks: roots with children, in root order, each lettered and printed
    // depth-first. The visited set stops a cycle from recursing forever.
    let mut visited = HashSet::new();
    let mut stack = 0;
    for &root in &roots {
        if children
            .get(metas[root].name)
            .map_or(true, |kids| kids.is_empty())
        {
            // A solo root, not a stack: no ID, and it consumes no stack letter.
            continue;
        }
        stack += 1;
        plan_subtree(
            root,
            &nth_letter(stack),
            1,
            metas,
            &children,
            &mut visited,
            &mut planned,
        );
    }

    planned
}

/// Append `index`'s subtree to `planned`, depth-first. The branch prints under
/// the ID `prefix` plus `number`. A single child continues the stack by stepping
/// the number up; several children fork, each opening a lettered lineage —
/// `<id>a1`, `<id>b1`, … — numbered from 1. A branch already `visited` is
/// skipped, breaking any cycle.
fn plan_subtree(
    index: usize,
    prefix: &str,
    number: usize,
    metas: &[SectionMeta],
    children: &HashMap<&str, Vec<usize>>,
    visited: &mut HashSet<usize>,
    planned: &mut Vec<Planned>,
) {
    if !visited.insert(index) {
        return;
    }
    let id = format!("{prefix}{number}");
    planned.push(Planned {
        index,
        id: Some(id.clone()),
    });
    if let Some(kids) = children.get(metas[index].name) {
        if kids.len() == 1 {
            // A single child continues the stack: the number steps up.
            plan_subtree(
                kids[0],
                prefix,
                number + 1,
                metas,
                children,
                visited,
                planned,
            );
        } else {
            // A fork: each child opens a lettered lineage, numbered from 1.
            for (position, &kid) in kids.iter().enumerate() {
                plan_subtree(
                    kid,
                    &format!("{id}{}", nth_letter(position + 1)),
                    1,
                    metas,
                    children,
                    visited,
                    planned,
                );
            }
        }
    }
}

/// The letter label for a 1-based index: 1 → `a`, 26 → `z`, 27 → `aa`, …
fn nth_letter(index: usize) -> String {
    let mut label: Vec<char> = Vec::new();
    let mut n = index;
    while n > 0 {
        n -= 1;
        label.push((b'a' + (n % 26) as u8) as char);
        n /= 26;
    }
    label.reverse();
    label.into_iter().collect()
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

/// Ask the user which managed branch to act on, listing the branches of the
/// managed worktrees. `purpose` names the operation in the prompt and in the
/// message for having no branches — "cherry-pick onto", "reparent", or
/// "push". Returns the chosen branch, or `None` when there is no branch to
/// pick or the user cancels — both reported as "nothing to do".
fn prompt_branch(repo: &GitKeeper, purpose: &str) -> Result<Option<String>, Error> {
    let mut branches: Vec<String> = Vec::new();
    for worktree in repo.managed_worktrees()? {
        branches.push(worktree_branch(&worktree?));
    }

    if branches.is_empty() {
        println!("No branches to {purpose}. Create one first with `gitkeeper create <name>`.");
        return Ok(None);
    }

    let selection = Select::new()
        .items(branches.clone())
        .with_prompt(format!("Select the branch to {purpose}"))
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

/// Ask whether to drop a conflicting commit and continue the update: the
/// `gk update` pull's conflict handler on a terminal. `y` drops the commit;
/// `N` — also Enter, Ctrl+C, and Esc — stops the update, which fails naming
/// the conflict; `d` shows the commit's diff and the conflict hunks, then
/// asks again.
fn prompt_drop_conflict(
    repo: &git2::Repository,
    conflict: &PullConflict,
) -> Result<bool, git2::Error> {
    eprintln!(
        "rebasing {} conflicts\n  summary: {}\n  paths: {}",
        conflict.commit,
        conflict.summary,
        conflict.paths.join(", ")
    );
    let term = Term::stdout();
    loop {
        // Ctrl+C can land while the previous `d` is being shown, before the
        // next raw-mode read starts.
        if cancelled() {
            return Ok(false);
        }
        eprintln!("Drop {} and continue the update? [y/N/d]", conflict.commit);
        eprintln!("  y  drop it and continue");
        eprintln!("  N  stop the update");
        eprintln!("  d  show the conflict, then ask again");
        let key = term
            .read_key_raw()
            .map_err(|err| prompt_failed(err.into()))?;
        match key {
            Key::Char('y') | Key::Char('Y') => return Ok(true),
            Key::Char('d') | Key::Char('D') => {
                if let Err(err) = show_conflict(repo, conflict) {
                    eprintln!("cannot show the conflict: {}", err.message());
                }
            }
            Key::Enter | Key::Char('n') | Key::Char('N') | Key::CtrlC | Key::Escape => {
                return Ok(false);
            }
            // Unknown: the terminal cannot deliver keys — stop rather than
            // ask forever.
            Key::Unknown => return Ok(false),
            _ => {}
        }
    }
}

/// Print what the conflicting commit changes — its diff against its parent —
/// and where it conflicts: the marked-up hunks in the working tree.
fn show_conflict(repo: &git2::Repository, conflict: &PullConflict) -> Result<(), git2::Error> {
    let commit = repo.revparse_single(&conflict.commit)?.peel_to_commit()?;
    let new_tree = commit.tree()?;
    let diff = if commit.parent_count() == 0 {
        repo.diff_tree_to_tree(None, Some(&new_tree), None)?
    } else {
        let old_tree = commit.parent(0)?.tree()?;
        repo.diff_tree_to_tree(Some(&old_tree), Some(&new_tree), None)?
    };
    println!("--- {} {}", conflict.commit, conflict.summary);
    // git2's print invokes the callback per patch line; nothing is written
    // unless the callback writes it. Headers ('F', 'H', 'B') carry their own
    // formatting; content lines get their origin sigil.
    diff.print(git2::DiffFormat::Patch, |_delta, _hunk, line| {
        let origin = line.origin();
        let content = String::from_utf8_lossy(line.content());
        if matches!(origin, 'F' | 'H' | 'B') {
            print!("{content}");
        } else {
            // The no-newline-at-EOF sigils render as their base sigil, as in
            // git's patch output.
            let sigil = match origin {
                '=' => ' ',
                '>' => '+',
                '<' => '-',
                _ => origin,
            };
            print!("{sigil}{content}");
            if !content.ends_with('\n') {
                println!();
            }
        }
        true
    })?;
    for path in &conflict.paths {
        print_conflict_hunks(repo, path);
    }
    Ok(())
}

/// Print the conflict hunks — the marked-up region between `<<<<<<<` and
/// `>>>>>>>` — that the conflicted cherry-pick left in `path`.
fn print_conflict_hunks(repo: &git2::Repository, path: &str) {
    let Some(workdir) = repo.workdir() else {
        return;
    };
    println!("--- conflict in {path}");
    let Ok(contents) = std::fs::read_to_string(workdir.join(path)) else {
        println!("  (cannot read the file to show the conflict)");
        return;
    };
    let mut in_hunk = false;
    for line in contents.lines() {
        if line.starts_with("<<<<<<<") {
            in_hunk = true;
        }
        if in_hunk {
            println!("{line}");
        }
        if line.starts_with(">>>>>>>") {
            in_hunk = false;
        }
    }
}

/// Wrap an error in an [`Error`], so failures — interactive prompt
/// failures and CLI validation alike — report like the rest of the CLI.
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

/// The managed branches that hold no commits of their own, sorted by name:
/// the `--empty` removal targets. A branch's own commits are exactly
/// `gk-base-commit..branch`, so the branch is empty when that range is.
fn empty_branches(repo: &GitKeeper) -> Result<Vec<String>, Error> {
    let mut empty = Vec::new();
    for name in repo.managed_branches()? {
        let Some(bookmark) = repo.base_commit(&name)? else {
            continue;
        };
        let head = format!("refs/heads/{name}");
        if repo
            .commits_in_range(&bookmark.to_string(), &head)?
            .next()
            .is_none()
        {
            empty.push(name);
        }
    }
    Ok(empty)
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

/// An error the CLI reports to the user: a [`git2::Error`] rendered as its
/// plain libgit2 message.
///
/// Commands return this so their failures stand out from the data they print;
/// any [`git2::Error`] converts into it with `?` or `.into()`. defcmd prints
/// it after an `Error:` prefix, which is the marker that a failure happened.
/// [`git2::Error`]'s own `Display` appends `; class=…; code=…` trivia that
/// says nothing to the user, so the message comes from [`git2::Error::message`]
/// instead.
#[derive(Debug)]
struct Error(git2::Error);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.message())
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
    use super::{
        Note, SectionMeta, branch_notes, header, nth_letter, plan_sections, removal_order,
        reorder_selected,
    };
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
        assert_eq!(header(None, "main", &[]), "==== main ====");
        assert_eq!(
            header(None, "bar", &[Note::Dirty, Note::Ahead(1), Note::Behind(2)]),
            "==== bar [dirty, ahead 1, behind 2] ===="
        );
    }

    #[test]
    fn header_prefixes_a_stack_id_between_the_rails() {
        console::set_colors_enabled(false);
        assert_eq!(
            header(Some("a2a1"), "feat/logging", &[Note::NotPushed]),
            "==== a2a1 · feat/logging [not pushed] ===="
        );
        assert_eq!(
            header(Some("b1"), "refactor/config", &[]),
            "==== b1 · refactor/config ===="
        );
    }

    /// Run `plan_sections` over `(name, parent, managed)` triples and report the
    /// resulting `(name, id)` pairs in print order.
    fn plan(input: &[(&str, Option<&str>, bool)]) -> Vec<(String, Option<String>)> {
        let metas: Vec<SectionMeta> = input
            .iter()
            .copied()
            .map(|(name, parent, managed)| SectionMeta {
                name,
                parent,
                managed,
            })
            .collect();
        plan_sections(&metas)
            .iter()
            .map(|p| (input[p.index].0.to_string(), p.id.clone()))
            .collect()
    }

    #[test]
    fn a_stack_steps_the_number_up() {
        let planned = plan(&[
            ("fix", None, true),
            ("feat", Some("fix"), true),
            ("test", Some("feat"), true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("fix".to_string(), Some("a1".to_string())),
                ("feat".to_string(), Some("a2".to_string())),
                ("test".to_string(), Some("a3".to_string())),
            ]
        );
    }

    #[test]
    fn solos_print_before_stacks_and_carry_no_id() {
        let planned = plan(&[
            ("beta", None, true),
            ("gamma", Some("beta"), true),
            ("alpha", None, true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("alpha".to_string(), None),
                ("beta".to_string(), Some("a1".to_string())),
                ("gamma".to_string(), Some("a2".to_string())),
            ]
        );
    }

    #[test]
    fn stack_letters_skip_solos() {
        let planned = plan(&[
            ("m-stack", None, true),
            ("m-child", Some("m-stack"), true),
            ("a-solo", None, true),
            ("z-solo", None, true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("a-solo".to_string(), None),
                ("z-solo".to_string(), None),
                ("m-stack".to_string(), Some("a1".to_string())),
                ("m-child".to_string(), Some("a2".to_string())),
            ],
            "the only multi-branch stack is stack a even though two solos print before it"
        );
    }

    #[test]
    fn a_fork_letters_children_in_alphabetical_order() {
        let planned = plan(&[
            ("root", None, true),
            ("child-b", Some("root"), true),
            ("child-a", Some("root"), true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("root".to_string(), Some("a1".to_string())),
                ("child-a".to_string(), Some("a1a1".to_string())),
                ("child-b".to_string(), Some("a1b1".to_string())),
            ]
        );
    }

    #[test]
    fn detached_worktrees_print_as_solos() {
        let planned = plan(&[
            ("stackroot", None, true),
            ("stackchild", Some("stackroot"), true),
            ("detached-wt", None, false),
        ]);
        assert_eq!(
            planned,
            vec![
                ("detached-wt".to_string(), None),
                ("stackroot".to_string(), Some("a1".to_string())),
                ("stackchild".to_string(), Some("a2".to_string())),
            ]
        );
    }

    #[test]
    fn a_branch_stacked_on_an_unmanaged_parent_is_a_root() {
        let planned = plan(&[
            ("child", Some("vendor"), true),
            ("grandchild", Some("child"), true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("child".to_string(), Some("a1".to_string())),
                ("grandchild".to_string(), Some("a2".to_string())),
            ],
            "`vendor` has no managed worktree, so `child` roots its own stack"
        );
    }

    #[test]
    fn cycles_break_without_panicking_and_every_branch_prints() {
        let planned = plan(&[
            ("root", None, true),
            ("rootchild", Some("root"), true),
            ("cyc-a", Some("cyc-b"), true),
            ("cyc-b", Some("cyc-a"), true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("cyc-a".to_string(), None),
                ("cyc-b".to_string(), None),
                ("root".to_string(), Some("a1".to_string())),
                ("rootchild".to_string(), Some("a2".to_string())),
            ],
            "the cycle members are broken out as solos; the stack is unaffected"
        );
    }

    #[test]
    fn a_fork_opens_a_lettered_lineage() {
        let planned = plan(&[
            ("root", None, true),
            ("n2", Some("root"), true),
            ("n3", Some("n2"), true),
            ("n4", Some("n3"), true),
            ("fork-a", Some("n4"), true),
            ("fork-b", Some("n4"), true),
            ("b-stack", Some("fork-b"), true),
            ("b2-fork-a", Some("b-stack"), true),
            ("b2-fork-b", Some("b-stack"), true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("root".to_string(), Some("a1".to_string())),
                ("n2".to_string(), Some("a2".to_string())),
                ("n3".to_string(), Some("a3".to_string())),
                ("n4".to_string(), Some("a4".to_string())),
                ("fork-a".to_string(), Some("a4a1".to_string())),
                ("fork-b".to_string(), Some("a4b1".to_string())),
                ("b-stack".to_string(), Some("a4b2".to_string())),
                ("b2-fork-a".to_string(), Some("a4b2a1".to_string())),
                ("b2-fork-b".to_string(), Some("a4b2b1".to_string())),
            ]
        );
    }

    #[test]
    fn stacks_are_lettered_in_root_order() {
        let planned = plan(&[
            ("z-root", None, true),
            ("z-child", Some("z-root"), true),
            ("a-root", None, true),
            ("a-child", Some("a-root"), true),
        ]);
        assert_eq!(
            planned,
            vec![
                ("a-root".to_string(), Some("a1".to_string())),
                ("a-child".to_string(), Some("a2".to_string())),
                ("z-root".to_string(), Some("b1".to_string())),
                ("z-child".to_string(), Some("b2".to_string())),
            ]
        );
    }

    #[test]
    fn letter_labels_run_a_to_z_then_double() {
        assert_eq!(nth_letter(1), "a");
        assert_eq!(nth_letter(26), "z");
        assert_eq!(nth_letter(27), "aa");
        assert_eq!(nth_letter(28), "ab");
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
    fn stack_removal_orders_children_before_parents() {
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
            "a three-branch stack orders from the leaf down"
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
        let stack_parents = |name: &str| match name {
            "B" => Some("A".to_string()),
            _ => Some("main".to_string()),
        };
        assert_eq!(
            removal_order(&interleaved, stack_parents),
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
