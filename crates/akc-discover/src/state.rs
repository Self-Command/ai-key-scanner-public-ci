//! Persistent keyword-engine state (`keyword-engine.json`).
//!
//! The state mirrors 0.3.0's `KeywordEngine.save()` payload exactly: the query
//! list, per-query feedback statistics, query provenance, the scheduler cursor
//! and the replenishment bookkeeping. Keeping this type separate from the
//! scheduler makes the on-disk contract explicit and testable.
//!
//! A missing file loads as the default (fresh) state, matching the 0.3.0
//! behavior of starting a new feedback pool. A present but unreadable or
//! malformed file is an error rather than a silent reset.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use serde::{Deserialize, Serialize};

use crate::DiscoverError;
use crate::engine::QueryStat;
use crate::query::ContextRepo;

/// Default state file name written next to `events.jsonl` by the pipeline.
pub const DEFAULT_ENGINE_STATE_FILE: &str = "keyword-engine.json";

/// Structured failure observed after a query produced a repository.
///
/// The scheduler only uses the family-level timeout/TLS members for circuit
/// breaking; the remaining variants are retained for reporting and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedbackFailureKind {
    /// Git clone/fetch exceeded the configured wall-clock timeout.
    CloneTimeout,
    /// TLS/early-EOF/disconnect while cloning.
    CloneTls,
    /// Other network/transport failure while cloning.
    CloneNetwork,
    /// Repository or requested ref does not exist.
    CloneRef,
    /// Authentication/authorization failure.
    CloneAuth,
    /// Any other clone failure.
    CloneOther,
    /// Kingfisher exceeded its own timeout.
    KingfisherTimeout,
    /// Kingfisher failed without a timeout.
    KingfisherError,
    /// A scan result was only partial.
    Partial,
    /// The repository scan panicked.
    Panic,
    /// The queue item was skipped before clone because its family was blocked.
    SkippedFamilyCircuit,
}

/// Bucket of the latest terminal validation state for one finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationBucket {
    /// Authentication/capability proved valid, with or without quota.
    Valid,
    /// The probe proved the key invalid/forbidden.
    Invalid,
    /// The probe could not establish a terminal verdict.
    Unverifiable,
}

/// Latest validation state for one `(run_id, finding_id)`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FindingValidationState {
    /// Monotonic validation generation that produced this bucket.
    pub generation: u64,
    /// Latest terminal bucket.
    pub bucket: Option<ValidationBucket>,
}

/// One replenishment history entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplenishEvent {
    /// Local timestamp of the replenishment round.
    pub at: String,
    /// Why replenishment was requested (`stalled`, `query_pool_empty`, ...).
    pub reason: String,
    /// Number of added queries.
    pub count: u64,
    /// Packs that contributed the additions.
    pub packs: Vec<String>,
    /// Engine generation after the round.
    pub generation: u64,
    /// Replenishment round number after the round.
    pub round: u32,
}

/// Provenance of one query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueryMeta {
    /// Source family (`builtin`, `custom`, `seed`, `compat`, `env`, `mutation`).
    pub source: String,
    /// Pack name (`builtin`, `custom`, `seed`, `compat`, `env`, `mutation`).
    pub pack: String,
    /// Replenishment generation that introduced the query; 0 for initial packs.
    pub generation: u64,
}

/// Coverage state of one query in the current discovery context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageStatus {
    /// No successful observation in the current context yet.
    #[default]
    Unseen,
    /// At least one successful observation in the current context.
    Seen,
    /// Exhausted the search-error budget without a successful observation.
    Failed,
}

