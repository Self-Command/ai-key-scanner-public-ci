//! Keyword-only repository discovery for ai-key-scanner.
//!
//! The crate implements the single discovery channel kept by the Rust design
//! (DESIGN.md section 5.1, D4/D13):
//!
//! 1. [`KeywordEngine`] selects a batch of keyword queries from the built-in,
//!    custom, seed and suffix packs, learns from hit rates, cools barren
//!    queries down and replenishes exhausted pools.
//! 2. [`RepoSearch`] performs one widget search page and one repository detail
//!    lookup. [`GiteeSearch`] adapts [`akc_gitee::GiteeClient`]; tests provide
//!    their own implementation.
//! 3. Every detail result passes [`RepoGate`] (creation window, stars/forks,
//!    size, language, topic, forks, exclusions and the per-owner cap).
//! 4. [`Discoverer::run`] emits [`DiscoveredRepo`] values and
//!    [`DiscoveryStats`], writing the engine state to `keyword-engine.json`
//!    when configured. It never writes a database and never scans a repo.
//!
//! `--target-success` is *not* read from the state database here. The caller
//! injects a completed-repository counter with
//! [`Discoverer::with_completed_count`]; the run stops as soon as the counter
//! reaches `target_success`. `max_repos` is the total discovery budget.
//!
//! # Example
//!
//! ```
//! use akc_discover::{KeywordEngine, KeywordEngineConfig, QueryPacks};
//!
//! let config = KeywordEngineConfig {
//!     packs: QueryPacks {
//!         include_builtin: false,
//!         seed: vec!["ai api key".to_owned()],
//!         ..QueryPacks::default()
//!     },
//!     ..KeywordEngineConfig::default()
//! };
//! let mut engine = KeywordEngine::new(config);
//! assert_eq!(engine.next_batch(), vec!["ai api key".to_owned()]);
//! ```

#![forbid(unsafe_code)]

mod cluster;
mod engine;
mod gate;
mod prefilter;
mod query;
mod relevance;
mod state;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use akc_core::config;
use akc_core::models::RepoInfo;
use akc_gitee::{GiteeClient, GiteeError, GiteeMetrics, RepoMeta, WidgetHit, WidgetQuery};
use async_trait::async_trait;
use chrono::TimeDelta;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

pub use cluster::{
    QueryCluster, describe as describe_query_cluster, normalize_query_text, query_intent,
    stable_hash,
};
pub use engine::{
    CoverageMode, KeywordEngine, KeywordEngineConfig, KeywordPrefilterMode, QualityWeights,
    QueryStat, QueryStatus, ReplenishResult,
};
pub use gate::{GateConfig, GateDecision, GateReason, RepoGate, parse_timestamp};
pub use prefilter::{
    CodeSearchError, CodeSearchErrorKind, CodeSearchItem, CodeSearchPage, CodeSearchRequest,
    CodeSearchTransport, CodeSignalConfig, CodeSignalMode, CodeSignalPrefilter, CodeSignalStatus,
    CodeSignalVerdict, DEFAULT_CODE_SEARCH_QUERIES, extract_search_paths, prefilter_fingerprint,
};
pub use query::{
    CHINESE_CONTEXT_NOISE, COMPAT_PROJECTS, COMPATIBILITY_QUERIES, CONTEXT_STOPWORDS, ContextRepo,
    GENERIC_TERMS, GITEE_TOP_YIELD_QUERIES, HARD_PROVIDERS, MANIFEST_PROVIDERS, QUERY_SUFFIXES,
    QUERY_TAILS, QueryCandidate, QueryPacks, RECENT_DENSE_QUERIES, builtin_seed_queries,
    compat_project_queries, context_candidates, env_queries, manifest_env_queries,
    manifest_host_model_queries, manifest_queries, mutate_query, normalize_query,
    replenish_candidates, replenish_candidates_with_context,
};
pub use relevance::{
    DEFAULT_EXCLUDE_PATTERNS, DEFAULT_STRONG_TERMS, DEFAULT_WEAK_TERMS, RepoRelevanceConfig,
    RepoRelevanceGate, RepoRelevanceVerdict,
};
pub use state::{
    ClusterState, CoverageStatus, DEFAULT_ENGINE_STATE_FILE, EngineState, EngineSummary,
    FamilyState, FeedbackFailureKind, FeedbackState, FindingValidationState, ProviderStat,
    QueryContextStat, QueryMeta, ReplenishEvent, SchedulerState, SchedulerV3State,
    SchedulerV4State, ValidationBucket, VariantState,
};

/// Value written to [`RepoInfo::source`] for keyword-discovered repositories.
pub const KEYWORD_SOURCE: &str = "keyword";
/// Source written for the recent/widget channel.
pub const RECENT_SOURCE: &str = "recent";
/// Source written for the live-widget channel.
pub const LIVE_WIDGET_SOURCE: &str = "live_widget";
/// Source written for numeric repository-id sampling.
pub const LIVE_REPO_ID_SOURCE: &str = "live_repo_id";
/// Source written for the sequential range channel.
pub const RANGE_SOURCE: &str = "range";

/// Calibrated Gitee repository-id floor for the recent keyword window.
/// Repository ids grow monotonically, so this cheaply avoids detail calls for
/// clearly old results before the exact `created_at` check.
const KEYWORD_REPO_ID_FLOOR: i64 = 51_530_000;

/// Measured Gitee repository-id slope from the Python baseline.  It is used
/// only to tighten the keyword id floor inside a recent created-at window;
/// candidates are still verified by `created_at` through detail calls.
const KEYWORD_IDS_PER_DAY: i64 = 22_940;

/// Errors returned by the discovery layer.
#[derive(Debug, Error)]
pub enum DiscoverError {
    /// A Gitee request failed.
    #[error("gitee request failed: {0}")]
    Gitee(#[from] GiteeError),

    /// The discovery configuration cannot be used.
    #[error("invalid discovery configuration: {0}")]
    InvalidConfig(String),

    /// The state file could not be read.
    #[error("failed to read keyword engine state {path}: {source}")]
    StateRead {
        /// State file path.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// The state file could not be decoded.
    #[error("failed to decode keyword engine state {path}: {source}")]
    StateDecode {
        /// State file path.
        path: String,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },

    /// The engine state could not be encoded.
    #[error("failed to encode keyword engine state: {0}")]
    StateEncode(#[source] serde_json::Error),

    /// The state file could not be written.
    #[error("failed to write keyword engine state {path}: {source}")]
    StateWrite {
        /// State file path.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

impl DiscoverError {
    /// HTTP status when the error came from a Gitee response.
    pub fn status_code(&self) -> Option<u16> {
        let DiscoverError::Gitee(error) = self else {
            return None;
        };
        match error {
            GiteeError::Status { status, .. }
            | GiteeError::Auth { status, .. }
            | GiteeError::RateLimited { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// Whether Gitee rate-limited the client.
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, DiscoverError::Gitee(GiteeError::RateLimited { .. }))
            || self.status_code() == Some(429)
    }

    /// Whether the response was HTTP 404.
    pub fn is_not_found(&self) -> bool {
        self.status_code() == Some(404)
    }

    /// Build an error carrying an arbitrary HTTP status (used by search mocks).
    pub fn api_status(status: u16) -> Self {
        Self::Gitee(GiteeError::Status {
            status,
            body: String::new(),
        })
    }

    /// Build an exhausted-rate-limit error (used by search mocks).
    pub fn rate_limited() -> Self {
        Self::Gitee(GiteeError::RateLimited {
            status: 429,
            retry_after: None,
            attempts: 1,
        })
    }
}

/// A snapshot of the search backend's request/retry/wait counters.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SearchMetrics {
    /// HTTP attempts, including retries.
    pub requests: u64,
    /// Retries performed by the backend.
    pub retries: u64,
    /// Requests that waited for a QPS slot.
    pub waits: u64,
    /// Seconds spent waiting for QPS slots.
    pub wait_seconds: f64,
    /// Backoff sleeps caused by rate-limit responses.
    pub rate_limit_waits: u64,
    /// Seconds spent in rate-limit backoff.
    pub rate_limit_wait_seconds: f64,
}

impl SearchMetrics {
    /// Counters accumulated since `earlier`.
    pub fn delta_from(self, earlier: Self) -> Self {
        Self {
            requests: self.requests.saturating_sub(earlier.requests),
            retries: self.retries.saturating_sub(earlier.retries),
            waits: self.waits.saturating_sub(earlier.waits),
            wait_seconds: (self.wait_seconds - earlier.wait_seconds).max(0.0),
            rate_limit_waits: self
                .rate_limit_waits
                .saturating_sub(earlier.rate_limit_waits),
            rate_limit_wait_seconds: (self.rate_limit_wait_seconds
                - earlier.rate_limit_wait_seconds)
                .max(0.0),
        }
    }
}

impl From<GiteeMetrics> for SearchMetrics {
    fn from(metrics: GiteeMetrics) -> Self {
        Self {
            requests: metrics.requests,
            retries: metrics.retries,
            waits: metrics.waits,
            wait_seconds: metrics.waited.as_secs_f64(),
            rate_limit_waits: metrics.rate_limit_waits,
            rate_limit_wait_seconds: metrics.rate_limit_waited.as_secs_f64(),
        }
    }
}

/// The two search operations used by keyword discovery.
///
/// Implementations are injected so the scheduler can be tested without a
/// network; [`GiteeSearch`] is the production adapter. [`Self::metrics`] has a
/// default so a mock only needs the two search methods.
#[async_trait]
pub trait RepoSearch: Send + Sync {
    /// Fetch one widget search page.
    async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError>;

    /// Resolve `owner/repo` through the repository detail endpoint.
    async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, DiscoverError>;

    /// Resolve one repository by numeric id.
    async fn repo_detail_id(&self, repo_id: i64) -> Result<RepoMeta, DiscoverError> {
        self.repo_detail(&repo_id.to_string()).await
    }

    /// Search users by a prefix. Channels that do not support user expansion
    /// return an empty result.
    async fn search_users(
        &self,
        _prefix: &str,
        _page: u32,
        _per_page: u32,
    ) -> Result<Vec<UserHit>, DiscoverError> {
        Ok(Vec::new())
    }

    /// List one owner's repositories. The default keeps non-API test doubles
    /// source-compatible.
    async fn list_owner_repos(
        &self,
        _owner: &str,
        _page: u32,
        _per_page: u32,
    ) -> Result<Vec<RepoMeta>, DiscoverError> {
        Ok(Vec::new())
    }

    /// Request, retry and wait counters of the backend.
    fn metrics(&self) -> SearchMetrics {
        SearchMetrics::default()
    }
}

/// [`RepoSearch`] adapter over [`akc_gitee::GiteeClient`].
#[derive(Clone)]
pub struct GiteeSearch {
    client: GiteeClient,
}

impl GiteeSearch {
    /// Wrap a Gitee client.
    pub fn new(client: GiteeClient) -> Self {
        Self { client }
    }

    /// Borrow the wrapped client.
    pub fn client(&self) -> &GiteeClient {
        &self.client
    }
}

impl fmt::Debug for GiteeSearch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GiteeSearch")
            .field("client", &self.client)
            .finish()
    }
}

#[async_trait]
impl RepoSearch for GiteeSearch {
    async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        Ok(self.client.search_widget(query).await?)
    }

    async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, DiscoverError> {
        Ok(self.client.repo_detail(full_name).await?)
    }

    async fn repo_detail_id(&self, repo_id: i64) -> Result<RepoMeta, DiscoverError> {
        Ok(self.client.repo_detail_by_id(repo_id).await?)
    }

    async fn search_users(
        &self,
        prefix: &str,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<UserHit>, DiscoverError> {
        Ok(self
            .client
            .search_users(prefix, page, per_page)
            .await?
            .into_iter()
            .map(|user| UserHit {
                login: user.login,
                updated_at: user.updated_at,
                public_repos: user.public_repos,
            })
            .collect())
    }

    async fn list_owner_repos(
        &self,
        owner: &str,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<RepoMeta>, DiscoverError> {
        Ok(self.client.list_owner_repos(owner, page, per_page).await?)
    }

    fn metrics(&self) -> SearchMetrics {
        self.client.metrics().into()
    }
}

/// One Gitee user returned by `/search/users`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserHit {
    /// Login name.
    pub login: String,
    /// Last profile update, when supplied.
    pub updated_at: String,
    /// Number of public repositories.
    pub public_repos: u64,
}

/// One keyword-discovered repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveredRepo {
    /// Repository metadata resolved from the detail endpoint.
    pub repo: RepoInfo,
    /// Query that produced it.
    pub query: String,
    /// Discovery source (always [`KEYWORD_SOURCE`]).
    pub source: String,
}

/// Widget and detail search settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchOptions {
    /// Maximum widget pages per query; clamped to `1..=10`.
    pub pages: u32,
    /// Widget page size; clamped to `1..=100`.
    pub page_size: u32,
    /// Widget secondary-sort expression.
    pub sort_by_f: String,
    /// Widget index id.
    pub query_id: u32,
    /// Concurrent detail requests per search page.
    pub detail_workers: usize,
    /// Concurrent keyword-query prefetch workers.
    pub query_workers: usize,
    /// Maximum widget detail hydrations per run; 0 uses the target-derived
    /// bounded budget.
    pub detail_budget: usize,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            pages: 2,
            page_size: 100,
            sort_by_f: String::new(),
            query_id: akc_gitee::DEFAULT_WIDGET_QUERY_ID,
            detail_workers: 8,
            query_workers: 1,
            detail_budget: 1_500,
        }
    }
}

impl SearchOptions {
    /// Clamp/validate the options.
    pub fn normalized(&self) -> Result<Self, DiscoverError> {
        if self.query_id == 0 {
            return Err(DiscoverError::InvalidConfig(
                "widget query id must be >= 1".to_owned(),
            ));
        }
        Ok(Self {
            pages: self.pages.clamp(1, 10),
            page_size: self.page_size.clamp(1, 100),
            sort_by_f: self.sort_by_f.clone(),
            query_id: self.query_id,
            detail_workers: self.detail_workers.max(1),
            query_workers: self.query_workers.clamp(1, 8),
            detail_budget: self.detail_budget,
        })
    }
}

/// Discovery strategy selected by the CLI/panel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiscoveryMode {
    /// Feedback-driven keyword searches only.
    #[default]
    Keyword,
    /// Recent, live-widget, live-id, range and keyword channels with a supply
    /// ladder.
    Auto,
    /// Range first, then the remaining auto channels.
    RangeId,
}

/// Channels available to the automatic discovery chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoveryChannel {
    /// Recent widget queries (and the user-prefix surface in production).
    Recent,
    /// Live widget queries with a repository-id floor.
    LiveWidget,
    /// Random samples of numeric repository ids.
    LiveRepoIds,
    /// Sequential descending/ascending id range.
    Range,
    /// Feedback-driven keyword engine.
    Keyword,
}

