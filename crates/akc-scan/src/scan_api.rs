//! Gitee tree/blob API HEAD mode (`--head-mode api`).
//!
//! The mode is the 0.3.0 `head_scan.HeadScanner`: instead of cloning the
//! repository, it asks the Gitee API for the recursive tree, ranks the returned
//! blobs with the same selection rules as the built-in scanner, fetches their
//! contents and feeds them through the same rule, classification and statistics
//! path. Nothing is cloned or checked out.
//!
//! # Semantics
//!
//! * The recursive tree is requested once through [`TreeBlobSource::list_tree`].
//! * A `tree.truncated` answer is recorded as
//!   [`PartialReason::TreeTruncated`]: the API returned only part of the
//!   repository, so the run must never be reported as complete coverage.
//! * API mode has its own file cap, [`API_MAX_FILES`] (`250`, the 0.3.0
//!   `HeadScanner` default). It deliberately does not inherit
//!   [`HeadConfig::max_files`], whose `20 000` default belongs to the built-in
//!   shallow scan.
//! * Blobs are fetched concurrently (`fetch_workers`, six by default) but
//!   processed in selection order, so candidates, counters and deduplication
//!   are deterministic and match the built-in scan for the same tree.
//! * A failed tree listing aborts the repository with [`ScanError::Api`]; a
//!   failed per-blob fetch is counted as [`SkipReason::ReadError`] and the scan
//!   continues, exactly like 0.3.0.
//!
//! The source is injected through [`TreeBlobSource`] so tests (and future
//! transports) can run without a network; [`GiteeClient`] is the production
//! implementation.
//!
//! # Example
//!
//! ```no_run
//! use akc_core::models::RepoInfo;
//! use akc_gitee::{GiteeClient, GiteeConfig};
//! use akc_rules::RuleSet;
//! use akc_scan::{HeadConfig, scan_api::scan_repo_api};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let client = GiteeClient::new(GiteeConfig::default())?;
//! let rules = RuleSet::load_default()?;
//! let repo = RepoInfo::new("owner/repo");
//! let result = scan_repo_api(&client, repo, rules, &HeadConfig::default()).await?;
//! println!("{} candidates", result.findings.len());
//! # Ok(())
//! # }
//! ```

use std::collections::HashSet;
use std::time::Instant;

use akc_core::config::{API_HEAD_MAX_FILES, DEFAULT_FETCH_WORKERS};
use akc_core::models::RepoInfo;
use akc_git::{EntryKind, TreeEntry};
use akc_gitee::{GiteeClient, GiteeError, TreeEntry as GiteeTreeEntry, TreeEntryKind};
use akc_rules::RuleSet;
use async_trait::async_trait;
use futures::future::join_all;

use crate::HeadConfig;
use crate::scan::{HeadScanRequest, HeadScanResult, HeadScanner, PartialReason, ScanError};
use crate::select::{SelectedFile, SkipReason, select_files};

/// File cap of an API-mode HEAD scan.
///
/// 0.3.0's API `HeadScanner` ranks at most `250` files; the built-in scanner's
/// `20 000` [`HeadConfig::max_files`] is a different budget and is not used
/// here.
pub const API_MAX_FILES: usize = API_HEAD_MAX_FILES;

/// Key under which a truncated API tree is recorded in [`RepoInfo::metadata`].
pub const TREE_TRUNCATED_METADATA: &str = "tree_truncated";

/// Object type of one API tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiEntryKind {
    /// A file.
    Blob,
    /// A directory.
    Tree,
    /// A submodule commit.
    Commit,
    /// A type this client does not know.
    Other(String),
}

impl ApiEntryKind {
    /// The Gitee API type string.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Other(other) => other,
        }
    }

    /// Whether this entry is a file whose content can be read.
    pub fn is_blob(&self) -> bool {
        matches!(self, Self::Blob)
    }
}

/// One entry of a recursive Gitee tree listing.
///
/// Only [`ApiEntryKind::Blob`] entries are scanned; trees and submodules are
/// listed because the API returns them in one flat array.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiTreeEntry {
    /// Repository-relative path.
    pub path: String,
    /// Blob or tree object id; this becomes `Candidate::blob_oid` for a blob.
    pub sha: String,
    /// Blob size in bytes when the API reported one.
    pub size: Option<u64>,
    /// Git file mode string when the API reported one.
    pub mode: Option<String>,
    /// Entry type.
    pub kind: ApiEntryKind,
}

impl ApiTreeEntry {
    /// Whether this entry is a file whose content can be read.
    pub fn is_blob(&self) -> bool {
        self.kind.is_blob()
    }