/// Per-query scheduler evidence for the current discovery context.
///
/// This is deliberately separate from [`QueryStat`] so the legacy `stats`
/// object keeps its exact 0.3.0 shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueryContextStat {
    /// Successful search observations in this context.
    pub observed: u32,
    /// Observations that produced at least one newly admitted repository.
    pub success: u32,
    /// Newly admitted repositories attributed to this query.
    pub hits: u64,
    /// Consecutive zero-new-repository observations.
    pub zero_streak: u32,
    /// Consecutive search errors.
    pub error_streak: u32,
    /// Last scheduling round that selected this query.
    pub last_attempt_round: u64,
    /// Last scheduling round with a successful search response.
    pub last_observed_round: u64,
    /// Error or cooldown round before which the query is ineligible.
    pub retry_after_round: u64,
    /// Coverage state in this context.
    pub coverage: CoverageStatus,
    /// Repository scans attributed to this query.
    pub scan_attempts: u32,
    /// Survivors found by those scans.
    pub scan_survivors: u64,
    /// Scans that failed before producing a trustworthy survivor count.
    pub scan_failures: u32,
    /// Latest validated findings (including invalid/unverifiable).
    pub validation_done: u32,
    /// Latest validated findings whose bucket is valid.
    pub valid: u32,
    /// Latest validated findings whose bucket is invalid.
    pub invalid: u32,
    /// Latest validated findings whose bucket is unverifiable.
    pub unverifiable: u32,
    /// Latest valid findings with a non-empty quota signal.
    pub high_value: u32,
    /// Consecutive family timeouts.
    pub timeout_streak: u32,
    /// Last round in which this query was selected by any scheduler path.
    pub last_selected_round: u64,
    /// Query-level cooldown boundary independent of the legacy `QueryStat`.
    pub cooldown_until_round: u64,
    /// A replenished/recovered query must be probed.
    pub probe_due: bool,
    /// Bounded history of structured failures.
    pub failure_window: Vec<FeedbackFailureKind>,
}

/// Version-2 scheduler state stored alongside the legacy query statistics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerState {
    /// Scheduler schema version.
    pub schema: u32,
    /// Monotonic state revision used for recovery diagnostics.
    pub revision: u64,
    /// Monotonic scheduling round.
    pub round: u64,
    /// Stable hash of the current supply/filter context.
    pub context_signature: String,
    /// Context generation, incremented whenever the supplied filters change.
    pub context_epoch: u64,
    /// Local timestamp when the current context started.
    pub context_started_at: String,
    /// Per-query evidence for the current context.
    pub queries: BTreeMap<String, QueryContextStat>,
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self {
            schema: 2,
            revision: 0,
            round: 0,
            context_signature: String::new(),
            context_epoch: 0,
            context_started_at: String::new(),
            queries: BTreeMap::new(),
        }
    }
}

/// Persistent state of one query-intent cluster.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClusterState {
    /// Stable `(provider, intent)` key.
    pub cluster_key: String,
    /// Canonical provider name or term fallback.
    pub provider: String,
    /// Normalized intent family.
    pub intent: String,
    /// Query used for the first cold attempt.
    pub representative: String,
    /// All query spellings in this cluster.
    pub variants: Vec<String>,
    /// Variants currently participating in scheduling.
    pub active_variants: Vec<String>,
    /// Whether a current-context cold attempt completed.
    pub cold_attempted: bool,
    /// Total attempts.
    pub attempts: u32,
    /// Attempts with at least one new repository.
    pub successes: u32,
    /// New repositories attributed to the cluster.
    pub unique_new: u64,
    /// Raw widget hits seen.
    pub raw_hits: u64,
    /// Consecutive zero-new-repository attempts.
    pub zero_streak: u32,
    /// Last attempt round.
    pub last_attempt_round: u64,
    /// Last success round.
    pub last_success_round: u64,
    /// Soft cooldown boundary.
    pub cooldown_until_round: u64,
    /// Replenishment generation that introduced the cluster.
    pub added_generation: u64,
}

/// Persistent per-variant statistics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VariantState {
    /// Query text.
    pub query: String,
    /// Parent cluster.
    pub cluster_key: String,
    /// Attempts.
    pub attempts: u32,
    /// Attempts with a new repository.
    pub successes: u32,
    /// New repositories.
    pub unique_new: u64,
    /// Raw hits.
    pub raw_hits: u64,
    /// Consecutive zero-new attempts.
    pub zero_streak: u32,
    /// Last attempt round.
    pub last_attempt_round: u64,
    /// Soft cooldown boundary.
    pub cooldown_until_round: u64,
    /// Replenishment added this variant and wants a probe.
    pub probe_due: bool,
}

/// Provider-level attempt counter used for cold round-robin.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderStat {
    /// Attempts attributed to this provider.
    pub attempts: u64,
}

