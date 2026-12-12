//! `GET /api/meta/catalog`, `/providers` and `/system` (Task 5.6).
//!
//! `catalog` is the frozen 0.3.0 enumeration table (`panel/backend/app/catalog.py`)
//! plus the `advanced_options` list built from `jobs/commands.py`.  `providers`
//! is derived from the frozen verification catalog (`akc-verify::catalog`) and
//! not from panel constants, exactly like 0.3.0's `provider_defaults()`.

use std::sync::OnceLock;

use akc_verify::catalog::{Protocol, RouteSpec};
use akc_verify::select::select_routes;
use axum::Json;
use axum::extract::State;
use serde_json::{Map, Value, json};

use crate::app::{ApiError, ApiResult, AppState, VERSION, iso_utc};
use crate::auth::CurrentUser;

/// `{value, label}` pair of the meta catalog.
#[derive(Debug, Clone, Copy)]
pub struct CatalogItem {
    /// Wire value.
    pub value: &'static str,
    /// Chinese label shown by the panel.
    pub label: &'static str,
}

const fn item(value: &'static str, label: &'static str) -> CatalogItem {
    CatalogItem { value, label }
}
pub const FLAG_OPTIONS: [&str; 26] = [
    "--allow-fork",
    "--only-fork",
    "--retry-failed",
    "--resume",
    "--include-vendor",
    "--include-binary",
    "--include-dropped",
    "--exclude-dropped",
    "--raw",
    "--masked",
    "--no-minimal-request",
    "--no-history",
    "--full-history",
    "--manual-only",
    "--keyword-only",
    "--live-widget",
    "--live-repo-ids",
    "--include-test-candidates",
    "--no-kingfisher-no-binary",
    "--no-kingfisher-no-extract-archives",
    "--skip-covered-head",
    "--no-skip-covered-head",
    "--rescan-updated",
    "--no-rescan-updated",
    "--coverage-strict-sha",
    "--no-coverage-strict-sha",
];

pub const VALUE_OPTIONS: [&str; 130] = [
    "--since-days",
    "--max-stars",
    "--max-forks",
    "--min-stars",
    "--min-forks",
    "--created-after",
    "--created-before",
    "--language",
    "--topic",
    "--min-size-kb",
    "--max-size-kb",
    "--exclude-owner",
    "--exclude-repo",
    "--target-success",
    "--replacement-buffer",
    "--max-repos-per-owner",
    "--query",
    "--query-file",
    "--prefix",
    "--widget-pages",
    "--expand-owners",
    "--user-limit",
    "--expand-users",
    "--prefix-workers",
    "--owner-workers",
    "--owner-repo-sort",
    "--owner-repo-direction",
    "--owner-repo-type",
    "--owner-repo-per-page",
    "--owner-repo-pages",
    "--user-search-sort",
    "--user-search-order",
    "--user-search-pages",
    "--prefix-batch",
    "--prefix-offset",
    "--fetch-workers",
    "--max-files",
    "--max-file-bytes",
    "--include-path",
    "--skip-path",
    "--include-extension",
    "--skip-extension",
    "--head-mode",
    "--head-total-bytes",
    "--clone-timeout",
    "--kingfisher-jobs",
    "--kingfisher-timeout",
    "--kingfisher-max-file-size",
    "--kingfisher-rules-path",
    "--kingfisher-rule",
    "--history-max-commits",
    "--max-history-commits",
    "--history-pages",
    "--branch",
    "--ref",
    "--history-since-hours",
    "--history-since",
    "--history-since-commit",
    "--history-until",
    "--repo-id-floor",
    "--live-pages",
    "--live-detail-workers",
    "--repo-id-start",
    "--repo-id-end",
    "--repo-id-sample",
    "--repo-id-workers",
    "--repo-id-seed",
    "--discovery-mode",
    "--range-top-id",
    "--range-cursor",
    "--range-bottom-id",
    "--range-id-batch",
    "--range-id-workers",
    "--range-boundary-guard",
    "--range-direction",
    "--range-catalog-db",
    "--range-key",
    "--widget-sort-by-f",
    "--widget-size",
    "--widget-query-id",
    "--keyword-stats",
    "--keyword-config",
    "--keyword-seed-file",
    "--keyword-suffix-file",
    "--keyword-pages",
    "--keyword-detail-workers",
    "--keyword-batch",
    "--keyword-explore-ratio",
    "--keyword-barren-rounds",
    "--keyword-low-quality-rate",
    "--keyword-cooldown",
    "--min-confidence",
    "--provider-rules-file",
    "--provider-rules-mode",
    "--validation-timeout",
    "--validation-concurrency",
    "--validation-provider",
    "--provider-endpoint",
    "--provider-header",
    "--fake-entropy",
    "--fake-diversity",
    "--fake-min-length",
    "--fake-path-file",
    "--run-id",
    "--state-mode",
    "--coverage-db",
    "--head-refresh",
    "--history-refresh",
    "--legacy-coverage",
    "--widget-min-interval",
    "--large-repo-files",
    "--large-repo-mode",
    "--api-min-interval",
    "--http-timeout",
    "--http-retries",
    "--repo-retries",
    "--repo-retry-delay",
    "--http-backoff",
    "--http-jitter",
    "--api-qps",
    "--widget-qps",
    "--token-pool",
    "--output-format",
    "--csv-columns",
    "--max-errors",
    "--repo",
    "--repos-file",
    "--repos-json",
    "--seed-json",
    "--kingfisher-bin",
];

