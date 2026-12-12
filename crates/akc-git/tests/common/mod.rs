//! Fixtures shared by the `akc-git` integration tests.
//!
//! Every test owns a throw-away repository created with `git init`; nothing
//! reads the developer's repository or global git configuration. Local clones
//! are made through `file://` URLs because git ignores `--depth` for plain
//! local paths.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use tempfile::TempDir;

/// A freshly initialised repository inside its own temp directory.
pub struct TempRepo {
    _dir: TempDir,
    path: PathBuf,
}

impl TempRepo {
    /// Create `<temp>/repo` and run `git init` in it.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("repo");
        fs::create_dir(&path).expect("create repo directory");
        run_git(&path, &["init", "-q", "-b", "main"]);
        Self { _dir: dir, path }
    }

    /// The repository working directory.
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// A `file://` clone URL for this repository.
    pub fn file_url(&self) -> String {
        format!("file:///{}", self.path.to_string_lossy().replace('\\', "/"))
    }

    /// Write a fixture file, creating parent directories as needed.
    pub fn write(&self, relative: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let target = self.path.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(&target, contents).expect("write fixture file");
        target
    }

    /// Stage everything, commit it and return the new `HEAD` sha.
    pub fn commit(&self, message: &str) -> String {
        run_git(&self.path, &["add", "-A"]);
        run_git(
            &self.path,
            &[
                "-c",
                "user.name=akc-git-test",
                "-c",
                "user.email=akc-git-test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                message,
            ],
        );
        self.head()
    }

    /// The current `HEAD` sha.
    pub fn head(&self) -> String {
        String::from_utf8(self.git(&["rev-parse", "HEAD"]))
            .expect("git emitted non-UTF-8 output")
            .trim()
            .to_owned()
    }

    /// The tree object id of `HEAD`.
    pub fn tree_oid(&self) -> String {
        String::from_utf8(self.git(&["rev-parse", "HEAD^{tree}"]))
            .expect("git emitted non-UTF-8 output")
            .trim()
            .to_owned()
    }

    /// Run git in the repository and return its stdout.
    pub fn git(&self, args: &[&str]) -> Vec<u8> {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }
}

/// Run git in `dir`, panicking with its stderr when it fails.
pub fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// `git clone <url> <target>` without `--depth`, used to plant a deliberately
/// wrong cache entry in the head tier.
pub fn clone_repository(url: &str, target: &Path) {
    let output = Command::new("git")
        .args(["clone", "--quiet", "--no-checkout", url])
        .arg(target)
        .output()
        .expect("run git clone");
    assert!(
        output.status.success(),
        "git clone {url} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
