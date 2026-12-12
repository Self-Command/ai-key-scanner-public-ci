//! Route selection, ported from `validation.py::_candidate_specs`,
//! `route_score` and `_expand_quota_routes` (`bab5024`).
//!
//! The Python selector works on `ProviderSpec` objects, while this crate is
//! catalog-first. A catalog group — every route sharing
//! `(provider_id, region, plan)` — reconstructs the URL surface of one Python
//! spec; the scoring function is then applied to that group exactly as Python
//! applied it to the spec. The handful of runtime candidate specs Python adds
//! in `_candidate_specs` (OpenAI admin keys, Moonshot/Kimi intl variants,
//! Zhipu ↔ Z.ai, MiniMax intl, DashScope intl) are recreated in
//! [`runtime_specs`]; they never enter `catalog.json` and never appear in
//! [`crate::catalog::provider_routes`].
//!
//! Deliberate scope limits:
//!
//! * **No family fallback.** Selection only considers routes whose
//!   `provider_id` is the requested provider. `routes_for_family` is for the
//!   panel's `credentialroute` table, not for picking probes.
//! * **No request budget.** The result is `_candidate_specs`-sized: 51 routes
//!   for `bedrock-mantle` stay 51.
//! * **`multi_field` is `INCOMPLETE_CREDENTIAL`.** A `multi_field` route has no
//!   keyed endpoint, so it is returned for diagnostics but marked
//!   [`SelectionStatus::IncompleteCredential`] and never probed.
//! * Quota expansion is a route-level adaptation: each selected route is paired
//!   with every quota source the baseline would attach to its spec.

use std::collections::{BTreeSet, HashSet};
use std::sync::LazyLock;

use akc_keyrules::canonical_family_or_self;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::catalog::{Catalog, Protocol, RouteOrigin, RouteSpec, catalog, url_host, url_path};

/// Diagnostic code for credentials that need more than a single key.
pub const INCOMPLETE_CREDENTIAL: &str = "INCOMPLETE_CREDENTIAL";

/// Providers whose Python base `ProviderSpec` carries both `models_url` and
/// `models_list_url`.
///
/// `route_score` counted each URL separately. The frozen catalog collapses the
/// pair into `models_endpoint`, so the second occurrence is restored here. The
/// list is a frozen fact from `PROVIDER_SPECS` @ `bab5024` (51 entries).
const BASE_MODELS_LIST_DUPLICATED: [&str; 51] = [
    "302ai",
    "aigocode",
    "aihubmix",
    "alibaba-token-plan",
    "baidu-qianfan",
    "bailian-decision",
    "bailian-token-plan",
    "bedrock",
    "bedrock-mantle",
    "cherryin",
    "clinepass",
    "cloudflare-jev",
    "commandcode",
    "deepseek",
    "fireworks-nexus",
    "gmicloud",
    "google",
    "huaweicloud",
    "kilo",
    "kimi-code",
    "kimi-code-cn",
    "lmstudio",
    "longcat",
    "minimax-cn",
    "modelscope",
    "moonshot-cn",
    "nous",
    "nvidia",
    "ollama",
    "ollama-cloud",
    "opencode-go",
    "opencode-zen",
    "openrouter",
    "pipellm",
    "qwen",
    "qwen-cn",
    "qwen-decision",
    "qwen-token-plan",
    "qwencloud",
    "qwencloud-token-plan",
    "siliconflow",
    "stepfun",
    "stepfun-cn",
    "tencent-cloud",
    "typesafe",
    "vercel",
    "vercel-jev",
    "volcengine",
    "volcengine-decision",
    "xiaomi",
    "yylx",
];

fn base_models_repeats(provider: &str) -> usize {
    if BASE_MODELS_LIST_DUPLICATED.contains(&provider) {
        2
    } else {
        1
    }
}

/// One independently queryable allowance source.
///
/// Mirrors Python's `QuotaSource`; `kind` distinguishes wallet, plan window and
/// relay usage so a successful plan read and a failed wallet read cannot be
/// collapsed into one provider-wide status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaSource {
    /// `wallet`, `credits`, `percentage`, `plan_window`, `usage` or `quota`.
    pub kind: String,
    /// Endpoint URL.
    pub url: String,
    /// Auth override (`bearer` for the Zhipu/Z.ai account report).
    pub auth: String,
    /// HTTP method.
    pub method: String,
    /// Request body.
    pub body: String,
    /// Dotted payload fields, kept for compatibility with `_extract_quota`.
    pub fields: Vec<String>,
    /// Human-readable note.
    pub note: String,
}

/// A route selected for probing, optionally paired with a quota source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedRoute {
    /// The route to probe.
    pub route: RouteSpec,
    /// The quota/account variant attached by `_expand_quota_routes`.
    pub quota_source: Option<QuotaSource>,
}

impl SelectedRoute {
    /// Whether this selected route can actually receive a keyed request.
    pub fn probeable(&self) -> bool {
        self.route.is_probeable()
    }

