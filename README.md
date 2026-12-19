# gitkeeper

Work on one branch. Split off pull requests from individual commits — no
constant branch switching required.

Most git workflows push you onto a new branch for every pull request, checking it
out, switching away, coming back, checking out the next one. gitkeeper keeps you on
your main branch the whole time and cherry-picks commits onto branches on demand.

You commit your work as usual. When you want a pull request you select the commits
that belong in it, and gitkeeper creates the branch (in its own worktree), pushes
it, and opens the PR against GitHub — all from where you're sitting. The commits
stay on your main branch, so nothing leaves it. That means you can keep other
work in progress while waiting for it to be reviewed, or jump to a completely
different area to fix a bug or create a hotfix.

## Requirements

- [git](https://git-scm.com/)
- GitHub access — only if you use the PR features. `gk auth login` signs you in
  through the browser, or a personal access token in the `GITHUB_TOKEN` or
  `GH_TOKEN` environment variable works. `gk status` and basic branch
  management work without it.

## Install

Build and install from source with cargo:

```sh
cargo install --path .
```

Or, if you use Nix:

```sh
nix run . -- cherry-pick --help   # run it directly
nix build .                     # or build a release binary
```

## Concepts

- **Single branch workflow.** Everything you build on lives on your default
  branch (your "main" branch). You never switch away to make a change.
- **Branch.** A stack of commits picked off your main branch, managed entirely by
  gitkeeper. Each lives in its own `git worktree`, so you never have a dirty
  working tree just to be _on_ a branch.
- **Stacked PRs.** A stack of branches, each based on the one before and each with
  a single commit. Useful when finishing a feature needs a refactor first — raise
  the refactor in isolation, then your feature on top of it, without juggling
  worktrees.
- **Rebuild.** Because branches are built by picking commits off your main branch,
  gitkeeper can rebuild them. If you amend or reorder a commit on main, or pull new
  history, the branches follow it when you update.
- **No need to stash.** You don't need to stash pending changes just to switch tasks
  or get a quick hotfix out. Leave what you were working on, do the hotfix, then
  commit it and create a branch and PR — never needing to check out a worktree.

## The common workflow

Do all your work on your default branch. Create a branch and open a PR whenever you
need one:

```sh
# Work on your main branch as usual
git add -p
git commit

git add -p
git commit

# Pick selected commits, create a branch for them, and open a PR
gk cherry-pick --create-branch --pr

# Keep working on main
git add -p
git commit

# Open another PR
gk cherry-pick --create-branch --pr

# See what's going on
gk status

# Open a third PR
gk cherry-pick --create-branch --pr
gk status

# Pull main, then rebuild every branch on top of it
gk update
gk status
```

## Stacked PRs

Raise a series of branches, each on top of the last, as a stack of PRs:

```sh
git add -p
git commit
git add -p
git commit

gk cherry-pick --create-branch --pr --stacked
gk status
```

This is handy when you discover you need a smaller change before the bigger one. Do
the refactor, commit it, and raise it as its own PR. While that's being reviewed,
continue with the feature it enables — all from the same worktree, on your main
branch. No checking out branches, no switching away.

## Commands

### `gk cherry-pick`

Select commits from your main branch and apply them onto a branch.

This is the heart of gitkeeper. If you don't pass commits explicitly, it shows an
interactive list so you can pick which ones to include. Picking onto an existing
branch asks for the branch first and leaves out commits it already holds;
`--create-branch` asks for the new branch's name after the picks, so you see
what's available before naming it.

| Flag              | Short | Description                                                                                                                                                                              |
| ----------------- | ----- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--branch`        | `-b`  | The branch to cherry-pick onto. Prompted for if omitted.                                                                                                                                 |
| `--remote`        | `-r`  | The remote to list commits against, base a new branch on, and push to. Defaults to the repo's default remote for the list and branch creation, and the branch's own remote for the push. |
| `--create-branch` | `-c`  | Create the branch and its worktree before the cherry-pick.                                                                                                                               |
| `--from`          | `-F`  | Base the new branch on this one, enabling stacked PRs.                                                                                                                                   |
| `--push`          | `-p`  | Push the branch to the remote.                                                                                                                                                           |
| `--pr`            |       | Push the branch and create a GitHub PR.                                                                                                                                                  |
| `--draft`         |       | Create the GitHub PR as a draft.                                                                                                                                                         |
| `--no-web`        |       | Create the PR directly instead of opening it in the browser.                                                                                                                             |
| `--stacked`       |       | Create a branch for **each** commit — `prefix-1`, `prefix-2`, and so on — each stacked on the previous one, instead of a single branch. `--branch` is the branch-name prefix.            |
| `--force`         | `-f`  | Force branch creation and pushing.                                                                                                                                                       |
| `commits`         |       | Commits to cherry-pick, e.g. the hash or range. Omitted, or `--empty`, for the interactive picker.                                                                                       |

### `gk pr`

Push an existing branch and open a GitHub PR for it.

| Flag       | Short | Description                                                            |
| ---------- | ----- | ---------------------------------------------------------------------- |
| `--branch` | `-b`  | The branch to open a PR for. Prompted for if omitted.                  |
| `--remote` | `-r`  | The remote to push the branch to. Defaults to the branch's own remote. |
| `--base`   |       | What the PR targets. Defaults to the branch the PR is stacked on.      |
| `--draft`  |       | Create the PR as a draft.                                              |
| `--no-web` |       | Create the PR directly instead of opening it in the browser.           |
| `--force`  | `-f`  | Push with `--force-with-lease`.                                        |

### `gk push`

Push a gitkeeper-managed branch to the remote.

| Flag       | Short | Description                                                 |
| ---------- | ----- | ----------------------------------------------------------- |
| `--branch` | `-b`  | The branch to push. Prompted for if omitted.                |
| `--remote` | `-r`  | The remote to push to. Defaults to the branch's own remote. |
| `--force`  | `-f`  | Push with `--force-with-lease`.                             |

### `gk update`

Pull your default branch, then rebuild every gitkeeper branch by re-picking its
own commits onto its parent's new tip, so they track changes, amendments, and
merges on the default branch. Run it on your default branch. The pull fetches
with pruning, like `git fetch --prune`, so a branch deleted on the remote does
not leave a stale tracking ref behind. Commits whose changes are already on
the parent — a pull request merged, squash-merged, or rebase-merged there —
are skipped instead of being re-applied, so a branch whose work is all merged
collapses onto its parent's tip. With `--prune`, a branch that holds no
commits of its own — already empty, or emptied by the update with its work
merged upstream — is removed along with its worktree, and whatever is stacked
on it falls back to its parent; a branch that still holds commits is never
removed, and the default branch is never pruned. A branch whose rebuild fails
— a conflict, say — is reported and skipped along with anything stacked on it;
the rest still update.

| Flag            | Short | Description                                                                                                                                                                                                            |
| --------------- | ----- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--remote`      | `-r`  | The remote whose default branch is updated. Defaults to the repo's default remote.                                                                                                                                     |
| `--push`        | `-p`  | Push each updated branch with `--force-with-lease`.                                                                                                                                                                    |
| `--interactive` | `-i`  | Show a list of commits to edit before rebasing main. (Not implemented yet.)                                                                                                                                            |
| `--force`       | `-f`  | Rebuild branches even if they contain commits not on main, dropping those commits.                                                                                                                                     |
| `--prune`       |       | Remove branches that hold no commits of their own — already empty, or emptied by the update with their work merged upstream. Branches still holding commits are never removed, and the default branch is never pruned. |
| `branches`      |       | Limit the update to main and these branches. Defaults to all branches.                                                                                                                                                 |

### `gk status`

Show all gitkeeper worktrees and which commits each one holds, with short notes on
whether it is uncommitted, ahead/behind its remote branch, and the state of its PR. Stacked
branches print grouped under their parents, each multi-branch stack carrying an ID (`a1`, `a2`,
`a2a1`, …) so the stacking is visible at a glance.

### `gk create`

Add a new gitkeeper-managed branch and worktree.

| Flag       | Short | Description                                                                                                                                               |
| ---------- | ----- | --------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `--from`   | `-F`  | The branch to base the new one on: the local branch of that name if it exists, otherwise the branch of the same name on `--remote` or the default remote. |
| `--remote` | `-r`  | The remote whose default branch is the base, or that `--from` resolves against. Defaults to the repo's default remote.                                    |
| `--force`  | `-f`  | Recreate the branch and worktree if they already exist.                                                                                                   |
| `branch`   |       | The name of the branch to create.                                                                                                                         |

### `gk remove`

Remove a gitkeeper-managed branch and worktree.

| Flag       | Short | Description                                                         |
| ---------- | ----- | ------------------------------------------------------------------- |
| `--empty`  | `-e`  | Remove all empty branches and worktrees.                            |
| `--force`  | `-f`  | Delete even if the branch has unmerged commits or a dirty worktree. |
| `branches` |       | Specific branches to remove.                                        |

### `gk reparent`

Change the branch a stacked branch is based on, then rebuild it and the branches
stacked on top.

| Flag          | Short | Description                                                                       |
| ------------- | ----- | --------------------------------------------------------------------------------- |
| `--branch`    | `-b`  | The stacked branch to reparent. Prompted for if omitted.                          |
| `--remote`    | `-r`  | The remote to push the rebuilt branches to. Defaults to each branch's own remote. |
| `--onto`      |       | The new parent branch. Defaults to the default branch.                            |
| `--no-update` |       | Only change the parent, leaving the rebuild to `gk update`.                       |
| `--push`      | `-p`  | Push each rebuilt branch with `--force-with-lease`.                               |
| `--force`     | `-f`  | Rebuild even if the branch has commits not on main, dropping them.                |

### `gk run-in`

Run a command inside the worktree of a specific branch — handy for running
tests or linters against a branch's checkout. The first word is the command,
so a git command names it explicitly. The words after it are passed through
as they are, so the command's own flags need no `--`:

```sh
gk run-in my-feature git log --oneline -5
gk run-in my-feature cargo test
```

## Managing branches

Every branch gitkeeper creates lives in its own worktree inside the repository's
`.git/gitkeeper/` directory. This allows various git commands to work on branches
that would normally require the worktree to be checked out. There's no need to switch
to these worktrees yourself, since `gk` runs the commands inside them as needed.

- **Pick, don't edit.** A branch's history is rebuilt by re-picking its own
  commits onto its parent's tip, so the branch keeps its commits while picking
  up changes, amendments, and reorders on the default branch. That means
  `gk update` never drops commits you did not ask it to — unless their changes
  are already on the parent, as with a squash- or rebase-merged pull request,
  in which case they are skipped.
- **Safety.** `gk remove` won't delete a branch with uncommitted changes. Use
  `--force` when you mean it.

## Frequently asked questions

**Do I need to checkout branches?**
No. Work entirely on your main branch. gitkeeper owns the branches and their
worktrees for you.

**Can I commit directly on my main branch?**
Yes. Main is just your normal working branch. `gk` never moves it out from under
you; it only picks commits _off_ it for the branches it manages.

**Can I use branches outside of gitkeeper?**
Yes, but only gitkeeper-managed worktrees are tracked and auto-detected. Run
`gk status` to see what it manages.
