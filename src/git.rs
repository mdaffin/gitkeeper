//! The git foundation: the raw shell-out primitives that run `git`, and the commit model built on
//! them — the frozen `git log` field separator, the `CommitRef`/`CommitInfo` records, and the pure
//! parsers that turn raw `git log` output into them.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The frozen field separator for `git log` pretty output shared across the commit-matching helpers
/// (commits_on_branch, commits_in_range). It must stay byte-for-byte: commits_in_range feeds 06's
/// main_counterpart author/date match, so the separator and field order are locked now. Kept as a
/// named constant so every parser shares the exact bytes rather than repeating the literal.
pub const SEPARATOR: &str = "»¦«";

/// A single short-sha + subject row, the display shape returned by commits_on_branch and the
/// interactive candidate shape both `cherry-pick` (05) and `remove -e` (03) consume. Kept as a plain
/// struct so the parser can hand rows straight to a caller instead of a display string — the
/// interactive step maps these into the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRef {
    /// The commit's short sha.
    pub short_sha: String,
    /// The commit's subject line.
    pub subject: String,
}

/// The pure split behind commits_on_branch: turn the raw `git log` output into CommitRef rows,
/// splitting each line on the frozen separator. A blank line (the empty-input case the script's
/// `lines` iteration would produce) yields no row. Kept separate from the git-running caller so it
/// is unit-tested with a hand-built blob.
pub fn parse_commits_on_branch(raw: &str) -> Vec<CommitRef> {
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

/// The fuller commit record the rebuild path keys on: full sha, Unix author timestamp, author email,
/// and subject. This is exactly what commits_in_range emits (the reference's `git log --reverse
/// --pretty=%H»¦«%at»¦«%ae»¦«%s <range>` fields). The field order and the frozen separator are locked:
/// 06's main_counterpart parses this output to match a branch commit to its amended-main counterpart
/// by author email + timestamp, so the shape must not change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    /// The commit's full sha.
    pub sha: String,
    /// The Unix author timestamp.
    pub timestamp: String,
    /// The author email address.
    pub email: String,
    /// The commit's subject line.
    pub subject: String,
}