pub const MANAGED_OPTIONS: [&str; 32] = [
    "--json",
    "--out",
    "--state-db",
    "--scan-mode",
    "--max-repos",
    "--kingfisher-bin",
    "--state-mode",
    "--full-history",
    "--masked",
    "--exclude-dropped",
    "--csv-columns",
    "--output-format",
    "--token-pool",
    "--provider-header",
    "--keyword-stats",
    "--run-id",
    "--target-success",
    "--replacement-buffer",
    "--discovery-mode",
    "--range-top-id",
    "--range-cursor",
    "--range-bottom-id",
    "--range-id-batch",
    "--range-id-workers",
    "--range-boundary-guard",
    "--range-direction",
    "--range-catalog-db",
    "--range-key",
    "--validate-findings",
    "--validation-timeout",
    "--validation-concurrency",
    "--no-minimal-request",
];

pub const PROVIDERS: [(&str, &str); 77] = [
    ("openai", "OpenAI"),
    ("anthropic", "Anthropic"),
    ("openrouter", "OpenRouter"),
    ("huggingface", "Hugging Face"),
    ("groq", "Groq"),
    ("xai", "xAI"),
    ("fireworks", "Fireworks"),
    ("replicate", "Replicate"),
    ("deepseek", "DeepSeek"),
    ("mistral", "Mistral"),
    ("cohere", "Cohere"),
    ("together", "Together AI"),
    ("cerebras", "Cerebras"),
    ("google_ai", "Google AI"),
    ("voyage", "Voyage AI"),
    ("stability", "Stability AI"),
    ("elevenlabs", "ElevenLabs"),
    ("moonshot", "月之暗面"),
    ("siliconflow", "硅基流动"),
    ("zhipu", "智谱 AI"),
    ("zai", "Z.ai"),
    ("minimax", "MiniMax"),
    ("dashscope", "阿里云百炼"),
    ("perplexity", "Perplexity"),
    ("volcengine_ark", "火山方舟"),
    ("fal", "fal.ai"),
    ("azure_openai", "Azure OpenAI"),
    ("aws_bedrock", "AWS Bedrock"),
    ("mineru", "MinerU"),
    ("google", "Google Gemini"),
    ("moonshot-cn", "Kimi (China)"),
    ("kimi-code", "Kimi Code"),
    ("kimi-code-cn", "Kimi Code (China)"),
    ("minimax-cn", "MiniMax (China)"),
    ("stepfun", "StepFun"),
    ("stepfun-cn", "StepFun (China)"),
    ("xiaomi", "Xiaomi MiMo"),
    ("longcat", "LongCat"),
    ("baidu-qianfan", "Baidu Qianfan"),
    ("tencent-cloud", "Tencent Cloud"),
    ("huaweicloud", "Huawei Cloud MaaS"),
    ("volcengine", "Volcengine Ark"),
    ("qwen", "Qwen"),
    ("qwen-cn", "Qwen (China)"),
    ("qwen-token-plan", "Qwen Token Plan"),
    ("bailian-token-plan", "Bailian Token Plan"),
    ("alibaba-token-plan", "Alibaba Cloud Token Plan"),
    ("qwencloud-token-plan", "Qwen Cloud Token Plan"),
    ("qwencloud", "Qwen Cloud"),
    ("bedrock", "Amazon Bedrock"),
    ("bedrock-mantle", "Amazon Bedrock (Mantle)"),
    ("ollama-cloud", "Ollama Cloud"),
    ("nous", "Nous Portal"),
    ("vercel", "Vercel AI Gateway"),
    ("gmicloud", "GMI Cloud"),
    ("opencode-go", "OpenCode Go"),
    ("clinepass", "ClinePass"),
    ("opencode-zen", "OpenCode Zen"),
    ("kilo", "Kilo Gateway"),
    ("commandcode", "Command Code"),
    ("fireworks-nexus", "Fireworks Nexus"),
    ("nvidia", "NVIDIA NIM"),
    ("modelscope", "ModelScope"),
    ("aihubmix", "AiHubMix"),
    ("pipellm", "PipeLLM"),
    ("302ai", "302.AI"),
    ("cherryin", "CherryIN"),
    ("yylx", "鱼鱼连线"),
    ("aigocode", "AIGoCode"),
    ("typesafe", "TypeSafe Jev"),
    ("vercel-jev", "Jev · Vercel AI Gateway"),
    ("cloudflare-jev", "Cloudflare Workers AI · Jev, Clef"),
    ("bailian-decision", "Bailian Decision Model"),
    ("qwen-decision", "Qwen Decision Model"),
    ("volcengine-decision", "Volcengine Ark Decision"),
    ("ollama", "Ollama"),
    ("lmstudio", "LM Studio"),
];

