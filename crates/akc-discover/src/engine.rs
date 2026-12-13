//! Feedback-driven keyword query scheduler.
//!
//! This is a port of 0.3.0's `KeywordEngine`. Discovery records run and
//! new-repository feedback; the pipeline feeds scan survivors and validation
//! outcomes back through a `QueryFeedback` channel so the scheduler can rank
//! queries by key yield instead of repository volume alone.
//!
//! # Scheduling
//!
//! A round asks [`KeywordEngine::next_batch`] for up to `batch_size` queries:
//!
//! 1. In target-first mode, the cold quota is bounded so observed queries can
//!    still exploit measured yield in the same batch. Coverage-first mode
//!    dedicates the batch to unseen queries.
//! 2. Known queries are sorted by [`QueryStat::quality_score`] and fill the
//!    exploitation slots.
//! 3. Unseen queries fill `round(size * explore_ratio)` exploration slots.
//! 4. Eligible leftovers fill the batch to `size`.
//!
//! A query becomes *barren* after `barren_rounds` consecutive zero-hit runs; it
//! then enters a `cooldown_rounds` cooldown, and its recent-hit window is reset
//! when the cooldown expires so it gets a fresh chance. When the pool cannot
//! produce an eligible query or the round is stalled, [`KeywordEngine::replenish`]
//! adds compatibility, environment and mutation candidates under the
//! `max_queries` / `replenish_rounds` budgets.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::DiscoverError;
use crate::cluster::{describe as describe_cluster, stable_hash};
use crate::query::{
    ContextRepo, GITEE_TOP_YIELD_QUERIES, QueryPacks, builtin_seed_queries, context_candidates,
    replenish_candidates_with_context,
};
use crate::state::{
    ClusterState, CoverageStatus, EngineState, EngineSummary, QueryContextStat, QueryMeta,
    ReplenishEvent, SchedulerState, VariantState,
};

/// Smallest non-zero quality score.
const SCORE_FLOOR: f64 = 0.01;

/// Weights of the 0.3.0 `QueryStat.quality_score` formula.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityWeights {
    /// Base quality.
    pub base: f64,
    /// Weight of the survivor rate.
    pub survivor: f64,
    /// Weight of the validated rate.
    pub valid: f64,
    /// Weight of the high-value rate.
    pub high_value: f64,
    /// Capability factor when no valid key was found.
    pub no_valid_capability: f64,
}

impl Default for QualityWeights {
    fn default() -> Self {
        Self {
            base: 0.2,
            survivor: 0.8,
            valid: 2.0,
            high_value: 20.0,
            no_valid_capability: 0.35,
        }
    }
}

/// Per-query feedback counters, matching 0.3.0's `QueryStat` dataclass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueryStat {
    /// Query executions.
    pub runs: u32,
    /// New repositories accepted from this query.
    pub hits: u64,
    /// Queue admissions attributed to this query.
    pub accepted: u64,
    /// Repositories rejected after discovery attributed to this query.
    pub rejected: u64,
    /// Repositories scanned from this query.
    pub scans: u32,
    /// Surviving candidates found from this query.
    pub survivors: u64,
    /// Validated candidates.
    pub validated: u32,
    /// Valid candidates.
    pub valid: u32,
    /// Invalid candidates.
    pub invalid: u32,
    /// Unverifiable candidates.
    pub unverifiable: u32,
    /// Timeout failures observed while scanning repositories from this query.
    pub failure_timeouts: u32,
    /// High-value candidates.
    pub high_value: u32,
    /// Hits of the last ten runs.
    pub recent: Vec<u64>,
    /// Local timestamp of the last hit.
    pub last_hit: String,
    /// Remaining cooldown rounds.
    pub cooldown: u32,
    /// Per-run accepted counter (not persisted by Python).
    pub run_accepted: u64,
    /// Per-run rejected counter (not persisted by Python).
    pub run_rejected: u64,
    /// One-based page at which the next sweep resumes.
    pub page_cursor: u32,
    /// Completed page sweeps.
    pub sweep_count: u32,
}

impl QueryStat {
    /// 0.3.0's quality score.
    pub fn quality_score(&self, weights: &QualityWeights) -> f64 {
        if self.runs == 0 {
            return 0.5;
        }
        let runs = f64::from(self.runs.max(1));
        let raw_rate = (self.hits as f64 / runs).min(1.0);
        let survivor_rate = self.survivors as f64 / f64::from(self.scans.max(1));

        // Before a query has any scan evidence, new-repository yield is the
        // only signal available. Keep it as a cold-start prior, but make it
        // deliberately weak once real downstream evidence exists.
        if self.scans == 0 && self.validated == 0 {
            return (raw_rate * (weights.base + weights.survivor * survivor_rate)).max(SCORE_FLOOR);
        }

        let prior_runs = 10.0;
        let prior_rate = 0.05;
        let density = ((self.survivors as f64 + prior_rate * prior_runs)
            / (f64::from(self.scans.max(1)) + prior_runs))
            .min(1.0);
        let feedback = self.accepted.saturating_add(self.rejected);
        let lifetime_yield = if feedback > 0 {
            let admit_rate = (self.accepted as f64 / runs).min(1.0);
            0.25 * admit_rate + 0.75 * density
        } else {
            0.75 * density + raw_rate * 0.1
        };
        let recent = self.recent.get(self.recent.len().saturating_sub(5)..);
        let yield_rate = if let Some(recent) = recent.filter(|values| !values.is_empty()) {
            let recent_yield = (recent.iter().sum::<u64>() as f64 + prior_rate * 3.0)
                / (recent.len() as f64 + 3.0);
            let evidence = (recent.len() as f64 / 10.0).min(0.5);
            lifetime_yield * (1.0 - evidence) + recent_yield.min(density) * evidence
        } else {
            lifetime_yield
        };
        let dry = recent
            .filter(|values| !values.is_empty())
            .map_or(1.0, |values| {
                let zeros = values.iter().filter(|value| **value == 0).count();
                1.0 - 0.3 * (zeros as f64 / values.len() as f64)
            });
        let yield_rate = if dry < 1.0 {
            yield_rate * dry.max(0.4)
        } else {
            yield_rate
        };
        let precision = if feedback > 0 {
            (self.accepted as f64 + 1.0) / (feedback as f64 + 2.0)
        } else {
            0.5
        };
        let precision_factor = 0.5 + precision;
        let survivor_factor = self.survivors as f64 / f64::from(self.scans.max(1));
        let mut validation_factor = weights.base + weights.survivor * survivor_factor;
        if self.validated == 0 {
            return (yield_rate * precision_factor * validation_factor).max(SCORE_FLOOR);
        }
        let valid_rate = f64::from(self.valid) / f64::from(self.validated);
        let high_value_rate = f64::from(self.high_value) / f64::from(self.validated);
        validation_factor += weights.valid * valid_rate;
        validation_factor += weights.high_value * high_value_rate;
        let capability = if self.valid > 0 {
            1.0
        } else {
            weights.no_valid_capability
        };
        (yield_rate * precision_factor * validation_factor * capability).max(SCORE_FLOOR)
    }

    /// Number of widget pages worth requesting for this query.
    pub fn suggested_pages(&self) -> u32 {
        if self.runs == 0 {
            return 1;
        }
        let average = if self.recent.is_empty() {
            if self.accepted + self.rejected > 0 {
                (self.accepted as f64 / f64::from(self.runs)).min(4.0)
            } else {
                (self.hits as f64 / f64::from(self.runs)).min(1.0) * 0.1
            }
        } else {
            let recent = &self.recent[self.recent.len().saturating_sub(5)..];
            recent.iter().sum::<u64>() as f64 / recent.len() as f64
        };
        if average >= 1.5 {
            10
        } else if average >= 0.5 {
            5
        } else if average > 0.0 {
            2
        } else {
            1
        }
    }
}

/// Return the 1-based page at which the next sweep of `query` starts.
pub fn page_cursor(stat: Option<&QueryStat>, pages: u32) -> u32 {
    let limit = pages.max(1);
    stat.map_or(1, |stat| {
        if stat.page_cursor == 0 {
            1
        } else {
            stat.page_cursor.min(limit)
        }
    })
}

/// Scheduler status of one query, matching 0.3.0's `_query_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryStatus {
    /// No run yet.
    Unused,
    /// Has runs and no stop condition.
    Active,
    /// Cooling down.
    Cooldown,
    /// Consecutive zero-hit runs.
    Barren,
    /// Validation quality below `low_quality_rate`.
    LowQuality,
    /// Disabled by configuration.
    Disabled,
}

/// Stop and coverage policy of keyword discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageMode {
    /// Stop as soon as the success/repository target is reached.
    #[default]
    TargetFirst,
    /// Keep discovery-only coverage running after the target is reached.
    CoverageFirst,
}

/// Widget prefilter behavior for keyword discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeywordPrefilterMode {
    /// Record what would be dropped, but still request detail.
    #[default]
    Shadow,
    /// Drop candidates whose widget push time is safely older than the cutoff.
    StrictAge,
}

impl QueryStatus {
    /// Stable snapshot string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unused => "unused",
            Self::Active => "active",
            Self::Cooldown => "cooldown",
            Self::Barren => "barren",
            Self::LowQuality => "low_quality",
            Self::Disabled => "disabled",
        }
    }
}

impl fmt::Display for QueryStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Tunables of the keyword scheduler.
///
/// Defaults are the 0.3.0 `KeywordEngine` defaults; `cooldown_rounds` is the
/// discovery-specific duration applied when a query becomes barren.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct KeywordEngineConfig {
    /// Query pack sources.
    pub packs: QueryPacks,
    /// Queries per scheduling round.
    pub batch_size: usize,
    /// Default page probe budget for generated queries.
    pub probe_pages: u32,
    /// Share of a batch reserved for unseen queries (0.0..=1.0).
    ///
    /// Retained for 0.3.0 config compatibility. The v2 scheduler uses
    /// [`Self::cold_ratio`] instead.
    pub explore_ratio: f64,
    /// Share of a target-first batch reserved for current-context cold queries.
    pub cold_ratio: f64,
    /// Use the balanced word-level scheduler instead of cluster-only cold selection.
    pub word_coverage: bool,
    /// Use the 0.3.0-style priority/fresh/productive/known scheduler.
    pub python_scheduler: bool,
    /// Share of the remaining batch slots reserved for fairness debt.
    pub fair_ratio: f64,
    /// Minimum number of scheduling rounds between selections of one query.
    pub repeat_gap_rounds: u32,
    /// Consecutive zero-hit runs that make a query barren.
    pub barren_rounds: u32,
    /// Validation quality threshold below which a query is excluded.
    pub low_quality_rate: f64,
    /// Cooldown rounds applied to barren or low-quality queries.
    pub cooldown_rounds: u32,
    /// Whether exhausted pools replenish automatically.
    pub auto_replenish: bool,
    /// Maximum number of replenishment rounds; 0 disables replenishment.
    pub replenish_rounds: u32,
    /// Queries added per replenishment round.
    pub replenish_batch: usize,
    /// Maximum size of the query pool.
    pub max_queries: usize,
    /// Consecutive stalled rounds before replenishment is attempted.
    pub max_stalled_rounds: u32,
    /// Mine new queries from accepted repository context.
    pub context_mining: bool,
    /// Widen the created-at window when the query pool runs dry.
    pub window_widening: bool,
    /// Days added by one widening rung.
    pub widen_step_days: u32,
    /// Ceiling of the automatic widening ladder.
    pub max_since_days: u32,
    /// Extend replenishment budgets while a success target is still pending.
    pub target_aware_replenish: bool,
    /// Rounds added to the replenishment budget per extension.
    pub target_replenish_step: u32,
    /// Hard ceiling of the replenishment-round budget.
    pub target_replenish_hard_rounds: u32,
    /// Queries added to the pool cap per extension.
    pub target_replenish_query_step: usize,
    /// Hard ceiling of the query-pool size.
    pub target_replenish_hard_queries: usize,
    /// Queries never scheduled (case-insensitive).
    pub disabled_queries: Vec<String>,
    /// Quality-score weights.
    pub quality: QualityWeights,
    /// Stop and post-target coverage policy.
    pub coverage_mode: CoverageMode,
    /// Beta prior successes for per-query success probability.
    pub prior_alpha: f64,
    /// Beta prior failures for per-query success probability.
    pub prior_beta: f64,
    /// Expected fairness window; 0 derives it from pool size and fair slots.
    pub fair_window_rounds: u32,
    /// Consecutive search errors after which a query is coverage-failed.
    pub error_limit: u32,
    /// Scheduling rounds to wait after one search error.
    pub error_rest_rounds: u32,
    /// Maximum discovery-only queries after the primary target is reached.
    pub coverage_budget_queries: u32,
    /// Pages requested per query when running discovery-only coverage.
    pub coverage_pages_per_query: u32,
    /// Maximum widget detail hydrations in one discovery run; 0 uses the
    /// target-derived bounded budget.
    pub detail_budget: usize,
    /// Schedule `(provider, intent)` clusters instead of raw strings.
    pub cluster_scheduling: bool,
    /// Cover every active cluster once before normal exploit scheduling.
    pub bootstrap_coverage: bool,
    /// Maximum stored variants per cluster.
    pub max_variants_per_cluster: usize,
    /// Maximum active variants per cluster.
    pub active_variants_per_cluster: usize,
    /// Maximum cluster share in the recent selection window.
    pub max_cluster_share: f64,
    /// Maximum provider share in the recent selection window.
    pub max_provider_share: f64,
    /// Recent query-selection window used for share/repeat fairness.
    pub selection_window_rounds: u32,
    /// Maximum share of one query in the selection window.
    pub max_query_share: f64,
    /// Minimum scans/observations before a query leads on measured quality.
    pub min_quality_samples: u32,
    /// Number of recent failures retained per query/family.
    pub family_timeout_window: u32,
    /// Number of timeout/TLS failures that open a family circuit.
    pub family_timeout_limit: u32,
    /// Rounds a family remains blocked.
    pub family_block_rounds: u32,
    /// Maximum admitted/in-flight repositories per family.
    pub family_max_inflight: u32,
    /// Maximum newly admitted repositories per family in one scheduler round.
    pub family_admitted_per_batch: u32,
    /// Periodic replenishment interval even while the pool is non-empty.
    pub replenish_interval_rounds: u32,
    /// Consecutive low-yield batches that trigger replenishment.
    pub replenish_low_yield_batches: u32,
    /// Maximum new clusters plus variants across the run.
    pub max_total_new: u32,
    /// Maximum cluster count.
    pub max_clusters: usize,
    /// Widget prefilter behavior for keyword discovery.
    pub prefilter_mode: KeywordPrefilterMode,
    /// Safety margin before a widget `last_push_at` is treated as older.
    pub prefilter_safety_margin_secs: u64,
}