impl DiscoveryChannel {
    /// Stable channel name used by events and statistics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::LiveWidget => "live_widget",
            Self::LiveRepoIds => "live_repo_ids",
            Self::Range => "range",
            Self::Keyword => "keyword",
        }
    }

    /// Whether the channel only needs one run per supply signature.
    pub const fn one_shot(self) -> bool {
        matches!(self, Self::LiveWidget | Self::LiveRepoIds | Self::Keyword)
    }
}

/// Supply-ladder settings for the auto channel chain.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SupplyConfig {
    /// Enable owner, popularity and window relaxation.
    pub enabled: bool,
    /// Owner-cap rungs, in order.
    pub owner_cap_ladder: Vec<u32>,
    /// Star/fork-ceiling rungs, in order.
    pub popularity_ladder: Vec<u32>,
    /// Days added by one window rung.
    pub widen_step_days: u32,
    /// Highest allowed look-back window.
    pub max_since_days: u32,
}

impl Default for SupplyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            owner_cap_ladder: vec![10, 30],
            popularity_ladder: vec![20, 100],
            widen_step_days: 30,
            max_since_days: 365,
        }
    }
}

/// Automatic channel-chain configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutoConfig {
    /// Channels to run, in order.
    pub channels: Vec<DiscoveryChannel>,
    /// Recent-channel queries.
    pub recent_queries: Vec<String>,
    /// Widget pages per recent query.
    pub recent_pages: u32,
    /// Expand recent widget owners through the Gitee user-prefix sweep.
    pub recent_user_expansion: bool,
    /// Optional explicit user prefixes; empty expands the 3-character space.
    pub recent_prefixes: Vec<String>,
    /// Prefixes probed per batch.
    pub recent_prefix_batch: usize,
    /// Maximum prefix batches per channel pass.
    pub recent_prefix_batches: usize,
    /// `/search/users` page size.
    pub recent_user_page_size: u32,
    /// Live-widget queries.
    pub live_queries: Vec<String>,
    /// Widget pages per live query.
    pub live_pages: u32,
    /// Widget detail workers.
    pub detail_workers: usize,
    /// Lowest repository id accepted by widget/live probes.
    pub repo_id_floor: i64,
    /// Start of the repository-id sampling space.
    pub repo_id_start: u64,
    /// End (exclusive) of the repository-id sampling space.
    pub repo_id_end: u64,
    /// Range sweep cursor; 0 starts from the selected end.
    pub repo_id_cursor: u64,
    /// Range sweep direction (`asc` or `desc`).
    pub repo_id_direction: String,
    /// Number of ids sampled by live-id/range passes.
    pub repo_id_sample: u32,
    /// Concurrent id detail requests.
    pub repo_id_workers: usize,
    /// Deterministic sampler seed.
    pub repo_id_seed: u64,
    /// Query cap for one keyword-channel pass.
    pub keyword_max_queries: usize,
    /// Supply ladder.
    pub supply: SupplyConfig,
}

impl Default for AutoConfig {
    fn default() -> Self {
        Self {
            // Production discovery is keyword-only.  Keep the enum/channel
            // implementations for explicit, non-production experiments, but
            // never let the default auto path silently fan out into recent,
            // live-widget, repo-id, or range discovery.
            channels: vec![DiscoveryChannel::Keyword],
            recent_queries: vec![
                "ai".to_owned(),
                "llm".to_owned(),
                "gpt".to_owned(),
                "agent".to_owned(),
                "rag".to_owned(),
                "chatgpt".to_owned(),
                "deepseek".to_owned(),
                "qwen".to_owned(),
                "langchain".to_owned(),
                "dify".to_owned(),
            ],
            recent_pages: 3,
            recent_user_expansion: true,
            recent_prefixes: Vec::new(),
            recent_prefix_batch: 64,
            recent_prefix_batches: 16,
            recent_user_page_size: 100,
            live_queries: vec![
                "ai".to_owned(),
                "人工智能".to_owned(),
                "大模型".to_owned(),
                "智能体".to_owned(),
                "agent".to_owned(),
                "llm".to_owned(),
                "openai".to_owned(),
                "claude".to_owned(),
                "deepseek".to_owned(),
                "qwen".to_owned(),
                "dify".to_owned(),
                "rag".to_owned(),
                "mcp".to_owned(),
                "api key".to_owned(),
                "密钥".to_owned(),
                "中转".to_owned(),
            ],
            live_pages: 2,
            detail_workers: 8,
            repo_id_floor: 51_530_000,
            repo_id_start: 51_560_000,
            repo_id_end: 51_745_000,
            repo_id_cursor: 0,
            repo_id_direction: "desc".to_owned(),
            repo_id_sample: 3_000,
            repo_id_workers: 8,
            repo_id_seed: 42,
            keyword_max_queries: 64,
            supply: SupplyConfig::default(),
        }
    }
}

/// Complete configuration of one discovery run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryConfig {
    /// Selected discovery strategy.
    pub mode: DiscoveryMode,
    /// Total discovery budget; 0 means unlimited.
    pub max_repos: u32,
    /// Stop once the injected completed-repository count reaches this value;
    /// 0 disables the target.
    pub target_success: u32,
    /// Optional cap on scheduling rounds; 0 means unlimited.
    pub max_rounds: u32,
    /// Maximum wall-clock seconds for discovery; 0 means unlimited.
    pub max_run_s: u64,
    /// Repository gate.
    pub gate: GateConfig,
    /// Scanner mode (`head` / `full-history`) included in the context signature.
    pub scan_mode: String,
    /// Keyword scheduler.
    pub engine: KeywordEngineConfig,
    /// Auto-channel settings.
    pub auto: AutoConfig,
    /// Metadata relevance gate applied after the range/time/star/fork gate.
    pub relevance: RepoRelevanceConfig,
    /// Exempt manual/seed repositories from the relevance gate.
    pub relevance_manual_exempt: bool,
    /// Optional project-scoped code-signal prefilter.
    pub code_prefilter: CodeSignalConfig,
    /// Search settings.
    pub search: SearchOptions,
    /// Where to write `keyword-engine.json`; `None` disables persistence.
    pub state_path: Option<PathBuf>,
    /// Shared per-mode state loaded by the caller and updated alongside the
    /// run-local snapshot; `None` keeps the run isolated.
    pub shared_state_path: Option<PathBuf>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            max_repos: config::DEFAULT_MAX_REPOS,
            target_success: 0,
            max_rounds: 0,
            max_run_s: 0,
            mode: DiscoveryMode::Keyword,
            gate: GateConfig::default(),
            scan_mode: "head".to_owned(),
            engine: KeywordEngineConfig::default(),
            auto: AutoConfig::default(),
            relevance: RepoRelevanceConfig {
                enabled: false,
                ..RepoRelevanceConfig::default()
            },
            relevance_manual_exempt: true,
            code_prefilter: CodeSignalConfig {
                mode: crate::CodeSignalMode::Off,
                ..CodeSignalConfig::default()
            },
            search: SearchOptions::default(),
            state_path: None,
            shared_state_path: None,
        }
    }
}

/// Counters of one discovery run.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiscoveryStats {
    /// Repositories accepted by the gate and returned to the caller.
    pub discovered: u64,
    /// Repositories the caller actually admitted to its scan queue.
    ///
    /// Without an injected admission counter this mirrors `discovered`.
    pub admitted: u64,
    /// Repositories rejected by the gate.
    pub gated: u64,
    /// Duplicate repositories skipped before a detail request.
    pub duplicates: u64,
    /// Logical widget and detail calls attempted.
    pub requests: u64,
    /// Widget search calls attempted.
    pub widget_requests: u64,
    /// Detail calls attempted.
    pub detail_requests: u64,
    /// HTTP attempts reported by the backend (includes client retries).
    pub http_requests: u64,
    /// Retries reported by the backend.
    pub retries: u64,
    /// QPS waits reported by the backend.
    pub waits: u64,
    /// Seconds spent waiting for QPS slots.
    pub wait_seconds: f64,
    /// Rate-limit backoff sleeps reported by the backend.
    pub rate_limit_waits: u64,
    /// Seconds spent in rate-limit backoff.
    pub rate_limit_wait_seconds: f64,
    /// Scheduling rounds executed.
    pub rounds: u64,
    /// Rounds that discovered no repository.
    pub blank_rounds: u64,
    /// Queries executed.
    pub queries_run: u64,
    /// Queries currently in the engine pool.
    pub queries_total: u64,
    /// Raw widget hits seen.
    pub hits: u64,
    /// Effective widget prefilter mode.
    pub prefilter_mode: String,
    /// Candidates dropped before detail by prefilter reason.
    pub prefiltered: BTreeMap<String, u64>,
    /// Shadow candidates whose widget age would have dropped them.
    pub shadow_age_would_drop: u64,
    /// Shadow age candidates that later did not fail the age gate.
    pub shadow_age_false_drop: u64,
    /// Shadow age candidates whose detail could not be checked.
    pub shadow_age_unchecked: u64,
    /// Failed widget or detail calls.
    pub errors: u64,
    /// Failed widget calls.
    pub widget_errors: u64,
    /// Failed detail calls.
    pub detail_errors: u64,
    /// HTTP 404 responses.
    pub not_found: u64,
    /// Rate-limited responses.
    pub rate_limited: u64,
    /// Repositories rejected by the per-owner cap.
    pub owner_capped: u64,
    /// Repositories scored by the metadata relevance gate.
    pub relevance_seen: u64,
    /// Repositories whose metadata relevance passed.
    pub relevance_accepted: u64,
    /// Repositories whose metadata relevance failed.
    pub relevance_rejected: u64,
    /// Relevance failures specifically caused by `low_relevance`.
    pub low_relevance: u64,
    /// Repositories checked by the code-signal prefilter.
    pub code_checked: u64,
    /// Code-signal hits.
    pub code_hit: u64,
    /// Code-signal misses.
    pub code_miss: u64,
    /// Code-signal errors/unsupported responses.
    pub code_error: u64,
    /// Repositories deferred for hybrid metadata fallback.
    pub code_fallback: u64,
    /// Rejections per [`GateReason::as_str`].
    pub gated_by_reason: BTreeMap<String, u64>,
    /// Final non-gate rejection reasons (relevance and code signal).
    pub filtered_by_reason: BTreeMap<String, u64>,
    /// Replenishment generation reached.
    pub generation: u64,
    /// Replenishment rounds consumed.
    pub replenish_rounds: u32,
    /// Repositories accepted by each channel.
    pub channel_yields: BTreeMap<String, u64>,
    /// Number of times the engine window was widened.
    pub window_generation: u32,
    /// Effective created-at look-back at the end of the run.
    pub since_days: u32,
    /// Supply-ladder rungs raised.
    pub relax_level: u32,
    /// Effective owner cap at the end of the run.
    pub owner_cap: u32,
    /// Effective star ceiling at the end of the run.
    pub max_stars: u32,
    /// Effective fork ceiling at the end of the run.
    pub max_forks: u32,
    /// Configured stop/coverage policy.
    pub coverage_mode: String,
    /// Discovery-only queries run after the primary target was reached.
    pub coverage_queries: u64,
    /// Queries still unseen in the current context at the end.
    pub coverage_pending: u64,
    /// Queries that exhausted their search-error budget.
    pub coverage_failed: u64,
    /// Whether every enabled query has been observed or failed.
    pub coverage_complete: bool,
    /// Coverage audit stop reason (`coverage_complete`,
    /// `coverage_budget_exhausted`, ...).
    pub coverage_terminal_reason: String,
    /// Current scheduler context generation.
    pub context_epoch: u64,
    /// Stable stop reason (`target_reached`, `max_repos_reached`,
    /// `query_space_exhausted`, ...).
    pub terminal_reason: String,
}

/// Progress emitted while discovery is still running.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryProgress {
    /// Current phase/channel (`widget`, `detail`, `keyword`, `done`).
    pub stage: String,
    /// Channel that produced this sample.
    pub channel: String,
    /// Query being processed.
    pub query: String,
    /// One-based widget page for this progress sample.
    pub page: u32,
    /// Scheduling rounds completed.
    pub rounds: u64,
    /// Queries executed.
    pub queries_run: u64,
    /// Queries currently in the engine pool.
    pub queries: u64,
    /// Logical requests made.
    pub requests: u64,
    /// Widget hits observed.
    pub hits: u64,
    /// Repositories accepted by the gate.
    pub discovered: u64,
    /// Repositories rejected by the gate.
    pub gated: u64,
    /// Failed requests.
    pub errors: u64,
    /// Wall-clock seconds since discovery started.
    pub elapsed_s: f64,
    /// Effective created-at window.
    pub since_days: u32,
    /// Supply-ladder level.
    pub relax_level: u32,
    /// Terminal reason once discovery ends.
    pub terminal_reason: String,
}

/// One callback item from [`Discoverer::run_with_observer`].
#[derive(Debug, Clone)]
pub enum DiscoveryEvent {
    /// A repository passed the gate.
    Repo(DiscoveredRepo),
    /// Discovery made progress without (yet) accepting a repository.
    Progress(DiscoveryProgress),
}

/// Result of one discovery run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryOutcome {
    /// Repositories in discovery order.
    pub repos: Vec<DiscoveredRepo>,
    /// Discovery counters.
    pub stats: DiscoveryStats,
    /// Engine snapshot.
    pub engine: EngineSummary,
}

type CompletedCounter = Box<dyn Fn() -> u64 + Send + Sync>;

/// Downstream evidence for one query.
///
/// One message is emitted after a repository has been scanned. `valid` and
/// `high_value` are counts, not booleans, so validation can report more than
/// one accepted candidate in the same repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueryFeedback {
    /// Stable idempotency key for this feedback event.
    pub event_id: String,
    /// Stable identity of the validation finding (`run_id:finding_id`).
    pub finding_key: String,
    /// Monotonic validation generation for `finding_key`.
    pub generation: u64,
    /// Query that produced the repository.
    pub query: String,
    /// Whether this event represents a repository scan (not validation only).
    pub scan_event: bool,
    /// Survivors after the fake-key filter.
    pub survivors: u64,
    /// Number of findings whose latest validation bucket became valid.
    pub valid: u64,
    /// Number of findings whose latest validation bucket became invalid.
    pub invalid: u64,
    /// Number of findings whose latest validation bucket became unverifiable.
    pub unverifiable: u64,
    /// Total terminal validation observations represented by this event.
    pub validation_done: u64,
    /// Structured scan failure, when this event is a failure.
    pub failure: Option<crate::state::FeedbackFailureKind>,
    /// Validated high-value candidates; a subset of `valid`.
    pub high_value: u64,
}

