//! End-to-end pipeline: discovery -> gate -> clone -> scan -> classification
//! -> report.
//!
//! This module is the Rust counterpart of the 0.3.0 `PipelineRunner`. It owns
//! two modes selected by [`akc_core::models::ScanMode`]:
//!
//! * **head** — shallow clone plus the built-in scanner, optionally preceded by
//!   the Kingfisher HEAD detector (`--git-history none` on a checkout);
//! * **full-history** — one `akc_history` Kingfisher invocation per repository
//!   on a complete history mirror (design §5.3, O6).
//!
//! 1. [`PipelineConfig`] is derived from [`akc_core::RunParams`] plus the run
//!    directory, state database, scan/HEAD mode and worker count.
//! 2. [`run_pipeline`] emits `pipeline_start`, performs keyword discovery
//!    through the injected [`akc_discover::RepoSearch`] backend (or accepts an
//!    explicit repository list for `scan --repo`), scans each repository,
//!    records `repo_discovered` / `repo_scan_start` / `repo_scan_done` /
//!    `finding` events in `events.jsonl` and marks the repository state
//!    database.
//! 3. The run finishes by writing `candidates.csv`, `report.json`, `report.md`
//!    and `summary.json`, emitting `pipeline_done`, and returning a
//!    [`PipelineOutcome`] that carries the exit-relevant counters.
//!
//! # `target-success` and `shortfall`
//!
//! Design D18 counts `--target-success` by repositories whose state is `done`,
//! not by scanned repositories. [`PipelineConfig`] therefore requires
//! `--state-db` whenever a target is requested, and the shortfall is
//! `target_success - done` (0.3.0 counted `max_repos - completed` here; the
//! design overrides it for the CLI, see DESIGN section 5.6).
//!
//! # Concurrency
//!
//! Discovery and scanning overlap through a bounded queue, matching 0.3.0's
//! `_producer` / `_head_worker` model. The producer admits a repository,
//! emits `repo_discovered`, then queues it; [`PipelineConfig::workers`] scan
//! workers consume the queue and emit `repo_scan_start` immediately. Discovery
//! emits `discovery_done` only after its producer has finished.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use akc_core::RunParams;
use akc_core::events::Event;
use akc_core::format_rfc3339;
use akc_core::models::{
    Candidate, HeadMode, LargeRepoMode, RepoInfo, RunStatus, ScanMode, ScanStats,
};
use akc_discover::{
    AutoConfig, CodeSignalConfig, CodeSignalMode, DiscoverError, DiscoveredRepo, Discoverer,
    DiscoveryConfig, DiscoveryEvent, DiscoveryMode, DiscoveryOutcome, DiscoveryStats,
    FeedbackFailureKind, GateConfig, KeywordEngine, KeywordEngineConfig, QueryFeedback,
    RepoRelevanceConfig, RepoSearch, SearchMetrics, SearchOptions,
};
use akc_git::{CacheTier, CloneOptions, Git, GitCache, GitError};
use akc_gitee::{GiteeClient, GiteeConfig, RepoMeta, WidgetHit, WidgetQuery};
use akc_history::{HistoryConfig, HistoryCoverage, HistoryError, HistoryResult};
use akc_rules::{RuleError, RuleSet};
use akc_scan::scan_api::ApiScanOptions;
use akc_scan::{HeadConfig, HeadScanRequest, HeadScanResult, HeadScanner, ScanError};
use akc_store::{ScanOutcome, StateStore, StoreError};
use async_trait::async_trait;
use chrono::{TimeDelta, Utc};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::events::EventSink;
use crate::report::{
    ArtifactPaths, CanarySummary, CoverageBlock, PipelineBlock, RepoReport, RunSummary, StateBlock,
    SummaryCounters, round3,
};

/// Engine-state file written by keyword discovery next to the event ledger.
pub const KEYWORD_ENGINE_FILE: &str = "keyword-engine.json";
/// Discovery output file written by the `discover` subcommand.
pub const DISCOVERY_FILE: &str = "discovery.json";
/// Detector string recorded in the state database for a built-in HEAD scan.
pub const DETECTOR_BUILTIN: &str = "builtin";
/// Detector string recorded when the optional Kingfisher HEAD pass also ran.
pub const DETECTOR_KINGFISHER_HEAD: &str = "kingfisher+builtin";
/// Detector string recorded for the full-history mode.
pub const DETECTOR_KINGFISHER_HISTORY: &str = "kingfisher";

/// Maximum number of discovered repositories waiting for a scan worker.
pub const DISCOVERY_QUEUE_CAPACITY: usize = 64;

fn discovery_queue_capacity(config: &PipelineConfig) -> usize {
    usize::try_from(config.params.max_repos)
        .unwrap_or(DISCOVERY_QUEUE_CAPACITY)
        .saturating_mul(2)
        .clamp(DISCOVERY_QUEUE_CAPACITY, 1024)
}
/// Upper bound for joining an asynchronous per-repository cache cleanup.
const CLEANUP_JOIN_TIMEOUT: Duration = Duration::from_secs(30);

const FAMILY_MAX_INFLIGHT: u32 = 2;
const FAMILY_TIMEOUT_LIMIT: u32 = 2;
const FAMILY_BLOCK_ROUNDS: u64 = 16;
const FAMILY_FAILURE_WINDOW: usize = 8;

/// Per-run append-only scan feedback log.  The in-memory channel remains the
/// low-latency path; this file is the crash-recovery ledger.
#[derive(Clone)]
struct FeedbackLog {
    inner: Arc<Mutex<Option<std::fs::File>>>,
}

impl FeedbackLog {
    fn new(path: &Path) -> Result<Self, PipelineError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|source| PipelineError::io("create feedback directory", parent, source))?;
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(path)
            .map_err(|source| PipelineError::io("open feedback ledger", path, source))?;
        let mut bytes = Vec::new();
        use std::io::Read;
        file.read_to_end(&mut bytes)
            .map_err(|source| PipelineError::io("read feedback ledger", path, source))?;
        let complete = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        file.set_len(complete as u64)
            .map_err(|source| PipelineError::io("trim feedback ledger", path, source))?;
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::Start(complete as u64))
            .map_err(|source| PipelineError::io("seek feedback ledger", path, source))?;
        Ok(Self {
            inner: Arc::new(Mutex::new(Some(file))),
        })
    }

    fn append(&self, item: &QueryFeedback) -> Result<(), PipelineError> {
        let mut line = serde_json::to_vec(item)
            .map_err(|source| PipelineError::Runtime(format!("encode feedback: {source}")))?;
        line.push(b'\n');
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let file = guard
            .as_mut()
            .ok_or_else(|| PipelineError::Runtime("feedback ledger is closed".to_owned()))?;
        use std::io::Write;
        file.write_all(&line)
            .and_then(|()| file.sync_data())
            .map_err(|source| PipelineError::Runtime(format!("write feedback ledger: {source}")))
    }
}

#[derive(Default)]
struct FamilyGateState {
    round: u64,
    outstanding: BTreeMap<String, u32>,
    admitted_round: BTreeMap<String, u32>,
    blocked_until: BTreeMap<String, u64>,
    failures: BTreeMap<String, Vec<FeedbackFailureKind>>,
}

/// Shared by discovery admission and scan workers.  It is deliberately
/// independent of the persisted engine state: a timeout updates the gate
/// before the scheduler drains its feedback event, so already queued
/// repositories are stopped at the clone boundary.
#[derive(Clone)]
struct FamilyGate {
    inner: Arc<Mutex<FamilyGateState>>,
}

impl FamilyGate {
    fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(FamilyGateState::default())),
        }
    }

    fn family_key(query: &str) -> String {
        let provider = akc_discover::normalize_query_text(
            &akc_discover::describe_query_cluster(query).provider,
        );
        if provider.is_empty() || provider == "unknown" {
            format!("unknown:{:016x}", stable_text_hash(query))
        } else {
            format!("provider:{provider}")
        }
    }

    fn try_admit(&self, query: &str, now: u64) -> bool {
        if query.trim().is_empty() {
            return true;
        }
        let key = Self::family_key(query);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner
            .blocked_until
            .get(&key)
            .is_some_and(|until| *until > now)
        {
            return false;
        }
        let outstanding = inner.outstanding.get(&key).copied().unwrap_or(0);
        if outstanding >= FAMILY_MAX_INFLIGHT {
            return false;
        }
        *inner.outstanding.entry(key.clone()).or_default() += 1;
        *inner.admitted_round.entry(key).or_default() += 1;
        true
    }

    fn release(&self, query: &str) {
        if query.trim().is_empty() {
            return;
        }
        let key = Self::family_key(query);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let outstanding = inner.outstanding.entry(key).or_default();
        *outstanding = outstanding.saturating_sub(1);
    }

    fn begin_round(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.round = inner.round.saturating_add(1);
        inner.admitted_round.clear();
    }

    fn round(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .round
    }

    fn record_failure(&self, query: &str, kind: FeedbackFailureKind, now: u64) -> bool {
        if query.trim().is_empty() {
            return false;
        }
        let key = Self::family_key(query);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let failures = inner.failures.entry(key.clone()).or_default();
        failures.push(kind);
        if failures.len() > FAMILY_FAILURE_WINDOW {
            let excess = failures.len() - FAMILY_FAILURE_WINDOW;
            failures.drain(0..excess);
        }
        let timeout_like = failures
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    FeedbackFailureKind::CloneTimeout | FeedbackFailureKind::CloneTls
                )
            })
            .count();
        if timeout_like >= FAMILY_TIMEOUT_LIMIT as usize {
            inner
                .blocked_until
                .insert(key, now.saturating_add(FAMILY_BLOCK_ROUNDS));
            true
        } else {
            false
        }
    }

    fn recover(&self, query: &str) {
        if query.trim().is_empty() {
            return;
        }
        let key = Self::family_key(query);
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.blocked_until.remove(&key);
        inner.failures.remove(&key);
    }

    fn is_blocked(&self, query: &str, now: u64) -> bool {
        if query.trim().is_empty() {
            return false;
        }
        let key = Self::family_key(query);
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .blocked_until
            .get(&key)
            .is_some_and(|until| *until > now)
    }
}

