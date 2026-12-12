//! Built-in HEAD scanner for ai-key-scanner.
//!
//! The crate turns one repository's HEAD tree into classified candidates
//! without checking out a working tree:
//!
//! * [`HeadConfig`] holds every selection and budget knob with the 0.3.0
//!   defaults (`max_files = 20 000`, `max_file_bytes = 2 MiB`,
//!   `max_total_bytes = 128 MiB`, `large_repo_files = 5 000`).
//! * [`HeadScanner`] owns the frozen 72-rule [`akc_rules::RuleSet`], the fake
//!   filter configuration and the canary set; [`HeadScanner::scan_repo`] ensures
//!   the `head` git-cache tier and scans it, [`HeadScanner::scan_dir`] scans any
//!   repository whose `HEAD` is the target.
//! * [`scan_api::scan_repo_api`] is the `--head-mode api` path: it reads a
//!   recursive tree and its blobs through [`scan_api::TreeBlobSource`] (the
//!   production implementation is [`akc_gitee::GiteeClient`]) and never clones
//!   the repository. It has its own `250`-file cap and reports a truncated tree
//!   as [`PartialReason::TreeTruncated`].
//! * [`HeadScanResult`] carries the candidates (dropped ones included), the
//!   [`akc_core::models::ScanStats`] counters, the run-level [`PartialReason`]s
//!   and the large-repository flag.
//!
//! # Candidate production
//!
//! For every rule hit the scan layer builds an
//! [`akc_core::models::Candidate`] with `scope = "head"`, the blob id, a
//! fingerprint, the 1-based line number and trimmed line text from one
//! [`LineIndex`] per file, and the classification fields filled by
//! [`akc_classify::classify_candidate`]: `candidate_class`, `key_verdict`,
//! `context_class`, `context_flags`, the confidence penalty and the legacy
//! `status`/`reasons`. Hits that differ only by rule are deduplicated on
//! `(raw_key, path, line, blob_oid)`, keeping the highest confidence.
//!
//! # Partial runs
//!
//! Exceeding the applicable file cap, the total decoded byte budget or the
//! API's tree limit makes the scan [`HeadScanResult::is_partial`] with a
//! [`PartialReason`]. Partial is a run-level state (DESIGN §6.3 invariant 6):
//! the repository status stays whatever the caller writes (`done`/`failed`),
//! and nothing here writes status.
//!
//! # Example
//!
//! ```no_run
//! use akc_core::models::RepoInfo;
//! use akc_git::{CloneOptions, GitCache};
//! use akc_scan::{HeadConfig, HeadScanRequest, HeadScanner};
//!
//! let scanner = HeadScanner::new(HeadConfig::default()).expect("frozen rules load");
//! let cache = GitCache::new("cache");
//! let request = HeadScanRequest::new(RepoInfo::new("owner/repo"));
//! let result = scanner
//!     .scan_repo(&cache, &request, &CloneOptions::default())
//!     .expect("head scan");
//! assert!(!result.is_partial());
//! for candidate in result.survivors() {
//!     println!("{}:{} {}", candidate.path, candidate.line, candidate.provider);
//! }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod line_index;
mod scan;
pub mod scan_api;
mod select;

use akc_core::RunParams;
use akc_core::config::{
    DEFAULT_HEAD_TOTAL_BYTES, DEFAULT_LARGE_REPO_FILES, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_FILES,
};

pub use line_index::LineIndex;
pub use scan::{
    HeadScanRequest, HeadScanResult, HeadScanner, PartialReason, REPO_SOURCE_KEYWORD, SCOPE_HEAD,
    ScanError,
};
pub use scan_api::{
    API_MAX_FILES, ApiEntryKind, ApiScanOptions, ApiTreeEntry, ApiTreeListing, HeadSource,
    TREE_TRUNCATED_METADATA, TreeBlobSource, scan_repo_api,
};
pub use select::{SelectedFile, Selection, SkipReason, path_priority, select_files, skip_reason};

/// Bytes of a blob sampled for the printable ratio (0.3.0 `is_probably_text`).
const TEXT_SAMPLE_BYTES: usize = 8192;

/// Minimum printable ratio for a blob to count as text (0.3.0).
const TEXT_PRINTABLE_RATIO: f64 = 0.85;