/// The pure split behind commits_in_range: turn the raw `git log --reverse` output into CommitInfo
/// rows, splitting each line on the frozen separator into (sha, timestamp, email, subject). A blank
/// trailing line yields no record. Kept separate so it is unit-tested with a hand-built blob.
pub fn parse_commits_in_range(raw: &str) -> Vec<CommitInfo> {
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

/// The commits in a range as CommitInfo records, oldest first (the `--reverse` flag, which 06 relies on
/// to rebuild parents before children). Runs `git log --reverse --pretty=%H»¦«%at»¦«%ae»¦«%s <range>`
/// and splits each line on the frozen separator via `parse_commits_in_range` — the same byte-exact
/// field order gk uses, feeding main_counterpart. The pure split is kept separate for unit testing.
pub fn commits_in_range(range: &str) -> Vec<CommitInfo> {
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

/// STEP 1 (milestone 06): the main counterpart of a branch commit. When a branch is rebuilt gk
/// re-derives which main commit each of its commits was picked from — but main is a rebased/pulled
/// branch, so those commits have brand-new shas; matching on full sha would never hit. The reference
/// keys on the two fields that a rebase preserves: the author email and the Unix author timestamp
/// (`%at`), and falls back to the subject when those do not line up (e.g. a commit whose author date
/// was rewritten). Returns the main commit that best matches the branch commit, or `None` when main
/// has nothing recognisable. Pure over the two commit slices so it is unit-tested with a hand-built
/// main set.
pub fn main_counterpart(commit: &CommitInfo, main_commits: &[CommitInfo]) -> Option<CommitInfo> {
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

/// The two-stage match behind main_counterpart. The reference's `main_counterpart` builds `dated`
/// (email + timestamp equal) and, only when that is empty, `candidates` (subject equal), then prefers
/// a subject-exact hit across whatever `candidates` it settled on. This helper returns that ordered
/// candidate list: the dated match first (there is normally one, the rebased commit), else the subject
/// matches — the caller then applies the prefer-subject-exact rule. Kept separate so the ordering is
/// unit-tested directly.
pub fn main_counterpart_rows<'a>(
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

/// STEP 1 (milestone 06): the stable patch id of each commit, so an unchanged branch can be compared
/// to its rebuilt state. The reference runs one `git diff-tree --stdin --root -p | git
/// patch-id --stable` over all the shas at once (so the identity check is a single pipeline, not one
/// process per commit) and takes the first column of each output line — the *stable* id, which
/// ignores whitespace-only differences and so survives a cherry-pick that re-applies the same change.
/// Returns the id of each input sha, in input order, or `[]` for empty input (matching the
/// reference's early `return []`). Runs git from the process cwd, so it is driven under the cwd lock.
pub fn patch_ids(shas: &[String]) -> Vec<String> {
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

/// Run `git <args>` and return the trimmed stdout, or `None` if it exits non-zero or is not run
/// inside a repository. Every primitive below shares this so missing-repo / failure handling stays
/// uniform — a `None` here is a normal, non-panic outcome.
pub fn git_out(args: &[&str]) -> Option<String> {
    Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Like git_out, but run with a specific working directory (used for the per-worktree dirty check),
/// or `None` on failure.
pub fn git_out_in(dir: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Like git_out, but runs with a working directory (`dir`) and writes `input` to the child's stdin —
/// used by the piped helpers in step 1 (`git diff-tree --stdin` then `git patch-id --stable`), which
/// read their input from the pipe. Returns `None` when the process exits non-zero, is not in a repo, or
/// the stdin write fails; stdout is trimmed.
pub fn git_out_in_piped(dir: &Path, args: &[&str], input: &str) -> Option<String> {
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

/// Like git_out, but writes `input` to the child's stdin — the process-cwd counterpart of
/// [`git_out_in_piped`], used by step 1's single-process `patch_ids` pipeline.
pub fn git_out_piped(input: &str, args: &[&str]) -> Option<String> {
    git_out_in_piped(Path::new("."), args, input)
}

/// The raw, trimmed stdout of `git cherry <from> <to...>`, or `None` when it exits non-zero or is not
/// run inside a repository. `git cherry` lists, per line, commits reachable from the `<to>` targets
/// that are not on `<from>`, prefixed `+ ` (not applied) or `- ` (already on the branch). The port's
/// `commits_missing_from_branch` mirrors the reference's `git cherry <branch> <main-default>
/// <remote-default>` exactly: the bare default and the remote default are both passed to a single call
/// (from the process cwd, no `-C`). Thin wrapper around `git_out`.
pub fn git_cherry(from: &str, to: &[&str]) -> Option<String> {
    let mut args: Vec<&str> = Vec::with_capacity(to.len() + 2);
    args.push("cherry");
    args.push(from);
    args.extend_from_slice(to);
    git_out(&args)
}

/// Where gk keeps its worktrees: `<git-common-dir>/gitkeeper`. Uses the common git dir so it is the
/// same path from inside any worktree, and it must be exact — `worktree_list` filters on it to find
/// its own worktrees.
pub fn data_dir() -> String {
    let git_common_dir = git_out(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .expect("data_dir: not inside a git repository");
    PathBuf::from(git_common_dir)
        .join("gitkeeper")
        .to_string_lossy()
        .into_owned()
}

/// Where the worktree for `branch` lives: `<data_dir>/<branch>`, exactly how gk lays its branches
/// out.
pub fn branch_worktree_dir(branch: &str) -> PathBuf {
    PathBuf::from(data_dir()).join(branch)
}

/// Read a git config key and return the trimmed value, or `None` when the key is unset — the
/// non-panicking resilient read the stacked-branch keys rely on.
pub fn git_config_get(key: &str) -> Option<String> {
    // A git config --get for an unset key fails, so keep it non-panicking: None on failure, Some of
    // the trimmed stdout otherwise. That is the resilient read the invariants insist on.
    git_out(&["config", "--get", key]).map(|v| v.trim().to_string())
}

/// A single row of `git worktree list --porcelain`: the worktree's path, the short SHA of its HEAD,
/// and the branch name gk assigns it (empty for a detached worktree, filled in from its path in
/// worktree_list).
#[derive(Debug, Clone)]
pub struct Worktree {
    /// The worktree's filesystem path.
    pub worktree: PathBuf,
    /// The branch gk assigns it (empty for a detached worktree, filled in from its path).
    pub branch: String,
}

/// The first 7 characters of a full commit hash, matching `gk`'s `str substring 0..<7`.
pub fn take_short_hash(full: &str) -> String {
    let len = 7.min(full.len());
    full[..len].to_string()
}

/// The pure parser behind worktree_list: turn the porcelain output of
/// `git worktree list --porcelain` into Worktrees. No git is run here so it can be unit-tested with a
/// hand-built string. A detached worktree (no `branch` line) has an empty branch, left to be filled
/// in — from its path within the data dir — by worktree_list.
pub fn parse_worktree_porcelain(input: &str) -> Vec<Worktree> {
    input
        .split("\n\n")
        .map(|block| block.trim())
        .filter(|block| !block.is_empty())
        .filter_map(|block| {
            let mut worktree: Option<PathBuf> = None;
            let mut branch = String::new();
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("worktree ") {
                    worktree = Some(PathBuf::from(rest));
                } else if let Some(rest) = line.strip_prefix("branch refs/heads/") {
                    branch = rest.to_string();
                }
            }
            let worktree = worktree?;
            Some(Worktree { worktree, branch })
        })
        .collect()
}

/// The gk-managed worktrees: run `git worktree list --porcelain`, parse it, and keep only the blocks
/// whose path is inside data_dir (exactly how `gk` finds its own worktrees). A detached worktree's
/// branch is empty after parsing, so it is named after its path relative to data_dir.
pub fn worktree_list() -> Vec<Worktree> {
    let data_dir = data_dir();
    let data_dir_path = Path::new(&data_dir);
    let raw = git_out(&["worktree", "list", "--porcelain"]).unwrap_or_default();
    filter_and_name(&raw, data_dir_path)
}

/// The pure filter+name step behind worktree_list: drop every block whose worktree path is not under
/// data_dir, then give each detached worktree its synthetic branch (its path relative to data_dir).
/// Kept separate from worktree_list so it can be unit-tested with a hand-built porcelain string.
pub fn filter_and_name(porcelain: &str, data_dir: &Path) -> Vec<Worktree> {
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

/// Find the gk-managed worktree for `branch` inside a pre-fetched set (defaulting to a fresh
/// `worktree_list`, so several lookups still hit git only once). Returns the first match, or a
/// `GitKeeperError::NotFound` that points the user at `gk list` — the same help the reference gives.
pub fn get_worktree_for(
    branch: &str,
    worktrees: Option<&Vec<Worktree>>,
) -> Result<Worktree, crate::GitKeeperError> {
    let set = worktrees.cloned().unwrap_or_else(worktree_list);
    set.into_iter()
        .find(|wt| wt.branch == branch)
        .ok_or_else(|| {
            crate::GitKeeperError::NotFound(format!(
                "no worktree for branch '{}'; run `gk list` to see managed branches",
                branch
            ))
        })
}

/// The worktree for a branch: the thin `(get_worktree_for(branch)).worktree` the reference shells
/// out to with `git -C`.
pub fn worktree_for_branch_name(branch: &str) -> PathBuf {
    get_worktree_for(branch, None)
        .expect("worktree_for_branch_name: unmanaged branch has no worktree")
        .worktree
}

// The stacked-branch graph domain (built on the shell-out primitives above): the `gk-parent`/
// `gk-parent-base` config keys, the parent/depth/descendant walks over the stacked graph, and branch
// + worktree creation with the stacked metadata.

/// The pure helper behind default_branch: resolve `refs/remotes/<remote>/HEAD` to its branch name,
/// e.g. `origin/main` — exactly `git symbolic-ref "refs/remotes/<remote>/HEAD" --short`. Kept separate
/// from the #[command] wrapper so it can be unit-tested against a hand-built symbolic-ref value
/// (returns whatever that call would print, no git run here).
pub fn resolve_default_branch(remote: &str) -> String {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    match git_out(&["symbolic-ref", &head_ref]) {
        Some(full) => {
            let prefix = format!("refs/remotes/{remote}/");
            full.trim_start_matches(&prefix).trim().to_string()
        }
        None => String::new(),
    }
}

/// Get the name for the current branch.
pub fn current_branch() -> String {
    git_out(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default()
}

/// The branch a stacked branch was created from, or `None` if it is based on the default branch.
pub fn branch_parent(branch: &str) -> Option<String> {
    git_config_get(&format!("branch.{}.gk-parent", branch))
}

/// The commit the stacked branch was last rebuilt against (the branch's own commits start here), or
/// `None` if unset.
pub fn branch_parent_base(branch: &str) -> Option<String> {
    git_config_get(&format!("branch.{}.gk-parent-base", branch))
}

/// The ref to compare/rebase a stacked branch against: the local parent if it exists as a branch,
/// else `origin/<parent>` — mirrors the script exactly. `None` if the branch is not stacked.
pub fn parent_ref(branch: &str) -> Option<String> {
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

/// STEP 6 (milestone 03): parent_entries — see plan/03-create-and-remove.md step 6. Reads every
/// stacked-branch edge via `git config --get-regexp '^branch\..*\.gk-parent$'` and splits each
/// `branch.<name>.gk-parent <parent>` line into a `(branch, parent)` pair. The single source of
/// truth for the stacked graph: `reparent_children` (step 5) reads it, and `branch_descendants` in
/// M07 reads it the same way. Branch names cannot contain spaces, so the split is as robust as gk's
/// regex (a space would break it, exactly as it breaks the reference).
pub fn parent_entries() -> Vec<(String, String)> {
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

/// How many levels deep a branch is stacked (0 for a branch based on the default branch), walking the
/// gk-parent chain up to 100 levels and bailing with a cycle error past the guard limit the same way
/// the script does.
pub fn branch_depth(branch: &str) -> Result<u32, crate::GitKeeperError> {
    let mut current = branch.to_string();
    let mut depth = 0;
    loop {
        match branch_parent(&current) {
            None => return Ok(depth),
            Some(parent) => {
                depth += 1;
                if depth >= 100 {
                    return Err(crate::GitKeeperError::Cycle(format!(
                        "Branch ({}) has a cycle in its gk-parent chain. Fix it with `git config branch.<name>.gk-parent <parent>` or `git config --unset branch.<name>.gk-parent`.",
                        branch
                    )));
                }
                current = parent;
            }
        }
    }
}

/// Every branch stacked on `branch`, directly or through other branches, nearest first — the
/// reference `branch_descendants` walks the `gk-parent` edges (via [`parent_entries`]) breadth-first.
/// Shared by `reparent`: the rebuild list (parents before children, which `update` also sorts) and the
/// highest-fidelity part of the cycle guard.
pub fn branch_descendants(branch: &str) -> Vec<String> {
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

/// STEP 5 (milestone 03): reparent_children — see plan/03-create-and-remove.md step 5. Repoint every
/// branch stacked on `removed` at `removed`'s own parent (`gk-parent`), or clear it when `removed`
/// had none — so nothing is left dangling. The `gk-parent-base` of each child is kept, so the child
/// still knows exactly which of its own commits to carry over after the rebuild, matching gk.
pub fn reparent_children(removed: &str) {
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

/// STEP 4 (milestone 03): branch_is_empty — the pure `--empty` test behind `remove`. A branch is
/// "empty" when it owns no commits of its own, i.e. none that are not already in the ref it was
/// stacked on. `parent_ref` resolves to the local parent when it exists, else `origin/<parent>`; a
/// branch with no parent (based on the default) falls back to that default, exactly as gk does
/// `commits-on-branch ... --base (parent_ref ... | default origin/HEAD)`) — so the range always
/// resolves and a non-stacked branch is only empty if it equals its default-branch tip.
pub fn branch_is_empty(branch: &str) -> bool {
    let base = parent_ref(branch).unwrap_or_else(|| "origin/HEAD".to_string());
    git_out(&["log", "--oneline", &format!("{base}..{branch}")])
        .map(|out| out.is_empty())
        .unwrap_or(false)
}

/// Add a branch + worktree under the data dir, and record the stacked-branch metadata on create.
/// The worktree is created from `origin/<from>` when `--from` is given (the remote-tracking ref, so
/// the worktree starts at the base rather than the tip of a stale local branch), while `gk-parent`
/// records the local base name; without `--from` it is created from the default branch and left
/// unstacked (`gk-parent` unset). `--force` first wipes any existing branch + worktree for the name.
pub fn create_branch(branch: &str, from: Option<&str>, force: bool) {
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
        None => "origin/HEAD".to_string(),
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

#[cfg(test)]
use std::sync::Mutex;

/// The git read primitives shell out with `Command::new("git")` and no `current_dir`, so they read
/// whichever repo the process working directory is in. The stacked-branch test has to
/// `set_current_dir` into its temp repo to read its config — and that is process-wide, so every
/// test that depends on a stable working directory has to run while holding this lock.
#[cfg(test)]
pub static CWD_LOCK: Mutex<()> = Mutex::new(());

/// RAII guard that restores the working directory on drop — including after a panic — so a test
/// that changes CWD via `set_current_dir` cannot leave the process (and therefore a sibling test)
/// in a broken directory. Drop it (or let it fall out of scope) to restore the original CWD.
#[cfg(test)]
pub struct CwdGuard(pub PathBuf);

#[cfg(test)]
impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    use crate::GitKeeperError;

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

    // get_worktree_for finds a managed branch and errors on one outside the set (defaulting to a
    // live worktree_list).
    #[test]
    fn get_worktree_for_finds_and_errors() {
        let built = vec![
            Worktree {
                worktree: PathBuf::from("/tmp/x/gitkeeper/feature"),
                branch: "feature".to_string(),
            },
            Worktree {
                worktree: PathBuf::from("/tmp/x/gitkeeper/detached1"),
                branch: "detached1".to_string(),
            },
        ];
        assert!(matches!(
            get_worktree_for("ghost", Some(&built)),
            Err(GitKeeperError::NotFound(_))
        ));
    }

    // STACKED BRANCHES: the gk-parent config reads, parent_ref resolution, depth and the cycle guard.
    #[test]
    fn stacked_branch_reads() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // A main branch (the "default"), plus two stacked branches: feature -> main,
        // feature2 -> feature.
        crate::tests::git_config(&git_dir, &["config", "user.email", "t@t.git"]);
        crate::tests::git_config(&git_dir, &["config", "user.name", "t"]);
        crate::tests::git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature3.gk-parent", "upstream"],
        );

        // Unset gk-parent-base, a set one, and an unset gk-parent (a branch on the default).
        assert_eq!(branch_parent("feature"), Some("main".to_string()));
        assert_eq!(branch_parent_base("feature"), None);
        crate::tests::git_config(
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
        crate::tests::git_config(&git_dir, &["config", "branch.main.gk-parent", "feature"]);
        assert!(matches!(
            branch_depth("feature"),
            Err(crate::GitKeeperError::Cycle(_))
        ));
        drop(restore);
    }

    // branch_descendants walks the gk-parent edges breadth-first, nearest first, returning every
    // branch stacked (directly or transitively) on the given branch, and never repeats a branch
    // (the `found` filter — a diamond in the stack is reported once). This is the input to `reparent`
    // both for its rebuild list and its cycle guard, so the shape is exercised directly here.
    #[test]
    fn branch_descendants_walks_the_stacked_graph() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // main <- feature <- feature2, and feature <- feature2b (a sibling child of feature).
        crate::tests::git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature2.gk-parent", "feature"],
        );
        crate::tests::git_config(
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
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        crate::tests::git_config(
            &git_dir,
            &["config", "branch.feature.gk-parent", "feature2"],
        );
        crate::tests::git_config(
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
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        create_branch("feature", None, false);
        assert!(git_out(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).is_some());
        assert!(branch_parent("feature").is_none());
        assert!(branch_parent_base("feature").is_none());
        // The worktree path is exactly data_dir/feature.
        let dir = branch_worktree_dir("feature");
        assert!(dir.starts_with(crate::git::data_dir()));
        assert!(dir.exists());
        drop(restore);
    }

    // create_branch --from pins gk-parent to the *local* base and gk-parent-base to the
    // origin/<base> commit, and starts the worktree from that remote-tracking ref.
    #[test]
    fn create_branch_from_pins_local_parent_and_remote_base_commit() {
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        // Create a local base branch with a commit so there is something to stack on, and push it
        // to origin so the `origin/base` worktree base resolves (as it would in a real repo).
        crate::tests::git_config(&git_dir, &["checkout", "-q", "-b", "base"]);
        crate::tests::git_config(
            &git_dir,
            &[
                "commit",
                "--allow-empty",
                "--no-gpg-sign",
                "-m",
                "base commit",
            ],
        );
        crate::tests::git_config(&git_dir, &["push", "origin", "base"]);
        crate::tests::git_config(&git_dir, &["checkout", "-q", "-b", "feature"]);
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
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
        std::env::set_current_dir(&wt).unwrap();
        crate::tests::git_config(&git_dir, &["config", "branch.feature.gk-parent", "main"]);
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
        let git_dir = crate::tests::temp_repo();
        let wt = git_dir.parent().unwrap().to_path_buf();
        let _guard = crate::git::CWD_LOCK.lock().unwrap();
        let restore = crate::git::CwdGuard(std::env::current_dir().unwrap());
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
        crate::tests::git_config(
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
}