enum RepoAdmission {
    Accept,
    DeferFallback,
    Reject,
}

struct DeferredAdmission {
    repo: RepoInfo,
    query: String,
    channel: String,
}

struct RepoAcceptor {
    relevance: RepoRelevanceGate,
    relevance_manual_exempt: bool,
    prefilter: Option<CodeSignalPrefilter>,
    prefilter_mode: CodeSignalMode,
    metadata_fallback: bool,
    max_candidates: u64,
    code_checked: u64,
    deferred: Vec<DeferredAdmission>,
}

/// Apply all feedback currently available without blocking discovery.
fn drain_feedback(
    engine: &mut KeywordEngine,
    feedback: Option<&Arc<Mutex<Receiver<QueryFeedback>>>>,
) {
    let Some(feedback) = feedback else {
        return;
    };
    let feedback = feedback
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while let Ok(item) = feedback.try_recv() {
        let _ = engine.apply_feedback(item);
    }
}

impl RepoAcceptor {
    fn new(
        config: &DiscoveryConfig,
        code_search: Option<Arc<dyn CodeSearchTransport>>,
    ) -> Result<Self, DiscoverError> {
        let relevance = RepoRelevanceGate::new(config.relevance.clone())?;
        let prefilter = if config.code_prefilter.mode == CodeSignalMode::Off {
            None
        } else {
            let transport = code_search.ok_or_else(|| {
                DiscoverError::InvalidConfig(format!(
                    "code prefilter mode `{}` requires a code-search transport; \
                     this build has no GitLab client",
                    config.code_prefilter.mode.as_str()
                ))
            })?;
            Some(CodeSignalPrefilter::new(
                transport,
                config.code_prefilter.clone(),
            ))
        };
        Ok(Self {
            relevance,
            relevance_manual_exempt: config.relevance_manual_exempt,
            prefilter,
            prefilter_mode: config.code_prefilter.mode,
            metadata_fallback: config.code_prefilter.metadata_fallback,
            max_candidates: config.code_prefilter.max_candidates,
            code_checked: 0,
            deferred: Vec::new(),
        })
    }

    async fn admit(
        &mut self,
        repo: &RepoInfo,
        query: &str,
        stats: &mut DiscoveryStats,
    ) -> RepoAdmission {
        stats.relevance_seen = stats.relevance_seen.saturating_add(1);
        let manual_exempt =
            self.relevance_manual_exempt && matches!(repo.source.as_str(), "manual" | "seed");
        let mut relevance_failed = false;
        let mut relevance_reason = "low_relevance".to_owned();
        if !manual_exempt {
            let verdict = self.relevance.score(repo, query);
            if verdict.passed {
                stats.relevance_accepted = stats.relevance_accepted.saturating_add(1);
            } else {
                stats.relevance_rejected = stats.relevance_rejected.saturating_add(1);
                if verdict
                    .reasons
                    .iter()
                    .any(|reason| reason == "low_relevance")
                {
                    stats.low_relevance = stats.low_relevance.saturating_add(1);
                }
                relevance_failed = true;
                if let Some(reason) = verdict.reasons.first() {
                    relevance_reason.clone_from(reason);
                }
            }
        }

        let code_exempt = matches!(repo.source.as_str(), "manual" | "seed" | "resume");
        if !code_exempt && self.prefilter.is_some() {
            let capped = self.max_candidates > 0 && self.code_checked >= self.max_candidates;
            if capped {
                if self.prefilter_mode == CodeSignalMode::Hybrid
                    && self.metadata_fallback
                    && !relevance_failed
                {
                    stats.code_fallback = stats.code_fallback.saturating_add(1);
                    self.defer(repo, query);
                    return RepoAdmission::DeferFallback;
                }
                return self.reject("code_prefilter_candidate_cap", stats);
            }
            self.code_checked = self.code_checked.saturating_add(1);
            stats.code_checked = stats.code_checked.saturating_add(1);
            let verdict = self
                .prefilter
                .as_ref()
                .expect("checked above")
                .check(repo)
                .await;
            match verdict.status {
                CodeSignalStatus::Hit => {
                    stats.code_hit = stats.code_hit.saturating_add(1);
                    return RepoAdmission::Accept;
                }
                CodeSignalStatus::Miss => {
                    stats.code_miss = stats.code_miss.saturating_add(1);
                }
                CodeSignalStatus::Error | CodeSignalStatus::Unsupported => {
                    stats.code_error = stats.code_error.saturating_add(1);
                }
            }
            let fallback_eligible = self.prefilter_mode == CodeSignalMode::Hybrid
                && self.metadata_fallback
                && !relevance_failed
                && matches!(
                    verdict.status,
                    CodeSignalStatus::Miss
                        | CodeSignalStatus::Error
                        | CodeSignalStatus::Unsupported
                );
            if fallback_eligible {
                stats.code_fallback = stats.code_fallback.saturating_add(1);
                self.defer(repo, query);
                return RepoAdmission::DeferFallback;
            }
            let reason = if verdict.status == CodeSignalStatus::Miss {
                "code_prefilter_miss"
            } else {
                "code_prefilter_error"
            };
            return self.reject(reason, stats);
        }

        if relevance_failed {
            return self.reject(&relevance_reason, stats);
        }
        RepoAdmission::Accept
    }

    fn defer(&mut self, repo: &RepoInfo, query: &str) {
        self.deferred.push(DeferredAdmission {
            repo: repo.clone(),
            query: query.to_owned(),
            channel: repo.source.clone(),
        });
    }

    fn reject(&self, reason: &str, stats: &mut DiscoveryStats) -> RepoAdmission {
        *stats
            .filtered_by_reason
            .entry(reason.to_owned())
            .or_default() += 1;
        RepoAdmission::Reject
    }
}

/// Runs the keyword discovery loop.
///
/// The search backend, the target counter and the initial engine state are
/// all injected; the type owns no database and never scans a repository.
pub struct Discoverer {
    search: Box<dyn RepoSearch>,
    config: DiscoveryConfig,
    engine: KeywordEngine,
    completed: Option<CompletedCounter>,
    accepted: Option<Arc<AtomicU64>>,
    code_search: Option<Arc<dyn CodeSearchTransport>>,
    pre_admission_skip: HashSet<String>,
    feedback: Option<Arc<Mutex<Receiver<QueryFeedback>>>>,
}

impl Discoverer {
    /// Build a run with a fresh engine.
    pub fn new<S>(search: S, config: DiscoveryConfig) -> Self
    where
        S: RepoSearch + 'static,
    {
        let engine = KeywordEngine::new(config.engine.clone());
        Self {
            search: Box::new(search),
            config,
            engine,
            completed: None,
            accepted: None,
            code_search: None,
            pre_admission_skip: HashSet::new(),
            feedback: None,
        }
    }

    /// Build a run around an existing (for example resumed) engine.
    pub fn with_engine<S>(search: S, config: DiscoveryConfig, engine: KeywordEngine) -> Self
    where
        S: RepoSearch + 'static,
    {
        Self {
            search: Box::new(search),
            config,
            engine,
            completed: None,
            accepted: None,
            code_search: None,
            pre_admission_skip: HashSet::new(),
            feedback: None,
        }
    }

    /// Build a run over a [`GiteeClient`].
    pub fn from_gitee(client: GiteeClient, config: DiscoveryConfig) -> Self {
        Self::new(GiteeSearch::new(client), config)
    }

    /// Inject the caller's completed-repository counter.
    ///
    /// This is the only way `target_success` can be evaluated: the discovery
    /// crate never reads the scanner state database. The callback is polled
    /// before a round, before every search page and after every accepted
    /// repository, so the run stops immediately once the target is reached.
    pub fn with_completed_count<F>(mut self, completed: F) -> Self
    where
        F: Fn() -> u64 + Send + Sync + 'static,
    {
        self.completed = Some(Box::new(completed));
        self
    }

    /// Inject the counter incremented only when a repository is actually
    /// queued for scanning. When present, `max_repos` stops discovery on this
    /// counter instead of on gate-accepted repositories.
    pub fn with_accepted_count(mut self, accepted: Arc<AtomicU64>) -> Self {
        self.accepted = Some(accepted);
        self
    }

    /// Skip repositories known terminal failures before the detail request.
    ///
    /// The set is built from the persistent state ledger and only contains
    /// names that cannot become eligible without `--retry-failed`.
    #[must_use]
    pub fn with_pre_admission_skip(mut self, names: HashSet<String>) -> Self {
        self.pre_admission_skip = names.into_iter().map(|name| name.to_lowercase()).collect();
        self
    }

    /// Inject scan/validation feedback from the pipeline.
    ///
    /// The receiver is drained before each scheduling round and again at the
    /// end of discovery. The pipeline uses a bounded channel so scan workers
    /// never block on the scheduler.
    #[must_use]
    pub fn with_feedback(mut self, feedback: Receiver<QueryFeedback>) -> Self {
        self.feedback = Some(Arc::new(Mutex::new(feedback)));
        self
    }

    /// Inject a feedback receiver shared with the scan workers.
    #[must_use]
    pub fn with_shared_feedback(mut self, feedback: Arc<Mutex<Receiver<QueryFeedback>>>) -> Self {
        self.feedback = Some(feedback);
        self
    }

    /// Inject the GitLab/project code-search transport used by the prefilter.
    ///
    /// The current Rust tree only has a Gitee discovery client, so no
    /// production transport is constructed here. A caller that selects
    /// `code`/`hybrid` mode must provide one; otherwise discovery fails before
    /// sending a single repository request instead of silently ignoring the
    /// configured prefilter.
    pub fn with_code_search_transport(mut self, transport: Arc<dyn CodeSearchTransport>) -> Self {
        self.code_search = Some(transport);
        self
    }

    /// The configuration of this run.
    pub fn config(&self) -> &DiscoveryConfig {
        &self.config
    }

    /// The keyword engine.
    pub fn engine(&self) -> &KeywordEngine {
        &self.engine
    }

    /// The mutable keyword engine (for callers that pre-load state).
    pub fn engine_mut(&mut self) -> &mut KeywordEngine {
        &mut self.engine
    }

    /// Execute the run.
    pub async fn run(self) -> Result<DiscoveryOutcome, DiscoverError> {
        self.run_with_sink(|_| true).await
    }

    /// Execute the run and hand every accepted repository to `sink` as soon as
    /// it passes the gate.
    ///
    /// Returning `false` from `sink` stops discovery with the
    /// `consumer_stopped` terminal reason. The backend call is synchronous, so
    /// a bounded channel send applies backpressure to discovery.
    pub async fn run_with_sink<F>(self, mut sink: F) -> Result<DiscoveryOutcome, DiscoverError>
    where
        F: FnMut(DiscoveredRepo) -> bool,
    {
        self.run_with_observer(move |event| match event {
            DiscoveryEvent::Repo(repo) => sink(repo),
            DiscoveryEvent::Progress(_) => true,
        })
        .await
    }

    /// Execute the run with one callback for repositories and progress.
    ///
    /// Returning `false` stops discovery with `consumer_stopped`.
    pub async fn run_with_observer<F>(
        mut self,
        mut observer: F,
    ) -> Result<DiscoveryOutcome, DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let code_search = self.code_search.take();
        let accepted = self.accepted.take();
        let feedback = self.feedback.take();
        let acceptor = RepoAcceptor::new(&self.config, code_search)?;
        if self.config.mode != DiscoveryMode::Keyword {
            return self
                .run_auto_with_observer(&mut observer, acceptor, accepted, feedback)
                .await;
        }
        if self.config.target_success > 0 && self.completed.is_none() {
            return Err(DiscoverError::InvalidConfig(
                "target_success requires a completed-repository counter callback".to_owned(),
            ));
        }
        let options = self.config.search.normalized()?;
        let target = u64::from(self.config.target_success);
        let budget_target = u64::from(self.config.target_success.max(self.config.max_repos));
        let target_floor = usize::try_from(budget_target)
            .unwrap_or(usize::MAX)
            .saturating_mul(20)
            .max(1);
        let mut detail_budget = if options.detail_budget == 0 {
            target_floor.min(50_000)
        } else {
            // A 500-repository target cannot be supplied by the old fixed
            // 1,500-detail budget once covered/gated candidates are removed.
            // Keep the panel value as a lower bound, but make the budget
            // proportional to a realistic target (20 detail attempts per
            // successful repository). The actual admission rate still decides
            // whether the run is feasible.
            options.detail_budget.max(target_floor).min(50_000)
        };
        let mut gate = RepoGate::new(self.config.gate.clone())?;
        let search: &dyn RepoSearch = &*self.search;
        let completed = self.completed.take();
        let max_repos = u64::from(self.config.max_repos);
        let max_rounds = self.config.max_rounds;
        let state_path = self.config.state_path.clone();
        let shared_state_path = self.config.shared_state_path.clone();
        let mut engine = self.engine;
        drain_feedback(&mut engine, feedback.as_ref());
        let mut acceptor = acceptor;
        let metrics_before = search.metrics();
        let mut stats = DiscoveryStats {
            queries_total: u64::try_from(engine.query_count()).unwrap_or(u64::MAX),
            since_days: gate.config().since_days,
            owner_cap: gate.config().max_repos_per_owner,
            max_stars: gate.config().max_stars,
            max_forks: gate.config().max_forks,
            coverage_mode: match self.config.engine.coverage_mode {
                CoverageMode::TargetFirst => "target_first".to_owned(),
                CoverageMode::CoverageFirst => "coverage_first".to_owned(),
            },
            prefilter_mode: match self.config.engine.prefilter_mode {
                KeywordPrefilterMode::Shadow => "shadow".to_owned(),
                KeywordPrefilterMode::StrictAge => "strict_age".to_owned(),
            },
            ..DiscoveryStats::default()
        };
        let mut repos: Vec<DiscoveredRepo> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let mut stalled: u32 = 0;
        let mut low_yield_batches: u32 = 0;
        let mut last_replenish_round: u32 = 0;
        let mut rounds: u32 = 0;
        let mut max_observed_repo_id: Option<i64> = None;
        let started_at = Instant::now();
        let max_run_s = self.config.max_run_s;
        let discovery_deadline_reached =
            || max_run_s > 0 && started_at.elapsed().as_secs() >= max_run_s;
        let discovery_remaining = || {
            (max_run_s > 0)
                .then(|| Duration::from_secs(max_run_s).saturating_sub(started_at.elapsed()))
        };
        engine.set_context_signature(keyword_context_signature(
            &self.config,
            gate.config(),
            &options,
        ));