fn stable_text_hash(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Errors returned by the pipeline.
#[derive(Debug, Error)]
pub enum PipelineError {
    /// The command line describes a run that cannot be executed.
    #[error("{0}")]
    Usage(String),

    /// The requested mode is not implemented in this milestone.
    #[error("{0}")]
    Unsupported(String),

    /// A filesystem operation failed.
    #[error("failed to {context} ({path}): {source}")]
    Io {
        /// What the run was doing.
        context: String,
        /// Path involved.
        path: PathBuf,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The SQLite state database failed.
    #[error(transparent)]
    State(#[from] StoreError),

    /// The frozen rule set could not be loaded.
    #[error("failed to load the frozen detection rules: {0}")]
    Rules(#[from] RuleError),

    /// The git access layer failed outside a per-repository scan.
    #[error("git access failed: {0}")]
    Git(#[from] GitError),

    /// The head scanner failed outside a per-repository scan.
    #[error("head scan failed: {0}")]
    Scan(#[from] ScanError),

    /// The Kingfisher adapter could not start or could not resolve a binary.
    #[error("Kingfisher failed: {0}")]
    History(#[from] HistoryError),

    /// Keyword discovery failed.
    #[error("keyword discovery failed: {0}")]
    Discovery(#[from] DiscoverError),

    /// The Gitee client could not be built.
    #[error("failed to build the Gitee client: {0}")]
    Gitee(#[from] akc_gitee::GiteeError),

    /// The async runtime used for discovery could not be created.
    #[error("failed to start the discovery runtime: {0}")]
    Runtime(String),

    /// A background git-cache cleanup job failed or could not be joined.
    #[error("git cache cleanup failed: {0}")]
    CacheCleanup(String),

    /// The canary self-check failed.
    #[error("canary self-check failed: {0}")]
    Canary(String),
}

impl PipelineError {
    pub(crate) fn io(context: impl Into<String>, path: &Path, source: std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            path: path.to_path_buf(),
            source,
        }
    }
}

/// How the run obtains repositories.
///
/// Production keyword runs use [`SearchBackend`] over [`akc_discover::GiteeSearch`];
/// the `scan` subcommand uses [`DiscoveryPlan::Manual`]; tests inject their own
/// [`RepoSearch`] implementation through [`SearchBackend::new`].
pub enum DiscoveryPlan {
    /// Keyword discovery through a search backend.
    Keyword(SearchBackend),
    /// Auto channel chain through a search backend.
    Auto(SearchBackend),
    /// Range-first auto channel chain.
    RangeId(SearchBackend),
    /// Explicit repositories from `--repo` / `--repos-file`.
    Manual(Vec<String>),
}

impl DiscoveryPlan {
    /// `keyword` or `manual`, recorded on `pipeline_start`.
    pub fn discovery_mode(&self) -> &'static str {
        match self {
            Self::Keyword(_) => "keyword",
            Self::Auto(_) => "auto",
            Self::RangeId(_) => "range-id",
            Self::Manual(_) => "manual",
        }
    }
}

fn discovery_mode_from_name(name: &str) -> DiscoveryMode {
    match name {
        "keyword" => DiscoveryMode::Keyword,
        "range-id" => DiscoveryMode::RangeId,
        _ => DiscoveryMode::Auto,
    }
}

impl std::fmt::Debug for DiscoveryPlan {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keyword(_) => formatter.write_str("DiscoveryPlan::Keyword"),
            Self::Auto(_) => formatter.write_str("DiscoveryPlan::Auto"),
            Self::RangeId(_) => formatter.write_str("DiscoveryPlan::RangeId"),
            Self::Manual(repos) => formatter
                .debug_tuple("DiscoveryPlan::Manual")
                .field(&repos.len())
                .finish(),
        }
    }
}

/// Object-safe wrapper around a [`RepoSearch`] backend.
///
/// `akc_discover::Discoverer` is generic over its backend; `dyn RepoSearch`
/// cannot be passed directly because the trait is not object-safe in a generic
/// position. This local newtype implements [`RepoSearch`] by delegating every
/// call, so the pipeline can hold a boxed production or test backend.
pub struct SearchBackend {
    search: Box<dyn RepoSearch>,
}

impl SearchBackend {
    /// Wrap a concrete search backend.
    pub fn new<S>(search: S) -> Self
    where
        S: RepoSearch + 'static,
    {
        Self {
            search: Box::new(search),
        }
    }
}

impl std::fmt::Debug for SearchBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SearchBackend")
    }
}

#[async_trait]
impl RepoSearch for SearchBackend {
    async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        self.search.search_widget(query).await
    }

    async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, DiscoverError> {
        self.search.repo_detail(full_name).await
    }

    async fn repo_detail_id(&self, repo_id: i64) -> Result<RepoMeta, DiscoverError> {
        self.search.repo_detail_id(repo_id).await
    }

    async fn search_users(
        &self,
        prefix: &str,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<akc_discover::UserHit>, DiscoverError> {
        self.search.search_users(prefix, page, per_page).await
    }

    fn metrics(&self) -> SearchMetrics {
        self.search.metrics()
    }
}

/// Everything one HEAD run needs, derived from [`RunParams`].
#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Run parameters shared with the panel.
    pub params: RunParams,
    /// Run directory that receives the artifacts.
    pub out_dir: PathBuf,
    /// SQLite state database; `None` disables resume/dedup.
    pub state_db: Option<PathBuf>,
    /// `head` (the only supported mode in this milestone).
    pub scan_mode: ScanMode,
    /// `shallow` (the only supported mode in this milestone).
    pub head_mode: HeadMode,
    /// Configured worker count for the selected mode.
    pub workers: usize,
    /// Synthetic canary keys planted in the scanned repositories.
    pub canary_keys: Vec<String>,
    /// Git cache root (the 0.3.0 `out/work` directory).
    pub git_cache_dir: PathBuf,
    /// Absolute wall-clock deadline for this run; `None` only when an
    /// operator explicitly disables it.
    pub run_deadline: Option<Instant>,
}

impl PipelineConfig {
    /// Build and validate the run configuration.
    ///
    /// An empty `--out` becomes `reports/pipeline-<timestamp>`, matching the
    /// 0.3.0 CLI default.
    ///
    /// # Errors
    ///
    /// Returns [`PipelineError::Usage`] for a configuration the 0.3.0 CLI
    /// rejected as well: no repository budget, conflicting fork filters, or a
    /// success target without a state database.
    pub fn from_run_params(params: RunParams) -> Result<Self, PipelineError> {
        if params.max_repos == 0 {
            return Err(PipelineError::Usage("--max-repos must be >= 1".to_owned()));
        }
        if params.allow_fork && params.only_fork {
            return Err(PipelineError::Usage(
                "--allow-fork and --only-fork are mutually exclusive".to_owned(),
            ));
        }
        if params.target_success > 0 && params.state_db.trim().is_empty() {
            return Err(PipelineError::Usage(
                "--target-success requires --state-db (it counts `done` repositories)".to_owned(),
            ));
        }
        if params.replacement_buffer > 0 && params.target_success == 0 {
            return Err(PipelineError::Usage(
                "--replacement-buffer requires --target-success".to_owned(),
            ));
        }
        if params.replacement_buffer > 0
            && params.max_repos != params.target_success + params.replacement_buffer
        {
            return Err(PipelineError::Usage(
                "--max-repos must equal --target-success + --replacement-buffer".to_owned(),
            ));
        }

        let out_dir = resolve_out_dir(&params.out_dir, "pipeline");
        let state_db =
            (!params.state_db.trim().is_empty()).then(|| PathBuf::from(params.state_db.trim()));
        let workers = match params.scan_mode {
            ScanMode::Head => params.head_workers,
            ScanMode::FullHistory => params.history_workers,
        }
        .max(1);
        Ok(Self {
            out_dir: out_dir.clone(),
            state_db,
            scan_mode: params.scan_mode,
            head_mode: params.head_mode,
            workers,
            canary_keys: Vec::new(),
            git_cache_dir: out_dir.join("work"),
            run_deadline: (params.max_run_s > 0)
                .then(|| Instant::now() + Duration::from_secs(params.max_run_s)),
            params,
        })
    }

    fn deadline_reached(&self) -> bool {
        self.run_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    fn remaining_run_s(&self) -> u64 {
        self.run_deadline.map_or(0, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_secs()
                .max(1)
        })
    }

    /// Plant synthetic canary keys so matches are flagged `is_canary`.
    #[must_use]
    pub fn with_canary_keys<I, S>(mut self, keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.canary_keys = keys.into_iter().map(Into::into).collect();
        self
    }

    /// Selection/budget settings for the built-in scanner.
    pub fn head_config(&self) -> HeadConfig {
        HeadConfig::from_run_params(&self.params)
    }

    fn clone_options(&self) -> CloneOptions {
        let mut options = CloneOptions::new();
        if let Some(branch) = self.branch() {
            options = options.with_branch(branch);
        }
        options
    }

    fn branch(&self) -> Option<&str> {
        let branch = self.params.branch.trim();
        (!branch.is_empty()).then_some(branch)
    }

    /// The configured Kingfisher executable, or `None` when the flag is empty.
    fn kingfisher_path(&self) -> Option<&Path> {
        let bin = self.params.kingfisher_bin.trim();
        (!bin.is_empty()).then(|| Path::new(bin))
    }

    /// Whether the optional Kingfisher HEAD pass can run.
    fn kingfisher_available(&self) -> bool {
        self.kingfisher_path().is_some_and(Path::exists)
    }

    /// `--max-file-size` for Kingfisher in MiB.
    ///
    /// An explicit `--kingfisher-max-file-size` wins; otherwise the built-in
    /// 2 MiB per-file cap is converted to MiB exactly like 0.3.0.
    fn kingfisher_max_file_size_mb(&self) -> u32 {
        if self.params.kingfisher_max_file_size_mb > 0 {
            return self.params.kingfisher_max_file_size_mb;
        }
        let megabytes = (self.params.max_file_bytes / (1024 * 1024)).max(1);
        u32::try_from(megabytes).unwrap_or(u32::MAX)
    }

    /// Reject a full-history run before any repository work if the configured
    /// binary is empty or does not exist (design §5.3: `KINGFISHER_MISSING`).
    fn require_history_binary(&self) -> Result<(), PipelineError> {
        let Some(path) = self.kingfisher_path() else {
            return Err(PipelineError::Usage(
                "--scan-mode full-history requires --kingfisher-bin".to_owned(),
            ));
        };
        if !path.exists() {
            return Err(PipelineError::History(HistoryError::MissingBinary {
                path: path.display().to_string(),
            }));
        }
        Ok(())
    }

    /// Build the Kingfisher configuration for one repository.
    fn history_config(
        &self,
        repo: &RepoInfo,
        target: &Path,
        repo_dir: &Path,
        git_history: akc_history::GitHistory,
        branch: Option<String>,
        since_commit: Option<String>,
    ) -> HistoryConfig {
        let scope = match git_history {
            akc_history::GitHistory::Full => "history",
            akc_history::GitHistory::None => "head",
        };
        let mut config = HistoryConfig::new(
            repo.full_name.clone(),
            target,
            self.params.kingfisher_bin.trim(),
        );
        config.repo_dir = Some(repo_dir.to_path_buf());
        config.repo_source = repo.source.clone();
        config.discovery_query = repo
            .metadata_str("discovery_query")
            .unwrap_or_default()
            .to_owned();
        config.git_history = git_history;
        config.scope = scope.to_owned();
        config.jobs = self.params.kingfisher_jobs.max(1);
        let repo_timeout = Duration::from_secs(self.params.repo_timeout_s.max(1));
        config.timeout =
            Duration::from_secs(self.params.kingfisher_timeout_s.max(1)).min(repo_timeout);
        config.max_file_size_mb = self.kingfisher_max_file_size_mb();
        config.rules_path = non_empty_text(&self.params.kingfisher_rules_path);
        config.rule = non_empty_text(&self.params.kingfisher_rule);
        config.branch = branch;
        config.include_paths.clone_from(&self.params.include_paths);
        config.skip_paths.clone_from(&self.params.skip_paths);
        config
            .include_extensions
            .clone_from(&self.params.include_extensions);
        config
            .skip_extensions
            .clone_from(&self.params.skip_extensions);
        config.include_vendor = self.params.include_vendor;
        // History bounds belong to the full-history invocation only; the HEAD
        // worktree pass always scans the checked-out tree.
        if git_history == akc_history::GitHistory::Full {
            config.since_hours = self.params.history_since_hours;
            config.history_until = self.params.history_until.clone();
        }
        config.since_commit = since_commit;
        config.min_confidence = 0.0;
        config.no_binary = self.params.kingfisher_no_binary;
        config.no_extract_archives = self.params.kingfisher_no_extract_archives;
        config.canary_keys.clone_from(&self.canary_keys);
        config
    }

    /// Human-readable bounds recorded in `summary.coverage`.
    fn history_bounds(&self) -> Vec<String> {
        let mut bounds = Vec::new();
        if let Some(branch) = self.branch() {
            bounds.push(format!("branch={branch}"));
        }
        if self.params.history_since_hours > 0 {
            bounds.push(format!("since_hours={}", self.params.history_since_hours));
        }
        let since = self.params.history_since_commit.trim();
        if !since.is_empty() {
            bounds.push(format!("since_commit={since}"));
        }
        if self.params.history_max_commits > 0 {
            bounds.push(format!(
                "newest_commits={}",
                self.params.history_max_commits
            ));
        }
        let until = self.params.history_until.trim();
        if !until.is_empty() {
            bounds.push(format!("until={until}"));
        }
        bounds
    }
}

/// Resolve the run directory: an explicit value wins, an empty one becomes
/// `reports/<prefix>-<YYYYMMDD-HHMMSS>` like the 0.3.0 `_default_out`.
pub fn resolve_out_dir(value: &str, prefix: &str) -> PathBuf {
    let trimmed = value.trim();
    if !trimmed.is_empty() {
        return PathBuf::from(trimmed);
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    PathBuf::from("reports").join(format!("{prefix}-{stamp}"))
}

/// Result of one completed pipeline run.
#[derive(Debug)]
pub struct PipelineOutcome {
    /// Run-level status.
    pub status: RunStatus,
    /// Typed summary, also written to `summary.json`.
    pub summary: RunSummary,
    /// Aggregate counters.
    pub stats: ScanStats,
    /// Every candidate, dropped ones included.
    pub candidates: Vec<Candidate>,
    /// Per-repository results.
    pub repos: Vec<RepoReport>,
    /// Number of lines in `events.jsonl`.
    pub events: u64,
}

impl PipelineOutcome {
    /// Artifact paths of the run.
    pub fn artifacts(&self) -> &ArtifactPaths {
        &self.summary.artifacts
    }

    /// Whether the process should exit non-zero.
    ///
    /// A run with some failed repositories is deliberately allowed to finish
    /// as `partial` when at least one repository produced a usable result.
    /// Only an all-failed run or a discovery failure is a run-level failure;
    /// one bad repository must not turn an otherwise useful batch into a
    /// failed run.
    pub fn failed(&self) -> bool {
        !self.summary.discovery_error.is_empty() || self.status == RunStatus::Failed
    }

    /// Number of planted canary keys recovered.
    pub fn canary_found(&self) -> u64 {
        self.stats.canary_found()
    }

    /// Canary recall (0 when nothing was planted).
    pub fn canary_recall(&self) -> f64 {
        self.stats.canary_recall()
    }
}

/// Scan an explicit repository list (`scan --repo` / `--repos-file`).
///
/// This is the retained 0.3.0 manual path (design D12): the repositories are
/// labelled `repo_source=manual` and no discovery request is made.
///
/// # Errors
///
/// See [`run_head_pipeline`].
pub fn run_manual_pipeline(
    config: PipelineConfig,
    repos: Vec<String>,
) -> Result<PipelineOutcome, PipelineError> {
    run_pipeline(config, DiscoveryPlan::Manual(repos))
}

/// Execute one pipeline run in the configured [`ScanMode`].
///
/// The call is synchronous and must not be made from inside a Tokio runtime:
/// keyword discovery is driven by a dedicated current-thread runtime.
///
/// # Errors
///
/// Returns [`PipelineError::Unsupported`] for the Gitee API HEAD mode (belongs
/// to another milestone), [`PipelineError::Usage`] for an invalid configuration
/// or an empty explicit repository list, [`PipelineError::History`] when a
/// full-history run has no usable Kingfisher binary, and an I/O/state/git error
/// when the run cannot continue.
pub fn run_pipeline(
    config: PipelineConfig,
    plan: DiscoveryPlan,
) -> Result<PipelineOutcome, PipelineError> {
    ensure_supported_modes(&config)?;
    if config.scan_mode == ScanMode::FullHistory {
        config.require_history_binary()?;
    }
    let started = Instant::now();
    let started_at = Utc::now();
    std::fs::create_dir_all(&config.out_dir)
        .map_err(|source| PipelineError::io("create the run directory", &config.out_dir, source))?;
    let ledger = EventSink::create(&config.out_dir)
        .map_err(|source| PipelineError::io("create events.jsonl", &config.out_dir, source))?;
    let state = open_state(&config)?;

    let cutoff = started_at - TimeDelta::days(i64::from(config.params.since_days));
    ledger
        .emit(&Event::PipelineStart {
            scan_mode: config.scan_mode.as_str().to_owned(),
            discovery_mode: plan.discovery_mode().to_owned(),
            since_days: config.params.since_days,
            cutoff: format_rfc3339(cutoff),
            max_stars: config.params.max_stars,
            max_forks: config.params.max_forks,
            max_repos: config.params.max_repos,
            range_key: None,
            range_top_id: None,
            range_bottom_id: None,
            head_workers: clamp_u32(config.params.head_workers),
            history_workers: clamp_u32(config.params.history_workers),
            validation_mode: "optional_not_run".to_owned(),
        })
        .map_err(|source| ledger_error(&ledger, source))?;

    ensure_state_db_outside_cache(&config)?;
    let clone_timeout = Duration::from_secs(config.params.clone_timeout_s.max(1))
        .min(Duration::from_secs(config.params.repo_timeout_s.max(1)));
    let cache = GitCache::with_git(
        &config.git_cache_dir,
        Git::new().with_timeout(clone_timeout),
    );
    cache.purge_root()?;
    let scanner = match config.scan_mode {
        ScanMode::Head => Some(Arc::new(build_scanner(&config)?)),
        ScanMode::FullHistory => None,
    };
    let api_head = if config.scan_mode == ScanMode::Head && config.head_mode == HeadMode::Api {
        Some(Arc::new(ApiHeadContext::new(&config)?))
    } else {
        None
    };
    let (sender, receiver) = mpsc::sync_channel(discovery_queue_capacity(&config));
    let (feedback_sender, feedback_receiver) = mpsc::channel();
    let feedback_receiver = Arc::new(Mutex::new(feedback_receiver));
    let family_gate = FamilyGate::new();
    let feedback_log = FeedbackLog::new(&config.out_dir.join("keyword-feedback.jsonl"))?;
    let workers = ScanWorkers::start(
        config.clone(),
        state.clone(),
        ledger.clone(),
        receiver,
        Some(feedback_sender),
        scanner,
        api_head,
        cache,
        config.clone_options(),
        started,
        family_gate.clone(),
        feedback_log,
    )?;
    let mut admission = Admission::new(
        config.clone(),
        state.clone(),
        ledger.clone(),
        sender,
        workers.stop_flag(),
        workers.run_done(),
        family_gate,
    );
    let produced = produce_repositories(
        &config,
        plan,
        state.as_ref(),
        &mut admission,
        Some(Arc::clone(&feedback_receiver)),
    );
    let (accepted, skipped, owner_capped) = (
        admission.accepted,
        admission.skipped,
        admission.owner_capped,
    );
    drop(admission);
    if produced.is_err() {
        workers.stop();
    }
    let mut scan = workers.finish()?;
    scan.accepted = accepted;
    scan.skipped = skipped;
    scan.owner_capped = owner_capped;
    let mut phase = produced?;
    apply_pending_feedback(&config, &feedback_receiver, &mut phase)?;
    scan.owner_capped = scan.owner_capped.saturating_add(phase.stats.owner_capped);
    let discovery_error = phase.error.clone();

    let discovery_json = serde_json::json!({
        "mode": phase.mode,
        "stats": &phase.stats,
        "engine": &phase.engine,
        "error": &phase.error,
    });
    let requested = if phase.manual {
        phase.repos.len()
    } else {
        scan.accepted as usize
    };

    let target_repos = success_target(&config, phase.manual, requested);
    let achieved = if config.params.target_success > 0 {
        scan.done
    } else if phase.manual {
        scan.done + scan.skipped
    } else {
        scan.done
    };
    let shortfall = u64::from(target_repos).saturating_sub(achieved);
    let target_met = target_repos > 0 && shortfall == 0;
    let partial_reasons: Vec<String> = scan
        .partial_reasons
        .iter()
        .map(ToString::to_string)
        .collect();
    let partial = !partial_reasons.is_empty() || shortfall > 0 || (scan.failed > 0 && !target_met);
    let completion_reason = completion_reason(&config, &phase, &scan);
    let status = run_status(
        scan.completed,
        scan.done,
        scan.failed,
        partial,
        discovery_error.is_some(),
    );

    let keyword_engine = phase
        .engine
        .as_ref()
        .and_then(|engine| serde_json::to_value(engine).ok());
    let state_block = match &state {
        Some(store) => Some(StateBlock::from_counts(store.counts()?)),
        None => None,
    };
    let artifacts = ArtifactPaths::for_out_dir(&config.out_dir, config.params.output_format);
    let events = ledger.count() + 1;
    let summary = build_summary(SummaryInputs {
        config: &config,
        mode: phase.mode,
        status,
        partial,
        partial_reasons,
        completion_reason,
        discovery_error: discovery_error.unwrap_or_default(),
        started,
        accepted: scan.accepted,
        target_repos,
        shortfall,
        scan: &scan,
        state_block,
        keyword_engine,
        discovery: discovery_json,
        artifacts,
        events,
    });

    crate::report::write_artifacts(&config.out_dir, &summary, &scan.repos, &config.params)
        .map_err(|source| PipelineError::io("write the run artifacts", &config.out_dir, source))?;

    emit_event_with_fields(
        &ledger,
        &Event::PipelineDone {
            duration_s: summary.pipeline.duration_s,
            repos: scan.completed,
            target_repos: summary.pipeline.target_repos,
            shortfall: summary.pipeline.shortfall,
            owner_capped: scan.owner_capped,
            completion_reason: summary.pipeline.completion_reason.clone(),
            raw: scan.stats.raw_candidates,
            fake: scan.stats.obvious_fake_dropped,
            survivors: scan.stats.survivors,
            unique: scan.stats.unique_survivors,
            json: summary.artifacts.report_json.clone(),
            markdown: summary.artifacts.report_markdown.clone(),
        },
        pipeline_cleanup_fields(&scan.cleanup),
    )
    .map_err(|source| ledger_error(&ledger, source))?;

    Ok(PipelineOutcome {
        status,
        summary,
        stats: scan.stats,
        candidates: scan.candidates,
        repos: scan.repos,
        events: ledger.count(),
    })
}

/// Retained name for the mode-aware [`run_pipeline`].
///
/// Callers written against the M2 HEAD-only API keep working; the configured
/// [`ScanMode`] decides whether the head or the full-history phase runs.
///
/// # Errors
///
/// See [`run_pipeline`].
pub fn run_head_pipeline(
    config: PipelineConfig,
    plan: DiscoveryPlan,
) -> Result<PipelineOutcome, PipelineError> {
    run_pipeline(config, plan)
}

/// Run keyword discovery only (the `discover` subcommand).
///
/// Writes `discovery.json` and the keyword-engine state; never scans a
/// repository.
///
/// # Errors
///
/// Returns a discovery, I/O or configuration error.
pub fn run_discovery(
    config: &PipelineConfig,
    search: SearchBackend,
) -> Result<DiscoveryOutcome, PipelineError> {
    if config.params.max_repos == 0 {
        return Err(PipelineError::Usage("--max-repos must be >= 1".to_owned()));
    }
    std::fs::create_dir_all(&config.out_dir).map_err(|source| {
        PipelineError::io("create the discovery directory", &config.out_dir, source)
    })?;
    let state = open_state(config)?;
    let outcome = run_keyword_discovery(config, search, config.params.max_repos, state)?;
    write_discovery_artifacts(config, &outcome)?;
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Discovery phase
// ---------------------------------------------------------------------------

struct DiscoveryPhase {
    repos: Vec<RepoInfo>,
    stats: DiscoveryStats,
    engine: Option<akc_discover::EngineSummary>,
    completion_reason: String,
    error: Option<String>,
    mode: &'static str,
    manual: bool,
}

fn run_keyword_discovery(
    config: &PipelineConfig,
    search: SearchBackend,
    budget: u32,
    state: Option<Arc<StateStore>>,
) -> Result<DiscoveryOutcome, PipelineError> {
    let mode = discovery_mode_from_name(if config.params.keyword_only {
        "keyword"
    } else {
        config.params.discovery_mode.as_str()
    });
    run_keyword_discovery_with_sink(
        config,
        search,
        budget,
        state,
        mode,
        None,
        None,
        None,
        |_| true,
    )
}

fn run_keyword_discovery_with_sink<F>(
    config: &PipelineConfig,
    search: SearchBackend,
    budget: u32,
    state: Option<Arc<StateStore>>,
    mode: DiscoveryMode,
    accepted_count: Option<Arc<AtomicU64>>,
    completed_count: Option<Arc<AtomicU64>>,
    feedback: Option<Arc<Mutex<Receiver<QueryFeedback>>>>,
    sink: F,
) -> Result<DiscoveryOutcome, PipelineError>
where
    F: FnMut(DiscoveryEvent) -> bool,
{
    let mut engine_config = load_keyword_engine_config(config)?;
    // `python_scheduler` is an experimental, unfinished port.  Keep the
    // production path on the tested word-coverage scheduler until its batch
    // sequence has a Python/Rust parity fixture.
    engine_config.python_scheduler = false;
    let shared_state_path = (!config.params.keyword_stats_path.trim().is_empty())
        .then(|| PathBuf::from(config.params.keyword_stats_path.trim()));
    let run_snapshot_path = config.out_dir.join(KEYWORD_ENGINE_FILE);
    let mut pre_admission_skip = match state.as_ref() {
        Some(store) => store
            .blocked_failed_names(config.params.retry_failed)
            .unwrap_or_default(),
        None => HashSet::new(),
    };
    if let Some(store) = state.as_ref()
        && let Ok(covered) = store.covered_names(config.scan_mode)
    {
        pre_admission_skip.extend(covered);
    }
    let mut engine = load_keyword_engine(
        engine_config.clone(),
        shared_state_path.as_deref(),
        &run_snapshot_path,
        config.params.resume,
    );
    let run_feedback_path = config.out_dir.join("keyword-feedback.jsonl");
    let _ = apply_feedback_file(&mut engine, &run_feedback_path.display().to_string());
    let applied_feedback = apply_feedback_file(&mut engine, &config.params.keyword_feedback_path);
    if applied_feedback > 0 {
        tracing::info!(
            count = applied_feedback,
            path = %config.params.keyword_feedback_path,
            "applied panel validation feedback before discovery"
        );
    }
    let mut auto = AutoConfig::default();
    if mode == DiscoveryMode::RangeId {
        auto.supply.enabled = false;
    }
    if !config.params.queries.is_empty() {
        auto.recent_queries.clone_from(&config.params.queries);
        auto.live_queries.clone_from(&config.params.queries);
    }
    if config.params.range_top_id > 0 {
        auto.repo_id_end = config.params.range_top_id.saturating_add(1);
    }
    if config.params.range_bottom_id > 0 {
        auto.repo_id_start = config.params.range_bottom_id;
    }
    if config.params.range_id_batch > 0 {
        auto.repo_id_sample = config.params.range_id_batch;
    }
    if config.params.range_id_workers > 0 {
        auto.repo_id_workers = usize::try_from(config.params.range_id_workers).unwrap_or(8);
    }
    if config.params.range_cursor > 0 {
        auto.repo_id_cursor = config.params.range_cursor;
    }
    if !config.params.range_direction.is_empty() {
        auto.repo_id_direction
            .clone_from(&config.params.range_direction);
    }
    auto.supply.widen_step_days = engine_config.widen_step_days;
    auto.supply.max_since_days = engine_config.max_since_days;
    let relevance = RepoRelevanceConfig {
        enabled: config.params.repo_relevance_enabled,
        min_score: config.params.repo_relevance_min_score,
        strong_terms: config.params.repo_relevance_strong_terms.clone(),
        weak_terms: config.params.repo_relevance_weak_terms.clone(),
        exclude_patterns: config.params.repo_relevance_exclude_patterns.clone(),
    }
    .with_pipeline_defaults();
    let code_mode = match config
        .params
        .gitlab_code_prefilter_mode
        .to_ascii_lowercase()
        .as_str()
    {
        "off" => CodeSignalMode::Off,
        "code" => CodeSignalMode::Code,
        "hybrid" => CodeSignalMode::Hybrid,
        other => {
            return Err(PipelineError::Usage(format!(
                "invalid --gitlab-code-prefilter-mode `{other}`: expected off, code or hybrid"
            )));
        }
    };
    let code_queries = if config.params.gitlab_code_prefilter_queries.is_empty() {
        CodeSignalConfig::default().queries
    } else {
        config.params.gitlab_code_prefilter_queries.clone()
    };
    let code_prefilter = CodeSignalConfig {
        mode: code_mode,
        queries: code_queries,
        max_queries_per_repo: usize::try_from(
            config.params.gitlab_code_prefilter_max_queries_per_repo,
        )
        .unwrap_or(usize::MAX),
        concurrency: config.params.gitlab_code_prefilter_concurrency.max(1),
        timeout_s: config.params.gitlab_code_prefilter_timeout_s.max(1.0),
        retries: config.params.gitlab_code_prefilter_retries.max(1),
        min_hits: usize::try_from(config.params.gitlab_code_prefilter_min_hits.max(1))
            .unwrap_or(usize::MAX),
        metadata_fallback: config.params.gitlab_code_prefilter_metadata_fallback,
        max_candidates: config.params.gitlab_code_prefilter_max_candidates,
    };
    let run_id = if config.params.run_id.trim().is_empty() {
        config.out_dir.display().to_string()
    } else {
        config.params.run_id.clone()
    };
    let discovery_config = DiscoveryConfig {
        mode,
        run_id,
        max_repos: budget,
        target_success: config.params.target_success,
        max_rounds: 0,
        max_run_s: config.remaining_run_s(),
        gate: GateConfig {
            since_days: config.params.since_days,
            created_after: config.params.created_after.clone(),
            created_before: config.params.created_before.clone(),
            max_stars: config.params.max_stars,
            max_forks: config.params.max_forks,
            min_stars: config.params.min_stars,
            min_forks: config.params.min_forks,
            allow_fork: config.params.allow_fork,
            only_fork: config.params.only_fork,
            max_repos_per_owner: config.params.max_repos_per_owner,
            ..GateConfig::default()
        },
        scan_mode: config.scan_mode.as_str().to_owned(),
        engine: engine_config.clone(),
        auto,
        relevance,
        relevance_manual_exempt: config.params.repo_relevance_manual_exempt,
        code_prefilter,
        search: SearchOptions {
            detail_budget: engine_config.detail_budget,
            // Python's keyword loop fetches up to four search pages
            // concurrently (`min(4, detail_workers)`).  This is per query, so
            // one slow page cannot block the rest of the batch.
            // Coverage is query-bound: each widget request takes seconds.
            // Four independent queries in flight cut a 1,073-word audit from
            // roughly an hour to tens of minutes without changing findings.
            query_workers: 4,
            // The keyword cold pass is bounded by the first widget page: the
            // second page is mostly older/duplicate relevance results and
            // doubles discovery latency for little new supply.
            pages: if mode == DiscoveryMode::Keyword { 1 } else { 2 },
            ..SearchOptions::default()
        },
        state_path: Some(run_snapshot_path),
        shared_state_path,
    };

    let mut discoverer = Discoverer::with_engine(search, discovery_config, engine);
    discoverer = discoverer.with_pre_admission_skip(pre_admission_skip);
    if let Some(feedback) = feedback {
        discoverer = discoverer.with_shared_feedback(feedback);
    }
    if let Some(accepted_count) = accepted_count {
        discoverer = discoverer.with_accepted_count(accepted_count);
    }
    if let Some(completed_count) = completed_count {
        discoverer =
            discoverer.with_completed_count(move || completed_count.load(Ordering::Relaxed));
    } else if let Some(store) = state {
        discoverer = discoverer
            .with_completed_count(move || store.counts().map(|counts| counts.done).unwrap_or(0));
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|source| PipelineError::Runtime(source.to_string()))?;
    runtime
        .block_on(discoverer.run_with_observer(sink))
        .map_err(classify_discovery_error)
}

/// Load the panel's run-scoped keyword config and merge explicit CLI queries.
pub fn load_keyword_engine_config(
    config: &PipelineConfig,
) -> Result<KeywordEngineConfig, PipelineError> {
    let mut engine = if config.params.keyword_config_path.trim().is_empty() {
        KeywordEngineConfig::default()
    } else {
        let path = PathBuf::from(config.params.keyword_config_path.trim());
        let text = std::fs::read_to_string(&path)
            .map_err(|source| PipelineError::io("read keyword config", &path, source))?;
        KeywordEngineConfig::from_panel_json(&text).map_err(classify_discovery_error)?
    };
    let mut custom = Vec::new();
    let mut seen = HashSet::new();
    for query in config
        .params
        .queries
        .iter()
        .chain(engine.packs.custom.iter())
    {
        let query = query.trim();
        if !query.is_empty() && seen.insert(query.to_lowercase()) {
            custom.push(query.to_owned());
        }
    }
    engine.packs.custom = custom;
    if let Ok(value) = std::env::var("AKC_KEYWORD_PREFILTER_MODE") {
        engine.prefilter_mode = match value.trim().to_ascii_lowercase().as_str() {
            "shadow" => akc_discover::KeywordPrefilterMode::Shadow,
            "strict_age" | "strict-age" => akc_discover::KeywordPrefilterMode::StrictAge,
            _ => engine.prefilter_mode,
        };
    }
    Ok(engine)
}

fn load_keyword_engine(
    config: KeywordEngineConfig,
    shared_state_path: Option<&Path>,
    run_snapshot: &Path,
    resume: bool,
) -> KeywordEngine {
    // A resumed run owns its local snapshot; a new run must start from the
    // shared latest state. Reversing this unconditionally lets a stale
    // run-local terminal state mask newer cross-run feedback.
    if resume && run_snapshot.exists() {
        match KeywordEngine::load(config.clone(), run_snapshot) {
            Ok(engine) => return engine,
            Err(error) => {
                tracing::warn!(
                    path = %run_snapshot.display(),
                    error = %error,
                    "run-local keyword engine snapshot could not be loaded"
                );
            }
        }
    }
    if let Some(path) = shared_state_path.filter(|path| path.exists()) {
        match KeywordEngine::load(config.clone(), path) {
            Ok(engine) => return engine,
            Err(error) => {
                let decode_failure = matches!(error, DiscoverError::StateDecode { .. });
                tracing::warn!(
                    path = %path.display(),
                    decode_failure,
                    error = %error,
                    "shared keyword engine state could not be loaded"
                );
                if decode_failure {
                    quarantine_keyword_state(path);
                }
            }
        }
    }
    if !resume && run_snapshot.exists() {
        match KeywordEngine::load(config.clone(), run_snapshot) {
            Ok(engine) => return engine,
            Err(error) => {
                tracing::warn!(
                    path = %run_snapshot.display(),
                    error = %error,
                    "run-local keyword engine snapshot could not be loaded"
                );
            }
        }
    }
    KeywordEngine::new(config)
}

fn apply_feedback_file(engine: &mut KeywordEngine, path: &str) -> usize {
    let path = path.trim();
    if path.is_empty() {
        return 0;
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(error) => {
            tracing::warn!(path, %error, "could not read keyword feedback");
            return 0;
        }
    };
    let mut applied = 0;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<QueryFeedback>(line) {
            Ok(item) => {
                if engine.apply_feedback(item) {
                    applied += 1;
                }
            }
            Err(error) => {
                tracing::warn!(path, %error, "skipping malformed keyword feedback line");
            }
        }
    }
    applied
}

fn quarantine_keyword_state(path: &Path) {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("keyword-engine.json");
    let quarantine = path.with_file_name(format!("{file_name}.corrupt-{stamp}"));
    if let Err(error) = std::fs::rename(path, &quarantine) {
        tracing::warn!(
            path = %path.display(),
            quarantine = %quarantine.display(),
            error = %error,
            "could not quarantine corrupt keyword engine state"
        );
    }
}

fn classify_discovery_error(error: DiscoverError) -> PipelineError {
    match error {
        DiscoverError::InvalidConfig(message) => PipelineError::Usage(message),
        other => PipelineError::Discovery(other),
    }
}

fn write_discovery_artifacts(
    config: &PipelineConfig,
    outcome: &DiscoveryOutcome,
) -> Result<(), PipelineError> {
    let path = config.out_dir.join(DISCOVERY_FILE);
    let repos: Vec<Value> = outcome.repos.iter().map(discovered_document).collect();
    let document = serde_json::json!({
        "generated_at": format_rfc3339(Utc::now()),
        "run_id": &config.params.run_id,
        "out_dir": config.out_dir.display().to_string(),
        "stats": &outcome.stats,
        "engine": &outcome.engine,
        "repos": repos,
    });
    let payload = serde_json::to_vec_pretty(&document).map_err(|source| PipelineError::Io {
        context: "encode discovery.json".to_owned(),
        path: path.clone(),
        source: std::io::Error::other(source),
    })?;
    std::fs::write(&path, payload)
        .map_err(|source| PipelineError::io("write discovery.json", &path, source))
}

fn discovered_document(discovered: &DiscoveredRepo) -> Value {
    let repo = &discovered.repo;
    serde_json::json!({
        "full_name": &repo.full_name,
        "repo_id": repo.repo_id,
        "html_url": &repo.html_url,
        "clone_url": &repo.clone_url,
        "created_at": &repo.created_at,
        "stars": repo.stars,
        "forks": repo.forks,
        "fork": repo.fork,
        "size_kb": repo.size_kb,
        "source": &repo.source,
        "query": &discovered.query,
    })
}

struct Admission {
    config: PipelineConfig,
    state: Option<Arc<StateStore>>,
    events: EventSink,
    sender: SyncSender<RepoInfo>,
    stop: Arc<AtomicBool>,
    run_done: Arc<AtomicU64>,
    enqueued: HashSet<String>,
    owner_counts: BTreeMap<String, u64>,
    accepted: u64,
    accepted_count: Arc<AtomicU64>,
    skipped: u64,
    skip_counts: BTreeMap<String, u64>,
    owner_capped: u64,
    target_hit: bool,
    deadline_hit: bool,
    error: Option<PipelineError>,
    last_progress: Instant,
    family_gate: FamilyGate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdmissionDecision {
    Enqueued,
    Skipped,
    Stop,
}

impl Admission {
    fn new(
        config: PipelineConfig,
        state: Option<Arc<StateStore>>,
        events: EventSink,
        sender: SyncSender<RepoInfo>,
        stop: Arc<AtomicBool>,
        run_done: Arc<AtomicU64>,
        family_gate: FamilyGate,
    ) -> Self {
        Self {
            config,
            state,
            events,
            sender,
            stop,
            run_done,
            enqueued: HashSet::new(),
            owner_counts: BTreeMap::new(),
            accepted: 0,
            accepted_count: Arc::new(AtomicU64::new(0)),
            skipped: 0,
            skip_counts: BTreeMap::new(),
            owner_capped: 0,
            target_hit: false,
            deadline_hit: false,
            error: None,
            last_progress: Instant::now(),
            family_gate,
        }
    }

    fn emit_skip(
        &mut self,
        repo: &RepoInfo,
        reason: &str,
        detail: String,
    ) -> Result<(), PipelineError> {
        let count = {
            let count = self.skip_counts.entry(reason.to_owned()).or_insert(0);
            *count += 1;
            *count
        };
        let query = repo
            .metadata_str("discovery_query")
            .or_else(|| repo.metadata_str("query"))
            .unwrap_or_default()
            .to_owned();
        emit_custom_event(
            &self.events,
            "repo_skipped",
            serde_json::json!({
                "repo": &repo.full_name,
                "reason": reason,
                "detail": detail,
                "query": &query,
                "discovery_query": &query,
                "source": &repo.source,
                "phase": "admission",
                "count": count,
            }),
        )
        .map_err(|source| ledger_error(&self.events, source))
    }

    fn enqueue(&mut self, mut repo: RepoInfo) -> Result<AdmissionDecision, PipelineError> {
        if self.config.deadline_reached() {
            self.deadline_hit = true;
            self.stop.store(true, Ordering::SeqCst);
            return Ok(AdmissionDecision::Stop);
        }
        let target_hit = self.config.params.target_success > 0
            && self.run_done.load(Ordering::SeqCst) >= u64::from(self.config.params.target_success);
        if self.stop.load(Ordering::SeqCst)
            || self.accepted >= u64::from(self.config.params.max_repos)
            || target_hit
        {
            self.target_hit = target_hit;
            return Ok(AdmissionDecision::Stop);
        }
        let repo_key = repo.full_name.to_lowercase();
        if self.enqueued.contains(&repo_key) {
            self.emit_skip(
                &repo,
                "duplicate",
                "duplicate repository in the same discovery run".to_owned(),
            )?;
            return Ok(AdmissionDecision::Skipped);
        }
        let retry_failed = self.config.params.retry_failed;
        if let Some(store) = &self.state
            && !store.should_scan(&repo, self.config.scan_mode, retry_failed)?
        {
            let status = store.status(&repo.full_name)?;
            let (reason, detail) = if status == "failed" && !retry_failed {
                (
                    "retry_skipped",
                    "previous scan failed and retry_failed=false".to_owned(),
                )
            } else {
                (
                    "covered",
                    format!(
                        "repository version already covered for {}",
                        self.config.scan_mode.as_str()
                    ),
                )
            };
            self.skipped += 1;
            self.emit_skip(&repo, reason, detail)?;
            return Ok(AdmissionDecision::Skipped);
        }
        if !owner_exempt(&repo.source)
            && !owner_allowed(&repo, &mut self.owner_counts, &self.config)
        {
            self.owner_capped += 1;
            self.emit_skip(
                &repo,
                "owner_cap",
                format!(
                    "max_repos_per_owner={} reached",
                    self.config.params.max_repos_per_owner
                ),
            )?;
            return Ok(AdmissionDecision::Skipped);
        }
        let discovery_query = repo
            .metadata_str("discovery_query")
            .or_else(|| repo.metadata_str("query"))
            .unwrap_or_default()
            .to_owned();
        if self
            .family_gate
            .is_blocked(&discovery_query, self.family_gate.round())
        {
            self.skipped += 1;
            self.emit_skip(
                &repo,
                "family_circuit_open",
                format!("family admission is blocked for `{discovery_query}`"),
            )?;
            return Ok(AdmissionDecision::Skipped);
        }
        let family_wait = Instant::now() + Duration::from_secs(10);
        while !self
            .family_gate
            .try_admit(&discovery_query, self.family_gate.round())
        {
            if self.stop.load(Ordering::SeqCst) || self.config.deadline_reached() {
                self.deadline_hit = self.config.deadline_reached();
                return Ok(AdmissionDecision::Stop);
            }
            if self
                .family_gate
                .is_blocked(&discovery_query, self.family_gate.round())
                || Instant::now() >= family_wait
            {
                self.skipped += 1;
                self.emit_skip(
                    &repo,
                    "family_busy",
                    "family admission became blocked or stayed saturated; skipping this candidate"
                        .to_owned(),
                )?;
                return Ok(AdmissionDecision::Skipped);
            }
            thread::sleep(Duration::from_millis(25));
        }
        if let Some(store) = &self.state {
            if let Err(error) = store.add_repo(&repo) {
                self.family_gate.release(&discovery_query);
                return Err(error.into());
            }
        }
        let ordinal = self.accepted.saturating_add(1);
        repo.metadata.insert(
            "scan_attempt_id".to_owned(),
            Value::String(format!(
                "{}:{}:{}",
                self.config.params.run_id,
                repo.repo_key(),
                ordinal
            )),
        );
        if let Err(source) = emit_event_with_fields(
            &self.events,
            &Event::RepoDiscovered {
                n: ordinal,
                repo: repo.full_name.clone(),
                repo_id: repo.repo_id,
                created_at: repo.created_at.clone(),
                stars: repo.stars,
                forks: repo.forks,
                source: repo.source.clone(),
            },
            serde_json::json!({ "discovery_query": discovery_query }),
        ) {
            self.family_gate.release(&discovery_query);
            return Err(ledger_error(&self.events, source));
        }

        let mut queued = repo;
        let queued_at = format_rfc3339(Utc::now());
        queued
            .metadata
            .insert("queued_at".to_owned(), Value::String(queued_at));
        loop {
            if self.stop.load(Ordering::SeqCst) || self.config.deadline_reached() {
                self.family_gate.release(&discovery_query);
                self.skipped += 1;
                self.emit_skip(
                    &queued,
                    "queue_stopped",
                    "run stopped while waiting for scan queue capacity".to_owned(),
                )?;
                return Ok(AdmissionDecision::Stop);
            }
            match self.sender.try_send(queued) {
                Ok(()) => {
                    self.enqueued.insert(repo_key);
                    self.accepted = ordinal;
                    self.accepted_count.fetch_add(1, Ordering::SeqCst);
                    return Ok(AdmissionDecision::Enqueued);
                }
                Err(TrySendError::Full(repo)) => {
                    queued = repo;
                    thread::sleep(Duration::from_millis(25));
                }
                Err(TrySendError::Disconnected(repo)) => {
                    self.family_gate.release(&discovery_query);
                    self.skipped += 1;
                    self.emit_skip(
                        &repo,
                        "queue_closed",
                        "scan queue disconnected; repository was not enqueued".to_owned(),
                    )?;
                    self.stop.store(true, Ordering::SeqCst);
                    return Ok(AdmissionDecision::Stop);
                }
            }
        }
    }

    fn enqueue_from_sink(&mut self, repo: RepoInfo) -> bool {
        match self.enqueue(repo) {
            Ok(AdmissionDecision::Enqueued | AdmissionDecision::Skipped) => true,
            Ok(AdmissionDecision::Stop) => false,
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }

    fn observe_discovery(&mut self, event: DiscoveryEvent) -> bool {
        match event {
            DiscoveryEvent::Repo(repo) => self.enqueue_from_sink(repo.repo),
            DiscoveryEvent::Progress(progress) => {
                if self.config.deadline_reached() {
                    self.deadline_hit = true;
                    return false;
                }
                if progress.stage == "widget" && progress.page <= 1 {
                    self.family_gate.begin_round();
                }
                if progress.stage != "done" && self.last_progress.elapsed() < Duration::from_secs(1)
                {
                    return true;
                }
                self.last_progress = Instant::now();
                match serde_json::to_value(&progress)
                    .map_err(|error| PipelineError::Runtime(error.to_string()))
                    .and_then(|value| {
                        self.events
                            .emit_discovery_progress(&value)
                            .map_err(|source| ledger_error(&self.events, source))
                    }) {
                    Ok(()) => true,
                    Err(error) => {
                        self.error = Some(error);
                        false
                    }
                }
            }
        }
    }

    fn accepted_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.accepted_count)
    }

    fn run_done_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.run_done)
    }
}

fn produce_repositories(
    config: &PipelineConfig,
    plan: DiscoveryPlan,
    state: Option<&Arc<StateStore>>,
    admission: &mut Admission,
    feedback: Option<Arc<Mutex<Receiver<QueryFeedback>>>>,
) -> Result<DiscoveryPhase, PipelineError> {
    let discovery_mode = plan.discovery_mode();
    if config.params.resume
        && let Some(store) = state
    {
        let pending = store.pending_repos(
            config.params.retry_failed,
            Some(config.params.max_repos as usize),
        )?;
        for repo in pending {
            if admission.enqueue(repo)? == AdmissionDecision::Stop {
                break;
            }
        }
    }
    if let Some(error) = admission.error.take() {
        return Err(error);
    }

    match plan {
        DiscoveryPlan::Manual(items) => {
            let mut repos = Vec::with_capacity(items.len());
            for item in items {
                repos.push(normalize_manual_repo(&item).map_err(|error| {
                    PipelineError::Usage(format!("invalid repository `{item}`: {error}"))
                })?);
            }
            if repos.is_empty() {
                return Err(PipelineError::Usage(
                    "no valid repositories to scan".to_owned(),
                ));
            }
            if state.is_some() {
                hydrate_manual_gitee_versions(&mut repos);
            }
            for repo in &repos {
                if admission.enqueue(repo.clone())? == AdmissionDecision::Stop {
                    break;
                }
            }
            if let Some(error) = admission.error.take() {
                return Err(error);
            }
            let phase = DiscoveryPhase {
                repos,
                stats: DiscoveryStats {
                    discovered: admission.accepted,
                    ..DiscoveryStats::default()
                },
                engine: None,
                completion_reason: "manual_only".to_owned(),
                error: None,
                mode: "manual",
                manual: true,
            };
            emit_discovery_done(admission, &phase)?;
            Ok(phase)
        }
        DiscoveryPlan::Keyword(search)
        | DiscoveryPlan::Auto(search)
        | DiscoveryPlan::RangeId(search) => {
            let remaining = config
                .params
                .max_repos
                .saturating_sub(u32::try_from(admission.accepted).unwrap_or(u32::MAX));
            let mut phase = DiscoveryPhase {
                repos: Vec::new(),
                stats: DiscoveryStats::default(),
                engine: None,
                completion_reason: String::new(),
                error: None,
                mode: discovery_mode,
                manual: false,
            };
            if remaining > 0 {
                match run_keyword_discovery_with_sink(
                    config,
                    search,
                    config.params.max_repos,
                    state.cloned(),
                    discovery_mode_from_name(discovery_mode),
                    Some(admission.accepted_counter()),
                    Some(admission.run_done_counter()),
                    feedback,
                    |event| admission.observe_discovery(event),
                ) {
                    Ok(outcome) => {
                        phase.repos = outcome.repos.into_iter().map(|repo| repo.repo).collect();
                        phase.stats = outcome.stats;
                        phase.engine = Some(outcome.engine);
                    }
                    Err(PipelineError::Discovery(error)) => {
                        tracing::warn!(error = %error, "keyword discovery failed");
                        let message = error.to_string();
                        admission
                            .events
                            .emit(&Event::DiscoveryError {
                                error: message.clone(),
                            })
                            .map_err(|source| ledger_error(&admission.events, source))?;
                        phase.error = Some(message);
                    }
                    Err(error) => return Err(error),
                }
            } else {
                phase.stats.terminal_reason = "max_repos_reached".to_owned();
            }
            if let Some(error) = admission.error.take() {
                return Err(error);
            }
            phase.completion_reason = if admission.deadline_hit {
                "run_deadline_exceeded".to_owned()
            } else if admission.target_hit {
                "target_reached".to_owned()
            } else if admission.accepted >= u64::from(config.params.max_repos) {
                "max_repos_reached".to_owned()
            } else if phase.stats.terminal_reason.is_empty()
                || phase.stats.terminal_reason == "consumer_stopped"
            {
                if phase.error.is_some() {
                    "discovery_failed".to_owned()
                } else {
                    "discovery_exhausted".to_owned()
                }
            } else {
                phase.stats.terminal_reason.clone()
            };
            emit_discovery_done(admission, &phase)?;
            Ok(phase)
        }
    }
}

fn apply_pending_feedback(
    config: &PipelineConfig,
    feedback: &Arc<Mutex<Receiver<QueryFeedback>>>,
    phase: &mut DiscoveryPhase,
) -> Result<(), PipelineError> {
    if phase.engine.is_none() {
        return Ok(());
    }
    let receiver = feedback.lock().unwrap_or_else(PoisonError::into_inner);
    let mut pending = Vec::new();
    while let Ok(item) = receiver.try_recv() {
        pending.push(item);
    }
    drop(receiver);
    let engine_config = load_keyword_engine_config(config)?;
    let shared_state_path = (!config.params.keyword_stats_path.trim().is_empty())
        .then(|| PathBuf::from(config.params.keyword_stats_path.trim()));
    let snapshot_path = config.out_dir.join(KEYWORD_ENGINE_FILE);
    let mut engine = load_keyword_engine(
        engine_config,
        shared_state_path.as_deref(),
        &snapshot_path,
        true,
    );
    let file_applied = apply_feedback_file(&mut engine, &config.params.keyword_feedback_path);
    let run_feedback = config.out_dir.join("keyword-feedback.jsonl");
    let run_file_applied = apply_feedback_file(&mut engine, &run_feedback.display().to_string());
    if pending.is_empty() && file_applied == 0 && run_file_applied == 0 {
        return Ok(());
    }
    for item in pending {
        engine.apply_feedback(item);
    }
    engine.save_to(&snapshot_path)?;
    if let Some(path) = shared_state_path {
        engine.save_to(path)?;
    }
    phase.engine = Some(engine.summary());
    Ok(())
}

fn emit_discovery_done(admission: &Admission, phase: &DiscoveryPhase) -> Result<(), PipelineError> {
    let health = serde_json::json!({
        "stats": &phase.stats,
        "engine": &phase.engine,
    });
    admission
        .events
        .emit(&Event::DiscoveryDone {
            discovered: admission.accepted,
            health,
            completion_reason: phase.completion_reason.clone(),
            requests: phase.stats.requests,
            retries: phase.stats.retries,
            rate_limit_waits: phase.stats.rate_limit_waits,
            rate_limit_wait_seconds: round3(phase.stats.rate_limit_wait_seconds),
        })
        .map_err(|source| ledger_error(&admission.events, source))
}

struct ScanAggregate {
    phase: Option<ScanPhaseResult>,
    fingerprints: HashSet<String>,
}

struct ScanShared {
    aggregate: Mutex<ScanAggregate>,
    stop: Arc<AtomicBool>,
    run_done: Arc<AtomicU64>,
    scan_inflight: AtomicU64,
    error: Mutex<Option<PipelineError>>,
    family_gate: FamilyGate,
}

struct ScanReservation {
    shared: Arc<ScanShared>,
    active: bool,
}

impl ScanReservation {
    fn acquire(shared: Arc<ScanShared>, target: u64) -> Option<Self> {
        if target == 0 {
            return Some(Self {
                shared,
                active: false,
            });
        }
        loop {
            let done = shared.run_done.load(Ordering::SeqCst);
            if done >= target {
                return None;
            }
            let inflight = shared.scan_inflight.load(Ordering::SeqCst);
            if done.saturating_add(inflight) >= target {
                if shared.stop.load(Ordering::SeqCst) {
                    return None;
                }
                // Another worker owns the last target slot.  Keep this
                // dequeued repository pending: if that worker fails or is
                // partial, this worker must be allowed to try it instead of
                // accepting a guaranteed shortfall.
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            if shared
                .scan_inflight
                .compare_exchange(
                    inflight,
                    inflight.saturating_add(1),
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
                .is_ok()
            {
                return Some(Self {
                    shared,
                    active: true,
                });
            }
        }
    }
}

impl Drop for ScanReservation {
    fn drop(&mut self) {
        if self.active {
            self.shared.scan_inflight.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// Shared Gitee API client and async runtime for `--head-mode api`.
struct ApiHeadContext {
    client: GiteeClient,
    runtime: tokio::runtime::Runtime,
    options: ApiScanOptions,
}

impl ApiHeadContext {
    fn new(config: &PipelineConfig) -> Result<Self, PipelineError> {
        let mut gitee = GiteeConfig::default();
        if let Some(token) = crate::commands::resolve_gitee_token() {
            gitee = gitee.with_token(token);
        }
        let client = GiteeClient::new(gitee)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| {
                PipelineError::Runtime(format!("start the API HEAD runtime: {error}"))
            })?;
        let options = ApiScanOptions {
            branch: config.branch().unwrap_or_default().to_owned(),
            fetch_workers: config.params.fetch_workers,
            max_files: Some(config.params.max_files),
        };
        Ok(Self {
            client,
            runtime,
            options,
        })
    }
}

struct ScanWorkers {
    handles: Vec<JoinHandle<()>>,
    shared: Arc<ScanShared>,
    cleanup: Arc<Mutex<Option<CacheCleanup>>>,
}

impl ScanWorkers {
    #[allow(clippy::too_many_arguments)]
    fn start(
        config: PipelineConfig,
        state: Option<Arc<StateStore>>,
        events: EventSink,
        receiver: Receiver<RepoInfo>,
        feedback: Option<Sender<QueryFeedback>>,
        scanner: Option<Arc<HeadScanner>>,
        api_head: Option<Arc<ApiHeadContext>>,
        cache: GitCache,
        clone_options: CloneOptions,
        started: Instant,
        family_gate: FamilyGate,
        feedback_log: FeedbackLog,
    ) -> Result<Self, PipelineError> {
        let shared = Arc::new(ScanShared {
            aggregate: Mutex::new(ScanAggregate {
                phase: Some(empty_scan_phase(&config)),
                fingerprints: HashSet::new(),
            }),
            stop: Arc::new(AtomicBool::new(false)),
            run_done: Arc::new(AtomicU64::new(0)),
            scan_inflight: AtomicU64::new(0),
            error: Mutex::new(None),
            family_gate: family_gate.clone(),
        });
        let cleanup = Arc::new(Mutex::new(Some(CacheCleanup::new(cache.clone()))));
        let receiver = Arc::new(Mutex::new(receiver));
        let worker_count = config.workers.max(1);
        let mut handles = Vec::with_capacity(worker_count);
        for index in 0..worker_count {
            let config = config.clone();
            let state = state.clone();
            let events = events.clone();
            let receiver = Arc::clone(&receiver);
            let feedback = feedback.clone();
            let scanner = scanner.clone();
            let api_head = api_head.clone();
            let cache = cache.clone();
            let clone_options = clone_options.clone();
            let shared = Arc::clone(&shared);
            let cleanup = Arc::clone(&cleanup);
            let feedback_log = feedback_log.clone();
            let handle = thread::Builder::new()
                .name(format!("akc-scan-{index}"))
                .spawn(move || {
                    if let Err(error) = scan_worker(
                        config,
                        state,
                        events,
                        receiver,
                        feedback,
                        scanner,
                        api_head,
                        cache,
                        clone_options,
                        shared.clone(),
                        cleanup,
                        started,
                        Arc::clone(&shared).family_gate.clone(),
                        feedback_log.clone(),
                    ) {
                        shared.stop.store(true, Ordering::SeqCst);
                        let mut slot = shared.error.lock().unwrap_or_else(PoisonError::into_inner);
                        if slot.is_none() {
                            *slot = Some(error);
                        }
                    }
                })
                .map_err(|source| {
                    PipelineError::Runtime(format!("failed to start scan worker: {source}"))
                })?;
            handles.push(handle);
        }
        Ok(Self {
            handles,
            shared,
            cleanup,
        })
    }

    fn stop_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.stop)
    }

    fn run_done(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.shared.run_done)
    }

    fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }

    fn finish(mut self) -> Result<ScanPhaseResult, PipelineError> {
        for handle in self.handles.drain(..) {
            if handle.join().is_err() {
                let mut slot = self
                    .shared
                    .error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if slot.is_none() {
                    *slot = Some(PipelineError::Runtime("a scan worker panicked".to_owned()));
                }
            }
        }
        let cleanup = self
            .cleanup
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut cleanup_report = None;
        let mut cleanup_error = None;
        if let Some(cleanup) = cleanup {
            match cleanup.finish() {
                Ok(report) => cleanup_report = Some(report),
                Err(error) => cleanup_error = Some(error),
            }
        }
        let mut error = self
            .shared
            .error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if error.is_none() {
            error = cleanup_error;
        }
        if let Some(error) = error {
            return Err(error);
        }
        let mut aggregate = self
            .shared
            .aggregate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut phase = aggregate
            .phase
            .take()
            .ok_or_else(|| PipelineError::Runtime("scan phase result is missing".to_owned()))?;
        if let Some(report) = cleanup_report {
            phase.cleanup = report;
        }
        Ok(phase)
    }
}

fn empty_scan_phase(config: &PipelineConfig) -> ScanPhaseResult {
    ScanPhaseResult {
        stats: ScanStats {
            canary_expected: u64::try_from(config.canary_keys.len()).unwrap_or(u64::MAX),
            ..ScanStats::default()
        },
        candidates: Vec::new(),
        repos: Vec::new(),
        completed: 0,
        done: 0,
        failed: 0,
        skipped: 0,
        owner_capped: 0,
        accepted: 0,
        partial_reasons: BTreeSet::new(),
        latencies: Vec::new(),
        first_hit_at: None,
        stopped_on_target: false,
        history_complete: true,
        cleanup: CleanupReport::pending(),
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_worker(
    config: PipelineConfig,
    state: Option<Arc<StateStore>>,
    events: EventSink,
    receiver: Arc<Mutex<Receiver<RepoInfo>>>,
    feedback: Option<Sender<QueryFeedback>>,
    scanner: Option<Arc<HeadScanner>>,
    api_head: Option<Arc<ApiHeadContext>>,
    cache: GitCache,
    clone_options: CloneOptions,
    shared: Arc<ScanShared>,
    cleanup: Arc<Mutex<Option<CacheCleanup>>>,
    started: Instant,
    family_gate: FamilyGate,
    feedback_log: FeedbackLog,
) -> Result<(), PipelineError> {
    loop {
        if shared.stop.load(Ordering::SeqCst) || config.deadline_reached() {
            return Ok(());
        }
        let repo = {
            let receiver = receiver.lock().unwrap_or_else(PoisonError::into_inner);
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(repo) => repo,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        };
        let gate_query = repo
            .metadata_str("discovery_query")
            .or_else(|| repo.metadata_str("query"))
            .unwrap_or_default()
            .to_owned();
        if shared.stop.load(Ordering::SeqCst) || config.deadline_reached() {
            family_gate.release(&gate_query);
            return Ok(());
        }
        let Some(_reservation) =
            ScanReservation::acquire(Arc::clone(&shared), u64::from(config.params.target_success))
        else {
            family_gate.release(&gate_query);
            return Ok(());
        };
        let repo_started = Instant::now();
        let (heartbeat_tx, heartbeat_rx) = mpsc::channel::<()>();
        let heartbeat = {
            let heartbeat_events = events.clone();
            let heartbeat_repo = repo.full_name.clone();
            let interval = Duration::from_secs(config.params.heartbeat_s.max(1));
            thread::Builder::new()
                .name(format!("akc-scan-heartbeat-{}", repo.repo_key()))
                .spawn(move || {
                    loop {
                        match heartbeat_rx.recv_timeout(interval) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                let _ = emit_custom_event(
                                    &heartbeat_events,
                                    "scan_heartbeat",
                                    serde_json::json!({
                                        "repo": &heartbeat_repo,
                                        "stage": "scan",
                                        "elapsed_s": repo_started.elapsed().as_secs_f64(),
                                        "heartbeat_s": interval.as_secs(),
                                    }),
                                );
                            }
                        }
                    }
                })
                .ok()
        };
        let family_blocked =
            !gate_query.is_empty() && family_gate.is_blocked(&gate_query, family_gate.round());
        let scanned = if family_blocked {
            Ok(Ok((
                RepoScanOutcome::SkippedFamilyCircuit {
                    query: gate_query.clone(),
                    retry_count: 0,
                },
                0.0,
            )))
        } else {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                scan_one_repository(
                    &config,
                    state.as_ref(),
                    &events,
                    scanner.as_deref(),
                    api_head.as_deref(),
                    &cache,
                    &clone_options,
                    repo.clone(),
                )
            }))
        };
        let (outcome, duration_s) = match scanned {
            Ok(Ok(result)) => result,
            Ok(Err(error)) => {
                tracing::warn!(
                    repo = %repo.full_name,
                    %error,
                    "repository scan failed; skipping this repository"
                );
                (
                    RepoScanOutcome::Failed {
                        error: format!("REPO_SCAN_FAILED: {error}"),
                        retry_count: 0,
                        kind: FeedbackFailureKind::CloneOther,
                        stage: "scan",
                    },
                    repo_started.elapsed().as_secs_f64(),
                )
            }
            Err(_) => {
                tracing::error!(
                    repo = %repo.full_name,
                    "repository scan panicked; skipping this repository"
                );
                (
                    RepoScanOutcome::Failed {
                        error: "REPO_SCAN_PANIC".to_owned(),
                        retry_count: 0,
                        kind: FeedbackFailureKind::Panic,
                        stage: "scan",
                    },
                    repo_started.elapsed().as_secs_f64(),
                )
            }
        };
        let query = repo
            .metadata_str("discovery_query")
            .unwrap_or_default()
            .trim()
            .to_owned();
        let attempt = repo
            .metadata_str("scan_attempt_id")
            .unwrap_or(&repo.full_name)
            .to_owned();
        let feedback_item = if query.is_empty() {
            None
        } else {
            match &outcome {
                RepoScanOutcome::Scanned(result) => {
                    let partial = !result.partial_reasons.is_empty() || result.error.is_some();
                    Some(QueryFeedback {
                        event_id: format!(
                            "scan:{}:{}:{}:{}",
                            config.params.run_id,
                            repo.repo_key(),
                            attempt,
                            if partial { "partial" } else { "complete" }
                        ),
                        query,
                        scan_event: true,
                        survivors: result.stats.survivors,
                        failure: partial.then_some(FeedbackFailureKind::Partial),
                        ..QueryFeedback::default()
                    })
                }
                RepoScanOutcome::Failed { kind, .. } => Some(QueryFeedback {
                    event_id: format!(
                        "scan:{}:{}:{}:failed:{}",
                        config.params.run_id,
                        repo.repo_key(),
                        attempt,
                        failure_kind_name(*kind)
                    ),
                    query,
                    scan_event: true,
                    failure: Some(*kind),
                    ..QueryFeedback::default()
                }),
                RepoScanOutcome::SkippedFamilyCircuit { .. } => Some(QueryFeedback {
                    event_id: format!(
                        "scan:{}:{}:{}:skipped_family",
                        config.params.run_id,
                        repo.repo_key(),
                        attempt
                    ),
                    query,
                    scan_event: true,
                    failure: Some(FeedbackFailureKind::SkippedFamilyCircuit),
                    ..QueryFeedback::default()
                }),
            }
        };
        if let (Some(sender), Some(item)) = (feedback.as_ref(), feedback_item) {
            if let Err(error) = feedback_log.append(&item) {
                shared.stop.store(true, Ordering::SeqCst);
                let mut slot = shared.error.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.is_none() {
                    *slot = Some(error);
                }
                family_gate.release(&gate_query);
                return Ok(());
            }
            if let Err(error) = sender.send(item) {
                tracing::error!(%error, "feedback channel closed; scan result was not sent to the scheduler");
            }
        }
        match &outcome {
            RepoScanOutcome::Failed { kind, .. } => {
                if family_gate.record_failure(&gate_query, *kind, family_gate.round()) {
                    tracing::warn!(
                        query = %gate_query,
                        family = %FamilyGate::family_key(&gate_query),
                        "family circuit opened after structured clone failures"
                    );
                }
            }
            RepoScanOutcome::Scanned(_) => family_gate.recover(&gate_query),
            RepoScanOutcome::SkippedFamilyCircuit { .. } => {}
        }
        let repo_name = repo.full_name.clone();
        let committed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            commit_repository_scan(
                &config,
                state.as_ref(),
                &events,
                &shared,
                repo,
                outcome,
                duration_s,
                started,
                &cleanup,
                &clone_options,
            )
        }));
        match committed {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::error!(
                    repo = %repo_name,
                    %error,
                    "could not record repository result; continuing with remaining repositories"
                );
            }
            Err(_) => {
                tracing::error!(
                    repo = %repo_name,
                    "recording repository result panicked; continuing with remaining repositories"
                );
            }
        }
        drop(heartbeat_tx);
        if let Some(handle) = heartbeat {
            let _ = handle.join();
        }
        family_gate.release(&gate_query);
    }
}

