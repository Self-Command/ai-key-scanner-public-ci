//! `GET /api/keywords`, `/catalog`, `/config` (GET/PUT) and `/live` (Task 5.6).
//!
//! The catalog constants are the frozen 0.3.0 keyword engine tables
//! (`keyword_engine.py`) as ported by `akc-discover::query`; the panel keeps its
//! own copy so the panel crate does not depend on the discovery crate
//! (`DESIGN.md` 4.2).  `seed_count` is 1073, the 0.3.0 frozen count.

use std::path::{Path, PathBuf};

use axum::Json;
use axum::extract::State;
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::app::{
    ApiError, ApiJson, ApiQuery, ApiResult, AppState, check_bound, iso_utc, non_empty, page_params,
};
use crate::auth::CurrentUser;
use crate::settings::stored_setting;
use crate::store::{KeywordFilter, LatestRun, SettingRow};

/// `appsetting` key of the keyword configuration.
pub const KEYWORD_CONFIG_KEY: &str = "keyword_config";

/// Default page size of `GET /api/keywords`.
pub const DEFAULT_PAGE_SIZE: u32 = 50;

/// Largest accepted page size of `GET /api/keywords`.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Providers 0.3.0 always seeded into the query pool.
pub const HARD_PROVIDERS: [&str; 40] = [
    "openai",
    "anthropic",
    "claude",
    "deepseek",
    "kimi",
    "moonshot",
    "qwen",
    "通义千问",
    "zhipu",
    "glm",
    "智谱",
    "gemini",
    "siliconflow",
    "硅基流动",
    "openrouter",
    "groq",
    "xai",
    "grok",
    "mistral",
    "cohere",
    "together",
    "fireworks",
    "huggingface",
    "replicate",
    "perplexity",
    "cerebras",
    "elevenlabs",
    "minimax",
    "stability",
    "voyage",
    "fal",
    "mineru",
    "volcengine",
    "doubao",
    "豆包",
    "hunyuan",
    "混元",
    "dashscope",
    "bailian",
    "百炼",
];

/// Generic AI terms 0.3.0 always seeded into the query pool.
pub const GENERIC_TERMS: [&str; 19] = [
    "ai",
    "人工智能",
    "大模型",
    "智能体",
    "llm",
    "agent",
    "rag",
    "mcp",
    "aigc",
    "多模态",
    "知识库",
    "提示词",
    "模型部署",
    "模型微调",
    "文生图",
    "文生视频",
    "语音克隆",
    "chatbot",
    "assistant",
];

/// Suffix pack of the seed queries; the first entry is empty.
pub const QUERY_SUFFIXES: [&str; 26] = [
    "",
    " api",
    " api key",
    " api_key",
    " apikey",
    " access key",
    " secret key",
    " key",
    " token",
    " env",
    " .env",
    " config",
    " base_url",
    " 项目",
    " 应用",
    " 部署",
    " 助手",
    " 平台",
    " 密钥",
    " 中转",
    " 代理",
    " 接口",
    " 额度",
    " 余额",
    " agent",
    " mcp",
];

/// Compatibility surfaces commonly used by proxy/relay projects.
pub const COMPATIBILITY_QUERIES: [&str; 14] = [
    "api.openai.com",
    "api.anthropic.com",
    "api.deepseek.com",
    "api.moonshot.cn",
    "api.siliconflow.cn",
    "open.bigmodel.cn",
    "api.z.ai",
    "base_url api key",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "SILICONFLOW_API_KEY",
    "ZHIPUAI_API_KEY",
    "MOONSHOT_API_KEY",
];

/// Filename tokens and their 0.3.0 mutation cluster.
pub const FILENAME_CLUSTER: [(&str, [&str; 5]); 7] = [
    ("env", ["env", "yaml", "yml", "json", "properties"]),
    ("py", ["py", "ipynb", "js", "ts", ""]),
    ("js", ["js", "ts", "mjs", "cjs", ""]),
    ("ts", ["ts", "tsx", "js", "jsx", ""]),
    ("yaml", ["yaml", "yml", "json", "toml", ""]),
    ("yml", ["yml", "yaml", "json", "", ""]),
    ("json", ["json", "yaml", "env", "", ""]),
];