        let stop_reason = |discovered: u64| -> Option<String> {
            if target > 0
                && completed
                    .as_ref()
                    .is_some_and(|counter| counter() >= target)
            {
                return Some("target_reached".to_owned());
            }
            let accepted_now = accepted
                .as_ref()
                .map_or(discovered, |counter| counter.load(Ordering::Relaxed));
            if max_repos > 0 && accepted_now >= max_repos {
                return Some("max_repos_reached".to_owned());
            }
            None
        };
        let target_pending = |discovered: u64| {
            let done = completed.as_ref().map_or(0, |counter| counter());
            let admitted = accepted
                .as_ref()
                .map_or(discovered, |counter| counter.load(Ordering::Relaxed));
            (target > 0 && done < target) || (max_repos > 0 && admitted < max_repos)
        };

        tracing::info!(
            max_repos = self.config.max_repos,
            target_success = self.config.target_success,
            queries = engine.queries().len(),
            "keyword discovery started"
        );

        let mut terminal_reason = 'discovery: loop {
            if discovery_deadline_reached() {
                break 'discovery "run_deadline_reached".to_owned();
            }
            if max_rounds > 0 && rounds >= max_rounds {
                break 'discovery "max_rounds_reached".to_owned();
            }
            if let Some(reason) = stop_reason(stats.discovered) {
                break 'discovery reason;
            }
            rounds += 1;
            stats.rounds = u64::from(rounds);
            stats.queries_total = u64::try_from(engine.query_count()).unwrap_or(u64::MAX);
            engine.set_context_signature(keyword_context_signature(
                &self.config,
                gate.config(),
                &options,
            ));
            drain_feedback(&mut engine, feedback.as_ref());
            let batch = engine.next_batch();
            if batch.is_empty() {
                stats.blank_rounds += 1;
                if engine.has_cooling_queries() {
                    tracing::debug!("all eligible queries are cooling down");
                    continue;
                }
                let replenished = engine.replenish_with_context(
                    "query_pool_empty",
                    &[],
                    target_pending(stats.discovered),
                );
                if replenished.count > 0 {
                    stalled = 0;
                    engine.reset_stalled();
                    tracing::info!(
                        added = replenished.count,
                        generation = replenished.generation,
                        "query pool replenished"
                    );
                    continue;
                }
                if widen_engine_window(
                    &mut engine,
                    &mut gate,
                    self.config.engine.widen_step_days,
                    self.config.engine.max_since_days,
                ) {
                    stats.window_generation = engine.window_generation();
                    stats.since_days = gate.config().since_days;
                    seen.clear();
                    stalled = 0;
                    continue;
                }
                if engine.has_unrun_eligible_queries() {
                    stalled = 0;
                    engine.reset_stalled();
                    continue;
                }
                break 'discovery replenished.reason;
            }
            let mut round_progress = false;
            let mut batch_new = 0_u64;
            if let Some(reason) = stop_reason(stats.discovered) {
                break 'discovery reason;
            }
            let page_plans: Vec<(u32, u32)> = batch
                .iter()
                .map(|query| keyword_page_plan(&engine, query, &options))
                .collect();
            let mut prefetched_pages: Vec<Vec<(u32, Result<Vec<WidgetHit>, DiscoverError>)>> =
                (0..batch.len()).map(|_| Vec::new()).collect();
            let mut detail_cache: HashMap<String, Result<RepoMeta, DiscoverError>> = HashMap::new();
            if options.query_workers > 1 {
                let prefetch_future = prefetch_keyword_batch(
                    search,
                    &batch,
                    &page_plans,
                    &engine,
                    &options,
                    &gate,
                    &self.pre_admission_skip,
                    &mut seen,
                );
                let prefetch = match discovery_remaining() {
                    Some(remaining) => {
                        match tokio::time::timeout(remaining, prefetch_future).await {
                            Ok(prefetch) => prefetch,
                            Err(_) => {
                                for query in &batch {
                                    engine.record_run(query, 0);
                                }
                                break 'discovery "run_deadline_reached".to_owned();
                            }
                        }
                    }
                    None => prefetch_future.await,
                };
                let KeywordPrefetch { pages, details } = prefetch;
                prefetched_pages = pages;
                detail_cache = details;
            }
            for (query_index, query) in batch.into_iter().enumerate() {
                if discovery_deadline_reached() {
                    break 'discovery "run_deadline_reached".to_owned();
                }
                if let Some(reason) = stop_reason(stats.discovered) {
                    break 'discovery reason;
                }
                stats.queries_run += 1;
                let mut query_new: u64 = 0;
                let mut query_rejections: u64 = 0;
                let accepted_before = accepted
                    .as_ref()
                    .map_or(stats.admitted, |counter| counter.load(Ordering::Relaxed));
                let mut query_observed = false;
                let mut query_search_error = false;
                let (start_page, page_limit) = page_plans[query_index];
                let pages: Vec<u32> = (start_page..=page_limit).collect();
                let mut page_aborted = false;
                stats.widget_requests += u64::try_from(pages.len()).unwrap_or(u64::MAX);
                stats.requests += u64::try_from(pages.len()).unwrap_or(u64::MAX);
                let page_results = if options.query_workers > 1 {
                    std::mem::take(&mut prefetched_pages[query_index])
                } else {
                    let mut results = Vec::with_capacity(pages.len());
                    for page in pages {
                        let widget_query = WidgetQuery::new(query.as_str())
                            .page(page)
                            .size(options.page_size)
                            .sort_by_f(options.sort_by_f.clone())
                            .query_id(options.query_id);
                        let result = match discovery_remaining() {
                            Some(remaining) => {
                                match tokio::time::timeout(
                                    remaining,
                                    search.search_widget(&widget_query),
                                )
                                .await
                                {
                                    Ok(result) => result,
                                    Err(_) => {
                                        engine.record_run(&query, query_new);
                                        break 'discovery "run_deadline_reached".to_owned();
                                    }
                                }
                            }
                            None => search.search_widget(&widget_query).await,
                        };
                        results.push((page, result));
                    }
                    results
                };
                let mut last_page_with_hits = 0_u32;
                'pages: for (page, result) in page_results {
                    if discovery_deadline_reached() {
                        engine.record_run(&query, query_new);
                        break 'discovery "run_deadline_reached".to_owned();
                    }
                    if let Some(reason) = stop_reason(stats.discovered) {
                        engine.record_run(&query, query_new);
                        break 'discovery reason;
                    }
                    let hits = match result {
                        Ok(hits) => {
                            query_observed = true;
                            hits
                        }
                        Err(error) => {
                            query_search_error = true;
                            stats.errors += 1;
                            stats.widget_errors += 1;
                            record_search_error(&mut stats, &error);
                            tracing::warn!(
                                query = %query,
                                page,
                                error = %error,
                                "widget search failed"
                            );
                            continue;
                        }
                    };
                    if discovery_deadline_reached() {
                        engine.record_run(&query, query_new);
                        break 'discovery "run_deadline_reached".to_owned();
                    }
                    if hits.is_empty() {
                        break;
                    }
                    last_page_with_hits = page;
                    stats.hits += hits.len() as u64;
                    if let Some(max_id) = hits
                        .iter()
                        .filter(|hit| {
                            !hit.full_name.is_empty()
                                && widget_gate_reason(hit, gate.config()).is_none()
                                && !self
                                    .pre_admission_skip
                                    .contains(&hit.full_name.to_lowercase())
                        })
                        .filter_map(|hit| hit.repo_id)
                        .max()
                    {
                        max_observed_repo_id =
                            Some(max_observed_repo_id.map_or(max_id, |old| old.max(max_id)));
                    }
                    let candidate_id_floor =
                        keyword_repo_id_floor(max_observed_repo_id, gate.config().since_days);
                    if !observer(DiscoveryEvent::Progress(discovery_progress(
                        &stats,
                        accepted
                            .as_ref()
                            .map_or(stats.discovered, |counter| counter.load(Ordering::Relaxed)),
                        "widget",
                        "keyword",
                        &query,
                        page,
                        started_at,
                    ))) {
                        engine.record_run(&query, query_new);
                        break 'discovery "consumer_stopped".to_owned();
                    }
                    let cutoff = gate.cutoff();
                    let prefilter_margin = TimeDelta::seconds(
                        i64::try_from(self.config.engine.prefilter_safety_margin_secs)
                            .unwrap_or(i64::MAX),
                    );
                    let mut candidates: Vec<(String, bool)> = Vec::new();
                    let mut page_seen: HashSet<String> = HashSet::new();
                    for hit in hits {
                        if hit.full_name.is_empty() {
                            continue;
                        }
                        let age_would_drop = hit_age_is_older(&hit, cutoff, prefilter_margin);
                        let hit_key = hit.full_name.to_lowercase();
                        if seen.contains(&hit_key) || !page_seen.insert(hit_key.clone()) {
                            stats.duplicates += 1;
                            continue;
                        }
                        // The Python keyword loop drops clearly old ids before
                        // paying for `/repos/{owner}/{repo}`.  Keep that
                        // pruning independent of the age-shadow mode: Shadow
                        // is for uncertain `last_push_at` values, not for ids
                        // that are below the calibrated recent-id floor.
                        if hit
                            .repo_id
                            .is_none_or(|repo_id| repo_id < candidate_id_floor)
                        {
                            *stats
                                .prefiltered
                                .entry("repo_id_floor".to_owned())
                                .or_default() += 1;
                            continue;
                        }
                        if let Some(reason) = widget_gate_reason(&hit, gate.config()) {
                            *stats.prefiltered.entry(reason.to_owned()).or_default() += 1;
                            continue;
                        }
                        if self
                            .pre_admission_skip
                            .contains(&hit.full_name.to_lowercase())
                        {
                            // A terminal failure must not be re-emitted on
                            // every page/round.  The detail path marks it seen
                            // after a successful lookup; this pre-detail path
                            // has to do the same.
                            seen.insert(hit_key);
                            *stats
                                .prefiltered
                                .entry("terminal_failure".to_owned())
                                .or_default() += 1;
                            continue;
                        }
                        if age_would_drop {
                            match self.config.engine.prefilter_mode {
                                KeywordPrefilterMode::Shadow => {
                                    stats.shadow_age_would_drop =
                                        stats.shadow_age_would_drop.saturating_add(1);
                                }
                                KeywordPrefilterMode::StrictAge => {
                                    *stats
                                        .prefiltered
                                        .entry("older_than_window".to_owned())
                                        .or_default() += 1;
                                    continue;
                                }
                            }
                        }
                        candidates.push((hit.full_name, age_would_drop));
                    }
                    // Match the Python keyword loop's hard per-page cap.  The
                    // cap is applied after cheap gates so a page with many old
                    // or duplicate hits cannot consume a query's whole detail
                    // allowance.
                    if candidates.len() > 80 {
                        *stats
                            .prefiltered
                            .entry("candidate_cap".to_owned())
                            .or_default() += (candidates.len() - 80) as u64;
                        candidates.truncate(80);
                    }
                    if candidates.is_empty() {
                        continue;
                    }
                    if detail_budget > 0 && candidates.len() > detail_budget {
                        *stats
                            .prefiltered
                            .entry("detail_budget".to_owned())
                            .or_default() += (candidates.len() - detail_budget) as u64;
                        candidates.truncate(detail_budget);
                    } else if detail_budget == 0 {
                        *stats
                            .prefiltered
                            .entry("detail_budget".to_owned())
                            .or_default() += candidates.len() as u64;
                        candidates.clear();
                    }
                    if detail_budget > 0 {
                        detail_budget = detail_budget.saturating_sub(candidates.len());
                    }
                    if candidates.is_empty() {
                        continue;
                    }
                    let worker_limit = options.detail_workers.max(1).min(candidates.len());
                    let mut detail_futures = Vec::with_capacity(candidates.len());
                    for (full_name, age_would_drop) in candidates {
                        let cached = detail_cache.remove(&full_name.to_lowercase());
                        detail_futures.push(async move {
                            let result = match cached {
                                Some(result) => result,
                                None => search.repo_detail(&full_name).await,
                            };
                            (full_name, age_would_drop, result)
                        });
                    }
                    let details =
                        futures::stream::iter(detail_futures).buffer_unordered(worker_limit);
                    futures::pin_mut!(details);
                    loop {
                        let next = match discovery_remaining() {
                            Some(remaining) => {
                                match tokio::time::timeout(remaining, details.next()).await {
                                    Ok(next) => next,
                                    Err(_) => {
                                        engine.record_run(&query, query_new);
                                        break 'discovery "run_deadline_reached".to_owned();
                                    }
                                }
                            }
                            None => details.next().await,
                        };
                        let Some((full_name, age_would_drop, result)) = next else {
                            break;
                        };
                        if discovery_deadline_reached() {
                            engine.record_run(&query, query_new);
                            break 'discovery "run_deadline_reached".to_owned();
                        }
                        stats.detail_requests += 1;
                        stats.requests += 1;
                        if !observer(DiscoveryEvent::Progress(discovery_progress(
                            &stats,
                            accepted.as_ref().map_or(stats.discovered, |counter| {
                                counter.load(Ordering::Relaxed)
                            }),
                            "detail",
                            "keyword",
                            &query,
                            page,
                            started_at,
                        ))) {
                            engine.record_run(&query, query_new);
                            break 'discovery "consumer_stopped".to_owned();
                        }
                        let meta = match result {
                            Ok(meta) => meta,
                            Err(error) => {
                                stats.errors += 1;
                                stats.detail_errors += 1;
                                record_search_error(&mut stats, &error);
                                // A failed detail lookup is a per-run negative
                                // cache entry: repeating the same repository
                                // from another query only burns the global
                                // request budget.
                                seen.insert(full_name.to_lowercase());
                                if age_would_drop {
                                    stats.shadow_age_unchecked =
                                        stats.shadow_age_unchecked.saturating_add(1);
                                }
                                tracing::debug!(
                                    repo = %full_name,
                                    error = %error,
                                    "repository detail failed"
                                );
                                continue;
                            }
                        };
                        if meta.full_name.is_empty() {
                            record_gate_rejection(&mut stats, GateReason::InvalidName);
                            continue;
                        }
                        let detail_key = meta.full_name.to_lowercase();
                        if detail_key != full_name.to_lowercase() && seen.contains(&detail_key) {
                            stats.duplicates += 1;
                            continue;
                        }
                        seen.insert(full_name.to_lowercase());
                        seen.insert(detail_key);
                        let repo = repo_from_meta(&meta, KEYWORD_SOURCE, &query);
                        let gate_decision = gate.evaluate(&repo);
                        if age_would_drop {
                            match &gate_decision {
                                GateDecision::Reject(GateReason::TooOld) => {}
                                _ => {
                                    stats.shadow_age_false_drop =
                                        stats.shadow_age_false_drop.saturating_add(1);
                                }
                            }
                        }
                        match gate_decision {
                            GateDecision::Accept => {
                                let admission = acceptor.admit(&repo, &query, &mut stats).await;
                                match admission {
                                    RepoAdmission::Accept => {
                                        stats.discovered = stats.discovered.saturating_add(1);
                                        let before =
                                            accepted.as_ref().map_or(stats.admitted, |counter| {
                                                counter.load(Ordering::Relaxed)
                                            });
                                        let discovered = DiscoveredRepo {
                                            repo,
                                            query: query.clone(),
                                            source: KEYWORD_SOURCE.to_owned(),
                                        };
                                        let observed =
                                            observer(DiscoveryEvent::Repo(discovered.clone()));
                                        let admitted = accepted.as_ref().is_none_or(|counter| {
                                            counter.load(Ordering::Relaxed) > before
                                        });
                                        if admitted {
                                            let delta = if let Some(repo) = &accepted {
                                                repo.load(Ordering::Relaxed).saturating_sub(before)
                                            } else {
                                                1
                                            };
                                            query_new = query_new.saturating_add(delta);
                                            batch_new = batch_new.saturating_add(delta);
                                            round_progress = true;
                                            engine.add_context_repo(context_repo(&discovered.repo));
                                            repos.push(discovered);
                                            if let Some(counter) = &accepted {
                                                stats.admitted = counter.load(Ordering::Relaxed);
                                            } else {
                                                stats.admitted = stats.discovered;
                                            }
                                        } else {
                                            query_rejections = query_rejections.saturating_add(1);
                                        }
                                        if !observed {
                                            engine.record_run(&query, query_new);
                                            break 'discovery "consumer_stopped".to_owned();
                                        }
                                        if let Some(reason) = stop_reason(stats.discovered) {
                                            engine.record_run(&query, query_new);
                                            break 'discovery reason;
                                        }
                                    }
                                    RepoAdmission::DeferFallback => {}
                                    RepoAdmission::Reject => {
                                        query_rejections = query_rejections.saturating_add(1);
                                        engine.record_keyword_rejection(&query);
                                    }
                                }
                            }
                            GateDecision::Reject(reason) => {
                                query_rejections = query_rejections.saturating_add(1);
                                engine.record_keyword_rejection(&query);
                                record_gate_rejection(&mut stats, reason);
                            }
                        }
                        let abort_threshold = if query_new > 0 { 12 } else { 6 };
                        if query_rejections >= abort_threshold {
                            *stats
                                .prefiltered
                                .entry("query_abort_after_rejections".to_owned())
                                .or_default() += 1;
                            page_aborted = true;
                            break 'pages;
                        }
                    }
                }
                if let Some(counter) = &accepted {
                    query_new = counter
                        .load(Ordering::Relaxed)
                        .saturating_sub(accepted_before);
                }
                for _ in 0..query_new {
                    engine.record_keyword_accept(&query);
                }
                if query_observed {
                    engine.advance_page_cursor(
                        &query,
                        last_page_with_hits.saturating_add(1),
                        !page_aborted && last_page_with_hits < page_limit,
                        page_limit,
                    );
                    engine.record_run(&query, query_new);
                } else if query_search_error {
                    engine.record_error(&query);
                } else {
                    engine.record_run(&query, query_new);
                }
            }
            if round_progress {
                stalled = 0;
                engine.reset_stalled();
            } else {
                stats.blank_rounds += 1;
                stalled = stalled.saturating_add(1);
                engine.mark_stalled();
                if stalled >= engine.config().max_stalled_rounds {
                    let replenished = engine.replenish_with_context(
                        "stalled",
                        &[],
                        target_pending(stats.discovered),
                    );
                    if replenished.count > 0 {
                        stalled = 0;
                        engine.reset_stalled();
                        tracing::info!(
                            added = replenished.count,
                            generation = replenished.generation,
                            "stalled query pool replenished"
                        );
                    } else if widen_engine_window(
                        &mut engine,
                        &mut gate,
                        self.config.engine.widen_step_days,
                        self.config.engine.max_since_days,
                    ) {
                        stats.window_generation = engine.window_generation();
                        stats.since_days = gate.config().since_days;
                        seen.clear();
                        stalled = 0;
                        engine.reset_stalled();
                        continue;
                    } else if engine.has_unrun_eligible_queries() {
                        stalled = 0;
                        engine.reset_stalled();
                        continue;
                    } else {
                        break 'discovery replenished.reason;
                    }
                }
            }
            let low_yield_threshold = u64::from((engine.config().batch_size / 5).max(1) as u32);
            if batch_new < low_yield_threshold {
                low_yield_batches = low_yield_batches.saturating_add(1);
            } else {
                low_yield_batches = 0;
            }
            let should_replenish = target_pending(stats.discovered)
                && (low_yield_batches >= engine.config().replenish_low_yield_batches
                    || rounds.saturating_sub(last_replenish_round)
                        >= engine.config().replenish_interval_rounds);
            if should_replenish {
                let replenished = engine.replenish_with_context(
                    "low_yield",
                    &[],
                    target_pending(stats.discovered),
                );
                if replenished.count > 0 {
                    low_yield_batches = 0;
                    last_replenish_round = rounds;
                    stalled = 0;
                    engine.reset_stalled();
                    tracing::info!(
                        added = replenished.count,
                        generation = replenished.generation,
                        "low-yield query pool replenished"
                    );
                }
            }
            if let Err(error) = persist_engine(
                &engine,
                state_path.as_deref(),
                shared_state_path.as_deref(),
                "checkpoint",
            ) {
                tracing::warn!(error = %error, "failed to persist keyword engine state");
            }
        };

        if !matches!(
            terminal_reason.as_str(),
            "target_reached" | "max_repos_reached" | "consumer_stopped" | "run_deadline_reached"
        ) {
            for item in std::mem::take(&mut acceptor.deferred) {
                if stop_reason(stats.discovered).is_some() {
                    break;
                }
                stats.discovered = stats.discovered.saturating_add(1);
                let discovered = DiscoveredRepo {
                    repo: item.repo,
                    query: item.query,
                    source: KEYWORD_SOURCE.to_owned(),
                };
                engine.add_context_repo(context_repo(&discovered.repo));
                repos.push(discovered.clone());
                if !observer(DiscoveryEvent::Repo(discovered)) {
                    terminal_reason = "consumer_stopped".to_owned();
                    break;
                }
                if let Some(counter) = &accepted {
                    stats.admitted = counter.load(Ordering::Relaxed);
                }
            }
            if let Some(reason) = stop_reason(stats.discovered) {
                terminal_reason = reason;
            }
        }

        if self.config.engine.coverage_mode == CoverageMode::CoverageFirst
            && terminal_reason != "consumer_stopped"
            && terminal_reason != "run_deadline_reached"
        {
            let budget = u64::from(self.config.engine.coverage_budget_queries);
            let mut cooling_rounds = 0_u32;
            let coverage_reason = 'coverage: loop {
                if discovery_deadline_reached() {
                    break "run_deadline_reached".to_owned();
                }
                if engine.coverage_pending() == 0 {
                    break "coverage_complete".to_owned();
                }
                if stats.coverage_queries >= budget {
                    break "coverage_budget_exhausted".to_owned();
                }
                let batch = engine.next_coverage_batch(self.config.engine.batch_size);
                if batch.is_empty() {
                    if engine.has_cooling_queries() && cooling_rounds < 64 {
                        cooling_rounds = cooling_rounds.saturating_add(1);
                        continue;
                    }
                    break if engine.coverage_failed() > 0 {
                        "coverage_complete_with_failures".to_owned()
                    } else {
                        "coverage_no_eligible".to_owned()
                    };
                }
                cooling_rounds = 0;
                for query in batch {
                    if discovery_deadline_reached() {
                        break 'coverage "run_deadline_reached".to_owned();
                    }
                    if stats.coverage_queries >= budget {
                        break 'coverage "coverage_budget_exhausted".to_owned();
                    }
                    stats.queries_run += 1;
                    stats.coverage_queries += 1;
                    let page_limit = self
                        .config
                        .engine
                        .coverage_pages_per_query
                        .min(options.pages)
                        .max(1);
                    let mut observed = false;
                    for page in 1..=page_limit {
                        if discovery_deadline_reached() {
                            break 'coverage "run_deadline_reached".to_owned();
                        }
                        let widget_query = WidgetQuery::new(query.as_str())
                            .page(page)
                            .size(options.page_size)
                            .sort_by_f(options.sort_by_f.clone())
                            .query_id(options.query_id);
                        stats.widget_requests += 1;
                        stats.requests += 1;
                        match search.search_widget(&widget_query).await {
                            Ok(hits) => {
                                observed = true;
                                stats.hits += hits.len() as u64;
                                if hits.is_empty() {
                                    break;
                                }
                            }
                            Err(error) => {
                                stats.errors += 1;
                                stats.widget_errors += 1;
                                record_search_error(&mut stats, &error);
                                if !observed {
                                    engine.record_error(&query);
                                }
                                break;
                            }
                        }
                        if discovery_deadline_reached() {
                            break 'coverage "run_deadline_reached".to_owned();
                        }
                        if !observer(DiscoveryEvent::Progress(discovery_progress(
                            &stats,
                            stats.admitted,
                            "coverage",
                            "keyword",
                            &query,
                            page,
                            started_at,
                        ))) {
                            terminal_reason = "consumer_stopped".to_owned();
                            break 'coverage "consumer_stopped".to_owned();
                        }
                    }
                    if observed {
                        engine.record_run(&query, 0);
                    }
                }
                if let Err(error) = persist_engine(
                    &engine,
                    state_path.as_deref(),
                    shared_state_path.as_deref(),
                    "coverage",
                ) {
                    tracing::warn!(error = %error, "failed to persist coverage state");
                }
            };
            stats.coverage_terminal_reason = coverage_reason;
        }

        engine.set_terminal(terminal_reason.clone());
        let metrics = search.metrics().delta_from(metrics_before);
        stats.http_requests = metrics.requests;
        stats.retries = metrics.retries;
        stats.waits = metrics.waits;
        stats.wait_seconds = metrics.wait_seconds;
        stats.rate_limit_waits = metrics.rate_limit_waits;
        stats.rate_limit_wait_seconds = metrics.rate_limit_wait_seconds;
        stats.generation = engine.generation();
        stats.replenish_rounds = engine.replenish_rounds_used();
        stats.queries_total = u64::try_from(engine.query_count()).unwrap_or(u64::MAX);
        stats.window_generation = engine.window_generation();
        stats.since_days = gate.config().since_days;
        stats.owner_cap = gate.config().max_repos_per_owner;
        stats.max_stars = gate.config().max_stars;
        stats.max_forks = gate.config().max_forks;
        stats.coverage_pending = engine.coverage_pending() as u64;
        stats.coverage_failed = engine.coverage_failed() as u64;
        stats.coverage_complete = engine.coverage_complete();
        stats.context_epoch = engine.scheduler().context_epoch;
        stats.terminal_reason.clone_from(&terminal_reason);
        drain_feedback(&mut engine, feedback.as_ref());
        stats.admitted = accepted
            .as_ref()
            .map_or(stats.discovered, |counter| counter.load(Ordering::Relaxed));
        let _ = observer(DiscoveryEvent::Progress(discovery_progress(
            &stats,
            stats.admitted,
            "done",
            "keyword",
            "",
            0,
            started_at,
        )));
        let engine_summary = engine.summary();
        persist_engine(
            &engine,
            state_path.as_deref(),
            shared_state_path.as_deref(),
            "final",
        )?;
        tracing::info!(
            discovered = stats.discovered,
            gated = stats.gated,
            requests = stats.requests,
            blank_rounds = stats.blank_rounds,
            terminal_reason = %terminal_reason,
            "keyword discovery finished"
        );
        Ok(DiscoveryOutcome {
            repos,
            stats,
            engine: engine_summary,
        })
    }

    async fn run_auto_with_observer<F>(
        self,
        observer: &mut F,
        acceptor: RepoAcceptor,
        accepted: Option<Arc<AtomicU64>>,
        feedback: Option<Arc<Mutex<Receiver<QueryFeedback>>>>,
    ) -> Result<DiscoveryOutcome, DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        if self.config.target_success > 0 && self.completed.is_none() {
            return Err(DiscoverError::InvalidConfig(
                "target_success requires a completed-repository counter callback".to_owned(),
            ));
        }
        let options = self.config.search.normalized()?;
        let gate = RepoGate::new(self.config.gate.clone())?;
        let Discoverer {
            search,
            config,
            engine,
            completed,
            code_search: _,
            accepted: _,
            pre_admission_skip,
            feedback: _,
        } = self;
        let search: &dyn RepoSearch = &*search;
        let target = u64::from(config.target_success);
        let max_repos = u64::from(config.max_repos);
        let target_floor = usize::try_from(config.target_success.max(config.max_repos))
            .unwrap_or(usize::MAX)
            .saturating_mul(20)
            .max(1);
        let auto_detail_budget = if options.detail_budget == 0 {
            target_floor.min(50_000)
        } else {
            options.detail_budget.max(target_floor).min(50_000)
        };
        let mut run = AutoRun {
            search,
            config: &config,
            options,
            engine,
            gate,
            stats: DiscoveryStats::default(),
            repos: Vec::new(),
            seen: HashSet::new(),
            seen_ids: HashSet::new(),
            seen_owners: HashSet::new(),
            completed,
            accepted,
            detail_budget: auto_detail_budget,
            started_at: Instant::now(),
            target,
            max_repos,
            context_repos: Vec::new(),
            owner_deferred: Vec::new(),
            popularity_deferred: Vec::new(),
            acceptor,
            supply_level: 0,
            prefix_offset: 0,
            feedback,
            pre_admission_skip,
            max_observed_repo_id: None,
        };
        run.stats.queries_total = u64::try_from(run.engine.query_count()).unwrap_or(u64::MAX);
        run.stats.admitted = run.admitted_count();
        run.stats.since_days = run.gate.config().since_days;
        run.stats.owner_cap = run.gate.config().max_repos_per_owner;
        run.stats.max_stars = run.gate.config().max_stars;
        run.stats.max_forks = run.gate.config().max_forks;
        run.engine.set_context_signature(keyword_context_signature(
            &config,
            run.gate.config(),
            &run.options,
        ));
        for channel in &config.auto.channels {
            run.stats
                .channel_yields
                .entry(channel.as_str().to_owned())
                .or_insert(0);
        }
        run.run(observer).await
    }
}

