use quickcheck::Arbitrary;

use crate::GitKeeper;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct TestRepo {
    tmp: tempfile::TempDir,
    path: PathBuf,
    origins: Vec<tempfile::TempDir>,
}

impl TestRepo {
    pub fn new(default_branch: &str) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().canonicalize().unwrap();
        let repo = TestRepo {
            tmp,
            path,
            origins: Vec::new(),
        };

        repo.git_run(&["init", "-q", "-b", default_branch]);
        repo.git_run(&["config", "user.email", "test@example.com"]);
        repo.git_run(&["config", "user.name", "Test"]);

        repo.write_file("README.md", "## Project");
        repo.commit_all("initial");

        repo
    }

    pub fn write_file(&self, file: impl AsRef<Path>, contents: impl AsRef<[u8]>) {
        std::fs::write(self.path.join(file), contents).unwrap();
    }

    pub fn commit_all(&self, msg: impl AsRef<str>) {
        self.git_run(&["add", "-A"]);
        self.git_run(&["commit", "-q", "-m", msg.as_ref()]);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn keeper(&self) -> GitKeeper {
        GitKeeper::discover(self.path()).unwrap()
    }

    pub fn git_run(&self, args: &[&str]) {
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
    }

    pub fn git_stdout(&self, args: &[&str]) -> String {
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

    /// Run a git command inside the most recently added remote, simulating a
    /// server-side change — a branch deleted on the host, say.
    pub fn origin_git_run(&self, args: &[&str]) {
        let remote = self.origins.last().expect("no remote added");
        let output = Command::new("git")
            .args(args)
            .current_dir(remote.path())
            .output()
            .expect("failed to spawn git");
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    pub fn has_branch(&self, name: &str) -> bool {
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

    pub fn add_worktree(&self, name: &str) -> PathBuf {
        self.add_unmanaged_worktree(Path::new(".git/gitkeeper").join(name), name)
    }

    pub fn add_unmanaged_worktree(&self, name: impl AsRef<Path>, branch: &str) -> PathBuf {
        let path = self.path().join(name);
        let str_path = path.to_str().unwrap();
        self.git_run(&["worktree", "add", "-q", "-B", branch, str_path]);
        path
    }

    pub fn add_origin(&mut self, branch: &str) {
        self.add_remote("origin", branch);
    }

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
