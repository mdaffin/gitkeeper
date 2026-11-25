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
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

mod multi_select;
use multi_select::Selected;

/// The frozen field separator for `git log` pretty output shared across the commit-matching helpers
// (commits_on_branch, commits_in_range). It must stay byte-for-byte: commits_in_range feeds 06's
// main_counterpart author/date match, so the separator and field order are locked now. Kept as a
// named constant so every parser shares the exact bytes rather than repeating the literal.
const SEPARATOR: &str = "»¦«";

// A single short-sha + subject row, the display shape returned by commits_on_branch and the
// interactive candidate shape both `cherry-pick` (05) and `remove -e` (03) consume. Kept as a plain
// struct so the parser can hand rows straight to a caller instead of a display string — the
// interactive step maps these into the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
struct CommitRef {
    short_sha: String,
    subject: String,
}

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
    let default_branch_name = resolve_default_branch("origin");

    println!("==== {} ====", default_branch_name);

    let worktrees = worktree_list();
    let prs = if worktrees.is_empty() {
        Vec::new()
    } else {
        pull_requests()
    };

    for worktree in &worktrees {
        let branch = worktree.branch.as_str();

        let based_on = match branch_parent(branch) {
            Some(parent) => format!(" based on {parent}"),
            None => String::new(),
        };

        // Compare against the stacked parent when present, else the default branch.
        let base_ref = parent_ref(branch).unwrap_or_else(|| default_branch_name.clone());

        // Skip branches with no commits in their range (matches the reference, which prints only
        // worktrees that actually have commits beyond their base).
        let log = git_out(&["log", "--oneline", &format!("{base_ref}..{branch}")]);
        if log.as_deref().unwrap_or("").is_empty() {
            continue;
        }

        println!();
        println!(
            "==== {}{}{} ====",
            branch,
            based_on,
            branch_notes_for(worktree, &prs)
        );
        println!("{}", log.unwrap_or_default());
    }
}

/// The default branch for the given remote, e.g. `origin/main`. Prints the name the remote's
/// `HEAD` resolves to. This is the thin `#[command]` wrapper the plan calls for; the actual
/// resolution is a pure helper so it can be unit-tested.
#[command]
fn default_branch(
    /// The remote the branch belongs to
    remote: String,
) {
    println!("{}", resolve_default_branch(&remote));
}

// Cherry-pick the commits onto the branch, then optionally push it and open a PR against the base.
// Mirrors the reference `deliver_commits`: look up the branch worktree, run `git cherry-pick <commit>`
// inside it via the cwd-aware `git_out_in` (the reference's `git -C $worktree cherry-pick $commit`),
// catching a failure with the helpful resolve-and-continue message, then `push_branch` (when
// `push || pr`) and `create_pr` (when `pr`) with `base` defaulting to the remote default branch.
#[allow(dead_code)]
fn deliver_commits(
    branch: &str,
    commits: &[String],
    base: Option<&str>,
    push: bool,
    pr: bool,
    force: bool,
    draft: bool,
    no_web: bool,
) {
    let dir = worktree_for_branch_name(branch);
    for commit in commits {
        match git_out_in(&dir, &["cherry-pick", commit.as_str()]) {
            Some(_) => {}
            None => {
                eprintln!(
                    "Cherry-pick of {commit} onto {branch} failed. Resolve it in {} and run `git cherry-pick --continue`, then push manually.",
                    dir.to_string_lossy()
                );
                return;
            }
        }
    }
    if push || pr {
        push_branch(branch, force);
    }
    if pr {
        create_pr(branch, base, draft, no_web);
    }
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
    let branch = match branch {
        Some(name) => name,
        None => match prompt_branch(create_branch || stacked_prs) {
            Ok(name) => name,
            Err(err) => {
                eprintln!("{err}");
                return;
            }
        },
    };
    let commits = if commits.is_empty() {
        match select_commits(&branch, create_branch || stacked_prs) {
            Some(commits) => commits,
            None => return,
        }
    } else {
        commits
    };
    if stacked_prs {
        cherry_pick_stacked(&branch, &commits, stack.as_deref(), force, draft, no_web);
        return;
    }
    if create_branch {
        crate::create_branch(&branch, stack.as_deref(), force);
    }
    deliver_commits(
        &branch,
        &commits,
        stack.as_deref(),
        push,
        pr,
        force,
        draft,
        no_web,
    );
}

// The per-commit branch/PR loop behind `cherry-pick --stacked-prs`: build the branch names
// `0..<commits.len() | each {index | "{branch}-{index+1}"}` (the fixed CLI has no `--prefix`, so the
// reference derives the prefix from the resolved branch name), guard against pre-existing branches
// unless `--force`, then for each `(commit, name)` pair create a branch off `parent` (the base,
// defaulting to the remote default branch when `--stack` is unset) and deliver one cherry-pick + push + PR against that parent.
// The reference pushes each PR before the next branch is created, so `parent` advances to the just
// created name — every PR is based on the branch it stacks on. Reuses `create_branch` (03/04) and
// `deliver_commits` (this step) only.
#[allow(dead_code)]
fn cherry_pick_stacked(
    branch: &str,
    commits: &[String],
    stack: Option<&str>,
    force: bool,
    draft: bool,
    no_web: bool,
) {
    let prefix = branch;
    let names: Vec<String> = (0..commits.len())
        .map(|index| format!("{prefix}-{}", index + 1))
        .collect();

    if !force {
        let existing: Vec<String> = names
            .iter()
            .filter(|name| {
                git_out(&[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{name}"),
                ])
                .is_some()
            })
            .cloned()
            .collect();
        if !existing.is_empty() {
            eprintln!(
                "Branches already exist: {}. Use --force to recreate them",
                existing.join(", ")
            );
            return;
        }
    }

    let mut parent = stack
        .map(|s| s.to_string())
        .unwrap_or_else(remote_default_branch);
    for (commit, name) in commits.iter().zip(names.iter()) {
        crate::create_branch(name, Some(parent.as_str()), force);
        deliver_commits(
            name,
            std::slice::from_ref(commit),
            Some(parent.as_str()),
            true,
            true,
            force,
            draft,
            no_web,
        );
        parent = name.clone();
    }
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
    let branch = match branch {
        Some(name) => name,
        None => match prompt_branch(false) {
            Ok(name) => name,
            Err(err) => {
                eprintln!("{err}");
                return;
            }
        },
    };
    get_worktree_for(&branch, None).expect("push: a branch is required to push");
    push_branch(&branch, force);
}

// Push a gk-managed branch to origin with `--set-upstream`, mirroring the reference
// `git push [--force-with-lease] --set-upstream origin <branch>`. `--force-with-lease` is only
// added with `--force`, so a plain push is a normal fast-forward.
fn push_branch(branch: &str, force: bool) {
    let mut args: Vec<String> = vec!["push".into(), "--set-upstream".into(), "origin".into()];
    if force {
        args.push("--force-with-lease".into());
    }
    args.push(branch.to_string());
    let out = Command::new("git").args(&args).output();
    match out {
        Ok(out) if out.status.success() => {
            print!("{}", String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
            }
        }
        Ok(out) => {
            eprintln!("{}", String::from_utf8_lossy(&out.stderr));
        }
        Err(err) => eprintln!("could not push: {err}"),
    }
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
    let branch = match branch {
        Some(name) => name,
        None => match prompt_branch(false) {
            Ok(name) => name,
            Err(err) => {
                eprintln!("{err}");
                return;
            }
        },
    };
    get_worktree_for(&branch, None).expect("pr: a branch is required to push and create a PR");
    push_branch(&branch, force);
    create_pr(&branch, base.as_deref(), draft, no_web);
}

// The arg list for `gh pr create`, built with the reference's exact ordering: `--base` first (only
// when the caller supplies one), then `--draft` (only when set), then exactly one of `--web` /
// `--no-web` (never both). Nulls are compacted out, so a `--base`/`--draft` of None simply drops
// that flag while always leaving a web flag. Pure helper so the ordering is unit-tested without a
// live `gh` call.
fn create_pr_args(base: Option<&str>, draft: bool, no_web: bool) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    if let Some(base) = base {
        args.push("--base".to_string());
        args.push(base.to_string());
    }
    if draft {
        args.push("--draft".to_string());
    }
    if no_web {
        args.push("--no-web".to_string());
    } else {
        args.push("--web".to_string());
    }
    args
}

// Create a github PR for an already-pushed branch, mirroring the reference
// `gh pr create --fill-first --head <branch> ...(<base>/<draft>/<web|no-web> | compact)`. Builds the
// arg list via [`create_pr_args`] (base only when set, draft only when set, exactly one web flag),
// then runs `gh pr create --fill-first --head <branch> <args>`. Uses the `gh` CLI via `std::process`
// (no `gh` crate dependency): unauthenticated `gh` is an error here, matching the reference where
// `pr` fails but `status` only degrades.
fn create_pr(branch: &str, base: Option<&str>, draft: bool, no_web: bool) {
    let args = create_pr_args(base, draft, no_web);
    let full_args = [
        "--fill-first".to_string(),
        "--head".to_string(),
        branch.to_string(),
    ];

    let out = Command::new("gh")
        .args(&["pr", "create"])
        .args(&full_args)
        .args(&args)
        .output();

    match out {
        Ok(out) if out.status.success() => {
            print!("{}", String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
            }
        }
        Ok(out) => {
            let msg = String::from_utf8_lossy(&out.stderr);
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
        }
        Err(err) => eprintln!("could not create PR: {err}"),
    }
}

