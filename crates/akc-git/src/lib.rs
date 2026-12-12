//! Git access layer for the scanner: tiered clone cache, tree/history
//! inspection and a resident `git cat-file --batch-command` reader.
//!
//! The scanner never links libgit2; it shells out to the system `git` exactly
//! like the 0.3.0 Python tool. This crate owns the four process-level pieces of
//! that boundary:
//!
//! * [`GitCache`] clones each repository once per *tier*. `head` uses a
//!   `--depth 1 --single-branch --no-checkout` clone, `history` uses a complete
//!   `--mirror` (bare) clone. The two tiers live in different directories, are
//!   keyed by tier plus URL, and are validated with [`CachedRepo::is_shallow`],
//!   so a shallow HEAD cache can never be reused as a history cache (or the
//!   other way around).
//! * [`list_tree`] parses `git ls-tree -r -z -l` without ever checking out the
//!   working tree, so paths with spaces, tabs or non-ASCII bytes survive.
//! * [`CatFile`] keeps one `git cat-file --batch-command` process per
//!   repository, with a stdin writer thread and a stdout reader thread. Blob
//!   bytes are admitted through an 8 MiB in-flight budget
//!   ([`DEFAULT_MAX_INFLIGHT_BYTES`]), so scanning a large repository never
//!   buffers more than the budget between the reader and the scanner.
//! * Every one-shot command ([`Git::run`], clone, fetch, `ls-tree`,
//!   `rev-list`) is bounded by a timeout (180 s by default) and killed as a
//!   process tree on expiry: `taskkill /T /F` on Windows, `killpg` on Unix.
//!
//! # Security
//!
//! Tokens never enter a URL, an argv or an error message. [`CloneOptions`]
//! passes `http.extraHeader` through `GIT_CONFIG_*` environment variables (so
//! it is invisible in process listings), URL userinfo is redacted before it is
//! logged or hashed, and [`CloneOptions`] has a [`Debug`] implementation that
//! masks the header. [`GitCache`] keys only hash a sanitised URL.
//!
//! Every invocation forces `GIT_TERMINAL_PROMPT=0` (a credential prompt can
//! never stall a worker) and `core.longpaths=true` for Windows deep paths. The
//! latter is injected as environment configuration rather than `-c` so that a
//! custom test executable can reuse [`Git::run`].
//!
//! `git cat-file --batch-command` requires git 2.36 or newer.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod catfile;
mod clone;
mod process;
mod tree;

use std::path::{Path, PathBuf};
use std::time::Duration;

use thiserror::Error;

pub use catfile::{Blob, CatFile, CatFileOptions, DEFAULT_MAX_INFLIGHT_BYTES};
pub use clone::{CacheTier, CachedRepo, CloneOptions, GitCache};
pub use process::Git;
pub use tree::{EntryKind, TreeEntry};

/// Result type used by every fallible operation in this crate.
pub type Result<T> = std::result::Result<T, GitError>;