    /// The route's protocol.
    pub fn protocol(&self) -> Protocol {
        self.route.protocol
    }

    /// The quota endpoint, or an empty string.
    pub fn quota_url(&self) -> &str {
        self.quota_source
            .as_ref()
            .map_or("", |source| source.url.as_str())
    }
}

/// Aggregate outcome of selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SelectionStatus {
    /// At least one route can be probed.
    #[serde(rename = "OK")]
    Ok,
    /// Routes exist but none is supported/probeable (e.g. local providers).
    #[serde(rename = "UNSUPPORTED")]
    Unsupported,
    /// Only `multi_field` routes: the credential needs extra fields.
    #[serde(rename = "INCOMPLETE_CREDENTIAL")]
    IncompleteCredential,
    /// The provider is not in the catalog.
    #[serde(rename = "UNKNOWN_PROVIDER")]
    UnknownProvider,
}

impl SelectionStatus {
    /// The diagnostic string.
    pub const fn as_str(self) -> &'static str {
        match self {
            SelectionStatus::Ok => "OK",
            SelectionStatus::Unsupported => "UNSUPPORTED",
            SelectionStatus::IncompleteCredential => INCOMPLETE_CREDENTIAL,
            SelectionStatus::UnknownProvider => "UNKNOWN_PROVIDER",
        }
    }
}

/// Result of selecting routes for one credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    /// Provider that was requested.
    pub provider_id: String,
    /// Selection outcome.
    pub status: SelectionStatus,
    /// Selected route variants, in Python expansion order.
    pub routes: Vec<SelectedRoute>,
}

impl Selection {
    /// Routes that can receive a keyed probe.
    pub fn probeable(&self) -> impl Iterator<Item = &SelectedRoute> {
        self.routes.iter().filter(|route| route.probeable())
    }

    /// Number of probeable route variants.
    pub fn probeable_count(&self) -> usize {
        self.probeable().count()
    }

    /// Whether the credential is missing required fields.
    pub fn incomplete_credential(&self) -> bool {
        self.status == SelectionStatus::IncompleteCredential
    }

    /// Whether this provider has no catalog entry.
    pub fn unknown_provider(&self) -> bool {
        self.status == SelectionStatus::UnknownProvider
    }
}

/// Reconstructed Python `ProviderSpec` URL surface for one group.
#[derive(Debug, Clone)]
struct SpecView {
    region: String,
    plan: String,
    routes: Vec<RouteSpec>,
    models: String,
    chat: String,
    responses: String,
    anthropic: String,
    gemini: String,
    decide: String,
    /// Python specs backed by a Magpie preset carry both `models_url` and
    /// `models_list_url`; the frozen catalog collapses them into one field.
    /// `route_score` counted that URL twice, so this bit restores it.
    models_repeats: usize,
}

impl SpecView {
    fn from_route(route: &RouteSpec) -> Self {
        let repeats = if route.region.is_empty() {
            base_models_repeats(&route.provider_id)
        } else {
            2
        };
        let mut view = Self {
            region: route.region.clone(),
            plan: route.plan.clone(),
            routes: Vec::new(),
            models: String::new(),
            chat: String::new(),
            responses: String::new(),
            anthropic: String::new(),
            gemini: String::new(),
            decide: String::new(),
            models_repeats: repeats,
        };
        view.add_route(route.clone());
        view
    }

    fn add_route(&mut self, route: RouteSpec) {
        if self.models.is_empty() && !route.models_endpoint.is_empty() {
            self.models = route.models_endpoint.clone();
        }
        match route.protocol {
            Protocol::OpenAiChat => {
                if self.chat.is_empty() {
                    self.chat = route.base_url.clone();
                }
            }
            Protocol::Responses => {
                if self.responses.is_empty() {
                    self.responses = route.base_url.clone();
                }
            }
            Protocol::Anthropic => {
                if self.anthropic.is_empty() {
                    self.anthropic = route.base_url.clone();
                }
            }
            Protocol::Gemini => {
                if self.gemini.is_empty() {
                    self.gemini = route.base_url.clone();
                }
            }
            Protocol::Decision => {
                if self.decide.is_empty() {
                    self.decide = route.base_url.clone();
                }
            }
            Protocol::MultiField => {}
        }
        self.routes.push(route);
    }

    fn marker(&self) -> (String, String, String, String, String) {
        (
            self.models.clone(),
            self.chat.clone(),
            self.responses.clone(),
            self.anthropic.clone(),
            self.region.clone(),
        )
    }

    fn endpoint_urls(&self) -> [&str; 6] {
        [
            &self.models,
            &self.chat,
            &self.responses,
            &self.anthropic,
            &self.gemini,
            &self.decide,
        ]
    }
}

struct RuntimeSpec {
    region: &'static str,
    plan: &'static str,
    chat: &'static str,
    responses: &'static str,
    anthropic: &'static str,
    models: &'static str,
    models_repeats: usize,
}