/// Qualitative weights of the keyword engine (0.3.0 default).
pub const QUALITY_DEFAULTS: [(&str, f64); 5] = [
    ("base", 0.2),
    ("survivor", 0.8),
    ("valid", 2.0),
    ("high_value", 20.0),
    ("no_valid_capability", 0.35),
];

/// The keyword configuration as the panel returns it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct KeywordConfig {
    /// Extra queries.
    pub custom_queries: Vec<String>,
    /// Extra mutation suffixes.
    pub custom_suffixes: Vec<String>,
    /// Queries that must not run.
    pub disabled_queries: Vec<String>,
    /// Queries per round.
    pub batch_size: i64,
    /// Balanced word-level scheduling switch.
    #[serde(default = "default_word_coverage")]
    pub word_coverage: bool,
    /// `target_first` or `coverage_first`.
    #[serde(default = "default_coverage_mode")]
    pub coverage_mode: String,
    /// Discovery-only query budget when coverage_first is active.
    #[serde(default = "default_coverage_budget")]
    pub coverage_budget_queries: i64,
    /// Pages requested per query during coverage-only search.
    #[serde(default = "default_coverage_pages")]
    pub coverage_pages_per_query: i64,
    /// Maximum widget detail hydrations per run; 0 uses the target-derived
    /// bounded budget.
    #[serde(default = "default_detail_budget")]
    pub detail_budget: i64,
    /// Exploration ratio.
    pub explore_ratio: f64,
    /// Barren rounds before a query cools down.
    pub barren_rounds: i64,
    /// Low-quality hit-rate threshold.
    pub low_quality_rate: f64,
    /// Cooldown rounds.
    pub cooldown_rounds: i64,
    /// Whether the engine replenishes itself.
    pub auto_replenish: bool,
    /// Rounds between replenishments.
    pub replenish_rounds: i64,
    /// Queries added per replenishment.
    pub replenish_batch: i64,
    /// Query-pool cap.
    pub max_queries: i64,
    /// Stalled rounds cap.
    pub max_stalled_rounds: i64,
    /// Context mining switch.
    pub context_mining: bool,
    /// Window widening switch.
    pub window_widening: bool,
    /// Days added per widening step.
    pub widen_step_days: i64,
    /// Maximum look-back window.
    pub max_since_days: i64,
    /// Extend replenishment budgets while the scan target is unmet.
    pub target_aware_replenish: bool,
    /// Replenishment rounds added per extension.
    pub target_replenish_step: i64,
    /// Hard ceiling of the replenishment-round budget.
    pub target_replenish_hard_rounds: i64,
    /// Query slots added to the pool cap per extension.
    pub target_replenish_query_step: i64,
    /// Hard ceiling of the query-pool size.
    pub target_replenish_hard_queries: i64,
    /// Quality weights.
    pub quality: std::collections::BTreeMap<String, f64>,
}

fn default_word_coverage() -> bool {
    true
}

fn default_coverage_mode() -> String {
    "target_first".to_owned()
}

fn default_coverage_budget() -> i64 {
    1_500
}

fn default_coverage_pages() -> i64 {
    1
}

fn default_detail_budget() -> i64 {
    1_500
}

impl Default for KeywordConfig {
    fn default() -> Self {
        Self {
            custom_queries: Vec::new(),
            custom_suffixes: Vec::new(),
            disabled_queries: Vec::new(),
            batch_size: 8,
            word_coverage: true,
            coverage_mode: "target_first".to_owned(),
            coverage_budget_queries: 1_500,
            coverage_pages_per_query: 1,
            detail_budget: 1_500,
            explore_ratio: 0.3,
            barren_rounds: 2,
            low_quality_rate: 0.03,
            cooldown_rounds: 8,
            auto_replenish: true,
            replenish_rounds: 20,
            replenish_batch: 16,
            max_queries: 5000,
            max_stalled_rounds: 3,
            context_mining: true,
            window_widening: false,
            widen_step_days: 30,
            max_since_days: 365,
            target_aware_replenish: true,
            target_replenish_step: 50,
            target_replenish_hard_rounds: 1000,
            target_replenish_query_step: 10_000,
            target_replenish_hard_queries: 100_000,
            quality: QUALITY_DEFAULTS
                .iter()
                .map(|(key, value)| ((*key).to_owned(), *value))
                .collect(),
        }
    }
}