/// Cluster-level scheduler state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerV3State {
    /// Schema version.
    pub schema: u32,
    /// Cluster normalizer version.
    pub normalizer_version: u32,
    /// Providers.
    pub providers: BTreeMap<String, ProviderStat>,
    /// Clusters by key.
    pub clusters: BTreeMap<String, ClusterState>,
    /// Variants by query text.
    pub variants: BTreeMap<String, VariantState>,
    /// Last selected cluster keys, newest last.
    pub selection_window: Vec<String>,
}

impl Default for SchedulerV3State {
    fn default() -> Self {
        Self {
            schema: 3,
            normalizer_version: 2,
            providers: BTreeMap::new(),
            clusters: BTreeMap::new(),
            variants: BTreeMap::new(),
            selection_window: Vec::new(),
        }
    }
}

/// Persistent state needed by the balanced word scheduler.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FamilyState {
    /// Deterministic family key.
    pub family_key: String,
    /// Round before which admission is blocked.
    pub blocked_until_round: u64,
    /// Last structured failure round.
    pub last_failure_round: u64,
    /// Last recovery probe round.
    pub last_probe_round: u64,
    /// A blocked family is eligible for exactly one recovery probe.
    pub probe_due: bool,
    /// Lifetime admissions, for reporting and cap diagnostics.
    pub admitted_count: u64,
    /// Bounded structured failure ring.
    pub failure_window: Vec<FeedbackFailureKind>,
}

/// Balanced word scheduler state (schema 4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SchedulerV4State {
    /// Scheduler schema version.
    pub schema: u32,
    /// Monotonic scheduling round.
    pub round: u64,
    /// Context signature copied from scheduler_v2 for self-contained recovery.
    pub context_signature: String,
    /// Context generation copied from scheduler_v2.
    pub context_epoch: u64,
    /// Recent selected query texts, newest last.
    pub selection_window: Vec<String>,
    /// Persistent family circuit state.
    pub families: BTreeMap<String, FamilyState>,
}

impl Default for SchedulerV4State {
    fn default() -> Self {
        Self {
            schema: 4,
            round: 0,
            context_signature: String::new(),
            context_epoch: 0,
            selection_window: Vec::new(),
            families: BTreeMap::new(),
        }
    }
}

/// Durable feedback cursor and validation projection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackState {
    /// Last complete JSONL event id.
    pub last_event_id: String,
    /// Bounded idempotency set; older ids may be pruned after the cursor is
    /// durable.
    pub applied_event_ids: Vec<String>,
    /// Last byte offset containing a complete newline-terminated event.
    pub last_complete_offset: u64,
    /// Monotonic feedback revision for CAS diagnostics.
    pub revision: u64,
    /// Latest validation bucket by `run_id:finding_id`.
    pub finding_states: BTreeMap<String, FindingValidationState>,
}

/// Serde shape of `keyword-engine.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineState {
    /// Query pool in scheduling order.
    pub queries: Vec<String>,
    /// Per-query feedback statistics.
    pub stats: BTreeMap<String, QueryStat>,
    /// Per-query provenance.
    pub query_meta: BTreeMap<String, QueryMeta>,
    /// Scheduler cursor retained for 0.3.0 file compatibility.
    pub cursor: usize,
    /// Replenishment generation.
    pub generation: u64,
    /// Replenishment rounds consumed.
    pub replenish_rounds_used: u32,
    /// Most recent replenishment events, at most 100 entries.
    pub replenish_history: Vec<ReplenishEvent>,
    /// Consecutive rounds without a discovery.
    pub stalled_rounds: u32,
    /// Set when the query pool is exhausted or a stop condition is recorded.
    pub terminal_reason: String,
    /// Widening generation of the engine state.
    pub window_generation: u32,
    /// Bounded accepted-repository context used for replenishment.
    pub context_repos: Vec<ContextRepo>,
    /// Version-2 scheduler evidence. Missing on legacy files.
    pub scheduler_v2: SchedulerState,
    /// Version-3 cluster scheduler. Missing on older files.
    pub scheduler_v3: SchedulerV3State,
    /// Balanced word scheduler. Missing on older files.
    pub scheduler_v4: SchedulerV4State,
    /// Durable feedback cursors and latest validation state.
    pub feedback: FeedbackState,
}