impl SpecView {
    fn from_runtime(provider: &str, spec: &RuntimeSpec) -> Self {
        let family = canonical_family_or_self(provider);
        let mut view = Self {
            region: spec.region.to_owned(),
            plan: spec.plan.to_owned(),
            routes: Vec::new(),
            models: String::new(),
            chat: String::new(),
            responses: String::new(),
            anthropic: String::new(),
            gemini: String::new(),
            decide: String::new(),
            models_repeats: spec.models_repeats,
        };
        let candidates = [
            (Protocol::OpenAiChat, spec.chat),
            (Protocol::Responses, spec.responses),
            (Protocol::Anthropic, spec.anthropic),
            (Protocol::Gemini, ""),
            (Protocol::Decision, ""),
        ];
        for (protocol, base_url) in candidates {
            if base_url.is_empty() {
                continue;
            }
            view.add_route(RouteSpec {
                provider_id: provider.to_owned(),
                family: family.clone(),
                preset_id: provider.to_owned(),
                region: spec.region.to_owned(),
                plan: spec.plan.to_owned(),
                protocol,
                base_url: base_url.to_owned(),
                auth_endpoint: spec.models.to_owned(),
                models_endpoint: spec.models.to_owned(),
                models_unauthenticated: false,
                supported: true,
                route_origin: RouteOrigin::Official,
                adapter_version: "v2".to_owned(),
            });
        }
        if view.routes.is_empty() {
            view.add_route(RouteSpec {
                provider_id: provider.to_owned(),
                family,
                preset_id: provider.to_owned(),
                region: spec.region.to_owned(),
                plan: spec.plan.to_owned(),
                protocol: Protocol::MultiField,
                base_url: String::new(),
                auth_endpoint: spec.models.to_owned(),
                models_endpoint: spec.models.to_owned(),
                models_unauthenticated: false,
                supported: false,
                route_origin: RouteOrigin::Official,
                adapter_version: "v2".to_owned(),
            });
        }
        if view.models.is_empty() {
            view.models = spec.models.to_owned();
        }
        view
    }
}

/// Python's runtime candidate specs (`_candidate_specs` `replace(...)` blocks).
fn runtime_specs(provider: &str, api_key: &str) -> Vec<RuntimeSpec> {
    match provider {
        "moonshot" => vec![
            RuntimeSpec {
                region: "intl",
                plan: "vendor",
                chat: "https://api.moonshot.ai/v1/chat/completions",
                responses: "",
                anthropic: "https://api.moonshot.ai/anthropic/v1/messages",
                models: "https://api.moonshot.ai/v1/models",
                models_repeats: 2,
            },
            RuntimeSpec {
                region: "cn",
                plan: "vendor",
                chat: "https://api.kimi.com/coding/v1/chat/completions",
                responses: "",
                anthropic: "https://api.moonshot.ai/anthropic/v1/messages",
                models: "https://api.kimi.com/coding/v1/models",
                models_repeats: 2,
            },
            RuntimeSpec {
                region: "intl",
                plan: "vendor",
                chat: "https://api.kimi.ai/coding/v1/chat/completions",
                responses: "",
                anthropic: "https://api.moonshot.ai/anthropic/v1/messages",
                models: "https://api.kimi.ai/coding/v1/models",
                models_repeats: 2,
            },
        ],
        "zhipu" => vec![RuntimeSpec {
            region: "intl",
            plan: "vendor",
            chat: "https://api.z.ai/api/paas/v4/chat/completions",
            responses: "https://api.z.ai/api/v1/responses",
            anthropic: "https://api.z.ai/api/anthropic/v1/messages",
            models: "https://api.z.ai/api/paas/v4/models",
            models_repeats: 2,
        }],
        "zai" => vec![RuntimeSpec {
            region: "cn",
            plan: "vendor",
            chat: "https://open.bigmodel.cn/api/paas/v4/chat/completions",
            responses: "",
            anthropic: "https://open.bigmodel.cn/api/anthropic/v1/messages",
            models: "https://open.bigmodel.cn/api/paas/v4/models",
            models_repeats: 2,
        }],
        "minimax" => vec![RuntimeSpec {
            region: "intl",
            plan: "vendor",
            chat: "https://api.minimax.io/v1/chat/completions",
            responses: "",
            anthropic: "https://api.minimax.io/anthropic/v1/messages",
            models: "https://api.minimax.io/v1/models",
            models_repeats: 2,
        }],
        "dashscope" => vec![RuntimeSpec {
            region: "intl",
            plan: "",
            chat: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/chat/completions",
            responses: "",
            anthropic: "",
            models: "https://dashscope-intl.aliyuncs.com/api/v1/models",
            models_repeats: 1,
        }],
        _ => Vec::new(),
    }
    .into_iter()
    .chain(openai_admin_spec(provider, api_key))
    .collect()
}