struct DeferredRepo {
    repo: RepoInfo,
    query: String,
    channel: String,
}

struct AutoRun<'a> {
    search: &'a dyn RepoSearch,
    config: &'a DiscoveryConfig,
    options: SearchOptions,
    engine: KeywordEngine,
    gate: RepoGate,
    stats: DiscoveryStats,
    repos: Vec<DiscoveredRepo>,
    seen: HashSet<String>,
    seen_ids: HashSet<i64>,
    seen_owners: HashSet<String>,
    completed: Option<CompletedCounter>,
    accepted: Option<Arc<AtomicU64>>,
    detail_budget: usize,
    started_at: Instant,
    target: u64,
    max_repos: u64,
    context_repos: Vec<ContextRepo>,
    owner_deferred: Vec<DeferredRepo>,
    popularity_deferred: Vec<DeferredRepo>,
    acceptor: RepoAcceptor,
    supply_level: u32,
    prefix_offset: usize,
    feedback: Option<Arc<Mutex<Receiver<QueryFeedback>>>>,
    pre_admission_skip: HashSet<String>,
    max_observed_repo_id: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default)]
struct PageActivity {
    accepted: u64,
    hits: u64,
    stop: bool,
    observed: bool,
}

impl AutoRun<'_> {
    async fn run<F>(&mut self, observer: &mut F) -> Result<DiscoveryOutcome, DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let metrics_before = self.search.metrics();
        let mut channels = self.config.auto.channels.clone();
        if self.config.mode == DiscoveryMode::RangeId {
            channels.retain(|channel| *channel == DiscoveryChannel::Range);
        }
        let mut spent: BTreeMap<String, (u32, u32, u32, u32)> = BTreeMap::new();
        let mut zero_streak = 0_u32;
        let mut terminal_reason = 'auto: loop {
            if let Some(reason) = self.stop_reason() {
                break 'auto reason;
            }
            let mut progressed = false;
            for channel in channels.iter().copied() {
                let signature = (
                    self.gate.config().since_days,
                    self.gate.config().max_stars,
                    self.gate.config().max_forks,
                    self.gate.config().max_repos_per_owner,
                );
                if channel.one_shot() && spent.get(channel.as_str()).copied() == Some(signature) {
                    continue;
                }
                spent.insert(channel.as_str().to_owned(), signature);
                let before = self.stats.discovered;
                self.emit_progress(observer, "channel", channel.as_str(), "", 0);
                match channel {
                    DiscoveryChannel::Recent => {
                        let queries = if self.config.auto.recent_queries.is_empty() {
                            AutoConfig::default().recent_queries
                        } else {
                            self.config.auto.recent_queries.clone()
                        };
                        self.run_widget_queries(
                            observer,
                            RECENT_SOURCE,
                            &queries,
                            self.config.auto.recent_pages,
                            false,
                        )
                        .await?;
                        self.run_recent_users(observer).await?;
                    }
                    DiscoveryChannel::LiveWidget => {
                        let queries = if self.config.auto.live_queries.is_empty() {
                            AutoConfig::default().live_queries
                        } else {
                            self.config.auto.live_queries.clone()
                        };
                        self.run_widget_queries(
                            observer,
                            LIVE_WIDGET_SOURCE,
                            &queries,
                            self.config.auto.live_pages,
                            true,
                        )
                        .await?;
                    }
                    DiscoveryChannel::LiveRepoIds => {
                        let ids = sample_ids(
                            self.config.auto.repo_id_start,
                            self.config.auto.repo_id_end,
                            usize::try_from(self.config.auto.repo_id_sample).unwrap_or(usize::MAX),
                            self.config.auto.repo_id_seed,
                        );
                        self.run_repo_ids(observer, LIVE_REPO_ID_SOURCE, &ids)
                            .await?;
                    }
                    DiscoveryChannel::Range => {
                        let ids = range_ids(
                            self.config.auto.repo_id_start,
                            self.config.auto.repo_id_end,
                            self.config.auto.repo_id_cursor,
                            &self.config.auto.repo_id_direction,
                            usize::try_from(self.config.auto.repo_id_sample).unwrap_or(usize::MAX),
                        );
                        self.run_repo_ids(observer, RANGE_SOURCE, &ids).await?;
                    }
                    DiscoveryChannel::Keyword => {
                        let _ = self
                            .run_keyword_channel(
                                observer,
                                Some(self.config.auto.keyword_max_queries),
                            )
                            .await?;
                    }
                }
                if let Some(reason) = self.stop_reason() {
                    break 'auto reason;
                }
                let gained = self.stats.discovered.saturating_sub(before);
                if gained > 0 {
                    zero_streak = 0;
                    progressed = true;
                } else {
                    zero_streak = zero_streak.saturating_add(1);
                }
                if zero_streak >= 2 {
                    zero_streak = 0;
                    if self.relax_supply(observer).await? {
                        progressed = true;
                        break;
                    }
                    break 'auto "discovery_supply_exhausted".to_owned();
                }
            }
            if !progressed {
                if self.relax_supply(observer).await? {
                    continue;
                }
                break 'auto "discovery_supply_exhausted".to_owned();
            }
        };

        if !matches!(
            terminal_reason.as_str(),
            "target_reached" | "max_repos_reached" | "consumer_stopped"
        ) {
            for item in std::mem::take(&mut self.acceptor.deferred) {
                if self.stop_reason().is_some() {
                    break;
                }
                if !self.accept_repo(item.repo, item.query, &item.channel, observer) {
                    terminal_reason = "consumer_stopped".to_owned();
                    break;
                }
            }
            if let Some(reason) = self.stop_reason() {
                terminal_reason = reason;
            }
        }
        self.engine.set_terminal(terminal_reason.clone());
        let metrics = self.search.metrics().delta_from(metrics_before);
        self.stats.http_requests = metrics.requests;
        self.stats.retries = metrics.retries;
        self.stats.waits = metrics.waits;
        self.stats.wait_seconds = metrics.wait_seconds;
        self.stats.rate_limit_waits = metrics.rate_limit_waits;
        self.stats.rate_limit_wait_seconds = metrics.rate_limit_wait_seconds;
        self.stats.generation = self.engine.generation();
        self.stats.replenish_rounds = self.engine.replenish_rounds_used();
        self.stats.queries_total = u64::try_from(self.engine.query_count()).unwrap_or(u64::MAX);
        self.stats.window_generation = self.engine.window_generation();
        self.stats.since_days = self.gate.config().since_days;
        self.stats.owner_cap = self.gate.config().max_repos_per_owner;
        self.stats.max_stars = self.gate.config().max_stars;
        self.stats.max_forks = self.gate.config().max_forks;
        self.stats.relax_level = self.supply_level;
        self.stats.terminal_reason.clone_from(&terminal_reason);
        self.stats.admitted = self.admitted_count();
        self.emit_progress(observer, "done", "auto", "", 0);
        let engine_summary = self.engine.summary();
        persist_engine(
            &self.engine,
            self.config.state_path.as_deref(),
            self.config.shared_state_path.as_deref(),
            "auto-final",
        )?;
        Ok(DiscoveryOutcome {
            repos: std::mem::take(&mut self.repos),
            stats: self.stats.clone(),
            engine: engine_summary,
        })
    }

    fn stop_reason(&self) -> Option<String> {
        if self
            .completed
            .as_ref()
            .is_some_and(|counter| self.target > 0 && counter() >= self.target)
        {
            return Some("target_reached".to_owned());
        }
        let accepted = self
            .accepted
            .as_ref()
            .map_or(self.stats.discovered, |counter| {
                counter.load(Ordering::Relaxed)
            });
        if self.max_repos > 0 && accepted >= self.max_repos {
            return Some("max_repos_reached".to_owned());
        }
        None
    }

    fn admitted_count(&self) -> u64 {
        self.accepted
            .as_ref()
            .map_or(self.stats.discovered, |counter| {
                counter.load(Ordering::Relaxed)
            })
    }

    fn target_pending(&self) -> bool {
        let completed = self.completed.as_ref().map_or(0, |counter| counter());
        (self.target > 0 && completed < self.target)
            || (self.max_repos > 0 && self.admitted_count() < self.max_repos)
    }

    fn emit_progress<F>(
        &mut self,
        observer: &mut F,
        stage: &str,
        channel: &str,
        query: &str,
        page: u32,
    ) where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        self.stats.queries_total = u64::try_from(self.engine.query_count()).unwrap_or(u64::MAX);
        self.stats.admitted = self.admitted_count();
        let _ = observer(DiscoveryEvent::Progress(discovery_progress(
            &self.stats,
            self.stats.admitted,
            stage,
            channel,
            query,
            page,
            self.started_at,
        )));
    }

    fn record_error(&mut self, error: &DiscoverError) {
        self.stats.errors += 1;
        record_search_error(&mut self.stats, error);
    }

    fn accept_repo<F>(
        &mut self,
        repo: RepoInfo,
        query: String,
        channel: &str,
        observer: &mut F,
    ) -> bool
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        if channel == KEYWORD_SOURCE {
            self.engine.record_keyword_accept(&query);
        }
        self.stats.discovered += 1;
        if self.accepted.is_none() {
            self.stats.admitted = self.stats.discovered;
        }
        *self
            .stats
            .channel_yields
            .entry(channel.to_owned())
            .or_insert(0) += 1;
        self.engine.add_context_repo(context_repo(&repo));
        self.context_repos.push(context_repo(&repo));
        let excess = self.context_repos.len().saturating_sub(300);
        if excess > 0 {
            self.context_repos.drain(0..excess);
        }
        let discovered = DiscoveredRepo {
            repo,
            query,
            source: channel.to_owned(),
        };
        self.repos.push(discovered.clone());
        if self.accepted.is_some() {
            self.stats.admitted = self.admitted_count();
        }
        observer(DiscoveryEvent::Repo(discovered)) && self.stop_reason().is_none()
    }

    async fn install_meta<F>(
        &mut self,
        meta: RepoMeta,
        query: String,
        channel: &str,
        observer: &mut F,
    ) -> bool
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        if meta.full_name.is_empty() {
            record_gate_rejection(&mut self.stats, GateReason::InvalidName);
            return true;
        }
        let repo = repo_from_meta(&meta, channel, &query);
        match self.gate.evaluate(&repo) {
            GateDecision::Accept => {
                match self.acceptor.admit(&repo, &query, &mut self.stats).await {
                    RepoAdmission::Accept => self.accept_repo(repo, query, channel, observer),
                    RepoAdmission::DeferFallback | RepoAdmission::Reject => true,
                }
            }
            GateDecision::Reject(reason) => {
                if reason == GateReason::TooOld {
                    self.seen.remove(&repo.full_name.to_lowercase());
                }
                record_gate_rejection(&mut self.stats, reason);
                let deferred = DeferredRepo {
                    repo,
                    query,
                    channel: channel.to_owned(),
                };
                match reason {
                    GateReason::OwnerCap => {
                        if self.owner_deferred.len() < 4_000 {
                            self.owner_deferred.push(deferred);
                        }
                    }
                    GateReason::TooManyStars | GateReason::TooManyForks
                        if self.popularity_deferred.len() < 5_000 =>
                    {
                        self.popularity_deferred.push(deferred);
                    }
                    _ => {}
                }
                true
            }
        }
    }

    async fn run_recent_users<F>(&mut self, observer: &mut F) -> Result<(), DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        if !self.config.auto.recent_user_expansion {
            return Ok(());
        }
        let explicit = !self.config.auto.recent_prefixes.is_empty();
        let total = if explicit {
            self.config.auto.recent_prefixes.len()
        } else {
            36_usize.pow(3)
        };
        if self.prefix_offset >= total {
            return Ok(());
        }
        let batch_size = self.config.auto.recent_prefix_batch.max(1);
        for _ in 0..self.config.auto.recent_prefix_batches.max(1) {
            if self.stop_reason().is_some() || self.prefix_offset >= total {
                break;
            }
            for _ in 0..batch_size {
                if self.stop_reason().is_some() || self.prefix_offset >= total {
                    break;
                }
                let prefix = if explicit {
                    self.config.auto.recent_prefixes[self.prefix_offset].clone()
                } else {
                    user_prefix(self.prefix_offset)
                };
                self.prefix_offset += 1;
                self.stats.requests += 1;
                let users = match self
                    .search
                    .search_users(&prefix, 1, self.config.auto.recent_user_page_size)
                    .await
                {
                    Ok(users) => users,
                    Err(error) => {
                        self.record_error(&error);
                        continue;
                    }
                };
                for user in users {
                    if user.login.is_empty()
                        || user.public_repos == 0
                        || !self.seen_owners.insert(user.login.to_lowercase())
                    {
                        continue;
                    }
                    if parse_timestamp(&user.updated_at)
                        .is_some_and(|updated| updated < self.gate.cutoff())
                    {
                        continue;
                    }
                    self.stats.requests += 1;
                    let repos = match self
                        .search
                        .list_owner_repos(&user.login, 1, self.config.auto.recent_user_page_size)
                        .await
                    {
                        Ok(repos) => repos,
                        Err(error) => {
                            self.record_error(&error);
                            continue;
                        }
                    };
                    for meta in repos {
                        if let Some(created) = parse_timestamp(&meta.created_at)
                            && created < self.gate.cutoff()
                        {
                            break;
                        }
                        if meta.full_name.is_empty()
                            || !self.seen.insert(meta.full_name.to_lowercase())
                        {
                            continue;
                        }
                        if !self
                            .install_meta(meta, prefix.clone(), RECENT_SOURCE, observer)
                            .await
                        {
                            return Ok(());
                        }
                        if self.stop_reason().is_some() {
                            return Ok(());
                        }
                    }
                }
            }
            self.emit_progress(observer, "user_prefix", RECENT_SOURCE, "", 0);
        }
        Ok(())
    }

    async fn run_widget_queries<F>(
        &mut self,
        observer: &mut F,
        channel: &str,
        queries: &[String],
        pages: u32,
        apply_id_floor: bool,
    ) -> Result<(), DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let page_limit = pages.clamp(1, 2);
        'queries: for query in queries {
            if self.stop_reason().is_some() {
                break;
            }
            self.stats.queries_run += 1;
            for page in 1..=page_limit {
                if self.stop_reason().is_some() {
                    break 'queries;
                }
                self.stats.widget_requests += 1;
                self.stats.requests += 1;
                let widget_query = WidgetQuery::new(query.as_str())
                    .page(page)
                    .size(self.options.page_size)
                    .sort_by_f(self.options.sort_by_f.clone())
                    .query_id(self.options.query_id);
                let hits = match self.search.search_widget(&widget_query).await {
                    Ok(hits) => hits,
                    Err(error) => {
                        self.stats.widget_errors += 1;
                        self.record_error(&error);
                        break;
                    }
                };
                if hits.is_empty() {
                    // An empty page does not prove the next page is empty;
                    // this matches Python's per-page continue semantics.
                    continue;
                }
                self.stats.hits += hits.len() as u64;
                self.emit_progress(observer, "widget", channel, query, page);
                let mut candidates = Vec::new();
                let mut page_seen: HashSet<String> = HashSet::new();
                for hit in hits {
                    if hit.full_name.is_empty() {
                        continue;
                    }
                    if apply_id_floor
                        && hit
                            .repo_id
                            .is_some_and(|id| id < self.config.auto.repo_id_floor)
                    {
                        continue;
                    }
                    let key = hit.full_name.to_lowercase();
                    if self.seen.contains(&key) || !page_seen.insert(key) {
                        self.stats.duplicates += 1;
                        continue;
                    }
                    candidates.push(hit.full_name);
                }
                candidates.truncate(80);
                if candidates.len() > self.detail_budget {
                    *self
                        .stats
                        .prefiltered
                        .entry("detail_budget".to_owned())
                        .or_default() += (candidates.len() - self.detail_budget) as u64;
                    candidates.truncate(self.detail_budget);
                }
                self.detail_budget = self.detail_budget.saturating_sub(candidates.len());
                let search = self.search;
                let detail_futures = candidates.into_iter().map(|full_name| async move {
                    let result = search.repo_detail(&full_name).await;
                    (full_name, result)
                });
                let mut details = futures::stream::iter(detail_futures)
                    .buffered(self.options.detail_workers.max(1));
                while let Some((full_name, result)) = details.next().await {
                    self.stats.detail_requests += 1;
                    self.stats.requests += 1;
                    self.emit_progress(observer, "detail", channel, query, page);
                    let meta = match result {
                        Ok(meta) => meta,
                        Err(error) => {
                            self.stats.detail_errors += 1;
                            self.record_error(&error);
                            continue;
                        }
                    };
                    let detail_key = meta.full_name.to_lowercase();
                    if detail_key != full_name.to_lowercase() && self.seen.contains(&detail_key) {
                        self.stats.duplicates += 1;
                        continue;
                    }
                    self.seen.insert(full_name.to_lowercase());
                    self.seen.insert(detail_key);
                    if !self
                        .install_meta(meta, query.clone(), channel, observer)
                        .await
                    {
                        break;
                    }
                    if self.stop_reason().is_some() {
                        break;
                    }
                }
                if self.stop_reason().is_some() {
                    break 'queries;
                }
            }
        }
        Ok(())
    }

    async fn run_repo_ids<F>(
        &mut self,
        observer: &mut F,
        channel: &str,
        ids: &[i64],
    ) -> Result<(), DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let search = self.search;
        let workers = self.config.auto.repo_id_workers.max(1);
        let take = ids.len().min(self.detail_budget);
        if take < ids.len() {
            *self
                .stats
                .prefiltered
                .entry("detail_budget".to_owned())
                .or_default() += (ids.len() - take) as u64;
        }
        self.detail_budget = self.detail_budget.saturating_sub(take);
        let futures = ids.iter().copied().take(take).map(|repo_id| async move {
            let result = search.repo_detail_id(repo_id).await;
            (repo_id, result)
        });
        let mut details = futures::stream::iter(futures).buffered(workers);
        while let Some((repo_id, result)) = details.next().await {
            if self.stop_reason().is_some() {
                break;
            }
            self.stats.detail_requests += 1;
            self.stats.requests += 1;
            self.emit_progress(observer, "detail", channel, &repo_id.to_string(), 1);
            let meta = match result {
                Ok(meta) => meta,
                Err(error) => {
                    self.stats.detail_errors += 1;
                    self.record_error(&error);
                    continue;
                }
            };
            let full_name = meta.full_name.to_lowercase();
            if !self.seen_ids.insert(repo_id) || !self.seen.insert(full_name.clone()) {
                self.stats.duplicates += 1;
                continue;
            }
            let query = format!("{channel}:{repo_id}");
            if !self.install_meta(meta, query, channel, observer).await {
                break;
            }
            if !self.seen.contains(&full_name) {
                self.seen_ids.remove(&repo_id);
            }
        }
        Ok(())
    }

    async fn run_keyword_channel<F>(
        &mut self,
        observer: &mut F,
        max_queries: Option<usize>,
    ) -> Result<String, DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let mut query_budget = max_queries.unwrap_or(usize::MAX);
        let mut stalled = 0_u32;
        while query_budget > 0 {
            if let Some(reason) = self.stop_reason() {
                return Ok(reason);
            }
            self.stats.rounds += 1;
            drain_feedback(&mut self.engine, self.feedback.as_ref());
            let batch = self.engine.next_batch();
            if batch.is_empty() {
                if self.engine.has_cooling_queries() {
                    continue;
                }
                let replenished = self.engine.replenish_with_context(
                    "query_pool_empty",
                    &[],
                    self.target_pending(),
                );
                if replenished.count > 0 {
                    continue;
                }
                if widen_engine_window(
                    &mut self.engine,
                    &mut self.gate,
                    self.config.engine.widen_step_days,
                    self.config.engine.max_since_days,
                ) {
                    self.stats.window_generation = self.engine.window_generation();
                    self.stats.since_days = self.gate.config().since_days;
                    stalled = 0;
                    continue;
                }
                if self.engine.has_unrun_eligible_queries() {
                    stalled = 0;
                    self.engine.reset_stalled();
                    continue;
                }
                return Ok(if replenished.reason == "auto_replenish_disabled" {
                    "replenish_disabled".to_owned()
                } else {
                    replenished.reason
                });
            }
            let mut batch_accepted = 0_u64;
            for query in batch {
                if query_budget == 0 || self.stop_reason().is_some() {
                    break;
                }
                query_budget -= 1;
                self.stats.queries_run += 1;
                let pages = self
                    .options
                    .pages
                    .min(self.engine.suggest_pages(&query, self.options.pages))
                    .max(1);
                let start_page = self.engine.page_cursor(&query, pages);
                let end_page = pages;
                let mut last_page_with_hits = 0_u32;
                let mut query_new = 0_u64;
                let mut query_observed = false;
                let mut query_error = false;
                for page in start_page..=end_page {
                    let activity = self.process_keyword_page(observer, &query, page).await?;
                    query_new += activity.accepted;
                    batch_accepted += activity.accepted;
                    query_observed |= activity.observed;
                    query_error |= !activity.observed;
                    if activity.hits > 0 {
                        last_page_with_hits = page;
                    }
                    if activity.stop || self.stop_reason().is_some() {
                        break;
                    }
                }
                if query_observed {
                    self.engine.advance_page_cursor(
                        &query,
                        last_page_with_hits.saturating_add(1),
                        last_page_with_hits < end_page,
                        pages,
                    );
                    self.engine.record_run(&query, query_new);
                } else if query_error {
                    self.engine.record_error(&query);
                }
                if self.stop_reason().is_some() {
                    return Ok(self
                        .stop_reason()
                        .unwrap_or_else(|| "target_reached".to_owned()));
                }
                if query_budget == 0 {
                    break;
                }
            }
            if batch_accepted > 0 {
                stalled = 0;
                self.engine.reset_stalled();
                continue;
            }
            stalled = stalled.saturating_add(1);
            self.engine.mark_stalled();
            if stalled < self.engine.config().max_stalled_rounds {
                continue;
            }
            let replenished =
                self.engine
                    .replenish_with_context("stalled", &[], self.target_pending());
            if replenished.count > 0 {
                stalled = 0;
                self.engine.reset_stalled();
                continue;
            }
            if widen_engine_window(
                &mut self.engine,
                &mut self.gate,
                self.config.engine.widen_step_days,
                self.config.engine.max_since_days,
            ) {
                self.stats.window_generation = self.engine.window_generation();
                self.stats.since_days = self.gate.config().since_days;
                stalled = 0;
                self.engine.reset_stalled();
                continue;
            }
            if self.engine.has_unrun_eligible_queries() {
                stalled = 0;
                self.engine.reset_stalled();
                continue;
            }
            return Ok(replenished.reason);
        }
        Ok("keyword_query_budget_exhausted".to_owned())
    }

    async fn process_keyword_page<F>(
        &mut self,
        observer: &mut F,
        query: &str,
        page: u32,
    ) -> Result<PageActivity, DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let widget_query = WidgetQuery::new(query)
            .page(page)
            .size(self.options.page_size)
            .sort_by_f(self.options.sort_by_f.clone())
            .query_id(self.options.query_id);
        self.stats.widget_requests += 1;
        self.stats.requests += 1;
        let hits = match self.search.search_widget(&widget_query).await {
            Ok(hits) => hits,
            Err(error) => {
                self.stats.widget_errors += 1;
                self.record_error(&error);
                return Ok(PageActivity {
                    stop: false,
                    ..PageActivity::default()
                });
            }
        };
        if hits.is_empty() {
            return Ok(PageActivity {
                observed: true,
                ..PageActivity::default()
            });
        }
        self.stats.hits += hits.len() as u64;
        self.emit_progress(observer, "widget", "keyword", query, page);
        let mut activity = PageActivity {
            hits: hits.len() as u64,
            observed: true,
            ..PageActivity::default()
        };
        let observed_max_id = hits
            .iter()
            .filter(|hit| {
                !hit.full_name.is_empty()
                    && widget_gate_reason(hit, self.gate.config()).is_none()
                    && !self
                        .pre_admission_skip
                        .contains(&hit.full_name.to_lowercase())
            })
            .filter_map(|hit| hit.repo_id)
            .max();
        if let Some(max_id) = observed_max_id {
            self.max_observed_repo_id = Some(
                self.max_observed_repo_id
                    .map_or(max_id, |previous| previous.max(max_id)),
            );
        }
        let candidate_id_floor =
            keyword_repo_id_floor(self.max_observed_repo_id, self.gate.config().since_days);
        let cutoff = self.gate.cutoff();
        let prefilter_margin = TimeDelta::seconds(
            i64::try_from(self.config.engine.prefilter_safety_margin_secs).unwrap_or(i64::MAX),
        );
        let mut candidates = Vec::new();
        let mut page_seen: HashSet<String> = HashSet::new();
        for hit in hits {
            if hit.full_name.is_empty() {
                continue;
            }
            let key = hit.full_name.to_lowercase();
            if self.seen.contains(&key) || !page_seen.insert(key.clone()) {
                self.stats.duplicates += 1;
                continue;
            }
            if hit
                .repo_id
                .is_none_or(|repo_id| repo_id < candidate_id_floor)
            {
                *self
                    .stats
                    .prefiltered
                    .entry("repo_id_floor".to_owned())
                    .or_default() += 1;
                continue;
            }
            if let Some(reason) = widget_gate_reason(&hit, self.gate.config()) {
                *self.stats.prefiltered.entry(reason.to_owned()).or_default() += 1;
                continue;
            }
            if self.pre_admission_skip.contains(&key) {
                self.seen.insert(key);
                *self
                    .stats
                    .prefiltered
                    .entry("terminal_failure".to_owned())
                    .or_default() += 1;
                continue;
            }
            let age_would_drop = hit_age_is_older(&hit, cutoff, prefilter_margin);
            if age_would_drop {
                match self.config.engine.prefilter_mode {
                    KeywordPrefilterMode::Shadow => {
                        self.stats.shadow_age_would_drop =
                            self.stats.shadow_age_would_drop.saturating_add(1);
                    }
                    KeywordPrefilterMode::StrictAge => {
                        *self
                            .stats
                            .prefiltered
                            .entry("older_than_window".to_owned())
                            .or_default() += 1;
                        continue;
                    }
                }
            }
            candidates.push(hit.full_name);
        }
        candidates.truncate(80);
        if self.detail_budget != usize::MAX && candidates.len() > self.detail_budget {
            *self
                .stats
                .prefiltered
                .entry("detail_budget".to_owned())
                .or_default() += (candidates.len() - self.detail_budget) as u64;
            candidates.truncate(self.detail_budget);
        }
        if self.detail_budget != usize::MAX {
            self.detail_budget = self.detail_budget.saturating_sub(candidates.len());
        }
        let search = self.search;
        let detail_futures = candidates.into_iter().map(|full_name| async move {
            let result = search.repo_detail(&full_name).await;
            (full_name, result)
        });
        let mut details =
            futures::stream::iter(detail_futures).buffered(self.options.detail_workers.max(1));
        while let Some((full_name, result)) = details.next().await {
            self.stats.detail_requests += 1;
            self.stats.requests += 1;
            self.emit_progress(observer, "detail", "keyword", query, page);
            let meta = match result {
                Ok(meta) => meta,
                Err(error) => {
                    self.stats.detail_errors += 1;
                    self.record_error(&error);
                    continue;
                }
            };
            let detail_key = meta.full_name.to_lowercase();
            if detail_key != full_name.to_lowercase() && self.seen.contains(&detail_key) {
                self.stats.duplicates += 1;
                continue;
            }
            self.seen.insert(full_name.to_lowercase());
            self.seen.insert(detail_key);
            let before = self.stats.discovered;
            if !self
                .install_meta(meta, query.to_owned(), KEYWORD_SOURCE, observer)
                .await
            {
                activity.stop = true;
                break;
            }
            activity.accepted += self.stats.discovered.saturating_sub(before);
            if self.stop_reason().is_some() {
                activity.stop = true;
                break;
            }
        }
        Ok(activity)
    }

    async fn relax_supply<F>(&mut self, observer: &mut F) -> Result<bool, DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        if !self.config.auto.supply.enabled {
            return Ok(false);
        }
        let current_owner_cap = self.gate.config().max_repos_per_owner;
        if let Some(value) = self
            .config
            .auto
            .supply
            .owner_cap_ladder
            .iter()
            .copied()
            .find(|value| *value > current_owner_cap)
        {
            self.gate.raise_owner_cap(value);
            self.supply_level = self.supply_level.saturating_add(1);
            self.stats.owner_cap = value;
            self.replay_deferred(observer, true, false).await?;
            self.emit_progress(observer, "supply_relaxed", "owner_cap", "", 0);
            return Ok(true);
        }
        let max_stars = self.gate.config().max_stars;
        let max_forks = self.gate.config().max_forks;
        if let Some(value) = self
            .config
            .auto
            .supply
            .popularity_ladder
            .iter()
            .copied()
            .find(|value| *value > max_stars || *value > max_forks)
        {
            self.gate.relax_popularity(value, value);
            self.supply_level = self.supply_level.saturating_add(1);
            self.stats.max_stars = value;
            self.stats.max_forks = value;
            self.replay_deferred(observer, false, true).await?;
            self.emit_progress(observer, "supply_relaxed", "popularity", "", 0);
            return Ok(true);
        }
        let target = self.gate.widen_window(
            self.config.auto.supply.widen_step_days,
            self.config.auto.supply.max_since_days,
        );
        if target > 0 {
            self.engine.revive_window_queries();
            self.supply_level = self.supply_level.saturating_add(1);
            self.stats.window_generation = self.engine.window_generation();
            self.stats.since_days = target;
            self.emit_progress(observer, "supply_relaxed", "window", "", 0);
            return Ok(true);
        }
        Ok(false)
    }

    async fn replay_deferred<F>(
        &mut self,
        observer: &mut F,
        owner: bool,
        popularity: bool,
    ) -> Result<(), DiscoverError>
    where
        F: FnMut(DiscoveryEvent) -> bool,
    {
        let pending = if owner {
            std::mem::take(&mut self.owner_deferred)
        } else if popularity {
            std::mem::take(&mut self.popularity_deferred)
        } else {
            Vec::new()
        };
        for item in pending {
            if self.stop_reason().is_some() {
                break;
            }
            match self.gate.evaluate(&item.repo) {
                GateDecision::Accept => {
                    let admission = self
                        .acceptor
                        .admit(&item.repo, &item.query, &mut self.stats)
                        .await;
                    if matches!(admission, RepoAdmission::Accept)
                        && !self.accept_repo(item.repo, item.query, &item.channel, observer)
                    {
                        break;
                    }
                }
                GateDecision::Reject(reason) => {
                    record_gate_rejection(&mut self.stats, reason);
                    if reason == GateReason::OwnerCap {
                        self.owner_deferred.push(item);
                    } else if matches!(reason, GateReason::TooManyStars | GateReason::TooManyForks)
                    {
                        self.popularity_deferred.push(item);
                    }
                }
            }
        }
        Ok(())
    }
}