    /// Convert to the shared selection entry, preserving path, object id and
    /// the API's optional size.
    fn to_tree_entry(&self) -> TreeEntry {
        let kind = match self.kind {
            ApiEntryKind::Blob => EntryKind::Blob,
            ApiEntryKind::Commit => EntryKind::Commit,
            ApiEntryKind::Tree | ApiEntryKind::Other(_) => EntryKind::Tree,
        };
        let default_mode = if kind == EntryKind::Blob {
            0o100644
        } else {
            0o040000
        };
        TreeEntry {
            path: self.path.clone(),
            oid: self.sha.clone(),
            mode: self
                .mode
                .as_deref()
                .and_then(|mode| u32::from_str_radix(mode, 8).ok())
                .unwrap_or(default_mode),
            size: self.size,
            kind,
        }
    }
}

impl From<GiteeTreeEntry> for ApiTreeEntry {
    fn from(entry: GiteeTreeEntry) -> Self {
        let kind = match entry.kind {
            TreeEntryKind::Blob => ApiEntryKind::Blob,
            TreeEntryKind::Tree => ApiEntryKind::Tree,
            TreeEntryKind::Commit => ApiEntryKind::Commit,
            TreeEntryKind::Other(other) => ApiEntryKind::Other(other),
        };
        Self {
            path: entry.path,
            sha: entry.sha,
            size: entry.size,
            mode: entry.mode,
            kind,
        }
    }
}

/// One recursive Gitee tree answer.
///
/// `truncated` is part of the answer because the API may return only a prefix
/// of a large tree; the scan must record that as partial coverage instead of
/// pretending the listed entries are the whole repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApiTreeListing {
    /// Entries in API order.
    pub entries: Vec<ApiTreeEntry>,
    /// Whether the API truncated the listing.
    pub truncated: bool,
}

/// The two Gitee operations an API-mode HEAD scan needs.
///
/// Implementations are injected so the scanner never depends on a live network
/// in tests; [`GiteeClient`] is the production adapter. The trait is
/// object-safe, so a runtime-selected source can be used behind [`HeadSource`].
#[async_trait]
pub trait TreeBlobSource: Send + Sync {
    /// Recursively list `repo` at `git_ref` (a branch, tag or commit).
    async fn list_tree(&self, repo: &str, git_ref: &str) -> Result<ApiTreeListing, GiteeError>;

    /// Read one blob by object id.
    async fn get_blob(&self, repo: &str, sha: &str) -> Result<Vec<u8>, GiteeError>;
}

/// Object-safe alias for a shared [`TreeBlobSource`].
///
/// `&HeadSource` is `&dyn TreeBlobSource`; generic callers should stay on the
/// trait itself.
pub type HeadSource = dyn TreeBlobSource;

#[async_trait]
impl TreeBlobSource for GiteeClient {
    async fn list_tree(&self, repo: &str, git_ref: &str) -> Result<ApiTreeListing, GiteeError> {
        let listing = GiteeClient::list_tree_page(self, repo, git_ref).await?;
        Ok(ApiTreeListing {
            entries: listing
                .entries
                .into_iter()
                .map(ApiTreeEntry::from)
                .collect(),
            truncated: listing.truncated,
        })
    }

    async fn get_blob(&self, repo: &str, sha: &str) -> Result<Vec<u8>, GiteeError> {
        GiteeClient::get_blob(self, repo, sha).await
    }
}

/// Optional settings of one API-mode HEAD scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiScanOptions {
    /// Branch, tag or commit to list; empty resolves the repository's default
    /// branch (`metadata["default_branch"]`, else `master`, like 0.3.0).
    pub branch: String,
    /// Blobs fetched concurrently; clamped to at least one.
    pub fetch_workers: usize,
    /// Per-run API file cap. `None` keeps the 0.3.0 constructor default of 250;
    /// the CLI passes its configured `--max-files` value explicitly.
    pub max_files: Option<usize>,
}

impl Default for ApiScanOptions {
    fn default() -> Self {
        Self {
            branch: String::new(),
            fetch_workers: DEFAULT_FETCH_WORKERS,
            max_files: None,
        }
    }
}

impl ApiScanOptions {
    /// The ref the tree API is asked for.
    ///
    /// The explicit [`Self::branch`] wins; otherwise repository metadata's
    /// `default_branch` is used and `master` is the final fallback, matching
    /// 0.3.0's `branch or metadata.get("default_branch") or "master"`.
    pub fn resolved_branch(&self, repo: &RepoInfo) -> String {
        if !self.branch.is_empty() {
            return self.branch.clone();
        }
        match repo.metadata_str("default_branch") {
            Some(branch) if !branch.is_empty() => branch.to_owned(),
            _ => "master".to_owned(),
        }
    }

