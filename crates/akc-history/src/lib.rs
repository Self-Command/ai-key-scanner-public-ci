//! Kingfisher full-history adapter and optional Kingfisher HEAD detector.
//!
//! This crate owns the process-level and normalisation half of the 0.3.0
//! `kingfisher_scan.py` adapter, and nothing else:
//!
//! * [`process`] builds the single `kingfisher scan` invocation, drains stdout
//!   and stderr independently, and kills the process tree on timeout;
//! * [`parse`] consumes Kingfisher's whitespace-separated JSON document stream
//!   incrementally and takes coverage as the maximum across documents;
//! * [`mapping`] filters non-AI rules, extracts the secret, applies the
//!   candidate policy, relativises paths and deduplicates by
//!   `(raw_key, path, line, commit)`.
//!
//! [`run`] composes the three and returns a [`HistoryResult`]. A timed-out scan
//! keeps the documents that were already complete but reports no coverage and
//! sets [`HistoryResult::partial`]; a non-zero exit or malformed stream is a
//! hard failure with zero candidates, because 0.3.0 never trusted partial
//! stdout from those paths either.
//!
//! The crate never traverses Git history itself, never validates a key and
//! never chunks a scan: those are Kingfisher's job (design §2.3, §5.3, O6).

#![forbid(unsafe_code)]

mod mapping;
mod parse;
mod process;

use std::path::{Path, PathBuf};
use std::time::Duration;

use akc_core::models::Candidate;
use akc_git::Git;
use serde::Serialize;
use thiserror::Error;

pub use mapping::{is_ai_rule, map_documents, relative_path, MappingConfig, MappingOutcome};
pub use parse::{
    coverage_from_documents, parse_prefix, parse_stream, DocumentParser, HistoryCoverage,
    ParseError,
};
pub use process::{
    execute, run_program, GitHistory, KingfisherCommand, ProcessOutput, MAX_STDOUT_BYTES,
    STDERR_TAIL_BYTES,
};

/// Default per-file size cap passed to Kingfisher, in MiB (0.3.0 default).
pub const DEFAULT_MAX_FILE_SIZE_MB: u32 = 2;

/// Default timeout for `kingfisher --version`.
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);

/// How Kingfisher failed or what it reported but could not map.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize)]
pub enum HistoryError {
    /// The configured executable does not exist or is not runnable.
    #[error("KINGFISHER_MISSING: the configured Kingfisher executable does not exist: {path}")]
    MissingBinary {
        /// Configured path.
        path: String,
    },

    /// The process could not be started at all.
    #[error("KINGFISHER_START: failed to start Kingfisher: {detail}")]
    Spawn {
        /// OS error text.
        detail: String,
    },

    /// The adapter killed Kingfisher for exceeding its timeout.
    #[error("KINGFISHER_TIMEOUT: Kingfisher was killed after {timeout_secs}s")]
    Timeout {
        /// Timeout that expired.
        timeout_secs: u64,
    },

    /// Kingfisher exited non-zero.
    #[error("KINGFISHER_EXIT: Kingfisher exited with status {status:?}: {stderr}")]
    ExitNonZero {
        /// Exit code; `None` when the child died from a signal.
        status: Option<i32>,
        /// Trailing stderr, for diagnosis.
        stderr: String,
    },

    /// stdout was not a valid multi-document JSON stream.
    #[error("KINGFISHER_INVALID_JSON: {detail}")]
    InvalidJson {
        /// Parser detail, already free of secrets.
        detail: String,
    },

    /// An AI-rule finding carried no extractable secret.
    #[error("KINGFISHER_MISSING_SECRET: no secret could be extracted from {path}:{line}")]
    MissingSecret {
        /// Finding path.
        path: String,
        /// Finding line.
        line: u64,
    },
}

impl HistoryError {
    /// Stable UPPER_SNAKE code for logs and `events.jsonl` payloads.
    pub const fn code(&self) -> &'static str {
        match self {
            HistoryError::MissingBinary { .. } => "KINGFISHER_MISSING",
            HistoryError::Spawn { .. } => "KINGFISHER_START",
            HistoryError::Timeout { .. } => "KINGFISHER_TIMEOUT",
            HistoryError::ExitNonZero { .. } => "KINGFISHER_EXIT",
            HistoryError::InvalidJson { .. } => "KINGFISHER_INVALID_JSON",
            HistoryError::MissingSecret { .. } => "KINGFISHER_MISSING_SECRET",
        }
    }

    /// Whether this error invalidates the whole scan.
    ///
    /// A finding without a secret is reported but does not fail the scan; the
    /// other variants mean no trustworthy result exists.
    pub const fn is_fatal(&self) -> bool {
        !matches!(self, HistoryError::MissingSecret { .. })
    }
}

