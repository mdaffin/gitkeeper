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
}