impl Default for KeywordEngineConfig {
    fn default() -> Self {
        Self {
            packs: QueryPacks::default(),
            batch_size: 8,
            probe_pages: 2,
            explore_ratio: 0.3,
            cold_ratio: 0.5,
            word_coverage: true,
            python_scheduler: false,
            fair_ratio: 0.35,
            repeat_gap_rounds: 2,
            barren_rounds: 3,
            low_quality_rate: 0.03,
            cooldown_rounds: 4,
            auto_replenish: true,
            replenish_rounds: 20,
            replenish_batch: 16,
            max_queries: 5_000,
            max_stalled_rounds: 3,
            context_mining: true,
            window_widening: false,
            widen_step_days: 30,
            max_since_days: 365,
            target_aware_replenish: true,
            target_replenish_step: 50,
            target_replenish_hard_rounds: 1_000,
            target_replenish_query_step: 10_000,
            target_replenish_hard_queries: 100_000,
            disabled_queries: Vec::new(),
            quality: QualityWeights::default(),
            coverage_mode: CoverageMode::TargetFirst,
            prior_alpha: 1.0,
            prior_beta: 5.0,
            fair_window_rounds: 0,
            error_limit: 3,
            error_rest_rounds: 2,
            coverage_budget_queries: 1_500,
            coverage_pages_per_query: 1,
            detail_budget: 1_500,
            cluster_scheduling: true,
            bootstrap_coverage: true,
            max_variants_per_cluster: 5,
            active_variants_per_cluster: 3,
            max_cluster_share: 0.35,
            max_provider_share: 0.40,
            selection_window_rounds: 64,
            max_query_share: 0.20,
            min_quality_samples: 4,
            family_timeout_window: 8,
            family_timeout_limit: 2,
            family_block_rounds: 16,
            family_max_inflight: 2,
            family_admitted_per_batch: 2,
            replenish_interval_rounds: 10,
            replenish_low_yield_batches: 2,
            max_total_new: 300,
            max_clusters: 400,
            prefilter_mode: KeywordPrefilterMode::Shadow,
            prefilter_safety_margin_secs: 1_800,
        }
    }
}

impl KeywordEngineConfig {
    /// Clamp values into the ranges 0.3.0 enforced.
    pub fn normalized(&self) -> Self {
        let mut config = self.clone();
        config.batch_size = config.batch_size.max(1);
        config.probe_pages = config.probe_pages.max(1);
        config.explore_ratio = clamp_ratio(config.explore_ratio, 0.3);
        config.cold_ratio = clamp_ratio(config.cold_ratio, 0.5);
        config.fair_ratio = clamp_ratio(config.fair_ratio, 0.5);
        config.selection_window_rounds = config.selection_window_rounds.max(8);
        config.max_query_share = clamp_ratio(config.max_query_share, 0.20);
        config.min_quality_samples = config.min_quality_samples.max(1);
        config.family_timeout_window = config.family_timeout_window.max(1);
        config.family_timeout_limit = config
            .family_timeout_limit
            .clamp(1, config.family_timeout_window);
        config.family_block_rounds = config.family_block_rounds.max(1);
        config.family_max_inflight = config.family_max_inflight.max(1);
        config.family_admitted_per_batch = config.family_admitted_per_batch.max(1);
        config.repeat_gap_rounds = config.repeat_gap_rounds.min(10);
        config.barren_rounds = config.barren_rounds.max(1);
        config.low_quality_rate = clamp_ratio(config.low_quality_rate, 0.03);
        config.cooldown_rounds = config.cooldown_rounds.max(1);
        config.replenish_batch = config.replenish_batch.max(1);
        config.max_queries = config.max_queries.max(1);
        config.max_stalled_rounds = config.max_stalled_rounds.max(1);
        config.widen_step_days = config.widen_step_days.max(1);
        config.max_since_days = config.max_since_days.max(1);
        config.target_replenish_step = config.target_replenish_step.max(1);
        config.target_replenish_hard_rounds = config
            .target_replenish_hard_rounds
            .max(config.replenish_rounds.max(config.target_replenish_step));
        config.target_replenish_query_step = config.target_replenish_query_step.max(1);
        config.target_replenish_hard_queries = config
            .target_replenish_hard_queries
            .max(config.max_queries.max(config.target_replenish_query_step));
        config.prior_alpha = if config.prior_alpha.is_finite() {
            config.prior_alpha.max(0.1)
        } else {
            1.0
        };
        config.prior_beta = if config.prior_beta.is_finite() {
            config.prior_beta.max(0.1)
        } else {
            5.0
        };
        config.error_limit = config.error_limit.max(1);
        config.error_rest_rounds = config.error_rest_rounds.max(1);
        config.coverage_budget_queries = config.coverage_budget_queries.max(1);
        config.coverage_pages_per_query = config.coverage_pages_per_query.clamp(1, 10);
        config.max_variants_per_cluster = config.max_variants_per_cluster.max(1);
        config.active_variants_per_cluster = config
            .active_variants_per_cluster
            .clamp(1, config.max_variants_per_cluster);
        config.max_cluster_share = clamp_ratio(config.max_cluster_share, 0.35);
        config.max_provider_share = clamp_ratio(config.max_provider_share, 0.40);
        config.replenish_interval_rounds = config.replenish_interval_rounds.max(1);
        config.replenish_low_yield_batches = config.replenish_low_yield_batches.max(1);
        config.max_total_new = config.max_total_new.max(1);
        config.max_clusters = config.max_clusters.max(1);
        config.prefilter_safety_margin_secs = config.prefilter_safety_margin_secs.min(86_400);
        config
    }

