//! Behaviour of the Gitee API HEAD mode (`--head-mode api`).
//!
//! Every test drives the scanner through a fake [`TreeBlobSource`], so the suite
//! runs offline. The parity test builds that fake from a throw-away git
//! repository and asserts that the API path produces exactly the same
//! candidates and counters as the built-in `git ls-tree`/`cat-file` path.

mod common;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use akc_core::models::RepoInfo;
use akc_git::{CatFile, EntryKind as GitEntryKind, list_tree};
use akc_gitee::{GiteeClient, GiteeConfig, GiteeError};
use akc_rules::RuleSet;
use akc_scan::scan_api::{
    ApiEntryKind, ApiScanOptions, ApiTreeEntry, ApiTreeListing, HeadSource, TreeBlobSource,
    scan_repo_api,
};
use akc_scan::{API_MAX_FILES, HeadConfig, HeadScanRequest, HeadScanner, PartialReason, ScanError};
use async_trait::async_trait;
use common::{TempRepo, request, scanner, valid_key};

/// One in-memory [`TreeBlobSource`] with per-call recordings.
struct FakeSource {
    entries: Vec<ApiTreeEntry>,
    truncated: bool,
    blobs: HashMap<String, Vec<u8>>,
    tree_error: Option<(u16, String)>,
    failing_blobs: HashSet<String>,
    tree_calls: Mutex<Vec<(String, String)>>,
    blob_calls: Mutex<Vec<String>>,
}

impl FakeSource {
    fn new(entries: Vec<ApiTreeEntry>) -> Self {
        Self {
            entries,
            truncated: false,
            blobs: HashMap::new(),
            tree_error: None,
            failing_blobs: HashSet::new(),
            tree_calls: Mutex::new(Vec::new()),
            blob_calls: Mutex::new(Vec::new()),
        }
    }

    /// Add an entry and its blob content.
    fn with_blob(mut self, entry: ApiTreeEntry, content: impl Into<Vec<u8>>) -> Self {
        self.blobs.insert(entry.sha.clone(), content.into());
        self.entries.push(entry);
        self
    }