impl EngineState {
    /// Load `path`, returning the default state when the file does not exist.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, DiscoverError> {
        let path = path.as_ref();
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(DiscoverError::StateRead {
                    path: path.display().to_string(),
                    source: error,
                });
            }
        };
        serde_json::from_slice(&bytes).map_err(|source| DiscoverError::StateDecode {
            path: path.display().to_string(),
            source,
        })
    }

    /// Write the state atomically (`<name>.tmp` then rename).
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), DiscoverError> {
        let path = path.as_ref();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|source| DiscoverError::StateWrite {
                path: path.display().to_string(),
                source,
            })?;
        }
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(DEFAULT_ENGINE_STATE_FILE);
        let lock_path = path.with_file_name(format!("{file_name}.lock"));
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&lock_path)
            .map_err(|source| DiscoverError::StateWrite {
                path: lock_path.display().to_string(),
                source,
            })?;
        lock.lock_exclusive()
            .map_err(|source| DiscoverError::StateWrite {
                path: lock_path.display().to_string(),
                source,
            })?;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let temp: PathBuf =
            path.with_file_name(format!("{file_name}.{}.{nonce}.tmp", std::process::id()));
        let payload = serde_json::to_vec_pretty(self).map_err(DiscoverError::StateEncode)?;
        std::fs::write(&temp, payload).map_err(|source| DiscoverError::StateWrite {
            path: temp.display().to_string(),
            source,
        })?;
        std::fs::rename(&temp, path).map_err(|source| DiscoverError::StateWrite {
            path: path.display().to_string(),
            source,
        })?;
        Ok(())
    }

    /// Serialize the state as pretty JSON.
    pub fn to_json_pretty(&self) -> Result<String, DiscoverError> {
        serde_json::to_string_pretty(self).map_err(DiscoverError::StateEncode)
    }

    /// Parse state from JSON.
    pub fn from_json(text: &str) -> Result<Self, DiscoverError> {
        serde_json::from_str(text).map_err(|source| DiscoverError::StateDecode {
            path: "<memory>".to_owned(),
            source,
        })
    }
}

/// Aggregate counters reported next to a discovery run.
///
/// The numbers are derived from [`EngineState`] and the effective engine
/// configuration; they have no feedback effect.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineSummary {
    /// Queries currently in the pool.
    pub queries: usize,
    /// Queries that have run at least once.
    pub seen_queries: u64,
    /// Total query executions.
    pub total_runs: u64,
    /// Total new repositories reported by queries.
    pub total_hits: u64,
    /// Queries currently in the barren state.
    pub barren: u64,
    /// Queries with at least one run and no stop condition.
    pub active: u64,
    /// Queries currently cooling down.
    pub cooldown: u64,
    /// Queries excluded for low validation quality.
    pub low_quality: u64,
    /// Queries disabled by configuration.
    pub disabled: u64,
    /// Replenishment generation.
    pub generation: u64,
    /// Replenishment rounds consumed.
    pub replenish_rounds: u32,
    /// Consecutive stalled rounds.
    pub stalled_rounds: u32,
    /// Terminal reason, when the pool ended.
    pub terminal_reason: String,
    /// Scheduling round at the end of the run.
    pub scheduler_round: u64,
    /// Current context generation.
    pub context_epoch: u64,
    /// Queries with at least one observation in the current context.
    pub context_seen: u64,
    /// Queries still unseen in the current context.
    pub context_unseen: u64,
    /// Queries that exhausted their search-error budget.
    pub context_failed: u64,
    /// Whether every enabled query has a current-context observation or failure.
    pub coverage_complete: bool,
    /// Largest current-context scheduling gap.
    pub fairness_max_gap: u64,
    /// Expected fairness window in scheduling rounds.
    pub fair_window_rounds: u64,
    /// Number of query-intent clusters.
    pub clusters_total: u64,
    /// Clusters whose cold attempt completed.
    pub clusters_attempted: u64,
    /// Clusters still awaiting a cold attempt.
    pub clusters_cold_remaining: u64,
    /// Largest current-context cluster gap.
    pub cluster_fairness_max_gap: u64,
}