    /// Parse the panel's run-scoped `keyword-config.json` over these defaults.
    ///
    /// The panel uses `extra_seed_queries` / `extra_suffixes`; accepting
    /// `seed_queries` / `suffixes` as aliases also preserves the 0.3.0 file
    /// shape.
    pub fn from_panel_json(text: &str) -> Result<Self, DiscoverError> {
        let value: serde_json::Value =
            serde_json::from_str(text).map_err(|source| DiscoverError::StateDecode {
                path: "<panel-keyword-config>".to_owned(),
                source,
            })?;
        let Some(object) = value.as_object() else {
            return Err(DiscoverError::InvalidConfig(
                "keyword config must be a JSON object".to_owned(),
            ));
        };
        let mut config = Self::default();
        if let Some(value) = object.get("batch_size").and_then(serde_json::Value::as_u64) {
            config.batch_size = usize::try_from(value).unwrap_or(usize::MAX);
        }
        if let Some(value) = object
            .get("probe_pages")
            .and_then(serde_json::Value::as_u64)
        {
            config.probe_pages = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("explore_ratio")
            .and_then(serde_json::Value::as_f64)
        {
            config.explore_ratio = value;
        }
        if let Some(value) = object.get("cold_ratio").and_then(serde_json::Value::as_f64) {
            config.cold_ratio = value;
        }
        if let Some(value) = object.get("fair_ratio").and_then(serde_json::Value::as_f64) {
            config.fair_ratio = value;
        }
        if let Some(value) = object
            .get("word_coverage")
            .and_then(serde_json::Value::as_bool)
        {
            config.word_coverage = value;
        }
        if let Some(value) = object
            .get("repeat_gap_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.repeat_gap_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("barren_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.barren_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("low_quality_rate")
            .and_then(serde_json::Value::as_f64)
        {
            config.low_quality_rate = value;
        }
        if let Some(value) = object
            .get("cooldown_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.cooldown_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("auto_replenish")
            .and_then(serde_json::Value::as_bool)
        {
            config.auto_replenish = value;
        }
        if let Some(value) = object
            .get("replenish_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.replenish_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("replenish_batch")
            .and_then(serde_json::Value::as_u64)
        {
            config.replenish_batch = usize::try_from(value).unwrap_or(usize::MAX);
        }
        if let Some(value) = object
            .get("max_queries")
            .and_then(serde_json::Value::as_u64)
        {
            config.max_queries = usize::try_from(value).unwrap_or(usize::MAX);
        }
        if let Some(value) = object
            .get("max_stalled_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.max_stalled_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("context_mining")
            .and_then(serde_json::Value::as_bool)
        {
            config.context_mining = value;
        }
        if let Some(value) = object
            .get("window_widening")
            .and_then(serde_json::Value::as_bool)
        {
            config.window_widening = value;
        }
        if let Some(value) = object
            .get("widen_step_days")
            .and_then(serde_json::Value::as_u64)
        {
            config.widen_step_days = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("max_since_days")
            .and_then(serde_json::Value::as_u64)
        {
            config.max_since_days = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("coverage_mode")
            .and_then(serde_json::Value::as_str)
        {
            config.coverage_mode = match value.trim().to_ascii_lowercase().as_str() {
                "coverage_first" | "coverage-first" => CoverageMode::CoverageFirst,
                "target_first" | "target-first" => CoverageMode::TargetFirst,
                other => {
                    return Err(DiscoverError::InvalidConfig(format!(
                        "invalid coverage_mode `{other}`: expected target_first or coverage_first"
                    )));
                }
            };
        }
        if let Some(value) = object
            .get("prior_alpha")
            .and_then(serde_json::Value::as_f64)
        {
            config.prior_alpha = value;
        }
        if let Some(value) = object.get("prior_beta").and_then(serde_json::Value::as_f64) {
            config.prior_beta = value;
        }
        if let Some(value) = object
            .get("fair_window_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.fair_window_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("error_limit")
            .and_then(serde_json::Value::as_u64)
        {
            config.error_limit = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("error_rest_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.error_rest_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("coverage_budget_queries")
            .and_then(serde_json::Value::as_u64)
        {
            config.coverage_budget_queries = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("coverage_pages_per_query")
            .and_then(serde_json::Value::as_u64)
        {
            config.coverage_pages_per_query = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("detail_budget")
            .and_then(serde_json::Value::as_u64)
        {
            config.detail_budget = usize::try_from(value).unwrap_or(usize::MAX);
        }
        if let Some(value) = object
            .get("cluster_scheduling")
            .and_then(serde_json::Value::as_bool)
        {
            config.cluster_scheduling = value;
        }
        if let Some(value) = object
            .get("bootstrap_coverage")
            .and_then(serde_json::Value::as_bool)
        {
            config.bootstrap_coverage = value;
        }
        if let Some(value) = object
            .get("selection_window_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.selection_window_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("max_query_share")
            .and_then(serde_json::Value::as_f64)
        {
            config.max_query_share = value;
        }
        if let Some(value) = object
            .get("min_quality_samples")
            .and_then(serde_json::Value::as_u64)
        {
            config.min_quality_samples = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("family_timeout_window")
            .and_then(serde_json::Value::as_u64)
        {
            config.family_timeout_window = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("family_timeout_limit")
            .and_then(serde_json::Value::as_u64)
        {
            config.family_timeout_limit = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("family_block_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.family_block_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("family_max_inflight")
            .and_then(serde_json::Value::as_u64)
        {
            config.family_max_inflight = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("family_admitted_per_batch")
            .and_then(serde_json::Value::as_u64)
        {
            config.family_admitted_per_batch = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("prefilter_mode")
            .and_then(serde_json::Value::as_str)
        {
            config.prefilter_mode = match value.trim().to_ascii_lowercase().as_str() {
                "shadow" => KeywordPrefilterMode::Shadow,
                "strict_age" | "strict-age" => KeywordPrefilterMode::StrictAge,
                other => {
                    return Err(DiscoverError::InvalidConfig(format!(
                        "invalid prefilter_mode `{other}`: expected shadow or strict_age"
                    )));
                }
            };
        }
        if let Some(value) = object
            .get("prefilter_safety_margin_secs")
            .and_then(serde_json::Value::as_u64)
        {
            config.prefilter_safety_margin_secs = value;
        }
        if let Some(value) = object
            .get("target_aware_replenish")
            .and_then(serde_json::Value::as_bool)
        {
            config.target_aware_replenish = value;
        }
        if let Some(value) = object
            .get("target_replenish_step")
            .and_then(serde_json::Value::as_u64)
        {
            config.target_replenish_step = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("target_replenish_hard_rounds")
            .and_then(serde_json::Value::as_u64)
        {
            config.target_replenish_hard_rounds = u32::try_from(value).unwrap_or(u32::MAX);
        }
        if let Some(value) = object
            .get("target_replenish_query_step")
            .and_then(serde_json::Value::as_u64)
        {
            config.target_replenish_query_step = usize::try_from(value).unwrap_or(usize::MAX);
        }
        if let Some(value) = object
            .get("target_replenish_hard_queries")
            .and_then(serde_json::Value::as_u64)
        {
            config.target_replenish_hard_queries = usize::try_from(value).unwrap_or(usize::MAX);
        }
        config.packs.custom = string_list(object.get("extra_seed_queries"));
        if let Some(seed) = object.get("seed_queries") {
            config.packs.seed = string_list(Some(seed));
            config.packs.include_builtin = false;
        }
        if object.get("extra_suffixes").is_some() {
            config.packs.suffixes = string_list_raw(object.get("extra_suffixes"));
            config.packs.replace_suffixes = false;
        } else if object.get("suffixes").is_some() {
            config.packs.suffixes = string_list_raw(object.get("suffixes"));
            config.packs.replace_suffixes = true;
        }
        config.disabled_queries = string_list(object.get("disabled_queries"));
        if let Some(quality) = object.get("quality").and_then(serde_json::Value::as_object) {
            let read = |key: &str, fallback: f64| {
                quality
                    .get(key)
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(fallback)
            };
            config.quality = QualityWeights {
                base: read("base", config.quality.base),
                survivor: read("survivor", config.quality.survivor),
                valid: read("valid", config.quality.valid),
                high_value: read("high_value", config.quality.high_value),
                no_valid_capability: read(
                    "no_valid_capability",
                    config.quality.no_valid_capability,
                ),
            };
        }
        Ok(config.normalized())
    }
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn string_list_raw(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|value| !value.is_empty() && !value.trim().is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Result of one replenishment round.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReplenishResult {
    /// Newly added queries.
    pub added: Vec<String>,
    /// Number of newly added queries.
    pub count: usize,
    /// Reason for the round (`stalled`, `query_pool_empty`, ...), or the stop
    /// reason when nothing could be added.
    pub reason: String,
    /// Packs that contributed additions, sorted.
    pub packs: Vec<String>,
    /// Engine generation after the round.
    pub generation: u64,
    /// Replenishment round number after the round.
    pub round: u32,
    /// Effective round limit after the round.
    pub round_limit: u32,
    /// Effective query-pool cap after the round.
    pub query_cap: usize,
    /// Whether this call raised the replenishment-round budget.
    pub extended_rounds: bool,
    /// Whether this call raised the query-pool cap.
    pub extended_queries: bool,
}

/// The feedback-driven keyword query pool.
#[derive(Debug)]
pub struct KeywordEngine {
    config: KeywordEngineConfig,
    state: EngineState,
    builtin: HashSet<String>,
    priority: Vec<String>,
    suffixes: Vec<String>,
    disabled: HashSet<String>,
}

impl KeywordEngine {
    /// Build a fresh engine from configuration.
    pub fn new(config: KeywordEngineConfig) -> Self {
        Self::from_state(config, EngineState::default())
    }

    /// Build an engine from a persisted state.
    ///
    /// The configured packs are merged into the persisted query list, exactly
    /// like 0.3.0's `_load` merges `state.queries` with the freshly built seed
    /// list. Custom queries stay at the front of the pool.
    pub fn from_state(config: KeywordEngineConfig, state: EngineState) -> Self {
        let config = config.normalized();
        let initial = initial_queries(&config);
        let builtin_queries = builtin_seed_queries();
        let builtin: HashSet<String> = builtin_queries.iter().cloned().collect();
        let custom_keys = lower_keys(&config.packs.custom);
        let seed_keys = lower_keys(&config.packs.seed);
        let builtin_keys = lower_keys(&builtin_queries);
        let disabled = lower_keys(&config.disabled_queries);
        let suffixes = config.packs.effective_suffixes();
        let mut state = state;
        let had_persisted_queries = !state.queries.is_empty();
        let mut ordered = Vec::with_capacity(state.queries.len() + initial.len());
        ordered.extend(config.packs.custom.iter().cloned());
        ordered.extend(state.queries.iter().cloned());
        ordered.extend(initial);
        state.queries = dedupe_queries(ordered);
        if !had_persisted_queries {
            state.queries.truncate(config.max_queries);
        }
        for query in &state.queries {
            if state.query_meta.contains_key(query) {
                continue;
            }
            let key = query.to_lowercase();
            let (source, pack) = if custom_keys.contains(&key) {
                ("custom", "custom")
            } else if seed_keys.contains(&key) {
                ("seed", "seed")
            } else if builtin_keys.contains(&key) {
                ("builtin", "builtin")
            } else {
                ("learned", "learned")
            };
            state.query_meta.insert(
                query.clone(),
                QueryMeta {
                    source: source.to_owned(),
                    pack: pack.to_owned(),
                    generation: 0,
                },
            );
        }
        if state.replenish_history.len() > 100 {
            let excess = state.replenish_history.len() - 100;
            state.replenish_history.drain(0..excess);
        }
        let priority = state
            .queries
            .iter()
            .filter(|query| custom_keys.contains(&query.to_lowercase()))
            .cloned()
            .collect();
        state.scheduler_v3.normalizer_version = 2;
        sync_clusters(&mut state, &config);
        sync_families(&mut state);
        state.scheduler_v4.context_signature = state.scheduler_v2.context_signature.clone();
        state.scheduler_v4.context_epoch = state.scheduler_v2.context_epoch;
        Self {
            config,
            state,
            builtin,
            priority,
            suffixes,
            disabled,
        }
    }

    /// Load `keyword-engine.json`, returning a fresh engine when it is absent.
    pub fn load(
        config: KeywordEngineConfig,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Self, DiscoverError> {
        let state = EngineState::load(path)?;
        Ok(Self::from_state(config, state))
    }

    /// Write the current state to `path` atomically.
    pub fn save_to(&self, path: impl AsRef<std::path::Path>) -> Result<(), DiscoverError> {
        self.state.save(path)
    }

    /// The effective configuration (after normalization).
    pub fn config(&self) -> &KeywordEngineConfig {
        &self.config
    }

    /// The full persistent state.
    pub fn state(&self) -> &EngineState {
        &self.state
    }

    /// The current query pool.
    pub fn queries(&self) -> &[String] {
        &self.state.queries
    }

    /// Number of queries currently in the pool.
    pub fn query_count(&self) -> usize {
        self.state.queries.len()
    }

    /// All recorded query statistics.
    pub fn stats(&self) -> &BTreeMap<String, QueryStat> {
        &self.state.stats
    }

    /// Statistics of one query, when it has ever run.
    pub fn stat(&self, query: &str) -> Option<&QueryStat> {
        self.state.stats.get(query)
    }

    /// Current terminal reason, if any.
    pub fn terminal_reason(&self) -> &str {
        &self.state.terminal_reason
    }

    /// Current replenishment generation.
    pub fn generation(&self) -> u64 {
        self.state.generation
    }

    /// The version-2 scheduler state.
    pub fn scheduler(&self) -> &SchedulerState {
        &self.state.scheduler_v2
    }

    /// The balanced word scheduler state.
    pub fn scheduler_v4(&self) -> &crate::state::SchedulerV4State {
        &self.state.scheduler_v4
    }

    /// Current discovery context signature.
    pub fn context_signature(&self) -> &str {
        &self.state.scheduler_v2.context_signature
    }

    /// Switch to a new supply/filter context when the signature changes.
    ///
    /// Lifetime counters in `stats` are preserved for reporting. Per-context
    /// evidence is reset so hit rates from a different time window, star/fork
    /// range or relevance policy never rank queries in the new context.
    pub fn set_context_signature(&mut self, signature: impl Into<String>) -> bool {
        let signature = signature.into();
        if signature.is_empty() || signature == self.state.scheduler_v2.context_signature {
            return false;
        }
        let had_context = !self.state.scheduler_v2.context_signature.is_empty();
        self.state.scheduler_v2.context_epoch =
            self.state.scheduler_v2.context_epoch.saturating_add(1);
        self.state.scheduler_v2.context_signature = signature;
        self.state.scheduler_v2.context_started_at = local_timestamp();
        self.state.scheduler_v2.queries.clear();
        for cluster in self.state.scheduler_v3.clusters.values_mut() {
            cluster.cold_attempted = false;
            cluster.attempts = 0;
            cluster.successes = 0;
            cluster.unique_new = 0;
            cluster.raw_hits = 0;
            cluster.zero_streak = 0;
            cluster.last_attempt_round = 0;
            cluster.last_success_round = 0;
            cluster.cooldown_until_round = 0;
        }
        for variant in self.state.scheduler_v3.variants.values_mut() {
            variant.attempts = 0;
            variant.successes = 0;
            variant.unique_new = 0;
            variant.raw_hits = 0;
            variant.zero_streak = 0;
            variant.last_attempt_round = 0;
            variant.cooldown_until_round = 0;
            variant.probe_due = false;
        }
        self.state.scheduler_v3.providers.clear();
        self.state.scheduler_v3.selection_window.clear();
        self.state.scheduler_v4.context_signature =
            self.state.scheduler_v2.context_signature.clone();
        self.state.scheduler_v4.context_epoch = self.state.scheduler_v2.context_epoch;
        self.state.scheduler_v4.selection_window.clear();
        self.state.scheduler_v4.families.clear();
        sync_families(&mut self.state);
        if had_context {
            for stat in self.state.stats.values_mut() {
                stat.recent.clear();
                stat.cooldown = 0;
                stat.page_cursor = 1;
                stat.sweep_count = 0;
            }
        }
        self.state.terminal_reason.clear();
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        true
    }

    /// Number of enabled queries without a successful current-context observation.
    ///
    /// This is a word-level counter. Cluster coverage is reported separately by
    /// [`Self::coverage_pending_clusters`]; treating the two as the same metric
    /// hid hundreds of unqueried word variants behind a much smaller set of
    /// intent clusters.
    pub fn coverage_pending_queries(&self) -> usize {
        self.state
            .queries
            .iter()
            .filter(|query| {
                !self.disabled.contains(&query.to_lowercase())
                    && self
                        .state
                        .scheduler_v2
                        .queries
                        .get(*query)
                        .is_none_or(|stat| stat.coverage == CoverageStatus::Unseen)
            })
            .count()
    }

    /// Number of clusters still awaiting their first cold attempt.
    pub fn coverage_pending_clusters(&self) -> usize {
        if !self.config.cluster_scheduling {
            return 0;
        }
        self.state
            .scheduler_v3
            .clusters
            .values()
            .filter(|cluster| !cluster.cold_attempted)
            .count()
    }

    /// Number of enabled queries without a successful current-context observation.
    ///
    /// Coverage-first completion is word-level, so this is the pending query
    /// count. Use [`Self::coverage_pending_clusters`] for the bounded
    /// target-first bootstrap.
    pub fn coverage_pending(&self) -> usize {
        self.coverage_pending_queries()
    }

    /// Number of enabled queries that exhausted their search-error budget.
    pub fn coverage_failed(&self) -> usize {
        self.state
            .queries
            .iter()
            .filter(|query| {
                !self.disabled.contains(&query.to_lowercase())
                    && self
                        .state
                        .scheduler_v2
                        .queries
                        .get(*query)
                        .is_some_and(|stat| stat.coverage == CoverageStatus::Failed)
            })
            .count()
    }

    /// Whether every enabled query has been observed or explicitly failed.
    pub fn coverage_complete(&self) -> bool {
        self.coverage_pending() == 0
    }

    /// Statistics for one query in the current context.
    pub fn context_stat(&self, query: &str) -> Option<&QueryContextStat> {
        self.state.scheduler_v2.queries.get(query)
    }

    /// Replenishment rounds consumed.
    pub fn replenish_rounds_used(&self) -> u32 {
        self.state.replenish_rounds_used
    }

    /// Consecutive stalled rounds recorded by the caller.
    pub fn stalled_rounds(&self) -> u32 {
        self.state.stalled_rounds
    }

    /// Widening generation of the engine state.
    pub fn window_generation(&self) -> u32 {
        self.state.window_generation
    }

    /// One-based page the next sweep of `query` starts from.
    pub fn page_cursor(&self, query: &str, pages: u32) -> u32 {
        page_cursor(self.state.stats.get(query), pages)
    }

    /// Record the next page cursor for a query.
    pub fn advance_page_cursor(
        &mut self,
        query: &str,
        next_page: u32,
        exhausted: bool,
        pages: u32,
    ) {
        if query.is_empty() {
            return;
        }
        let limit = pages.max(1);
        let stat = self.state.stats.entry(query.to_owned()).or_default();
        if exhausted {
            stat.page_cursor = 1;
            stat.sweep_count = stat.sweep_count.saturating_add(1);
        } else if next_page > limit {
            stat.page_cursor = 1;
        } else {
            stat.page_cursor = next_page.max(1).min(limit);
        }
    }

    /// Append queries to the pool, returning how many were added.
    ///
    /// New queries are appended to the pool and do not become a scheduling
    /// priority. The v2 scheduler puts every newly added query into the same
    /// current-context cold lane.
    pub fn add_queries(&mut self, queries: &[String], source: &str, pack: &str) -> usize {
        self.add_queries_with_generation(queries, source, pack, self.state.generation)
    }

    /// [`KeywordEngine::add_queries`] with an explicit provenance generation.
    pub fn add_queries_with_generation(
        &mut self,
        queries: &[String],
        source: &str,
        pack: &str,
        generation: u64,
    ) -> usize {
        let mut existing: HashSet<String> = self
            .state
            .queries
            .iter()
            .map(|query| query.to_lowercase())
            .collect();
        let mut added = Vec::new();
        for query in queries {
            let query = query.trim();
            if query.is_empty() {
                continue;
            }
            let key = query.to_lowercase();
            if existing.contains(&key) {
                continue;
            }
            if self.state.queries.len() + added.len() >= self.config.max_queries {
                break;
            }
            existing.insert(key);
            self.state.query_meta.insert(
                query.to_owned(),
                QueryMeta {
                    source: source.to_owned(),
                    pack: pack.to_owned(),
                    generation,
                },
            );
            added.push(query.to_owned());
        }
        if added.is_empty() {
            return 0;
        }
        if self.config.python_scheduler {
            let mut ordered = added.clone();
            ordered.extend(self.state.queries.clone());
            self.state.queries = dedupe_queries(ordered);
            for query in &added {
                if !self.priority.iter().any(|item| item == query) {
                    self.priority.push(query.clone());
                }
            }
        } else {
            let mut ordered = self.state.queries.clone();
            ordered.extend(added.iter().cloned());
            self.state.queries = dedupe_queries(ordered);
        }
        sync_clusters(&mut self.state, &self.config);
        sync_families(&mut self.state);
        for query in &added {
            if let Some(variant) = self.state.scheduler_v3.variants.get_mut(query) {
                variant.probe_due = true;
            }
            if let Some(context) = self.state.scheduler_v2.queries.get_mut(query) {
                context.probe_due = true;
            } else {
                let context = self
                    .state
                    .scheduler_v2
                    .queries
                    .entry(query.clone())
                    .or_default();
                context.probe_due = true;
            }
        }
        added.len()
    }

    /// Remember repository metadata for context mining.
    pub fn add_context_repo(&mut self, repo: ContextRepo) {
        let existing = self
            .state
            .context_repos
            .iter()
            .position(|item| item.full_name == repo.full_name);
        if let Some(index) = existing {
            self.state.context_repos.remove(index);
        }
        self.state.context_repos.push(repo);
        let excess = self.state.context_repos.len().saturating_sub(300);
        if excess > 0 {
            self.state.context_repos.drain(0..excess);
        }
    }

    /// Repository context retained by this engine.
    pub fn context_repos(&self) -> &[ContextRepo] {
        &self.state.context_repos
    }

    /// Select the next scheduling batch (see the module documentation).
    pub fn next_batch(&mut self) -> Vec<String> {
        self.next_batch_of(self.config.batch_size)
    }

    /// Select a batch of at most `size` queries.
    ///
    /// A priority prefix can make the returned batch larger than `size`, which
    /// is also what 0.3.0's implementation did.
    pub fn next_batch_of(&mut self, size: usize) -> Vec<String> {
        let size = if size == 0 {
            self.config.batch_size
        } else {
            size
        };
        if self.config.python_scheduler {
            return self.next_python_batch(size);
        }
        if self.config.word_coverage {
            return self.next_balanced_batch(size);
        }
        if self.config.cluster_scheduling && !self.state.scheduler_v3.clusters.is_empty() {
            return self.next_cluster_batch(size);
        }
        self.tick_cooldowns();
        self.state.scheduler_v2.round = self.state.scheduler_v2.round.saturating_add(1);
        let now = self.state.scheduler_v2.round;
        let mut eligible: Vec<String> = self
            .state
            .queries
            .iter()
            .filter(|query| self.is_eligible(query, now))
            .cloned()
            .collect();
        if eligible.is_empty() {
            return Vec::new();
        }
        if self.config.repeat_gap_rounds > 0 && eligible.len() > size {
            eligible.retain(|query| {
                let last = self
                    .state
                    .scheduler_v2
                    .queries
                    .get(query)
                    .map_or(0, |stat| stat.last_attempt_round);
                last == 0 || now.saturating_sub(last) >= u64::from(self.config.repeat_gap_rounds)
            });
        }
        if eligible.is_empty() {
            return Vec::new();
        }
        let has_observed = eligible.iter().any(|query| !self.is_cold_in_context(query));

        let cold: Vec<String> = eligible
            .iter()
            .filter(|query| self.is_cold_in_context(query))
            .cloned()
            .collect();
        let seen: Vec<String> = eligible
            .iter()
            .filter(|query| !self.is_cold_in_context(query))
            .cloned()
            .collect();

        let cold_quota = if cold.is_empty() {
            0
        } else if self.config.coverage_mode == CoverageMode::CoverageFirst
            || (self.config.bootstrap_coverage && !self.config.word_coverage)
        {
            size
        } else {
            ((size as f64 * self.config.cold_ratio).ceil() as usize)
                .max(1)
                .min(size)
        };

        let mut cold_rotated = cold.clone();
        cold_rotated.sort_by_key(|query| self.cold_static_rank(query));
        self.rotate_untouched(&mut cold_rotated);
        let mut batch: Vec<String> = cold_rotated.iter().take(cold_quota).cloned().collect();
        self.advance_rotation(&batch);

        let mut seen_by_debt = seen.clone();
        seen_by_debt.sort_by(|left, right| self.compare_by_debt(left, right, now));
        let mut seen_by_score = seen.clone();
        seen_by_score.sort_by(|left, right| self.compare_by_score(left, right, now));

        let remaining = size.saturating_sub(batch.len());
        if remaining > 0 && !seen_by_debt.is_empty() {
            let fair_quota = ((remaining as f64 * self.config.fair_ratio).floor() as usize)
                .max(1)
                .min(remaining)
                .min(seen_by_debt.len());
            extend_unique(&mut batch, seen_by_debt.iter().take(fair_quota), size);
        }

        extend_unique(&mut batch, &seen_by_score, size);

        if batch.len() < size && !has_observed {
            extend_unique(&mut batch, &cold_rotated, size);
        }
        if batch.len() < size {
            extend_unique(&mut batch, &seen_by_debt, size);
        }
        if batch.len() < size {
            extend_unique(&mut batch, &seen_by_score, size);
        }
        batch.truncate(size);
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        batch
    }

    fn next_python_batch(&mut self, size: usize) -> Vec<String> {
        self.tick_python_cooldowns();
        self.state.scheduler_v2.round = self.state.scheduler_v2.round.saturating_add(1);
        self.state.scheduler_v4.round = self.state.scheduler_v2.round;
        let now = self.state.scheduler_v2.round;
        let eligible: Vec<String> = self
            .state
            .queries
            .iter()
            .filter(|query| {
                let query = query.as_str();
                if self.disabled.contains(&query.to_lowercase()) || self.is_low_signal(query) {
                    return false;
                }
                self.state.stats.get(query).is_none_or(|stat| {
                    !stat_is_barren(stat, self.config.barren_rounds)
                        && !stat_is_low_quality(stat, self.config.low_quality_rate)
                        && stat.cooldown == 0
                })
            })
            .cloned()
            .collect();
        if eligible.is_empty() {
            return Vec::new();
        }

        let mut batch = Vec::new();
        let mut used = HashSet::new();
        let mut explore_selected = false;
        for query in &self.priority {
            if eligible.contains(query)
                && self
                    .state
                    .stats
                    .get(query)
                    .is_none_or(|stat| stat.runs == 0)
            {
                batch.push(query.clone());
                used.insert(query.clone());
                if batch.len() >= size {
                    break;
                }
            }
        }

        let mut fresh: Vec<String> = eligible
            .iter()
            .filter(|query| {
                !used.contains(*query)
                    && self
                        .state
                        .stats
                        .get(*query)
                        .is_none_or(|stat| stat.recent.is_empty())
            })
            .cloned()
            .collect();
        self.rotate_untouched(&mut fresh);
        let explore_limit = ((size as f64) * self.config.explore_ratio)
            .round_ties_even()
            .max(0.0) as usize;
        for query in fresh
            .iter()
            .take(explore_limit.min(size.saturating_sub(batch.len())))
        {
            if used.insert(query.clone()) {
                batch.push(query.clone());
                explore_selected = true;
            }
        }

        let mut known: Vec<String> = eligible
            .iter()
            .filter(|query| {
                !used.contains(*query)
                    && self
                        .state
                        .stats
                        .get(*query)
                        .is_some_and(|stat| stat.runs > 0)
            })
            .cloned()
            .collect();
        known.sort_by(|left, right| {
            let left_quality = self
                .state
                .stats
                .get(left)
                .map_or(0.0, |stat| stat.quality_score(&self.config.quality));
            let right_quality = self
                .state
                .stats
                .get(right)
                .map_or(0.0, |stat| stat.quality_score(&self.config.quality));
            right_quality
                .partial_cmp(&left_quality)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let productive: Vec<String> = known
            .iter()
            .filter(|query| {
                self.state.stats.get(*query).is_some_and(|stat| {
                    (stat.accepted > 0 || stat.valid > 0)
                        && stat.recent.last().is_none_or(|hits| *hits > 0)
                })
            })
            .cloned()
            .collect();
        for query in productive {
            if batch.len() >= size {
                break;
            }
            if used.insert(query.clone()) {
                batch.push(query);
            }
        }
        for query in fresh {
            if batch.len() >= size {
                break;
            }
            if used.insert(query.clone()) {
                batch.push(query);
            }
        }
        for query in known {
            if batch.len() >= size {
                break;
            }
            if used.insert(query.clone()) {
                batch.push(query);
            }
        }
        batch.truncate(size);
        for query in &batch {
            self.mark_selected(query, now);
        }
        if explore_selected {
            self.advance_rotation(&batch);
        }
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        self.state.scheduler_v4.context_signature =
            self.state.scheduler_v2.context_signature.clone();
        self.state.scheduler_v4.context_epoch = self.state.scheduler_v2.context_epoch;
        batch
    }

    fn next_balanced_batch(&mut self, size: usize) -> Vec<String> {
        self.tick_cooldowns();
        self.state.scheduler_v2.round = self.state.scheduler_v2.round.saturating_add(1);
        self.state.scheduler_v4.round = self.state.scheduler_v2.round;
        let now = self.state.scheduler_v2.round;
        let mut eligible: Vec<String> = self
            .state
            .queries
            .iter()
            .filter(|query| self.is_eligible(query, now))
            .cloned()
            .collect();
        for (query, variant) in &self.state.scheduler_v3.variants {
            if variant.probe_due
                && !eligible.iter().any(|item| item == query)
                && self.is_eligible(query, now)
            {
                eligible.push(query.clone());
            }
        }
        if eligible.is_empty() {
            return Vec::new();
        }
        let mut batch = Vec::new();
        let mut probe: Vec<String> = eligible
            .iter()
            .filter(|query| {
                self.state
                    .scheduler_v2
                    .queries
                    .get(*query)
                    .is_some_and(|stat| stat.probe_due)
                    || self
                        .state
                        .scheduler_v3
                        .variants
                        .get(*query)
                        .is_some_and(|variant| variant.probe_due)
            })
            .cloned()
            .collect();
        probe.sort_by_key(|query| (self.last_selected_round(query), stable_hash(query)));
        let probe_quota = (size / 4).max(1).min(size);
        extend_balanced_unique(&mut batch, &probe, probe_quota);

        let cold: Vec<String> = eligible
            .iter()
            .filter(|query| self.is_cold_in_context(query))
            .cloned()
            .collect();
        let seen: Vec<String> = eligible
            .iter()
            .filter(|query| !self.is_cold_in_context(query))
            .cloned()
            .collect();
        let cold = self.order_cold_round_robin(cold);
        let cold_quota = if cold.is_empty() {
            0
        } else if self.config.coverage_mode == CoverageMode::CoverageFirst
            || (self.config.bootstrap_coverage && !self.config.word_coverage)
        {
            size
        } else {
            ((size as f64 * self.config.cold_ratio).ceil() as usize)
                .max(1)
                .min(size)
        };
        extend_balanced_unique(&mut batch, &cold, cold_quota);

        // Coverage-first (and cluster bootstrap) must return immediately from
        // a short cold queue so the final partial batch observes the remaining
        // words before revisiting already-observed queries.
        if (self.config.coverage_mode == CoverageMode::CoverageFirst
            || (self.config.bootstrap_coverage && !self.config.word_coverage))
            && !cold.is_empty()
        {
            batch.truncate(size);
            for query in &batch {
                self.mark_selected(query, now);
            }
            self.advance_rotation(&batch);
            self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
            self.state.scheduler_v4.context_signature =
                self.state.scheduler_v2.context_signature.clone();
            self.state.scheduler_v4.context_epoch = self.state.scheduler_v2.context_epoch;
            return batch;
        }

        let fair_slots = ((size as f64 * self.config.fair_ratio).floor() as usize)
            .max(1)
            .min(size);
        let fair_window = self.effective_query_fair_window(eligible.len());
        let mut fair: Vec<String> = seen
            .iter()
            .filter(|query| !batch.contains(*query))
            .cloned()
            .collect();
        fair.sort_by(|left, right| self.compare_query_debt(left, right, now));
        let overdue: Vec<String> = fair
            .iter()
            .filter(|query| self.query_debt(query, now) >= fair_window)
            .cloned()
            .collect();
        if !overdue.is_empty() {
            extend_balanced_unique(&mut batch, &overdue, fair_slots);
        } else {
            extend_balanced_unique(&mut batch, &fair, fair_slots.min(1));
        }

        let score_pool = if seen.is_empty() { &eligible } else { &seen };
        let mut score: Vec<String> = score_pool
            .iter()
            .filter(|query| !batch.contains(*query))
            .cloned()
            .collect();
        score.sort_by(|left, right| self.compare_query_score(left, right, now));
        for query in score {
            if batch.len() >= size {
                break;
            }
            if self.query_share_allowed(&query) && self.repeat_gap_allowed(&query, now) {
                batch.push(query);
            }
        }

        if batch.len() < size {
            extend_balanced_unique(&mut batch, &fair, size);
        }
        if batch.len() < size {
            extend_balanced_unique(&mut batch, &cold, size);
        }
        batch.truncate(size);
        for query in &batch {
            self.mark_selected(query, now);
        }
        self.advance_rotation(&batch);
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        self.state.scheduler_v4.context_signature =
            self.state.scheduler_v2.context_signature.clone();
        self.state.scheduler_v4.context_epoch = self.state.scheduler_v2.context_epoch;
        batch
    }

    fn next_cluster_batch(&mut self, size: usize) -> Vec<String> {
        self.tick_cooldowns();
        self.state.scheduler_v2.round = self.state.scheduler_v2.round.saturating_add(1);
        let now = self.state.scheduler_v2.round;
        let mut clusters: Vec<String> = self
            .state
            .scheduler_v3
            .clusters
            .iter()
            .filter(|(key, _)| self.is_eligible_cluster(key, now))
            .map(|(key, _)| key.clone())
            .collect();
        if clusters.is_empty() {
            return Vec::new();
        }
        clusters.sort_by_key(|key| {
            let rank = self.cluster_static_rank(key);
            (rank, stable_hash(key))
        });
        let cold: Vec<String> = clusters
            .iter()
            .filter(|key| {
                self.state
                    .scheduler_v3
                    .clusters
                    .get(*key)
                    .is_some_and(|cluster| !cluster.cold_attempted)
            })
            .cloned()
            .collect();
        let seen: Vec<String> = clusters
            .iter()
            .filter(|key| {
                self.state
                    .scheduler_v3
                    .clusters
                    .get(*key)
                    .is_some_and(|cluster| cluster.cold_attempted)
            })
            .cloned()
            .collect();
        let cold_quota = if cold.is_empty() {
            0
        } else if self.config.coverage_mode == CoverageMode::CoverageFirst
            || (self.config.bootstrap_coverage && !self.config.word_coverage)
        {
            size
        } else {
            ((size as f64 * self.config.cold_ratio).ceil() as usize)
                .max(1)
                .min(size)
        };
        let mut batch_keys = Vec::new();
        self.add_cold_clusters(&cold, cold_quota, &mut batch_keys);

        // A soft fair-share quota is not enough to prevent starvation under a
        // long cold queue. Force clusters whose current-context gap reached the
        // fairness window ahead of exploit candidates.
        let fair_window = self.effective_fair_window();
        let mut overdue: Vec<String> = seen
            .iter()
            .filter(|key| self.cluster_debt(key, now) >= fair_window)
            .cloned()
            .collect();
        overdue.sort_by(|left, right| self.compare_cluster_debt(left, right, now));
        if batch_keys.len() < size && !overdue.is_empty() {
            self.add_fair_clusters(&overdue, size, &mut batch_keys);
        }

        let mut seen_by_debt = seen.clone();
        seen_by_debt.sort_by(|left, right| self.compare_cluster_debt(left, right, now));
        let mut seen_by_score = seen.clone();
        seen_by_score.sort_by(|left, right| self.compare_cluster_score(left, right, now));
        let remaining = size.saturating_sub(batch_keys.len());
        if remaining > 0 && !seen_by_debt.is_empty() {
            let fair_quota = ((remaining as f64 * self.config.fair_ratio).floor() as usize)
                .max(1)
                .min(remaining);
            self.add_fair_clusters(
                &seen_by_debt,
                batch_keys.len().saturating_add(fair_quota),
                &mut batch_keys,
            );
        }
        self.add_score_clusters(&seen_by_score, size, &mut batch_keys);
        if batch_keys.len() < size {
            self.add_fair_clusters(&seen_by_debt, size, &mut batch_keys);
        }
        if batch_keys.len() < size {
            self.add_score_clusters(&seen_by_score, size, &mut batch_keys);
        }
        if batch_keys.len() < size {
            let remaining_cold: Vec<String> = cold
                .into_iter()
                .filter(|key| !batch_keys.contains(key))
                .collect();
            self.add_cold_clusters(&remaining_cold, size, &mut batch_keys);
        }
        let mut batch = Vec::new();
        for key in &batch_keys {
            let lane = if self
                .state
                .scheduler_v3
                .clusters
                .get(key)
                .is_some_and(|cluster| !cluster.cold_attempted)
            {
                "cold"
            } else if batch.len() % 2 == 0 {
                "fair"
            } else {
                "exploit"
            };
            if let Some(query) = self.select_variant_for_cluster(key, lane, now)
                && !batch.contains(&query)
            {
                batch.push(query);
            }
        }
        for key in &batch_keys {
            self.state.scheduler_v3.selection_window.push(key.clone());
        }
        if self.state.scheduler_v3.selection_window.len() > 40 {
            let excess = self.state.scheduler_v3.selection_window.len() - 40;
            self.state.scheduler_v3.selection_window.drain(0..excess);
        }
        batch.truncate(size);
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        batch
    }

    fn add_cold_clusters(&self, cold: &[String], quota: usize, batch: &mut Vec<String>) {
        if quota == 0 || cold.is_empty() {
            return;
        }
        let mut by_provider: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for key in cold {
            if let Some(cluster) = self.state.scheduler_v3.clusters.get(key) {
                by_provider
                    .entry(cluster.provider.clone())
                    .or_default()
                    .push(key.clone());
            }
        }
        let mut provider_positions = BTreeMap::<String, usize>::new();
        for (index, query) in self.state.queries.iter().enumerate() {
            if let Some(cluster) = self
                .state
                .scheduler_v3
                .clusters
                .values()
                .find(|cluster| cluster.variants.iter().any(|variant| variant == query))
            {
                provider_positions
                    .entry(cluster.provider.clone())
                    .or_insert(index);
            }
        }
        let mut local = BTreeMap::<String, usize>::new();
        loop {
            if batch.len() >= quota {
                break;
            }
            let mut providers: Vec<(&String, &Vec<String>)> = by_provider
                .iter()
                .filter(|(_, keys)| keys.iter().any(|key| !batch.contains(key)))
                .collect();
            providers.sort_by(|(left, _), (right, _)| {
                let left_priority = by_provider
                    .get(*left)
                    .is_some_and(|keys| keys.iter().any(|key| self.cluster_is_priority(key)));
                let right_priority = by_provider
                    .get(*right)
                    .is_some_and(|keys| keys.iter().any(|key| self.cluster_is_priority(key)));
                let left_local = local.get(*left).copied().unwrap_or(0);
                let right_local = local.get(*right).copied().unwrap_or(0);
                let left_global = self
                    .state
                    .scheduler_v3
                    .providers
                    .get(*left)
                    .map_or(0, |stat| stat.attempts);
                let right_global = self
                    .state
                    .scheduler_v3
                    .providers
                    .get(*right)
                    .map_or(0, |stat| stat.attempts);
                right_priority
                    .cmp(&left_priority)
                    .then_with(|| left_local.cmp(&right_local))
                    .then_with(|| left_global.cmp(&right_global))
                    .then_with(|| {
                        provider_positions
                            .get(*left)
                            .copied()
                            .unwrap_or(usize::MAX)
                            .cmp(
                                &provider_positions
                                    .get(*right)
                                    .copied()
                                    .unwrap_or(usize::MAX),
                            )
                    })
                    .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
            });
            let Some((provider, keys)) = providers.first().copied() else {
                break;
            };
            let Some(key) = keys.iter().find(|key| !batch.contains(*key)).cloned() else {
                break;
            };
            batch.push(key);
            *local.entry(provider.clone()).or_default() += 1;
        }
    }

    fn add_fair_clusters(&self, seen: &[String], quota: usize, batch: &mut Vec<String>) {
        let mut added = 0;
        for key in seen {
            if batch.len() >= quota || batch.contains(key) {
                continue;
            }
            if self.cluster_share_allowed(key, batch) {
                batch.push(key.clone());
                added += 1;
                if added >= quota {
                    break;
                }
            }
        }
        if batch.len() < quota {
            for key in seen {
                if batch.len() >= quota || batch.contains(key) {
                    continue;
                }
                batch.push(key.clone());
            }
        }
    }

    fn add_score_clusters(&self, seen: &[String], limit: usize, batch: &mut Vec<String>) {
        for key in seen {
            if batch.len() >= limit {
                break;
            }
            if !batch.contains(key) && self.cluster_share_allowed(key, batch) {
                batch.push(key.clone());
            }
        }
    }

    fn cluster_is_priority(&self, key: &str) -> bool {
        if self.cluster_static_rank(key) < usize::MAX {
            return true;
        }
        self.state
            .scheduler_v3
            .clusters
            .get(key)
            .is_some_and(|cluster| {
                cluster.variants.iter().any(|query| {
                    self.config
                        .packs
                        .custom
                        .iter()
                        .any(|custom| custom.eq_ignore_ascii_case(query))
                })
            })
    }

    fn cluster_static_rank(&self, key: &str) -> usize {
        let Some(cluster) = self.state.scheduler_v3.clusters.get(key) else {
            return usize::MAX;
        };
        let has_evidence = cluster.variants.iter().any(|query| {
            self.state
                .scheduler_v2
                .queries
                .get(query)
                .is_some_and(|stat| {
                    stat.observed > 0 || stat.scan_attempts > 0 || stat.validation_done > 0
                })
        });
        if has_evidence {
            return usize::MAX;
        }
        cluster
            .variants
            .iter()
            .filter_map(|query| top_yield_rank(query))
            .min()
            .map(|rank| rank.saturating_add(1))
            .unwrap_or(usize::MAX)
    }

    fn cluster_share_allowed(&self, key: &str, batch: &[String]) -> bool {
        let Some(cluster) = self.state.scheduler_v3.clusters.get(key) else {
            return false;
        };
        let mut window = self.state.scheduler_v3.selection_window.clone();
        window.extend(batch.iter().cloned());
        let recent = if window.len() > 40 {
            &window[window.len() - 40..]
        } else {
            window.as_slice()
        };
        let cluster_count = recent.iter().filter(|item| *item == key).count();
        if cluster_count as f64 > recent.len() as f64 * self.config.max_cluster_share {
            return false;
        }
        let provider_names: BTreeMap<&str, &str> = self
            .state
            .scheduler_v3
            .clusters
            .iter()
            .map(|(key, value)| (key.as_str(), value.provider.as_str()))
            .collect();
        let provider_count = recent
            .iter()
            .filter(|item| {
                provider_names.get(item.as_str()).copied() == Some(cluster.provider.as_str())
            })
            .count();
        let provider_total = recent
            .iter()
            .filter(|item| provider_names.contains_key(item.as_str()))
            .count();
        provider_total == 0
            || provider_count as f64 <= provider_total as f64 * self.config.max_provider_share
    }

    fn compare_cluster_debt(&self, left: &String, right: &String, now: u64) -> std::cmp::Ordering {
        let left_debt = self.cluster_debt(left, now);
        let right_debt = self.cluster_debt(right, now);
        right_debt
            .cmp(&left_debt)
            .then_with(|| {
                self.cluster_score(right)
                    .partial_cmp(&self.cluster_score(left))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.cmp(right))
    }

    fn compare_cluster_score(&self, left: &String, right: &String, now: u64) -> std::cmp::Ordering {
        self.cluster_score(right)
            .partial_cmp(&self.cluster_score(left))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                self.cluster_debt(right, now)
                    .cmp(&self.cluster_debt(left, now))
            })
            .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
    }

    fn cluster_debt(&self, key: &str, now: u64) -> u64 {
        self.state
            .scheduler_v3
            .clusters
            .get(key)
            .map_or(0, |cluster| now.saturating_sub(cluster.last_attempt_round))
    }

    fn effective_fair_window(&self) -> u64 {
        if self.config.fair_window_rounds > 0 {
            return u64::from(self.config.fair_window_rounds);
        }
        let fair_slots =
            ((self.config.batch_size as f64 * self.config.fair_ratio).floor() as usize).max(1);
        (8.0_f64)
            .max((self.state.scheduler_v3.clusters.len() as f64 / fair_slots as f64 * 1.25).ceil())
            as u64
    }

    fn cluster_score(&self, key: &str) -> f64 {
        let Some(cluster) = self.state.scheduler_v3.clusters.get(key) else {
            return 0.0;
        };
        let downstream = cluster.variants.iter().any(|query| {
            self.state
                .scheduler_v2
                .queries
                .get(query)
                .is_some_and(|stat| {
                    stat.observed > 0 || stat.scan_attempts > 0 || stat.validation_done > 0
                })
        });
        if downstream {
            return cluster
                .variants
                .iter()
                .filter(|query| {
                    self.state
                        .scheduler_v2
                        .queries
                        .get(*query)
                        .is_some_and(|stat| {
                            stat.observed > 0 || stat.scan_attempts > 0 || stat.validation_done > 0
                        })
                })
                .map(|query| self.query_quality(query))
                .fold(SCORE_FLOOR, f64::max);
        }
        let n = f64::from(cluster.attempts);
        let s = f64::from(cluster.successes);
        let p =
            (s + self.config.prior_alpha) / (n + self.config.prior_alpha + self.config.prior_beta);
        let avg = if cluster.attempts == 0 {
            0.0
        } else {
            (cluster.unique_new as f64 / n).min(20.0)
        };
        p * (1.0 + 0.25 * avg / 20.0)
    }

    fn select_variant_for_cluster(
        &self,
        cluster_key: &str,
        lane: &str,
        now: u64,
    ) -> Option<String> {
        let cluster = self.state.scheduler_v3.clusters.get(cluster_key)?;
        let active = if cluster.active_variants.is_empty() {
            &cluster.variants
        } else {
            &cluster.active_variants
        };
        let eligible_all: Vec<&String> = cluster
            .variants
            .iter()
            .filter(|query| self.is_eligible_variant(query, now))
            .collect();
        if eligible_all.is_empty() {
            return None;
        }
        let mut candidates: Vec<&String> = active
            .iter()
            .filter(|query| self.is_eligible_variant(query, now))
            .collect();
        for query in &eligible_all {
            if candidates.iter().any(|candidate| *candidate == *query) {
                continue;
            }
            if !self
                .state
                .scheduler_v3
                .variants
                .get(*query)
                .is_some_and(|variant| variant.probe_due)
            {
                continue;
            }
            candidates.push(*query);
        }
        if candidates.is_empty() {
            return None;
        }
        if let Some(query) = eligible_all.iter().find(|query| {
            self.state
                .scheduler_v3
                .variants
                .get(**query)
                .is_some_and(|variant| variant.probe_due)
        }) {
            return Some((*query).clone());
        }
        if lane == "cold" {
            return eligible_all
                .iter()
                .find(|query| **query == &cluster.representative)
                .map(|query| (*query).clone())
                .or_else(|| eligible_all.first().map(|query| (*query).clone()));
        }
        if lane == "fair" {
            let mut fair = eligible_all.clone();
            fair.sort_by(|left, right| {
                let left_probe = self
                    .state
                    .scheduler_v3
                    .variants
                    .get(*left)
                    .is_some_and(|variant| variant.probe_due);
                let right_probe = self
                    .state
                    .scheduler_v3
                    .variants
                    .get(*right)
                    .is_some_and(|variant| variant.probe_due);
                right_probe
                    .cmp(&left_probe)
                    .then_with(|| {
                        let left_attempts = self
                            .state
                            .scheduler_v3
                            .variants
                            .get(*left)
                            .map_or(0, |variant| variant.attempts);
                        let right_attempts = self
                            .state
                            .scheduler_v3
                            .variants
                            .get(*right)
                            .map_or(0, |variant| variant.attempts);
                        left_attempts.cmp(&right_attempts)
                    })
                    .then_with(|| {
                        let left_last = self
                            .state
                            .scheduler_v3
                            .variants
                            .get(*left)
                            .map_or(0, |variant| variant.last_attempt_round);
                        let right_last = self
                            .state
                            .scheduler_v3
                            .variants
                            .get(*right)
                            .map_or(0, |variant| variant.last_attempt_round);
                        left_last.cmp(&right_last)
                    })
                    .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
            });
            return fair.first().map(|query| (*query).clone());
        }
        candidates
            .iter()
            .max_by(|left, right| {
                self.variant_score(left)
                    .partial_cmp(&self.variant_score(right))
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| stable_hash(right).cmp(&stable_hash(left)))
            })
            .map(|query| (*query).clone())
    }

    fn variant_score(&self, query: &str) -> f64 {
        if let Some(stat) = self.state.stats.get(query)
            && (stat.scans > 0 || stat.validated > 0 || stat.accepted > 0)
        {
            return stat.quality_score(&self.config.quality);
        }
        let Some(variant) = self.state.scheduler_v3.variants.get(query) else {
            return 0.2;
        };
        (f64::from(variant.successes) + self.config.prior_alpha)
            / (f64::from(variant.attempts) + self.config.prior_alpha + self.config.prior_beta)
    }

    /// Select only current-context cold queries for discovery-only coverage.
    pub fn next_coverage_batch(&mut self, size: usize) -> Vec<String> {
        let size = if size == 0 {
            self.config.batch_size
        } else {
            size
        };
        self.tick_cooldowns();
        self.state.scheduler_v2.round = self.state.scheduler_v2.round.saturating_add(1);
        let now = self.state.scheduler_v2.round;
        let mut cold: Vec<String> = self
            .state
            .queries
            .iter()
            .filter(|query| self.is_eligible(query, now) && self.is_cold_in_context(query))
            .cloned()
            .collect();
        self.rotate_untouched(&mut cold);
        let batch: Vec<String> = cold.into_iter().take(size).collect();
        self.advance_rotation(&batch);
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        batch
    }

    /// Record one query execution and its new-repository hits.
    pub fn record_run(&mut self, query: &str, new_repos: u64) {
        if query.is_empty() {
            return;
        }
        let barren_rounds = self.config.barren_rounds;
        let cooldown_rounds = self.config.cooldown_rounds;
        let now = self.state.scheduler_v2.round;
        let mut cooling = false;
        {
            let stat = self.state.stats.entry(query.to_owned()).or_default();
            stat.runs += 1;
            stat.hits += new_repos;
            stat.recent.push(new_repos);
            if stat.recent.len() > 10 {
                let excess = stat.recent.len() - 10;
                stat.recent.drain(0..excess);
            }
            if new_repos > 0 {
                stat.last_hit = local_timestamp();
            }
            if !self.config.python_scheduler && stat_is_barren(stat, barren_rounds) {
                stat.cooldown = stat.cooldown.max(cooldown_rounds);
                cooling = true;
            }
        }
        let context = self
            .state
            .scheduler_v2
            .queries
            .entry(query.to_owned())
            .or_default();
        context.observed = context.observed.saturating_add(1);
        context.last_attempt_round = now;
        context.last_observed_round = now;
        context.retry_after_round = 0;
        context.error_streak = 0;
        context.probe_due = false;
        context.cooldown_until_round = 0;
        if context.last_selected_round == 0 {
            context.last_selected_round = now;
        }
        context.coverage = CoverageStatus::Seen;
        if new_repos > 0 {
            context.success = context.success.saturating_add(1);
            context.hits = context.hits.saturating_add(new_repos);
            context.zero_streak = 0;
        } else {
            context.zero_streak = context.zero_streak.saturating_add(1);
            if cooling {
                context.zero_streak = 0;
            }
        }
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        self.record_cluster_run(query, new_repos);
    }

    /// Record one repository that passed discovery and was queued for scanning.
    pub fn record_keyword_accept(&mut self, query: &str) {
        if query.is_empty() {
            return;
        }
        let stat = self.state.stats.entry(query.to_owned()).or_default();
        stat.accepted = stat.accepted.saturating_add(1);
        stat.run_accepted = stat.run_accepted.saturating_add(1);
        stat.last_hit = local_timestamp();
    }

    /// Record one repository rejected after its query produced it.
    pub fn record_keyword_rejection(&mut self, query: &str) {
        if query.is_empty() {
            return;
        }
        let stat = self.state.stats.entry(query.to_owned()).or_default();
        stat.rejected = stat.rejected.saturating_add(1);
        stat.run_rejected = stat.run_rejected.saturating_add(1);
    }

    /// Record a search transport error without treating it as a zero-hit run.
    pub fn record_error(&mut self, query: &str) {
        if query.is_empty() {
            return;
        }
        let now = self.state.scheduler_v2.round;
        let error_limit = self.config.error_limit;
        let rest = u64::from(self.config.error_rest_rounds);
        let context = self
            .state
            .scheduler_v2
            .queries
            .entry(query.to_owned())
            .or_default();
        context.error_streak = context.error_streak.saturating_add(1);
        context.last_attempt_round = now;
        context.retry_after_round = now.saturating_add(rest);
        context.probe_due = false;
        context.cooldown_until_round = context.cooldown_until_round.max(now.saturating_add(rest));
        if context.error_streak >= error_limit {
            context.coverage = CoverageStatus::Failed;
        }
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        self.record_cluster_error(query);
    }

    fn record_cluster_run(&mut self, query: &str, new_repos: u64) {
        let Some(key) = self.cluster_key_for_query(query) else {
            return;
        };
        let now = self.state.scheduler_v2.round;
        let cluster_rounds = self.config.barren_rounds;
        let variant_rounds = self.config.barren_rounds.max(1);
        let cooldown = u64::from(self.config.cooldown_rounds);
        if let Some(cluster) = self.state.scheduler_v3.clusters.get_mut(&key) {
            cluster.cold_attempted = true;
            cluster.attempts = cluster.attempts.saturating_add(1);
            cluster.unique_new = cluster.unique_new.saturating_add(new_repos);
            cluster.raw_hits = cluster.raw_hits.saturating_add(new_repos);
            cluster.last_attempt_round = now;
            if new_repos > 0 {
                cluster.successes = cluster.successes.saturating_add(1);
                cluster.zero_streak = 0;
                cluster.last_success_round = now;
            } else {
                cluster.zero_streak = cluster.zero_streak.saturating_add(1);
                if cluster.zero_streak >= cluster_rounds {
                    cluster.cooldown_until_round = now.saturating_add(cooldown);
                    cluster.zero_streak = 0;
                }
            }
        }
        if let Some(variant) = self.state.scheduler_v3.variants.get_mut(query) {
            variant.attempts = variant.attempts.saturating_add(1);
            variant.unique_new = variant.unique_new.saturating_add(new_repos);
            variant.raw_hits = variant.raw_hits.saturating_add(new_repos);
            variant.last_attempt_round = now;
            variant.probe_due = false;
            if new_repos > 0 {
                variant.successes = variant.successes.saturating_add(1);
                variant.zero_streak = 0;
            } else {
                variant.zero_streak = variant.zero_streak.saturating_add(1);
                if variant.zero_streak >= variant_rounds {
                    variant.cooldown_until_round = now.saturating_add(cooldown);
                    variant.zero_streak = 0;
                }
            }
        }
        if let Some(provider) = self
            .state
            .scheduler_v3
            .clusters
            .get(&key)
            .map(|cluster| cluster.provider.clone())
        {
            let stat = self
                .state
                .scheduler_v3
                .providers
                .entry(provider)
                .or_default();
            stat.attempts = stat.attempts.saturating_add(1);
        }
    }

    fn record_cluster_error(&mut self, query: &str) {
        let Some(key) = self.cluster_key_for_query(query) else {
            return;
        };
        let now = self.state.scheduler_v2.round;
        let rest = u64::from(self.config.error_rest_rounds);
        if let Some(cluster) = self.state.scheduler_v3.clusters.get_mut(&key) {
            cluster.last_attempt_round = now;
            cluster.cold_attempted = true;
        }
        if let Some(variant) = self.state.scheduler_v3.variants.get_mut(query) {
            variant.last_attempt_round = now;
            variant.cooldown_until_round = now.saturating_add(rest);
        }
    }

    fn cluster_key_for_query(&self, query: &str) -> Option<String> {
        self.state
            .scheduler_v3
            .variants
            .get(query)
            .map(|variant| variant.cluster_key.clone())
            .or_else(|| {
                self.state
                    .scheduler_v3
                    .clusters
                    .values()
                    .find(|cluster| cluster.variants.iter().any(|item| item == query))
                    .map(|cluster| cluster.cluster_key.clone())
            })
            .or_else(|| {
                self.config
                    .cluster_scheduling
                    .then(|| describe_cluster(query).key)
            })
    }

    /// Record repositories scanned from a query (populated by the pipeline).
    pub fn record_scan(&mut self, query: &str, survivors: u64) {
        if query.is_empty() {
            return;
        }
        let stat = self.state.stats.entry(query.to_owned()).or_default();
        stat.scans += 1;
        stat.survivors += survivors;
        let context = self
            .state
            .scheduler_v2
            .queries
            .entry(query.to_owned())
            .or_default();
        context.scan_attempts = context.scan_attempts.saturating_add(1);
        context.scan_survivors = context.scan_survivors.saturating_add(survivors);
        if survivors > 0 {
            stat.last_hit = local_timestamp();
        }
    }

    /// Record a structured scan failure and open the family circuit when the
    /// configured timeout/TLS threshold is reached.
    pub fn record_scan_failure(
        &mut self,
        query: &str,
        kind: crate::state::FeedbackFailureKind,
    ) -> bool {
        if query.is_empty() {
            return false;
        }
        let key = query_family_key(query);
        let now = self.state.scheduler_v2.round;
        if matches!(
            kind,
            crate::state::FeedbackFailureKind::CloneTimeout
                | crate::state::FeedbackFailureKind::CloneTls
        ) {
            let stat = self.state.stats.entry(query.to_owned()).or_default();
            stat.failure_timeouts = stat.failure_timeouts.saturating_add(1);
        }
        let window = self.config.family_timeout_window as usize;
        let limit = self.config.family_timeout_limit as usize;
        let block = u64::from(self.config.family_block_rounds);
        let mut opened = false;
        let family = self
            .state
            .scheduler_v4
            .families
            .entry(key.clone())
            .or_insert_with(|| crate::state::FamilyState {
                family_key: key,
                ..crate::state::FamilyState::default()
            });
        family.last_failure_round = now;
        family.failure_window.push(kind);
        if family.failure_window.len() > window {
            let excess = family.failure_window.len() - window;
            family.failure_window.drain(0..excess);
        }
        let timeout_like = family
            .failure_window
            .iter()
            .filter(|item| {
                matches!(
                    item,
                    crate::state::FeedbackFailureKind::CloneTimeout
                        | crate::state::FeedbackFailureKind::CloneTls
                )
            })
            .count();
        if timeout_like >= limit {
            family.blocked_until_round = now.saturating_add(block);
            family.probe_due = true;
            opened = true;
        }
        let context = self
            .state
            .scheduler_v2
            .queries
            .entry(query.to_owned())
            .or_default();
        context.scan_failures = context.scan_failures.saturating_add(1);
        context.failure_window.push(kind);
        if context.failure_window.len() > window {
            let excess = context.failure_window.len() - window;
            context.failure_window.drain(0..excess);
        }
        if opened {
            context.timeout_streak = context.timeout_streak.saturating_add(1);
        }
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
        opened
    }

    /// Apply one durable feedback event exactly once and preserve the latest
    /// validation bucket for its finding.
    pub fn apply_feedback(&mut self, item: crate::QueryFeedback) -> bool {
        if !item.event_id.is_empty()
            && self
                .state
                .feedback
                .applied_event_ids
                .iter()
                .any(|event| event == &item.event_id)
        {
            return false;
        }
        if item.scan_event {
            match item.failure {
                Some(crate::state::FeedbackFailureKind::Partial) => {
                    self.record_scan(&item.query, item.survivors);
                    self.record_scan_failure(
                        &item.query,
                        crate::state::FeedbackFailureKind::Partial,
                    );
                }
                Some(kind) => {
                    self.record_scan_failure(&item.query, kind);
                }
                None => self.record_scan(&item.query, item.survivors),
            }
        }
        let validation_done = if item.validation_done == 0 {
            item.valid
                .saturating_add(item.invalid)
                .saturating_add(item.unverifiable)
        } else {
            item.validation_done
        };
        if validation_done > 0 && !item.finding_key.is_empty() {
            let old = self
                .state
                .feedback
                .finding_states
                .get(&item.finding_key)
                .cloned()
                .unwrap_or_default();
            if item.generation > old.generation {
                let new_bucket = if item.valid > 0 {
                    crate::state::ValidationBucket::Valid
                } else if item.invalid > 0 {
                    crate::state::ValidationBucket::Invalid
                } else {
                    crate::state::ValidationBucket::Unverifiable
                };
                let old_valid = i64::from(matches!(
                    old.bucket,
                    Some(crate::state::ValidationBucket::Valid)
                ));
                let old_invalid = i64::from(matches!(
                    old.bucket,
                    Some(crate::state::ValidationBucket::Invalid)
                ));
                let old_unverifiable = i64::from(matches!(
                    old.bucket,
                    Some(crate::state::ValidationBucket::Unverifiable)
                ));
                let new_valid =
                    i64::from(matches!(new_bucket, crate::state::ValidationBucket::Valid));
                let new_invalid = i64::from(matches!(
                    new_bucket,
                    crate::state::ValidationBucket::Invalid
                ));
                let new_unverifiable = i64::from(matches!(
                    new_bucket,
                    crate::state::ValidationBucket::Unverifiable
                ));
                self.adjust_validation(
                    &item.query,
                    i64::from(old.bucket.is_none()),
                    new_valid - old_valid,
                    new_invalid - old_invalid,
                    new_unverifiable - old_unverifiable,
                    i64::try_from(item.high_value).unwrap_or(i64::MAX) - old_valid,
                );
                self.state.feedback.finding_states.insert(
                    item.finding_key,
                    crate::state::FindingValidationState {
                        generation: item.generation,
                        bucket: Some(new_bucket),
                    },
                );
            }
        } else if validation_done > 0 {
            // Legacy events have no finding identity; apply their aggregate
            // counts once, still respecting event-id idempotency above.
            self.adjust_validation(
                &item.query,
                i64::try_from(validation_done).unwrap_or(i64::MAX),
                i64::try_from(item.valid).unwrap_or(i64::MAX),
                i64::try_from(item.invalid).unwrap_or(i64::MAX),
                i64::try_from(item.unverifiable).unwrap_or(i64::MAX),
                i64::try_from(item.high_value).unwrap_or(i64::MAX),
            );
        }
        if !item.event_id.is_empty() {
            self.state.feedback.last_event_id = item.event_id.clone();
            self.state.feedback.applied_event_ids.push(item.event_id);
            if self.state.feedback.applied_event_ids.len() > 20_000 {
                let excess = self.state.feedback.applied_event_ids.len() - 20_000;
                self.state.feedback.applied_event_ids.drain(0..excess);
            }
        }
        self.state.feedback.revision = self.state.feedback.revision.saturating_add(1);
        true
    }

    /// Mark a successful repository scan as recovery for its family.
    pub fn record_family_success(&mut self, query: &str) {
        let key = query_family_key(query);
        if let Some(family) = self.state.scheduler_v4.families.get_mut(&key) {
            family.blocked_until_round = 0;
            family.probe_due = false;
            family.failure_window.clear();
        }
        if let Some(context) = self.state.scheduler_v2.queries.get_mut(query) {
            context.timeout_streak = 0;
        }
    }

    /// Whether a query's family is currently blocked for clone admission.
    pub fn family_blocked(&self, query: &str) -> bool {
        let key = query_family_key(query);
        self.state
            .scheduler_v4
            .families
            .get(&key)
            .is_some_and(|family| family.blocked_until_round > self.state.scheduler_v2.round)
    }

    /// Record one validation outcome for a query.
    pub fn record_validation(&mut self, query: &str, valid: bool, high_value: bool) {
        self.adjust_validation(
            query,
            1,
            i64::from(valid),
            i64::from(!valid),
            0,
            i64::from(high_value),
        );
    }

    /// Apply a validation bucket delta after replacing a finding's latest state.
    pub fn adjust_validation(
        &mut self,
        query: &str,
        validated_delta: i64,
        valid_delta: i64,
        invalid_delta: i64,
        unverifiable_delta: i64,
        high_value_delta: i64,
    ) {
        if query.is_empty() {
            return;
        }
        let low_quality_rate = self.config.low_quality_rate;
        let cooldown_rounds = self.config.cooldown_rounds;
        let stat = self.state.stats.entry(query.to_owned()).or_default();
        stat.validated = apply_i64_delta(stat.validated, validated_delta);
        stat.valid = apply_i64_delta(stat.valid, valid_delta);
        stat.invalid = apply_i64_delta(stat.invalid, invalid_delta);
        stat.unverifiable = apply_i64_delta(stat.unverifiable, unverifiable_delta);
        stat.high_value = apply_i64_delta(stat.high_value, high_value_delta);
        let context = self
            .state
            .scheduler_v2
            .queries
            .entry(query.to_owned())
            .or_default();
        context.validation_done = apply_i64_delta(context.validation_done, validated_delta);
        context.valid = apply_i64_delta(context.valid, valid_delta);
        context.invalid = apply_i64_delta(context.invalid, invalid_delta);
        context.unverifiable = apply_i64_delta(context.unverifiable, unverifiable_delta);
        context.high_value = apply_i64_delta(context.high_value, high_value_delta);
        if stat_is_low_quality(stat, low_quality_rate) {
            stat.cooldown = stat.cooldown.max(cooldown_rounds);
            context.cooldown_until_round = context.cooldown_until_round.max(
                self.state
                    .scheduler_v2
                    .round
                    .saturating_add(u64::from(cooldown_rounds)),
            );
        }
        self.state.scheduler_v2.revision = self.state.scheduler_v2.revision.saturating_add(1);
    }

    /// Record scan and validation feedback in one call.
    pub fn record_outcome(&mut self, query: &str, survivors: u64, valid: bool, high_value: bool) {
        self.record_scan(query, survivors);
        if valid || high_value {
            self.record_validation(query, valid, high_value);
        }
    }

    /// Number of widget pages worth requesting for `query`.
    pub fn suggest_pages(&self, query: &str, default: u32) -> u32 {
        self.state.stats.get(query).map_or_else(
            || self.config.probe_pages.min(default),
            |stat| {
                if stat.runs == 0 {
                    self.config.probe_pages.min(default)
                } else {
                    stat.suggested_pages().max(stat.page_cursor).min(default)
                }
            },
        )
    }

    /// Whether `query` is in a barren run window.
    pub fn is_barren(&self, query: &str) -> bool {
        self.state
            .stats
            .get(query)
            .is_some_and(|stat| stat_is_barren(stat, self.config.barren_rounds))
    }

    /// Whether `query` is below the validation quality threshold.
    pub fn is_low_quality(&self, query: &str) -> bool {
        self.state
            .stats
            .get(query)
            .is_some_and(|stat| stat_is_low_quality(stat, self.config.low_quality_rate))
    }

    /// Whether at least one enabled query is currently cooling down.
    ///
    /// A caller that sees an empty batch should keep ticking cooldowns while
    /// this is true instead of declaring the query space exhausted.
    pub fn has_cooling_queries(&self) -> bool {
        let query_cooling = self.state.queries.iter().any(|query| {
            !self.disabled.contains(&query.to_lowercase())
                && (self
                    .state
                    .stats
                    .get(query)
                    .is_some_and(|stat| stat.cooldown > 0)
                    || self
                        .state
                        .scheduler_v2
                        .queries
                        .get(query)
                        .is_some_and(|stat| {
                            stat.coverage != CoverageStatus::Failed
                                && stat.retry_after_round > self.state.scheduler_v2.round
                                || stat.cooldown_until_round > self.state.scheduler_v2.round
                        }))
        });
        if query_cooling {
            return true;
        }
        self.config.cluster_scheduling
            && self
                .state
                .scheduler_v3
                .clusters
                .values()
                .any(|cluster| cluster.cooldown_until_round > self.state.scheduler_v2.round)
    }

    /// Whether an eligible query has never run.
    ///
    /// A dry round should not end discovery while such a query exists; unlike
    /// re-running a known dry query, it has not had a chance to produce a new
    /// repository yet.
    pub fn has_unrun_eligible_queries(&self) -> bool {
        if self.config.word_coverage {
            return self.state.queries.iter().any(|query| {
                self.is_eligible(query, self.state.scheduler_v2.round)
                    && (self.is_cold_in_context(query)
                        || self
                            .state
                            .stats
                            .get(query)
                            .is_some_and(|stat| stat.page_cursor > 1))
            });
        }
        if self.config.cluster_scheduling && !self.state.scheduler_v3.clusters.is_empty() {
            if self
                .state
                .scheduler_v3
                .variants
                .values()
                .any(|variant| variant.probe_due)
            {
                return true;
            }
            return self
                .state
                .scheduler_v3
                .clusters
                .values()
                .any(|cluster| !cluster.cold_attempted);
        }
        self.state.queries.iter().any(|query| {
            self.is_eligible(query, self.state.scheduler_v2.round)
                && (self.is_cold_in_context(query)
                    || self
                        .state
                        .stats
                        .get(query)
                        .is_some_and(|stat| stat.page_cursor > 1))
        })
    }

    /// Scheduler status of one query.
    pub fn status(&self, query: &str) -> QueryStatus {
        if self.disabled.contains(&query.to_lowercase()) {
            return QueryStatus::Disabled;
        }
        let Some(stat) = self.state.stats.get(query) else {
            return QueryStatus::Unused;
        };
        if stat.cooldown > 0 {
            return QueryStatus::Cooldown;
        }
        if stat_is_low_quality(stat, self.config.low_quality_rate) {
            return QueryStatus::LowQuality;
        }
        if stat_is_barren(stat, self.config.barren_rounds) {
            return QueryStatus::Barren;
        }
        if stat.runs > 0 {
            QueryStatus::Active
        } else {
            QueryStatus::Unused
        }
    }

    /// Provenance string of `query`, matching 0.3.0's `_query_source`.
    pub fn query_source(&self, query: &str) -> &str {
        if let Some(meta) = self.state.query_meta.get(query)
            && !meta.source.is_empty()
        {
            return &meta.source;
        }
        if self.priority.iter().any(|priority| priority == query) {
            return "custom";
        }
        if self.builtin.contains(query) {
            return "builtin";
        }
        "learned"
    }

    /// Advance all cooldowns by one round.
    ///
    /// A cooldown that reaches zero clears the recent-hit window, so the query
    /// gets a fresh chance instead of remaining permanently barren.
    pub fn tick_cooldowns(&mut self) {
        for stat in self.state.stats.values_mut() {
            if stat.cooldown > 0 {
                stat.cooldown -= 1;
                if stat.cooldown == 0 {
                    stat.recent.clear();
                }
            }
        }
    }

    fn tick_python_cooldowns(&mut self) {
        for stat in self.state.stats.values_mut() {
            if stat.cooldown > 0 {
                stat.cooldown -= 1;
            }
        }
    }

    /// Rotate untouched queries from the persisted cursor.
    fn rotate_untouched(&self, queries: &mut [String]) {
        if queries.is_empty() {
            return;
        }
        let positions: BTreeMap<&str, usize> = self
            .state
            .queries
            .iter()
            .enumerate()
            .map(|(index, query)| (query.as_str(), index))
            .collect();
        let total = self.state.queries.len().max(1);
        let start = self.state.cursor % total;
        queries.sort_by_key(|query| {
            let position = positions.get(query.as_str()).copied().unwrap_or(0);
            ((position + total - start) % total, position)
        });
    }

    /// Increment the stalled-round counter.
    pub fn mark_stalled(&mut self) -> u32 {
        self.state.stalled_rounds = self.state.stalled_rounds.saturating_add(1);
        self.state.stalled_rounds
    }

    /// Reset the stalled-round counter.
    pub fn reset_stalled(&mut self) {
        self.state.stalled_rounds = 0;
    }

    /// Clear every query's per-run/cooldown evidence after a window widening.
    pub fn revive_window_queries(&mut self) {
        for stat in self.state.stats.values_mut() {
            stat.recent.clear();
            stat.cooldown = 0;
            stat.run_accepted = 0;
            stat.run_rejected = 0;
        }
        self.state.stalled_rounds = 0;
        self.state.terminal_reason.clear();
        self.state.window_generation = self.state.window_generation.saturating_add(1);
    }

    /// Record a terminal stop reason.
    pub fn set_terminal(&mut self, reason: impl Into<String>) {
        self.state.terminal_reason = reason.into();
    }

    /// Try to add a bounded batch of new queries.
    ///
    /// `reason` is recorded in the replenishment history (for example
    /// `stalled` or `query_pool_empty`). When nothing can be added the result
    /// carries the stop reason and the engine's terminal reason is updated,
    /// except for `auto_replenish_disabled`, which 0.3.0 did not mark terminal.
    pub fn replenish(&mut self, reason: &str) -> ReplenishResult {
        self.replenish_with_context(reason, &[], false)
    }

    /// Replenish the pool, optionally using context and target-aware budgets.
    pub fn replenish_with_context(
        &mut self,
        reason: &str,
        context_repos: &[ContextRepo],
        target_pending: bool,
    ) -> ReplenishResult {
        let mut extended_rounds = false;
        let mut extended_queries = false;
        if !self.config.auto_replenish {
            return ReplenishResult {
                reason: "auto_replenish_disabled".to_owned(),
                generation: self.state.generation,
                round: self.state.replenish_rounds_used,
                round_limit: self.config.replenish_rounds,
                query_cap: self.config.max_queries,
                ..ReplenishResult::default()
            };
        }
        if self.state.replenish_rounds_used >= self.config.replenish_rounds {
            if target_pending
                && self.config.target_aware_replenish
                && self.config.replenish_rounds < self.config.target_replenish_hard_rounds
            {
                self.config.replenish_rounds = (self.config.replenish_rounds
                    + self.config.target_replenish_step)
                    .min(self.config.target_replenish_hard_rounds);
                extended_rounds = true;
            } else {
                let terminal = if target_pending && self.config.target_aware_replenish {
                    "hard_cap_reached"
                } else {
                    "replenish_budget_exhausted"
                };
                self.state.terminal_reason = terminal.to_owned();
                return ReplenishResult {
                    reason: terminal.to_owned(),
                    generation: self.state.generation,
                    round: self.state.replenish_rounds_used,
                    round_limit: self.config.replenish_rounds,
                    query_cap: self.config.max_queries,
                    extended_rounds,
                    extended_queries,
                    ..ReplenishResult::default()
                };
            }
        }
        if self.state.queries.len() >= self.config.max_queries {
            if target_pending
                && self.config.target_aware_replenish
                && self.config.max_queries < self.config.target_replenish_hard_queries
            {
                self.config.max_queries = (self.config.max_queries
                    + self.config.target_replenish_query_step)
                    .min(self.config.target_replenish_hard_queries);
                extended_queries = true;
            } else {
                self.state.terminal_reason = "query_space_exhausted".to_owned();
                return ReplenishResult {
                    reason: "query_space_exhausted".to_owned(),
                    generation: self.state.generation,
                    round: self.state.replenish_rounds_used,
                    round_limit: self.config.replenish_rounds,
                    query_cap: self.config.max_queries,
                    extended_rounds,
                    extended_queries,
                    ..ReplenishResult::default()
                };
            }
        }
        let batch_limit = self.config.replenish_batch;
        let top = self.top_queries(12);
        let context = if context_repos.is_empty() {
            self.state.context_repos.as_slice()
        } else {
            context_repos
        };
        let mut candidates = replenish_candidates_with_context(
            &self.state.queries,
            &self.suffixes,
            &top,
            context,
            self.config.context_mining,
            false,
            batch_limit.saturating_mul(8),
        );
        // Context mining is a discovery source, not a reason to jump curated
        // provider/env/host candidates. Reserve a small number of context
        // candidates after the curated packs so genuinely new terms still get
        // a chance without turning replenishment into context-noise expansion.
        if self.config.context_mining {
            let context_reserve = context_candidates(context, batch_limit.min(4));
            if !context_reserve.is_empty() {
                let curated_limit = batch_limit.saturating_sub(context_reserve.len()).max(1);
                let mut reordered = candidates
                    .iter()
                    .take(curated_limit)
                    .cloned()
                    .collect::<Vec<_>>();
                for candidate in context_reserve {
                    if !reordered.iter().any(|item| item.text == candidate.text) {
                        reordered.push(candidate);
                    }
                }
                for candidate in candidates.drain(..).skip(curated_limit) {
                    if !reordered.iter().any(|item| item.text == candidate.text) {
                        reordered.push(candidate);
                    }
                }
                candidates = reordered;
            }
        }
        let next_generation = self.state.generation + 1;
        let mut added = Vec::new();
        let mut packs = Vec::new();
        let mut context_added = 0_usize;
        for candidate in candidates {
            if self.is_low_signal(&candidate.text) && self.query_source(&candidate.text) != "custom"
            {
                continue;
            }
            if self.config.cluster_scheduling {
                let descriptor = describe_cluster(&candidate.text);
                if candidate.pack == "context"
                    && self
                        .state
                        .scheduler_v3
                        .clusters
                        .contains_key(&descriptor.key)
                {
                    // Context may introduce a new cluster, but must not add
                    // another spelling to an already-covered cluster.
                    continue;
                }
                if let Some(cluster) = self.state.scheduler_v3.clusters.get(&descriptor.key) {
                    if cluster.variants.len() >= self.config.max_variants_per_cluster {
                        continue;
                    }
                } else if self.state.scheduler_v3.clusters.len() >= self.config.max_clusters {
                    continue;
                }
            }
            if candidate.pack == "context" && context_added >= 4 {
                continue;
            }
            if self.add_queries_with_generation(
                std::slice::from_ref(&candidate.text),
                &candidate.source,
                &candidate.pack,
                next_generation,
            ) > 0
            {
                if let Some(variant) = self.state.scheduler_v3.variants.get_mut(&candidate.text) {
                    variant.probe_due = true;
                }
                if candidate.pack == "context" {
                    context_added += 1;
                }
                added.push(candidate.text);
                packs.push(candidate.pack);
            }
            if added.len() >= batch_limit {
                break;
            }
        }
        if !added.is_empty() {
            // The probe flag is set after the initial insertion. Refresh active
            // variants so a newly added probe is immediately selectable.
            sync_clusters(&mut self.state, &self.config);
        }
        if added.is_empty() {
            self.state.terminal_reason = "query_space_exhausted".to_owned();
            return ReplenishResult {
                reason: "query_space_exhausted".to_owned(),
                generation: self.state.generation,
                round: self.state.replenish_rounds_used,
                round_limit: self.config.replenish_rounds,
                query_cap: self.config.max_queries,
                extended_rounds,
                extended_queries,
                ..ReplenishResult::default()
            };
        }
        self.state.generation += 1;
        self.state.replenish_rounds_used += 1;
        self.state.stalled_rounds = 0;
        self.state.terminal_reason.clear();
        packs.sort();
        packs.dedup();
        let count = added.len();
        let event = ReplenishEvent {
            at: local_timestamp(),
            reason: reason.to_owned(),
            count: count as u64,
            packs: packs.clone(),
            generation: self.state.generation,
            round: self.state.replenish_rounds_used,
        };
        self.state.replenish_history.push(event);
        if self.state.replenish_history.len() > 100 {
            let excess = self.state.replenish_history.len() - 100;
            self.state.replenish_history.drain(0..excess);
        }
        ReplenishResult {
            added,
            count,
            reason: reason.to_owned(),
            packs,
            generation: self.state.generation,
            round: self.state.replenish_rounds_used,
            round_limit: self.config.replenish_rounds,
            query_cap: self.config.max_queries,
            extended_rounds,
            extended_queries,
        }
    }

    /// Aggregate counters for snapshots and event payloads.
    pub fn summary(&self) -> EngineSummary {
        let mut summary = EngineSummary {
            queries: self.state.queries.len(),
            generation: self.state.generation,
            replenish_rounds: self.state.replenish_rounds_used,
            stalled_rounds: self.state.stalled_rounds,
            terminal_reason: self.state.terminal_reason.clone(),
            scheduler_round: self.state.scheduler_v2.round,
            context_epoch: self.state.scheduler_v2.context_epoch,
            context_failed: self.coverage_failed() as u64,
            coverage_complete: self.coverage_complete(),
            ..EngineSummary::default()
        };
        for stat in self.state.stats.values() {
            if stat.runs > 0 {
                summary.seen_queries += 1;
            }
            summary.total_runs += u64::from(stat.runs);
            summary.total_hits += stat.hits;
        }
        for query in &self.state.queries {
            match self.status(query) {
                QueryStatus::Barren => summary.barren += 1,
                QueryStatus::Active => summary.active += 1,
                QueryStatus::Cooldown => summary.cooldown += 1,
                QueryStatus::LowQuality => summary.low_quality += 1,
                QueryStatus::Disabled => summary.disabled += 1,
                QueryStatus::Unused => {}
            }
        }
        let mut context_seen = 0_u64;
        let mut context_unseen = 0_u64;
        let mut fairness_max_gap = 0_u64;
        for query in &self.state.queries {
            if self.disabled.contains(&query.to_lowercase()) {
                continue;
            }
            match self.state.scheduler_v2.queries.get(query) {
                Some(stat) if stat.coverage == CoverageStatus::Seen => {
                    context_seen += 1;
                    let last = stat.last_selected_round.max(stat.last_attempt_round);
                    fairness_max_gap =
                        fairness_max_gap.max(self.state.scheduler_v2.round.saturating_sub(last));
                }
                Some(stat) if stat.coverage == CoverageStatus::Failed => {}
                _ => context_unseen += 1,
            }
        }
        summary.context_seen = context_seen;
        summary.context_unseen = context_unseen;
        summary.fairness_max_gap = fairness_max_gap;
        summary.clusters_total = self.state.scheduler_v3.clusters.len() as u64;
        summary.clusters_attempted = self
            .state
            .scheduler_v3
            .clusters
            .values()
            .filter(|cluster| cluster.cold_attempted)
            .count() as u64;
        summary.clusters_cold_remaining = summary
            .clusters_total
            .saturating_sub(summary.clusters_attempted);
        summary.cluster_fairness_max_gap = self
            .state
            .scheduler_v3
            .clusters
            .values()
            .filter(|cluster| cluster.attempts > 0)
            .map(|cluster| {
                self.state
                    .scheduler_v2
                    .round
                    .saturating_sub(cluster.last_attempt_round)
            })
            .max()
            .unwrap_or(0);
        summary.fair_window_rounds = if self.config.word_coverage {
            self.effective_query_fair_window(self.state.queries.len())
        } else {
            self.effective_fair_window()
        };
        summary
    }

    fn is_eligible(&self, query: &str, now: u64) -> bool {
        if self.disabled.contains(&query.to_lowercase()) {
            return false;
        }
        if self
            .state
            .stats
            .get(query)
            .is_some_and(|stat| stat.cooldown > 0)
        {
            return false;
        }
        if self
            .state
            .scheduler_v2
            .queries
            .get(query)
            .is_some_and(|stat| stat.cooldown_until_round > now)
        {
            return false;
        }
        self.state
            .scheduler_v2
            .queries
            .get(query)
            .is_none_or(|stat| {
                stat.coverage != CoverageStatus::Failed && stat.retry_after_round <= now
            })
    }

    fn is_eligible_variant(&self, query: &str, now: u64) -> bool {
        self.is_eligible(query, now)
            && self
                .state
                .scheduler_v3
                .variants
                .get(query)
                .is_none_or(|variant| variant.cooldown_until_round <= now)
    }

    fn family_key(&self, query: &str) -> String {
        query_family_key(query)
    }

    fn family_is_available(&self, query: &str) -> bool {
        let key = self.family_key(query);
        let Some(family) = self.state.scheduler_v4.families.get(&key) else {
            return true;
        };
        family.blocked_until_round <= self.state.scheduler_v2.round
    }

    fn is_eligible_cluster(&self, key: &str, now: u64) -> bool {
        let Some(cluster) = self.state.scheduler_v3.clusters.get(key) else {
            return false;
        };
        cluster.cooldown_until_round <= now
            && cluster
                .variants
                .iter()
                .any(|query| self.is_eligible_variant(query, now))
            && cluster
                .variants
                .iter()
                .any(|query| self.family_is_available(query))
    }

    fn is_cold_in_context(&self, query: &str) -> bool {
        self.state
            .scheduler_v2
            .queries
            .get(query)
            .is_none_or(|stat| stat.observed == 0 && stat.coverage != CoverageStatus::Failed)
    }

    /// Whether `query` has no current-context observation yet.
    pub fn is_cold_query(&self, query: &str) -> bool {
        self.is_cold_in_context(query)
    }

    fn last_selected_round(&self, query: &str) -> u64 {
        self.state
            .scheduler_v2
            .queries
            .get(query)
            .map_or(0, |stat| stat.last_selected_round)
    }

    fn query_debt(&self, query: &str, now: u64) -> u64 {
        let last = self.last_selected_round(query);
        if last == 0 {
            now.saturating_add(1)
        } else {
            now.saturating_sub(last)
        }
    }

    fn compare_cold(&self, left: &String, right: &String) -> std::cmp::Ordering {
        let left_rank = self.cold_static_rank(left);
        let right_rank = self.cold_static_rank(right);
        left_rank
            .cmp(&right_rank)
            .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
    }

    fn order_cold_round_robin(&self, cold: Vec<String>) -> Vec<String> {
        let mut prioritized: Vec<String> = cold
            .iter()
            .filter(|query| self.cold_static_rank(query) < usize::MAX)
            .cloned()
            .collect();
        prioritized.sort_by(|left, right| self.compare_cold(left, right));
        let rest: Vec<String> = cold
            .into_iter()
            .filter(|query| !prioritized.iter().any(|item| item == query))
            .collect();

        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for query in rest {
            let provider =
                crate::cluster::normalize_query_text(&crate::cluster::describe(&query).provider);
            let key = if provider.is_empty() {
                format!("unknown:{:016x}", stable_hash(&query))
            } else {
                provider
            };
            groups.entry(key).or_default().push(query);
        }
        for items in groups.values_mut() {
            items.sort_by(|left, right| self.compare_cold(left, right));
        }
        let mut provider_order: Vec<String> = groups.keys().cloned().collect();
        let positions: BTreeMap<&str, usize> = self
            .state
            .queries
            .iter()
            .enumerate()
            .map(|(index, query)| (query.as_str(), index))
            .collect();
        provider_order.sort_by(|left, right| {
            let left_pos = groups
                .get(left)
                .and_then(|items| items.first())
                .and_then(|query| positions.get(query.as_str()).copied())
                .unwrap_or(usize::MAX);
            let right_pos = groups
                .get(right)
                .and_then(|items| items.first())
                .and_then(|query| positions.get(query.as_str()).copied())
                .unwrap_or(usize::MAX);
            left_pos
                .cmp(&right_pos)
                .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
        });
        let provider_positions: BTreeMap<String, usize> = provider_order
            .iter()
            .enumerate()
            .map(|(index, key)| (key.clone(), index))
            .collect();
        let mut local = BTreeMap::<String, usize>::new();
        let mut ordered = Vec::new();
        loop {
            let mut available: Vec<&String> = provider_order
                .iter()
                .filter(|key| {
                    local.get(*key).copied().unwrap_or(0) < groups.get(*key).map_or(0, Vec::len)
                })
                .collect();
            if available.is_empty() {
                break;
            }
            available.sort_by(|left, right| {
                let left_count = local.get(*left).copied().unwrap_or(0);
                let right_count = local.get(*right).copied().unwrap_or(0);
                left_count
                    .cmp(&right_count)
                    .then_with(|| {
                        provider_positions
                            .get(*left)
                            .copied()
                            .unwrap_or(usize::MAX)
                            .cmp(
                                &provider_positions
                                    .get(*right)
                                    .copied()
                                    .unwrap_or(usize::MAX),
                            )
                    })
                    .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
            });
            let provider = available[0].clone();
            let index = local.entry(provider.clone()).or_default();
            let query = groups
                .get(&provider)
                .and_then(|items| items.get(*index))
                .cloned();
            if let Some(query) = query {
                ordered.push(query);
                *index += 1;
            }
        }
        prioritized.extend(ordered);
        prioritized
    }

    fn cold_static_rank(&self, query: &str) -> usize {
        if self.priority.iter().any(|item| item == query) {
            return 0;
        }
        let has_evidence = self
            .state
            .scheduler_v2
            .queries
            .get(query)
            .is_some_and(|stat| {
                stat.observed > 0 || stat.scan_attempts > 0 || stat.validation_done > 0
            });
        if has_evidence {
            return usize::MAX;
        }
        top_yield_rank(query)
            .map(|rank| rank.saturating_add(1))
            .unwrap_or(usize::MAX)
    }

    fn effective_query_fair_window(&self, active: usize) -> u64 {
        if self.config.fair_window_rounds > 0 {
            return u64::from(self.config.fair_window_rounds);
        }
        let slots =
            ((self.config.batch_size as f64 * self.config.fair_ratio).floor() as usize).max(1);
        (8.0_f64).max((active as f64 / slots as f64 * 1.25).ceil()) as u64
    }

    fn compare_query_debt(&self, left: &String, right: &String, now: u64) -> std::cmp::Ordering {
        self.query_debt(right, now)
            .cmp(&self.query_debt(left, now))
            .then_with(|| {
                self.query_quality(right)
                    .partial_cmp(&self.query_quality(left))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
    }

    fn compare_query_score(&self, left: &String, right: &String, now: u64) -> std::cmp::Ordering {
        self.query_quality(right)
            .partial_cmp(&self.query_quality(left))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| self.query_debt(right, now).cmp(&self.query_debt(left, now)))
            .then_with(|| stable_hash(left).cmp(&stable_hash(right)))
    }

    fn query_quality(&self, query: &str) -> f64 {
        let Some(stat) = self.state.scheduler_v2.queries.get(query) else {
            return self.config.prior_alpha / (self.config.prior_alpha + self.config.prior_beta);
        };
        if stat.observed == 0 && stat.scan_attempts == 0 && stat.validation_done == 0 {
            return 0.5;
        }
        if stat.observed.saturating_add(stat.scan_attempts) < self.config.min_quality_samples
            && stat.validation_done < self.config.min_quality_samples
        {
            return 0.5;
        }
        let scan = (stat.scan_survivors as f64 + 1.0) / (f64::from(stat.scan_attempts) + 2.0);
        let valid = (f64::from(stat.valid) + 1.0) / (f64::from(stat.validation_done) + 2.0);
        let admit = (f64::from(stat.success) + 1.0) / (f64::from(stat.observed) + 2.0);
        0.50 * scan.min(1.0) + 0.30 * valid.min(1.0) + 0.20 * admit.min(1.0)
    }

    fn query_share_allowed(&self, query: &str) -> bool {
        let window = self.config.selection_window_rounds as usize;
        if window == 0 || self.state.scheduler_v4.selection_window.len() < window {
            return true;
        }
        let recent = &self.state.scheduler_v4.selection_window[self
            .state
            .scheduler_v4
            .selection_window
            .len()
            .saturating_sub(window)..];
        let count = recent.iter().filter(|item| item.as_str() == query).count();
        count as f64 <= recent.len() as f64 * self.config.max_query_share
    }

    fn repeat_gap_allowed(&self, query: &str, now: u64) -> bool {
        self.config.repeat_gap_rounds == 0
            || now.saturating_sub(self.last_selected_round(query))
                >= u64::from(self.config.repeat_gap_rounds)
    }

    fn mark_selected(&mut self, query: &str, now: u64) {
        let stat = self
            .state
            .scheduler_v2
            .queries
            .entry(query.to_owned())
            .or_default();
        stat.last_selected_round = now;
        self.state
            .scheduler_v4
            .selection_window
            .push(query.to_owned());
        let limit = self.config.selection_window_rounds as usize;
        if self.state.scheduler_v4.selection_window.len() > limit {
            let excess = self.state.scheduler_v4.selection_window.len() - limit;
            self.state.scheduler_v4.selection_window.drain(0..excess);
        }
    }

    fn compare_by_debt(&self, left: &String, right: &String, now: u64) -> std::cmp::Ordering {
        let left_debt = now.saturating_sub(
            self.state
                .scheduler_v2
                .queries
                .get(left)
                .map_or(0, |stat| stat.last_attempt_round),
        );
        let right_debt = now.saturating_sub(
            self.state
                .scheduler_v2
                .queries
                .get(right)
                .map_or(0, |stat| stat.last_attempt_round),
        );
        right_debt
            .cmp(&left_debt)
            .then_with(|| {
                self.posterior_score(right)
                    .partial_cmp(&self.posterior_score(left))
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| left.cmp(right))
    }

    fn compare_by_score(&self, left: &String, right: &String, now: u64) -> std::cmp::Ordering {
        let left_debt = now.saturating_sub(
            self.state
                .scheduler_v2
                .queries
                .get(left)
                .map_or(0, |stat| stat.last_attempt_round),
        );
        let right_debt = now.saturating_sub(
            self.state
                .scheduler_v2
                .queries
                .get(right)
                .map_or(0, |stat| stat.last_attempt_round),
        );
        self.posterior_score(right)
            .partial_cmp(&self.posterior_score(left))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| self.average_hits(right).cmp(&self.average_hits(left)))
            .then_with(|| right_debt.cmp(&left_debt))
            .then_with(|| left.cmp(right))
    }

    fn posterior_score(&self, query: &str) -> f64 {
        let stat = self.state.scheduler_v2.queries.get(query);
        let observed = stat.map_or(0, |stat| stat.observed);
        let success = stat.map_or(0, |stat| stat.success);
        (f64::from(success) + self.config.prior_alpha)
            / (f64::from(observed) + self.config.prior_alpha + self.config.prior_beta)
    }

    fn average_hits(&self, query: &str) -> u64 {
        let stat = self.state.scheduler_v2.queries.get(query);
        stat.map_or(0, |stat| stat.hits / u64::from(stat.observed.max(1)))
    }

    fn advance_rotation(&mut self, selected: &[String]) {
        if selected.is_empty() {
            return;
        }
        let positions: BTreeMap<&str, usize> = self
            .state
            .queries
            .iter()
            .enumerate()
            .map(|(index, query)| (query.as_str(), index))
            .collect();
        if let Some(last) = selected
            .iter()
            .filter_map(|query| positions.get(query.as_str()).copied())
            .max()
        {
            self.state.cursor = (last + 1) % self.state.queries.len().max(1);
        }
    }

    fn is_low_signal(&self, query: &str) -> bool {
        if self.priority.iter().any(|item| item == query) {
            return false;
        }
        if self
            .config
            .packs
            .custom
            .iter()
            .any(|custom| custom.eq_ignore_ascii_case(query))
        {
            return false;
        }
        is_low_signal_query(query)
    }

    fn top_queries(&self, count: usize) -> Vec<String> {
        let mut queries: Vec<(&String, &QueryStat)> = self.state.stats.iter().collect();
        let weights = self.config.quality;
        queries.sort_by(|(left_query, left), (right_query, right)| {
            right
                .quality_score(&weights)
                .partial_cmp(&left.quality_score(&weights))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left_query.cmp(right_query))
        });
        queries
            .into_iter()
            .take(count)
            .map(|(query, _)| query.clone())
            .collect()
    }
}

fn initial_queries(config: &KeywordEngineConfig) -> Vec<String> {
    let mut queries = Vec::new();
    queries.extend(config.packs.custom.iter().cloned());
    queries.extend(config.packs.seed.iter().cloned());
    if config.packs.include_builtin {
        queries.extend(builtin_seed_queries());
    }
    let mut queries = dedupe_queries(queries);
    if queries.len() > config.max_queries {
        queries.truncate(config.max_queries);
    }
    queries
}

fn dedupe_queries(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for item in items {
        let item = item.trim().to_owned();
        if item.is_empty() || !seen.insert(item.to_lowercase()) {
            continue;
        }
        deduped.push(item);
    }
    deduped
}

fn sync_clusters(state: &mut EngineState, config: &KeywordEngineConfig) {
    if !config.cluster_scheduling {
        return;
    }
    let queries = state.queries.clone();
    let query_set: HashSet<String> = queries.iter().cloned().collect();
    let mut seen = HashSet::new();
    for query in &queries {
        let descriptor = describe_cluster(query);
        seen.insert(descriptor.key.clone());
        let cluster = state
            .scheduler_v3
            .clusters
            .entry(descriptor.key.clone())
            .or_insert_with(|| ClusterState {
                cluster_key: descriptor.key.clone(),
                provider: descriptor.provider.clone(),
                intent: descriptor.intent.to_owned(),
                representative: query.clone(),
                ..ClusterState::default()
            });
        if !cluster.variants.iter().any(|item| item == query) {
            cluster.variants.push(query.clone());
        }
        if cluster.active_variants.len() < config.active_variants_per_cluster
            && !cluster.active_variants.iter().any(|item| item == query)
        {
            cluster.active_variants.push(query.clone());
        }
        state
            .scheduler_v3
            .variants
            .entry(query.clone())
            .or_insert_with(|| VariantState {
                query: query.clone(),
                cluster_key: descriptor.key.clone(),
                ..VariantState::default()
            });
    }
    state
        .scheduler_v3
        .clusters
        .retain(|key, _| seen.contains(key));
    state
        .scheduler_v3
        .variants
        .retain(|query, _| query_set.contains(query));

    let probe_due: HashSet<String> = state
        .scheduler_v3
        .variants
        .iter()
        .filter(|(_, variant)| variant.probe_due)
        .map(|(query, _)| query.clone())
        .collect();
    for cluster in state.scheduler_v3.clusters.values_mut() {
        let mut variants = cluster.variants.clone();
        variants.sort_by(|left, right| {
            let left_probe = probe_due.contains(left);
            let right_probe = probe_due.contains(right);
            right_probe
                .cmp(&left_probe)
                .then_with(|| {
                    variant_priority(left, &cluster.intent, &cluster.provider)
                        .cmp(&variant_priority(right, &cluster.intent, &cluster.provider))
                })
                .then_with(|| left.cmp(right))
        });
        variants.truncate(config.active_variants_per_cluster);
        cluster.active_variants = variants;
    }
}

/// Deterministic query-family key used only for admission/circuit limiting.
fn query_family_key(query: &str) -> String {
    let descriptor = crate::cluster::describe(query);
    let provider = crate::cluster::normalize_query_text(&descriptor.provider);
    if provider.is_empty() || provider == "unknown" {
        format!(
            "unknown:{:016x}",
            stable_hash(&crate::cluster::normalize_query_text(query))
        )
    } else {
        format!("provider:{provider}")
    }
}

fn sync_families(state: &mut EngineState) {
    for query in &state.queries {
        let key = query_family_key(query);
        state
            .scheduler_v4
            .families
            .entry(key.clone())
            .or_insert_with(|| crate::state::FamilyState {
                family_key: key,
                ..crate::state::FamilyState::default()
            });
    }
}

/// Rank a variant by expected credential/config value within its intent.
///
/// The query pool historically contained every spelling as a peer variant.
/// Active-variant selection must not simply take the first three spellings:
/// that selected `api key/api_key/apikey` and omitted exact environment names
/// and `base_url` forms. Prefer one high-signal representation of each intent.
fn variant_priority(query: &str, intent: &str, provider: &str) -> (u8, u8, usize) {
    let text = query.to_lowercase();
    let class = match intent {
        "credential" => {
            if text.contains("_api_key") {
                0
            } else if text.contains("api key") {
                1
            } else if text.contains("api_key") {
                2
            } else if text.contains("apikey") {
                3
            } else if text.contains("密钥") {
                4
            } else if text.contains("token") {
                5
            } else {
                6
            }
        }
        "config" => {
            if text.contains("base_url") || text.contains("base url") {
                0
            } else if text.contains(".env") || text.contains("_env") {
                1
            } else if text.contains("env") {
                2
            } else if text.contains("配置") {
                3
            } else if text.contains("config") {
                4
            } else {
                5
            }
        }
        "general" => {
            if text == provider.to_lowercase() {
                0
            } else if text == format!("{} api", provider.to_lowercase()) {
                1
            } else {
                2
            }
        }
        "host" => {
            if text.contains("api.") || text.contains("open.") {
                0
            } else {
                1
            }
        }
        _ => 0,
    };
    (class, 0, query.chars().count())
}

fn extend_unique<'a, I>(batch: &mut Vec<String>, items: I, limit: usize)
where
    I: IntoIterator<Item = &'a String>,
{
    for item in items {
        if batch.len() >= limit {
            break;
        }
        if !batch.contains(item) {
            batch.push(item.clone());
        }
    }
}

fn extend_balanced_unique(batch: &mut Vec<String>, items: &[String], limit: usize) {
    for item in items {
        if batch.len() >= limit {
            break;
        }
        if !batch.iter().any(|existing| existing == item) {
            batch.push(item.clone());
        }
    }
}

fn apply_i64_delta(value: u32, delta: i64) -> u32 {
    let current = i64::from(value);
    u32::try_from(current.saturating_add(delta).max(0)).unwrap_or(u32::MAX)
}

fn lower_keys(items: &[String]) -> HashSet<String> {
    items
        .iter()
        .map(|item| item.trim().to_lowercase())
        .filter(|item| !item.is_empty())
        .collect()
}

fn top_yield_rank(query: &str) -> Option<usize> {
    let query = query.trim().to_lowercase();
    GITEE_TOP_YIELD_QUERIES
        .iter()
        .position(|candidate| candidate.eq_ignore_ascii_case(&query))
}

fn stat_is_barren(stat: &QueryStat, barren_rounds: u32) -> bool {
    let rounds = barren_rounds as usize;
    stat.runs >= barren_rounds
        && stat.recent.len() >= rounds
        && stat.recent[stat.recent.len() - rounds..]
            .iter()
            .all(|hits| *hits == 0)
}

fn stat_is_low_quality(stat: &QueryStat, low_quality_rate: f64) -> bool {
    if stat.validated < 8 || stat.high_value > 0 {
        return false;
    }
    f64::from(stat.valid) / f64::from(stat.validated) < low_quality_rate
}

fn is_low_signal_query(query: &str) -> bool {
    let text = query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if text.is_empty() {
        return true;
    }
    const NOISE: [&str; 16] = [
        "的", "可以", "这是", "一个", "我们", "支持", "使用", "通过", "如果", "需要", "进行",
        "实现", "提供", "用于", "以及", "或者",
    ];
    if NOISE.iter().any(|fragment| text.contains(fragment)) {
        return true;
    }
    const PROTECTED: [&str; 8] = [
        "api key",
        "api_key",
        "apikey",
        "secret key",
        "access key",
        "base_url",
        ".env",
        "密钥",
    ];
    if PROTECTED.iter().any(|signal| text.contains(signal)) {
        return false;
    }
    const STOP: [&str; 30] = [
        "about", "after", "again", "all", "also", "and", "any", "are", "because", "before",
        "being", "but", "can", "could", "for", "from", "get", "got", "has", "have", "here", "how",
        "into", "its", "just", "like", "make", "many", "more", "most",
    ];
    let mut meaningful = false;
    for token in text.split(|character: char| {
        !character.is_ascii_alphanumeric()
            && !matches!(character, '_' | '.' | '+' | '-')
            && !matches!(character, '\u{4e00}'..='\u{9fff}')
    }) {
        let token =
            token.trim_matches(|character: char| matches!(character, '_' | '.' | '+' | '-'));
        if token.is_empty() || STOP.contains(&token) {
            continue;
        }
        let length = token.chars().count();
        let cjk = token
            .chars()
            .any(|character| matches!(character, '\u{4e00}'..='\u{9fff}'));
        if (cjk && length >= 2) || (!cjk && length >= 3) {
            meaningful = true;
            break;
        }
    }
    !meaningful
}

fn clamp_ratio(value: f64, fallback: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        fallback
    }
}

fn local_timestamp() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}
