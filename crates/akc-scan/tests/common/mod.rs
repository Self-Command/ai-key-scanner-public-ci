//! Helpers shared by the `akc-scan` integration tests.
//!
//! Two kinds of repository are used:
//!
//! * the generated control fixtures under `fixtures/repos/.generated` (they are
//!   git-ignored build output, so a test skips with a message when they have not
//!   been generated in this checkout), and
//! * throw-away repositories created with `git init` in their own temp
//!   directory, used for line-number, CRLF, budget and deduplication cases.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use akc_core::models::RepoInfo;
use akc_scan::{HeadConfig, HeadScanRequest, HeadScanner};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// Repository root (`<root>/crates/akc-scan`).
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives in <root>/crates/akc-scan")
        .to_path_buf()
}

/// Absolute path of a generated fixture repository, when it exists.
pub fn generated_repo(name: &str) -> Option<PathBuf> {
    let path = workspace_root()
        .join("fixtures")
        .join("repos")
        .join(".generated")
        .join(name);
    (path.join(".git").is_dir()).then_some(path)
}

/// Message printed when a fixture-driven test cannot run.
pub fn missing_fixture(name: &str) -> String {
    format!(
        "skipping: fixtures/repos/.generated/{name} is absent; run \
         fixtures/repos/scripts/generate.ps1 (or generate.sh)"
    )
}

/// A `file://` clone URL; git ignores `--depth` for plain local paths.
pub fn file_url(path: &Path) -> String {
    format!("file:///{}", path.to_string_lossy().replace('\\', "/"))
}

/// A keyword-discovery request for a local repository path.
pub fn request(path: &Path, full_name: &str) -> HeadScanRequest {
    let mut repo = RepoInfo::new(full_name);
    repo.clone_url = file_url(path);
    HeadScanRequest::new(repo)
}

/// A scanner with the frozen rules and `config`.
pub fn scanner(config: HeadConfig) -> HeadScanner {
    HeadScanner::new(config).expect("the frozen rule set must load")
}

/// `fixtures/repos/expected-candidates.json`.
pub fn expected_candidates() -> Value {
    let path = workspace_root()
        .join("fixtures")
        .join("repos")
        .join("expected-candidates.json");
    let text = fs::read_to_string(&path).expect("read expected-candidates.json");
    serde_json::from_str(&text).expect("parse expected-candidates.json")
}

/// The fixture key derivation: `prefix + first 24 hex chars of SHA-256(seed)`.
pub fn derive_key(prefix: &str, seed: &str) -> String {
    let digest = Sha256::digest(seed.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    format!("{prefix}{}", &hex[..24])
}

/// The OpenAI project-key prefix the generator renders from fragments.
pub fn openai_prefix() -> String {
    // Split so this file never contains a credential-shaped literal.
    concat!("s", "k-proj-").to_owned()
}

/// The structured Anthropic prefix the generator renders from fragments.
pub fn anthropic_prefix() -> String {
    concat!("sk-", "ant-", "api03-").to_owned()
}

/// A structurally valid synthetic key that passes the fake filter.
pub fn valid_key() -> String {
    format!("{}{}", openai_prefix(), "a1B2c3D4e5F6g7H8i9J0k1L2")
}

/// A throw-away git repository with deterministic git configuration.
pub struct TempRepo {
    _dir: TempDir,
    path: PathBuf,
}

impl TempRepo {
    /// Create `<temp>/repo` and run `git init -b main` in it.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("repo");
        fs::create_dir(&path).expect("create repository directory");
        run_git(&path, &["init", "-q", "-b", "main"]);
        Self { _dir: dir, path }
    }

    /// The repository working directory.
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// A `file://` clone URL for this repository.
    pub fn file_url(&self) -> String {
        file_url(self.path())
    }

    /// Write a file, creating parent directories as needed.
    pub fn write(&self, relative: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let target = self.path.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("create fixture directory");
        }
        fs::write(&target, contents).expect("write fixture file");
        target
    }

    /// Stage everything and commit, returning the new `HEAD` sha.
    pub fn commit(&self, message: &str) -> String {
        run_git(&self.path, &["add", "-A"]);
        run_git(
            &self.path,
            &[
                "-c",
                "user.name=akc-scan-test",
                "-c",
                "user.email=akc-scan-test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                message,
            ],
        );
        let head = run_git(&self.path, &["rev-parse", "HEAD"]);
        String::from_utf8(head)
            .expect("git emitted non-UTF-8 output")
            .trim()
            .to_owned()
    }

    /// Scan the repository's `HEAD` with `config`.
    pub fn scan(&self, config: HeadConfig) -> akc_scan::HeadScanResult {
        scanner(config)
            .scan_dir(self.path(), &request(self.path(), "owner/temp-repo"))
            .expect("head scan of the temporary repository")
    }
}

/// Run git in `dir`, panicking with stderr on failure.
pub fn run_git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(["-c", "core.autocrlf=false", "-c", "core.safecrlf=false"])
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}