fn user_prefix(index: usize) -> String {
    const ALPHABET: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let a = index / (36 * 36);
    let b = (index / 36) % 36;
    let c = index % 36;
    format!(
        "{}{}{}",
        ALPHABET[a % 36] as char,
        ALPHABET[b % 36] as char,
        ALPHABET[c % 36] as char
    )
}

fn sample_ids(start: u64, end: u64, count: usize, seed: u64) -> Vec<i64> {
    if end <= start || count == 0 {
        return Vec::new();
    }
    let span = end - start;
    let count = (count as u64).min(span) as usize;
    let mut state = seed.max(1);
    let mut seen = HashSet::new();
    let mut values = Vec::with_capacity(count);
    let mut attempts = 0_u64;
    while values.len() < count && attempts < span.saturating_mul(4).max(64) {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let value = start + state % span;
        if seen.insert(value) {
            values.push(i64::try_from(value).unwrap_or(i64::MAX));
        }
        attempts += 1;
    }
    values
}

fn range_ids(start: u64, end: u64, cursor: u64, direction: &str, count: usize) -> Vec<i64> {
    if end <= start || count == 0 {
        return Vec::new();
    }
    if direction == "asc" {
        let begin = cursor.max(start).min(end);
        (begin..end)
            .take(count)
            .filter_map(|value| i64::try_from(value).ok())
            .collect()
    } else {
        let high = if (start..end).contains(&cursor) {
            cursor.saturating_add(1)
        } else {
            end
        };
        (0..count)
            .filter_map(|offset| high.checked_sub(1 + offset as u64))
            .filter(|value| *value >= start)
            .filter_map(|value| i64::try_from(value).ok())
            .collect()
    }
}