/// 0.3.0 `FINDING_STATUSES` (`CANARY` is backend-only and legal for findings).
pub const FINDING_STATUSES: [CatalogItem; 5] = [
    item("UNVERIFIED", "待验证"),
    item("PLACEHOLDER", "占位符"),
    item("INVALID_FORMAT", "格式无效"),
    item("LIKELY_FAKE", "疑似假 Key"),
    item("LOW_CONFIDENCE", "低置信度"),
];

/// 0.3.0 `SCOPES`.
pub const SCOPES: [CatalogItem; 2] = [item("head", "当前版本"), item("history", "历史提交")];

/// 0.3.0 `STATES`.
pub const STATES: [CatalogItem; 4] = [
    item("new", "待处理"),
    item("handled", "已处理"),
    item("ignored", "已忽略"),
    item("false_positive", "误报"),
];

/// 0.3.0 `RUN_STATUSES` (without `deleted`).
pub const RUN_STATUSES: [CatalogItem; 7] = [
    item("queued", "排队中"),
    item("running", "运行中"),
    item("stopping", "停止中"),
    item("completed", "已完成"),
    item("partial", "部分完成"),
    item("failed", "失败"),
    item("stopped", "已停止"),
];

/// 0.3.0 `VALIDATION_STATUSES`.
pub const VALIDATION_STATUSES: [CatalogItem; 10] = [
    item("VALID", "有效"),
    item("VALID_LIMITED", "有效（受限）"),
    item("INVALID", "无效"),
    item("FORBIDDEN", "无权限"),
    item("RATE_LIMITED", "被限流"),
    item("UNKNOWN", "未知"),
    item("NO_ENDPOINT", "无可验证接口"),
    item("NO_SECRET", "缺少多字段凭据"),
    item("NO_KEY", "无 Key"),
    item("UNKNOWN_PROVIDER", "未知厂商"),
];

/// 0.3.0 `QUOTA_STATUSES` plus the additive "not checked" distinction.
pub const QUOTA_STATUSES: [CatalogItem; 5] = [
    item("QUOTA_OK", "额度查询成功"),
    item("QUOTA_ERROR", "额度查询失败"),
    item("QUOTA_NOT_CHECKED", "额度未检查"),
    item("NO_QUOTA_ENDPOINT", "无额度接口"),
    item("NO_ENDPOINT", "无可验证接口"),
];

/// 0.3.0 `AUDIT_ACTIONS`.
pub const AUDIT_ACTIONS: [CatalogItem; 18] = [
    item("login", "登录成功"),
    item("login.failed", "登录失败"),
    item("logout", "退出登录"),
    item("password.change", "修改密码"),
    item("settings.update", "更新设置"),
    item("run.start", "启动扫描"),
    item("run.stop", "停止扫描"),
    item("run.delete", "删除任务"),
    item("finding.reveal", "查看原始 Key"),
    item("finding.state", "更新命中状态"),
    item("finding.export", "导出命中结果"),
    item("finding.manual_validate", "手动验证 Key"),
    item("finding.bulk_validate", "批量验证 Key"),
    item("finding.bulk_state", "批量更新处置"),
    item("keyword.config", "更新关键词配置"),
    item("schedule.update", "更新定时扫描"),
    item("schedule.run", "手动触发定时扫描"),
    item("revalidation.update", "更新 Key 复验计划"),
];

fn items(values: &[CatalogItem]) -> Vec<Value> {
    values
        .iter()
        .map(|entry| json!({"value": entry.value, "label": entry.label}))
        .collect()
}