/// Counters for one Kingfisher invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct HistoryStats {
    /// Complete JSON documents parsed.
    pub documents: u64,
    /// Every finding Kingfisher reported, AI or not.
    pub raw_findings: u64,
    /// Findings that passed the AI-rule filter and produced a secret.
    pub ai_findings: u64,
    /// Findings skipped by the AI-rule or path filter.
    pub skipped_findings: u64,
    /// AI findings whose secret could not be extracted.
    pub missing_secret: u64,
}

/// Result of one Kingfisher scan.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryResult {
    /// Deduplicated candidates, sorted by `(path, line, -confidence)`.
    pub candidates: Vec<Candidate>,
    /// Raw/AI/skipped counters.
    pub stats: HistoryStats,
    /// Coverage counters, or `None` when no complete scan produced them.
    pub coverage: Option<HistoryCoverage>,
    /// Fatal and per-finding errors, in order.
    pub errors: Vec<HistoryError>,
    /// The scan produced usable candidates but did not complete.
    pub partial: bool,
    /// Kingfisher was killed by the adapter timeout.
    pub timed_out: bool,
}

impl HistoryResult {
    /// An empty, successful result.
    pub fn empty() -> Self {
        Self {
            candidates: Vec::new(),
            stats: HistoryStats::default(),
            coverage: None,
            errors: Vec::new(),
            partial: false,
            timed_out: false,
        }
    }

    /// The first fatal error, if any.
    pub fn fatal_error(&self) -> Option<&HistoryError> {
        self.errors.iter().find(|error| error.is_fatal())
    }

    /// Whether the scan can be trusted as a complete result.
    pub fn is_complete(&self) -> bool {
        !self.partial && self.fatal_error().is_none()
    }

    /// Stable codes for every retained error.
    pub fn error_codes(&self) -> Vec<&'static str> {
        self.errors.iter().map(HistoryError::code).collect()
    }
}

/// Everything one Kingfisher invocation needs.
///
/// Construct with [`HistoryConfig::new`] (full history) or
/// [`HistoryConfig::head`] (working-tree only) and adjust the public fields.
#[derive(Debug, Clone)]
pub struct HistoryConfig {
    /// Repository name (`owner/repo`).
    pub repo: String,
    /// Repository discovery source copied onto candidates.
    pub repo_source: String,
    /// Discovery query copied onto candidates.
    pub discovery_query: String,
    /// Path Kingfisher scans (a bare history mirror or a HEAD checkout).
    pub target: PathBuf,
    /// Root used to relative paths and read YAML context.
    pub repo_dir: Option<PathBuf>,
    /// Kingfisher executable.
    pub binary: PathBuf,
    /// Full history or working tree only.
    pub git_history: GitHistory,
    /// Candidate scope (`history` or `head`).
    pub scope: String,
    /// `--jobs`.
    pub jobs: usize,
    /// Wall-clock timeout.
    pub timeout: Duration,
    /// `--max-file-size` in MiB.
    pub max_file_size_mb: u32,
    /// Optional `--rules-path`.
    pub rules_path: Option<String>,
    /// Optional `--rule`.
    pub rule: Option<String>,
    /// Optional `--branch`.
    pub branch: Option<String>,
    /// Include globs.
    pub include_paths: Vec<String>,
    /// Skip globs.
    pub skip_paths: Vec<String>,
    /// Include extensions.
    pub include_extensions: Vec<String>,
    /// Skip extensions.
    pub skip_extensions: Vec<String>,
    /// Whether vendor directories are eligible.
    pub include_vendor: bool,
    /// `--since-hours`.
    pub since_hours: u32,
    /// `--since-commit`.
    pub since_commit: Option<String>,
    /// Inclusive client-side upper bound on the commit date.
    pub history_until: String,
    /// Minimum confidence before the `LOW_CONFIDENCE` downgrade.
    pub min_confidence: f64,
    /// `--no-binary`.
    pub no_binary: bool,
    /// `--no-extract-archives`.
    pub no_extract_archives: bool,
    /// Synthetic canary keys.
    pub canary_keys: Vec<String>,
    /// HMAC pepper; `None` uses the 0.3.0 development pepper.
    pub pepper: Option<String>,
    /// Extra argv appended verbatim (fixture stub selectors).
    pub extra_args: Vec<String>,
    /// Extra child environment entries (fixture stubs, proxies).
    pub environment: Vec<(String, String)>,
}

