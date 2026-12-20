//! Port of the `./gk` Nushell script: every `#[command]` function is a subcommand
//! whose signature is the command line, so the CLI shape matches `gk`.
#![warn(missing_docs)]

use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::process::{Command, ExitCode};

use color_eyre::eyre::{self, ContextCompat, Report, bail};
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
                color::commit(commit.as_object().short_id()?.as_str()?),
                commit.summary()?.unwrap_or_default()
            );
        }
        Ok(())
    }

    let repo = GitKeeper::discover(".")?;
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

    // Stack layout needs the whole parent/child picture, not the worktrees'
    // iteration order.
    let mut sections: Vec<StatusSection> = Vec::new();
    for worktree in repo.managed_worktrees()? {
        let worktree = worktree?;
        let worktree_name = worktree.name()?.unwrap_or_default();
        let worktree_remote = match &remote {
            Some(remote) => remote.clone(),
            None => worktree.default_remote()?,
        };
        let branch = match worktree.branch() {
            Ok(branch) => branch.name()?.map(str::to_string),
            Err(err) if err.code() == git2::ErrorCode::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let parent = match &branch {
            Some(branch) => repo.parent(branch)?,
            None => None,
        };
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
            name: branch.clone().unwrap_or_else(|| worktree_name.to_string()),
            parent,
            managed: branch.is_some(),
            notes,
            from,
            head: format!("worktrees/{worktree_name}/HEAD"),
        });
    }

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

    // The target branch comes first when it exists: it decides which commits
    // are worth offering. A branch to create has no history to filter
    // against, so its name is asked for after the picks.
    let mut branch = branch;
    if branch.is_none() && !create_branch {
        match prompt_branch(&repo, "cherry-pick onto")? {
            Some(prompted) => branch = Some(prompted),
            None => return Ok(()),
        }
    }

    // Resolved before the picker so a target without a worktree fails before
    // any picks are made; a created branch's worktree waits until after them.
    let worktree = match &branch {
        Some(branch) if !create_branch => Some(repo.worktree_for_branch(branch)?),
        _ => None,
    };

    let commits = if commits.is_empty() {
        let list_remote = match &remote {
            Some(remote) => remote.clone(),
            None => repo.default_remote()?,
        };
        let default_branch = format!("refs/remotes/{list_remote}/HEAD");
        let mut commits: Vec<git2::Commit> = repo
            .commits_in_range(&default_branch, "HEAD")?
            .collect::<Result<Vec<_>, _>>()?;

        // A branch's own cherry-picks carry new shas, so only a
        // change-equivalent match identifies a commit it already holds.
        if let (Some(branch), false) = (&branch, create_branch) {
            let applied =
                repo.already_applied(&default_branch, "HEAD", &format!("refs/heads/{branch}"))?;
            commits.retain(|commit| !applied.contains(&commit.id().to_string()));
            if commits.is_empty() {
                println!("No commits to select. They are all already on the branch '{branch}'.");
                return Ok(());
            }
        }
        if commits.is_empty() {
            println!(
                "No commits to select. The current checkout holds none beyond {list_remote}'s default branch."
            );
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
                println!("No commits selected.");
                return Ok(());
            }
        };

        let ids = commits
            .iter()
            .map(|commit| commit.id().to_string())
            .collect::<Vec<_>>();
        reorder_selected(&ids, &selected)
    } else {
        commits
    };

    let branch = match branch {
        Some(branch) => branch,
        None => match prompt_new_branch_name()? {
            Some(branch) => branch,
            None => return Ok(()),
        },
    };
    let worktree = match worktree {
        Some(worktree) => worktree,
        None => repo.create(&branch, from.as_deref(), remote.as_deref(), force)?,
    };

    worktree.cherry_pick(&commits, true)?;

    if push {
        let push_remote = match &remote {
            Some(remote) => remote.clone(),
            None => worktree.default_remote()?,
        };
        worktree.push(&push_remote, force)?;
        let suffix = if force { " (force)" } else { "" };
        println!(
            "pushed {} to {}{suffix}",
            color::branch(&branch),
            color::remote(&push_remote)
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
    let remote = match remote {
        Some(remote) => remote,
        None => worktree.default_remote()?,
    };
    worktree.push(&remote, force)?;
    let suffix = if force { " (force)" } else { "" };
    println!(
        "pushed {} to {}{suffix}",
        color::branch(&branch),
        color::remote(&remote)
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
    let mut targets = branch;
    if empty {
        for name in empty_branches(&repo)? {
            if !targets.contains(&name) {
                targets.push(name);
            }
        }
    }
    // Read parents up front: the ordering closure below cannot propagate errors.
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
            failed.push(format!("{}: {detail}", color::branch_stderr(&name)));
        }
    }
    if !failed.is_empty() {
        return Err(err_to_error(format!(
            "{} of {} worktree(s) failed to remove:\n{}",
            failed.len(),
            targets.len(),
            failed.join("\n")
        )));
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
    cancel_update_on_ctrl_c();
    let prompt = std::io::stdin().is_terminal() && !prompt_disabled()?;
    let outcome = if prompt {
        // The handler needs its own repo handle: `repo` is borrowed
        // mutably by `update`.
        let detail_repo = git2::Repository::discover(".")?;
        let mut handler = move |conflict: &PullConflict| -> Result<bool, git2::Error> {
            prompt_drop_conflict(&detail_repo, conflict)
        };
        repo.update(remote.as_deref(), &branch, force, prune, Some(&mut handler))?
    } else {
        repo.update(remote.as_deref(), &branch, force, prune, None)?
    };

    match outcome.pull {
        PullOutcome::UpToDate => println!("already up to date"),
        PullOutcome::Updated {
            branch,
            remote,
            skipped_commits,
            dropped_commits,
        } => {
            let mut line = format!(
                "updated {} from {}/{}",
                color::branch(&branch),
                color::remote(&remote),
                color::branch(&branch)
            );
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
            println!("{line}");
        }
    }
    for name in &outcome.updated {
        println!("updated {}", color::branch(name));
    }
    for name in &outcome.up_to_date {
        println!("{} already up to date", color::branch(name));
    }
    for name in &outcome.pruned {
        println!("pruned {}", color::branch(name));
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
                    "pushed {} to {} (force)",
                    color::branch(name),
                    color::remote(&push_remote)
                ),
                Err(err) => {
                    push_failed.push(format!("{}: {}", color::branch_stderr(name), err.message()))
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
            .map(|(name, err)| format!("{}: {}", color::branch_stderr(name), err.message()))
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
        return Err(err_to_error(problems.join("\n")));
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
    // The fallback is a phrase, not a branch name, so only a recorded parent
    // gets the branch styling.
    match outcome.parent.as_deref() {
        Some(parent) => println!(
            "reparented {} onto {}",
            color::branch(&branch),
            color::branch(parent)
        ),
        None => println!(
            "reparented {} onto the default branch",
            color::branch(&branch)
        ),
    }

    // The rewrite makes the remote copies stale, so the push is a --force-with-lease.
    if push {
        for rebuilt in &outcome.rebuilt {
            let worktree = repo.worktree_for_branch(rebuilt)?;
            let push_remote = match &remote {
                Some(remote) => remote.clone(),
                None => worktree.default_remote()?,
            };
            worktree.push(&push_remote, true)?;
            println!(
                "pushed {} to {} (force)",
                color::branch(rebuilt),
                color::remote(&push_remote)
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

    // A command killed by a signal has no exit code; that counts as failure.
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
    let branch = match branch {
        Some(branch) => branch,
        None => match prompt_branch(&repo, "pr")? {
            Some(branch) => branch,
            None => return Ok(()),
        },
    };
    let worktree = repo.worktree_for_branch(&branch)?;
    let remote = match remote {
        Some(remote) => remote,
        None => worktree.default_remote()?,
    };
    let gh_repo = github::parse_remote(&worktree.remote_url(&remote)?)?;

    // The PR targets --base, else the branch's parent when it is stacked on
    // one, else the remote's default branch.
    let (base, stacked) = match &base {
        Some(base) => (base.clone(), false),
        None => match repo.parent(&branch)? {
            Some(parent) => (parent, true),
            None => (repo.default_branch(&remote)?, false),
        },
    };
    if stacked {
        // A stacked PR needs its base on GitHub: the parent branch pushed,
        // and its own PR open.
        let pushed = matches!(
            repo.worktree_for_branch(&base)?.sync_status(&remote)?,
            Some(state) if !matches!(state, BranchState::NotPushed)
        );
        if !pushed {
            return Err(err_to_error(format!(
                "the parent branch {base} is not pushed to {remote}; push it first with `gk push -b {base}`"
            )));
        }
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(err_to_error)?;
    let url = runtime.block_on(async {
        if stacked
            && !github::authorized(|crab| {
                let (gh_repo, base) = (gh_repo.clone(), base.clone());
                async move { github::has_open_pr(&crab, &gh_repo, &base).await }
            })
            .await?
        {
            bail!("the parent branch {base} has no open PR; open one first with `gk pr -b {base}`");
        }
        worktree.push(&remote, force)?;
        let suffix = if force { " (force)" } else { "" };
        println!(
            "pushed {} to {}{suffix}",
            color::branch(&branch),
            color::remote(&remote)
        );
        let (title, body) = pr_title_and_body(&repo, &branch)?;
        github::authorized(|crab| {
            let (gh_repo, branch, base, title, body) = (
                gh_repo.clone(),
                branch.clone(),
                base.clone(),
                title.clone(),
                body.clone(),
            );
            async move {
                github::open_pr(
                    &crab,
                    &gh_repo,
                    &branch,
                    &base,
                    &title,
                    body.as_deref(),
                    draft,
                )
                .await
            }
        })
        .await
    })?;
    if !no_web {
        github::open_browser(&url);
    }
    Ok(())
}

/// The PR title and body from the branch's own commits: the first commit's
/// subject titles the PR, the rest form its body, oldest first.
fn pr_title_and_body(repo: &GitKeeper, branch: &str) -> Result<(String, Option<String>), Report> {
    let head = format!("refs/heads/{branch}");
    let from = repo
        .base_commit(branch)?
        .context("the branch has no recorded base commit")?
        .to_string();
    let commits: Vec<git2::Commit> = repo
        .commits_in_range(&from, &head)?
        .collect::<std::result::Result<_, _>>()?;
    let Some(first) = commits.last() else {
        return Err(eyre::eyre!(
            "branch {branch} has no commits to open a PR for"
        ));
    };
    let title = first.summary()?.unwrap_or_default().to_string();
    let body: Vec<String> = commits[..commits.len() - 1]
        .iter()
        .rev()
        .filter_map(|commit| commit.summary().ok().flatten().map(str::to_string))
        .collect();
    let body = if body.is_empty() {
        None
    } else {
        Some(body.join("\n"))
    };
    Ok((title, body))
}

#[allow(unused)]
/// Log in to GitHub for the PR features
#[command("auth login")]
fn auth_login() -> Result<(), Error> {
    github::login()?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Note {
    /// Includes untracked files.
    Dirty,
    NotPushed,
    Pushed,
    Ahead(usize),
    Behind(usize),
}

impl Note {
    fn rendered(&self) -> String {
        let text = self.text();
        let styled = match self {
            Note::Dirty => color::red(text),
            Note::NotPushed | Note::Ahead(_) | Note::Behind(_) => color::yellow(text),
            Note::Pushed => color::green(text),
        };
        styled.to_string()
    }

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

fn header(id: Option<&str>, name: &str, notes: &[Note]) -> String {
    let prefix = match id {
        Some(id) => format!("{} · ", color::dim(id)),
        None => String::new(),
    };
    let mut header = format!("==== {prefix}{}", color::branch(name));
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

struct StatusSection {
    name: String,
    parent: Option<String>,
    managed: bool,
    notes: Vec<Note>,
    from: String,
    head: String,
}

struct SectionMeta<'a> {
    name: &'a str,
    parent: Option<&'a str>,
    managed: bool,
}

struct Planned {
    index: usize,
    id: Option<String>,
}

/// Order the status sections into stacks and solos. Stacks print depth-first
/// with lettered IDs — a single child steps the number up (`a1` → `a2`), a
/// fork opens lettered lineages (`a2a1`, `a2b1`, …) — and solos, which consume
/// no letter, print first. A `gk-parent` cycle never panics: branches
/// unreachable from a root print as solos.
fn plan_sections(metas: &[SectionMeta]) -> Vec<Planned> {
    let managed: Vec<usize> = (0..metas.len()).filter(|&i| metas[i].managed).collect();
    let managed_names: HashSet<&str> = managed.iter().map(|&i| metas[i].name).collect();

    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    for &i in &managed {
        if let Some(parent) = metas[i].parent
            && managed_names.contains(parent)
        {
            children.entry(parent).or_default().push(i);
        }
    }
    for kids in children.values_mut() {
        kids.sort_by_key(|&i| metas[i].name);
    }

    let mut roots: Vec<usize> = managed
        .iter()
        .filter(|&&i| match metas[i].parent {
            None => true,
            Some(parent) => !managed_names.contains(parent),
        })
        .copied()
        .collect();
    roots.sort_by_key(|&i| metas[i].name);

    // Reachability from the roots breaks cycles.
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

    let mut visited = HashSet::new();
    let mut stack = 0;
    for &root in &roots {
        if children
            .get(metas[root].name)
            .is_none_or(|kids| kids.is_empty())
        {
            // A solo root consumes no stack letter.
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

/// `report_push_state` notes the pushed / not-pushed states: worktrees are
/// meant to be pushed; the main branch is not, so they are noise there.
/// Ahead/behind counts are always reported, omitting the zero side.
fn branch_notes(dirty: bool, sync: Option<BranchState>, report_push_state: bool) -> Vec<Note> {
    let mut notes = Vec::new();
    if dirty {
        notes.push(Note::Dirty);
    }
    match sync {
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
        _ => {}
    }
    notes
}

/// `purpose` names the operation in the prompt. Returns the chosen branch, or
/// `None` when there is none to pick or the user cancels.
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
        // dialoguer starts with nothing highlighted, so Enter is inert until a
        // navigation key moves the selection.
        .default(0)
        .interact_opt()
        .map_err(err_to_error)?;
    match selection {
        Some(index) => Ok(Some(branches.swap_remove(index))),
        None => {
            println!("No branch selected.");
            Ok(None)
        }
    }
}

/// The checked-out branch, or the worktree name on a detached `HEAD`.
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

/// Returns `None` when the entered name is blank.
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

/// The update's conflict handler: `y` drops the commit; any other answer
/// (including Enter, Ctrl+C, and Esc) stops the update, which fails naming
/// the conflict.
fn prompt_drop_conflict(
    repo: &git2::Repository,
    conflict: &PullConflict,
) -> Result<bool, git2::Error> {
    eprintln!(
        "rebasing {} conflicts\n  summary: {}\n  paths: {}",
        color::commit_stderr(&conflict.commit),
        conflict.summary,
        conflict.paths.join(", ")
    );
    let term = Term::stdout();
    loop {
        // Ctrl+C can land between showing `d` and the next raw-mode read.
        if cancelled() {
            return Ok(false);
        }
        eprintln!(
            "Drop {} and continue the update? [y/N/d]",
            color::commit_stderr(&conflict.commit)
        );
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
            // Unknown means the terminal cannot deliver keys; stop rather than ask forever.
            Key::Unknown => return Ok(false),
            _ => {}
        }
    }
}

fn show_conflict(repo: &git2::Repository, conflict: &PullConflict) -> Result<(), git2::Error> {
    let commit = repo.revparse_single(&conflict.commit)?.peel_to_commit()?;
    let new_tree = commit.tree()?;
    let diff = if commit.parent_count() == 0 {
        repo.diff_tree_to_tree(None, Some(&new_tree), None)?
    } else {
        let old_tree = commit.parent(0)?.tree()?;
        repo.diff_tree_to_tree(Some(&old_tree), Some(&new_tree), None)?
    };
    println!(
        "--- {} {}",
        color::commit(&conflict.commit),
        conflict.summary
    );
    // git2's print writes nothing unless the callback writes it.
    diff.print(git2::DiffFormat::Patch, |_delta, _hunk, line| {
        let origin = line.origin();
        let content = String::from_utf8_lossy(line.content());
        if matches!(origin, 'F' | 'H' | 'B') {
            print!("{content}");
        } else {
            // No-newline-at-EOF sigils render as their base sigil, as in git's patch output.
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

fn err_to_error<E: std::fmt::Display>(err: E) -> Error {
    Error(eyre::eyre!("{err}"))
}

/// `selected` indexes a newest-first list; return the picked items oldest-first.
fn reorder_selected<T: Clone>(items: &[T], selected: &[usize]) -> Vec<T> {
    let mut idx = selected.to_vec();
    idx.sort_unstable();
    let mut picked = idx.iter().map(|&i| items[i].clone()).collect::<Vec<_>>();
    picked.reverse();
    picked
}

/// The managed branches with no commits of their own, sorted by name.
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

/// Order names so a child comes before its parent within the set, so the
/// child's reparenting lands while the parent still exists. A cycle
/// (pathological metadata) keeps the given order rather than panicking.
fn removal_order(names: &[String], parent_of: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut remaining: Vec<String> = names.to_vec();
    let mut ordered = Vec::new();
    while let Some(pos) = remaining.iter().position(|name| {
        !remaining
            .iter()
            .any(|other| other != name && parent_of(other).as_deref() == Some(name.as_str()))
    }) {
        ordered.push(remaining.remove(pos));
    }
    ordered.extend(remaining);
    ordered
}

/// The CLI's error: a color-eyre report, rendered through the hook defcmd's
/// `color-eyre` feature installs. A git2 failure enters as its message alone:
/// git2's `Display` appends `; class=…; code=…` trivia that says nothing to
/// the user.
struct Error(Report);

impl std::fmt::Debug for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl From<git2::Error> for Error {
    fn from(error: git2::Error) -> Self {
        Error(eyre::eyre!("{}", error.message()))
    }
}

impl From<Report> for Error {
    fn from(report: Report) -> Self {
        Error(report)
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