/// `PUT /api/keywords/config` body plus `apply_to_run_id`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct KeywordConfigUpdate {
    /// Extra queries.
    pub custom_queries: Vec<String>,
    /// Extra mutation suffixes.
    pub custom_suffixes: Vec<String>,
    /// Queries that must not run.
    pub disabled_queries: Vec<String>,
    /// Queries per round.
    pub batch_size: i64,
    /// Balanced word-level scheduling switch.
    #[serde(default = "default_word_coverage")]
    pub word_coverage: bool,
    /// `target_first` or `coverage_first`.
    #[serde(default = "default_coverage_mode")]
    pub coverage_mode: String,
    /// Discovery-only query budget when coverage_first is active.
    #[serde(default = "default_coverage_budget")]
    pub coverage_budget_queries: i64,
    /// Pages requested per query during coverage-only search.
    #[serde(default = "default_coverage_pages")]
    pub coverage_pages_per_query: i64,
    /// Maximum widget detail hydrations per run; 0 uses the target-derived
    /// bounded budget.
    #[serde(default = "default_detail_budget")]
    pub detail_budget: i64,
    /// Exploration ratio.
    pub explore_ratio: f64,
    /// Barren rounds before cooldown.
    pub barren_rounds: i64,
    /// Low-quality threshold.
    pub low_quality_rate: f64,
    /// Cooldown rounds.
    pub cooldown_rounds: i64,
    /// Auto replenishment.
    pub auto_replenish: bool,
    /// Rounds between replenishments.
    pub replenish_rounds: i64,
    /// Queries per replenishment.
    pub replenish_batch: i64,
    /// Query-pool cap.
    pub max_queries: i64,
    /// Stalled rounds cap.
    pub max_stalled_rounds: i64,
    /// Context mining.
    pub context_mining: bool,
    /// Window widening.
    pub window_widening: bool,
    /// Days per widening step.
    pub widen_step_days: i64,
    /// Maximum look-back window.
    pub max_since_days: i64,
    /// Extend replenishment budgets while the scan target is unmet.
    pub target_aware_replenish: bool,
    /// Replenishment rounds added per extension.
    pub target_replenish_step: i64,
    /// Hard ceiling of the replenishment-round budget.
    pub target_replenish_hard_rounds: i64,
    /// Query slots added to the pool cap per extension.
    pub target_replenish_query_step: i64,
    /// Hard ceiling of the query-pool size.
    pub target_replenish_hard_queries: i64,
    /// Quality weights.
    pub quality: std::collections::BTreeMap<String, f64>,
    /// Run whose `keyword-config.json` receives this configuration.
    pub apply_to_run_id: Option<String>,
}

/// Reproduce `keyword_engine.build_seed_queries()` (1073 queries).
#[must_use]
pub fn seed_queries() -> Vec<String> {
    let mut queries: Vec<String> = Vec::new();
    for provider in HARD_PROVIDERS {
        queries.push(provider.to_owned());
        for suffix in &QUERY_SUFFIXES[1..] {
            queries.push(format!("{provider}{suffix}"));
        }
    }
    queries.extend(GENERIC_TERMS.iter().map(|term| (*term).to_owned()));
    queries.extend(
        COMPATIBILITY_QUERIES
            .iter()
            .map(|query| (*query).to_owned()),
    );
    let mut seen = std::collections::HashSet::new();
    queries
        .into_iter()
        .map(|query| query.trim().to_owned())
        .filter(|query| !query.is_empty())
        .filter(|query| seen.insert(query.clone()))
        .collect()
}

/// The `keyword_catalog()` payload.
#[must_use]
pub fn catalog() -> Value {
    let seeds = seed_queries();
    let mut filename_clusters = Map::new();
    for (token, cluster) in FILENAME_CLUSTER {
        let values: Vec<&str> = cluster
            .iter()
            .copied()
            .filter(|value| !value.is_empty())
            .collect();
        filename_clusters.insert(token.to_owned(), json!(values));
    }
    json!({
        "hard_providers": HARD_PROVIDERS.to_vec(),
        "generic_terms": GENERIC_TERMS.to_vec(),
        "query_suffixes": QUERY_SUFFIXES.to_vec(),
        "filename_clusters": filename_clusters,
        "compatibility_queries": COMPATIBILITY_QUERIES.to_vec(),
        "seed_count": seeds.len(),
        "seed_queries": seeds,
        "default_config": to_json(&KeywordConfig::default()),
    })
}