    /// Effective fetch concurrency (`fetch_workers` at least one).
    pub fn resolved_fetch_workers(&self) -> usize {
        self.fetch_workers.max(1)
    }

    /// Effective API file cap.
    pub fn resolved_max_files(&self) -> usize {
        self.max_files.unwrap_or(API_MAX_FILES)
    }
}

/// Run one API-mode HEAD scan with the default settings.
///
/// This is the minimal entry point required for `--head-mode api`: it uses the
/// repository's default branch, six fetch workers, the frozen rules in
/// `ruleset` and the budgets/filters in `config`. Callers that need a specific
/// branch, pepper, canary set or confidence floor build a [`HeadScanner`] and
/// call [`HeadScanner::scan_api`] instead.
pub async fn scan_repo_api<S>(
    source: &S,
    repo: RepoInfo,
    ruleset: RuleSet,
    config: &HeadConfig,
) -> Result<HeadScanResult, ScanError>
where
    S: TreeBlobSource + ?Sized,
{
    HeadScanner::from_rules(config.clone(), ruleset)
        .scan_api(
            source,
            &HeadScanRequest::new(repo),
            &ApiScanOptions::default(),
        )
        .await
}

impl HeadScanner {
    /// Scan one repository through the Gitee tree/blob API.
    ///
    /// The repository is identified by `request.repo`; it is never cloned or
    /// checked out. The returned candidates use `scope = "head"` and the API
    /// blob `sha` as `blob_oid`, exactly like the built-in scanner.
    ///
    /// # Errors
    ///
    /// Returns [`ScanError::Api`] when the recursive tree listing fails.
    /// A failed per-blob fetch is not an error: it is counted as
    /// [`SkipReason::ReadError`], matching 0.3.0's API scanner.
    pub async fn scan_api<S>(
        &self,
        source: &S,
        request: &HeadScanRequest,
        options: &ApiScanOptions,
    ) -> Result<HeadScanResult, ScanError>
    where
        S: TreeBlobSource + ?Sized,
    {
        let started = Instant::now();
        let branch = options.resolved_branch(&request.repo);
        let listing = source.list_tree(&request.repo.full_name, &branch).await?;

        let entries: Vec<TreeEntry> = listing
            .entries
            .iter()
            .map(ApiTreeEntry::to_tree_entry)
            .collect();
        let config = api_config(self.config(), options);
        let selection = select_files(&entries, &config);
        let mut accumulator = self.new_accumulator(selection.blobs_total);
        for (reason, amount) in &selection.skipped {
            accumulator.record_skips(*reason, *amount);
        }
        if listing.truncated {
            // The listing is what we have, not the whole repository.
            accumulator.mark_partial(PartialReason::TreeTruncated);
        }
        if selection.truncated {
            accumulator.mark_partial(PartialReason::MaxFiles);
        }

        let chunk = options.resolved_fetch_workers();
        let mut seen_oids: HashSet<&str> = HashSet::new();
        let mut offset = 0;
        while offset < selection.files.len() {
            if config.max_total_bytes > 0 && accumulator.total_bytes >= config.max_total_bytes {
                let remaining = (selection.files.len() - offset) as u64;
                accumulator.record_skips(SkipReason::TotalBytes, remaining);
                accumulator.mark_partial(PartialReason::TotalBytes);
                break;
            }
            let end = (offset + chunk).min(selection.files.len());
            let mut wanted: Vec<&SelectedFile> = Vec::with_capacity(end - offset);
            for file in &selection.files[offset..end] {
                if !seen_oids.insert(file.oid.as_str()) {
                    accumulator.record_skips(SkipReason::DuplicateOid, 1);
                    continue;
                }
                wanted.push(file);
            }
            offset = end;
            if wanted.is_empty() {
                continue;
            }

            let responses = join_all(
                wanted
                    .iter()
                    .map(|file| source.get_blob(&request.repo.full_name, &file.oid)),
            )
            .await;
            for (file, response) in wanted.iter().zip(responses) {
                match response {
                    Ok(data) => {
                        self.consume_blob(
                            &config,
                            &mut accumulator,
                            &file.path,
                            &file.oid,
                            &data,
                            request,
                        );
                    }
                    Err(error) => {
                        // 0.3.0 counted a failed API fetch as one skipped blob
                        // and kept scanning the rest of the repository.
                        tracing::debug!(
                            repo = %request.repo.full_name,
                            path = %file.path,
                            error = %error,
                            "api blob fetch failed"
                        );
                        accumulator.record_skips(SkipReason::ReadError, 1);
                        accumulator.mark_partial(PartialReason::ReadError);
                    }
                }
            }
        }

        let mut result = self.finish_result(accumulator, request, started);
        if listing.truncated {
            result
                .repo
                .metadata
                .insert(TREE_TRUNCATED_METADATA.to_owned(), true.into());
        }
        Ok(result)
    }
}