#[allow(clippy::too_many_arguments)]
fn scan_one_repository(
    config: &PipelineConfig,
    state: Option<&Arc<StateStore>>,
    events: &EventSink,
    scanner: Option<&HeadScanner>,
    api_head: Option<&ApiHeadContext>,
    cache: &GitCache,
    clone_options: &CloneOptions,
    repo: RepoInfo,
) -> Result<(RepoScanOutcome, f64), PipelineError> {
    let scan_started = Instant::now();
    if let Some(store) = state {
        store.mark_started(&repo.full_name)?;
    }
    let branch = config
        .branch()
        .map_or_else(|| default_branch(&repo), ToOwned::to_owned);
    let mut start_fields = serde_json::json!({
        "scan_scope": config.scan_mode.as_str(),
        "queued_at": repo.metadata_str("queued_at").unwrap_or_default(),
        "phase": "scan",
        "attempt": 1,
    });
    if let Some(object) = start_fields.as_object_mut() {
        insert_repo_identity(object, &repo);
    }
    emit_event_with_fields(
        events,
        &Event::RepoScanStart {
            repo: repo.full_name.clone(),
            branch,
        },
        start_fields,
    )
    .map_err(|source| ledger_error(events, source))?;
    let mut request = HeadScanRequest::new(repo.clone()).with_repo_source(repo.source.clone());
    if config.scan_mode == ScanMode::Head
        && config.head_mode == HeadMode::Api
        && config.branch().is_none()
        && request.repo.metadata_str("default_branch").is_none()
        && let Some(api) = api_head
    {
        // Python `_ensure_default_branch` resolves the real default through
        // `/repos/{repo}` before falling back to `master`.
        match api
            .runtime
            .block_on(api.client.repo_detail(&request.repo.full_name))
        {
            Ok(meta) if !meta.default_branch.is_empty() => {
                request.repo.metadata.insert(
                    "default_branch".to_owned(),
                    Value::String(meta.default_branch),
                );
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    repo = %request.repo.full_name,
                    %error,
                    "default branch lookup failed; API HEAD will try master"
                );
            }
        }
    }
    let outcome = if config.scan_mode == ScanMode::Head {
        match scanner {
            Some(scanner) if config.head_mode == HeadMode::Api => {
                let api = api_head.ok_or_else(|| {
                    PipelineError::Runtime("API HEAD context is missing".to_owned())
                })?;
                match api
                    .runtime
                    .block_on(scanner.scan_api(&api.client, &request, &api.options))
                {
                    Ok(result) => RepoScanOutcome::Scanned(Box::new(merge_head_pass(result, None))),
                    Err(error) => RepoScanOutcome::Failed {
                        error: error.to_string(),
                        retry_count: 0,
                        kind: FeedbackFailureKind::CloneOther,
                        stage: "api_head",
                    },
                }
            }
            Some(scanner) => {
                let head_pass = kingfisher_head_pass(config, &repo, cache, clone_options);
                scan_repo_with_retries(
                    config,
                    scanner,
                    cache,
                    &request,
                    clone_options,
                    head_pass.as_ref(),
                    events,
                )?
            }
            None => RepoScanOutcome::Failed {
                error: "head scanner unavailable".to_owned(),
                retry_count: 0,
                kind: FeedbackFailureKind::CloneOther,
                stage: "head_setup",
            },
        }
    } else {
        scan_history_repo(config, &repo, cache, clone_options, events)?
    };
    Ok((outcome, scan_started.elapsed().as_secs_f64()))
}