fn openai_admin_spec(provider: &str, api_key: &str) -> Option<RuntimeSpec> {
    if provider == "openai" && api_key.starts_with("sk-admin-") {
        Some(RuntimeSpec {
            region: "",
            plan: "vendor",
            chat: "",
            responses: "",
            anthropic: "",
            models: "https://api.openai.com/v1/organization/projects",
            models_repeats: 1,
        })
    } else {
        None
    }
}

fn candidate_views(cat: &Catalog, provider: &str, api_key: &str) -> Vec<SpecView> {
    let mut views: Vec<SpecView> = Vec::new();
    for route in cat.provider_routes(provider) {
        if let Some(view) = views
            .iter_mut()
            .find(|view| view.region == route.region && view.plan == route.plan)
        {
            view.add_route(route.clone());
        } else {
            views.push(SpecView::from_route(route));
        }
    }
    let mut runtime = runtime_specs(provider, api_key);
    if provider == "openai" && api_key.starts_with("sk-admin-") {
        // Python `insert(0, ...)` for the admin spec.
        if let Some(spec) = runtime.pop() {
            views.insert(0, SpecView::from_runtime(provider, &spec));
        }
    } else {
        for spec in &runtime {
            views.push(SpecView::from_runtime(provider, spec));
        }
    }
    let mut seen = HashSet::new();
    views.retain(|view| seen.insert(view.marker()));
    views
}

static HOST_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:https?://)?([a-z0-9](?:[a-z0-9.-]*[a-z0-9])?\.[a-z]{2,})")
        .expect("the context-host regex is a constant and must compile")
});

const KNOWN_CONTEXT_HOSTS: [&str; 13] = [
    "open.bigmodel.cn",
    "api.z.ai",
    "api.moonshot.cn",
    "api.moonshot.ai",
    "api.kimi.com",
    "api.kimi.ai",
    "api.minimaxi.com",
    "api.minimax.io",
    "api.minimax.chat",
    "dashscope.aliyuncs.com",
    "dashscope-intl.aliyuncs.com",
    "api.siliconflow.cn",
    "api.siliconflow.com",
];

fn context_hosts(context: &str) -> BTreeSet<String> {
    let text = context.to_ascii_lowercase();
    let mut hosts: BTreeSet<String> = KNOWN_CONTEXT_HOSTS
        .iter()
        .filter(|host| text.contains(**host))
        .map(|host| (*host).to_owned())
        .collect();
    for capture in HOST_RE.captures_iter(&text) {
        if let Some(host) = capture.get(1) {
            hosts.insert(host.as_str().trim_end_matches('.').to_owned());
        }
    }
    hosts
}

fn context_region(context: &str) -> &'static str {
    let text = context.to_ascii_lowercase();
    const INTL: [&str; 6] = [
        "dashscope-intl",
        "api.moonshot.ai",
        "api.z.ai",
        "api.minimax.io",
        "api.siliconflow.com",
        "api.kimi.ai",
    ];
    const CN: [&str; 7] = [
        "open.bigmodel.cn",
        "api.moonshot.cn",
        "api.minimaxi.com",
        "api.minimax.chat",
        "dashscope.aliyuncs.com",
        "api.siliconflow.cn",
        "api.kimi.com",
    ];
    if INTL.iter().any(|marker| text.contains(marker)) {
        return "intl";
    }
    if CN.iter().any(|marker| text.contains(marker)) {
        return "cn";
    }
    ""
}

fn host_region(url: &str) -> &'static str {
    let Some(host) = url_host(url) else {
        return "";
    };
    let host = host.to_ascii_lowercase();
    if host.contains("dashscope-intl")
        || host.ends_with("api.moonshot.ai")
        || host.ends_with("api.z.ai")
        || host.ends_with("api.minimax.io")
        || host.ends_with("api.siliconflow.com")
        || host.ends_with("api.kimi.ai")
    {
        return "intl";
    }
    if host.ends_with("open.bigmodel.cn")
        || host.ends_with("api.moonshot.cn")
        || host.ends_with("api.minimaxi.com")
        || host.ends_with("api.minimax.chat")
        || host.ends_with("dashscope.aliyuncs.com")
        || host.ends_with("api.siliconflow.cn")
        || host.ends_with("api.kimi.com")
    {
        return "cn";
    }
    ""
}

fn spec_region(view: &SpecView) -> &'static str {
    let region = view.region.to_ascii_lowercase();
    if !region.is_empty() {
        if ["cn", "china", "beijing", "cn-"]
            .iter()
            .any(|token| region.contains(token))
        {
            return "cn";
        }
        if ["intl", "global", "sgp", "singapore", "ams", "europe"]
            .iter()
            .any(|token| region.contains(token))
        {
            return "intl";
        }
    }
    for url in view.endpoint_urls() {
        let region = host_region(url);
        if !region.is_empty() {
            return region;
        }
    }
    ""
}