/// The selection configuration of an API-mode scan.
///
/// API mode has a frozen file cap; every other budget and filter is shared with
/// the built-in scan.
fn api_config(config: &HeadConfig, options: &ApiScanOptions) -> HeadConfig {
    HeadConfig {
        max_files: options.resolved_max_files(),
        // The Python API HeadScanner has no aggregate byte budget; only the
        // per-file cap applies.
        max_total_bytes: 0,
        ..config.clone()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;

    fn repo_with_default_branch(branch: &str) -> RepoInfo {
        let mut repo = RepoInfo::new("owner/repo");
        repo.metadata.insert(
            "default_branch".to_owned(),
            Value::String(branch.to_owned()),
        );
        repo
    }

    #[test]
    fn api_file_cap_is_the_030_default() {
        assert_eq!(API_MAX_FILES, 250);
        assert_eq!(API_MAX_FILES, API_HEAD_MAX_FILES);
    }

    #[test]
    fn branch_resolution_prefers_the_explicit_option() {
        let options = ApiScanOptions::default();
        assert_eq!(
            options.resolved_branch(&RepoInfo::new("owner/repo")),
            "master"
        );
        assert_eq!(
            options.resolved_branch(&repo_with_default_branch("main")),
            "main"
        );

        let options = ApiScanOptions {
            branch: "release/v1".to_owned(),
            ..ApiScanOptions::default()
        };
        assert_eq!(
            options.resolved_branch(&repo_with_default_branch("main")),
            "release/v1"
        );
    }

    #[test]
    fn fetch_workers_never_drop_below_one() {
        assert_eq!(ApiScanOptions::default().resolved_fetch_workers(), 6);
        let options = ApiScanOptions {
            fetch_workers: 0,
            ..ApiScanOptions::default()
        };
        assert_eq!(options.resolved_fetch_workers(), 1);
    }

    #[test]
    fn gitee_tree_entries_keep_path_sha_size_mode_and_kind() {
        let gitee = GiteeTreeEntry {
            path: "config/settings.env".to_owned(),
            sha: "blob-sha".to_owned(),
            kind: TreeEntryKind::Blob,
            size: Some(42),
            mode: Some("100644".to_owned()),
        };
        let entry = ApiTreeEntry::from(gitee);
        assert_eq!(entry.path, "config/settings.env");
        assert_eq!(entry.sha, "blob-sha");
        assert_eq!(entry.size, Some(42));
        assert_eq!(entry.mode.as_deref(), Some("100644"));
        assert!(entry.is_blob());
        assert_eq!(entry.kind.as_str(), "blob");

        let tree = entry.to_tree_entry();
        assert_eq!(tree.oid, entry.sha);
        assert_eq!(tree.mode, 0o100644);
        assert_eq!(tree.kind, EntryKind::Blob);
    }

    #[test]
    fn non_blob_entries_are_not_selected() {
        let entry = ApiTreeEntry {
            path: "src".to_owned(),
            sha: "tree-sha".to_owned(),
            size: None,
            mode: None,
            kind: ApiEntryKind::Tree,
        };
        assert!(!entry.is_blob());
        assert_eq!(entry.to_tree_entry().kind, EntryKind::Tree);
        assert_eq!(
            ApiEntryKind::Other("tag".to_owned()).as_str(),
            "tag",
            "unknown API types stay visible"
        );
    }

    #[test]
    fn api_config_replaces_only_the_file_cap() {
        let config = HeadConfig {
            max_files: 7,
            max_file_bytes: 11,
            max_total_bytes: 13,
            include_vendor: true,
            ..HeadConfig::default()
        };
        let api = api_config(&config, &ApiScanOptions::default());
        assert_eq!(api.max_files, API_MAX_FILES);
        assert_eq!(api.max_file_bytes, 11);
        assert_eq!(api.max_total_bytes, 0);
        assert!(api.include_vendor);

        let configured = ApiScanOptions {
            max_files: Some(12_000),
            ..ApiScanOptions::default()
        };
        assert_eq!(api_config(&config, &configured).max_files, 12_000);
    }
}
