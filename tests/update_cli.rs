//! CLI-level tests for `gk update`: the up-to-date, updated, pruned, and
//! failed paths, asserted on the binary's own output.

use std::process::Command;

struct Repo {
    _tmp: tempfile::TempDir,
    _origin: tempfile::TempDir,
    path: std::path::PathBuf,
}

impl Repo {
    fn new() -> Repo {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_path_buf();
        let origin = tempfile::tempdir().unwrap();
        let repo = Repo {
            _tmp: tmp,
            _origin: origin,
            path,
        };

        repo.git(&["init", "-q", "-b", "main", "."]);
        repo.git(&["config", "user.email", "test@example.com"]);
        repo.git(&["config", "user.name", "Test"]);
        std::fs::write(repo.path.join("README.md"), "## Project").unwrap();
        repo.git(&["add", "-A"]);
        repo.git(&["commit", "-q", "-m", "initial"]);

        let bare = Command::new("git")
            .args(["init", "-q", "--bare"])
            .current_dir(repo._origin.path())
            .output()
            .expect("failed to spawn git");
        assert!(bare.status.success(), "git init --bare failed");
        repo.git(&[
            "remote",
            "add",
            "origin",
            repo._origin.path().to_str().unwrap(),
        ]);
        repo.git(&["push", "-q", "origin", "main"]);
        repo.git(&["fetch", "-q", "origin"]);
        repo.git(&["remote", "set-head", "origin", "main"]);

        repo
    }

    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .output()
            .expect("failed to spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn has_branch(&self, name: &str) -> bool {
        Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ])
            .current_dir(&self.path)
            .output()
            .expect("failed to spawn git")
            .status
            .success()
    }

    fn commit_in_worktree(&self, branch: &str, file: &str, contents: &str, msg: &str) {
        let dir = format!(".git/gitkeeper/{branch}");
        std::fs::write(self.path.join(&dir).join(file), contents).unwrap();
        self.git(&["-C", dir.as_str(), "add", file]);
        self.git(&["-C", dir.as_str(), "commit", "-q", "-m", msg]);
    }

    fn gk(&self, args: &[&str]) -> (bool, String, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_gk"))
            .args(args)
            .current_dir(&self.path)
            .output()
            .expect("failed to spawn gk");
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).to_string(),
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
    }
}

fn assert_contains(haystack: &str, needle: &str, context: &str) {
    assert!(
        haystack.contains(needle),
        "{context}: {haystack:?} does not contain {needle:?}"
    );
}

#[test]
fn update_reports_when_everything_is_up_to_date() {
    let repo = Repo::new();
    let (ok, stdout, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");

    let (ok, stdout, stderr) = repo.gk(&["update"]);
    assert!(ok, "gk update failed: {stdout}{stderr}");
    assert_contains(&stdout, "already up to date", "pull line");
    assert_contains(&stdout, "A already up to date", "branch line");
}

#[test]
fn update_reports_rebuilt_branches() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");

    std::fs::write(repo.path.join("README.md"), "## Project v2").unwrap();
    repo.git(&["commit", "-q", "-am", "v2"]);
    repo.git(&["push", "-q", "origin", "main"]);

    let (ok, stdout, stderr) = repo.gk(&["update"]);
    assert!(ok, "gk update failed: {stdout}{stderr}");
    assert_contains(&stdout, "updated A", "branch line");
    assert_eq!(
        repo.git(&["log", "--format=%s", "-1", "refs/heads/A"]),
        "v2",
        "A sits on the new default-branch tip"
    );
}

#[test]
fn update_reports_commits_skipped_as_already_in_upstream() {
    let repo = Repo::new();

    // An equivalent squashed commit upstream: the local one is skipped.
    std::fs::write(repo.path.join("local.txt"), "local content").unwrap();
    repo.git(&["add", "local.txt"]);
    repo.git(&["commit", "-q", "-m", "local commit"]);
    repo.git(&["switch", "-q", "-c", "squash", "HEAD~1"]);
    std::fs::write(repo.path.join("local.txt"), "local content").unwrap();
    repo.git(&["add", "local.txt"]);
    repo.git(&["commit", "-q", "-m", "squashed local commit"]);
    repo.git(&["push", "-q", "origin", "squash:refs/heads/main"]);
    repo.git(&["switch", "-q", "main"]);
    repo.git(&["branch", "-q", "-D", "squash"]);

    let (ok, stdout, stderr) = repo.gk(&["update"]);
    assert!(ok, "gk update failed: {stdout}{stderr}");
    assert_contains(&stdout, "updated main from origin/main", "pull line");
    assert_contains(
        &stdout,
        "skipped 1 commit already in upstream",
        "the skip is reported",
    );
    assert_eq!(
        repo.git(&["log", "--format=%s", "main"]),
        "squashed local commit\ninitial",
        "main takes the upstream history"
    );
    assert_eq!(
        repo.git(&["rev-parse", "HEAD"]),
        repo.git(&["rev-parse", "origin/main"]),
        "main is at the upstream tip"
    );
}