    fn truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }

    fn failing_tree(mut self, status: u16) -> Self {
        self.tree_error = Some((status, "tree listing failed".to_owned()));
        self
    }

    fn failing_blob(mut self, sha: &str) -> Self {
        self.failing_blobs.insert(sha.to_owned());
        self
    }

    fn tree_calls(&self) -> Vec<(String, String)> {
        self.tree_calls.lock().expect("tree calls").clone()
    }

    fn blob_calls(&self) -> Vec<String> {
        self.blob_calls.lock().expect("blob calls").clone()
    }

    /// Build a source from a real repository's `HEAD`, reading every blob
    /// through `git cat-file` once. Object ids therefore match the built-in
    /// scanner's, which is what makes the parity test exact.
    fn from_repo(repo_dir: &Path) -> Self {
        let entries: Vec<ApiTreeEntry> = list_tree(repo_dir, "HEAD")
            .expect("list HEAD")
            .into_iter()
            .map(|entry| ApiTreeEntry {
                path: entry.path,
                sha: entry.oid,
                size: entry.size,
                mode: Some(format!("{:o}", entry.mode)),
                kind: match entry.kind {
                    GitEntryKind::Blob => ApiEntryKind::Blob,
                    GitEntryKind::Tree => ApiEntryKind::Tree,
                    GitEntryKind::Commit => ApiEntryKind::Commit,
                },
            })
            .collect();
        let mut cat_file = CatFile::open(repo_dir).expect("open cat-file");
        let mut blobs = HashMap::new();
        for entry in &entries {
            if entry.is_blob() {
                let content = cat_file.read_blob(&entry.sha).expect("read blob");
                blobs.insert(entry.sha.clone(), content);
            }
        }
        Self {
            entries,
            truncated: false,
            blobs,
            tree_error: None,
            failing_blobs: HashSet::new(),
            tree_calls: Mutex::new(Vec::new()),
            blob_calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl TreeBlobSource for FakeSource {
    async fn list_tree(&self, repo: &str, git_ref: &str) -> Result<ApiTreeListing, GiteeError> {
        self.tree_calls
            .lock()
            .expect("tree calls")
            .push((repo.to_owned(), git_ref.to_owned()));
        if let Some((status, body)) = &self.tree_error {
            return Err(GiteeError::Status {
                status: *status,
                body: body.clone(),
            });
        }
        Ok(ApiTreeListing {
            entries: self.entries.clone(),
            truncated: self.truncated,
        })
    }

    async fn get_blob(&self, repo: &str, sha: &str) -> Result<Vec<u8>, GiteeError> {
        self.blob_calls
            .lock()
            .expect("blob calls")
            .push(format!("{repo}:{sha}"));
        if self.failing_blobs.contains(sha) {
            return Err(GiteeError::Status {
                status: 500,
                body: format!("blob {sha} failed"),
            });
        }
        self.blobs
            .get(sha)
            .cloned()
            .ok_or_else(|| GiteeError::Status {
                status: 404,
                body: format!("missing blob {sha}"),
            })
    }
}

/// A blob entry with an explicit byte size, as the tree API reports it.
fn blob(path: &str, sha: &str, size: u64) -> ApiTreeEntry {
    ApiTreeEntry {
        path: path.to_owned(),
        sha: sha.to_owned(),
        size: Some(size),
        mode: Some("100644".to_owned()),
        kind: ApiEntryKind::Blob,
    }
}

/// One key-bearing line, used by most tests.
fn key_line() -> String {
    format!("OPENAI_API_KEY={}\n", valid_key())
}

fn config_with_room() -> HeadConfig {
    HeadConfig {
        max_file_bytes: 1024 * 1024,
        max_total_bytes: 16 * 1024 * 1024,
        ..HeadConfig::default()
    }
}

fn rules() -> RuleSet {
    RuleSet::load_default().expect("the frozen rule set must load")
}

#[tokio::test]
async fn api_mode_scans_a_text_blob_with_head_scope_and_the_blob_sha() {
    let content = key_line();
    let entry = blob("config/settings.env", "sha-settings", content.len() as u64);
    let source = FakeSource::new(Vec::new()).with_blob(entry, content.clone());

    let result = scan_repo_api(
        &source,
        RepoInfo::new("owner/api-repo"),
        rules(),
        &config_with_room(),
    )
    .await
    .expect("api scan");

    assert_eq!(result.findings.len(), 1);
    let candidate = &result.findings[0];
    assert_eq!(candidate.path, "config/settings.env");
    assert_eq!(candidate.line, 1);
    assert_eq!(candidate.scope, "head");
    assert_eq!(
        candidate.blob_oid, "sha-settings",
        "the API blob sha is the candidate's blob id"
    );
    assert_eq!(candidate.repo, "owner/api-repo");
    assert_eq!(candidate.repo_source, "keyword");
    assert_eq!(candidate.line_text, content.trim_end());
    assert_eq!(result.stats.blobs_total, 1);
    assert_eq!(result.stats.blobs_scanned, 1);
    assert_eq!(result.stats.blobs_skipped, 0);

    assert_eq!(
        source.tree_calls(),
        vec![("owner/api-repo".to_owned(), "master".to_owned())],
        "with no branch metadata the 0.3.0 fallback ref is master"
    );
    assert_eq!(source.blob_calls(), vec!["owner/api-repo:sha-settings"]);
}

#[tokio::test]
async fn api_mode_skips_binary_oversize_and_decodes_invalid_utf8_lossily() {
    let mut config = config_with_room();
    config.max_file_bytes = 1024;

    // NUL in the first 4 KiB: binary content.
    let mut binary = key_line().into_bytes();
    binary.push(0);
    let binary_entry = blob("assets/payload.txt", "sha-binary", binary.len() as u64);

    // The tree API omitted the size, so only the decoded-size check can skip it.
    let oversize = vec![b'a'; config.max_file_bytes as usize + 1];
    let mut oversize_entry = blob("src/huge.rs", "sha-huge", 0);
    oversize_entry.size = None;

    // Latin-1 text: not UTF-8, but printable enough to be scanned lossily.
    const PADDING_LINES: usize = 20;
    let mut latin1 = b"// caf".to_vec();
    latin1.push(0xE9);
    latin1.extend_from_slice(b" comment\n");
    for _ in 0..PADDING_LINES {
        latin1.extend_from_slice(b"// ascii padding keeps the printable ratio up\n");
    }
    latin1.extend_from_slice(key_line().as_bytes());
    let latin1_entry = blob("config/latin1.env", "sha-latin1", latin1.len() as u64);

    let source = FakeSource::new(Vec::new())
        .with_blob(binary_entry, binary)
        .with_blob(oversize_entry, oversize)
        .with_blob(latin1_entry, latin1.clone());

    let result = scan_repo_api(&source, RepoInfo::new("owner/api-repo"), rules(), &config)
        .await
        .expect("api scan");

    assert_eq!(result.findings.len(), 1, "only the Latin-1 text is scanned");
    let candidate = &result.findings[0];
    assert_eq!(candidate.path, "config/latin1.env");
    assert_eq!(candidate.line, (PADDING_LINES + 2) as u64);
    assert_eq!(result.stats.blobs_scanned, 1);
    assert_eq!(result.stats.bytes_scanned, latin1.len() as u64);
    assert_eq!(
        result.stats.blob_skip_reasons.get("content:binary"),
        Some(&1)
    );
    assert_eq!(result.stats.blob_skip_reasons.get("size:file"), Some(&1));
    assert!(!result.is_partial(), "ordinary skips are not a shortfall");
    assert_eq!(
        source.blob_calls().len(),
        3,
        "the oversize blob is only rejected after its content arrives"
    );
}

#[tokio::test]
async fn api_mode_reads_identical_blobs_once() {
    let content = key_line();
    let first = blob("config/a.env", "sha-shared", content.len() as u64);
    let second = blob("src/b.env", "sha-shared", content.len() as u64);
    let source = FakeSource::new(Vec::new())
        .with_blob(first, content.clone())
        .with_blob(second, content);

    let result = scan_repo_api(
        &source,
        RepoInfo::new("owner/api-repo"),
        rules(),
        &config_with_room(),
    )
    .await
    .expect("api scan");

    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.stats.blobs_total, 2);
    assert_eq!(result.stats.blobs_scanned, 1);
    assert_eq!(result.stats.blob_skip_reasons.get("dedup:oid"), Some(&1));
    assert_eq!(source.blob_calls().len(), 1);
}

#[tokio::test]
async fn a_truncated_tree_is_partial_and_recorded_on_the_repository() {
    let content = key_line();
    let entry = blob("config/settings.env", "sha-settings", content.len() as u64);
    let source = FakeSource::new(Vec::new())
        .with_blob(entry, content)
        .truncated(true);

    let result = scan_repo_api(
        &source,
        RepoInfo::new("owner/api-repo"),
        rules(),
        &config_with_room(),
    )
    .await
    .expect("api scan");

    assert_eq!(
        result.findings.len(),
        1,
        "the listed blobs are still scanned"
    );
    assert_eq!(
        result.partial_reasons,
        vec![PartialReason::TreeTruncated],
        "a cut listing must not be reported as complete"
    );
    assert!(result.is_partial());
    assert_eq!(PartialReason::TreeTruncated.as_str(), "tree_truncated");
    assert_eq!(
        result.repo.metadata.get("tree_truncated"),
        Some(&serde_json::Value::Bool(true)),
        "0.3.0 also stamped the repository metadata"
    );
}

#[tokio::test]
async fn api_mode_caps_the_selection_at_250_files() {
    assert_eq!(API_MAX_FILES, 250);

    let mut source = FakeSource::new(Vec::new());
    for index in 0..API_MAX_FILES + 1 {
        let path = format!("src/f{index:03}.rs");
        let sha = format!("sha-{index:03}");
        let content = b"fn main() {}\n".to_vec();
        source = source.with_blob(blob(&path, &sha, content.len() as u64), content);
    }

    let result = scan_repo_api(
        &source,
        RepoInfo::new("owner/api-repo"),
        rules(),
        &config_with_room(),
    )
    .await
    .expect("api scan");

    assert_eq!(result.stats.blobs_total, (API_MAX_FILES + 1) as u64);
    assert_eq!(result.stats.blobs_scanned, API_MAX_FILES as u64);
    assert_eq!(result.stats.blobs_skipped, 1);
    assert_eq!(
        result.stats.blob_skip_reasons.get("limit:max_files"),
        Some(&1)
    );
    assert_eq!(result.partial_reasons, vec![PartialReason::MaxFiles]);
    assert_eq!(
        source.blob_calls().len(),
        API_MAX_FILES,
        "the truncated tail is never fetched"
    );
}

#[tokio::test]
async fn api_mode_aborts_when_the_tree_listing_fails() {
    let source = FakeSource::new(Vec::new()).failing_tree(500);

    let error = scan_repo_api(
        &source,
        RepoInfo::new("owner/api-repo"),
        rules(),
        &config_with_room(),
    )
    .await
    .expect_err("a failed tree listing is a repository error");

    match error {
        ScanError::Api(GiteeError::Status { status, .. }) => assert_eq!(status, 500),
        other => panic!("expected a Gitee API error, got {other:?}"),
    }
    assert!(source.blob_calls().is_empty());
}

#[tokio::test]
async fn a_failed_blob_fetch_is_a_skip_and_the_scan_continues() {
    let content = key_line();
    let good = blob("config/settings.env", "sha-good", content.len() as u64);
    let bad = blob("src/broken.rs", "sha-broken", 10);
    let source = FakeSource::new(Vec::new())
        .with_blob(good, content)
        .with_blob(bad, b"unused".to_vec())
        .failing_blob("sha-broken");

    let result = scan_repo_api(
        &source,
        RepoInfo::new("owner/api-repo"),
        rules(),
        &config_with_room(),
    )
    .await
    .expect("a single failed blob must not fail the repository");

    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.stats.blobs_scanned, 1);
    assert_eq!(result.stats.blobs_skipped, 1);
    assert_eq!(
        result.stats.blob_skip_reasons.get("content:read_error"),
        Some(&1)
    );
    assert_eq!(result.partial_reasons, vec![PartialReason::ReadError]);
}