fn discovery_progress(
    stats: &DiscoveryStats,
    admitted: u64,
    stage: &str,
    channel: &str,
    query: &str,
    page: u32,
    started_at: Instant,
) -> DiscoveryProgress {
    DiscoveryProgress {
        stage: stage.to_owned(),
        channel: channel.to_owned(),
        query: query.to_owned(),
        page,
        rounds: stats.rounds,
        queries_run: stats.queries_run,
        queries: stats.queries_total,
        requests: stats.requests,
        hits: stats.hits,
        discovered: admitted,
        gated: stats.gated,
        errors: stats.errors,
        elapsed_s: started_at.elapsed().as_secs_f64(),
        since_days: stats.since_days,
        relax_level: stats.relax_level,
        terminal_reason: stats.terminal_reason.clone(),
    }
}

fn context_repo(repo: &RepoInfo) -> ContextRepo {
    ContextRepo {
        full_name: repo.full_name.clone(),
        name: repo
            .full_name
            .split_once('/')
            .map_or_else(|| repo.full_name.clone(), |(_, name)| name.to_owned()),
        description: repo
            .metadata_str("description")
            .unwrap_or_default()
            .to_owned(),
        topics: repo
            .metadata
            .get("topics")
            .map(|value| match value {
                Value::Array(items) => items
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(","),
                Value::String(text) => text.clone(),
                _ => String::new(),
            })
            .unwrap_or_default(),
    }
}