fn route_score(view: &SpecView, hosts: &BTreeSet<String>, context: &str) -> i32 {
    let mut score = 0_i32;
    let mut primary: Vec<&str> = Vec::new();
    for _ in 0..view.models_repeats {
        primary.push(&view.models);
    }
    primary.push(&view.chat);
    primary.push(&view.responses);
    if primary.iter().all(|url| url.is_empty()) {
        primary.clear();
        primary.push(&view.anthropic);
    }
    let primary_hosts: BTreeSet<String> = primary
        .iter()
        .filter_map(|url| url_host(url))
        .map(str::to_ascii_lowercase)
        .collect();
    if !hosts.is_empty() && !primary_hosts.is_disjoint(hosts) {
        score += 8;
    }
    let mut urls: Vec<&str> = Vec::new();
    for _ in 0..view.models_repeats {
        urls.push(&view.models);
    }
    urls.push(&view.chat);
    urls.push(&view.responses);
    urls.push(&view.anthropic);
    urls.push(&view.gemini);
    urls.push(&view.decide);
    for url in urls {
        let mut path = url_path(url).trim_end_matches('/').to_ascii_lowercase();
        for suffix in ["/chat/completions", "/responses", "/v1/messages", "/models"] {
            if let Some(stripped) = path.strip_suffix(suffix) {
                path = stripped.to_owned();
                break;
            }
        }
        if path.len() > 1 && context.contains(&path) {
            score += 2;
        }
    }
    score
}

fn add_source(sources: &mut Vec<QuotaSource>, source: QuotaSource) {
    let url = source.url.trim().to_owned();
    if url.is_empty() {
        return;
    }
    let mut source = source;
    source.url = url;
    if source.kind.is_empty() {
        source.kind = "quota".to_owned();
    }
    if let Some(existing) = sources.iter_mut().find(|item| item.url == source.url) {
        if !matches!(existing.kind.as_str(), "" | "quota") {
            return;
        }
        if matches!(source.kind.as_str(), "" | "quota") {
            return;
        }
        *existing = source;
        return;
    }
    sources.push(source);
}

fn quota_source(
    kind: &str,
    url: &str,
    auth: &str,
    method: &str,
    body: &str,
    fields: &[&str],
    note: &str,
) -> QuotaSource {
    QuotaSource {
        kind: kind.to_owned(),
        url: url.to_owned(),
        auth: auth.to_owned(),
        method: method.to_owned(),
        body: body.to_owned(),
        fields: fields.iter().map(|field| (*field).to_owned()).collect(),
        note: note.to_owned(),
    }
}

fn url_origin(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let Some(host) = rest.split(['/', '?', '#']).next() else {
        return String::new();
    };
    if host.is_empty() {
        String::new()
    } else {
        format!("{scheme}://{host}")
    }
}