#[tokio::test]
async fn api_mode_ignores_the_shallow_total_byte_budget() {
    let first_content = format!("{}\n// first\n", key_line());
    let second_content = format!("{}\n// second\n", key_line());
    let size = first_content.len() as u64;
    let second_size = second_content.len() as u64;
    let mut config = config_with_room();
    config.max_total_bytes = size;

    let first = blob("src/a.rs", "sha-a", size);
    let second = blob("src/b.rs", "sha-b", second_size);
    let source = FakeSource::new(Vec::new())
        .with_blob(first, first_content)
        .with_blob(second, second_content);

    let result = scan_repo_api(&source, RepoInfo::new("owner/api-repo"), rules(), &config)
        .await
        .expect("api scan");

    assert_eq!(
        result.stats.blobs_scanned, 2,
        "Python's API head scanner has no aggregate byte budget"
    );
    assert_eq!(result.stats.bytes_scanned, size + second_size);
    assert!(result.partial_reasons.is_empty());
}

#[tokio::test]
async fn api_mode_matches_the_builtin_scan_for_the_same_tree() {
    let repo = TempRepo::new();
    let key = valid_key();
    repo.write("config/settings.env", format!("OPENAI_API_KEY={key}\n"));
    repo.write("src/lib.rs", format!("pub const KEY: &str = \"{key}\";\n"));
    repo.write("src/main.rs", "fn main() {}\n");
    repo.write(
        "node_modules/example-package/index.js",
        format!("const k = \"{key}\";\n"),
    );
    repo.write("package-lock.json", "{}\n");
    let mut binary = format!("OPENAI_API_KEY={key}\n").into_bytes();
    binary.extend_from_slice(&[0u8, 1, 2, 3]);
    repo.write("assets/payload.txt", &binary);
    repo.commit("fixture");

    let config = config_with_room();
    let builtin = scanner(config.clone())
        .scan_dir(repo.path(), &request(repo.path(), "owner/temp-repo"))
        .expect("builtin scan");
    let source = FakeSource::from_repo(repo.path());
    let api = scan_repo_api(&source, RepoInfo::new("owner/temp-repo"), rules(), &config)
        .await
        .expect("api scan");

    assert_eq!(
        api.findings, builtin.findings,
        "the same tree and rules must produce byte-identical candidates"
    );
    assert_eq!(
        serde_json::to_value(&api.stats).expect("api stats json"),
        serde_json::to_value(&builtin.stats).expect("builtin stats json"),
        "the shared blob policy must produce the same counters"
    );
    assert_eq!(api.partial_reasons, builtin.partial_reasons);
    assert_eq!(api.is_large_repo, builtin.is_large_repo);
    assert_eq!(
        api.stats.blob_skip_reasons.get("path:node_modules"),
        Some(&1)
    );
    assert_eq!(
        api.stats.blob_skip_reasons.get("filename:lockfile"),
        Some(&1)
    );
    assert_eq!(api.stats.blob_skip_reasons.get("content:binary"), Some(&1));
    assert_eq!(api.findings.len(), 2, "the env and Rust source keys");
}