#[allow(clippy::too_many_arguments)]
fn commit_repository_scan(
    config: &PipelineConfig,
    state: Option<&Arc<StateStore>>,
    events: &EventSink,
    shared: &Arc<ScanShared>,
    repo: RepoInfo,
    outcome: RepoScanOutcome,
    duration_s: f64,
    started: Instant,
    cleanup: &Arc<Mutex<Option<CacheCleanup>>>,
    clone_options: &CloneOptions,
) -> Result<(), PipelineError> {
    match outcome {
        RepoScanOutcome::Scanned(result) => {
            let error = result.error.clone().unwrap_or_default();
            let failed = !error.is_empty();
            let retry_count = result.retry_count;
            let scan_status = if failed {
                "failed"
            } else if result.partial_reasons.is_empty() {
                "done"
            } else {
                "partial"
            };
            if let Some(store) = state {
                store.mark_done(
                    &repo.full_name,
                    &ScanOutcome {
                        error: failed.then(|| error.clone()),
                        duration_s,
                        files_total: result.stats.blobs_total,
                        files_scanned: result.stats.blobs_scanned,
                        detector: result.detector.clone(),
                        scan_mode: Some(config.scan_mode),
                        repo_version: akc_store::repo_version(&repo),
                    },
                )?;
            }
            let mut fresh = Vec::new();
            let progressed = {
                let mut guard = shared
                    .aggregate
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let aggregate = &mut *guard;
                let phase = aggregate
                    .phase
                    .as_mut()
                    .ok_or_else(|| PipelineError::Runtime("scan phase missing".to_owned()))?;
                phase.stats.repos_scanned += 1;
                phase.stats.blobs_total += result.stats.blobs_total;
                phase.stats.blobs_scanned += result.stats.blobs_scanned;
                phase.stats.blobs_skipped += result.stats.blobs_skipped;
                phase.stats.bytes_scanned += result.stats.bytes_scanned;
                phase.stats.kingfisher_raw_candidates += result.stats.kingfisher_raw_candidates;
                phase.stats.kingfisher_survivors += result.stats.kingfisher_survivors;
                for reason in &result.partial_reasons {
                    phase.partial_reasons.insert(reason.clone());
                }
                for candidate in &result.findings {
                    phase.stats.record(candidate, candidate.is_canary);
                }
                for candidate in result
                    .findings
                    .iter()
                    .filter(|candidate| !candidate.is_dropped())
                {
                    let new_fingerprint =
                        aggregate.fingerprints.insert(candidate.fingerprint.clone());
                    if phase.first_hit_at.is_none() {
                        phase.first_hit_at = Some(Instant::now());
                    }
                    let ttfh_s = phase
                        .first_hit_at
                        .unwrap_or_else(Instant::now)
                        .saturating_duration_since(started)
                        .as_secs_f64();
                    fresh.push((candidate.clone(), new_fingerprint, ttfh_s));
                }
                phase.completed += 1;
                if failed {
                    phase.failed += 1;
                } else if !result.partial_reasons.is_empty() {
                    // A partial history scan is terminal for this repository,
                    // but it is not a successful target completion.
                } else {
                    phase.done += 1;
                    let done = shared.run_done.fetch_add(1, Ordering::SeqCst) + 1;
                    if config.params.target_success > 0
                        && done >= u64::from(config.params.target_success)
                    {
                        shared.stop.store(true, Ordering::SeqCst);
                    }
                }
                phase.latencies.push(duration_s);
                phase.candidates.extend(result.findings.clone());
                phase.repos.push(RepoReport {
                    repo: repo.clone(),
                    stats: result.stats.clone(),
                    findings: result.findings.clone(),
                    error: error.clone(),
                    duration_s,
                    partial_reasons: result.partial_reasons.clone(),
                });
                if config.scan_mode == ScanMode::FullHistory
                    && (failed || !result.partial_reasons.is_empty())
                {
                    phase.history_complete = false;
                }
                phase.completed
            };
            for (candidate, new_fingerprint, ttfh_s) in fresh {
                events
                    .emit(&Event::finding(&candidate, new_fingerprint, ttfh_s))
                    .map_err(|source| ledger_error(events, source))?;
            }
            let mut done_fields = serde_json::json!({
                "files_scanned": result.stats.blobs_scanned,
                "bytes_scanned": result.stats.bytes_scanned,
                "skip_reason": "",
                "partial_reasons": &result.partial_reasons,
                "cleanup_state": "pending",
                "cleanup_ms": 0,
                "retry_count": retry_count,
                "attempt": retry_count.saturating_add(1),
                "scan_status": scan_status,
                "unique": result.stats.unique_survivors,
                "phase": "scan",
            });
            if let Some(object) = done_fields.as_object_mut() {
                insert_repo_identity(object, &repo);
            }
            emit_event_with_fields(
                events,
                &Event::RepoScanDone {
                    repo: repo.full_name.clone(),
                    error,
                    duration_s: round3(duration_s),
                    raw: result.stats.raw_candidates,
                    fake: result.stats.obvious_fake_dropped,
                    survivors: result.stats.survivors,
                    progressed,
                },
                done_fields,
            )
            .map_err(|source| ledger_error(events, source))?;
        }
        RepoScanOutcome::Failed {
            error,
            retry_count,
            kind,
            stage,
        } => {
            if let Some(store) = state {
                store.mark_done(
                    &repo.full_name,
                    &ScanOutcome {
                        error: Some(error.clone()),
                        duration_s,
                        files_total: 0,
                        files_scanned: 0,
                        detector: history_detector(config),
                        scan_mode: Some(config.scan_mode),
                        repo_version: akc_store::repo_version(&repo),
                    },
                )?;
            }
            let progressed = {
                let mut guard = shared
                    .aggregate
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let aggregate = &mut *guard;
                let phase = aggregate
                    .phase
                    .as_mut()
                    .ok_or_else(|| PipelineError::Runtime("scan phase missing".to_owned()))?;
                phase.completed += 1;
                phase.failed += 1;
                phase.latencies.push(duration_s);
                phase.repos.push(RepoReport {
                    repo: repo.clone(),
                    stats: ScanStats::default(),
                    findings: Vec::new(),
                    error: error.clone(),
                    duration_s,
                    partial_reasons: Vec::new(),
                });
                if config.scan_mode == ScanMode::FullHistory {
                    phase.history_complete = false;
                }
                phase.completed
            };
            let mut done_fields = serde_json::json!({
                "files_scanned": 0,
                "bytes_scanned": 0,
                "skip_reason": "",
                "partial_reasons": [],
                "cleanup_state": "pending",
                "cleanup_ms": 0,
                "retry_count": retry_count,
                "attempt": retry_count.saturating_add(1),
                "scan_status": "failed",
                "unique": 0,
                "phase": "scan",
                "failure_kind": failure_kind_name(kind),
                "failure_stage": stage,
            });
            if let Some(object) = done_fields.as_object_mut() {
                insert_repo_identity(object, &repo);
            }
            emit_event_with_fields(
                events,
                &Event::RepoScanDone {
                    repo: repo.full_name.clone(),
                    error,
                    duration_s: round3(duration_s),
                    raw: 0,
                    fake: 0,
                    survivors: 0,
                    progressed,
                },
                done_fields,
            )
            .map_err(|source| ledger_error(events, source))?;
        }
        RepoScanOutcome::SkippedFamilyCircuit { query, retry_count } => {
            let error = format!("FAMILY_CIRCUIT_OPEN: {query}");
            if let Some(store) = state {
                store.mark_done(
                    &repo.full_name,
                    &ScanOutcome {
                        error: Some(error.clone()),
                        duration_s,
                        files_total: 0,
                        files_scanned: 0,
                        detector: history_detector(config),
                        scan_mode: Some(config.scan_mode),
                        repo_version: akc_store::repo_version(&repo),
                    },
                )?;
            }
            let (progressed, skipped) = {
                let mut guard = shared
                    .aggregate
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let phase = guard
                    .phase
                    .as_mut()
                    .ok_or_else(|| PipelineError::Runtime("scan phase missing".to_owned()))?;
                phase.completed += 1;
                phase.skipped += 1;
                phase.latencies.push(duration_s);
                phase.repos.push(RepoReport {
                    repo: repo.clone(),
                    stats: ScanStats::default(),
                    findings: Vec::new(),
                    error: error.clone(),
                    duration_s,
                    partial_reasons: vec!["family_circuit_open".to_owned()],
                });
                if config.scan_mode == ScanMode::FullHistory {
                    phase.history_complete = false;
                }
                (phase.completed, phase.skipped)
            };
            emit_event_with_fields(
                events,
                &Event::RepoScanDone {
                    repo: repo.full_name.clone(),
                    error,
                    duration_s: round3(duration_s),
                    raw: 0,
                    fake: 0,
                    survivors: 0,
                    progressed,
                },
                serde_json::json!({
                    "files_scanned": 0,
                    "bytes_scanned": 0,
                    "skip_reason": "family_circuit_open",
                    "partial_reasons": ["family_circuit_open"],
                    "cleanup_state": "pending",
                    "cleanup_ms": 0,
                    "retry_count": retry_count,
                    "attempt": retry_count.saturating_add(1),
                    "scan_status": "skipped",
                    "unique": 0,
                    "phase": "scan",
                    "skipped": skipped,
                }),
            )
            .map_err(|source| ledger_error(events, source))?;
        }
    }
    cleanup
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .expect("cache cleanup is active while workers run")
        .schedule_repo(&repo, clone_options, events.clone());
    if config.params.target_success > 0
        && shared.run_done.load(Ordering::SeqCst) >= u64::from(config.params.target_success)
    {
        let mut guard = shared
            .aggregate
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(phase) = guard.phase.as_mut() {
            phase.stopped_on_target = true;
        }
        shared.stop.store(true, Ordering::SeqCst);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Scan phase
// ---------------------------------------------------------------------------

struct ScanPhaseResult {
    stats: ScanStats,
    candidates: Vec<Candidate>,
    repos: Vec<RepoReport>,
    completed: u64,
    done: u64,
    failed: u64,
    skipped: u64,
    owner_capped: u64,
    accepted: u64,
    partial_reasons: BTreeSet<String>,
    latencies: Vec<f64>,
    first_hit_at: Option<Instant>,
    stopped_on_target: bool,
    /// False when a history repository timed out or failed, so the summary
    /// cannot claim complete history coverage.
    history_complete: bool,
    cleanup: CleanupReport,
}

/// One repository's scan output, independent of the detector that produced it.
struct ScannedRepo {
    findings: Vec<Candidate>,
    stats: ScanStats,
    partial_reasons: Vec<String>,
    detector: String,
    error: Option<String>,
    retry_count: u32,
}

enum RepoScanOutcome {
    Scanned(Box<ScannedRepo>),
    Failed {
        error: String,
        retry_count: u32,
        kind: FeedbackFailureKind,
        stage: &'static str,
    },
    SkippedFamilyCircuit {
        query: String,
        retry_count: u32,
    },
}

type CleanupResult = Result<(), String>;

fn join_cleanup_job(
    handle: JoinHandle<CleanupResult>,
    timeout: Duration,
) -> Result<CleanupResult, String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(handle.join());
    });
    match receiver.recv_timeout(timeout) {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(_)) => Err("cleanup thread panicked".to_owned()),
        Err(_) => Err(format!(
            "cleanup join timed out after {}s",
            timeout.as_secs()
        )),
    }
}