impl HistoryConfig {
    /// A full-history configuration with the 0.3.0 defaults.
    pub fn new(
        repo: impl Into<String>,
        target: impl Into<PathBuf>,
        binary: impl Into<PathBuf>,
    ) -> Self {
        let target = target.into();
        Self {
            repo: repo.into(),
            repo_source: String::new(),
            discovery_query: String::new(),
            repo_dir: Some(target.clone()),
            target,
            binary: binary.into(),
            git_history: GitHistory::Full,
            scope: "history".to_owned(),
            jobs: akc_core::config::DEFAULT_KINGFISHER_JOBS,
            timeout: Duration::from_secs(akc_core::config::DEFAULT_KINGFISHER_TIMEOUT_SECS),
            max_file_size_mb: DEFAULT_MAX_FILE_SIZE_MB,
            rules_path: None,
            rule: None,
            branch: None,
            include_paths: Vec::new(),
            skip_paths: Vec::new(),
            include_extensions: Vec::new(),
            skip_extensions: Vec::new(),
            include_vendor: false,
            since_hours: 0,
            since_commit: None,
            history_until: String::new(),
            min_confidence: 0.0,
            no_binary: true,
            no_extract_archives: true,
            canary_keys: Vec::new(),
            pepper: None,
            extra_args: Vec::new(),
            environment: Vec::new(),
        }
    }

    /// A working-tree-only configuration (the optional Kingfisher HEAD pass).
    pub fn head(
        repo: impl Into<String>,
        target: impl Into<PathBuf>,
        binary: impl Into<PathBuf>,
    ) -> Self {
        let mut config = Self::new(repo, target, binary);
        config.git_history = GitHistory::None;
        config.scope = "head".to_owned();
        config
    }

    /// Project the mapping-relevant fields.
    pub fn mapping(&self) -> MappingConfig {
        MappingConfig {
            repo: self.repo.clone(),
            repo_source: self.repo_source.clone(),
            discovery_query: self.discovery_query.clone(),
            scope: self.scope.clone(),
            repo_dir: self.repo_dir.clone(),
            include_paths: self.include_paths.clone(),
            skip_paths: self.skip_paths.clone(),
            include_extensions: self.include_extensions.clone(),
            skip_extensions: self.skip_extensions.clone(),
            include_vendor: self.include_vendor,
            min_confidence: self.min_confidence,
            canary_keys: self.canary_keys.clone(),
            pepper: self.pepper.clone(),
            history_until: self.history_until.clone(),
        }
    }

    /// The equivalent low-level command.
    pub fn command(&self) -> KingfisherCommand {
        KingfisherCommand {
            binary: self.binary.clone(),
            target: self.target.clone(),
            git_history: self.git_history,
            jobs: self.jobs,
            max_file_size_mb: self.max_file_size_mb,
            rules_path: self.rules_path.clone(),
            rule: self.rule.clone(),
            branch: self.branch.clone(),
            include_paths: self.include_paths.clone(),
            skip_paths: self.skip_paths.clone(),
            include_extensions: self.include_extensions.clone(),
            skip_extensions: self.skip_extensions.clone(),
            include_vendor: self.include_vendor,
            since_hours: self.since_hours,
            since_commit: self.since_commit.clone(),
            no_binary: self.no_binary,
            no_extract_archives: self.no_extract_archives,
            timeout: self.timeout,
            extra_args: self.extra_args.clone(),
            environment: self.environment.clone(),
        }
    }
}

/// Run one Kingfisher scan and normalise the result.
///
/// The binary is checked before spawning so a missing tool is a stable
/// `KINGFISHER_MISSING` result instead of a platform-dependent spawn error.
pub fn run(config: &HistoryConfig) -> HistoryResult {
    let mut result = HistoryResult::empty();
    if config.binary.as_os_str().is_empty() || !config.binary.exists() {
        result.errors.push(HistoryError::MissingBinary {
            path: config.binary.display().to_string(),
        });
        return result;
    }

    let output = execute(&config.command());
    if let Some(detail) = output.spawn_error {
        result.errors.push(HistoryError::Spawn { detail });
        return result;
    }
    if output.timed_out {
        result.timed_out = true;
        result.partial = true;
        result.errors.push(HistoryError::Timeout {
            timeout_secs: config.timeout.as_secs(),
        });
        // Documents written before the kill are still usable; coverage is not,
        // because the traversal did not finish.
        let (documents, _) = parse_prefix(&output.stdout);
        let mapping = map_documents(&documents, &config.mapping());
        merge_mapping(&mut result, mapping, documents.len());
        return result;
    }
    if output.stdout_truncated {
        result.errors.push(HistoryError::InvalidJson {
            detail: format!("stdout exceeded the {MAX_STDOUT_BYTES} byte capture cap"),
        });
        return result;
    }
    if !kingfisher_exit_is_success(output.exit_code) {
        result.errors.push(HistoryError::ExitNonZero {
            status: output.exit_code,
            stderr: output.stderr_tail,
        });
        return result;
    }

    let documents = match parse_stream(&output.stdout) {
        Ok(documents) => documents,
        Err(error) => {
            result.errors.push(HistoryError::InvalidJson {
                detail: error.to_string(),
            });
            return result;
        }
    };
    let coverage = coverage_from_documents(&documents);
    let mapping = map_documents(&documents, &config.mapping());
    merge_mapping(&mut result, mapping, documents.len());
    result.coverage = Some(coverage);
    result
}