fn to_json(value: &KeywordConfig) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Read the stored configuration, merged over the defaults.
///
/// # Errors
///
/// `500` on store failure.
pub async fn load_config(state: &AppState) -> ApiResult<KeywordConfig> {
    let rows = state
        .panel_store
        .load_settings()
        .await
        .map_err(|error| ApiError::from_store(&error, "keywords.config"))?;
    Ok(parse_config(
        stored_setting(&rows, KEYWORD_CONFIG_KEY).as_ref(),
    ))
}

fn parse_config(row: Option<&SettingRow>) -> KeywordConfig {
    let Some(row) = row else {
        return KeywordConfig::default();
    };
    let Ok(stored) = serde_json::from_str::<KeywordConfig>(&row.value) else {
        return KeywordConfig::default();
    };
    let defaults = KeywordConfig::default();
    let quality = |key: &str| {
        stored
            .quality
            .get(key)
            .copied()
            .unwrap_or_else(|| defaults.quality[key])
    };
    KeywordConfig {
        quality: QUALITY_DEFAULTS
            .iter()
            .map(|(key, _)| ((*key).to_owned(), quality(key)))
            .collect(),
        ..stored
    }
}

/// The engine-facing subset written to `run_dir/keyword-config.json`.
pub fn engine_config_json(config: &KeywordConfig) -> Value {
    json!({
        "batch_size": config.batch_size,
        "word_coverage": config.word_coverage,
        "coverage_mode": config.coverage_mode,
        "coverage_budget_queries": config.coverage_budget_queries,
        "coverage_pages_per_query": config.coverage_pages_per_query,
        "detail_budget": config.detail_budget,
        "explore_ratio": config.explore_ratio,
        "barren_rounds": config.barren_rounds,
        "low_quality_rate": config.low_quality_rate,
        "cooldown_rounds": config.cooldown_rounds,
        "auto_replenish": config.auto_replenish,
        "replenish_rounds": config.replenish_rounds,
        "replenish_batch": config.replenish_batch,
        "max_queries": config.max_queries,
        "max_stalled_rounds": config.max_stalled_rounds,
        "context_mining": config.context_mining,
        "window_widening": config.window_widening,
        "widen_step_days": config.widen_step_days,
        "max_since_days": config.max_since_days,
        "target_aware_replenish": config.target_aware_replenish,
        "target_replenish_step": config.target_replenish_step,
        "target_replenish_hard_rounds": config.target_replenish_hard_rounds,
        "target_replenish_query_step": config.target_replenish_query_step,
        "target_replenish_hard_queries": config.target_replenish_hard_queries,
        "quality": config.quality,
        "extra_seed_queries": config.custom_queries,
        "extra_suffixes": config.custom_suffixes,
        "disabled_queries": config.disabled_queries,
    })
}

/// Query of `GET /api/keywords`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct KeywordQuery {
    /// One-based page.
    pub page: Option<u32>,
    /// Page size.
    pub page_size: Option<u32>,
    /// Exact run id.
    pub run_id: Option<String>,
    /// Query substring.
    pub q: Option<String>,
}

/// Query of `GET /api/keywords/live`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LiveQuery {
    /// Run id; `None` picks the newest active run.
    pub run_id: Option<String>,
}

/// `GET /api/keywords`.
///
/// # Errors
///
/// `401` without a session; `422` for invalid paging; `500` on store failure.
pub async fn list_keywords(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<KeywordQuery>,
) -> ApiResult<Json<Value>> {
    let (page, page_size) = page_params(
        query.page,
        query.page_size,
        DEFAULT_PAGE_SIZE,
        MAX_PAGE_SIZE,
    )?;
    let filter = KeywordFilter {
        page,
        page_size,
        run_id: non_empty(query.run_id),
        q: non_empty(query.q),
    };
    let result = state
        .panel_store
        .list_keywords(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "keywords.list"))?;
    let items: Vec<Value> = result
        .items
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "run_id": row.run_id,
                "query": row.query,
                "score": row.score,
                "runs": row.runs,
                "hits": row.hits,
                "scans": row.scans,
                "survivors": row.survivors,
                "validated": row.validated,
                "valid": row.valid,
                "invalid": row.invalid,
                "unverifiable": row.unverifiable,
                "validation_done": row.validation_done,
                "failure_timeouts": row.failure_timeouts,
                "family_key": row.family_key,
                "high_value": row.high_value,
                "cooldown": row.cooldown,
                "last_hit": row.last_hit,
                "recent": row.recent,
            })
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": result.total,
        "page": page,
        "page_size": page_size,
    })))
}