#[derive(Debug, Clone)]
struct CleanupReport {
    status: String,
    error: String,
    residual_paths: Vec<String>,
    cache_removed: bool,
}

impl CleanupReport {
    fn pending() -> Self {
        Self {
            status: "pending".to_owned(),
            error: String::new(),
            residual_paths: Vec::new(),
            cache_removed: false,
        }
    }
}

struct CleanupJob {
    label: String,
    paths: Vec<PathBuf>,
    repo: Option<String>,
    events: Option<EventSink>,
    handle: JoinHandle<CleanupResult>,
}

/// Tracks asynchronous per-repository cache removals for one scan phase.
struct CacheCleanup {
    cache: GitCache,
    jobs: Vec<CleanupJob>,
    cleanup_failures: Vec<String>,
    closed: bool,
}

impl CacheCleanup {
    fn new(cache: GitCache) -> Self {
        Self {
            cache,
            jobs: Vec::new(),
            cleanup_failures: Vec::new(),
            closed: false,
        }
    }

    fn schedule_repo(&mut self, repo: &RepoInfo, options: &CloneOptions, events: EventSink) {
        self.schedule_repo_with(repo, options, events, |cache, url, options| {
            purge_repository_cache_entries(cache, url, options).map_err(|error| error.to_string())
        });
    }

    fn schedule_repo_with<F>(
        &mut self,
        repo: &RepoInfo,
        options: &CloneOptions,
        events: EventSink,
        purge: F,
    ) where
        F: FnOnce(&GitCache, &str, &CloneOptions) -> CleanupResult + Send + 'static,
    {
        let cache = self.cache.clone();
        let url = repo.resolved_clone_url();
        let options = options.clone();
        let label = format!("repo={}", repo.full_name);
        let thread_name = format!("akc-cache-cleanup-{}", self.jobs.len());
        let paths = vec![
            cache.path_for_options(CacheTier::Head, &url, &options),
            cache.path_for_options(CacheTier::History, &url, &options),
        ];
        let job_cache = cache.clone();
        let job_url = url.clone();
        let job_options = options.clone();
        let job_paths = paths.clone();
        let repo_name = repo.full_name.clone();
        let event_sink = events.clone();
        let spawned = self.spawn_named_with_paths(
            thread_name,
            label,
            paths.clone(),
            Some(repo_name.clone()),
            Some(events.clone()),
            move || {
                let started = Instant::now();
                let purge_result = purge(&job_cache, &job_url, &job_options);
                let residual = job_paths.iter().any(|path| path.exists());
                let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let event = if purge_result.is_ok() && !residual {
                    "repo_cleanup_done"
                } else {
                    "repo_cleanup_failed"
                };
                let mut payload = serde_json::json!({
                    "repo": &repo_name,
                    "cache_kind": "head+history",
                    "duration_ms": duration_ms,
                    "residual": residual,
                });
                if let Err(error) = &purge_result {
                    payload["error"] = Value::String(error.clone());
                } else if residual {
                    payload["error"] =
                        Value::String("cache path still exists after purge".to_owned());
                }
                if let Err(error) = emit_custom_event(&event_sink, event, payload) {
                    tracing::warn!(%error, repo = %repo_name, "cleanup event write failed");
                }
                match purge_result {
                    Ok(()) if !residual => Ok(()),
                    Ok(()) => Err("cache path still exists after purge".to_owned()),
                    Err(error) => Err(error),
                }
            },
        );
        if let Err(error) = spawned {
            let residual = paths.iter().any(|path| path.exists());
            let _ = emit_custom_event(
                &events,
                "repo_cleanup_failed",
                serde_json::json!({
                    "repo": &repo.full_name,
                    "cache_kind": "head+history",
                    "duration_ms": 0,
                    "residual": residual,
                    "error": error,
                }),
            );
        }
    }

    #[cfg(test)]
    fn spawn_named<F>(&mut self, thread_name: impl Into<String>, label: impl Into<String>, job: F)
    where
        F: FnOnce() -> CleanupResult + Send + 'static,
    {
        let _ = self.spawn_named_with_paths(thread_name, label, Vec::new(), None, None, job);
    }

    fn spawn_named_with_paths<F>(
        &mut self,
        thread_name: impl Into<String>,
        label: impl Into<String>,
        paths: Vec<PathBuf>,
        repo: Option<String>,
        events: Option<EventSink>,
        job: F,
    ) -> Result<(), String>
    where
        F: FnOnce() -> CleanupResult + Send + 'static,
    {
        let thread_name = thread_name.into();
        let label = label.into();
        match thread::Builder::new().name(thread_name.clone()).spawn(job) {
            Ok(handle) => {
                self.jobs.push(CleanupJob {
                    label,
                    paths,
                    repo,
                    events,
                    handle,
                });
                Ok(())
            }
            Err(source) => {
                let error = format!("spawn {thread_name}: {source}");
                self.record_cleanup_failure(label, error.clone());
                Err(error)
            }
        }
    }

    fn record_cleanup_failure(&mut self, label: impl Into<String>, error: impl Into<String>) {
        self.cleanup_failures
            .push(format!("{}: {}", label.into(), error.into()));
    }

    fn finish(mut self) -> Result<CleanupReport, PipelineError> {
        self.join_and_sweep_with(|cache| cache.purge_root())
    }

    fn join_and_sweep(&mut self) -> Result<CleanupReport, PipelineError> {
        self.join_and_sweep_with(|cache| cache.purge_root())
    }

    #[cfg(test)]
    fn finish_with_sweep<F>(mut self, sweep: F) -> Result<CleanupReport, PipelineError>
    where
        F: FnOnce(&GitCache) -> Result<(), GitError>,
    {
        self.join_and_sweep_with(sweep)
    }

    fn join_and_sweep_with<F>(&mut self, sweep: F) -> Result<CleanupReport, PipelineError>
    where
        F: FnOnce(&GitCache) -> Result<(), GitError>,
    {
        let mut failures = std::mem::take(&mut self.cleanup_failures);
        let mut residual_paths = Vec::new();
        for job in self.jobs.drain(..) {
            match join_cleanup_job(job.handle, CLEANUP_JOIN_TIMEOUT) {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failures.push(format!("{}: {error}", job.label));
                    residual_paths.extend(
                        job.paths
                            .iter()
                            .filter(|path| path.exists())
                            .map(|path| path.display().to_string()),
                    );
                }
                Err(error) => {
                    failures.push(format!("{}: {error}", job.label));
                    residual_paths.extend(
                        job.paths
                            .iter()
                            .filter(|path| path.exists())
                            .map(|path| path.display().to_string()),
                    );
                    if let (Some(repo), Some(events)) = (&job.repo, &job.events) {
                        let residual = job.paths.iter().any(|path| path.exists());
                        if let Err(error) = emit_custom_event(
                            events,
                            "repo_cleanup_failed",
                            serde_json::json!({
                                "repo": repo,
                                "cache_kind": "head+history",
                                "duration_ms": 0,
                                "residual": residual,
                                "error": error,
                            }),
                        ) {
                            tracing::warn!(%error, repo = %repo, "cleanup panic event write failed");
                        }
                    }
                }
            }
        }
        let final_sweep = sweep(&self.cache);
        self.closed = true;
        let cache_removed = !self.cache.root().exists();
        if cache_removed {
            residual_paths.clear();
        } else {
            residual_paths.push(self.cache.root().display().to_string());
        }
        residual_paths.sort();
        residual_paths.dedup();
        let cleanup_error = if cache_removed {
            String::new()
        } else {
            failures.join("; ")
        };
        let report = CleanupReport {
            status: if !cache_removed {
                "failed".to_owned()
            } else {
                "done".to_owned()
            },
            error: cleanup_error.clone(),
            residual_paths,
            cache_removed,
        };
        match final_sweep {
            Ok(()) => {
                for failure in failures {
                    tracing::warn!(
                        cleanup = %failure,
                        "per-repository git cache cleanup failed; the final root sweep removed the cache"
                    );
                }
                Ok(report)
            }
            Err(error) => {
                let mut message = cleanup_error;
                if !message.is_empty() {
                    message.push_str("; ");
                }
                message.push_str(&format!("final cache sweep: {error}"));
                if !report.residual_paths.is_empty() {
                    message.push_str("; residual_paths=");
                    message.push_str(&report.residual_paths.join(","));
                }
                Err(PipelineError::CacheCleanup(message))
            }
        }
    }
}

impl Drop for CacheCleanup {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let Err(error) = self.join_and_sweep() {
            tracing::error!(error = %error, "git cache cleanup failed");
        }
    }
}

fn purge_repository_cache_entries(
    cache: &GitCache,
    url: &str,
    options: &CloneOptions,
) -> Result<(), GitError> {
    let head = cache.purge_entry(CacheTier::Head, url, options);
    let history = cache.purge_entry(CacheTier::History, url, options);
    match (head, history) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(head_error), Err(history_error)) => {
            tracing::warn!(
                %head_error,
                %history_error,
                "both git cache tiers failed to purge"
            );
            Err(head_error)
        }
    }
}

/// Lexical containment check for paths that a cache-root purge would remove.
///
/// Symlinks and junctions are intentionally not resolved; deployment must keep
/// the state database on the same physical path tree as the process sees it.
fn path_is_within(path: &Path, root: &Path) -> bool {
    let path = normalized_absolute_path(path);
    let root = normalized_absolute_path(root);
    #[cfg(windows)]
    {
        let mut path_components = path.components();
        root.components().all(|root_component| {
            path_components.next().is_some_and(|path_component| {
                path_component
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&root_component.as_os_str().to_string_lossy())
            })
        })
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

fn normalized_absolute_path(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn ensure_state_db_outside_cache(config: &PipelineConfig) -> Result<(), PipelineError> {
    let Some(state_db) = &config.state_db else {
        return Ok(());
    };
    if path_is_within(state_db, &config.git_cache_dir) {
        return Err(PipelineError::Usage(format!(
            "state database {} must be outside the git cache root {}",
            state_db.display(),
            config.git_cache_dir.display()
        )));
    }
    Ok(())
}

fn history_detector(config: &PipelineConfig) -> String {
    if config.scan_mode == ScanMode::FullHistory {
        DETECTOR_KINGFISHER_HISTORY.to_owned()
    } else {
        DETECTOR_BUILTIN.to_owned()
    }
}

fn build_scanner(config: &PipelineConfig) -> Result<HeadScanner, PipelineError> {
    let rules = RuleSet::load_default()?;
    let mut scanner = HeadScanner::from_rules(config.head_config(), rules).with_pepper(None);
    if !config.canary_keys.is_empty() {
        scanner = scanner.with_canary_keys(config.canary_keys.iter().cloned());
    }
    Ok(scanner)
}

/// The optional Kingfisher HEAD pass for one repository.
struct KingfisherHeadPass {
    /// Whether Kingfisher actually ran (false means it was skipped).
    used: bool,
    candidates: Vec<Candidate>,
    raw_candidates: u64,
    partial_reasons: Vec<String>,
    detector: String,
}

impl KingfisherHeadPass {
    fn skipped() -> Self {
        Self {
            used: false,
            candidates: Vec::new(),
            raw_candidates: 0,
            partial_reasons: Vec::new(),
            detector: DETECTOR_BUILTIN.to_owned(),
        }
    }
}

fn scan_repo_with_retries(
    config: &PipelineConfig,
    scanner: &HeadScanner,
    cache: &GitCache,
    request: &HeadScanRequest,
    clone_options: &CloneOptions,
    head_pass: Option<&KingfisherHeadPass>,
    ledger: &EventSink,
) -> Result<RepoScanOutcome, PipelineError> {
    let retries = config.params.repo_retries;
    let mut attempt: u32 = 0;
    loop {
        match scanner.scan_repo(cache, request, clone_options) {
            Ok(result) => {
                let mut scanned = merge_head_pass(result, head_pass);
                scanned.retry_count = attempt;
                return Ok(RepoScanOutcome::Scanned(Box::new(scanned)));
            }
            Err(error) => {
                if attempt >= retries || !is_retryable(&error) {
                    let kind = scan_failure_kind(&error);
                    return Ok(RepoScanOutcome::Failed {
                        error: error.to_string(),
                        retry_count: attempt,
                        kind,
                        stage: "head",
                    });
                }
                attempt += 1;
                let wait_s = config.params.repo_retry_delay_s.max(0.0) * f64::from(attempt);
                let error_text = error.to_string();
                emit_event_with_fields(
                    ledger,
                    &Event::RepoRetry {
                        repo: request.repo.full_name.clone(),
                        attempt,
                        max_attempts: retries + 1,
                        error: error_text,
                        wait_s: round3(wait_s),
                    },
                    serde_json::json!({
                        "phase": "scan",
                        "scan_scope": config.scan_mode.as_str(),
                    }),
                )
                .map_err(|source| ledger_error(ledger, source))?;
                if wait_s > 0.0 {
                    std::thread::sleep(Duration::from_secs_f64(wait_s));
                }
            }
        }
    }
}

/// Merge the optional Kingfisher HEAD candidates into the built-in result.
///
/// 0.3.0 recorded Kingfisher's raw counters, appended its findings first and
/// then kept only built-in findings whose `(raw_key, path)` Kingfisher had not
/// already reported.
fn merge_head_pass(result: HeadScanResult, pass: Option<&KingfisherHeadPass>) -> ScannedRepo {
    let mut findings = result.findings;
    let mut stats = result.stats;
    let mut partial_reasons: Vec<String> = result
        .partial_reasons
        .iter()
        .map(ToString::to_string)
        .collect();
    let mut detector = DETECTOR_BUILTIN.to_owned();
    if let Some(pass) = pass {
        detector.clone_from(&pass.detector);
        if pass.used {
            let kingfisher_paths: HashSet<(String, String)> = pass
                .candidates
                .iter()
                .filter(|candidate| !candidate.is_dropped())
                .map(|candidate| (candidate.raw_key.clone(), candidate.path.clone()))
                .collect();
            let mut merged = pass.candidates.clone();
            merged.extend(findings.drain(..).filter(|candidate| {
                !kingfisher_paths.contains(&(candidate.raw_key.clone(), candidate.path.clone()))
            }));
            findings = merged;
            stats.kingfisher_raw_candidates = pass.raw_candidates;
            stats.kingfisher_survivors = u64::try_from(
                pass.candidates
                    .iter()
                    .filter(|candidate| !candidate.is_dropped())
                    .count(),
            )
            .unwrap_or(u64::MAX);
        }
        partial_reasons.extend(pass.partial_reasons.iter().cloned());
    }
    ScannedRepo {
        findings,
        stats,
        partial_reasons,
        detector,
        error: None,
        retry_count: 0,
    }
}

fn is_retryable(error: &ScanError) -> bool {
    match error {
        ScanError::Git(error) => is_retryable_git(error),
        _ => false,
    }
}

fn is_retryable_git(error: &GitError) -> bool {
    match error {
        GitError::Command { stderr, .. } => {
            is_transient_clone_error(stderr) && !is_transport_disconnect_error(stderr)
        }
        _ => false,
    }
}

fn git_failure_kind(error: &GitError) -> FeedbackFailureKind {
    match error {
        GitError::Timeout { .. } => FeedbackFailureKind::CloneTimeout,
        GitError::Command { stderr, .. } => {
            let text = stderr.to_ascii_lowercase();
            if [
                "tls",
                "gnutls",
                "early eof",
                "unexpected disconnect",
                "connection reset",
                "remote end hung up",
            ]
            .iter()
            .any(|needle| text.contains(needle))
            {
                FeedbackFailureKind::CloneTls
            } else if [
                "timed out",
                "could not resolve",
                "failed to connect",
                "connection refused",
            ]
            .iter()
            .any(|needle| text.contains(needle))
            {
                FeedbackFailureKind::CloneNetwork
            } else {
                FeedbackFailureKind::CloneOther
            }
        }
        GitError::EmptyUrl | GitError::InvalidOption { .. } => FeedbackFailureKind::CloneOther,
        _ => FeedbackFailureKind::CloneOther,
    }
}

fn scan_failure_kind(error: &ScanError) -> FeedbackFailureKind {
    match error {
        ScanError::Git(error) => git_failure_kind(error),
        ScanError::Api(_) => FeedbackFailureKind::CloneNetwork,
        ScanError::NotHeadTier { .. } => FeedbackFailureKind::CloneOther,
        ScanError::Rules(_) => FeedbackFailureKind::KingfisherError,
    }
}

fn failure_kind_name(kind: FeedbackFailureKind) -> &'static str {
    match kind {
        FeedbackFailureKind::CloneTimeout => "clone_timeout",
        FeedbackFailureKind::CloneTls => "clone_tls",
        FeedbackFailureKind::CloneNetwork => "clone_network",
        FeedbackFailureKind::CloneRef => "clone_ref",
        FeedbackFailureKind::CloneAuth => "clone_auth",
        FeedbackFailureKind::CloneOther => "clone_other",
        FeedbackFailureKind::KingfisherTimeout => "kingfisher_timeout",
        FeedbackFailureKind::KingfisherError => "kingfisher_error",
        FeedbackFailureKind::Partial => "partial",
        FeedbackFailureKind::Panic => "panic",
        FeedbackFailureKind::SkippedFamilyCircuit => "skipped_family_circuit",
    }
}

fn is_transport_disconnect_error(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "gnutls recv error",
        "rpc failed",
        "expected 'packfile'",
        "tls connection was non-properly terminated",
        "connection reset",
        "remote end hung up unexpectedly",
        "early eof",
        "unexpected disconnect",
        "transfer closed with outstanding read data remaining",
        "invalid index-pack output",
    ]
    .iter()
    .any(|needle| stderr.contains(needle))
}