/// Errors produced by the git access layer.
#[derive(Debug, Error)]
pub enum GitError {
    /// The configured `git` executable could not be started at all.
    #[error(
        "git executable {program} could not be started; install git and make sure it is on PATH: {source}"
    )]
    GitMissing {
        /// Program that was attempted.
        program: PathBuf,
        /// Underlying OS error, `NotFound` in practice.
        #[source]
        source: std::io::Error,
    },

    /// `git` ran but reported a non-zero exit status.
    #[error("git command failed ({context}, status {status:?}): {stderr}")]
    Command {
        /// Redacted command description.
        context: String,
        /// Exit code, or `None` when the process died from a signal.
        status: Option<i32>,
        /// Trimmed stderr, capped at 800 characters.
        stderr: String,
    },

    /// The command exceeded its timeout and its process tree was killed.
    #[error("git command timed out after {timeout:?} ({context}); process tree {pid} was killed")]
    Timeout {
        /// Redacted command description.
        context: String,
        /// Timeout that expired.
        timeout: Duration,
        /// Process id of the direct child that was killed.
        pid: u32,
    },

    /// A pipe or a reader thread around a git process failed.
    #[error("failed to communicate with git ({context}): {source}")]
    Io {
        /// Operation that failed.
        context: String,
        /// Underlying OS error.
        #[source]
        source: std::io::Error,
    },

    /// Captured stdout exceeded the documented cap.
    #[error("git produced more than {limit} bytes on stdout ({context})")]
    OutputTooLarge {
        /// Operation that produced too much output.
        context: String,
        /// Capture cap in bytes.
        limit: usize,
    },

    /// git output did not have the expected shape.
    #[error("could not parse git output ({context}): {detail}")]
    Parse {
        /// Parser that failed.
        context: String,
        /// What was unexpected.
        detail: String,
    },

    /// An existing cache directory does not match the tier that owns it.
    #[error("the {tier} cache at {path} is not usable: {reason}")]
    InvalidCache {
        /// Tier whose directory was inspected.
        tier: CacheTier,
        /// Cache directory.
        path: PathBuf,
        /// Why the directory cannot be reused.
        reason: String,
    },

    /// A freshly created cache violates its tier contract.
    #[error("the {tier} cache at {path} violates its tier contract: {reason}")]
    TierViolation {
        /// Tier that produced the cache.
        tier: CacheTier,
        /// Cache directory.
        path: PathBuf,
        /// Which contract was violated.
        reason: String,
    },

    /// A clone was requested without a URL.
    #[error("cannot clone a repository without a URL")]
    EmptyUrl,

    /// A configuration value is out of range.
    #[error("invalid git layer option: {detail}")]
    InvalidOption {
        /// What is invalid.
        detail: String,
    },

    /// The resident `git cat-file` process is gone or misbehaved.
    #[error("git cat-file is unavailable: {detail}")]
    CatFileClosed {
        /// What happened, including any stderr tail.
        detail: String,
    },

    /// The requested object does not exist.
    #[error("object {oid} does not exist in the repository")]
    ObjectMissing {
        /// Object id that was requested.
        oid: String,
    },

    /// The requested object is not a blob.
    #[error("object {oid} is a {kind}, not a blob")]
    NotBlob {
        /// Object id that was requested.
        oid: String,
        /// Actual git object type.
        kind: String,
    },

    /// A blob is larger than the configured in-flight limit.
    #[error("blob {oid} is {size} bytes, above the {limit} byte in-flight limit")]
    BlobTooLarge {
        /// Object id of the rejected blob.
        oid: String,
        /// Size reported by git.
        size: u64,
        /// Configured limit.
        limit: usize,
    },

    /// A previous blob stream still has unanswered requests.
    #[error(
        "git cat-file still has {pending} unanswered request(s); finish or drop the active blob stream first"
    )]
    PendingReads {
        /// Requests that were dispatched but never consumed.
        pending: usize,
    },
}

/// List every entry reachable under `refspec` without checking out the tree.
///
/// Thin wrapper around [`Git::list_tree`] using a default [`Git`] handle.
pub fn list_tree(repo_dir: &Path, refspec: &str) -> Result<Vec<TreeEntry>> {
    Git::new().list_tree(repo_dir, refspec)
}

/// Run `git rev-list` in `repo_dir` and return its non-empty output lines.
///
/// Thin wrapper around [`Git::rev_list`] using a default [`Git`] handle.
pub fn rev_list(repo_dir: &Path, args: &[&str]) -> Result<Vec<String>> {
    Git::new().rev_list(repo_dir, args)
}

/// Whether `repo_dir` is a shallow clone.
///
/// Thin wrapper around [`Git::is_shallow`] using a default [`Git`] handle.
pub fn is_shallow(repo_dir: &Path) -> Result<bool> {
    Git::new().is_shallow(repo_dir)
}
