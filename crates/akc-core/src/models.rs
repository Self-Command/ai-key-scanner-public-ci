//! Domain models shared by the scanner, the panel backend and the report layer.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config;

/// Legacy candidate statuses that are reported but not counted as survivors.
pub const DROPPED_STATUSES: [&str; 4] = [
    "PLACEHOLDER",
    "INVALID_FORMAT",
    "LIKELY_FAKE",
    "LOW_CONFIDENCE",
];

/// Whether a 0.3.0 candidate status is one of the dropped statuses.
pub fn is_dropped_status(status: &str) -> bool {
    DROPPED_STATUSES.contains(&status)
}

/// Per-repository state persisted in the scanner's SQLite state database.
///
/// `partial` is deliberately absent: the design makes it a run-level state
/// (coverage shortfall) and never writes it to `repos.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RepoStatus {
    /// Discovered but not yet scanned.
    #[serde(rename = "discovered")]
    Discovered,
    /// A scanner currently owns the repository.
    #[serde(rename = "scanning")]
    Scanning,
    /// The repository completed successfully.
    #[serde(rename = "done")]
    Done,
    /// The repository failed; `repos.error` carries the reason.
    #[serde(rename = "failed")]
    Failed,
}

impl RepoStatus {
    /// The stable lowercase string stored in SQLite and exposed by the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            RepoStatus::Discovered => "discovered",
            RepoStatus::Scanning => "scanning",
            RepoStatus::Done => "done",
            RepoStatus::Failed => "failed",
        }
    }

    /// Whether no further work will be done for this repository in this run.
    pub const fn is_terminal(self) -> bool {
        matches!(self, RepoStatus::Done | RepoStatus::Failed)
    }
}

impl fmt::Display for RepoStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle of a scan run.
///
/// Matches 0.3.0's real values, including the transient `stopping` state that
/// is not a terminal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RunStatus {
    /// Accepted but not started.
    #[serde(rename = "queued")]
    Queued,
    /// A scanner process is running.
    #[serde(rename = "running")]
    Running,
    /// A stop request was accepted; the process is being terminated.
    #[serde(rename = "stopping")]
    Stopping,
    /// All requested work finished.
    #[serde(rename = "completed")]
    Completed,
    /// The scan finished with a coverage or target shortfall.
    #[serde(rename = "partial")]
    Partial,
    /// The run failed.
    #[serde(rename = "failed")]
    Failed,
    /// The run was stopped by an operator.
    #[serde(rename = "stopped")]
    Stopped,
}

impl RunStatus {
    /// The stable lowercase string stored in PostgreSQL and exposed by the API.
    pub const fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Running => "running",
            RunStatus::Stopping => "stopping",
            RunStatus::Completed => "completed",
            RunStatus::Partial => "partial",
            RunStatus::Failed => "failed",
            RunStatus::Stopped => "stopped",
        }
    }

    /// Whether the run has reached a final state.
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed | RunStatus::Partial | RunStatus::Failed | RunStatus::Stopped
        )
    }

    /// Whether the run still owns a worker or child process.
    pub const fn is_active(self) -> bool {
        matches!(
            self,
            RunStatus::Queued | RunStatus::Running | RunStatus::Stopping
        )
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Scan mode selected for a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ScanMode {
    /// Inspect only the repository HEAD with built-in rules (plus optional
    /// Kingfisher HEAD detection).
    #[default]
    #[serde(rename = "head")]
    Head,
    /// Delegate full history to Kingfisher.
    #[serde(rename = "full-history")]
    FullHistory,
}

impl ScanMode {
    /// The stable CLI/JSON string.
    pub const fn as_str(self) -> &'static str {
        match self {
            ScanMode::Head => "head",
            ScanMode::FullHistory => "full-history",
        }
    }
}

impl fmt::Display for ScanMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the HEAD tree is obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum HeadMode {
    /// Shallow clone and scan with built-in rules.
    #[default]
    #[serde(rename = "shallow")]
    Shallow,
    /// Read the tree and blobs through the Gitee API.
    #[serde(rename = "api")]
    Api,
}

impl HeadMode {
    /// The stable CLI/JSON string.
    pub const fn as_str(self) -> &'static str {
        match self {
            HeadMode::Shallow => "shallow",
            HeadMode::Api => "api",
        }
    }
}

impl fmt::Display for HeadMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Kingfisher behavior for repositories above the large-repository threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum LargeRepoMode {
    /// Skip Kingfisher HEAD detection for large repositories.
    #[default]
    #[serde(rename = "builtin")]
    Builtin,
    /// Check out and still run Kingfisher for large repositories.
    #[serde(rename = "checkout")]
    Checkout,
}