/// `GET /api/keywords/catalog`.
///
/// # Errors
///
/// `401` without a session; `500` on store failure.
pub async fn get_catalog(
    State(state): State<AppState>,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    Ok(Json(json!({
        "catalog": catalog(),
        "config": to_json(&load_config(&state).await?),
    })))
}

/// `GET /api/keywords/config`.
///
/// # Errors
///
/// `401`; `500` on store failure.
pub async fn get_config(
    State(state): State<AppState>,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    Ok(Json(to_json(&load_config(&state).await?)))
}

/// `PUT /api/keywords/config` (whole replacement).
///
/// # Errors
///
/// `401`, `403` (CSRF), `404` when `apply_to_run_id` is unknown, `422` for
/// out-of-range values and `500` on store failure.
pub async fn update_config(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    ApiJson(payload): ApiJson<KeywordConfigUpdate>,
) -> ApiResult<Json<Value>> {
    check_bound("batch_size", payload.batch_size, 1, 200)?;
    let coverage_mode = if payload.coverage_mode.trim().is_empty() {
        "target_first".to_owned()
    } else if matches!(
        payload.coverage_mode.trim().to_ascii_lowercase().as_str(),
        "target_first" | "target-first" | "coverage_first" | "coverage-first"
    ) {
        payload.coverage_mode.trim().replace('-', "_")
    } else {
        return Err(ApiError::validation_field(
            "coverage_mode",
            "coverage_mode must be target_first or coverage_first",
        ));
    };
    check_bound("explore_ratio", payload.explore_ratio, 0.0, 1.0)?;
    check_bound("barren_rounds", payload.barren_rounds, 1, 200)?;
    check_bound("low_quality_rate", payload.low_quality_rate, 0.0, 1.0)?;
    check_bound("cooldown_rounds", payload.cooldown_rounds, 1, 1000)?;
    check_bound("replenish_rounds", payload.replenish_rounds, 0, 1000)?;
    check_bound("replenish_batch", payload.replenish_batch, 1, 1000)?;
    check_bound("max_queries", payload.max_queries, 1, 100_000)?;
    check_bound("max_stalled_rounds", payload.max_stalled_rounds, 1, 1000)?;
    check_bound("widen_step_days", payload.widen_step_days, 1, 3650)?;
    check_bound("max_since_days", payload.max_since_days, 1, 36_500)?;
    check_bound(
        "target_replenish_step",
        payload.target_replenish_step,
        1,
        10_000,
    )?;
    check_bound(
        "target_replenish_hard_rounds",
        payload.target_replenish_hard_rounds,
        1,
        10_000,
    )?;
    check_bound(
        "target_replenish_query_step",
        payload.target_replenish_query_step,
        1,
        1_000_000,
    )?;
    check_bound(
        "target_replenish_hard_queries",
        payload.target_replenish_hard_queries,
        1,
        1_000_000,
    )?;
    check_bound(
        "coverage_budget_queries",
        payload.coverage_budget_queries,
        1,
        100_000,
    )?;
    check_bound(
        "coverage_pages_per_query",
        payload.coverage_pages_per_query,
        1,
        10,
    )?;
    check_bound("detail_budget", payload.detail_budget, 0, 100_000)?;

    let dedupe = |values: Vec<String>, strip: bool| -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        values
            .into_iter()
            .map(|value| {
                if strip {
                    value.trim().to_owned()
                } else {
                    value
                }
            })
            .filter(|value| !value.is_empty())
            .filter(|value| seen.insert(value.clone()))
            .collect()
    };
    let mut quality = KeywordConfig::default().quality;
    for (key, value) in &payload.quality {
        if quality.contains_key(key) {
            quality.insert(key.clone(), *value);
        }
    }
    let config = KeywordConfig {
        custom_queries: dedupe(payload.custom_queries, true),
        custom_suffixes: dedupe(payload.custom_suffixes, false),
        disabled_queries: dedupe(payload.disabled_queries, true),
        batch_size: payload.batch_size,
        word_coverage: payload.word_coverage,
        coverage_mode,
        coverage_budget_queries: payload.coverage_budget_queries,
        coverage_pages_per_query: payload.coverage_pages_per_query,
        detail_budget: payload.detail_budget,
        explore_ratio: payload.explore_ratio,
        barren_rounds: payload.barren_rounds,
        low_quality_rate: payload.low_quality_rate,
        cooldown_rounds: payload.cooldown_rounds,
        auto_replenish: payload.auto_replenish,
        replenish_rounds: payload.replenish_rounds,
        replenish_batch: payload.replenish_batch,
        max_queries: payload.max_queries,
        max_stalled_rounds: payload.max_stalled_rounds,
        context_mining: payload.context_mining,
        window_widening: payload.window_widening,
        widen_step_days: payload.widen_step_days,
        max_since_days: payload.max_since_days,
        target_aware_replenish: payload.target_aware_replenish,
        target_replenish_step: payload.target_replenish_step,
        target_replenish_hard_rounds: payload.target_replenish_hard_rounds,
        target_replenish_query_step: payload.target_replenish_query_step,
        target_replenish_hard_queries: payload.target_replenish_hard_queries,
        quality,
    };

    let applied_run = non_empty(payload.apply_to_run_id.clone()).unwrap_or_default();
    if !applied_run.is_empty() {
        let run = state
            .run_store
            .get_run(&applied_run)
            .await
            .map_err(|error| ApiError::from_store(&error, "keywords.run"))?
            .ok_or_else(|| ApiError::not_found("run not found"))?;
        let directory = PathBuf::from(run.run_dir);
        tokio::fs::create_dir_all(&directory).await.ok();
        let body = serde_json::to_string_pretty(&engine_config_json(&config))
            .unwrap_or_else(|_| "{}".to_owned());
        tokio::fs::write(directory.join("keyword-config.json"), body)
            .await
            .ok();
    }

    let value = serde_json::to_string(&config).map_err(|error| {
        tracing::error!(%error, "keyword config is not serializable");
        ApiError::internal()
    })?;
    state
        .panel_store
        .save_setting(&SettingRow {
            key: KEYWORD_CONFIG_KEY.to_owned(),
            value,
            encrypted: false,
            updated_at: Utc::now(),
        })
        .await
        .map_err(|error| ApiError::from_store(&error, "keywords.save"))?;
    state
        .audit(
            "keyword.config",
            if applied_run.is_empty() {
                "global"
            } else {
                &applied_run
            },
            &context,
            json!({
                "custom_queries": config.custom_queries.len(),
                "custom_suffixes": config.custom_suffixes.len(),
                "disabled_queries": config.disabled_queries.len(),
            }),
        )
        .await;
    state.realtime.publish(
        "keyword.updated",
        json!({"run_id": applied_run, "config": true}),
    );
    Ok(Json(to_json(&config)))
}