#[tokio::test]
async fn api_options_control_the_ref_and_request_metadata_reaches_candidates() {
    let content = key_line();
    let entry = blob("config/settings.env", "sha-settings", content.len() as u64);
    let source = FakeSource::new(Vec::new()).with_blob(entry, content);

    let mut repo = RepoInfo::new("owner/meta-repo");
    repo.metadata.insert(
        "default_branch".to_owned(),
        serde_json::Value::String("main".to_owned()),
    );
    let mut request = HeadScanRequest::new(repo).with_repo_source("manual");
    request.repo.metadata.insert(
        "discovery_query".to_owned(),
        serde_json::Value::String("deepseek api key".to_owned()),
    );

    let scanner = HeadScanner::new(config_with_room()).expect("rules load");
    let options = ApiScanOptions {
        branch: "release/v1".to_owned(),
        fetch_workers: 2,
        ..ApiScanOptions::default()
    };
    let result = scanner
        .scan_api(&source, &request, &options)
        .await
        .expect("api scan");

    assert_eq!(
        source.tree_calls(),
        vec![("owner/meta-repo".to_owned(), "release/v1".to_owned())]
    );
    assert_eq!(result.findings[0].repo_source, "manual");
    assert_eq!(result.findings[0].discovery_query, "deepseek api key");

    // An empty branch resolves the repository's default branch.
    let _ = scanner
        .scan_api(&source, &request, &ApiScanOptions::default())
        .await
        .expect("api scan with the default ref");
    let calls = source.tree_calls();
    assert_eq!(calls.last().expect("second call").1, "main");
}

#[test]
fn gitee_client_is_a_tree_blob_source_and_head_source_is_object_safe() {
    fn assert_source<S: TreeBlobSource + ?Sized>(_: &S) {}

    let client = GiteeClient::new(GiteeConfig::default()).expect("HTTP client builds");
    assert_source(&client);

    let fake = FakeSource::new(Vec::new());
    let dynamic: &HeadSource = &fake;
    assert_source(dynamic);
}