fn is_transient_clone_error(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    [
        "gnutls recv error",
        "rpc failed",
        "expected 'packfile'",
        "tls connection was non-properly terminated",
        "connection reset",
        "connection timed out",
        "remote end hung up unexpectedly",
        "early eof",
        "unexpected disconnect",
        "transfer closed with outstanding read data remaining",
        "the requested url returned error: 5",
        "could not resolve host",
        "failed to connect to",
    ]
    .iter()
    .any(|needle| stderr.contains(needle))
}

// ---------------------------------------------------------------------------
// Full history (Kingfisher)
// ---------------------------------------------------------------------------

/// Scan one repository's complete history with a single Kingfisher invocation.
fn scan_history_repo(
    config: &PipelineConfig,
    repo: &RepoInfo,
    cache: &GitCache,
    clone_options: &CloneOptions,
    ledger: &EventSink,
) -> Result<RepoScanOutcome, PipelineError> {
    let mut retry_count = 0;
    let cached =
        match ensure_history_cache(config, repo, cache, clone_options, ledger, &mut retry_count) {
            Ok(cached) => cached,
            Err(error) => {
                return Ok(RepoScanOutcome::Failed {
                    error: format!("CLONE_FAILED: {}", error.message),
                    retry_count,
                    kind: error.kind,
                    stage: "history_clone",
                });
            }
        };
    let target = cached.path();
    let git = cache.git();

    let reference = config.branch().unwrap_or("HEAD");
    let head_sha = match run_git_text(git, target, &["rev-parse", reference]) {
        Ok(sha) if !sha.is_empty() => sha,
        Ok(_) => {
            return Ok(RepoScanOutcome::Failed {
                error: "history_ref_not_found".to_owned(),
                retry_count,
                kind: FeedbackFailureKind::CloneRef,
                stage: "history_ref",
            });
        }
        Err(error) => {
            tracing::warn!(repo = %repo.full_name, error = %error, "history ref lookup failed");
            return Ok(RepoScanOutcome::Failed {
                error: "history_ref_not_found".to_owned(),
                retry_count,
                kind: FeedbackFailureKind::CloneRef,
                stage: "history_ref",
            });
        }
    };

    let mut since_commit = None;
    let explicit_since = config.params.history_since_commit.trim();
    if !explicit_since.is_empty() {
        since_commit = Some(explicit_since.to_owned());
    } else if config.params.history_max_commits > 0 {
        match resolve_history_since_commit(
            git,
            target,
            &head_sha,
            config.params.history_max_commits,
            config.params.history_pages,
        ) {
            Ok(resolved) => since_commit = resolved,
            Err(error) => {
                return Ok(RepoScanOutcome::Failed {
                    error: format!("max-history-commits: {error}"),
                    retry_count,
                    kind: FeedbackFailureKind::CloneRef,
                    stage: "history_range",
                });
            }
        }
    }
    if let Some(since) = &since_commit {
        match is_ancestor(git, target, since, &head_sha) {
            Ok(true) => {}
            Ok(false) => {
                return Ok(RepoScanOutcome::Failed {
                    error: "history_since_commit_not_ancestor".to_owned(),
                    retry_count,
                    kind: FeedbackFailureKind::CloneRef,
                    stage: "history_range",
                });
            }
            Err(error) => {
                return Ok(RepoScanOutcome::Failed {
                    error: format!("history_since_commit_not_ancestor: {error}"),
                    retry_count,
                    kind: FeedbackFailureKind::CloneRef,
                    stage: "history_range",
                });
            }
        }
    }

    let history_config = config.history_config(
        repo,
        target,
        target,
        akc_history::GitHistory::Full,
        Some(head_sha),
        since_commit,
    );
    let result = akc_history::run(&history_config);
    Ok(RepoScanOutcome::Scanned(Box::new(scanned_history(
        config,
        result,
        retry_count,
    ))))
}

fn scanned_history(
    config: &PipelineConfig,
    result: HistoryResult,
    retry_count: u32,
) -> ScannedRepo {
    let coverage = result.coverage.unwrap_or(HistoryCoverage {
        blobs_scanned: 0,
        bytes_scanned: 0,
    });
    let mut stats = ScanStats {
        repos_scanned: 1,
        blobs_total: coverage.blobs_scanned,
        blobs_scanned: coverage.blobs_scanned,
        bytes_scanned: coverage.bytes_scanned,
        kingfisher_raw_candidates: u64::try_from(result.candidates.len()).unwrap_or(u64::MAX),
        canary_expected: u64::try_from(config.canary_keys.len()).unwrap_or(u64::MAX),
        ..ScanStats::default()
    };
    for candidate in &result.candidates {
        if stats.record(candidate, candidate.is_canary) {
            stats.kingfisher_survivors += 1;
        }
    }
    let error = result
        .errors
        .iter()
        .filter(|error| error.is_fatal())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    ScannedRepo {
        findings: result.candidates,
        stats,
        partial_reasons: if result.partial {
            vec!["kingfisher_timeout".to_owned()]
        } else {
            Vec::new()
        },
        detector: DETECTOR_KINGFISHER_HISTORY.to_owned(),
        error: (!error.is_empty()).then_some(error),
        retry_count,
    }
}

struct HistoryCacheFailure {
    kind: FeedbackFailureKind,
    message: String,
}

fn ensure_history_cache(
    config: &PipelineConfig,
    repo: &RepoInfo,
    cache: &GitCache,
    clone_options: &CloneOptions,
    ledger: &EventSink,
    retry_count: &mut u32,
) -> Result<akc_git::CachedRepo, HistoryCacheFailure> {
    let url = repo.resolved_clone_url();
    let retries = config.params.repo_retries;
    let mut attempt: u32 = 0;
    loop {
        match cache.ensure(CacheTier::History, &url, clone_options) {
            Ok(cached) => return Ok(cached),
            Err(error) if attempt < retries && is_retryable_git(&error) => {
                attempt += 1;
                *retry_count = attempt;
                let wait_s = config.params.repo_retry_delay_s.max(0.0) * f64::from(attempt);
                emit_event_with_fields(
                    ledger,
                    &Event::RepoRetry {
                        repo: repo.full_name.clone(),
                        attempt,
                        max_attempts: retries + 1,
                        error: error.to_string(),
                        wait_s: round3(wait_s),
                    },
                    serde_json::json!({
                        "phase": "scan",
                        "scan_scope": config.scan_mode.as_str(),
                    }),
                )
                .map_err(|source| HistoryCacheFailure {
                    kind: FeedbackFailureKind::CloneOther,
                    message: ledger_error(ledger, source).to_string(),
                })?;
                if wait_s > 0.0 {
                    std::thread::sleep(Duration::from_secs_f64(wait_s));
                }
            }
            Err(error) => {
                return Err(HistoryCacheFailure {
                    kind: git_failure_kind(&error),
                    message: error.to_string(),
                });
            }
        }
    }
}

fn run_git_text(git: &akc_git::Git, repo: &Path, args: &[&str]) -> Result<String, String> {
    git.run(Some(repo), args)
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .map_err(|error| error.to_string())
}

fn is_ancestor(
    git: &akc_git::Git,
    repo: &Path,
    ancestor: &str,
    descendant: &str,
) -> Result<bool, String> {
    match git.run(
        Some(repo),
        &["merge-base", "--is-ancestor", ancestor, descendant],
    ) {
        Ok(_) => Ok(true),
        Err(GitError::Command { .. }) => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

/// Resolve the `--history-max-commits` lower bound with local `git rev-list`.
///
/// Returns the `(max_commits + 1)`-th newest commit, which becomes the
/// exclusive `--since-commit` bound; `None` means the history is shorter than
/// the requested cap (scan everything). `--history-pages` caps how many commit
/// pages may be read, exactly like 0.3.0's `_resolve_history_since_commit`.
fn resolve_history_since_commit(
    git: &akc_git::Git,
    repo: &Path,
    head_sha: &str,
    max_commits: u32,
    max_pages: u32,
) -> Result<Option<String>, String> {
    if max_commits == 0 {
        return Ok(None);
    }
    let boundary_index = u64::from(max_commits) + 1;
    let required_pages = boundary_index.div_ceil(100);
    let allowed_pages = u64::from(max_pages.max(1));
    if required_pages > allowed_pages {
        return Err(format!(
            "{max_commits} commits require {required_pages} pages, \
             but --history-pages={allowed_pages}"
        ));
    }
    let max_count = format!("--max-count={boundary_index}");
    let commits = git
        .rev_list(repo, &["--first-parent", &max_count, head_sha])
        .map_err(|error| error.to_string())?;
    if (commits.len() as u64) < boundary_index {
        return Ok(None);
    }
    Ok(commits.get((boundary_index - 1) as usize).cloned())
}

/// Optional Kingfisher HEAD detector (design §5.2 / Task 2.8).
///
/// The pass is skipped when the binary is absent, the repository is over the
/// large-repository threshold with `--large-repo-mode builtin`, or the
/// checkout fails; the built-in scanner always runs afterwards.
fn kingfisher_head_pass(
    config: &PipelineConfig,
    repo: &RepoInfo,
    cache: &GitCache,
    clone_options: &CloneOptions,
) -> Option<KingfisherHeadPass> {
    if !config.kingfisher_available() {
        return None;
    }
    let cached = match cache.ensure(CacheTier::Head, &repo.resolved_clone_url(), clone_options) {
        Ok(cached) => cached,
        Err(error) => {
            tracing::warn!(repo = %repo.full_name, error = %error, "Kingfisher HEAD clone failed; using built-in only");
            return Some(KingfisherHeadPass::skipped());
        }
    };
    let files = match akc_history::count_head_files(cached.path()) {
        Ok(files) => files,
        Err(error) => {
            tracing::warn!(repo = %repo.full_name, error = %error, "Kingfisher HEAD file count failed; using built-in only");
            return Some(KingfisherHeadPass::skipped());
        }
    };
    let use_kingfisher = files <= config.params.large_repo_files
        || config.params.large_repo_mode == LargeRepoMode::Checkout;
    if !use_kingfisher {
        tracing::debug!(repo = %repo.full_name, files, "large repository; Kingfisher HEAD skipped");
        return Some(KingfisherHeadPass::skipped());
    }
    if let Err(error) = akc_history::checkout(cached.path(), "HEAD") {
        tracing::warn!(repo = %repo.full_name, error = %error, "Kingfisher HEAD checkout failed; using built-in only");
        return Some(KingfisherHeadPass::skipped());
    }
    let head_config = config.history_config(
        repo,
        cached.path(),
        cached.path(),
        akc_history::GitHistory::None,
        None,
        None,
    );
    let result = akc_history::run(&head_config);
    if let Some(error) = result.fatal_error() {
        tracing::warn!(repo = %repo.full_name, error = %error, "Kingfisher HEAD pass failed; keeping built-in findings");
    }
    Some(KingfisherHeadPass {
        used: true,
        raw_candidates: u64::try_from(result.candidates.len()).unwrap_or(u64::MAX),
        partial_reasons: if result.timed_out {
            vec!["kingfisher_timeout".to_owned()]
        } else {
            Vec::new()
        },
        candidates: result.candidates,
        detector: DETECTOR_KINGFISHER_HEAD.to_owned(),
    })
}

fn owner_exempt(source: &str) -> bool {
    matches!(
        source,
        "manual"
            | "resume"
            | "seed"
            | "keyword"
            | "recent"
            | "live_widget"
            | "live_repo_id"
            | "range"
    )
}

fn owner_allowed(
    repo: &RepoInfo,
    owner_counts: &mut BTreeMap<String, u64>,
    config: &PipelineConfig,
) -> bool {
    let cap = u64::from(config.params.max_repos_per_owner);
    if cap == 0 {
        return true;
    }
    let owner = repo
        .full_name
        .split_once('/')
        .map_or("", |(owner, _)| owner)
        .to_lowercase();
    if owner.is_empty() {
        return true;
    }
    let accepted = owner_counts.get(&owner).copied().unwrap_or(0);
    if accepted >= cap {
        return false;
    }
    *owner_counts.entry(owner).or_insert(0) += 1;
    true
}

fn default_branch(repo: &RepoInfo) -> String {
    repo.metadata_str("default_branch")
        .filter(|branch| !branch.is_empty())
        .unwrap_or("master")
        .to_owned()
}

// ---------------------------------------------------------------------------
// Summary
// ---------------------------------------------------------------------------

struct SummaryInputs<'a> {
    config: &'a PipelineConfig,
    mode: &'a str,
    status: RunStatus,
    partial: bool,
    partial_reasons: Vec<String>,
    completion_reason: String,
    discovery_error: String,
    started: Instant,
    accepted: u64,
    target_repos: u32,
    shortfall: u64,
    scan: &'a ScanPhaseResult,
    state_block: Option<StateBlock>,
    keyword_engine: Option<Value>,
    discovery: Value,
    artifacts: ArtifactPaths,
    events: u64,
}

fn build_summary(inputs: SummaryInputs<'_>) -> RunSummary {
    let scan = inputs.scan;
    let elapsed = inputs.started.elapsed().as_secs_f64();
    let first_hit_s = scan
        .first_hit_at
        .map(|at| at.saturating_duration_since(inputs.started).as_secs_f64());
    let survivors = scan.stats.survivors;
    let unique = scan.stats.unique_survivors;
    let canary = CanarySummary {
        expected: scan.stats.canary_expected,
        found: scan.stats.canary_found(),
        recall: scan.stats.canary_recall(),
        passed: scan.stats.canary_expected == 0
            || scan.stats.canary_found() == scan.stats.canary_expected,
    };
    let pipeline = PipelineBlock {
        duration_s: round3(elapsed),
        run_id: inputs.config.params.run_id.clone(),
        resumed: inputs.config.params.resume,
        repos_discovered: scan.accepted,
        repos_completed: scan.completed,
        repos_failed: scan.failed,
        repos_skipped: scan.skipped,
        owner_capped: scan.owner_capped,
        max_repos_per_owner: inputs.config.params.max_repos_per_owner,
        target_repos: inputs.target_repos,
        shortfall: inputs.shortfall,
        completion_reason: inputs.completion_reason.clone(),
        survivor_events: survivors,
        unique_survivors: unique,
        first_hit_s: first_hit_s.map(round3),
        discover_per_min: round2(inputs.accepted as f64 / elapsed.max(f64::EPSILON) * 60.0),
        scan_per_min: round2(scan.completed as f64 / elapsed.max(f64::EPSILON) * 60.0),
        latency_p50_s: percentile(&scan.latencies, 50).map(round3),
        latency_p95_s: percentile(&scan.latencies, 95).map(round3),
        workers: inputs.config.workers,
        events: inputs.events,
    };

    RunSummary {
        generated_at: format_rfc3339(Utc::now()),
        run_id: inputs.config.params.run_id.clone(),
        out_dir: inputs.config.out_dir.display().to_string(),
        scan_mode: inputs.config.scan_mode.as_str().to_owned(),
        head_mode: inputs.config.head_mode.as_str().to_owned(),
        discovery_mode: inputs.mode.to_owned(),
        status: inputs.status.as_str().to_owned(),
        partial: inputs.partial,
        partial_reasons: inputs.partial_reasons,
        completion_reason: inputs.completion_reason,
        discovery_error: inputs.discovery_error,
        duration_s: round3(elapsed),
        repos_discovered: scan.accepted,
        repos_scanned: scan.stats.repos_scanned,
        repos_done: scan.done,
        repos_failed: scan.failed,
        repos_skipped: scan.skipped,
        target_repos: inputs.target_repos,
        shortfall: inputs.shortfall,
        owner_capped: scan.owner_capped,
        raw: scan.stats.raw_candidates,
        fake: scan.stats.obvious_fake_dropped,
        survivors,
        unique,
        canary,
        counters: SummaryCounters::from_stats(&scan.stats),
        coverage: coverage_block(inputs.config, scan),
        pipeline,
        state: inputs.state_block,
        keyword_engine: inputs.keyword_engine,
        discovery: inputs.discovery,
        artifacts: inputs.artifacts,
    }
}

fn coverage_block(config: &PipelineConfig, scan: &ScanPhaseResult) -> CoverageBlock {
    if config.scan_mode == ScanMode::Head {
        return CoverageBlock::head_only(config.head_mode);
    }
    let bounds = config.history_bounds();
    let exhaustive = bounds.is_empty() && scan.history_complete;
    let history_coverage = if bounds.is_empty() {
        "complete Git history via Kingfisher".to_owned()
    } else {
        format!("Kingfisher Git history with bounds: {}", bounds.join(", "))
    };
    CoverageBlock {
        mode: "full_history".to_owned(),
        head_coverage: "disabled (full-history mode)".to_owned(),
        history_coverage,
        history_bounds: bounds,
        exhaustive_full_history: exhaustive,
        exhaustive_note: if exhaustive {
            "本次扫描完整 Git 历史。".to_owned()
        } else {
            "本次使用 full-history 模式，但历史范围受限或未完整结束。".to_owned()
        },
        detector: "Kingfisher Git history".to_owned(),
    }
}

fn non_empty_text(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn success_target(config: &PipelineConfig, manual: bool, requested: usize) -> u32 {
    if config.params.target_success > 0 {
        return config.params.target_success;
    }
    if manual {
        // An explicit scan has no discovery target: the budget is exactly the
        // requested list (already capped by the CLI).
        return u32::try_from(requested.min(config.params.max_repos as usize))
            .unwrap_or(config.params.max_repos);
    }
    config.params.max_repos
}

fn run_status(
    completed: u64,
    done: u64,
    failed: u64,
    partial: bool,
    discovery_failed: bool,
) -> RunStatus {
    if failed > 0 && done == 0 {
        return RunStatus::Failed;
    }
    if completed == 0 && discovery_failed {
        return RunStatus::Failed;
    }
    if partial {
        return RunStatus::Partial;
    }
    RunStatus::Completed
}

fn completion_reason(
    config: &PipelineConfig,
    phase: &DiscoveryPhase,
    scan: &ScanPhaseResult,
) -> String {
    if scan.stopped_on_target {
        return "target_reached".to_owned();
    }
    if !phase.manual && scan.accepted >= u64::from(config.params.max_repos) {
        return "max_repos_reached".to_owned();
    }
    phase.completion_reason.clone()
}

fn percentile(values: &[f64], percentile: u8) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut ordered = values.to_vec();
    ordered.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    let index = (f64::from(percentile) / 100.0 * (ordered.len() - 1) as f64).round() as usize;
    ordered.get(index.min(ordered.len() - 1)).copied()
}

fn round2(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.2}").parse::<f64>().unwrap_or(value)
}

fn clamp_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn ensure_supported_modes(config: &PipelineConfig) -> Result<(), PipelineError> {
    if config.scan_mode == ScanMode::FullHistory && config.head_mode == HeadMode::Api {
        return Err(PipelineError::Usage(
            "--head-mode api is only valid with --scan-mode head".to_owned(),
        ));
    }
    Ok(())
}

fn open_state(config: &PipelineConfig) -> Result<Option<Arc<StateStore>>, PipelineError> {
    match &config.state_db {
        Some(path) => Ok(Some(Arc::new(StateStore::open(path)?))),
        None => Ok(None),
    }
}

fn ledger_error(ledger: &EventSink, source: std::io::Error) -> PipelineError {
    PipelineError::Io {
        context: "write events.jsonl".to_owned(),
        path: ledger.path(),
        source,
    }
}

fn emit_event_with_fields(events: &EventSink, event: &Event, fields: Value) -> std::io::Result<()> {
    let mut value: Value = serde_json::from_str(&event.to_json_line())
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    if let (Some(object), Some(extra)) = (value.as_object_mut(), fields.as_object()) {
        object.extend(extra.clone());
    }
    events.emit_value(&value)
}

fn emit_custom_event(events: &EventSink, name: &str, payload: Value) -> std::io::Result<()> {
    let mut object = payload.as_object().cloned().unwrap_or_default();
    object.insert("event".to_owned(), Value::String(name.to_owned()));
    object.insert("ts".to_owned(), Value::String(format_rfc3339(Utc::now())));
    events.emit_value(&Value::Object(object))
}

fn insert_repo_identity(fields: &mut Map<String, Value>, repo: &RepoInfo) {
    if let Some(repo_id) = repo.repo_id {
        fields.insert("repo_id".to_owned(), Value::from(repo_id));
    }
    if !repo.html_url.trim().is_empty() {
        fields.insert("web_url".to_owned(), Value::String(repo.html_url.clone()));
    }
}

fn pipeline_cleanup_fields(cleanup: &CleanupReport) -> Value {
    serde_json::json!({
        "cleanup_status": &cleanup.status,
        "cleanup_error": &cleanup.error,
        "residual_paths": &cleanup.residual_paths,
        "cache_removed": cleanup.cache_removed,
    })
}

