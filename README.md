# Gitkeeper (`gk`)

Gitkeeper manages many small feature branches at once. Instead of a few long-lived branches, work
is split across short-lived ones, and `gk` keeps them organized:

- **One worktree per branch.** Each managed branch gets its own git worktree under a shared data
  dir (`<git-common-dir>/gitkeeper/<branch>`), so every branch is checked out and visible at
  the same time — no `git checkout` juggling.
- **Stacked branches.** A branch can be based on another branch instead of the default branch,
  and it remembers that parent. A branch owns only the commits on top of its parent, and the
  default branch (e.g. `main`) is treated as read-only. This is what makes **stacked PRs**
  possible: each branch opens a PR against its parent.
- **Rebuilds.** When the default branch moves, `gk update` re-cherry-picks each branch's own
  commits onto the new base — rebuilding every branch (parents first) instead of asking you to
  rebase them by hand.

The PR-facing commands talk to GitHub through the `gh` CLI.

## Prerequisites

- **git** — `gk` drives it for everything.
- **`gh`** (configured and authenticated) — needed for the PR features: `gk pr`,
  `gk cherry-pick --pr`, and the PR notes in `gk status`. Without `gh`, `gk` degrades
  gracefully — `gk status` simply omits the PR notes — but PR creation fails until `gh` is
  authenticated.

## Command reference

Run `gk <command> --help` for full help on any command.

| Command | What it does | Key flags |
|---|---|---|
| `gk` / `gk status` | Show every managed branch: its commits, plus notes for dirty / pushed / open-PR state | — |
| `gk list` | List the managed branch names, one per line | — |
| `gk create <branch>` | Create a new managed branch + worktree, based on the default branch | — |
| `gk default-branch <remote>` | Print the name the remote's `HEAD` resolves to (e.g. `origin/main`) | — |
| `gk cherry-pick [commits…]` | Cherry-pick commits from the default branch onto a managed branch; optionally create, push, and open a PR | `-b/--branch`, `-c/--create-branch`, `-s/--stack <parent>`, `-p/--push`, `--pr`, `--draft`, `--no-web`, `--stacked-prs`, `--force` |
| `gk push` | Push a managed branch to the remote (sets upstream) | `-b/--branch`, `-f/--force` (push with `--force-with-lease`) |
| `gk pr` | Push a managed branch and open a PR for it | `-b/--branch`, `--base <branch>`, `-f/--force`, `--draft`, `--no-web` |
| `gk reparent` | Re-base a stacked branch onto a new parent, then rebuild it and the branches stacked on it | `-b/--branch`, `--onto <parent>`, `--no-update`, `-p/--push`, `-f/--force` |
| `gk update [branches…]` | Pull the default branch, then rebuild each managed branch by re-cherry-picking its commits (parents first) | `-r/--remote` (default `origin`), `-i/--interactive`, `-f/--force`, `-p/--push`, `--prune` |
| `gk rebase` | Pull the default branch with rebase + autostash (what `update` uses to move main) | `-b/--branch`, `-r/--remote` (default `origin`), `-i/--interactive` |
| `gk remove [branches…]` | Delete managed branch(es) and their worktrees | `-e/--empty` (remove all empty branches), `-f/--force` (even if unmerged or dirty) |
| `gk run-in <branch> <args…>` | Run `git <args…>` inside the branch's worktree | — |

When a command needs a branch (or `cherry-pick` needs commits) and you don't give one, `gk`
offers an interactive picker of its managed branches and commits.

### Flag details

- **`gk cherry-pick`**
  - `[commits…]` — the commits to pick; omit to pick them interactively.
  - `-b/--branch <branch>` — the branch to cherry-pick onto; omit to be prompted.
  - `-c/--create-branch` — create the branch and worktree first.
  - `-s/--stack <parent>` — base the new branch on this one (stacked PRs on GitHub).
  - `-p/--push` — push the branch to the remote.
  - `--pr` — push and open a GitHub PR.
  - `--draft` — open the PR as a draft.
  - `--no-web` — create the PR directly instead of opening it in the browser.
  - `--stacked-prs` — create a branch *and* PR for each commit, each based on the one before.
  - `--force` — force branch creation and pushing.
- **`gk pr`**
  - `--base <branch>` — the branch the PR targets; defaults to the branch it is stacked on.
  - `--no-web` — create the PR directly instead of opening it in the browser.
  - `-f/--force` and `--draft` as in `cherry-pick`.
- **`gk reparent`**
  - `--onto <parent>` — the new parent; defaults to the default branch.
  - `--no-update` — only change the parent; leave rebuilding to `gk update`.
  - `-p/--push` — push each rebuilt branch with `--force-with-lease`.
  - `-f/--force` — rebuild even if the branch has commits not on the default branch, dropping them.
- **`gk update`**
  - `[branches…]` — update only these branches; defaults to all.
  - `-i/--interactive` — review the commit list before rebasing main.
  - `--prune` — remove branches that are empty or already merged upstream instead of updating them.
- **`gk rebase`**
  - `-b/--branch <branch>` — the branch to rebase onto; defaults to the remote's default branch.
  - `-i/--interactive` — review the commit list before rebasing.

## A typical workflow

1. Work on your main branch. Commit as you go.
2. When you have something to create a PR with run `gk cherry-pick -c --pr` to create a branch and pick which commits to cherry pick onto it. This will raise a PR in github with those commits.
3. Continue working on main branch/creating more PRs as you go.
4. Once something gets merged you can run `gk update --prune` to rebase your main on the remote changes dropping any commits merged upstream. This will also update all your local branches to match. Then delete any branches that had been merged upstream.