#[test]
fn update_fails_when_a_branch_cannot_rebuild() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");

    repo.git(&["branch", "B", "main"]);
    repo.git(&["config", "branch.B.gk-parent", "ghost"]);
    repo.git(&[
        "config",
        "branch.B.gk-base-commit",
        &repo.git(&["rev-parse", "main"]),
    ]);

    let (ok, stdout, stderr) = repo.gk(&["update"]);
    assert!(!ok, "gk update should fail");
    assert_contains(
        &stdout,
        "A already up to date",
        "healthy branch still reports",
    );
    assert_contains(&stderr, "failed to update", "aggregate");
    assert_contains(
        &stderr,
        "B: ",
        "per-branch failure is `<branch>: <message>`",
    );
    assert!(
        !stderr.contains("class=") && !stderr.contains("code="),
        "libgit2 error-class trivia is not shown: {stderr:?}"
    );
}

#[test]
fn update_prune_removes_a_fully_merged_branch() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");
    repo.commit_in_worktree("A", "a.txt", "A content", "a commit");

    // The same change lands on main as a squash-merge: A's work is upstream.
    std::fs::write(repo.path.join("a.txt"), "A content").unwrap();
    repo.git(&["add", "a.txt"]);
    repo.git(&["commit", "-q", "-m", "squashed a commit"]);
    repo.git(&["push", "-q", "origin", "main"]);

    let (ok, stdout, stderr) = repo.gk(&["update", "--prune"]);
    assert!(ok, "gk update --prune failed: {stdout}{stderr}");
    assert_contains(&stdout, "pruned A", "the merged branch is reported");
    assert!(!repo.has_branch("A"), "the merged branch is removed");
}

#[test]
fn update_prune_keeps_a_branch_with_unmerged_commits() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");
    repo.commit_in_worktree("A", "a.txt", "A content", "a commit");

    // An unrelated commit moves main; A's commit exists only on A.
    std::fs::write(repo.path.join("README.md"), "## Project v2").unwrap();
    repo.git(&["commit", "-q", "-am", "v2"]);
    repo.git(&["push", "-q", "origin", "main"]);

    let (ok, stdout, stderr) = repo.gk(&["update", "--prune"]);
    assert!(ok, "gk update --prune failed: {stdout}{stderr}");
    assert_contains(&stdout, "updated A", "the unmerged branch is rebuilt");
    assert!(repo.has_branch("A"), "the unmerged branch survives");
    assert_eq!(
        repo.git(&["log", "--format=%s", "-1", "refs/heads/A"]),
        "a commit",
        "A keeps its commit on the new base"
    );
}

#[test]
fn update_names_the_branch_when_the_pull_conflicts() {
    let repo = Repo::new();

    // A local commit on main touching x.txt...
    std::fs::write(repo.path.join("x.txt"), "local content").unwrap();
    repo.git(&["add", "x.txt"]);
    repo.git(&["commit", "-q", "-m", "local commit"]);

    // ...and a divergent remote commit touching the same file.
    let clone = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(clone.path())
            .output()
            .expect("failed to spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["clone", "-q", repo._origin.path().to_str().unwrap(), "."]);
    git(&["checkout", "-q", "-B", "main", "origin/main"]);
    std::fs::write(clone.path().join("x.txt"), "remote content").unwrap();
    git(&["config", "user.email", "remote@example.com"]);
    git(&["config", "user.name", "Remote"]);
    git(&["add", "x.txt"]);
    git(&["commit", "-q", "-m", "remote commit"]);
    git(&["push", "-q", "origin", "main"]);
    repo.git(&["fetch", "-q", "origin"]);

    let (ok, stdout, stderr) = repo.gk(&["update"]);
    assert!(!ok, "gk update should fail");
    assert_contains(&stderr, "cannot pull main", "the error names the branch");
    assert_contains(&stderr, "x.txt", "the error names the conflicting path");
    assert_contains(
        &stderr,
        "local commit",
        "the error names the rebased commit",
    );
}

#[test]
fn update_limits_the_update_to_the_named_branches() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");
    let (ok, _, stderr) = repo.gk(&["create", "B"]);
    assert!(ok, "gk create failed: {stderr}");

    std::fs::write(repo.path.join("README.md"), "## Project v2").unwrap();
    repo.git(&["commit", "-q", "-am", "v2"]);
    repo.git(&["push", "-q", "origin", "main"]);

    let (ok, stdout, stderr) = repo.gk(&["update", "A"]);
    assert!(ok, "gk update failed: {stdout}{stderr}");
    assert_contains(&stdout, "updated A", "the selected branch is rebuilt");
    assert!(
        !stdout.contains('B'),
        "the unselected branch is not mentioned: {stdout:?}"
    );
    assert_eq!(
        repo.git(&["log", "--format=%s", "-1", "refs/heads/B"]),
        "initial",
        "the unselected branch keeps its base"
    );
}

#[test]
fn update_fails_on_a_branch_that_is_not_managed() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");

    let (ok, stdout, stderr) = repo.gk(&["update", "nope"]);
    assert!(!ok, "gk update should fail");
    assert_contains(&stderr, "nope", "the error names the branch");
    assert!(
        !stdout.contains("updated main"),
        "the update fails before the pull: {stdout:?}"
    );
}