// ---------------------------------------------------------------------------
// Manual repository normalization
// ---------------------------------------------------------------------------

/// Normalize one `--repo` / `--repos-file` entry.
///
/// Accepted forms are an existing local Git directory or bare repository, an
/// HTTP(S)/SSH clone URL, and the Gitee `owner/repo` shorthand. Local
/// directories become `local/<directory>` with a `file://` clone URL so git
/// still produces a shallow HEAD cache (it ignores `--depth` for plain paths).
pub fn normalize_manual_repo(value: &str) -> Result<RepoInfo, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err("empty repository reference".to_owned());
    }
    if looks_like_local_path(trimmed) {
        return local_repo_info(Path::new(trimmed));
    }
    parse_remote_reference(trimmed)
}

/// Fill `pushed_at`/`updated_at` for manually supplied Gitee repositories.
///
/// Discovery already carries these fields, but `scan --repo owner/name`
/// constructs a bare [`RepoInfo`]. The rescan gate needs a stable Gitee update
/// identity, otherwise an unchanged manual repository could never be
/// distinguished from an updated one. A failed detail lookup is non-fatal:
/// an empty identity fails closed and prevents an unconditional repeat.
fn hydrate_manual_gitee_versions(repos: &mut [RepoInfo]) {
    let needs_lookup: Vec<usize> = repos
        .iter()
        .enumerate()
        .filter(|(_, repo)| {
            repo.pushed_at.trim().is_empty()
                && repo.updated_at.trim().is_empty()
                && repo.clone_url.contains("gitee.com/")
        })
        .map(|(index, _)| index)
        .collect();
    if needs_lookup.is_empty() {
        return;
    }
    let mut config = GiteeConfig::default();
    if let Some(token) = crate::commands::resolve_gitee_token() {
        config = config.with_token(token);
    }
    let client = match GiteeClient::new(config) {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "manual Gitee metadata client unavailable");
            return;
        }
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::warn!(%error, "manual Gitee metadata runtime unavailable");
            return;
        }
    };
    for index in needs_lookup {
        match runtime.block_on(client.repo_detail(&repos[index].full_name)) {
            Ok(meta) => {
                let detail = meta.to_repo_info(&repos[index].source);
                let branch = detail.metadata_str("default_branch").map(ToOwned::to_owned);
                repos[index].pushed_at = detail.pushed_at;
                repos[index].updated_at = detail.updated_at;
                if repos[index].created_at.is_empty() {
                    repos[index].created_at = detail.created_at;
                }
                if let Some(branch) = branch {
                    repos[index]
                        .metadata
                        .insert("default_branch".to_owned(), Value::String(branch));
                }
            }
            Err(error) => {
                tracing::warn!(
                    repo = %repos[index].full_name,
                    %error,
                    "manual Gitee update identity lookup failed"
                );
            }
        }
    }
}

fn looks_like_local_path(value: &str) -> bool {
    if Path::new(value).exists() {
        return true;
    }
    if value.contains('\\') {
        return true;
    }
    if value.starts_with('/') || value.starts_with("./") || value.starts_with(".\\") {
        return true;
    }
    let bytes = value.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn local_repo_info(path: &Path) -> Result<RepoInfo, String> {
    if !path.exists() {
        return Err(format!("local path does not exist: {}", path.display()));
    }
    let is_git = path.join(".git").is_dir() || path.join("HEAD").is_file();
    if !is_git {
        return Err(format!("not a git repository: {}", path.display()));
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let name = absolute
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("repo");
    let mut repo = RepoInfo::new(format!("local/{}", sanitize_name(name)));
    repo.clone_url = file_url(&absolute);
    repo.source = "manual".to_owned();
    repo.metadata.insert(
        "local_path".to_owned(),
        Value::String(absolute.display().to_string()),
    );
    Ok(repo)
}

fn parse_remote_reference(value: &str) -> Result<RepoInfo, String> {
    let (path_part, clone_url) = if let Some(rest) = value.strip_prefix("git@") {
        let (host, path) = rest
            .split_once(':')
            .ok_or_else(|| format!("expected git@host:owner/repo, got `{value}`"))?;
        (path.to_owned(), format!("https://{host}/{path}"))
    } else if let Some((_, rest)) = value.split_once("://") {
        let path = rest.split_once('/').map_or("", |(_, path)| path);
        (path.to_owned(), value.to_owned())
    } else {
        (value.to_owned(), String::new())
    };

    let cleaned = path_part.trim().trim_matches('/');
    let cleaned = cleaned.strip_suffix(".git").unwrap_or(cleaned);
    let segments: Vec<&str> = cleaned.split('/').filter(|part| !part.is_empty()).collect();
    if segments.len() < 2 {
        return Err(format!(
            "expected a repository URL, owner/repo name or local path, got `{value}`"
        ));
    }
    let owner = segments[segments.len() - 2];
    let name = segments[segments.len() - 1];
    let mut repo = RepoInfo::new(format!("{owner}/{name}"));
    if !clone_url.is_empty() {
        repo.clone_url = ensure_git_suffix(&clone_url);
    }
    repo.source = "manual".to_owned();
    Ok(repo)
}

fn ensure_git_suffix(url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url.ends_with(".git") {
        url.to_owned()
    } else {
        format!("{url}.git")
    }
}

fn sanitize_name(name: &str) -> String {
    let mut sanitized = String::with_capacity(name.len());
    for character in name.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            sanitized.push(character);
        } else {
            sanitized.push('-');
        }
    }
    let sanitized = sanitized.trim_matches('-');
    if sanitized.is_empty() {
        "repo".to_owned()
    } else {
        sanitized.chars().take(64).collect()
    }
}