/// Port of `_quota_sources_for` for one reconstructed spec.
///
/// The frozen catalog has no quota columns, so the baseline's `spec.quota_url`
/// short-circuit is omitted: every checked-in `quota_url` is also re-added by
/// one of the host/provider rules below, with the same final kind and auth.
fn quota_sources_for(provider: &str, view: &SpecView) -> Vec<QuotaSource> {
    let mut sources = Vec::new();
    let endpoint_urls = view.endpoint_urls();
    let hosts: BTreeSet<String> = endpoint_urls
        .iter()
        .filter_map(|url| url_host(url))
        .map(str::to_ascii_lowercase)
        .collect();
    let joined = endpoint_urls.join(" ").to_ascii_lowercase();
    let has = |host: &str| hosts.contains(host);

    if provider == "deepseek" || has("api.deepseek.com") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.deepseek.com/user/balance",
                "",
                "GET",
                "",
                &["balance_infos"],
                "",
            ),
        );
    }
    if has("api.moonshot.cn") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.moonshot.cn/v1/users/me/balance",
                "",
                "GET",
                "",
                &["data.available_balance"],
                "CNY wallet",
            ),
        );
    }
    if has("api.moonshot.ai") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.moonshot.ai/v1/users/me/balance",
                "",
                "GET",
                "",
                &["data.available_balance"],
                "USD wallet",
            ),
        );
    }
    if provider == "kimi-code"
        || provider == "kimi-code-cn"
        || has("api.kimi.com")
        || has("api.kimi.ai")
    {
        for url in [&view.chat, &view.responses, &view.anthropic] {
            let mut base = url.trim_end_matches('/').to_owned();
            for suffix in ["/chat/completions", "/responses", "/v1/messages"] {
                if let Some(stripped) = base.strip_suffix(suffix) {
                    base = stripped.to_owned();
                    break;
                }
            }
            if !base.contains("/coding") {
                continue;
            }
            add_source(
                &mut sources,
                quota_source(
                    "plan",
                    &(base + "/usages"),
                    "",
                    "GET",
                    "",
                    &["limits", "usage"],
                    "Kimi Code plan",
                ),
            );
            break;
        }
    }
    if has("openrouter.ai") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://openrouter.ai/api/v1/credits",
                "",
                "GET",
                "",
                &["data.total_credits", "data.total_usage"],
                "",
            ),
        );
    }
    if has("api.siliconflow.cn") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.siliconflow.cn/v1/user/info",
                "",
                "GET",
                "",
                &["data.totalBalance", "data.chargeBalance", "data.balance"],
                "CNY wallet",
            ),
        );
    }
    if has("api.siliconflow.com") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.siliconflow.com/v1/user/info",
                "",
                "GET",
                "",
                &["data.totalBalance", "data.chargeBalance", "data.balance"],
                "USD wallet",
            ),
        );
    }
    if has("open.bigmodel.cn") || provider == "zhipu" {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://open.bigmodel.cn/api/biz/account/query-customer-account-report",
                "bearer",
                "GET",
                "",
                &["data.totalBalance", "data.balance"],
                "CNY wallet",
            ),
        );
    }
    if has("api.z.ai") || provider == "zai" {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.z.ai/api/biz/account/query-customer-account-report",
                "bearer",
                "GET",
                "",
                &["data.totalBalance", "data.balance"],
                "USD wallet",
            ),
        );
    }
    // MiniMax coding-plan routes are cookie-only; the baseline deliberately adds
    // no quota source so a live key is not convicted by a console surface.
    if has("api.stepfun.com") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.stepfun.com/v1/accounts",
                "",
                "GET",
                "",
                &["balance"],
                "",
            ),
        );
    }
    if has("api.stepfun.ai") {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://api.stepfun.ai/v1/accounts",
                "",
                "GET",
                "",
                &["balance"],
                "",
            ),
        );
    }
    if has("api.commandcode.ai") || provider == "commandcode" {
        add_source(
            &mut sources,
            quota_source(
                "plan",
                "https://api.commandcode.ai/alpha/billing/credits",
                "",
                "GET",
                "",
                &["credits"],
                "Command Code plan and bought credits",
            ),
        );
    }
    if has("api-inference.modelscope.cn") || provider == "modelscope" {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://modelscope.cn/openapi/v1/magicubes/balance",
                "",
                "GET",
                "",
                &["data.available_balance"],
                "ModelScope 魔粒",
            ),
        );
    }
    if has("ollama.com") || provider == "ollama-cloud" {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://ollama.com/api/balance",
                "",
                "GET",
                "",
                &["balance", "credits"],
                "Ollama Cloud plan allowance and bought credits",
            ),
        );
    }
    if has("aihubmix.com") || provider == "aihubmix" {
        add_source(
            &mut sources,
            quota_source(
                "balance",
                "https://aihubmix.com/dashboard/billing/remain",
                "",
                "GET",
                "",
                &["total_usage"],
                "key-scoped balance",
            ),
        );
    }
    if has("api.mistral.ai") || provider == "mistral" {
        add_source(
            &mut sources,
            quota_source(
                "plan",
                "https://api.mistral.ai/v1/billing/budget",
                "",
                "GET",
                "",
                &["vibe_budget", "api_budget"],
                "Mistral Vibe/API monthly budget",
            ),
        );
    }
    if has("dashscope.aliyuncs.com") || has("dashscope-intl.aliyuncs.com") {
        let host = if has("dashscope-intl.aliyuncs.com") {
            "dashscope-intl.aliyuncs.com"
        } else {
            "dashscope.aliyuncs.com"
        };
        add_source(
            &mut sources,
            quota_source(
                "quota",
                &format!("https://{host}/api/v1/quotas"),
                "",
                "GET",
                "",
                &["output.quotas"],
                "",
            ),
        );
    }
    if provider == "opencode-go" || joined.contains("/zen/go") {
        add_source(
            &mut sources,
            quota_source(
                "plan",
                "https://opencode.ai/zen/go/v1/usage",
                "",
                "GET",
                "",
                &["usage"],
                "OpenCode Go rolling, weekly and monthly windows",
            ),
        );
    }
    let relay_preset = view.plan == "relay"
        || view
            .routes
            .iter()
            .any(|route| route.route_origin == RouteOrigin::Relay);
    if sources.is_empty()
        && relay_preset
        && let Some(origin) = endpoint_urls
            .iter()
            .filter_map(|url| {
                let origin = url_origin(url);
                (!origin.is_empty()).then_some(origin)
            })
            .next()
    {
        add_source(
            &mut sources,
            quota_source(
                "usage",
                &(origin.clone() + "/v1/usage"),
                "",
                "GET",
                "",
                &["remaining"],
                "relay usage probe",
            ),
        );
        add_source(
            &mut sources,
            quota_source(
                "usage",
                &(origin + "/api/usage/token"),
                "",
                "GET",
                "",
                &["data.total_available"],
                "new-api key usage probe",
            ),
        );
    }
    sources
}

type ExpansionKey = (String, String, String, String, String);