fn advanced_options() -> Vec<Value> {
    let mut options: Vec<&str> = FLAG_OPTIONS
        .iter()
        .chain(VALUE_OPTIONS.iter())
        .copied()
        .collect();
    options.sort_unstable();
    options.dedup();
    options
        .into_iter()
        .map(|option| {
            json!({
                "value": option,
                "label": option,
                "kind": if FLAG_OPTIONS.contains(&option) { "flag" } else { "value" },
                "managed": MANAGED_OPTIONS.contains(&option),
            })
        })
        .collect()
}

/// `GET /api/meta/catalog`.
///
/// # Errors
///
/// `401` without a session.
pub async fn get_catalog(_user: CurrentUser) -> Json<Value> {
    let providers: Vec<Value> = PROVIDERS
        .iter()
        .map(|(value, label)| json!({"value": value, "label": label}))
        .collect();
    Json(json!({
        "providers": providers,
        "finding_statuses": items(&FINDING_STATUSES),
        "scopes": items(&SCOPES),
        "states": items(&STATES),
        "run_statuses": items(&RUN_STATUSES),
        "validation_statuses": items(&VALIDATION_STATUSES),
        "quota_statuses": items(&QUOTA_STATUSES),
        "audit_actions": items(&AUDIT_ACTIONS),
        "advanced_options": advanced_options(),
    }))
}

fn auth_label(provider: &str) -> &'static str {
    match akc_verify::probes::auth_scheme_for_provider(provider) {
        akc_verify::probes::AuthScheme::Bearer => "bearer",
        akc_verify::probes::AuthScheme::ApiKey => "api_key",
        akc_verify::probes::AuthScheme::XApiKey => "x-api-key",
        akc_verify::probes::AuthScheme::XiApiKey => "xi-api-key",
        akc_verify::probes::AuthScheme::Key => "key",
        akc_verify::probes::AuthScheme::Query => "query_key",
        akc_verify::probes::AuthScheme::SigV4 => "sigv4",
    }
}

const NO_LIST_PROVIDERS: [&str; 5] = [
    "voyage",
    "baidu-qianfan",
    "volcengine",
    "bedrock",
    "fireworks-nexus",
];

static PROVIDER_DEFAULTS: OnceLock<Map<String, Value>> = OnceLock::new();

fn first_protocol_url(routes: &[&RouteSpec], protocol: Protocol) -> String {
    routes
        .iter()
        .find(|route| route.protocol == protocol)
        .map_or_else(String::new, |route| route.base_url.clone())
}

fn build_provider_defaults() -> Map<String, Value> {
    let mut providers = Map::new();
    for provider in akc_verify::catalog::catalog().providers() {
        let routes = akc_verify::catalog::provider_routes(provider);
        let Some(first) = routes.first() else {
            continue;
        };
        let selection = select_routes(provider, "", "");
        let quota = selection
            .routes
            .iter()
            .find_map(|selected| selected.quota_source.as_ref());
        let models_url = routes
            .iter()
            .map(|route| route.models_endpoint.clone())
            .find(|url| !url.is_empty())
            .unwrap_or_default();
        let region = first.region.clone();
        let plan = if region.is_empty() {
            String::new()
        } else {
            first.plan.clone()
        };
        providers.insert(
            provider.to_owned(),
            json!({
                "name": provider_label(provider),
                "auth": auth_label(provider),
                "models_url": models_url,
                "models_list_url": models_url.clone(),
                "quota_url": quota.map_or_else(String::new, |source| source.url.clone()),
                "chat_url": first_protocol_url(&routes, Protocol::OpenAiChat),
                "responses_url": first_protocol_url(&routes, Protocol::Responses),
                "anthropic_url": first_protocol_url(&routes, Protocol::Anthropic),
                "gemini_url": first_protocol_url(&routes, Protocol::Gemini),
                "decide_url": first_protocol_url(&routes, Protocol::Decision),
                "quota_fields": quota.map_or_else(Vec::new, |source| source.fields.clone()),
                "quota_kind": quota.map_or_else(String::new, |source| source.kind.clone()),
                "region": region.clone(),
                "region_name": region,
                "plan": plan,
                "no_list": NO_LIST_PROVIDERS.contains(&provider),
                "supported": routes.iter().any(|route| route.supported),
                "note": "",
            }),
        );
    }
    providers
}

fn provider_defaults() -> &'static Map<String, Value> {
    PROVIDER_DEFAULTS.get_or_init(build_provider_defaults)
}