/// Selection and budget settings for one built-in HEAD scan.
///
/// The defaults are the 0.3.0 CLI defaults, re-used from
/// [`akc_core::config`] so the scanner, the CLI and the panel cannot drift
/// apart. [`HeadConfig::from_run_params`] maps a [`RunParams`] onto this type.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadConfig {
    /// Maximum number of files ranked (and then read) per repository.
    ///
    /// 0.3.0 `--max-files`, default `20 000`.
    pub max_files: usize,
    /// Maximum size of one blob, in bytes. Default `2 MiB`.
    pub max_file_bytes: u64,
    /// Total decoded-byte budget per repository, in bytes.
    ///
    /// 0.3.0 `--head-total-bytes`, default `128 MiB`; see
    /// [`HeadConfig::head_total_bytes`].
    pub max_total_bytes: u64,
    /// Whether `vendor/` and `node_modules/` contents are scanned.
    pub include_vendor: bool,
    /// Include globs; when non-empty a path must match one of them.
    pub include_paths: Vec<String>,
    /// Exclude globs; a matching path is skipped.
    pub skip_paths: Vec<String>,
    /// Include extensions; when non-empty a path's extension must be listed.
    pub include_extensions: Vec<String>,
    /// Exclude extensions.
    pub skip_extensions: Vec<String>,
    /// Blob count above which the repository counts as large.
    ///
    /// 0.3.0 `--large-repo-files`, default `5 000`. Kingfisher HEAD detection is
    /// skipped for large repositories in `large_repo_mode=builtin`.
    pub large_repo_files: u64,
}

impl Default for HeadConfig {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_FILES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            max_total_bytes: DEFAULT_HEAD_TOTAL_BYTES,
            include_vendor: false,
            include_paths: Vec::new(),
            skip_paths: Vec::new(),
            include_extensions: Vec::new(),
            skip_extensions: Vec::new(),
            large_repo_files: DEFAULT_LARGE_REPO_FILES,
        }
    }
}

impl HeadConfig {
    /// Build the scanner configuration from the run parameters.
    ///
    /// `params.head_total_bytes` is the 0.3.0 CLI spelling of the decoded byte
    /// budget and becomes [`HeadConfig::max_total_bytes`].
    pub fn from_run_params(params: &RunParams) -> Self {
        Self {
            max_files: params.max_files,
            max_file_bytes: params.max_file_bytes,
            max_total_bytes: params.head_total_bytes,
            include_vendor: params.include_vendor,
            include_paths: params.include_paths.clone(),
            skip_paths: params.skip_paths.clone(),
            include_extensions: params.include_extensions.clone(),
            skip_extensions: params.skip_extensions.clone(),
            large_repo_files: params.large_repo_files,
        }
    }

    /// The total decoded-byte budget under its 0.3.0 CLI name.
    ///
    /// `--head-total-bytes` is the flag users know; the field that implements it
    /// is [`HeadConfig::max_total_bytes`].
    pub fn head_total_bytes(&self) -> u64 {
        self.max_total_bytes
    }

    /// Whether a repository with `blobs_total` blobs is above the threshold.
    ///
    /// 0.3.0 used `len(files) <= large_repo_files` as "small", so equal counts
    /// are not large.
    pub fn is_large_repo(&self, blobs_total: u64) -> bool {
        blobs_total > self.large_repo_files
    }
}