fn expand_quota_routes(provider: &str, views: Vec<SpecView>) -> Vec<SelectedRoute> {
    let mut expanded = Vec::new();
    let mut seen: HashSet<ExpansionKey> = HashSet::new();
    for view in views {
        let sources = quota_sources_for(provider, &view);
        let variants: Vec<Option<QuotaSource>> = if sources.is_empty() {
            vec![None]
        } else {
            sources.iter().cloned().map(Some).collect()
        };
        for quota_source in variants {
            let quota_url = quota_source
                .as_ref()
                .map_or("", |source| source.url.as_str());
            // Python expands a *spec* per quota source and dedups those spec
            // variants by `(models_url, chat_url, responses_url,
            // anthropic_url, quota_url)`. Region groups that only repeat the
            // base endpoints therefore collapse into the base spec, exactly
            // like `_expand_quota_routes`. All protocols of a surviving spec
            // are kept; deduplicating per route would drop `openai_chat` /
            // `anthropic` twins that share a URL.
            let marker = (
                view.models.clone(),
                view.chat.clone(),
                view.responses.clone(),
                view.anthropic.clone(),
                quota_url.to_owned(),
            );
            if !seen.insert(marker) {
                continue;
            }
            for route in &view.routes {
                expanded.push(SelectedRoute {
                    route: route.clone(),
                    quota_source: quota_source.clone(),
                });
            }
        }
    }
    expanded
}

/// Select probe routes for one credential.
///
/// `api_key` is only used for the OpenAI `sk-admin-` candidate (Python adds a
/// separate organization-projects spec for those keys); it is never stored or
/// hashed.
#[must_use]
pub fn select_routes(provider_id: &str, api_key: &str, context: &str) -> Selection {
    select_routes_in(catalog(), provider_id, api_key, context)
}

/// [`select_routes`] against an explicit catalog (tests and fixtures).
#[must_use]
pub fn select_routes_in(
    cat: &Catalog,
    provider_id: &str,
    api_key: &str,
    context: &str,
) -> Selection {
    let views = candidate_views(cat, provider_id, api_key);
    if views.is_empty() {
        return Selection {
            provider_id: provider_id.to_owned(),
            status: SelectionStatus::UnknownProvider,
            routes: Vec::new(),
        };
    }
    let hosts = context_hosts(context);
    let text = context.to_ascii_lowercase();
    let selected = if hosts.is_empty() {
        views
    } else {
        let scored: Vec<(i32, SpecView)> = views
            .into_iter()
            .map(|view| (route_score(&view, &hosts, &text), view))
            .collect();
        let best = scored.iter().map(|(score, _)| *score).max().unwrap_or(0);
        if best > 0 {
            let selected: Vec<SpecView> = scored
                .into_iter()
                .filter_map(|(score, view)| (score == best).then_some(view))
                .collect();
            return finish(provider_id, selected);
        }
        scored.into_iter().map(|(_, view)| view).collect()
    };
    let selected =
        if let Some(region) = Some(context_region(context)).filter(|value| !value.is_empty()) {
            let matching: Vec<SpecView> = selected
                .iter()
                .filter(|view| spec_region(view) == region)
                .cloned()
                .collect();
            if matching.is_empty() {
                selected
            } else {
                matching
            }
        } else {
            selected
        };
    finish(provider_id, selected)
}

