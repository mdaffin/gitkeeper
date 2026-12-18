//! CLI-level tests for `gk remove --empty`: the empty and named branches are
//! removed together, and a run with nothing empty succeeds.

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

#[test]
fn remove_empty_removes_branches_without_commits() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");
    let (ok, _, stderr) = repo.gk(&["create", "B"]);
    assert!(ok, "gk create failed: {stderr}");
    repo.commit_in_worktree("B", "b.txt", "B content", "b commit");

    let (ok, stdout, stderr) = repo.gk(&["remove", "--empty"]);
    assert!(ok, "gk remove --empty failed: {stdout}{stderr}");
    assert!(!repo.has_branch("A"), "the empty branch is removed");
    assert!(repo.has_branch("B"), "the branch with commits survives");
}

#[test]
fn remove_empty_succeeds_when_no_branch_is_empty() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");
    repo.commit_in_worktree("A", "a.txt", "A content", "a commit");

    let (ok, stdout, stderr) = repo.gk(&["remove", "--empty"]);
    assert!(ok, "gk remove --empty failed: {stdout}{stderr}");
    assert!(repo.has_branch("A"), "the branch with commits survives");
}

#[test]
fn remove_empty_succeeds_with_no_managed_branches() {
    let repo = Repo::new();

    let (ok, stdout, stderr) = repo.gk(&["remove", "--empty"]);
    assert!(ok, "gk remove --empty failed: {stdout}{stderr}");
}

#[test]
fn remove_empty_also_removes_the_named_branch() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");
    repo.commit_in_worktree("A", "a.txt", "A content", "a commit");
    let (ok, _, stderr) = repo.gk(&["create", "B"]);
    assert!(ok, "gk create failed: {stderr}");

    let (ok, stdout, stderr) = repo.gk(&["remove", "--empty", "A"]);
    assert!(ok, "gk remove --empty A failed: {stdout}{stderr}");
    assert!(!repo.has_branch("A"), "the named branch is removed");
    assert!(!repo.has_branch("B"), "the empty branch is removed too");
}

#[test]
fn remove_empty_removes_a_named_empty_branch_once() {
    let repo = Repo::new();
    let (ok, _, stderr) = repo.gk(&["create", "A"]);
    assert!(ok, "gk create failed: {stderr}");

    // A is both named and empty: removing it twice would fail the second
    // time, so the run must succeed.
    let (ok, stdout, stderr) = repo.gk(&["remove", "--empty", "A"]);
    assert!(ok, "gk remove --empty A failed: {stdout}{stderr}");
    assert!(!repo.has_branch("A"), "the branch is removed");
}