/// Whether `data` looks like text rather than binary.
///
/// Decide whether `data` is readable text rather than binary.
///
/// This follows the current Python `util.is_probably_text`: empty content is
/// not text, a NUL byte in the 8 KiB sample marks a binary blob, valid UTF-8 is
/// judged by Unicode characters, and non-UTF-8 input uses the control-byte
/// ratio. Counting only ASCII bytes made every Chinese/Japanese/Korean
/// document look binary even when it was plainly readable source or Markdown.
pub fn is_probably_text(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    let sample = &data[..data.len().min(TEXT_SAMPLE_BYTES)];
    if sample.contains(&0) {
        return false;
    }
    if let Ok(text) = std::str::from_utf8(sample) {
        if text.is_empty() {
            return false;
        }
        let printable = text
            .chars()
            .filter(|character| !character.is_control() || matches!(*character, '\n' | '\r' | '\t'))
            .count();
        return printable as f64 / text.chars().count() as f64 >= TEXT_PRINTABLE_RATIO;
    }

    // Not UTF-8 (for example Latin-1 or GBK). Bytes above 0x7f may be text, so
    // control characters are the reliable binary signal.
    let controls = sample
        .iter()
        .filter(|byte| **byte < 32 && !matches!(**byte, b'\n' | b'\r' | b'\t'))
        .count();
    controls as f64 / sample.len() as f64 <= 0.02
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_matches_the_030_cli() {
        let config = HeadConfig::default();
        assert_eq!(config.max_files, 20_000);
        assert_eq!(config.max_file_bytes, 2 * 1024 * 1024);
        assert_eq!(config.max_total_bytes, 128 * 1024 * 1024);
        assert_eq!(config.head_total_bytes(), 128 * 1024 * 1024);
        assert_eq!(config.large_repo_files, 5_000);
        assert!(!config.include_vendor);
        assert!(config.include_paths.is_empty());
        assert!(config.skip_paths.is_empty());
        assert!(config.include_extensions.is_empty());
        assert!(config.skip_extensions.is_empty());
    }

    #[test]
    fn run_params_map_onto_the_config() {
        let params = RunParams {
            max_files: 7,
            max_file_bytes: 11,
            head_total_bytes: 13,
            include_vendor: true,
            include_paths: vec!["config/*".to_owned()],
            skip_paths: vec!["*.md".to_owned()],
            include_extensions: vec!["env".to_owned()],
            skip_extensions: vec!["txt".to_owned()],
            large_repo_files: 17,
            ..RunParams::default()
        };
        let config = HeadConfig::from_run_params(&params);
        assert_eq!(config.max_files, 7);
        assert_eq!(config.max_file_bytes, 11);
        assert_eq!(config.max_total_bytes, 13);
        assert_eq!(config.head_total_bytes(), 13);
        assert!(config.include_vendor);
        assert_eq!(config.include_paths, vec!["config/*".to_owned()]);
        assert_eq!(config.skip_paths, vec!["*.md".to_owned()]);
        assert_eq!(config.include_extensions, vec!["env".to_owned()]);
        assert_eq!(config.skip_extensions, vec!["txt".to_owned()]);
        assert_eq!(config.large_repo_files, 17);
    }

    #[test]
    fn large_repo_threshold_is_strictly_greater_than() {
        let config = HeadConfig {
            large_repo_files: 5,
            ..HeadConfig::default()
        };
        assert!(!config.is_large_repo(5));
        assert!(config.is_large_repo(6));
    }

    #[test]
    fn empty_content_is_not_text() {
        assert!(!is_probably_text(b""));
    }

    #[test]
    fn nul_in_the_sample_makes_it_binary() {
        let mut data = vec![b'a'; 100];
        data[99] = 0;
        assert!(!is_probably_text(&data));

        let mut late = vec![b'a'; TEXT_SAMPLE_BYTES + 100];
        late[TEXT_SAMPLE_BYTES + 50] = 0;
        assert!(
            is_probably_text(&late),
            "the NUL probe only covers the sampled bytes"
        );
    }

    #[test]
    fn printable_ratio_decides() {
        // 85 % printable is text, 84 % is not.
        let mut text = vec![b'a'; 1000];
        for byte in text.iter_mut().skip(850) {
            *byte = 0x7f;
        }
        assert!(is_probably_text(&text));
        let mut binary = vec![b'a'; 1000];
        for byte in binary.iter_mut().skip(840) {
            *byte = 0x7f;
        }
        assert!(!is_probably_text(&binary));
    }

    #[test]
    fn utf8_text_and_control_characters() {
        let mut mostly_ascii = format!("OPENAI_API_KEY={}\n", "A".repeat(32)).repeat(8);
        mostly_ascii.push_str("# 中文注释\n");
        assert!(is_probably_text(mostly_ascii.as_bytes()));
        assert!(is_probably_text(b"a\r\nb\tc"));
        assert!(is_probably_text("中文注释".as_bytes()));
        assert!(is_probably_text(
            "# 夜笺\n\n一个静态便签网页，包含 OPENAI_API_KEY 配置。".as_bytes()
        ));
    }

    #[test]
    fn non_utf8_control_ratio_still_rejects_binary() {
        assert!(is_probably_text(b"caf\xe9 au lait\n"));
        let binary = [0x61, 0x01, 0x02, 0x03, 0x04, 0x05];
        assert!(!is_probably_text(&binary));
    }
}