fn finish(provider_id: &str, views: Vec<SpecView>) -> Selection {
    let routes = expand_quota_routes(provider_id, views);
    let status = if routes.is_empty() {
        SelectionStatus::UnknownProvider
    } else if routes.iter().any(|route| route.route.is_probeable()) {
        SelectionStatus::Ok
    } else if routes
        .iter()
        .any(|route| route.route.protocol == Protocol::MultiField)
    {
        SelectionStatus::IncompleteCredential
    } else {
        SelectionStatus::Unsupported
    };
    Selection {
        provider_id: provider_id.to_owned(),
        status,
        routes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{provider_routes, routes_for_family};

    fn selected_regions(selection: &Selection) -> BTreeSet<String> {
        selection
            .routes
            .iter()
            .map(|route| route.route.region.clone())
            .collect()
    }

    #[test]
    fn bedrock_mantle_keeps_all_51_routes_and_host_context_narrows_to_three() {
        let all = select_routes("bedrock-mantle", "", "");
        assert_eq!(all.status, SelectionStatus::Ok);
        assert_eq!(all.routes.len(), 51);
        assert_eq!(all.probeable_count(), 51);

        let host = select_routes(
            "bedrock-mantle",
            "",
            "https://bedrock-mantle.ap-southeast-1.api.aws/v1/models",
        );
        assert_eq!(host.routes.len(), 3);
        assert_eq!(
            selected_regions(&host),
            BTreeSet::from(["ap-southeast-1".to_owned()])
        );

        // A bare region token is not a host and not a recognised region marker.
        let region_token = select_routes("bedrock-mantle", "", "ap-southeast-1");
        assert_eq!(region_token.routes.len(), 51);
    }

    #[test]
    fn zhipu_host_prefers_the_pay_as_you_go_group_and_has_no_family_fallback() {
        let selection = select_routes(
            "zhipu",
            "",
            "https://open.bigmodel.cn/api/paas/v4/chat/completions",
        );
        assert_eq!(selection.status, SelectionStatus::Ok);
        assert_eq!(
            selected_regions(&selection),
            BTreeSet::from(["api".to_owned()])
        );
        assert!(
            selection
                .routes
                .iter()
                .all(|route| route.route.provider_id == "zhipu")
        );
        // Even though the `zhipu` family contains `zai`, selection never adds it.
        assert!(
            routes_for_family("zhipu")
                .iter()
                .any(|route| route.provider_id == "zai")
        );
        let intro = select_routes("zhipu", "", "");
        assert!(
            intro
                .routes
                .iter()
                .all(|route| route.route.provider_id == "zhipu")
        );
    }

    #[test]
    fn moonshot_host_selection_matches_python_route_counts() {
        let intl = select_routes("moonshot", "", "https://api.moonshot.ai/v1/models");
        assert_eq!(intl.routes.len(), 2);
        assert!(
            intl.routes
                .iter()
                .all(|route| route.route.base_url.contains("moonshot.ai"))
        );

        let cn = select_routes("moonshot", "", "https://api.moonshot.cn/v1/models");
        // Base spec expands over its CNY and USD quota sources.
        assert_eq!(cn.routes.len(), 4);
        assert!(
            cn.routes
                .iter()
                .all(|route| !route.route.base_url.contains("kimi"))
        );

        let everything = select_routes("moonshot", "", "");
        assert_eq!(everything.routes.len(), 14);
    }

    #[test]
    fn region_marker_filter_selects_the_right_continental_group() {
        let intl = select_routes("siliconflow", "", "dashscope-intl.aliyuncs.com");
        assert!(!intl.routes.is_empty());
        assert!(intl.routes.iter().all(|route| route.route.region == "intl"));
        let cn = select_routes("siliconflow", "", "open.bigmodel.cn");
        assert!(!cn.routes.is_empty());
        assert!(
            cn.routes
                .iter()
                .all(|route| route.route.region == "cn" || route.route.region.is_empty())
        );
    }

    #[test]
    fn runtime_aliases_are_selected_from_context() {
        let intl = select_routes(
            "dashscope",
            "",
            "https://dashscope-intl.aliyuncs.com/api/v1/models",
        );
        assert_eq!(intl.routes.len(), 1);
        assert!(intl.routes[0].route.base_url.contains("dashscope-intl"));

        let minmax = select_routes("minimax", "", "https://api.minimax.io/v1/models");
        assert_eq!(minmax.routes.len(), 2);
        assert!(
            minmax
                .routes
                .iter()
                .all(|route| route.route.base_url.contains("minimax.io"))
        );
    }

    #[test]
    fn openai_admin_key_adds_the_projects_candidate() {
        let admin = select_routes("openai", "sk-admin-abc", "");
        assert_eq!(admin.routes.len(), 3);
        assert!(admin.routes.iter().any(|route| {
            route.route.protocol == Protocol::MultiField
                && route
                    .route
                    .models_endpoint
                    .contains("organization/projects")
        }));
        let normal = select_routes("openai", "sk-normal", "");
        assert_eq!(normal.routes.len(), 2);
    }

    #[test]
    fn multi_field_and_local_providers_have_explicit_statuses() {
        let hugging = select_routes("huggingface", "", "");
        assert_eq!(hugging.status, SelectionStatus::IncompleteCredential);
        assert_eq!(hugging.routes.len(), 1);
        assert_eq!(hugging.probeable_count(), 0);

        let google = select_routes("google_ai", "", "");
        assert_eq!(google.status, SelectionStatus::IncompleteCredential);
        assert_eq!(google.routes[0].route.protocol, Protocol::MultiField);

        let ollama = select_routes("ollama", "", "");
        assert_eq!(ollama.status, SelectionStatus::Unsupported);
        assert_eq!(ollama.routes.len(), 3);
        assert!(ollama.routes.iter().all(|route| !route.route.supported));

        let unknown = select_routes("not-a-provider", "", "");
        assert_eq!(unknown.status, SelectionStatus::UnknownProvider);
        assert!(unknown.routes.is_empty());
    }

    #[test]
    fn quota_expansion_attaches_baseline_sources_without_a_fixed_budget() {
        let deepseek = select_routes("deepseek", "", "");
        assert!(
            deepseek
                .routes
                .iter()
                .all(|route| route.quota_url() == "https://api.deepseek.com/user/balance")
        );
        assert!(deepseek.routes.len() <= provider_routes("deepseek").len());
        assert!(select_routes("bedrock-mantle", "", "").routes.len() > 32);

        let siliconflow = select_routes("siliconflow", "", "");
        assert!(siliconflow.routes.iter().all(|route| {
            let expected = if route.route.base_url.contains("siliconflow.com") {
                "https://api.siliconflow.com/v1/user/info"
            } else {
                "https://api.siliconflow.cn/v1/user/info"
            };
            route.quota_url() == expected
        }));
    }
}