/// Kingfisher uses 0, 1 and 200 as successful scanner exits; any other code is
/// a fatal adapter error, matching the Python source.
fn kingfisher_exit_is_success(exit_code: Option<i32>) -> bool {
    matches!(exit_code, Some(0 | 1 | 200))
}

/// Full-history alias for [`run`] (the configuration selects the mode).
pub fn scan_history(config: &HistoryConfig) -> HistoryResult {
    run(config)
}

/// Optional Kingfisher HEAD alias for [`run`].
pub fn scan_head(config: &HistoryConfig) -> HistoryResult {
    run(config)
}

fn merge_mapping(result: &mut HistoryResult, mapping: MappingOutcome, documents: usize) {
    result.candidates = mapping.candidates;
    result.stats = mapping.stats;
    result.stats.documents = u64::try_from(documents).unwrap_or(u64::MAX);
    result.errors.extend(mapping.errors);
}

/// `git checkout -f <reference>` in a prepared working tree.
///
/// akc-git's cache deliberately never checks out; the optional Kingfisher HEAD
/// adapter needs a working copy because `--git-history none` inspects files.
///
/// # Errors
///
/// Returns the underlying git error (missing checkout, dirty index, timeout).
pub fn checkout(repo_dir: &Path, reference: &str) -> akc_git::Result<()> {
    Git::new().run(Some(repo_dir), &["checkout", "-f", reference])?;
    Ok(())
}

/// Count the entries of `HEAD` in a prepared repository.
///
/// The optional Kingfisher HEAD pass uses this to apply the large-repository
/// policy (`--large-repo-files`, `--large-repo-mode`) before paying for a
/// checkout.
///
/// # Errors
///
/// Returns the underlying git error.
pub fn count_head_files(repo_dir: &Path) -> akc_git::Result<u64> {
    let output = Git::new().run(
        Some(repo_dir),
        &["ls-tree", "-r", "--name-only", "-z", "HEAD"],
    )?;
    Ok(output
        .stdout
        .iter()
        .filter(|byte| **byte == 0)
        .count()
        .try_into()
        .unwrap_or(u64::MAX))
}

/// Read `kingfisher --version`.
///
/// # Errors
///
/// Returns [`HistoryError::MissingBinary`] when the executable is absent and a
/// timeout/exit/start error when the probe fails.
pub fn version(binary: &Path) -> Result<String, HistoryError> {
    if binary.as_os_str().is_empty() || !binary.exists() {
        return Err(HistoryError::MissingBinary {
            path: binary.display().to_string(),
        });
    }
    let output = run_program(binary, &["--version".to_owned()], VERSION_TIMEOUT, &[]);
    if let Some(detail) = output.spawn_error {
        return Err(HistoryError::Spawn { detail });
    }
    if output.timed_out {
        return Err(HistoryError::Timeout {
            timeout_secs: VERSION_TIMEOUT.as_secs(),
        });
    }
    if output.exit_code != Some(0) {
        return Err(HistoryError::ExitNonZero {
            status: output.exit_code,
            stderr: output.stderr_tail,
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_binary_is_a_stable_error() {
        let config = HistoryConfig::new(
            "owner/repo",
            std::env::temp_dir(),
            std::env::temp_dir().join("definitely-missing-kingfisher"),
        );
        let result = run(&config);
        assert_eq!(result.error_codes(), vec!["KINGFISHER_MISSING"]);
        assert!(result.candidates.is_empty());
        assert!(result.coverage.is_none());
        assert!(!result.partial);
        assert!(result.fatal_error().is_some());
    }

    #[test]
    fn kingfisher_accepts_documented_success_exit_codes() {
        for code in [0, 1, 200] {
            assert!(kingfisher_exit_is_success(Some(code)));
        }
        for code in [None, Some(2), Some(3), Some(137)] {
            assert!(!kingfisher_exit_is_success(code), "{code:?}");
        }
    }

    #[test]
    fn head_configuration_uses_git_history_none() {
        let config = HistoryConfig::head("owner/repo", "/tmp/repo", "/tmp/kingfisher");
        assert_eq!(config.git_history, GitHistory::None);
        assert_eq!(config.scope, "head");
        let args = config.command().args();
        let index = args
            .iter()
            .position(|arg| arg == "--git-history")
            .expect("--git-history present");
        assert_eq!(args[index + 1], "none");
    }

    #[test]
    fn coverage_is_absent_when_no_complete_scan_ran() {
        let result = HistoryResult::empty();
        assert!(result.coverage.is_none());
        assert!(result.is_complete());
    }
}