impl LargeRepoMode {
    /// The stable CLI/JSON string.
    pub const fn as_str(self) -> &'static str {
        match self {
            LargeRepoMode::Builtin => "builtin",
            LargeRepoMode::Checkout => "checkout",
        }
    }
}

impl fmt::Display for LargeRepoMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Report output selection (`--output-format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum OutputFormat {
    /// Write every artifact (CSV, JSON, Markdown).
    #[default]
    #[serde(rename = "all")]
    All,
    /// Write only `report.json`.
    #[serde(rename = "json")]
    Json,
    /// Write only `report.md`.
    #[serde(rename = "md")]
    Markdown,
    /// Write only `candidates.csv`.
    #[serde(rename = "csv")]
    Csv,
}

impl OutputFormat {
    /// The stable CLI/JSON string.
    pub const fn as_str(self) -> &'static str {
        match self {
            OutputFormat::All => "all",
            OutputFormat::Json => "json",
            OutputFormat::Markdown => "md",
            OutputFormat::Csv => "csv",
        }
    }
}

impl fmt::Display for OutputFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Repository metadata carried from discovery through scanning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoInfo {
    /// Gitee `owner/repo` name.
    pub full_name: String,
    /// Numeric Gitee repository id, when known.
    pub repo_id: Option<i64>,
    /// Web URL.
    pub html_url: String,
    /// Git clone URL.
    pub clone_url: String,
    /// Gitee creation timestamp as returned by the API (text, not parsed).
    pub created_at: String,
    /// Gitee update timestamp as returned by the API.
    pub updated_at: String,
    /// Gitee push timestamp as returned by the API.
    pub pushed_at: String,
    /// Stargazer count at discovery time.
    pub stars: u64,
    /// Fork count at discovery time.
    pub forks: u64,
    /// Whether the repository is itself a fork.
    pub fork: bool,
    /// Reported repository size in KiB.
    pub size_kb: u64,
    /// Discovery source (`gitee`, `manual`, `resume`, ...).
    pub source: String,
    /// Raw discovery metadata (default branch, head SHA, discovery query, ...).
    pub metadata: BTreeMap<String, Value>,
}

impl Default for RepoInfo {
    fn default() -> Self {
        Self {
            full_name: String::new(),
            repo_id: None,
            html_url: String::new(),
            clone_url: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            pushed_at: String::new(),
            stars: 0,
            forks: 0,
            fork: false,
            size_kb: 0,
            source: "manual".to_owned(),
            metadata: BTreeMap::new(),
        }
    }
}

impl RepoInfo {
    /// Build a repository from its `owner/repo` name and derive the clone URL.
    pub fn new(full_name: impl Into<String>) -> Self {
        let full_name = full_name.into();
        let clone_url = if full_name.is_empty() {
            String::new()
        } else {
            format!("https://{}/{full_name}.git", config::GITEE_HOST)
        };
        Self {
            full_name,
            clone_url,
            ..Self::default()
        }
    }

    /// Cross-run repository identity: lowercase `host/full_name`.
    ///
    /// This is the key required by design invariant 5; it must not include a
    /// scheme so that `http`/`https` discovery results deduplicate together.
    pub fn repo_key(&self) -> String {
        format!("{}/{}", config::GITEE_HOST, self.full_name.to_lowercase())
    }

    /// The clone URL, falling back to the canonical Gitee URL.
    pub fn resolved_clone_url(&self) -> String {
        if self.clone_url.is_empty() {
            format!("https://{}/{}.git", config::GITEE_HOST, self.full_name)
        } else {
            self.clone_url.clone()
        }
    }

    /// Read a string-valued metadata entry.
    pub fn metadata_str(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(Value::as_str)
    }
}

/// A key-shaped candidate before or after classification.
///
/// The field list follows design 鎼?.3: it is the 0.3.0 candidate plus the
/// classification fields introduced by the `bab5024` candidate policy. Field
/// names match the Python dataclass/CSV contract exactly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Candidate {
    /// Repository (`owner/repo`).
    pub repo: String,
    /// Repository discovery source (`gitee`, `manual`, ...).
    pub repo_source: String,
    /// Provider id (`openai`, `deepseek`, ...).
    pub provider: String,
    /// Rule key type (`api_key`, `project_key`, ...).
    pub key_type: String,
    /// Raw secret. Only serialized on explicit raw paths.
    pub raw_key: String,
    /// Stable fingerprint of `raw_key`.
    pub fingerprint: String,
    /// Repository-relative path.
    pub path: String,
    /// 1-based line number.
    pub line: u64,
    /// Full matching line.
    pub line_text: String,
    /// Matching line with the secret masked.
    pub redacted_line_text: String,
    /// Git scope (`head`, `history:<sha>`, ...).
    pub scope: String,
    /// Git blob object id.
    pub blob_oid: String,
    /// Match confidence after penalties.
    pub confidence: f64,
    /// Legacy candidate status (`UNVERIFIED`, `PLACEHOLDER`, ...).
    pub status: String,
    /// Human-readable reason codes.
    pub reasons: Vec<String>,
    /// Rule that produced the match.
    pub match_reason: String,
    /// Whether the candidate came from the synthetic canary repository.
    pub is_canary: bool,
    /// `UNCLASSIFIED`, `CONFIRMED_FAKE`, `CONTEXT_SUSPECT` or `CANDIDATE`.
    pub candidate_class: String,
    /// `FORMAT_VALID`, `FORMAT_INVALID`, `PLACEHOLDER` or `HEURISTIC_FAKE`.
    pub key_verdict: String,
    /// `NONE`, `TEST_FIXTURE`, `EXAMPLE`, `DOC`, `BUILD` or `SUSPICIOUS`.
    pub context_class: String,
    /// Context flags such as `test_fixture_path` or `doc_path`.
    pub context_flags: Vec<String>,
    /// Raw v5 policy evidence, before legacy projection.
    pub candidate_reasons: Vec<String>,
    /// Candidate-policy revision that produced this verdict.
    pub filter_version: String,
    /// Validation state (`UNVERIFIED`, `VALID`, `INVALID`, ...).
    pub validation_status: String,
    /// Validation method that produced the state.
    pub validation_method: String,
    /// Quota state.
    pub quota_status: String,
    /// Quota model (`tokens`, `requests`, ...).
    pub quota_kind: String,
    /// Raw quota payload.
    pub quota_raw: String,
    /// Discovery query that led to the repository.
    pub discovery_query: String,
}

impl Default for Candidate {
    fn default() -> Self {
        Self {
            repo: String::new(),
            repo_source: String::new(),
            provider: String::new(),
            key_type: String::new(),
            raw_key: String::new(),
            fingerprint: String::new(),
            path: String::new(),
            line: 0,
            line_text: String::new(),
            redacted_line_text: String::new(),
            scope: String::new(),
            blob_oid: String::new(),
            confidence: 0.0,
            status: "UNVERIFIED".to_owned(),
            reasons: Vec::new(),
            match_reason: String::new(),
            is_canary: false,
            candidate_class: "UNCLASSIFIED".to_owned(),
            key_verdict: String::new(),
            context_class: "NONE".to_owned(),
            context_flags: Vec::new(),
            candidate_reasons: Vec::new(),
            filter_version: String::new(),
            validation_status: String::new(),
            validation_method: String::new(),
            quota_status: String::new(),
            quota_kind: String::new(),
            quota_raw: String::new(),
            discovery_query: String::new(),
        }
    }
}

impl Candidate {
    /// Whether the legacy status marks this candidate as dropped.
    pub fn is_dropped(&self) -> bool {
        is_dropped_status(&self.status)
    }
}

/// Aggregate counters for one repository or a whole run.
///
/// The visible fields match the 0.3.0 summary JSON. Deduplication sets are
/// hidden and skipped during serialization; they only exist so that
/// [`ScanStats::record`] can count unique occurrences exactly like the Python
/// implementation.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanStats {
    /// Repositories scanned.
    pub repos_scanned: u64,
    /// Blobs listed by `git ls-tree`.
    pub blobs_total: u64,
    /// Blobs read and scanned.
    pub blobs_scanned: u64,
    /// Blobs skipped by a filter.
    pub blobs_skipped: u64,
    /// Decoded bytes scanned.
    pub bytes_scanned: u64,
    /// Raw matches before policy filtering.
    pub raw_candidates: u64,
    /// Candidates dropped as obvious fakes.
    pub obvious_fake_dropped: u64,
    /// Candidates dropped for low confidence.
    pub low_confidence_dropped: u64,
    /// Candidates reported by Kingfisher history.
    pub kingfisher_raw_candidates: u64,
    /// Kingfisher candidates that survived policy.
    pub kingfisher_survivors: u64,
    /// Surviving candidate occurrences.
    pub survivors: u64,
    /// Unique survivors by fingerprint.
    pub unique_survivors: u64,
    /// Unique findings by `(repo, fingerprint, path, line)`.
    pub findings: u64,
    /// Canary keys planted in the run.
    pub canary_expected: u64,
    /// Surviving candidates per provider.
    pub by_provider: BTreeMap<String, u64>,
    /// Surviving candidates per scope.
    pub by_scope: BTreeMap<String, u64>,
    /// Raw candidates per candidate class.
    pub by_candidate_class: BTreeMap<String, u64>,
    /// Dropped candidates per reason.
    pub drop_reasons: BTreeMap<String, u64>,
    /// Skipped blobs per reason.
    pub blob_skip_reasons: BTreeMap<String, u64>,
    /// Deduplication state; not persisted and not part of the public summary.
    #[serde(skip)]
    #[doc(hidden)]
    pub dedup: ScanStatsDedup,
}

/// Deduplication state used by [`ScanStats::record`].
///
/// This type is an implementation detail. It is public only so that
/// `ScanStats { field, ..ScanStats::default() }` remains usable outside the
/// crate; do not depend on its contents.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct ScanStatsDedup {
    seen_candidates: HashSet<(String, String, u64, String)>,
    seen_findings: HashSet<(String, String, String, u64)>,
    repos_with_survivors: HashSet<String>,
    canary_found: HashSet<String>,
    survivor_fingerprints: HashSet<String>,
}

impl ScanStats {
    /// Record one candidate, returning whether it survived policy.
    ///
    /// The occurrence key and count rules mirror 0.3.0's `ScanStats.record`:
    /// duplicate `(repo, path, line, raw_key)` occurrences are ignored, dropped
    /// statuses only update their counters, and unique survivors/findings are
    /// counted by fingerprint / `(repo, fingerprint, path, line)`.
    pub fn record(&mut self, candidate: &Candidate, is_canary: bool) -> bool {
        let occurrence = (
            candidate.repo.clone(),
            candidate.path.clone(),
            candidate.line,
            candidate.raw_key.clone(),
        );
        if !self.dedup.seen_candidates.insert(occurrence) {
            return false;
        }
        self.raw_candidates += 1;
        let class = if candidate.candidate_class.is_empty() {
            "UNCLASSIFIED"
        } else {
            candidate.candidate_class.as_str()
        };
        *self.by_candidate_class.entry(class.to_owned()).or_insert(0) += 1;

        if is_dropped_status(&candidate.status) {
            if candidate.status == "LOW_CONFIDENCE" {
                self.low_confidence_dropped += 1;
            } else {
                self.obvious_fake_dropped += 1;
            }
            for reason in &candidate.reasons {
                *self.drop_reasons.entry(reason.clone()).or_insert(0) += 1;
            }
            return false;
        }

        self.survivors += 1;
        self.dedup
            .repos_with_survivors
            .insert(candidate.repo.clone());
        if self
            .dedup
            .survivor_fingerprints
            .insert(candidate.fingerprint.clone())
        {
            self.unique_survivors += 1;
            *self
                .by_provider
                .entry(candidate.provider.clone())
                .or_insert(0) += 1;
            *self.by_scope.entry(candidate.scope.clone()).or_insert(0) += 1;
        }

        let finding_key = (
            candidate.repo.clone(),
            candidate.fingerprint.clone(),
            candidate.path.clone(),
            candidate.line,
        );
        if self.dedup.seen_findings.insert(finding_key) {
            self.findings += 1;
        }

        if is_canary {
            self.dedup.canary_found.insert(candidate.raw_key.clone());
        }
        true
    }

    /// Number of repositories with at least one survivor.
    pub fn repos_with_survivors(&self) -> u64 {
        self.dedup.repos_with_survivors.len() as u64
    }

    /// Number of distinct canary keys found.
    pub fn canary_found(&self) -> u64 {
        self.dedup.canary_found.len() as u64
    }

    /// Survivors divided by raw candidates, rounded to 4 decimals.
    pub fn survivor_rate(&self) -> f64 {
        if self.raw_candidates == 0 {
            return 0.0;
        }
        round4(self.survivors as f64 / self.raw_candidates as f64)
    }

    /// Repositories with survivors divided by repositories scanned.
    pub fn repo_hit_rate(&self) -> f64 {
        if self.repos_scanned == 0 {
            return 0.0;
        }
        round4(self.repos_with_survivors() as f64 / self.repos_scanned as f64)
    }

    /// Canary keys found divided by keys planted.
    pub fn canary_recall(&self) -> f64 {
        if self.canary_expected == 0 {
            return 0.0;
        }
        round4(self.canary_found() as f64 / self.canary_expected as f64)
    }
}

/// Round to four decimals like Python's `round(value, 4)`.
///
/// Rust's fixed-precision float formatting is correctly rounded with ties to
/// even, which matches CPython. The naive `(value * 10_000.0).round() / 10_000.0`
/// would round ties away from zero and diverge on values such as `1/32`.
fn round4(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.4}").parse::<f64>().unwrap_or(value)
}