fn run_payload(run: &crate::store::RunRecord) -> Value {
    json!({
        "id": run.id,
        "status": run.status,
        "scan_mode": run.params.get("scan_mode").and_then(Value::as_str).unwrap_or(""),
        "keyword_only": run.params.get("keyword_only").and_then(Value::as_bool).unwrap_or(false),
        "created_at": iso_utc(run.created_at),
        "progress": run.progress,
    })
}

fn state_path(state_dir: &Path, scan_mode: &str) -> PathBuf {
    let suffix = if scan_mode == "full-history" {
        "history"
    } else {
        "head"
    };
    state_dir.join(format!("keyword-{suffix}-engine.json"))
}

fn mtime(path: &Path) -> Option<DateTime<Utc>> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Utc>::from(modified))
}

pub const KEYWORD_ENGINE_FILE: &str = "keyword-engine.json";

/// Ordered keyword-engine snapshot sources for one run.
///
/// The run's own `out/` file is authoritative because that is where the CLI
/// writes. A run-level legacy file is accepted next, and the old shared
/// per-mode file is only a compatibility fallback. File mtimes are deliberately
/// not used to rank these paths: a shared file updated by another run must not
/// override this run's terminal snapshot.
fn keyword_state_candidates(
    run_dir: &Path,
    out_dir: &Path,
    state_dir: &Path,
    scan_mode: &str,
) -> Vec<PathBuf> {
    let run_out = if out_dir.as_os_str().is_empty() {
        run_dir.join("out")
    } else {
        out_dir.to_path_buf()
    };
    let mut candidates = vec![
        run_out.join(KEYWORD_ENGINE_FILE),
        run_dir.join(KEYWORD_ENGINE_FILE),
        state_path(state_dir, scan_mode),
    ];
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|path| seen.insert(path.clone()));
    candidates
}

