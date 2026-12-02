use quickcheck::Arbitrary;

use crate::GitKeeper;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Owns a real, freshly initialized git repository living under a tempdir.
pub struct TestRepo {
    tmp: tempfile::TempDir,
    /// Bare repos acting as `origin` remotes, kept alive for the test's lifetime.
    origins: Vec<tempfile::TempDir>,
}

impl TestRepo {
    /// Create a repo with one commit on `default_branch` with a single commit on it.
    pub fn new(default_branch: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let repo = TestRepo {
            tmp,
            origins: Vec::new(),
        };

        repo.git_run(&["init", "-q", "-b", default_branch]);
        repo.git_run(&["config", "user.email", "test@example.com"]);
        repo.git_run(&["config", "user.name", "Test"]);

        repo.write_file("README.md", "## Project");
        repo.commit_all("initial");

        repo
    }

    /// Writes the contents to file inside the test repo
    pub fn write_file(&self, file: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
        std::fs::write(self.tmp.path().join(file), contents).unwrap();
    }

    /// Make a change and commit it so we have commits to work on.
    pub fn commit_all(&self, msg: impl AsRef<str>) {
        self.git_run(&["add", "-A"]);
        self.git_run(&["commit", "-q", "-m", msg.as_ref()]);
    }

    /// Get the path to the test repo
    pub fn path(&self) -> &Path {
        self.tmp.path()
    }

    /// A GitKeeper discovered at the repo root.
    pub fn keeper(&self) -> GitKeeper {
        GitKeeper::discover(self.path()).unwrap()
    }

    /// Shell out to the real `git` binary at the repo directory.
    pub fn git_run(&self, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.tmp.path())
            .output()
            .expect("failed to spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    /// Run a (read-only) git command and return its trimmed stdout.
    pub fn git_stdout(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.tmp.path())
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

    /// True when a local branch `name` exists.
    pub fn has_branch(&self, name: &str) -> bool {
        Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ])
            .current_dir(self.tmp.path())
            .output()
            .expect("failed to spawn git")
            .status
            .success()
    }

    /// Create a new branch and worktree under .git/gitkeeper/NAME
    pub fn add_worktree(&self, name: &str) -> PathBuf {
        self.add_unmanaged_worktree(Path::new(".git/gitkeeper").join(name), name)
    }

    /// Create an unmanaged worktree (ie one outside of .git/gitkeeper) with any branch
    pub fn add_unmanaged_worktree(&self, name: impl AsRef<Path>, branch: &str) -> PathBuf {
        let path = self.path().join(name);
        let str_path = path.to_str().unwrap();
        self.git_run(&["worktree", "add", "-q", "-B", branch, str_path]);
        path
    }

    /// Add a bare `origin` remote, push `branch` to it and set the remote's HEAD,
    /// so `refs/remotes/origin/<branch>` and `refs/remotes/origin/HEAD` exist
    /// (the state left behind by a `git clone`).
    pub fn add_origin(&mut self, branch: &str) {
        self.add_remote("origin", branch);
    }

    /// Add a bare remote named `name`, push `branch` to it and set the remote's
    /// HEAD, so `refs/remotes/<name>/<branch>` and `refs/remotes/<name>/HEAD`
    /// exist (the state left behind by a `git clone`).
    pub fn add_remote(&mut self, name: &str, branch: &str) {
        let remote = tempfile::tempdir().unwrap();
        let remote_path = remote.path();

        let out = Command::new("git")
            .args(["init", "-q", "--bare"])
            .current_dir(remote_path)
            .output()
            .expect("failed to spawn git");
        assert!(
            out.status.success(),
            "git init --bare failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        self.git_run(&["remote", "add", name, remote_path.to_str().unwrap()]);
        self.git_run(&["push", "-q", name, branch]);
        self.git_run(&["fetch", "-q", name]);
        self.git_run(&["remote", "set-head", name, branch]);
        self.origins.push(remote);
    }
}

#[derive(Debug, Clone)]
pub struct Branch(String);

impl AsRef<str> for Branch {
    fn as_ref(&self) -> &str {
        self.0.as_ref()
    }
}

impl Arbitrary for Branch {
    fn arbitrary(g: &mut quickcheck::Gen) -> Self {
        let number_of_segments = *g.choose(&[1, 2, 3]).unwrap();
        let restricted_allowed_segment_chars: Vec<char> =
            ('a'..='z').chain('0'..='9').chain(['_']).collect();
        let allowed_segment_chars: Vec<char> =
            ('a'..='z').chain('0'..='9').chain(['-', '_']).collect();

        let mut names = Vec::with_capacity(number_of_segments);
        for _ in 0..number_of_segments {
            let len = *g.choose(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]).unwrap();
            let mut name: String = g
                .choose(&restricted_allowed_segment_chars)
                .unwrap()
                .to_string();
            name.push_str(
                &((0..len)
                    .map(|_| *g.choose(&allowed_segment_chars).unwrap())
                    .collect::<String>()),
            );
            name.push(*g.choose(&restricted_allowed_segment_chars).unwrap());
            names.push(name);
        }
        Branch(names.join("/"))
    }
}