fn repo_from_meta(meta: &RepoMeta, source: &str, query: &str) -> RepoInfo {
    let mut repo = meta.to_repo_info(source);
    for key in [
        "description",
        "topics",
        "path_with_namespace",
        "empty_repository",
        "emptyRepository",
        "metadata_missing",
        "query",
    ] {
        if let Some(value) = meta.raw.get(key) {
            repo.metadata.insert(key.to_owned(), value.clone());
        }
    }
    repo.metadata.insert(
        "discovery_query".to_owned(),
        Value::String(query.to_owned()),
    );
    repo
}

fn persist_engine(
    engine: &KeywordEngine,
    run_snapshot: Option<&std::path::Path>,
    shared_state: Option<&std::path::Path>,
    phase: &str,
) -> Result<(), DiscoverError> {
    if let Some(path) = run_snapshot {
        engine.save_to(path)?;
    }
    if let Some(path) = shared_state {
        if let Err(error) = engine.save_to(path) {
            tracing::warn!(
                path = %path.display(),
                phase,
                error = %error,
                "shared keyword engine state could not be updated"
            );
        }
    }
    Ok(())
}

fn widen_engine_window(
    engine: &mut KeywordEngine,
    gate: &mut RepoGate,
    step_days: u32,
    max_since_days: u32,
) -> bool {
    if !engine.config().window_widening {
        return false;
    }
    let target = gate.widen_window(step_days, max_since_days);
    if target == 0 {
        return false;
    }
    engine.revive_window_queries();
    true
}

#[derive(Default)]
struct KeywordPrefetch {
    pages: Vec<Vec<(u32, Result<Vec<WidgetHit>, DiscoverError>)>>,
    details: HashMap<String, Result<RepoMeta, DiscoverError>>,
}

fn keyword_page_plan(engine: &KeywordEngine, query: &str, options: &SearchOptions) -> (u32, u32) {
    let page_budget = if engine.config().coverage_mode == CoverageMode::CoverageFirst
        && engine.is_cold_query(query)
    {
        engine.config().coverage_pages_per_query.min(options.pages)
    } else {
        options.pages
    };
    let page_limit = page_budget
        .min(engine.suggest_pages(query, options.pages))
        .max(1);
    (engine.page_cursor(query, page_limit), page_limit)
}

async fn prefetch_keyword_batch(
    search: &dyn RepoSearch,
    batch: &[String],
    plans: &[(u32, u32)],
    engine: &KeywordEngine,
    options: &SearchOptions,
    gate: &RepoGate,
    pre_admission_skip: &HashSet<String>,
    seen: &mut HashSet<String>,
) -> KeywordPrefetch {
    let mut page_specs = Vec::new();
    for (query_index, (_start_page, page_limit)) in plans.iter().enumerate() {
        for page in plans[query_index].0..=*page_limit {
            page_specs.push((query_index, page));
        }
    }

    let page_futures = page_specs.iter().copied().map(|(query_index, page)| {
        let query = batch[query_index].clone();
        let sort_by_f = options.sort_by_f.clone();
        async move {
            let widget_query = WidgetQuery::new(query.as_str())
                .page(page)
                .size(options.page_size)
                .sort_by_f(sort_by_f)
                .query_id(options.query_id);
            let result = search.search_widget(&widget_query).await;
            (query_index, page, result)
        }
    });
    let fetched = futures::stream::iter(page_futures)
        .buffered(options.query_workers.max(1).saturating_mul(2).min(8))
        .collect::<Vec<_>>()
        .await;

    let mut pages: Vec<Vec<(u32, Result<Vec<WidgetHit>, DiscoverError>)>> =
        (0..batch.len()).map(|_| Vec::new()).collect();
    for (query_index, page, result) in fetched {
        pages[query_index].push((page, result));
    }

    let cutoff = gate.cutoff();
    let prefilter_margin = TimeDelta::seconds(
        i64::try_from(engine.config().prefilter_safety_margin_secs).unwrap_or(i64::MAX),
    );
    let observed_max_id = pages
        .iter()
        .flat_map(|items| items.iter())
        .filter_map(|(_page, result)| result.as_ref().ok())
        .flat_map(|hits| hits.iter())
        .filter(|hit| {
            !hit.full_name.is_empty()
                && widget_gate_reason(hit, gate.config()).is_none()
                && !pre_admission_skip.contains(&hit.full_name.to_lowercase())
        })
        .filter_map(|hit| hit.repo_id)
        .max();
    let candidate_id_floor = keyword_repo_id_floor(observed_max_id, gate.config().since_days);
    let mut claimed: HashSet<String> = HashSet::new();
    let mut candidates: Vec<(String, bool)> = Vec::new();
    for (query_index, _) in batch.iter().enumerate() {
        for (_page, result) in &pages[query_index] {
            let Ok(hits) = result else {
                continue;
            };
            let mut page_seen: HashSet<String> = HashSet::new();
            let mut page_candidates: Vec<(String, bool)> = Vec::new();
            for hit in hits {
                if hit.full_name.is_empty() {
                    continue;
                }
                let age_would_drop = hit_age_is_older(hit, cutoff, prefilter_margin);
                let hit_key = hit.full_name.to_lowercase();
                if seen.contains(&hit_key)
                    || !page_seen.insert(hit_key.clone())
                    || !claimed.insert(hit_key.clone())
                {
                    continue;
                }
                if hit
                    .repo_id
                    .is_none_or(|repo_id| repo_id < candidate_id_floor)
                {
                    claimed.remove(&hit.full_name.to_lowercase());
                    continue;
                }
                if widget_gate_reason(hit, gate.config()).is_some() {
                    claimed.remove(&hit.full_name.to_lowercase());
                    continue;
                }
                if pre_admission_skip.contains(&hit.full_name.to_lowercase()) {
                    seen.insert(hit_key);
                    claimed.remove(&hit.full_name.to_lowercase());
                    continue;
                }
                if age_would_drop
                    && engine.config().prefilter_mode == KeywordPrefilterMode::StrictAge
                {
                    claimed.remove(&hit.full_name.to_lowercase());
                    continue;
                }
                page_candidates.push((hit.full_name.clone(), age_would_drop));
            }
            page_candidates.truncate(80);
            candidates.extend(page_candidates);
        }
    }

    // Keep prefetch speculative and bounded. Waiting for every candidate in a
    // batch turns the first admission into a full detail barrier, which is
    // worse than serial discovery on the slow Gitee detail path.
    let speculative = options
        .detail_workers
        .max(1)
        .saturating_mul(options.query_workers.max(1));
    let max_candidates = if options.detail_budget == 0 {
        speculative
    } else {
        speculative.min(options.detail_budget)
    };
    candidates.truncate(max_candidates);
    let detail_futures = candidates.into_iter().map(|(full_name, age_would_drop)| {
        let key = full_name.to_lowercase();
        async move {
            let result = search.repo_detail(&full_name).await;
            (key, age_would_drop, result)
        }
    });
    let mut details =
        futures::stream::iter(detail_futures).buffer_unordered(options.detail_workers.max(1));
    let mut detail_cache = HashMap::new();
    while let Some((key, _age_would_drop, result)) = details.next().await {
        detail_cache.insert(key, result);
    }

    KeywordPrefetch {
        pages,
        details: detail_cache,
    }
}

fn keyword_context_signature(
    config: &DiscoveryConfig,
    gate: &GateConfig,
    options: &SearchOptions,
) -> String {
    let payload = format!(
        "gitee|scan={}|mode={:?}|gate={:?}|relevance={:?}|prefilter={:?}|search=pages:{};size:{};sort:{};query_id:{}|manual_exempt={}",
        config.scan_mode,
        config.mode,
        gate,
        config.relevance,
        config.code_prefilter,
        options.pages,
        options.page_size,
        options.sort_by_f,
        options.query_id,
        config.relevance_manual_exempt
    );
    format!("fnv1a64:{:016x}", fnv1a64(payload.as_bytes()))
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn record_gate_rejection(stats: &mut DiscoveryStats, reason: GateReason) {
    stats.gated += 1;
    *stats
        .gated_by_reason
        .entry(reason.as_str().to_owned())
        .or_default() += 1;
    if reason == GateReason::OwnerCap {
        stats.owner_capped += 1;
    }
}

fn hit_age_is_older(
    hit: &WidgetHit,
    cutoff: chrono::DateTime<chrono::Utc>,
    margin: TimeDelta,
) -> bool {
    crate::gate::parse_timestamp(&hit.last_push_at).is_some_and(|pushed| pushed < cutoff - margin)
}

fn keyword_repo_id_floor(max_observed_id: Option<i64>, since_days: u32) -> i64 {
    if since_days > 30 {
        // Keep the Python-compatible static floor for long windows.  The
        // dynamic slope is only meaningful for recent windows; disabling the
        // floor here would silently reintroduce the old-candidate flood.
        return KEYWORD_REPO_ID_FLOOR;
    }
    let days = i64::from(since_days.max(1));
    // A 20% margin makes the estimate conservative: a wrong-but-newer floor
    // only costs a few details, while a too-low floor defeats the pruning.
    let estimated_span = KEYWORD_IDS_PER_DAY
        .saturating_mul(days.saturating_add(1))
        .saturating_mul(12)
        / 10;
    max_observed_id.map_or(KEYWORD_REPO_ID_FLOOR, |max_id| {
        KEYWORD_REPO_ID_FLOOR.max(max_id.saturating_sub(estimated_span))
    })
}

fn widget_gate_reason<'a>(hit: &WidgetHit, gate: &'a GateConfig) -> Option<&'a str> {
    if hit.stars > u64::from(gate.max_stars) {
        return Some("widget_stars");
    }
    if hit.forks > u64::from(gate.max_forks) {
        return Some("widget_forks");
    }
    if gate.only_fork && !hit.is_fork {
        return Some("widget_not_fork");
    }
    if hit.is_fork && !gate.allow_fork && !gate.only_fork {
        return Some("widget_fork");
    }
    None
}

fn record_search_error(stats: &mut DiscoveryStats, error: &DiscoverError) {
    if error.is_rate_limited() {
        stats.rate_limited += 1;
    }
    if error.is_not_found() {
        stats.not_found += 1;
    }
}