/// Provider specifications derived from the frozen route catalog.
///
/// # Errors
///
/// `401` without a session.
pub async fn get_providers(_user: CurrentUser) -> Json<Value> {
    Json(json!({ "providers": provider_defaults() }))
}

fn provider_label(provider: &str) -> String {
    PROVIDERS
        .iter()
        .find(|(value, _)| *value == provider)
        .map_or_else(|| provider.to_owned(), |(_, label)| (*label).to_owned())
}

/// `GET /api/meta/system`.
///
/// # Errors
///
/// `401` without a session; `500` on store failure.
pub async fn get_system(
    State(state): State<AppState>,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    let active_runs = state
        .run_store
        .count_active_runs()
        .await
        .map_err(|error| ApiError::from_store(&error, "meta.active_runs"))?;
    Ok(Json(json!({
        "version": VERSION,
        "workspace": state.config.workspace.display().to_string(),
        "db_path": redacted_database_url(&state.config.database_url),
        "runs_dir": state.config.runs_dir.display().to_string(),
        "reports_dir": state.config.reports_dir.display().to_string(),
        "disk_free_bytes": 0,
        "max_active_runs": state.config.max_active_runs,
        "active_runs": active_runs,
    })))
}

/// Redact credentials out of the PostgreSQL URL before it reaches the client.
#[must_use]
pub fn redacted_database_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    format!("{scheme}://{host}")
}

/// timestamp helper used by the system payload (kept for future fields).
#[must_use]
pub fn checked_at() -> String {
    iso_utc(chrono::Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_counts_match_the_0_3_0_tables() {
        assert_eq!(PROVIDERS.len(), 77);
        assert_eq!(FLAG_OPTIONS.len(), 26);
        assert_eq!(VALUE_OPTIONS.len(), 130);
        assert_eq!(MANAGED_OPTIONS.len(), 32);
        assert_eq!(AUDIT_ACTIONS.len(), 18);
        assert_eq!(advanced_options().len(), 26 + 130);
    }

    #[test]
    fn managed_options_are_marked() {
        let options = advanced_options();
        let entry = options
            .iter()
            .find(|option| option["value"] == json!("--run-id"))
            .expect("--run-id");
        assert_eq!(entry["managed"], json!(true));
        assert_eq!(entry["kind"], json!("value"));
    }

    #[test]
    fn provider_defaults_cover_every_catalog_provider_and_quota_route() {
        let providers = provider_defaults();
        assert_eq!(providers.len(), 77);
        assert_eq!(
            providers.len(),
            akc_verify::catalog::catalog().stats().providers
        );

        let deepseek = providers.get("deepseek").expect("deepseek defaults");
        assert_eq!(
            deepseek["quota_url"],
            json!("https://api.deepseek.com/user/balance")
        );
        assert_eq!(deepseek["quota_fields"], json!(["balance_infos"]));
        assert_eq!(
            deepseek["models_list_url"],
            json!("https://api.deepseek.com/models")
        );
        assert_eq!(
            deepseek["responses_url"],
            json!("https://api.deepseek.com/v1/responses")
        );
        assert_eq!(
            deepseek["anthropic_url"],
            json!("https://api.deepseek.com/anthropic/v1/messages")
        );
        for field in [
            "name",
            "auth",
            "models_url",
            "models_list_url",
            "quota_url",
            "chat_url",
            "responses_url",
            "anthropic_url",
            "gemini_url",
            "decide_url",
            "quota_fields",
            "quota_kind",
            "region",
            "region_name",
            "plan",
            "no_list",
            "supported",
            "note",
        ] {
            assert!(
                deepseek.get(field).is_some(),
                "missing provider field {field}"
            );
        }

        assert_eq!(
            providers.get("openrouter").expect("openrouter defaults")["quota_url"],
            json!("https://openrouter.ai/api/v1/credits")
        );
        assert_eq!(
            providers.get("openrouter").expect("openrouter defaults")["models_list_url"],
            json!("https://openrouter.ai/api/v1/models")
        );
        assert_eq!(
            providers.get("bedrock").expect("bedrock defaults")["region_name"],
            json!("us-east-1")
        );
        assert_eq!(
            providers.get("voyage").expect("voyage defaults")["no_list"],
            json!(true)
        );
        assert_eq!(
            providers.get("openai").expect("openai defaults")["quota_url"],
            json!("")
        );
    }

    #[test]
    fn database_urls_lose_their_credentials() {
        assert_eq!(
            redacted_database_url("postgres://user:secret@db:5432/panel"),
            "postgres://db:5432/panel"
        );
        assert_eq!(redacted_database_url(""), "");
    }
}