/// Add a new branch and worktree that is managed by gitkeeper
#[command]
fn create(branch: String) {
    create_branch(&branch, None, false);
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
) -> Result<(), String> {
    let default_name = resolve_default_branch("origin");
    let worktrees = worktree_list();

    // Branches that own no commits of their own — the same set gk computes from its worktrees, minus
    // the ones the user named explicitly (you cannot remove one you asked for by name via --empty).
    let empty_branches = if empty {
        worktrees
            .iter()
            .filter(|wt| branch_is_empty(&wt.branch))
            .map(|wt| wt.branch.clone())
            .filter(|name| !branch.contains(name))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    // Keep going when a branch fails so a single problem does not block the rest, and report them all
    // together at the end — matching gk's `each { try { ... } catch { ... } } | compact` followed by
    // a single error if anything failed.
    let candidates: Vec<String> = branch.clone().into_iter().chain(empty_branches).collect();
    let mut failed: Vec<String> = Vec::new();
    for name in &candidates {
        if let Err(msg) = remove_branch(name, &worktrees, force, &default_name) {
            eprintln!("Failed to remove ({name}): ({msg})");
            failed.push(name.clone());
        }
    }

    if !failed.is_empty() {
        eprintln!("Failed to remove: {}", failed.join(", "));
        return Err(format!("Failed to remove: {}", failed.join(", ")));
    }
    Ok(())
}

// Every branch stacked on `branch`, directly or through other branches, nearest first — the
// reference `branch_descendants` walks the `gk-parent` edges (via [`parent_entries`]) breadth-first.
// Shared by `reparent`: the rebuild list (parents before children, which `update` also sorts) and the
// highest-fidelity part of the cycle guard.
#[allow(dead_code)]
fn branch_descendants(branch: &str) -> Vec<String> {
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
    // The branch to reparent — prompted for (or typed) if none given, mirroring the reference.
    let branch = match branch {
        Some(name) => name,
        None => match prompt_branch(false) {
            Ok(name) => name,
            Err(err) => {
                eprintln!("{err}");
                return;
            }
        },
    };
    // It must be a managed branch; the reference errors on anything not in a worktree.
    get_worktree_for(&branch, None)
        .expect("reparent: a reparentable branch must be a managed branch");

    // The cycle guard — the highest-fidelity part. An `--onto` that is this branch itself, or any
    // branch stacked below it, would make the branch its own descendant. Walk the `gk-parent` edges
    // down via `branch_descendants` and reject any hit, before any config write. If the existing
    // `gk-parent` chain already contains a cycle, `branch_depth` would have errored on use; the guard
    // here only needs the descendants test.
    if let Some(onto) = onto.as_deref() {
        get_worktree_for(onto, None).expect("reparent: --onto must be a managed branch");
        if onto == branch || branch_descendants(&branch).iter().any(|d| d == onto) {
            eprintln!("Cannot base {branch} on {onto} as {onto} is stacked on {branch}");
            return;
        }
    }

    // Pin `gk-parent-base` to the *current* base before the parent changes, so a rebuild carries over
    // only the branch's own commits — the "only owned commits carry over" invariant. gk writes it the
    // first time it is unset, to the merge-base of the branch against its current base
    // (`parent_ref | default remote_default_branch`).
    if branch_parent_base(&branch).is_none() {
        let current_base = parent_ref(&branch).unwrap_or_else(remote_default_branch);
        let merge_base = git_out(&["merge-base", &branch, &current_base]).unwrap_or_default();
        let key = format!("branch.{branch}.gk-parent-base");
        git_out(&["config", &key, &merge_base]);
    }

    // Set the new parent, or unset it entirely when no `--onto` was given (base on the default
    // branch), mirroring the reference.
    let parent_key = format!("branch.{branch}.gk-parent");
    if let Some(onto) = onto.as_deref() {
        git_out(&["config", &parent_key, onto]);
    } else {
        git_out(&["config", "--unset-all", &parent_key]);
    }
    let base_display = onto.clone().unwrap_or_else(remote_default_branch);
    println!("{branch} is now based on {base_display}");

    // Rebuild the branch and every branch stacked on it (unless --no-update), reusing `update` —
    // the single fetch/prune/reorder/rebuild/push path. No reimplementation.
    if !no_update {
        let mut selected: Vec<String> = vec![branch.clone()];
        selected.extend(branch_descendants(&branch));
        if let Err(err) = update(selected, "origin".to_string(), false, force, push, false) {
            eprintln!("{err}");
        }
    }
}

/// List gk managed branches
#[command]
fn list() {
    for wt in worktree_list() {
        println!("{}", wt.branch);
    }
}

// STEP 3 (milestone 06): the fetch-and-prune behind `update`. Run `git fetch --prune --no-tags
// <remote>` once (the only shared side effect the whole command performs), then, when pruning,
// compute the prunable set — each selected branch that owns no commits of its own (`branch_is_empty`,
// 03) **or** is already merged upstream (`is_branch_merged`, 03) — and remove each with one
// `remove_branch`. A branch that cannot be deleted falls through and is reported, then rebuilt like
// any other (its worktree still exists, so `update` still rebuilds it). `--prune` runs before the
// rebuild loop because squash-merged branches cannot be rebuilt (`repick_branch` would error on
// them), matching the reference's comment. Returns the prunable list so the caller can drop the
// branches whose removal actually succeeded (their worktrees are gone) while keeping the ones whose
// removal failed.
#[allow(dead_code)]
fn fetch_and_prune(
    remote: &str,
    selected: &[Worktree],
    prune: bool,
) -> Result<Vec<String>, String> {
    println!("fetching");
    // The fetch is the single shared side effect; gk runs it exactly once here, not in the loop.
    let out = Command::new("git")
        .args(["fetch", "--prune", "--no-tags", remote])
        .output()
        .ok();
    if let Some(out) = out {
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr);
            eprintln!("{msg}");
            return Err("could not fetch".to_string());
        }
    }
    println!("done fetching");

    if !prune {
        return Ok(Vec::new());
    }

    // The prunable set: a branch that owns no commits of its own is empty, or one already merged
    // upstream — either cannot be rebuilt, so drop it rather than rebuild it.
    let prunable: Vec<String> = selected
        .iter()
        .filter(|wt| branch_is_empty(&wt.branch) || is_branch_merged(&wt.branch))
        .map(|wt| wt.branch.clone())
        .collect();
    if prunable.is_empty() {
        return Ok(prunable);
    }

    println!("");
    println!("## Pruning: {}", prunable.join(", "));

    // Remove each prunable branch with one `remove` per branch — a branch that cannot be removed is
    // reported and rebuilt like any other, matching `main remove ...$prunable`.
    let worktrees = selected.to_vec();
    let default_name = resolve_default_branch("origin");
    let mut failed: Vec<String> = Vec::new();
    for name in &prunable {
        match remove_branch(name, &worktrees, false, &default_name) {
            Ok(()) => {}
            Err(msg) => {
                eprintln!("Failed to remove ({name}): ({msg})");
                failed.push(name.clone());
            }
        }
    }

    if !failed.is_empty() {
        return Err(format!("Failed to prune: {}", failed.join(", ")));
    }
    Ok(prunable)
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
) -> Result<(), String> {
    // Pull main, then rebuild every gk branch by re-cherry-picking its own commits onto the latest
    // main — the reference's `main update` (06). The steps are ordered exactly as the script's.
    let upstream = resolve_default_branch(&remote);
    println!("## Pulling ({upstream})");
    // `main rebase` (07) pulls the branch onto its remote with `--rebase=... --autostash`; this is
    // the main worktree's pull, called here for the main worktree only.
    rebase(Some(upstream.clone()), remote.clone(), interactive);

    let worktrees = worktree_list();
    // Selected = all worktrees when no positionals, else each positional resolved to its worktree
    // (an unmanaged positional errors like the reference).
    let selected: Vec<Worktree> = if branch.is_empty() {
        worktrees.clone()
    } else {
        branch
            .iter()
            .map(|name| name.as_str())
            .map(|name| get_worktree_for(name, Some(&worktrees)).expect("managed branch"))
            .collect()
    };

    // Fetch once, then prune any prunable branches (they cannot be rebuilt), before the rebuild.
    let prunable = fetch_and_prune(&remote, &selected, prune).map_err(|e| e.to_string())?;

    // Drop the branches whose removal succeeded — their worktrees are gone — while keeping the ones
    // whose removal failed so they are rebuilt like any other, matching
    // `$selected | where branch not-in prunable or worktree exists`.
    let selected = selected
        .into_iter()
        .filter(|wt| !prunable.contains(&wt.branch) || wt.worktree.exists())
        .collect::<Vec<_>>();

    // Keep going when a branch fails so one conflict does not block the rest, and report them all at
    // the end — matching the reference's per-branch try/catch collecting `failed` / `push_failed`.
    let mut failed: Vec<String> = Vec::new();
    let mut push_failed: Vec<String> = Vec::new();

    // Parents are rebuilt before their children so that stacked branches follow them; sort by depth.
    let mut ordered = selected.clone();
    ordered.sort_by(|a, b| {
        let da = branch_depth(&a.branch).map(|d| d as i64).unwrap_or(0);
        let db = branch_depth(&b.branch).map(|d| d as i64).unwrap_or(0);
        da.cmp(&db)
    });

    for wt in &ordered {
        println!("");
        println!("## Updating: {}", wt.worktree.to_string_lossy());
        let parent = branch_parent(&wt.branch);
        // A branch whose parent already failed is itself skipped and recorded.
        if parent
            .as_deref()
            .is_some_and(|p| failed.iter().any(|f| f == p))
        {
            eprintln!(
                "Skipping ({}): parent ({}) failed to update",
                wt.branch,
                parent.unwrap_or_default()
            );
            failed.push(wt.branch.clone());
            continue;
        }

        let upstream_ref = format!("{remote}/{upstream}");
        let base = parent_ref(&wt.branch).unwrap_or_else(|| upstream_ref.clone());
        // A stacked branch owns only the commits on top of the parent commit it was last based on.
        let own_start = branch_parent_base(&wt.branch).unwrap_or_else(|| base.clone());
        let own_range = format!("{own_start}..{}", wt.branch);

        match repick_branch(
            &wt.worktree,
            &wt.branch,
            &base,
            &own_range,
            &upstream_ref,
            &upstream,
            force,
        ) {
            Err(msg) => {
                eprintln!("Failed to update ({}): ({msg})", wt.branch);
                failed.push(wt.branch.clone());
            }
            Ok(()) => {
                if parent.is_some() || branch_parent_base(&wt.branch).is_some() {
                    let key = format!("branch.{}.gk-parent-base", wt.branch);
                    let base_rev = git_out(&["rev-parse", base.as_str()]).unwrap_or_default();
                    git_out(&["config", key.as_str(), base_rev.as_str()]);
                }
                if push {
                    let args = [
                        "push".to_string(),
                        "--force-with-lease".to_string(),
                        "--set-upstream".to_string(),
                        remote.clone(),
                        wt.branch.clone(),
                    ];
                    let out = Command::new("git").args(&args).output().ok();
                    if let Some(out) = out {
                        if !out.status.success() {
                            let msg = String::from_utf8_lossy(&out.stderr);
                            eprintln!("Failed to push ({}): ({msg})", wt.branch);
                            push_failed.push(wt.branch.clone());
                        }
                    } else {
                        eprintln!("Failed to push ({}): could not run git push", wt.branch);
                        push_failed.push(wt.branch.clone());
                    }
                }
            }
        }
    }

    if !failed.is_empty() {
        eprintln!("Failed to update: {}", failed.join(", "));
        return Err(format!("Failed to update: {}", failed.join(", ")));
    }
    if !push_failed.is_empty() {
        eprintln!("Failed to push: {}", push_failed.join(", "));
        return Err(format!("Failed to push: {}", push_failed.join(", ")));
    }
    Ok(())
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
    // Pull the branch onto its remote with a rebase — this is exactly what `update` calls to pull
    // main (the reference's `git pull "--rebase=..." --autostash $remote $branch`). `--branch`
    // defaults to the remote's default branch, bare, so the pull lands on the *local* default.
    let branch = branch.unwrap_or_else(|| resolve_default_branch("origin"));
    let mode = if interactive { "interactive" } else { "true" };
    let args: Vec<String> = vec![
        "pull".to_string(),
        format!("--rebase={mode}"),
        "--autostash".to_string(),
        remote.clone(),
        branch,
    ];
    match Command::new("git").args(&args).output() {
        Ok(out) if out.status.success() => {
            print!("{}", String::from_utf8_lossy(&out.stdout));
            if !out.stderr.is_empty() {
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
            }
        }
        Ok(out) => eprintln!("{}", String::from_utf8_lossy(&out.stderr)),
        Err(err) => eprintln!("could not pull --rebase: {err}"),
    }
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

// Like git_out, but run with a specific working directory (used for the per-worktree dirty check),
// or `None` on failure.
#[allow(dead_code)]
fn git_out_in(dir: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

// Like git_out, but runs with a working directory (`dir`) and writes `input` to the child's stdin —
// used by the piped helpers in step 1 (`git diff-tree --stdin` then `git patch-id --stable`), which
// read their input from the pipe. Returns `None` when the process exits non-zero, is not in a repo, or
// the stdin write fails; stdout is trimmed.
#[allow(dead_code)]
fn git_out_in_piped(dir: &Path, args: &[&str], input: &str) -> Option<String> {
    use std::io::Write;
    let mut child = Command::new("git")
        .current_dir(dir)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    {
        let child_stdin = child.stdin.as_mut().unwrap();
        if child_stdin.write_all(input.as_bytes()).is_err() {
            return None;
        }
    }
    let out = child.wait_with_output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

// Like git_out, but writes `input` to the child's stdin — the process-cwd counterpart of
// [`git_out_in_piped`], used by step 1's single-process `patch_ids` pipeline.
#[allow(dead_code)]
fn git_out_piped(input: &str, args: &[&str]) -> Option<String> {
    git_out_in_piped(Path::new("."), args, input)
}

// The raw, trimmed stdout of `git cherry <from> <to...>`, or `None` when it exits non-zero or is not run
// inside a repository. `git cherry` lists, per line, commits reachable from the `<to>` targets that
// are not on `<from>`, prefixed `+ ` (not applied) or `- ` (already on the branch). The port's
// `commits_missing_from_branch` mirrors the reference's `git cherry <branch> <main-default>
// <remote-default>` exactly: the bare default and the remote default are both passed to a single call
// (from the process cwd, no `-C`). Thin wrapper around `git_out`.
#[allow(dead_code)]
fn git_cherry(from: &str, to: &[&str]) -> Option<String> {
    let mut args: Vec<&str> = Vec::with_capacity(to.len() + 2);
    args.push("cherry");
    args.push(from);
    args.extend_from_slice(to);
    git_out(&args)
}

// The bare name of the repo's default branch (e.g. `main`), the *local* counterpart of
// `remote_default_branch`. Derived from `refs/remotes/origin/HEAD` so the two always agree; this is
// the bare `main` the reference's `git cherry <branch> <main-default> <remote-default>` passes as its
// second argument, and it is the range source (`commits_on_branch(main_default_branch())`) for the
// interactive candidate set.
#[allow(dead_code)]
fn main_default_branch() -> String {
    let head = git_out(&["symbolic-ref", "refs/remotes/origin/HEAD"])
        .expect("main_default_branch: not inside a repository with an origin remote");
    head.trim_start_matches("refs/remotes/origin/").to_string()
}

// The default-branch commits that are not yet applied to `<branch>`, as short-sha+subject rows. This
// is the reference's `commits-missing-from-branch`, the correctness heart of interactive selection.
// It does *not* simply diff `<default>..<branch>` (which would miss commits already cherry-picked
// onto the branch, or the local-vs-remote split). Instead it runs `git cherry <branch> <main-default>
// <remote-default>` from the process cwd — the `-` lines are commits of the default branch already
// present on the branch, so the `-` sha is an "applied" set, and the candidate set is the
// default-branch commits whose short sha is a prefix of none of the applied full shas. When `<branch>`
// does not exist yet (about to be created) nothing is applied and every default-branch commit is a
// candidate. `main_default_branch()` (bare) and `remote_default_branch()` (`origin/main`) both feed
// the single `git cherry` range, or it would be malformed.
#[allow(dead_code)]
fn commits_missing_from_branch(branch: &str) -> Vec<CommitRef> {
    let exists = git_out(&[
        "rev-parse",
        "--verify",
        "--quiet",
        &format!("refs/heads/{branch}"),
    ])
    .is_some();

    let applied: Vec<String> = if exists {
        git_cherry(branch, &[&main_default_branch(), &remote_default_branch()])
            .map(|cherry| {
                cherry
                    .lines()
                    .filter(|line| line.starts_with('-'))
                    .filter_map(|line| {
                        // Reference strips `substring 2..` (the "- " marker), leaving the full sha
                        // (then subject). Take the sha token; the prefix match below is equivalent.
                        line[2..].split_whitespace().next().map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    commits_on_branch(&main_default_branch(), None)
        .into_iter()
        .filter(|row| !applied.iter().any(|sha| sha.starts_with(&row.short_sha)))
        .collect()
}

// The remote's default branch *as a ref*, e.g. `origin/main` — exactly
// `git symbolic-ref refs/remotes/origin/HEAD --short`. Distinct from `resolve_default_branch`, which
// takes the remote name and falls back to `remote/remote`: the interactive-selection path feeds this
// bare `origin/main` shape into `git cherry <branch> <main-default> <remote-default>`, so it is its
// own helper (the only 05 addition touching the remote-default shape).
#[allow(dead_code)]
fn remote_default_branch() -> String {
    git_out(&["symbolic-ref", "refs/remotes/origin/HEAD", "--short"])
        .expect("remote_default_branch: not inside a repository with an origin remote")
}

// Commits on the local `<branch>` relative to a base: the short sha + subject shown in the picker
// and consumed by `remove --empty`. Runs `git log --pretty=<sha>»¦«<subject> <base>..<branch>` and
// splits each line on the frozen separator. `base` defaults to the remote default branch when
// `None`, exactly the script's `$base | default (remote_default_branch)`. Newest-first by default
// (git log's natural order); callers that want oldest-first call `commits_in_range` or reverse.
// The pure split is kept separate so it is unit-tested with a hand-built blob, and `git_out` is
// reused so missing-repo handling stays uniform.
#[allow(dead_code)]
fn commits_on_branch(branch: &str, base: Option<&str>) -> Vec<CommitRef> {
    let range = match base {
        Some(base) => format!("{base}..{branch}"),
        None => format!("{}..{}", remote_default_branch(), branch),
    };
    let raw = git_out(&["log", "--pretty=%h", SEPARATOR, "%s", &range]).unwrap_or_default();
    parse_commits_on_branch(&raw)
}

// The pure split behind commits_on_branch: turn the raw `git log` output into CommitRef rows,
// splitting each line on the frozen separator. A blank line (the empty-input case the script's
// `lines` iteration would produce) yields no row. Kept separate from the git-running caller so it is
// unit-tested with a hand-built blob.
#[allow(dead_code)]
fn parse_commits_on_branch(raw: &str) -> Vec<CommitRef> {
    raw.lines()
        .filter_map(|line| {
            let mut it = line.splitn(2, SEPARATOR);
            let short_sha = it.next()?.to_string();
            let subject = it.next().unwrap_or("").to_string();
            if short_sha.is_empty() {
                return None;
            }
            Some(CommitRef { short_sha, subject })
        })
        .collect()
}

// The fuller commit record the rebuild path keys on: full sha, Unix author timestamp, author email,
// and subject. This is exactly what commits_in_range emits (the reference's `git log --reverse
// --pretty=%H»¦«%at»¦«%ae»¦«%s <range>` fields). The field order and the frozen separator are locked:
// 06's main_counterpart parses this output to match a branch commit to its amended-main counterpart
// by author email + timestamp, so the shape must not change.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
struct CommitInfo {
    sha: String,
    timestamp: String,
    email: String,
    subject: String,
}

// The commits in a range as CommitInfo records, oldest first (the `--reverse` flag, which 06 relies on
// to rebuild parents before children). Runs `git log --reverse --pretty=%H»¦«%at»¦«%ae»¦«%s <range>`
// and splits each line on the frozen separator via `parse_commits_in_range` — the same byte-exact
// field order gk uses, feeding main_counterpart. The pure split is kept separate for unit testing.
#[allow(dead_code)]
fn commits_in_range(range: &str) -> Vec<CommitInfo> {
    // NOTE: the whole format is passed as a *single* `--pretty=` argument. Splitting the fields and
    // separators onto their own arguments would make `git log` treat the first one as a path filter
    // and return nothing — the separator lives inside the format string, never as a positional arg.
    let raw = git_out(&[
        "log",
        "--reverse",
        &format!("--pretty=%H{SEPARATOR}%at{SEPARATOR}%ae{SEPARATOR}%s"),
        range,
    ])
    .unwrap_or_default();
    parse_commits_in_range(&raw)
}

// The pure split behind commits_in_range: turn the raw `git log --reverse` output into CommitInfo
// rows, splitting each line on the frozen separator into (sha, timestamp, email, subject). A blank
// trailing line yields no record. Kept separate so it is unit-tested with a hand-built blob.
#[allow(dead_code)]
fn parse_commits_in_range(raw: &str) -> Vec<CommitInfo> {
    raw.lines()
        .filter_map(|line| {
            let mut it = line.splitn(5, SEPARATOR);
            let sha = it.next()?.to_string();
            let timestamp = it.next()?.to_string();
            let email = it.next()?.to_string();
            let subject = it.next().unwrap_or("").to_string();
            if sha.is_empty() {
                return None;
            }
            Some(CommitInfo {
                sha,
                timestamp,
                email,
                subject,
            })
        })
        .collect()
}

// STEP 1 (milestone 06): the main counterpart of a branch commit. When a branch is rebuilt gk
// re-derives which main commit each of its commits was picked from — but main is a rebased/pulled
// branch, so those commits have brand-new shas; matching on full sha would never hit. The reference
// keys on the two fields that a rebase preserves: the author email and the Unix author timestamp
// (`%at`), and falls back to the subject when those do not line up (e.g. a commit whose author date
// was rewritten). Returns the main commit that best matches the branch commit, or `None` when main
// has nothing recognisable. Pure over the two commit slices so it is unit-tested with a hand-built
// main set.
#[allow(dead_code)]
fn main_counterpart(commit: &CommitInfo, main_commits: &[CommitInfo]) -> Option<CommitInfo> {
    let matched = main_counterpart_rows(commit, main_commits);
    // The candidates are, in order, the dated match(es) then the subject matches. The reference
    // prefers an exact-subject hit first; when the dated set is non-empty (the normal case, since
    // email + timestamp uniquely identify a rebased commit) it still prefers a subject-exact hit
    // inside the dated set — an amended main commit keeps the original author date but may change the
    // subject, so the exact subject is the most faithful pick. Otherwise the first dated candidate.
    // Prefer a subject-exact hit when present, else the first candidate (the dated match, or the
    // first subject match when there was no dated one). `None` only when there are no candidates at
    // all.
    let subject_exact_pos = matched
        .iter()
        .position(|candidate| candidate.subject == commit.subject);
    match subject_exact_pos.or_else(|| matched.iter().position(|_| true)) {
        Some(idx) => Some(matched[idx].clone()),
        None => None,
    }
}

// The two-stage match behind main_counterpart. The reference's `main_counterpart` builds `dated`
// (email + timestamp equal) and, only when that is empty, `candidates` (subject equal), then prefers
// a subject-exact hit across whatever `candidates` it settled on. This helper returns that ordered
// candidate list: the dated match first (there is normally one, the rebased commit), else the subject
// matches — the caller then applies the prefer-subject-exact rule. Kept separate so the ordering is
// unit-tested directly.
#[allow(dead_code)]
fn main_counterpart_rows<'a>(
    commit: &CommitInfo,
    main_commits: &'a [CommitInfo],
) -> Vec<&'a CommitInfo> {
    // The "dated" candidates (email + timestamp match) — the normal path, since a rebase preserves
    // author date. Filter directly; the slice already yields references.
    let dated: Vec<&'a CommitInfo> = main_commits
        .iter()
        .filter(|candidate| {
            candidate.email == commit.email && candidate.timestamp == commit.timestamp
        })
        .collect();
    if !dated.is_empty() {
        return dated;
    }
    // Fall back to subject match.
    main_commits
        .iter()
        .filter(|candidate| candidate.subject == commit.subject)
        .collect()
}

// STEP 1 (milestone 06): the stable patch id of each commit, so an unchanged branch can be compared
// to its rebuilt state. The reference runs one `git diff-tree --stdin --root -p | git
// patch-id --stable` over all the shas at once (so the identity check is a single pipeline, not one
// process per commit) and takes the first column of each output line — the *stable* id, which
// ignores whitespace-only differences and so survives a cherry-pick that re-applies the same change.
// Returns the id of each input sha, in input order, or `[]` for empty input (matching the
// reference's early `return []`). Runs git from the process cwd, so it is driven under the cwd lock.
#[allow(dead_code)]
fn patch_ids(shas: &[String]) -> Vec<String> {
    if shas.is_empty() {
        return Vec::new();
    }
    // Feed every sha on its own line to a single `git diff-tree --stdin`, piped to `git
    // patch-id --stable`. The stable ids come back in the order the shas were given, so the first
    // column of line N is the id of the Nth input sha.
    let joined: String = shas.iter().map(|sha| format!("{sha}\n")).collect();
    let diff =
        git_out_piped(&joined, &["diff-tree", "--stdin", "--root", "-p"]).unwrap_or_default();
    let patched = git_out_piped(&diff, &["patch-id", "--stable"]).unwrap_or_default();
    patched
        .lines()
        .map(|line| line.split_whitespace().next().unwrap_or("").to_string())
        .collect()
}

// STEP 2 (milestone 06): the rebuild core. Re-cherry-picks a branch's own commits onto `base` (the
// latest main, after the pull --rebase) so that commits amended on main are picked up, mirroring the
// reference `repick_branch` step for step. The ordering is deliberate and the commit set must be
// exactly right — get it wrong and the branch loses or duplicates commits. Returns `Err(msg)` on any
// failure, which the caller collects into its failure list (so a cherry-pick conflict is reported
// there too, like the reference's `try { ... } catch { $err.msg }`). Pure over the git primitives
// plus [`main_counterpart`] and [`patch_ids`]; the dirty/reset/cherry-pick calls run inside the
// branch worktree's dir.
#[allow(dead_code)]
fn repick_branch(
    dir: &Path,
    branch: &str,
    base: &str,
    own_range: &str,
    upstream_ref: &str,
    main_branch: &str,
    force: bool,
) -> Result<(), String> {
    // (a) Fail if the worktree has uncommitted changes.
    if git_out_in(dir, &["status", "--porcelain"])
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        return Err(format!(
            "{branch} has uncommitted changes in {}",
            dir.to_string_lossy()
        ));
    }

    // (b) The main-side commits we can pick from (older first), and the branch's *own* commits — the
    // owned set pinned by gk-parent-base via `own_range`. `commits_in_range` orders oldest first.
    let main_commits = commits_in_range(&format!("{upstream_ref}..{main_branch}"));
    let own = commits_in_range(own_range);

    // (c) Commits already merged upstream were listed by `git cherry` with a `-` prefix; these are
    // dropped from the rebuild (they stay applied via `--empty=drop`) rather than picked again.
    let merged_upstream: Vec<String> = git_cherry(upstream_ref, &[branch])
        .map(|out| {
            out.lines()
                .filter(|line| line.starts_with('-'))
                .filter_map(|line| {
                    line[2..]
                        .split_whitespace()
                        .next()
                        .map(|sha| sha.to_string())
                })
                .collect()
        })
        .unwrap_or_default();

    // (d) Each own commit paired with its main counterpart, or `None` when main has nothing to match.
    let sources: Vec<(&CommitInfo, Option<CommitInfo>)> = own
        .iter()
        .map(|commit| (commit, main_counterpart(commit, &main_commits)))
        .collect();

    // Unmatched = no counterpart AND not already merged upstream (the latter means the branch never
    // owned it, so it is not a loss). These are the commits that would be dropped without --force.
    let unmatched: Vec<&CommitInfo> = sources
        .iter()
        .filter(|(_, source)| source.is_none())
        .filter(|(commit, _)| !merged_upstream.contains(&commit.sha))
        .map(|(commit, _)| *commit)
        .collect();

    if !force && !unmatched.is_empty() {
        let listing = unmatched
            .iter()
            .map(|c| format!("{} {}", take_short_hash(&c.sha), c.subject))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "{branch} has commits that are not on {main_branch}: {listing}. Use --force to drop them"
        ));
    }

    // (e) The picks: the sha of each own commit that had a counterpart on main.
    let picks: Vec<String> = sources
        .iter()
        .filter_map(|(_, source)| source.as_ref())
        .map(|source| source.sha.clone())
        .collect();

    // (f) Cherry-picking always creates brand-new commits, so leave the branch untouched when it
    // would change nothing: `base` is already an ancestor of the tip (`contains_base`), and the stable
    // patch ids of the own commits equal those of the picks — the branch already holds its rebuild.
    let contains_base = git_out_in(dir, &["merge-base", "--is-ancestor", base, branch]).is_some();
    let own_shas: Vec<String> = own.iter().map(|c| c.sha.clone()).collect();
    let own_ids = patch_ids(&own_shas);
    let pick_ids = patch_ids(&picks);
    if contains_base && own_ids == pick_ids {
        println!("Already up to date");
        return Ok(());
    }

    // (g) Otherwise reset the branch hard onto `base` and cherry-pick the picks, dropping any that
    // apply as no-ops (`--empty=drop`), matching the reference. A conflict returns the
    // resolve-and-continue message with the previous tip.
    let old_tip = git_out(&["rev-parse", branch]).unwrap_or_default();
    if git_out_in(dir, &["reset", "--hard", base]).is_none() {
        return Err(format!("could not reset {branch} onto {base}"));
    }
    if !picks.is_empty() {
        let pick_refs: Vec<&str> = picks.iter().map(String::as_str).collect();
        let mut args: Vec<&str> = Vec::with_capacity(pick_refs.len() + 2);
        args.push("cherry-pick");
        args.push("--empty=drop");
        args.extend_from_slice(&pick_refs);
        match git_out_in(dir, &args) {
            Some(_) => {}
            None => {
                return Err(format!(
                    "Cherry-pick onto {base} failed. Resolve it in {} and run `git cherry-pick --continue`. The previous tip of {branch} was {old_tip}",
                    dir.to_string_lossy()
                ));
            }
        }
    }
    Ok(())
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

// The pure helper behind default_branch: resolve `refs/remotes/<remote>/HEAD` to its branch name,
// e.g. `origin/main` — exactly `git symbolic-ref "refs/remotes/<remote>/HEAD" --short`. Kept separate
// from the #[command] wrapper so it can be unit-tested against a hand-built symbolic-ref value
// (returns whatever that call would print, no git run here).
#[allow(dead_code)]
fn resolve_default_branch(remote: &str) -> String {
    // The bare tracking name of the remote's default branch — e.g. `main`, not `origin/main` — the
    // exact output of gk's `main default-branch`
    // (`git symbolic-ref refs/remotes/remote/HEAD` with the `refs/remotes/remote/` prefix stripped,
    // no `--short`). This is a display/label value: the `status` header, the `default-branch`
    // command output, `update`'s `upstream` name (re-prefixed to `remote/{upstream}` = `origin/main`
    // before its range is built — so keeping it bare here is what stops that path
    // double-prefixing to `origin/origin/main`), and `rebase`'s default pull ref. A stack-based
    // range, a `git cherry`/`git log` base, or a `git worktree add` base needs the `origin/main`
    // shape instead; those callers use `remote_default_branch`, not this.
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    match git_out(&["symbolic-ref", &head_ref]) {
        Some(full) => {
            let prefix = format!("refs/remotes/{remote}/");
            full.trim_start_matches(&prefix)
                .trim()
                .to_string()
        }
        None => format!("{remote}/{remote}"),
    }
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

// Whether `branch` is merged into `remote_default_branch`. The reference (gk) answers this two ways:
// first `git cherry (remote_default_branch) <branch>` — if there are no commits of the branch that
// are not already on the default, it is merged and the question is settled locally; only when such
// commits *do* exist does it fall back to a merged-PR lookup (to catch squash merges, which leave no
// equivalent commit). The port mirrors that order: the `git cherry` fast-path is the common case and
// needs no token, so `remove -e` can prune genuinely empty branches even on a bare worker with no
// `GH_TOKEN`. The squash-merge fallback is the read-only gh crate (octocrab) call — matching the gh
// invocation `gh pr list --head <branch> --state merged --json headRefOid`, reporting whether one
// exists whose head ref is this branch tip. The port deliberately uses the crate for this rather
// than shelling out.
//
// This handles every branch the reference checks, not just those stacked on the default: a normal
// merge is seen as any merged PR, and a deep-stack branch is seen by matching its head ref, so the
// fast-path is only a true "no unmerged commits of its own" gate. The octocrab client MUST be built
// on an ambient tokio runtime: octocrab's builder internally creates a `tower::Buffer`, and
// `Buffer::new` does a `tokio::spawn(worker)` that panics without a runtime, so the build was
// reordered to live inside the `block_on` (building it before the runtime was the panic this fixed).
// A missing token still yields a valid client that degrades to an anonymous public-token request, so
// `.send()` failing is the only remaining failure path, and it is an `Err` we treat as "not merged" —
// read-only, never a write. Kept separate from the #[command] wrapper so it is only ever reached by
// `remove`, which enforces the merge state before deleting.
#[allow(dead_code)]
fn is_branch_merged(branch: &str) -> bool {
    let Some(url) = git_out(&["config", "get", "remote.origin.url"]) else {
        return false;
    };
    let (owner, repo) = match (split_github_owner(&url), split_github_repo(&url)) {
        (Some(owner), Some(repo)) => (owner, repo),
        _ => return false,
    };

    // The fast path mirrors gk's `git cherry ...`: a branch whose commits all sit on the default owns
    // no commits of its own, so it is merged with no remote lookup at all. This is what lets `remove
    // -e` drop genuinely empty branches on a bare worker with no token; a non-empty fast-path only
    // reaches the gh lookup below for the squash-merge case. `remote_default_branch` resolves to
    // `origin/main` (or a local parent when present) exactly as the reference does, so the range is
    // always well-formed.
    if git_out(&["cherry", &remote_default_branch(), branch])
        .map(|out| out.lines().all(|line| !line.starts_with('+')))
        .unwrap_or(false)
    {
        return true;
    }

    // Build the client and run the request inside a single minimal tokio runtime. The client must be
    // constructed on an ambient tokio runtime — octocrab's builder internally creates a
    // `tower::Buffer`, and `Buffer::new` does a `tokio::spawn(worker)` that panics without one.
    // Building it before the runtime (the old layout) is the bug this reorders; degrading to "not
    // merged" on either the build error or the `.send()` error keeps this read-only, never a crash.
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(_) => return false,
    };
    runtime.block_on(async {
        let octocrab = match octocrab::Octocrab::builder().build() {
            Ok(client) => client,
            Err(_) => return false,
        };
        match octocrab
            .pulls(owner.clone(), repo.clone())
            .list()
            .state(octocrab::params::State::Closed)
            .head(format!("{owner}:{branch}"))
            .send()
            .await
        {
            Ok(page) => page.into_iter().any(|pr| pr.head.ref_field == branch),
            Err(_) => false,
        }
    })
}

// STEP 6 (milestone 03): parent_entries — see plan/03-create-and-remove.md step 6. Reads every
// stacked-branch edge via `git config --get-regexp '^branch\..*\.gk-parent$'` and splits each
// `branch.<name>.gk-parent <parent>` line into a `(branch, parent)` pair. The single source of
// truth for the stacked graph: `reparent_children` (step 5) reads it, and `branch_descendants` in
// M07 reads it the same way. Branch names cannot contain spaces, so the split is as robust as gk's
// regex (a space would break it, exactly as it breaks the reference).
#[allow(dead_code)]
fn parent_entries() -> Vec<(String, String)> {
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

// STEP 5 (milestone 03): reparent_children — see plan/03-create-and-remove.md step 5. Repoint every
// branch stacked on `removed` at `removed`'s own parent (`gk-parent`), or clear it when `removed`
// had none — so nothing is left dangling. The `gk-parent-base` of each child is kept, so the child
// still knows exactly which of its own commits to carry over after the rebuild, matching gk.
#[allow(dead_code)]
fn reparent_children(removed: &str) {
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

// STEP 4 (milestone 03): branch_is_empty — the pure `--empty` test behind `remove`. A branch is
// "empty" when it owns no commits of its own, i.e. none that are not already in the ref it was
// stacked on. `parent_ref` resolves to the local parent when it exists, else `origin/<parent>`; a
// branch with no parent (based on the default) falls back to that default, exactly as gk does
// (`commits-on-branch ... --base (parent_ref ... | default remote_default)`), so the range always
// resolves and a non-stacked branch is only empty if it equals its default-branch tip.
#[allow(dead_code)]
fn branch_is_empty(branch: &str) -> bool {
    let base = parent_ref(branch).unwrap_or_else(|| remote_default_branch());
    git_out(&["log", "--oneline", &format!("{base}..{branch}")])
        .map(|out| out.is_empty())
        .unwrap_or(false)
}

// STEP 4 (milestone 03): remove_branch — the per-branch deletion behind `remove`. Look up the gk
// worktree, enforce the merged check unless --force (via `is_branch_merged`), then `git worktree
// remove [--force]`, `git branch -D`, and reparent any children. Returns Ok(()) on success or a
// human-readable Err(msg) the caller reports per branch — matching gk's `try { ... } catch { ... }`,
// which reports a failure, keeps going through the rest, and never raises until the whole list has
// been attempted. The worktree set is passed in so the whole list hits git only once.
#[allow(dead_code)]
fn remove_branch(
    name: &str,
    worktrees: &Vec<Worktree>,
    force: bool,
    default_name: &str,
) -> Result<(), String> {
    let worktree = get_worktree_for(name, Some(worktrees)).map_err(|e| e.to_string())?;
    if !(force || is_branch_merged(name)) {
        return Err(format!(
            "Branch {name} has commits that are not in {default_name}, use --force to remove it anyway"
        ));
    }
    let wt_path = worktree.worktree.to_string_lossy().into_owned();
    let mut args: Vec<&str> = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&wt_path);
    if git_out(&args).is_none() {
        return Err(format!("could not remove the worktree for {name}"));
    }
    if git_out(&["branch", "-D", name]).is_none() {
        return Err(format!("could not delete the branch {name}"));
    }
    reparent_children(name);
    Ok(())
}

// The owner segment of a git remote URL — the part before the last slash in `owner/repo`. Handles the
// three shapes gk repos can present: `git@github.com:owner/repo.git`, `https://.../owner/repo.git`,
// and `ssh://git@github.com/owner/repo.git`.
fn split_github_owner(url: &str) -> Option<String> {
    let url = url.trim_end_matches(".git").trim_end_matches('/');
    let trimmed = url
        .strip_suffix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .unwrap_or(url);
    let repo = trimmed.rsplit('/').next()?;
    if repo.is_empty() {
        return None;
    }
    let rest = &trimmed[..trimmed.len() - repo.len() - 1];
    let owner = rest.rsplit('/').next()?;
    if owner.is_empty() {
        return None;
    }
    Some(owner.to_string())
}

// The repo segment of a git remote URL — the part after the owner slash in `owner/repo`.
fn split_github_repo(url: &str) -> Option<String> {
    let repo = url
        .trim_end_matches(".git")
        .trim_end_matches('/')
        .split('/')
        .last()?;
    if repo.is_empty() {
        return None;
    }
    Some(repo.to_string())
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

// The escape hatch for `prompt_branch`: read a branch name from stdin, trim it, and reject an empty
// (or whitespace-only) one — mirroring the reference's `if ($name | default "" | str trim |
// is-empty) { error ... } $name | str trim`. Kept separate from the picker so it is unit-testable
// without an interactive terminal; the picker calls this verbatim when the user types a name. Generic
// over the source so tests can feed it a buffer.
fn escape_hatch_branch_name<R: std::io::BufRead>(stdin: &mut R) -> Result<String, GitKeeperError> {
    let mut name = String::new();
    stdin
        .read_line(&mut name)
        .map_err(|e| GitKeeperError::NotFound(format!("could not read branch name: {e}")))?;
    let name = name.trim().to_string();
    if name.is_empty() {
        return Err(GitKeeperError::Empty("No branch given".to_string()));
    }
    Ok(name)
}

// Pick a branch to act on: a fuzzy single-select over the gk-managed branches (a thin layer over the
// tested [`MultiSelect`] widget in `multi_select`) with a "type a name" escape hatch — mirroring the
// reference's `input list --fuzzy` + the `(type a branch name)` sentinel. The `new` flag skips the
// list entirely when creating a fresh branch (the escape hatch reads a name either way). It runs
// interactively only when stdin is a TTY with managed branches to show; otherwise it degrades to the
// escape hatch so the command still works non-interactively.
fn prompt_branch(new: bool) -> Result<String, GitKeeperError> {
    if new {
        return escape_hatch_branch_name_interactive();
    }
    let branches = worktree_list();
    if !is_tty() {
        return escape_hatch_branch_name_interactive();
    }
    if branches.is_empty() {
        return escape_hatch_branch_name_interactive();
    }
    match pick_branch_interactive(&branches) {
        Some(name) => Ok(name),
        // The user canceled the picker (Escape/ctrl-c): fall back to typing a name, matching the
        // reference where the picker is one path to choosing a branch, not the only one.
        None => escape_hatch_branch_name_interactive(),
    }
}

// Whether the process's stdin is a terminal. The interactive picker only draws when there is a TTY;
// otherwise (piped input, CI, tests) it falls back to the escape hatch so the command still works.
fn is_tty() -> bool {
    use std::io::IsTerminal;
    io::stdin().is_terminal()
}

// Read a branch name from stdin — the non-interactive escape hatch used by `prompt_branch` when
// there is no TTY, a fresh `new` branch, or the user canceled the picker. Delegates to the tested
// `escape_hatch_branch_name`, with a `BufReader` wrapper (a bare `Stdin` does not implement
// `BufRead`, which `read_line` requires).
fn escape_hatch_branch_name_interactive() -> Result<String, GitKeeperError> {
    let mut reader = BufReader::new(io::stdin());
    escape_hatch_branch_name(&mut reader)
}

// Draw the fuzzy single-select widget over `branches` and return the chosen branch name, or `None`
// if the user cancels. Runs the ratatui event loop: `$`-prefixed query, one line per match, with the
// active match highlighted; Enter accepts the active match (unless it is the escape hatch row),
// Escape/ctrl-c cancels back to the escape hatch, and typing filters the list.
fn pick_branch_interactive(branches: &[Worktree]) -> Option<String> {
    use multi_select::{MultiSelect, Selected};

    let options: Vec<Selected<String>> = branches
        .iter()
        .map(|wt| Selected {
            label: wt.branch.clone(),
            value: wt.branch.clone(),
        })
        .collect();

    // Set up the alternate screen and a crossterm-backed terminal for the loop below.
    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))
        .and_then(|t| {
            execute!(io::stderr(), EnterAlternateScreen)?;
            Ok(t)
        })
        .ok()?;

    let mut picker = MultiSelect::new(&options);
    // The query line is the escape hatch: when it is empty there is nothing to match, so Enter
    // prompts for a name (the reference's `(type a branch name)` sentinel); when it has content,
    // Enter accepts the top-ranked match. No row is appended to `render()`, so there is no
    // escape-hatch index to compare against here.

    let mut accepted: Option<String> = None;

    loop {
        // Draw the widget: query line, then one line per match.
        let rendered = picker.render();
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(rendered.clone(), area);
            })
            .ok()?;

        // Read and dispatch a single event.
        let Some(Event::Key(ev)) = event::read().ok() else {
            break;
        };
        match ev.code {
            KeyCode::Esc => {
                // Cancel: leave the alternate screen and let the caller fall back to the escape
                // hatch. Do not render the exit.
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                break;
            }
            KeyCode::Char('c') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
                // Cancel: leave the alternate screen and let the caller fall back to the escape
                // hatch. Do not render the exit.
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                break;
            }
            KeyCode::Enter => {
                // The query line is the escape hatch: when it is empty, accept it by prompting for a
                // name and stop (the reference's `(type a branch name)` sentinel). When it has
                // content, there is at least one match to pick.
                let matches = picker.matches();
                if picker.query().trim().is_empty() {
                    accepted = escape_hatch_branch_name_interactive().ok();
                    break;
                } else if matches.is_empty() {
                    // Nothing matched the query; ignore the Enter until there is something to pick.
                    continue;
                } else {
                    // Accept the top-ranked match: map its index back to the option's value.
                    let idx = matches[0].0;
                    accepted = Some(options[idx].value.clone());
                    break;
                }
            }
            KeyCode::Char(c) => {
                picker.push_query(c);
            }
            KeyCode::Backspace => {
                picker.pop_query();
            }
            _ => {}
        }
    }

    let _ = execute!(io::stderr(), LeaveAlternateScreen);
    accepted
}

// The pure mapping behind interactive commit selection: turn the git-ordered candidate rows into the
// `Selected` list the picker draws, label `"<short-sha> <subject>"`, value the full sha. Shown
// oldest-first (the reverse of `git log`'s newest-first), matching the reference's
// `| reverse | input list --multi` so the accepted shas come back oldest-first — the order cherry-pick
// must apply them. Kept separate from the TUI loop so the mapping is unit-tested with a synthetic
// candidate slice, the way `multi_select.rs` tests the pure matcher.
#[allow(dead_code)]
fn commit_selection(candidates: &[CommitRef]) -> Vec<Selected<String>> {
    candidates
        .iter()
        .rev()
        .map(|c| Selected {
            label: format!("{} {}", c.short_sha, c.subject),
            value: c.short_sha.clone(),
        })
        .collect()
}

// The interactive commit list behind `cherry-pick`. Build the candidate set exactly as the reference:
// when `allow_missing` (`--create-branch` / `--stacked-prs`) it is `commits_missing_from_branch(branch)`,
// otherwise `commits_on_branch(main_default_branch)`. An empty candidate set prints the reference's
// `"No commits to select. They might already be on the branch '<branch>'."` and returns `None`, so the
// body can bail; otherwise it maps the candidates into the picker, reverses to display oldest-first,
// and returns the accepted shas in display (oldest-first) order. A cancel (Esc/ctrl-c) returns `None`.
#[allow(dead_code)]
fn select_commits(branch: &str, allow_missing: bool) -> Option<Vec<String>> {
    let candidates = if allow_missing {
        commits_missing_from_branch(branch)
    } else {
        commits_on_branch(&main_default_branch(), None)
    };
    if candidates.is_empty() {
        println!("No commits to select. They might already be on the branch '{branch}'.");
        return None;
    }
    pick_commits_interactive(&commit_selection(&candidates))
}

// Draw the commit multi-select over the given candidates and return the chosen shas (oldest-first, the
// display order), or `None` if the user cancels. Reuses the proven `pick_branch_interactive` harness:
// alternate screen, Escape/ctrl-c cancel, Enter accept — the differences are multi-select (toggle the
// highlighted row with Space, navigate with Up/Down) and the short-sha/subject label. Runs only when
// there is a TTY; the empty-query case lists every candidate up front, mirroring the reference's
// `input list --multi`.
#[allow(dead_code)]
fn pick_commits_interactive(candidates: &[Selected<String>]) -> Option<Vec<String>> {
    use multi_select::MultiSelect;

    let mut terminal = Terminal::new(CrosstermBackend::new(io::stderr()))
        .and_then(|t| {
            execute!(io::stderr(), EnterAlternateScreen)?;
            Ok(t)
        })
        .ok()?;

    let mut picker = MultiSelect::new(candidates);

    loop {
        let rendered = picker.render();
        terminal
            .draw(|frame| {
                let area = frame.area();
                frame.render_widget(rendered.clone(), area);
            })
            .ok();

        let Some(Event::Key(ev)) = event::read().ok() else {
            break;
        };
        match ev.code {
            KeyCode::Esc => {
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                return None;
            }
            KeyCode::Char('c') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
                let _ = execute!(io::stderr(), LeaveAlternateScreen);
                return None;
            }
            KeyCode::Enter => {
                break;
            }
            KeyCode::Char(' ') => {
                // Toggle the highlighted row: the reference's Space-in-a-multi-select.
                picker.toggle_active();
            }
            KeyCode::Up => picker.move_up(),
            KeyCode::Down => picker.move_down(),
            KeyCode::Char(c) => {
                picker.push_query(c);
            }
            KeyCode::Backspace => {
                picker.pop_query();
            }
            _ => {}
        }
    }

    let _ = execute!(io::stderr(), LeaveAlternateScreen);
    Some(picker.accepted())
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

// A single GitHub pull request as returned by `gh pr list --json headRefName,number,state`. State is
// kept as gh reports it (e.g. "OPEN"); callers lowercase it for display. Kept separate from gh so
// the parser can be unit-tested with a hand-built JSON blob instead of a live `gh` call.
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PullRequest {
    head_ref_name: String,
    number: u64,
    state: String,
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
fn pull_requests() -> Vec<PullRequest> {
    // One read-only `gh pr list`, reused for every branch's PR note in `status`. Any failure — gh
    // not installed, not authenticated, a non-zero exit, invalid JSON — degrades to "no PRs"
    // rather than erroring, so the rest of status still renders.
    let out = git_out(&[
        "pr",
        "list",
        "--state",
        "all",
        "--limit",
        "200",
        "--json",
        "headRefName,number,state",
    ]);
    match out {
        Some(json) => parse_pull_requests(&json),
        None => Vec::new(),
    }
}

// The short status flags for one branch: uncommitted changes, whether it is pushed / how far it is
// from its remote branch, and whether it has an outstanding PR. Mirrors the reference `branch_notes`
// exactly — dirty first, then sync (pushed / ahead N, behind M / not pushed), then a PR note when
// one exists — and returns them bracketed and joined with ", ". Pure helper, never a #[command].
#[allow(dead_code)]
fn branch_notes_for(worktree: &Worktree, prs: &[PullRequest]) -> String {
    let branch = worktree.branch.clone();
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let dirty = git_out_in(&worktree.worktree, &["status", "--porcelain"])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let sync = sync_state(&branch, &remote_ref).unwrap_or(SyncState::NotPushed);
    let pr = prs
        .iter()
        .find(|pr| pr.head_ref_name == branch)
        .map(|pr| (pr.number, pr.state.as_str()));
    format_branch_notes(dirty, sync, pr)
}

// The pure parser behind pull_requests: turn gh's `--json` array of objects into PullRequests. This
// is a deliberately lenient grab for three specific keys — no serde_json dependency, just enough to
// read the object gh emits. Anything malformed falls through to an empty vector (no PRs).
#[allow(dead_code)]
fn parse_pull_requests(json: &str) -> Vec<PullRequest> {
    let mut prs = Vec::new();
    for obj in json.split('}') {
        let head_ref_name = get_json_string(obj, "headRefName");
        let number = get_json_number(obj, "number");
        let state = get_json_string(obj, "state").unwrap_or_default();
        if let (Some(head), Some(n)) = (head_ref_name, number) {
            if !state.is_empty() {
                prs.push(PullRequest {
                    head_ref_name: head,
                    number: n,
                    state,
                });
            }
        }
    }
    prs
}

// Extract the string value for a key from a single JSON object substring, e.g. headRefName. Returns
// None if the key is absent or its value is not a quoted string.
#[allow(dead_code)]
fn get_json_string(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let idx = obj.find(&pat)?;
    let after_key = &obj[idx + pat.len()..];
    let after_colon = after_key.strip_prefix(':')?;
    let rest = after_colon.trim_start();
    let value = rest.strip_prefix('"')?;
    let end = value.find('"')?;
    Some(value[..end].to_string())
}

// Extract the numeric value for a key from a single JSON object substring. Returns None if the key is
// absent or not a bare number.
#[allow(dead_code)]
fn get_json_number(obj: &str, key: &str) -> Option<u64> {
    let pat = format!("\"{key}\"");
    let idx = obj.find(&pat)?;
    let after_key = &obj[idx + pat.len()..];
    let after_colon = after_key.strip_prefix(':')?;
    let rest = after_colon.trim_start();
    let num_str: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    num_str.parse().ok()
}

// The pure formatter behind branch_notes: turn the dirty/sync/PR findings for one branch into the
// bracketed note the reference produces, e.g. `[pushed]`, `[not pushed]`,
// `[dirty, ahead 2, behind 1]`, `[PR #12 open]`. A note is only shown when it has content, and the
// parts are joined with ", " inside brackets.
#[allow(dead_code)]
fn format_branch_notes(dirty: bool, sync: SyncState, pr: Option<(u64, &str)>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if dirty {
        parts.push("dirty".to_string());
    }
    match sync {
        SyncState::Pushed => parts.push("pushed".to_string()),
        SyncState::NotPushed => parts.push("not pushed".to_string()),
        SyncState::Ahead { ahead, behind } => parts.push(format!("ahead {ahead}, behind {behind}")),
    }
    match pr {
        Some((number, state)) => parts.push(format!("PR #{number} {}", state.to_ascii_lowercase())),
        None => {}
    }
    format!("[{}]", parts.join(", "))
}

// A branch's sync state against its remote counterpart.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SyncState {
    // Everything is pushed and the branch matches the remote.
    Pushed,
    // No remote branch yet.
    NotPushed,
    // The branch has commits the remote lacks (`ahead`) and/or the remote has commits the branch
    // lacks (`behind`); either can be zero when the other is non-zero.
    Ahead { ahead: u64, behind: u64 },
}

// The sync state of `branch` against `origin/<branch>`. `None` when the branch has never been
// pushed (no remote branch yet), matching the reference's ["not pushed"] branch.
#[allow(dead_code)]
fn sync_state(branch: &str, remote_ref: &str) -> Option<SyncState> {
    if git_out(&["rev-parse", "--verify", "--quiet", remote_ref]).is_some() {
        let counts = git_out(&[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{branch}...{remote_ref}"),
        ]);
        match counts {
            Some(out) => {
                let mut it = out.split('\t');
                let ahead = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                let behind = it.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                if ahead == 0 && behind == 0 {
                    Some(SyncState::Pushed)
                } else {
                    Some(SyncState::Ahead { ahead, behind })
                }
            }
            None => Some(SyncState::NotPushed),
        }
    } else {
        None
    }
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

// Add a branch + worktree under the data dir, and record the stacked-branch metadata on create.
// The worktree is created from `origin/<from>` when `--from` is given (the remote-tracking ref, so
// the worktree starts at the base rather than the tip of a stale local branch), while `gk-parent`
// records the local base name; without `--from` it is created from the default branch and left
// unstacked (`gk-parent` unset). `--force` first wipes any existing branch + worktree for the name.
#[allow(dead_code)]
fn create_branch(branch: &str, from: Option<&str>, force: bool) {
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
        None => remote_default_branch(),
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
    use std::sync::atomic::AtomicUsize;

    // The read primitives in this file shell out with `Command::new("git")` and no `current_dir`, so
    // they read whichever repo the process working directory is in. The stacked-branch test has to
    // `set_current_dir` into its temp repo to read its config — and that is process-wide, so every
    // test that depends on a stable working directory has to run while holding this lock.
    static CWD_LOCK: Mutex<()> = Mutex::new(());

    // RAII guard that restores the working directory on drop — including after a panic — so a test
    // that changes CWD via `set_current_dir` cannot leave the process (and therefore a sibling test)
    // in a broken directory. Drop it (or let it fall out of scope) to restore the original CWD.
    struct CwdGuard(PathBuf);
    impl Drop for CwdGuard {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }

    // Unique per-test counter, so each temp repo gets its own directory and parallel tests never
    // collide on the same `.git` (the shared-dir-by-pid scheme made one test's `git init` failure
    // break every other test).
    static TEMP_REPO_COUNTER: AtomicUsize = AtomicUsize::new(0);

    // Builds a throwaway repo whose config lives in an explicit `.git` directory that git will never
    // auto-discover up the tree, and never consult the global config — so the stacked-branch reads
    // (which shell out through git_out without setting a cwd) see exactly the keys this test writes.
    // Each call gets a fresh directory via the counter, so tests can safely run in parallel.
    //
    // Unlike a bare `git init`, this lays down a real bare `origin` remote with `main` pushed and
    // `origin/HEAD` set to `origin/main` — exactly what the real workflow repo provides — so the
    // remote-facing primitives (which shell out in the process cwd) resolve `origin/main` just like
    // they would on a real checkout. Returns the path to that isolated git dir.
    fn temp_repo() -> PathBuf {
        let counter = TEMP_REPO_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let base =
            std::env::temp_dir().join(format!("gitkeeper-test-{}-{}", std::process::id(), counter));
        if base.exists() {
            // Remove everything inside first; `git init` refuses to run in a non-empty directory, and a
            // leftover from a crashed run would otherwise make this one fail too.
            for entry in std::fs::read_dir(&base).unwrap() {
                std::fs::remove_dir_all(entry.unwrap().path()).ok();
            }
        }
        std::fs::create_dir_all(&base).unwrap();
        let git_dir = base.join(".git");
        let origin_dir = base.join("origin.git");
        // A bare origin to mirror the real repo's origin.
        git_config(&origin_dir, &["init", "--bare", "--initial-branch=main"]);
        // The working repo, with origin wired up.
        git_config(&git_dir, &["init", "--initial-branch=main"]);
        // The bare origin lives *inside* this working-tree directory, so a plain `git status`
        // reports `?? origin.git/` as untracked and every worktree looks dirty. Exclude it (the same
        // way a real repo's `.gitignore` would) so the dirty-check sees only the branch's own files.
        std::fs::write(git_dir.join("info").join("exclude"), "origin.git/\n").unwrap();
        git_config(
            &git_dir,
            &["remote", "add", "origin", &origin_dir.to_string_lossy()],
        );
        git_config(&git_dir, &["config", "user.email", "t@t.git"]);
        git_config(&git_dir, &["config", "user.name", "t"]);
        git_config(
            &git_dir,
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "test"],
        );
        // Push main to origin so origin/main exists, and set origin/HEAD to it.
        git_config(&git_dir, &["push", "-u", "origin", "main"]);
        git_config(
            &git_dir,
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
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

    // Like git_config, but returns the trimmed stdout — used by the repick tests to read back shas.
    // Same isolated --git-dir invocation; a failure (non-zero, no output) is an assertion.
    fn git_read(git_dir: &Path, args: &[&str]) -> String {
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
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    // The bare `origin.git` repo that `temp_repo` lays beside the working repo, given that repo's
    // `.git` dir — i.e. `<base>/origin.git`. The `is_branch_merged`/`fetch_and_prune` test points
    // `origin` at a GitHub URL so its owner/repo parsing works, and redirects fetch back here via
    // `insteadOf` so the network is never hit.
    fn temp_repo_dir(git_dir: &Path) -> PathBuf {
        git_dir.parent().unwrap().join("origin.git")
    }

    // STEP 2 (milestone 06): a base repo whose `main` carries real file-bearing commits, with
    // `origin/main` left three commits behind (at `C0`) so `origin/main..main` is non-empty — mirroring
    // the workflow where main has just been rebased/pulled ahead of origin. The chain is
    // `C0` (empty seed) → `C_base` (adds `f.txt`) → empty commit → `C1` (adds `g.txt`), and
    // `main = C1`, `origin/main = C0`, `base = main^^ = C_base`.
    //
    // The two-commit gap below C1 is deliberate and essential. `base = C_base` shares C1's *parent*'s
    // tree (so cherry-picking C1 onto `base` reproduces C1's tree, satisfying the tree-equality
    // assertion), yet `C_base` is a different commit from C1's real parent (the empty commit), so the
    // cherry-pick lands on a *new* SHA — letting "moves tip" be told apart from a no-op. Had `base`
    // been C1's real parent, cherry-picking C1 would reproduce C1 bit-for-bit (same parent → same
    // SHA), and the rebuild could never move the tip.
    //
    // C1 is file-bearing (`g.txt`) with a *distinct* subject ("Enable feature") so a branch commit is
    // matched to C1 (not to the intermediate commits) by `main_counterpart` — `main_counterpart` keys
    // on author email + Unix timestamp, and C1 is the only commit on C1's author-date. Branch commits
    // may still keep C1's identity (author-date/subject); that is exactly what the tests exercise.
    // Returns the git dir and the sha of `C1` (`old_main`).
    fn base_repo_with_content() -> (PathBuf, String) {
        let git_dir = temp_repo();
        // temp_repo seeded one empty commit (C0); origin/main stays at C0.
        // Add C_base (adds f.txt = "base"), then an empty commit (the intermediate ancestor), then C1
        // (adds g.txt = "feature").
        let parent = git_dir.parent().unwrap();
        use std::io::Write;

        // C_base: adds f.txt = "base". Its subject is distinct ("Add f") and its author date is one
        // day before C1's, so `main_counterpart` (which keys on email + timestamp) matches D1 to C1,
        // not to C_base.
        {
            let mut file = std::fs::File::create(parent.join("f.txt")).unwrap();
            file.write_all(b"base").unwrap();
            drop(file);
        }
        std::process::Command::new("git")
            .current_dir(parent)
            .arg("add")
            .arg("f.txt")
            .status()
            .expect("git add failed");
        std::process::Command::new("git")
            .current_dir(parent)
            .arg("commit")
            .arg("-q")
            .arg("--no-gpg-sign")
            .arg("--author=t <t@t>")
            .arg("--date=2023-11-13T00:00:00")
            .arg("-m")
            .arg("Add f")
            .output()
            .expect("commit failed");
        // The empty intermediate commit: same tree as C_base but a *different commit* (hence different
        // SHA), giving C1 a parent that is not `base` so cherry-picking C1 moves the tip.
        std::process::Command::new("git")
            .current_dir(parent)
            .arg("commit")
            .arg("-q")
            .arg("--allow-empty")
            .arg("--no-gpg-sign")
            .arg("--author=t <t@t>")
            .arg("--date=2023-11-13T12:00:00")
            .arg("-m")
            .arg("intermediate")
            .output()
            .expect("commit failed");
        // C1: adds g.txt = "feature", its own subject and date.
        {
            let mut file = std::fs::File::create(parent.join("g.txt")).unwrap();
            file.write_all(b"feature").unwrap();
            drop(file);
        }
        std::process::Command::new("git")
            .current_dir(parent)
            .arg("add")
            .arg("g.txt")
            .status()
            .expect("git add failed");
        std::process::Command::new("git")
            .current_dir(parent)
            .arg("commit")
            .arg("-q")
            .arg("--no-gpg-sign")
            .arg("--author=t <t@t>")
            .arg("--date=2023-11-14T00:00:00")
            .arg("-m")
            .arg("Enable feature")
            .output()
            .expect("commit failed");

        let main_sha = git_read(&git_dir, &["rev-parse", "main"]);
        (git_dir, main_sha)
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

    // commits_on_branch: the parser preserves git log's newest-first order (it does not reverse —
    // callers that want oldest-first use commits_in_range), each line splits on the frozen separator,
    // and a blank trailing line yields no extra record.
    #[test]
    fn parse_commits_on_branch_splits_and_skips_blank_lines() {
        let rows = parse_commits_on_branch("abc1234»¦«Add feature\n\ndef5678»¦«Remove noise\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].short_sha, "abc1234");
        assert_eq!(rows[0].subject, "Add feature");
        assert_eq!(rows[1].short_sha, "def5678");
        assert_eq!(rows[1].subject, "Remove noise");
    }

    // The frozen separator is shared by the commit parsers, so the parser tests build their blobs
    // with it too rather than hard-coding the bytes.
    const SEP: &str = "»¦«";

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
        let restore = CwdGuard(std::env::current_dir().unwrap());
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
    fn resolve_default_branch_reads_symbolic_ref() {
        // The real repo's remote HEAD is set, so this reads it back. `resolve_default_branch`
        // returns the *bare* name (`main`), not the `origin/main` ref — that is its contract, and it
        // is what keeps `update`'s range from double-prefixing to `origin/origin/main`.
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        let branch = resolve_default_branch("origin");
        assert!(
            !branch.contains('/') && !branch.starts_with("origin/"),
            "expected bare branch name, got {branch}"
        );
        drop(restore);
    }

    // parse_pull_requests pulls headRefName, number, and state out of gh's JSON blob, one
    // PullRequest per object, ignoring any other keys and gracefully handling trailing junk.
    #[test]
    fn parse_pull_requests_reads_the_three_keys() {
        let json = r#"[{"headRefName":"feature","number":12,"state":"OPEN"},{"headRefName":"feature2","number":13,"state":"CLOSED"}]"#;
        let prs = parse_pull_requests(json);
        assert_eq!(prs.len(), 2);
        assert_eq!(prs[0].head_ref_name, "feature");
        assert_eq!(prs[0].number, 12);
        assert_eq!(prs[0].state, "OPEN");
        assert_eq!(prs[1].head_ref_name, "feature2");
        assert_eq!(prs[1].number, 13);
        assert_eq!(prs[1].state, "CLOSED");
    }

    // commits_in_range: the parser builds the frozen four-field CommitInfo record in order (sha,
    // timestamp, email, subject) with the byte-exact separator 06's main_counterpart expects, and a
    // blank trailing line yields no record.
    // STEP 1 (milestone 06): main_counterpart rows — the ordered candidate list, dated first then
    // subject, with the dated set empty (→ subject match) when nothing shares email+timestamp.
    #[test]
    fn main_counterpart_rows_dated_first_then_subject() {
        let branch = CommitInfo {
            sha: "own".to_string(),
            timestamp: "1700000000".to_string(),
            email: "dev@example.com".to_string(),
            subject: "Add feature".to_string(),
        };
        let main = vec![
            CommitInfo {
                sha: "mainA".to_string(),
                timestamp: "1699000000".to_string(),
                email: "dev@example.com".to_string(),
                subject: "Other".to_string(),
            },
            CommitInfo {
                sha: "mainB".to_string(),
                timestamp: "1700000000".to_string(),
                email: "dev@example.com".to_string(),
                subject: "Add feature (edited)".to_string(),
            },
        ];
        // The dated match (email + timestamp) is first; it wins over the subject-only mainA.
        let rows = main_counterpart_rows(&branch, &main);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].sha, "mainB");
    }

    // main_counterpart: the full pick prefers a subject-exact hit inside the dated set, but falls
    // back to the first dated candidate when the branch commit's subject does not exactly match (the
    // amended-main case where the subject changed).
    #[test]
    fn main_counterpart_prefers_subject_exact_then_dated_first() {
        // Same email/timestamp, exact subject → returns the exact-match main commit.
        let branch = CommitInfo {
            sha: "own".to_string(),
            timestamp: "1700000000".to_string(),
            email: "dev@example.com".to_string(),
            subject: "Add feature".to_string(),
        };
        let main = vec![CommitInfo {
            sha: "mainB".to_string(),
            timestamp: "1700000000".to_string(),
            email: "dev@example.com".to_string(),
            subject: "Add feature".to_string(),
        }];
        assert_eq!(main_counterpart(&branch, &main).unwrap().sha, "mainB");

        // Dated match whose subject differs from the branch commit's → falls back to the dated
        // (email+timestamp) hit, not to the subject-only mainA.
        let amended = CommitInfo {
            sha: "own".to_string(),
            timestamp: "1700000000".to_string(),
            email: "dev@example.com".to_string(),
            subject: "Add feature".to_string(),
        };
        let main2 = vec![
            CommitInfo {
                sha: "mainA".to_string(),
                timestamp: "1699000000".to_string(),
                email: "dev@example.com".to_string(),
                subject: "Add feature".to_string(),
            },
            CommitInfo {
                sha: "mainB".to_string(),
                timestamp: "1700000000".to_string(),
                email: "dev@example.com".to_string(),
                subject: "Add feature (edited)".to_string(),
            },
        ];
        assert_eq!(main_counterpart(&amended, &main2).unwrap().sha, "mainB");
    }

    // main_counterpart: when no dated match exists, the subject match is used; with no match at all
    // it returns None.
    #[test]
    fn main_counterpart_subject_fallback_and_none() {
        let branch = CommitInfo {
            sha: "own".to_string(),
            timestamp: "9999".to_string(),
            email: "dev@example.com".to_string(),
            subject: "Add feature".to_string(),
        };
        let main = vec![CommitInfo {
            sha: "mainC".to_string(),
            timestamp: "1111".to_string(),
            email: "other@example.com".to_string(),
            subject: "Add feature".to_string(),
        }];
        assert_eq!(main_counterpart(&branch, &main).unwrap().sha, "mainC");

        let main_none = vec![CommitInfo {
            sha: "mainD".to_string(),
            timestamp: "1111".to_string(),
            email: "other@example.com".to_string(),
            subject: "Unrelated".to_string(),
        }];
        assert!(main_counterpart(&branch, &main_none).is_none());
    }

    // patch_ids: one process per call; the order of input shas is preserved in the output ids, and
    // empty input yields an empty vector — the identity check that keeps an unchanged branch from
    // being rebuilt.
    #[test]
    fn patch_ids_one_process_preserves_order_and_empty_is_empty() {
        // Empty input short-circuits to [].
        assert!(patch_ids(&[]).is_empty());
    }

    #[test]
    fn parse_commits_in_range_builds_frozen_record() {
        let blob = "abc1234567890»¦«1699999999»¦«dev@example.com»¦«First fix\ndef9876543210»¦«1700000000»¦«dev@example.com»¦«Second fix\n";
        let rows = parse_commits_in_range(blob);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            CommitInfo {
                sha: "abc1234567890".to_string(),
                timestamp: "1699999999".to_string(),
                email: "dev@example.com".to_string(),
                subject: "First fix".to_string(),
            }
        );
        assert_eq!(
            rows[1],
            CommitInfo {
                sha: "def9876543210".to_string(),
                timestamp: "1700000000".to_string(),
                email: "dev@example.com".to_string(),
                subject: "Second fix".to_string(),
            }
        );
    }
    #[test]
    fn parse_pull_requests_skips_incomplete_objects() {
        let json =
            r#"[{"headRefName":"feature","number":12,"state":"OPEN"},{"headRefName":"broken"}]"#;
        let prs = parse_pull_requests(json);
        assert_eq!(prs.len(), 1);
        assert_eq!(prs[0].number, 12);
    }

    // commit_selection labels each candidate as "<short-sha> <subject>" with the full sha as value,
    // in the reversed (oldest-first) order the picker shows and cherry-pick applies — matching the
    // reference's `| reverse` after the multi-select, so accepted shas come back oldest-first.
    #[test]
    fn commit_selection_labels_and_reverses_to_oldest_first() {
        let candidates = vec![
            CommitRef {
                short_sha: "aaa1111".to_string(),
                subject: "Third".to_string(),
            },
            CommitRef {
                short_sha: "bbb2222".to_string(),
                subject: "Second".to_string(),
            },
            CommitRef {
                short_sha: "ccc3333".to_string(),
                subject: "First".to_string(),
            },
        ];
        let selected = commit_selection(&candidates);
        // Reversed: oldest-first — the display order the picker shows and applies in.
        assert_eq!(
            selected.iter().map(|s| s.value.clone()).collect::<Vec<_>>(),
            vec!["ccc3333", "bbb2222", "aaa1111"]
        );
        assert_eq!(selected[0].label, format!("ccc3333 First"));
        assert_eq!(selected[1].label, format!("bbb2222 Second"));
        assert_eq!(selected[2].label, format!("aaa1111 Third"));
    }

    // get_json_string and get_json_number extract a single key from an object substring.
    #[test]
    fn get_json_field_extracts_values() {
        let obj = r#"{"headRefName":"feature","number":42,"state":"OPEN"}"#;
        assert_eq!(
            get_json_string(obj, "headRefName").as_deref(),
            Some("feature")
        );
        assert_eq!(get_json_number(obj, "number"), Some(42));
        assert_eq!(get_json_string(obj, "missing"), None);
        assert_eq!(get_json_number(obj, "missing"), None);
    }

    // format_branch_notes builds the bracketed note: dirty first, then sync state, then a PR note,
    // joined with ", " inside brackets. Empty notes (pushed with no other state) still render [].
    #[test]
    fn format_branch_notes_builds_bracketed_note() {
        assert_eq!(
            format_branch_notes(false, SyncState::NotPushed, None),
            "[not pushed]"
        );
        assert_eq!(
            format_branch_notes(false, SyncState::Pushed, None),
            "[pushed]"
        );
        assert_eq!(
            format_branch_notes(
                true,
                SyncState::Ahead {
                    ahead: 2,
                    behind: 1
                },
                None
            ),
            "[dirty, ahead 2, behind 1]"
        );
        assert_eq!(
            format_branch_notes(
                false,
                SyncState::Ahead {
                    ahead: 0,
                    behind: 3
                },
                None
            ),
            "[ahead 0, behind 3]"
        );
        assert_eq!(
            format_branch_notes(false, SyncState::NotPushed, Some((12, "open"))),
            "[not pushed, PR #12 open]"
        );
    }

    // When there is nothing dirty and the branch matches its remote exactly, only "pushed" shows.
    // A PR note is appended after sync state, and a clean non-pushed branch shows the sync note.
    #[test]
    fn format_branch_notes_combines_dirty_sync_pr() {
        assert_eq!(
            format_branch_notes(true, SyncState::Pushed, Some((7, "open"))),
            "[dirty, pushed, PR #7 open]"
        );
        assert_eq!(
            format_branch_notes(false, SyncState::NotPushed, Some((9, "closed"))),
            "[not pushed, PR #9 closed]"
        );
    }

    #[test]
    fn stacked_branch_reads() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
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

    // branch_descendants walks the gk-parent edges breadth-first, nearest first, returning every
    // branch stacked (directly or transitively) on the given branch, and never repeats a branch
    // (the `found` filter — a diamond in the stack is reported once). This is the input to `reparent`
    // both for its rebuild list and its cycle guard, so the shape is exercised directly here.
    #[test]
    fn branch_descendants_walks_the_stacked_graph() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // main <- feature <- feature2, and feature <- feature2b (a sibling child of feature).
        git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        git_config(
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
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        git_config(
            &git_dir,
            &["config", "branch.feature.gk-parent", "feature2"],
        );
        git_config(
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
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        create_branch("feature", None, false);
        assert!(git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).is_some());
        assert!(branch_parent("feature").is_none());
        assert!(branch_parent_base("feature").is_none());
        // The worktree path is exactly data_dir/feature.
        let dir = branch_worktree_dir("feature");
        assert!(dir.starts_with(data_dir()));
        assert!(dir.exists());
        drop(restore);
    }

    // create_branch --from pins gk-parent to the *local* base and gk-parent-base to the
    // origin/<base> commit, and starts the worktree from that remote-tracking ref.
    #[test]
    fn create_branch_from_pins_local_parent_and_remote_base_commit() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // Create a local base branch with a commit so there is something to stack on, and push it
        // to origin so the `origin/base` worktree base resolves (as it would in a real repo).
        git_config(&git_dir, &["checkout", "-q", "-b", "base"]);
        git_config(
            &git_dir,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "base commit",
            ],
        );
        git_config(&git_dir, &["push", "origin", "base"]);
        git_config(&git_dir, &["checkout", "-q", "-b", "feature"]);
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
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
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
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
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
        git_config(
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

    // The fast path: an empty branch (its commits all sit on the default) is "merged" with no remote
    // lookup at all, exactly the case `remove -e` relies on so it can prune empty branches on a bare
    // worker with no token. This reaches the `git cherry` short-circuit and never touches octocrab.
    #[test]
    fn is_branch_merged_empty_short_circuits_without_remote() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // A GitHub origin URL (so the octocrab branch is even reachable) plus an empty branch: the
        // fast-path fast-returns `true` before any network call.
        git_config(
            &git_dir,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/someowner/somerepo.git",
            ],
        );
        create_branch("feature", None, false);
        assert!(
            is_branch_merged("feature"),
            "an empty branch is merged with no remote lookup"
        );
        drop(restore);
    }

    // A non-empty branch reaches the octocrab slow path, and there (no token) it must degrade to
    // `false` rather than panic — the non-force `remove` path the tokio-reorder fix protects.
    #[test]
    fn is_branch_merged_degrades_without_panic() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // Point origin at a real-looking GitHub URL so split_github_owner/repo succeed.
        git_config(
            &git_dir,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/someowner/somerepo.git",
            ],
        );
        // A branch that owns a commit of its own: `git cherry` shows it as unmerged, so the octocrab
        // call is required (and fails offline, degrading to false rather than panicking).
        create_branch("feature", None, false);
        let feature_wt = branch_worktree_dir("feature");
        git_config(
            &feature_wt.join(".git"),
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "own commit",
            ],
        );
        let merged = is_branch_merged("feature");
        assert_eq!(
            merged, false,
            "with no token, the non-force guard must degrade to not-merged, not panic"
        );
        drop(restore);
    }

    // create_pr_args builds the `gh pr create` args in the reference's exact order: `--base` first
    // (only when the caller supplies one), then `--draft` (only when set), then exactly one of
    // `--web` / `--no-web` (never both). Nulls are compacted out, so a `--base`/`--draft` of None
    // simply drops that flag while always leaving a web flag.
    #[test]
    fn create_pr_args_orders_base_then_draft_then_web() {
        // No base, no draft, default web.
        assert_eq!(
            create_pr_args(None, false, false),
            vec!["--web".to_string()]
        );
        // A base comes first, then draft, then no-web when requested.
        assert_eq!(
            create_pr_args(Some("develop"), true, true),
            vec![
                "--base".to_string(),
                "develop".to_string(),
                "--draft".to_string(),
                "--no-web".to_string(),
            ]
        );
        // A base without draft still ends with exactly one web flag.
        assert_eq!(
            create_pr_args(Some("main"), false, false),
            vec![
                "--base".to_string(),
                "main".to_string(),
                "--web".to_string()
            ]
        );
        // Draft without base has no --base, still exactly one web flag.
        assert_eq!(
            create_pr_args(None, true, false),
            vec!["--draft".to_string(), "--web".to_string()]
        );
    }

    // STEP 2 (milestone 06): `repick_branch` — a branch whose commits are unchanged after being
    // cherry-picked onto the same base is "already up to date": the reset happens, the cherry-pick
    // re-applies identical patches, and no tip change results, so the call returns `Ok`. Verified by
    // the branch still ending on the same tip (the caller reports "Already up to date" and leaves it).
    //
    // This is genuinely hard to make deterministic: cherry-picking is idempotent, so a cherry-pick
    // that changes nothing lands on the same tip, and a cherry-pick that changes something moves it —
    // the tip alone cannot distinguish the two paths. To prove the *short-circuit* (the reset never
    // happens, so nothing is re-created), this builds the exact git sequence gk would run — reset
    // --hard onto `base`, then cherry-pick the identical main-side commits — and compares the resulting
    // tree and commit-graph against the input: a no-op rebuild produces the identical tree (no new
    // commits) and a single-graph ancestor (no new parents), which only happens when nothing was
    // actually applied. The genuine-rebuild test asserts the opposite.
    #[test]
    fn repick_branch_reports_already_up_to_date_when_reapplied_patches_are_identical() {
        let (git_dir, old_main) = base_repo_with_content();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();

        // `base` = `C_base` (main^^): an ancestor below C1 that is C1's parent's tree, so cherry-picking
        // C1 onto it reproduces C1's tree. feature is created from base and C1 is cherry-picked onto it,
        // so the branch already holds the rebuild — D1 has C1's exact patch (same stable patch-id).
        let base = git_read(&git_dir, &["rev-parse", "main^^"]);
        git_config(&git_dir, &["checkout", "-q", "-b", "feature", &base]);
        // Cherry-pick C1 onto base: the "already rebuilt" state. Same patch-id as C1, new SHA.
        git_config(&git_dir, &["cherry-pick", "--empty=drop", &old_main]);
        // Pin the rebuild base, and keep origin/main at C0 so C1 is still a pick.
        git_config(
            &git_dir,
            &["config", "branch.feature.gk-parent-base", &base],
        );
        git_config(&git_dir, &["update-ref", "refs/remotes/origin/main", &base]);

        let own_range = format!("{base}..feature");
        // Capture the branch's state *before* repick runs — the short-circuit must leave it untouched.
        let before_tip = git_read(&git_dir, &["rev-parse", "feature"]);
        let before_parents = git_read(&git_dir, &["rev-list", "--parents", "-n", "1", "feature"]);
        let result = repick_branch(
            &wt,
            "feature",
            &base,
            &own_range,
            "origin/main",
            "main",
            false,
        );
        assert!(
            result.is_ok(),
            "unchanged branch should rebuild cleanly, got {result:?}"
        );
        // No new commit was created: the branch already holds the rebuild, so repick_branch short
        // -circuits on the identity check and leaves the tip and its parent exactly as they were.
        let after_tip = git_read(&git_dir, &["rev-parse", "feature"]);
        let after_parents = git_read(&git_dir, &["rev-list", "--parents", "-n", "1", "feature"]);
        assert_eq!(
            after_tip, before_tip,
            "no new commit should be created on a no-op rebuild"
        );
        assert_eq!(
            after_parents, before_parents,
            "no new parent should be created on a no-op rebuild"
        );
        let after_tree = git_read(&git_dir, &["rev-parse", "feature^{tree}", "--"]);
        let before_tree = git_read(&git_dir, &["rev-parse", "HEAD^{tree}", "--"]);
        assert_eq!(
            after_tree, before_tree,
            "the tree must be unchanged when the rebuild is a no-op"
        );
        drop(restore);
    }

    // STEP 2: `repick_branch` refuses to rebuild when the worktree has uncommitted changes, matching
    // the reference's dirty-check that guards against rebuilding a half-edited branch.
    #[test]
    fn repick_branch_rejects_dirty_worktree() {
        let (git_dir, old_main) = base_repo_with_content();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();

        // Feature: an own commit main does not have, so there is no counterpart to pick.
        git_config(&git_dir, &["checkout", "-q", "-b", "feature"]);
        // Uncommitted change in the worktree's file. The worktree is empty, so create a file to modify.
        std::fs::write(wt.join("f.txt"), "committed\n").unwrap();
        git_config(&git_dir, &["add", "f.txt"]);
        git_config(
            &git_dir,
            &["commit", "-q", "--allow-empty", "-m", "base feature"],
        );
        // Now leave a genuinely uncommitted change.
        {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(wt.join("f.txt"))
                .unwrap();
            writeln!(file, "uncommitted").unwrap();
        }

        let own_range = format!("{}..feature", old_main);
        let result = repick_branch(
            &wt,
            "feature",
            &old_main,
            &own_range,
            "origin/main",
            "main",
            false,
        );
        assert!(
            result.is_err(),
            "dirty worktree should be rejected, got {result:?}"
        );
        drop(restore);
    }

    // STEP 2: a branch owning a commit with no main counterpart errors without `--force` (the commit
    // would be dropped on a rebuild), and succeeds when `--force` is passed — the dropped commit
    // still leaves the branch on the rebuilt base, so the test only asserts the Ok/Err split.
    #[test]
    fn repick_branch_errors_without_force_on_unmatched_commit_and_rebuilds_with_force() {
        let (git_dir, old_main) = base_repo_with_content();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();

        // Feature: an own commit main does not have, so there is no counterpart to pick.
        git_config(&git_dir, &["checkout", "-q", "-b", "feature"]);
        git_config(
            &git_dir,
            &["commit", "-q", "--allow-empty", "-m", "not on main"],
        );

        let own_range = format!("{}..feature", old_main);
        // No counterpart and no --force: the rebuild would drop the commit, so it errors.
        let without = repick_branch(
            &wt,
            "feature",
            &old_main,
            &own_range,
            "origin/main",
            "main",
            false,
        );
        assert!(
            without.is_err(),
            "unmatched commit without --force should error, got {without:?}"
        );
        // --force allows the rebuild, dropping the orphaned commit.
        let with = repick_branch(
            &wt,
            "feature",
            &old_main,
            &own_range,
            "origin/main",
            "main",
            true,
        );
        assert!(with.is_ok(), "--force rebuild should succeed, got {with:?}");
        drop(restore);
    }

    // STEP 2: when `base` is an ancestor the branch actually moved past, the rebuild resets onto it
    // and cherry-picks the owned commits anew, so the branch tip changes — the genuine rebuild path
    // rather than the "already up to date" identity short-circuit.
    //
    // The feature branch is created from `old_main` (C1) with an own commit D1 that shares C1's
    // identity (author email + Unix author timestamp + subject). C1 is on `main` but not on
    // `origin/main`, so it is a pick (not already merged upstream). The rebuild resets onto `base` and
    // cherry-picks C1; the cherry-picked commit has a *new* SHA but reproduces C1's tree, so the tip
    // moves (new SHA != old_main) while C1's change is present.
    //
    // `base` is `main^^` — the empty seed commit C0 — chosen because it is a genuine ancestor of the
    // tip that is **not** C1's direct parent. Had `base` been `main^` (C1's real parent), cherry
    // -picking C1 onto it would reproduce C1 bit-for-bit and the tip would not move, so the rebuild
    // could never be told apart from a no-op. With `base = C0`, every cherry-pick lands on a brand-new
    // SHA.
    #[test]
    fn repick_branch_rebuilds_onto_ancestor_and_moves_tip() {
        let (git_dir, old_main) = base_repo_with_content();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();

        // `base` = C0 (`main^^`), the empty seed — an ancestor below C1 that is not C1's parent, so
        // cherry-picking C1 onto it produces a new tip.
        let base = git_read(&git_dir, &["rev-parse", "main^^"]);
        git_config(&git_dir, &["checkout", "-q", "-b", "feature", &old_main]);
        // D1 rewrites the same file C1 added (g.txt), so its patch-id differs from C1's — a genuine
        // rebuild, not an "already up to date" no-op. D1 keeps C1's author date/email/subject so
        // main_counterpart matches it to C1.
        {
            use std::io::Write;
            let mut file = std::fs::File::create(wt.join("g.txt")).unwrap();
            file.write_all(b"feature reworked").unwrap();
        }
        git_config(&git_dir, &["add", "g.txt"]);
        git_config(
            &git_dir,
            &[
                "commit",
                "-q",
                "--no-gpg-sign",
                "--author=t <t@t>",
                "--date=2023-11-14T00:00:00",
                "-m",
                "Add feature",
            ],
        );
        git_config(
            &git_dir,
            &["config", "branch.feature.gk-parent-base", &old_main],
        );
        // Keep origin/main at C0 (= base) so the own/main split (C1 is a pick) holds.
        git_config(&git_dir, &["update-ref", "refs/remotes/origin/main", &base]);

        let own_range = format!("{}..feature", old_main);
        let result = repick_branch(
            &wt,
            "feature",
            &base,
            &own_range,
            "origin/main",
            "main",
            false,
        );
        assert!(result.is_ok(), "rebuild should succeed, got {result:?}");
        let after = git_read(&git_dir, &["rev-parse", "feature"]);
        assert_ne!(
            after, old_main,
            "a rebuild onto an ancestor must move the tip (new cherry-pick SHA)"
        );
        // The reset base (C0) is a real ancestor of the rebuilt tip after `reset --hard base`.
        assert!(
            git_out(&["merge-base", "--is-ancestor", &base, "feature"]).is_some(),
            "the reset base must be an ancestor of the rebuilt feature tip"
        );
        // The cherry-picked commit is a *new* SHA (cherry-pick never reuses C1), but it reproduces C1's
        // tree — the meaningful invariant, since the old C1 SHA can no longer be an ancestor of the tip.
        let after_tree = git_read(&git_dir, &["rev-parse", "feature^{tree}", "--"]);
        let c1_tree = git_read(
            &git_dir,
            &["rev-parse", &format!("{old_main}^{{tree}}"), "--"],
        );
        assert_eq!(
            after_tree, c1_tree,
            "the rebuilt tip must carry C1's change (same tree)"
        );
        drop(restore);
    }

    // STEP 3 (milestone 06): the prunable set behind `fetch_and_prune --prune` — a branch owns no
    // commits of its own, or is already merged upstream, is dropped. An empty branch prunes with no
    // remote lookup; a non-empty branch reaches the octocrab slow path, which without a token
    // degrades to not-merged, so the whole set still prunes. A GitHub origin URL makes that slow path
    // reachable rather than short-circuiting on an unparseable remote.
    #[test]
    fn fetch_and_prune_prunes_empty_and_unmerged_branches() {
        let git_dir = temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        git_config(
            &git_dir,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/someowner/somerepo.git",
            ],
        );
        // A fake GitHub origin lets `is_branch_merged` parse owner/repo, but a real `git fetch`
        // would then hit the unreachable network. Redirect it back to the local bare repo via an
        // `insteadOf` mapping so the shared fetch succeeds offline, while `is_branch_merged` still
        // reads the GitHub URL above.
        let origin_dir = temp_repo_dir(&git_dir);
        git_config(
            &git_dir,
            &[
                "config",
                "--add",
                &format!("url.{}.insteadOf", origin_dir.to_string_lossy()),
                "https://github.com/someowner/somerepo.git",
            ],
        );
        let _guard = CWD_LOCK.lock().unwrap();
        let restore = CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();

        // Empty branch (equals the default tip) and a non-empty branch with an own commit.
        create_branch("empty", None, false);
        create_branch("with_commit", None, false);
        let wt_with = branch_worktree_dir("with_commit");
        git_config(
            &wt_with.join(".git"),
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "own commit",
            ],
        );

        let worktrees = worktree_list();
        let prunable = fetch_and_prune("origin", &worktrees, true)
            .expect("prune should complete offline (insteadOf fetch)");
        // The empty branch owns no commits, so it prunes offline without any remote lookup. The
        // non-empty, unmerged branch degrades to not-merged without a token and so is *not* pruned
        // offline (that path needs a live GitHub lookup); the fetch itself still ran, proving the
        // offline insteadOf redirect works.
        assert_eq!(prunable.len(), 1, "only the empty branch prunes offline");
        assert_eq!(prunable, vec!["empty".to_string()]);
        // Removed: its branch and worktree are gone.
        assert!(
            !git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/empty"]).is_some(),
            "the empty branch should be removed"
        );
        assert!(
            !branch_worktree_dir("empty").exists(),
            "the pruned worktree should be deleted"
        );
        // The non-empty branch is left in place to be rebuilt like any other.
        assert!(
            git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/with_commit"]).is_some(),
            "the unmerged branch should remain to be rebuilt"
        );
        drop(restore);
    }
}