/// `GET /api/keywords/live`: newest engine snapshot of a run.
///
/// # Errors
///
/// `401`; `404` when an explicit `run_id` is unknown; `500` on store failure.
pub async fn get_live(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<LiveQuery>,
) -> ApiResult<Json<Value>> {
    let run = match non_empty(query.run_id) {
        Some(run_id) => Some(
            state
                .run_store
                .get_run(&run_id)
                .await
                .map_err(|error| ApiError::from_store(&error, "keywords.live"))?
                .ok_or_else(|| ApiError::not_found("run not found"))?,
        ),
        None => {
            let active = state
                .panel_store
                .latest_run(LatestRun::Active)
                .await
                .map_err(|error| ApiError::from_store(&error, "keywords.live"))?;
            match active {
                Some(run) => Some(run),
                None => state
                    .panel_store
                    .latest_run(LatestRun::Any)
                    .await
                    .map_err(|error| ApiError::from_store(&error, "keywords.live"))?,
            }
        }
    };
    let config = load_config(&state).await?;
    let Some(run) = run else {
        return Ok(Json(json!({
            "run": null,
            "snapshot": null,
            "catalog": catalog(),
            "config": to_json(&config),
            "updated_at": null,
        })));
    };
    let scan_mode = run
        .params
        .get("scan_mode")
        .and_then(Value::as_str)
        .unwrap_or("head");
    let run_dir = PathBuf::from(&run.run_dir);
    let out_dir = PathBuf::from(&run.out_dir);
    let candidates =
        keyword_state_candidates(&run_dir, &out_dir, &state.config.state_dir, scan_mode);
    let mut snapshot = None;
    let mut updated_at = None;
    for candidate in &candidates {
        if let Ok(text) = tokio::fs::read_to_string(candidate).await
            && let Ok(parsed) = serde_json::from_str::<Value>(&text)
        {
            snapshot = Some(parsed);
            updated_at = mtime(candidate)
                .map(|instant| instant.to_rfc3339_opts(SecondsFormat::Micros, false));
            break;
        }
    }
    Ok(Json(json!({
        "run": run_payload(&run),
        "snapshot": snapshot,
        "catalog": catalog(),
        "config": to_json(&config),
        "updated_at": updated_at,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_pack_matches_the_frozen_count() {
        assert_eq!(seed_queries().len(), 1073);
        let catalog = catalog();
        assert_eq!(catalog["seed_count"], json!(1073));
        assert_eq!(
            catalog["hard_providers"].as_array().expect("array").len(),
            40
        );
        assert_eq!(
            catalog["filename_clusters"]["env"]
                .as_array()
                .expect("array")
                .len(),
            5
        );
        assert_eq!(catalog["default_config"]["batch_size"], json!(8));
    }

    #[test]
    fn config_defaults_match_the_0_3_0_shape() {
        let config = KeywordConfig::default();
        assert_eq!(config.batch_size, 8);
        assert!((config.explore_ratio - 0.3).abs() < f64::EPSILON);
        assert_eq!(config.replenish_batch, 16);
        assert_eq!(config.quality["high_value"], 20.0);
        assert_eq!(config.quality.len(), 5);
        let json = to_json(&config);
        for key in [
            "custom_queries",
            "custom_suffixes",
            "disabled_queries",
            "batch_size",
            "explore_ratio",
            "barren_rounds",
            "low_quality_rate",
            "cooldown_rounds",
            "auto_replenish",
            "replenish_rounds",
            "replenish_batch",
            "max_queries",
            "max_stalled_rounds",
            "context_mining",
            "window_widening",
            "widen_step_days",
            "max_since_days",
            "quality",
        ] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
    }

    #[test]
    fn stored_quality_is_merged_over_the_defaults() {
        let row = SettingRow {
            key: KEYWORD_CONFIG_KEY.to_owned(),
            value: json!({"quality": {"base": 0.5}, "batch_size": 12}).to_string(),
            encrypted: false,
            updated_at: Utc::now(),
        };
        let config = parse_config(Some(&row));
        assert_eq!(config.batch_size, 12);
        assert_eq!(config.quality["base"], 0.5);
        assert_eq!(config.quality["high_value"], 20.0);
    }
}