fn file_url(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;
    use std::process::Command;

    use akc_core::RunParams;

    struct FixtureRepo {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl FixtureRepo {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("repo");
            fs::create_dir(&path).expect("create fixture repository");
            run_git(&path, &["init", "-q", "-b", "main"]);
            run_git(&path, &["config", "user.name", "akc-pipeline-test"]);
            run_git(
                &path,
                &["config", "user.email", "akc-pipeline-test@example.invalid"],
            );
            run_git(&path, &["config", "commit.gpgsign", "false"]);
            Self { _dir: dir, path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn write(&self, relative: &str, contents: impl AsRef<[u8]>) {
            let target = self.path.join(relative);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).expect("create fixture directory");
            }
            fs::write(target, contents).expect("write fixture file");
        }

        fn commit(&self, message: &str) {
            run_git(&self.path, &["add", "-A"]);
            run_git(
                &self.path,
                &[
                    "commit",
                    "-q",
                    "--no-verify",
                    "--allow-empty",
                    "-m",
                    message,
                ],
            );
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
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
    }

    fn manual_config(out: &Path, mutate: impl FnOnce(&mut RunParams)) -> PipelineConfig {
        let mut params = RunParams {
            out_dir: out.display().to_string(),
            max_repos: 10,
            repo_retries: 0,
            repo_retry_delay_s: 0.0,
            ..RunParams::default()
        };
        mutate(&mut params);
        PipelineConfig::from_run_params(params).expect("pipeline config")
    }

    fn manual_args(repo: &FixtureRepo) -> Vec<String> {
        vec![repo.path().display().to_string()]
    }

    fn synthetic_project_key() -> String {
        format!("{}{}", concat!("s", "k-proj-"), "a1B2c3D4e5F6g7H8i9J0k1L2")
    }

    fn assert_work_cache_is_empty(root: &Path) {
        if !root.exists() {
            return;
        }
        let mut pending = vec![root.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).expect("read work cache") {
                let entry = entry.expect("read work cache entry");
                let file_type = entry.file_type().expect("work cache entry type");
                assert!(
                    !file_type.is_file(),
                    "work cache still contains {}",
                    entry.path().display()
                );
                if file_type.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
    }

    fn workspace_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("crate lives in <root>/crates/akc-cli")
            .to_path_buf()
    }

    #[cfg(windows)]
    fn kingfisher_stub(dir: &Path) -> PathBuf {
        let fixture_dir = workspace_root().join("fixtures").join("kingfisher");
        let path = dir.join("kingfisher.cmd");
        let target = fixture_dir.join("kingfisher-stub.cmd");
        fs::write(
            &path,
            format!(
                "@echo off\r\ncall \"{}\" %*\r\nexit /b %ERRORLEVEL%\r\n",
                target.display()
            ),
        )
        .expect("write kingfisher stub wrapper");
        path
    }

    #[cfg(unix)]
    fn kingfisher_stub(dir: &Path) -> PathBuf {
        let fixture_dir = workspace_root().join("fixtures").join("kingfisher");
        let path = dir.join("kingfisher");
        let target = fixture_dir.join("kingfisher-stub.sh");
        fs::write(
            &path,
            format!("#!/bin/sh\nexec sh \"{}\" \"$@\"\n", target.display()),
        )
        .expect("write kingfisher stub wrapper");
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&path).expect("stub metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).expect("make stub executable");
        path
    }

    fn config() -> PipelineConfig {
        PipelineConfig::from_run_params(RunParams {
            out_dir: "run".to_owned(),
            max_repos: 5,
            ..RunParams::default()
        })
        .expect("valid config")
    }

    #[test]
    fn config_rejects_invalid_runs() {
        assert!(matches!(
            PipelineConfig::from_run_params(RunParams {
                max_repos: 0,
                ..RunParams::default()
            }),
            Err(PipelineError::Usage(_))
        ));
        assert!(matches!(
            PipelineConfig::from_run_params(RunParams {
                allow_fork: true,
                only_fork: true,
                ..RunParams::default()
            }),
            Err(PipelineError::Usage(_))
        ));
        assert!(matches!(
            PipelineConfig::from_run_params(RunParams {
                target_success: 3,
                ..RunParams::default()
            }),
            Err(PipelineError::Usage(_))
        ));
        assert!(matches!(
            PipelineConfig::from_run_params(RunParams {
                replacement_buffer: 2,
                ..RunParams::default()
            }),
            Err(PipelineError::Usage(_))
        ));
        assert!(matches!(
            PipelineConfig::from_run_params(RunParams {
                out_dir: "run".to_owned(),
                state_db: "state.db".to_owned(),
                max_repos: 21,
                target_success: 20,
                replacement_buffer: 2,
                ..RunParams::default()
            }),
            Err(PipelineError::Usage(_))
        ));
        assert!(
            PipelineConfig::from_run_params(RunParams {
                out_dir: "run".to_owned(),
                state_db: "state.db".to_owned(),
                max_repos: 22,
                target_success: 20,
                replacement_buffer: 2,
                ..RunParams::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn config_derives_the_cache_and_worker_defaults() {
        let config = config();
        assert_eq!(config.git_cache_dir, Path::new("run").join("work"));
        assert_eq!(config.workers, RunParams::default().head_workers);
        assert_eq!(config.out_dir, Path::new("run"));
        assert!(config.state_db.is_none());
        assert!(config.run_deadline.is_some());
    }

    #[test]
    fn an_expired_run_deadline_is_observable() {
        let mut config = config();
        config.run_deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(config.deadline_reached());
    }

    #[test]
    fn shared_keyword_state_is_loaded_before_the_run_snapshot() {
        let directory = tempfile::tempdir().expect("temp dir");
        let shared = directory.path().join("keyword-head-engine.json");
        let snapshot = directory.path().join("run").join("keyword-engine.json");
        let config = KeywordEngineConfig::default();
        let mut engine = KeywordEngine::new(config.clone());
        engine.record_run("openai", 2);
        engine.save_to(&shared).expect("save shared state");
        engine.set_terminal("run-local-snapshot");
        engine.save_to(&snapshot).expect("save run snapshot");

        let loaded = load_keyword_engine(config, Some(&shared), &snapshot, false);
        assert_eq!(loaded.stat("openai").expect("shared query stat").hits, 2);
        assert_eq!(
            loaded.terminal_reason(),
            "",
            "the shared file must win over the newer run-local snapshot"
        );
    }

    #[test]
    fn corrupt_shared_keyword_state_is_quarantined_and_falls_back_to_the_snapshot() {
        let directory = tempfile::tempdir().expect("temp dir");
        let shared = directory.path().join("keyword-head-engine.json");
        let snapshot = directory.path().join("run").join("keyword-engine.json");
        std::fs::write(&shared, b"{not-json").expect("corrupt shared state");
        let config = KeywordEngineConfig::default();
        let mut engine = KeywordEngine::new(config.clone());
        engine.record_run("openai", 1);
        engine.save_to(&snapshot).expect("save run snapshot");

        let loaded = load_keyword_engine(config, Some(&shared), &snapshot, false);
        assert_eq!(loaded.stat("openai").expect("snapshot stat").hits, 1);
        assert!(
            std::fs::read_dir(directory.path())
                .expect("state dir")
                .filter_map(Result::ok)
                .any(|entry| entry.file_name().to_string_lossy().contains(".corrupt-")),
            "the unreadable shared file must be preserved for diagnosis"
        );
    }

    #[test]
    fn api_head_mode_is_accepted_for_head_scans() {
        let config = PipelineConfig::from_run_params(RunParams {
            out_dir: "run".to_owned(),
            head_mode: HeadMode::Api,
            ..RunParams::default()
        })
        .expect("API HEAD config");
        assert!(ensure_supported_modes(&config).is_ok());

        let invalid = PipelineConfig::from_run_params(RunParams {
            out_dir: "run".to_owned(),
            scan_mode: ScanMode::FullHistory,
            head_mode: HeadMode::Api,
            ..RunParams::default()
        })
        .expect("config");
        assert!(matches!(
            ensure_supported_modes(&invalid),
            Err(PipelineError::Usage(message)) if message.contains("scan-mode head")
        ));
    }

    #[test]
    fn normalizes_owner_repo_and_urls() {
        let repo = normalize_manual_repo("oschina/git-osc").expect("owner/repo");
        assert_eq!(repo.full_name, "oschina/git-osc");
        assert_eq!(repo.clone_url, "https://gitee.com/oschina/git-osc.git");
        assert_eq!(repo.source, "manual");

        let repo = normalize_manual_repo("https://gitee.com/foo/bar.git").expect("https URL");
        assert_eq!(repo.full_name, "foo/bar");
        assert_eq!(repo.clone_url, "https://gitee.com/foo/bar.git");

        let repo = normalize_manual_repo("git@gitee.com:foo/bar.git").expect("ssh URL");
        assert_eq!(repo.full_name, "foo/bar");
        assert_eq!(repo.clone_url, "https://gitee.com/foo/bar.git");

        assert!(normalize_manual_repo("not-a-repo").is_err());
        assert!(normalize_manual_repo("").is_err());
    }

    #[test]
    fn normalizes_a_local_repository_to_a_file_url() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .expect("git init");
        let repo = normalize_manual_repo(&dir.path().display().to_string()).expect("local repo");
        assert!(repo.full_name.starts_with("local/"));
        assert!(repo.clone_url.starts_with("file:///"));
        assert_eq!(repo.source, "manual");
    }

    #[test]
    fn success_target_follows_the_manual_and_discovery_cases() {
        let mut config = config();
        assert_eq!(success_target(&config, false, 3), 5);
        assert_eq!(success_target(&config, true, 3), 3);
        config.params.target_success = 2;
        assert_eq!(success_target(&config, true, 3), 2);
    }

    #[test]
    fn first_discovered_repo_is_queued_immediately_and_duplicates_are_not_requeued() {
        let dir = tempfile::tempdir().expect("temp dir");
        let config = PipelineConfig::from_run_params(RunParams {
            out_dir: dir.path().display().to_string(),
            max_repos: 2,
            ..RunParams::default()
        })
        .expect("config");
        let events = EventSink::create(dir.path()).expect("ledger");
        let (sender, receiver) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let mut admission = Admission::new(
            config,
            None,
            events,
            sender,
            stop,
            Arc::new(AtomicU64::new(0)),
            FamilyGate::new(),
        );
        let mut repo = RepoInfo::new("acme/one");
        repo.source = "keyword".to_owned();

        assert_eq!(
            admission.enqueue(repo.clone()).expect("enqueue"),
            AdmissionDecision::Enqueued
        );
        assert_eq!(
            receiver
                .try_recv()
                .expect("the first repo is available to a scan worker immediately")
                .full_name,
            "acme/one"
        );
        assert_eq!(
            admission.enqueue(repo).expect("duplicate"),
            AdmissionDecision::Skipped
        );
    }

    #[test]
    fn admission_stops_when_success_target_is_reached_within_replacement_budget() {
        let directory = tempfile::tempdir().expect("temp dir");
        let config = PipelineConfig::from_run_params(RunParams {
            out_dir: directory.path().join("run").display().to_string(),
            state_db: directory.path().join("state.db").display().to_string(),
            max_repos: 22,
            target_success: 20,
            replacement_buffer: 2,
            ..RunParams::default()
        })
        .expect("config");
        let events = EventSink::create(&directory.path().join("events")).expect("ledger");
        let (sender, _receiver) = mpsc::sync_channel(1);
        let run_done = Arc::new(AtomicU64::new(20));
        let mut admission = Admission::new(
            config,
            None,
            events,
            sender,
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&run_done),
            FamilyGate::new(),
        );

        assert_eq!(
            admission
                .enqueue(RepoInfo::new("acme/replacement-not-needed"))
                .expect("target stop"),
            AdmissionDecision::Stop
        );
        assert!(admission.target_hit);
        assert_eq!(admission.accepted, 0);
    }

    #[test]
    fn percentile_matches_the_030_rounding() {
        assert_eq!(percentile(&[], 50), None);
        let values = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(percentile(&values, 50), Some(3.0));
        assert_eq!(percentile(&values, 95), Some(4.0));
    }

    #[test]
    fn file_urls_use_the_file_scheme() {
        assert_eq!(file_url(Path::new("C:\\tmp\\repo")), "file:///C:/tmp/repo");
        assert_eq!(file_url(Path::new("/tmp/repo")), "file:///tmp/repo");
    }

    #[test]
    fn successful_scan_leaves_no_repository_cache_entries() {
        let repo = FixtureRepo::new();
        repo.write("README.md", "clean fixture\n");
        repo.commit("initial");
        let temp = tempfile::tempdir().expect("temp dir");
        let out = temp.path().join("run");
        let state = temp.path().join("state.db");
        let config = manual_config(&out, |params| {
            params.state_db = state.display().to_string();
            params.max_repos = 1;
        });
        let cache_root = config.git_cache_dir.clone();

        let outcome = run_manual_pipeline(config, manual_args(&repo)).expect("pipeline run");

        assert_eq!(outcome.stats.repos_scanned, 1);
        assert_work_cache_is_empty(&cache_root);
        for artifact in [
            "events.jsonl",
            "candidates.csv",
            "report.json",
            "report.md",
            "summary.json",
        ] {
            assert!(out.join(artifact).is_file(), "missing artifact {artifact}");
        }
        assert!(state.is_file(), "the state database must survive cleanup");
    }

    #[test]
    fn stale_cache_contents_are_removed_before_the_repository_scan() {
        let repo = FixtureRepo::new();
        repo.write("README.md", "before the key\n");
        repo.commit("before");
        let temp = tempfile::tempdir().expect("temp dir");
        let out = temp.path().join("run");
        let config = manual_config(&out, |params| params.max_repos = 1);
        let url = file_url(repo.path());
        let options = config.clone_options();
        let cache = GitCache::new(config.git_cache_dir.clone());
        let stale_path = cache
            .ensure(CacheTier::Head, &url, &options)
            .expect("seed stale head cache")
            .path()
            .to_path_buf();
        assert!(stale_path.is_dir());

        repo.write(
            "config.env",
            format!("OPENAI_API_KEY={}\n", synthetic_project_key()),
        );
        repo.commit("add key");

        let outcome = run_manual_pipeline(config, manual_args(&repo)).expect("pipeline run");

        assert!(
            outcome.stats.raw_candidates >= 1,
            "the stale shallow clone was reused instead of being removed before scanning"
        );
        assert!(!stale_path.exists());
        assert_work_cache_is_empty(&out.join("work"));
    }

    #[test]
    fn full_history_scan_removes_both_cache_tiers() {
        let repo = FixtureRepo::new();
        repo.write("README.md", "clean fixture\n");
        repo.commit("initial");
        let temp = tempfile::tempdir().expect("temp dir");
        let out = temp.path().join("run");
        let stub = kingfisher_stub(temp.path());
        let config = manual_config(&out, |params| {
            params.scan_mode = ScanMode::FullHistory;
            params.max_repos = 1;
            params.kingfisher_bin = stub.display().to_string();
            params.kingfisher_timeout_s = 10;
        });
        let url = file_url(repo.path());
        let options = config.clone_options();
        let cache = GitCache::new(config.git_cache_dir.clone());
        let head = cache
            .ensure(CacheTier::Head, &url, &options)
            .expect("seed head cache");
        let history = cache
            .ensure(CacheTier::History, &url, &options)
            .expect("seed history cache");
        assert!(head.path().is_dir());
        assert!(history.path().is_dir());

        let outcome = run_manual_pipeline(config, manual_args(&repo)).expect("pipeline run");

        assert_eq!(outcome.stats.repos_scanned, 1);
        assert!(!head.path().exists(), "head cache must be purged");
        assert!(!history.path().exists(), "history cache must be purged");
        assert_work_cache_is_empty(&out.join("work"));
    }

    #[test]
    fn repository_cleanup_purges_both_cache_tiers() {
        let repo = FixtureRepo::new();
        repo.write("README.md", "clean fixture\n");
        repo.commit("initial");
        let temp = tempfile::tempdir().expect("temp dir");
        let cache = GitCache::new(temp.path().join("cache"));
        let url = file_url(repo.path());
        let options = CloneOptions::default();
        let head = cache
            .ensure(CacheTier::Head, &url, &options)
            .expect("seed head cache");
        let history = cache
            .ensure(CacheTier::History, &url, &options)
            .expect("seed history cache");

        purge_repository_cache_entries(&cache, &url, &options).expect("purge repository caches");

        assert!(!head.path().exists());
        assert!(!history.path().exists());
    }

    #[test]
    fn repo_cleanup_failure_is_reported_with_residual_and_error() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cache_root = temp.path().join("cache");
        let cache = GitCache::new(&cache_root);
        let events = EventSink::create(&temp.path().join("events")).expect("event sink");
        let mut repo = RepoInfo::new("acme/cleanup-fail");
        repo.clone_url = "https://gitee.com/acme/cleanup-fail.git".to_owned();
        repo.source = "auto".to_owned();
        let options = CloneOptions::default();
        let head = cache.path_for_options(CacheTier::Head, &repo.resolved_clone_url(), &options);
        let history =
            cache.path_for_options(CacheTier::History, &repo.resolved_clone_url(), &options);
        fs::create_dir_all(&head).expect("head cache path");
        fs::create_dir_all(&history).expect("history cache path");

        let mut cleanup = CacheCleanup::new(cache);
        cleanup.schedule_repo_with(&repo, &options, events.clone(), |_, _, _| {
            Err("simulated purge failure".to_owned())
        });
        let report = cleanup.finish().expect("final root sweep");
        assert!(report.cache_removed);
        assert_eq!(
            report.status, "done",
            "successful root sweep makes cleanup authoritative"
        );
        assert!(report.error.is_empty());
        assert!(report.residual_paths.is_empty());
        let pipeline_fields = pipeline_cleanup_fields(&report);
        assert_eq!(pipeline_fields["cleanup_status"], "done");
        assert_eq!(pipeline_fields["cleanup_error"], "");
        assert_eq!(
            pipeline_fields["residual_paths"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(pipeline_fields["cache_removed"], true);

        let text = fs::read_to_string(events.path()).expect("read cleanup events");
        let event = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("event json"))
            .find(|event| event["event"] == "repo_cleanup_failed")
            .expect("repo_cleanup_failed event");
        assert_eq!(event["repo"], "acme/cleanup-fail");
        assert_eq!(event["residual"], true);
        assert!(
            event["error"]
                .as_str()
                .is_some_and(|error| error.contains("simulated purge failure")),
            "cleanup failure must retain its error: {event}"
        );
    }

    #[test]
    fn final_root_sweep_failure_is_fatal_and_preserves_residual() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cache_root = temp.path().join("cache");
        let stale = cache_root.join("head").join("stale-entry");
        fs::create_dir_all(&stale).expect("create stale cache entry");
        fs::write(stale.join("marker"), "stale").expect("write stale marker");
        let mut cleanup = CacheCleanup::new(GitCache::new(cache_root.clone()));
        cleanup.spawn_named("cleanup-ok", "repo=acme/sweep-fail", || Ok(()));

        let error = cleanup
            .finish_with_sweep(|_| Err(GitError::EmptyUrl))
            .expect_err("a failed final root sweep must be fatal");
        match error {
            PipelineError::CacheCleanup(message) => {
                assert!(
                    message.contains("final cache sweep"),
                    "final sweep error must be retained: {message}"
                );
                assert!(
                    message.contains("residual_paths=")
                        && message.contains(&cache_root.display().to_string()),
                    "final sweep error must retain residual paths: {message}"
                );
            }
            other => panic!("unexpected cleanup error: {other}"),
        }
        assert!(
            cache_root.exists(),
            "failed root sweep must not be reported as removed"
        );
    }

    #[test]
    fn cleanup_panic_is_reported_as_failure_not_success() {
        let temp = tempfile::tempdir().expect("temp dir");
        let events = EventSink::create(&temp.path().join("events")).expect("event sink");
        let mut cleanup = CacheCleanup::new(GitCache::new(temp.path().join("cache")));
        cleanup
            .spawn_named_with_paths(
                "cleanup-panic",
                "repo=acme/panic",
                Vec::new(),
                Some("acme/panic".to_owned()),
                Some(events.clone()),
                || panic!("simulated cleanup panic"),
            )
            .expect("spawn cleanup panic");
        cleanup.finish().expect("final root sweep");

        let text = fs::read_to_string(events.path()).expect("read cleanup events");
        let event = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("event json"))
            .find(|event| event["event"] == "repo_cleanup_failed")
            .expect("repo_cleanup_failed for panic");
        assert_eq!(event["repo"], "acme/panic");
        assert_eq!(
            event["error"], "cleanup thread panicked",
            "panic must not be reported as cleanup success: {event}"
        );
    }

    #[test]
    fn cleanup_jobs_run_after_scheduling_returns() {
        use std::sync::mpsc;
        use std::time::Duration;

        let temp = tempfile::tempdir().expect("temp dir");
        let cache_root = temp.path().join("cache");
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let (scheduled_tx, scheduled_rx) = mpsc::channel();
        let runner = std::thread::spawn(move || {
            let mut cleanup = CacheCleanup::new(GitCache::new(cache_root));
            cleanup.spawn_named("cleanup-probe", "cleanup probe", move || {
                started_tx.send(()).expect("report cleanup start");
                let _ = release_rx.recv();
                Ok(())
            });
            scheduled_tx
                .send(())
                .expect("report that scheduling returned");
            cleanup.finish().expect("finish cleanup job");
        });

        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cleanup job did not start");
        scheduled_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("cleanup scheduling waited for the cleanup job");
        release_tx.send(()).expect("release cleanup job");
        runner.join().expect("cleanup runner");
    }

    #[test]
    fn successful_root_sweep_makes_cleanup_finish_authoritative() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cache_root = temp.path().join("cache");
        let stale = cache_root.join("head").join("stale-entry");
        fs::create_dir_all(&stale).expect("create stale cache entry");
        fs::write(stale.join("marker"), "stale").expect("write stale marker");
        let mut cleanup = CacheCleanup::new(GitCache::new(&cache_root));
        cleanup.spawn_named("cleanup-failure", "failing repo", || {
            Err("simulated per-repository purge failure".to_owned())
        });

        cleanup
            .finish()
            .expect("a successful final root sweep must make cleanup authoritative");

        assert!(!cache_root.exists(), "the final sweep must remove the root");
    }

    #[test]
    fn path_containment_normalizes_relative_and_parent_components() {
        let temp = tempfile::tempdir().expect("temp dir");
        let root = temp.path().join("run").join("work");

        assert!(path_is_within(&root.join("head").join("repo"), &root));
        assert!(path_is_within(
            &root.join("head").join("..").join("state.db"),
            &root
        ));
        assert!(!path_is_within(&root.join("..").join("state.db"), &root));
        assert!(!path_is_within(&root.join("..").join("work-other"), &root));
    }

    #[test]
    fn state_db_inside_the_cache_is_rejected_before_purge() {
        let repo = FixtureRepo::new();
        repo.write("README.md", "clean fixture\n");
        repo.commit("initial");
        let temp = tempfile::tempdir().expect("temp dir");
        let out = temp.path().join("run");
        let config = manual_config(&out, |params| {
            params.state_db = out.join("work").join("state.db").display().to_string();
            params.max_repos = 1;
        });
        let sentinel = config.git_cache_dir.join("head").join("stale-entry");
        fs::create_dir_all(&sentinel).expect("create stale cache sentinel");
        fs::write(sentinel.join("marker"), "must survive rejected purge")
            .expect("write sentinel marker");
        let error = match run_manual_pipeline(config, manual_args(&repo)) {
            Err(error) => error,
            Ok(_) => panic!("an in-cache state database must be rejected"),
        };

        assert!(matches!(error, PipelineError::Usage(_)));
        assert!(
            sentinel.is_dir(),
            "validation must run before the cache root is purged"
        );
    }

    fn admission_config(dir: &Path, scan_mode: ScanMode) -> PipelineConfig {
        PipelineConfig::from_run_params(RunParams {
            out_dir: dir.join("run").display().to_string(),
            scan_mode,
            max_repos: 10,
            target_success: 0,
            ..RunParams::default()
        })
        .expect("admission config")
    }

    fn decide(
        config: &PipelineConfig,
        state: &Arc<StateStore>,
        repo: &RepoInfo,
        dir: &Path,
    ) -> AdmissionDecision {
        let events = EventSink::create(&dir.join("events")).expect("event sink");
        let (sender, receiver) = mpsc::sync_channel(2);
        let mut admission = Admission::new(
            config.clone(),
            Some(Arc::clone(state)),
            events,
            sender,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            FamilyGate::new(),
        );
        let decision = admission.enqueue(repo.clone()).expect("admission");
        drop(receiver);
        decision
    }

    fn mark_state_scan(state: &StateStore, repo: &RepoInfo, mode: ScanMode) {
        state.mark_started(&repo.full_name).expect("mark started");
        state
            .mark_done(
                &repo.full_name,
                &ScanOutcome {
                    scan_mode: Some(mode),
                    repo_version: akc_store::repo_version(repo),
                    ..ScanOutcome::default()
                },
            )
            .expect("mark done");
    }

    #[test]
    fn admission_allows_head_then_history_and_requires_an_update_after_history() {
        let dir = tempfile::tempdir().expect("temp dir");
        let state = Arc::new(StateStore::open(dir.path().join("state.db")).expect("state"));
        let mut repo = RepoInfo::new("owner/upgrade");
        repo.pushed_at = "2026-12-07T10:00:00+08:00".to_owned();
        repo.updated_at = "2026-12-07T09:00:00+08:00".to_owned();
        state.add_repo(&repo).expect("add");
        mark_state_scan(&state, &repo, ScanMode::Head);

        let history = admission_config(dir.path(), ScanMode::FullHistory);
        assert_eq!(
            decide(&history, &state, &repo, dir.path()),
            AdmissionDecision::Enqueued,
            "HEAD success must not block a full-history upgrade"
        );
        mark_state_scan(&state, &repo, ScanMode::FullHistory);
        assert_eq!(
            decide(&history, &state, &repo, dir.path()),
            AdmissionDecision::Skipped,
            "the same full-history version must not be scanned again by a new run"
        );

        let mut updated = repo.clone();
        updated.pushed_at = "2026-12-07T11:00:00+08:00".to_owned();
        updated.updated_at = "2026-12-07T11:00:00+08:00".to_owned();
        state.add_repo(&updated).expect("record the Gitee update");
        assert_eq!(
            decide(&history, &state, &updated, dir.path()),
            AdmissionDecision::Enqueued,
            "a changed Gitee pushed_at/updated_at must reopen the repository"
        );
    }

    #[test]
    fn owner_cap_skip_event_contains_reason_and_count() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = dir.path().join("run");
        let config = manual_config(&out, |params| {
            params.max_repos = 2;
            params.max_repos_per_owner = 1;
        });
        let events = EventSink::create(&out).expect("event sink");
        let (sender, receiver) = mpsc::sync_channel(2);
        let mut admission = Admission::new(
            config,
            None,
            events.clone(),
            sender,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            FamilyGate::new(),
        );
        let mut first = RepoInfo::new("same/one");
        first.source = "auto".to_owned();
        first.clone_url = "https://gitee.com/same/one.git".to_owned();
        let mut second = RepoInfo::new("same/two");
        second.source = "auto".to_owned();
        second.clone_url = "https://gitee.com/same/two.git".to_owned();

        assert_eq!(
            admission.enqueue(first).expect("first admission"),
            AdmissionDecision::Enqueued
        );
        assert_eq!(
            admission.enqueue(second).expect("second admission"),
            AdmissionDecision::Skipped
        );
        drop(receiver);

        let text = fs::read_to_string(events.path()).expect("read admission events");
        let event = text
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).expect("event json"))
            .find(|event| event["event"] == "repo_skipped" && event["reason"] == "owner_cap")
            .expect("owner_cap skip event");
        assert_eq!(event["repo"], "same/two");
        assert_eq!(event["count"], 1);
        assert_eq!(event["phase"], "admission");
        assert!(
            event["detail"]
                .as_str()
                .is_some_and(|detail| detail.contains("max_repos_per_owner=1"))
        );
    }

    #[test]
    fn full_queue_backpressure_does_not_drop_repo_or_change_counts() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = dir.path().join("run");
        let config = manual_config(&out, |params| {
            params.max_repos = 1;
        });
        let events = EventSink::create(&out).expect("event sink");
        let (sender, receiver) = mpsc::sync_channel(DISCOVERY_QUEUE_CAPACITY);
        let filler = sender.clone();
        for index in 0..DISCOVERY_QUEUE_CAPACITY {
            let mut dummy = RepoInfo::new(format!("same/filler-{index}"));
            dummy.source = "auto".to_owned();
            filler
                .try_send(dummy)
                .expect("fill the production bounded scan queue");
        }
        drop(filler);
        let drain = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            let mut received = 0;
            while received < DISCOVERY_QUEUE_CAPACITY + 1 {
                if receiver.recv().is_err() {
                    break;
                }
                received += 1;
            }
            received
        });
        let mut admission = Admission::new(
            config,
            None,
            events.clone(),
            sender,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            FamilyGate::new(),
        );
        let mut repo = RepoInfo::new("same/backpressure");
        repo.source = "auto".to_owned();
        repo.clone_url = "https://gitee.com/same/backpressure.git".to_owned();

        assert_eq!(
            admission.enqueue(repo).expect("queue-full admission"),
            AdmissionDecision::Enqueued,
            "Full must wait for backpressure relief, not drop the repository"
        );
        assert_eq!(admission.accepted, 1);
        assert_eq!(admission.skipped, 0);
        assert!(admission.skip_counts.is_empty());
        let scanned = drain.join().expect("drain thread");
        assert_eq!(
            scanned,
            DISCOVERY_QUEUE_CAPACITY + 1,
            "all filled and backpressured repositories must reach the scan consumer"
        );

        let text = fs::read_to_string(events.path()).expect("read admission events");
        let values: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("event json"))
            .collect();
        assert!(
            values
                .iter()
                .any(|event| event["event"] == "repo_discovered"),
            "the waiting repository must still be discovered"
        );
        assert!(
            !values.iter().any(|event| event["event"] == "repo_queued"),
            "admission must not emit a fake repo_queued event"
        );
        assert!(
            !values.iter().any(|event| event["event"] == "repo_skipped"),
            "Full backpressure must not produce a skipped event"
        );
    }

    #[test]
    fn closed_queue_emits_queue_closed_skip_without_faking_scan() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = dir.path().join("run");
        let config = manual_config(&out, |params| {
            params.max_repos = 1;
        });
        let events = EventSink::create(&out).expect("event sink");
        let (sender, receiver) = mpsc::sync_channel(1);
        drop(receiver);
        let mut admission = Admission::new(
            config,
            None,
            events.clone(),
            sender,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            FamilyGate::new(),
        );
        let mut repo = RepoInfo::new("same/closed");
        repo.source = "auto".to_owned();

        assert_eq!(
            admission.enqueue(repo).expect("closed queue admission"),
            AdmissionDecision::Stop
        );
        assert_eq!(admission.accepted, 0);
        assert_eq!(admission.skipped, 1);

        let text = fs::read_to_string(events.path()).expect("read admission events");
        let values: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("event json"))
            .collect();
        let skipped = values
            .iter()
            .find(|event| event["event"] == "repo_skipped")
            .expect("queue_closed skip event");
        assert_eq!(skipped["reason"], "queue_closed");
        assert!(
            values
                .iter()
                .any(|event| event["event"] == "repo_discovered"),
            "a closed queue must still account for the discovered repository"
        );
        assert!(
            !values
                .iter()
                .any(|event| event["event"] == "repo_scan_start"),
            "a closed queue must not fake a scan_start"
        );
    }

    #[test]
    fn family_gate_limits_inflight_and_opens_after_two_timeouts() {
        let gate = FamilyGate::new();
        let now = gate.round();
        assert!(gate.try_admit("dify api key", now));
        assert!(gate.try_admit("dify api key", now));
        assert!(
            !gate.try_admit("dify api key", now),
            "the in-flight cap must reject a third admitted repository"
        );
        gate.release("dify api key");
        gate.release("dify api key");
        assert!(!gate.record_failure("dify api key", FeedbackFailureKind::CloneTimeout, now));
        assert!(gate.record_failure("dify api key", FeedbackFailureKind::CloneTimeout, now));
        assert!(!gate.try_admit("dify api key", now));
        gate.recover("dify api key");
        gate.begin_round();
        assert!(gate.try_admit("dify api key", now));
    }

    #[test]
    fn feedback_log_truncates_a_partial_tail_before_appending() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("keyword-feedback.jsonl");
        std::fs::write(&path, b"{\"query\":\"partial\"").expect("partial tail");
        let log = FeedbackLog::new(&path).expect("feedback log");
        log.append(&QueryFeedback {
            event_id: "scan:run:repo:attempt:complete".to_owned(),
            query: "alpha".to_owned(),
            scan_event: true,
            ..QueryFeedback::default()
        })
        .expect("append complete event");
        let text = std::fs::read_to_string(&path).expect("read ledger");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1);
        let parsed: QueryFeedback = serde_json::from_str(lines[0]).expect("complete line");
        assert_eq!(parsed.query, "alpha");
    }

    #[test]
    fn stop_while_waiting_emits_queue_stopped_terminal_event() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = dir.path().join("run");
        let config = manual_config(&out, |params| {
            params.max_repos = 1;
        });
        let events = EventSink::create(&out).expect("event sink");
        let (sender, receiver) = mpsc::sync_channel(1);
        let filler = sender.clone();
        filler
            .try_send(RepoInfo::new("same/filler"))
            .expect("fill the scan queue");
        drop(filler);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(75));
            stop_flag.store(true, Ordering::SeqCst);
        });
        let mut admission = Admission::new(
            config,
            None,
            events.clone(),
            sender,
            stop,
            Arc::new(AtomicU64::new(0)),
            FamilyGate::new(),
        );
        let mut repo = RepoInfo::new("same/stopped");
        repo.source = "auto".to_owned();

        assert_eq!(
            admission.enqueue(repo).expect("stopped admission"),
            AdmissionDecision::Stop
        );
        assert_eq!(admission.accepted, 0);
        assert_eq!(admission.skipped, 1);
        stopper.join().expect("stopper thread");
        drop(receiver);

        let text = fs::read_to_string(events.path()).expect("read admission events");
        let values: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("event json"))
            .collect();
        let skipped = values
            .iter()
            .find(|event| event["event"] == "repo_skipped")
            .expect("queue_stopped event");
        assert_eq!(skipped["reason"], "queue_stopped");
        assert!(
            !values
                .iter()
                .any(|event| event["event"] == "repo_scan_start"),
            "a stopped queued repository must not fake scan_start"
        );
    }

    #[test]
    fn repo_retry_event_preserves_attempt_error_wait_and_adds_phase() {
        let dir = tempfile::tempdir().expect("temp dir");
        let events = EventSink::create(dir.path()).expect("event sink");
        emit_event_with_fields(
            &events,
            &Event::RepoRetry {
                repo: "acme/retry".to_owned(),
                attempt: 2,
                max_attempts: 3,
                error: "clone timed out".to_owned(),
                wait_s: 1.5,
            },
            serde_json::json!({
                "phase": "scan",
                "scan_scope": "head",
            }),
        )
        .expect("emit retry");

        let text = fs::read_to_string(events.path()).expect("read retry event");
        let event: Value = serde_json::from_str(text.trim()).expect("retry json");
        assert_eq!(event["event"], "repo_retry");
        assert_eq!(event["attempt"], 2);
        assert_eq!(event["max_attempts"], 3);
        assert_eq!(event["error"], "clone timed out");
        assert_eq!(event["wait_s"], 1.5);
        assert_eq!(event["phase"], "scan");
        assert_eq!(event["scan_scope"], "head");
    }

    #[test]
    fn transport_disconnects_skip_instead_of_burning_clone_timeouts() {
        let transient = GitError::Command {
            context: "git clone --mirror".to_owned(),
            status: Some(128),
            stderr: "error: RPC failed; curl 56 GnuTLS recv error (-110): \
                     The TLS connection was non-properly terminated."
                .to_owned(),
        };
        assert!(!is_retryable_git(&transient));

        let auth = GitError::Command {
            context: "git clone --mirror".to_owned(),
            status: Some(128),
            stderr: "fatal: Authentication failed for repository".to_owned(),
        };
        assert!(!is_retryable_git(&auth));

        let transient_server = GitError::Command {
            context: "git clone --mirror".to_owned(),
            status: Some(128),
            stderr: "the requested URL returned error: 502".to_owned(),
        };
        assert!(is_retryable_git(&transient_server));
    }

    #[test]
    fn repo_identity_fields_are_only_added_when_available() {
        let mut with_identity = RepoInfo::new("acme/with-identity");
        with_identity.repo_id = Some(77);
        with_identity.html_url = "https://gitee.com/acme/with-identity".to_owned();
        let mut fields = Map::new();
        insert_repo_identity(&mut fields, &with_identity);
        assert_eq!(fields["repo_id"], 77);
        assert_eq!(fields["web_url"], "https://gitee.com/acme/with-identity");

        let without_identity = RepoInfo::new("acme/without-identity");
        fields.clear();
        insert_repo_identity(&mut fields, &without_identity);
        assert!(!fields.contains_key("repo_id"));
        assert!(!fields.contains_key("web_url"));
    }

    #[test]
    fn scheduling_failure_is_nonfatal_when_root_sweep_succeeds() {
        let temp = tempfile::tempdir().expect("temp dir");
        let cache_root = temp.path().join("cache");
        let stale = cache_root.join("history").join("stale-entry");
        fs::create_dir_all(&stale).expect("create stale cache entry");
        fs::write(stale.join("marker"), "stale").expect("write stale marker");
        let mut cleanup = CacheCleanup::new(GitCache::new(&cache_root));

        cleanup.record_cleanup_failure("repo=one", "simulated thread creation failure");

        cleanup
            .finish()
            .expect("a successful final root sweep must absorb scheduling failures");
        assert!(!cache_root.exists(), "the final sweep must remove the root");
    }
}
