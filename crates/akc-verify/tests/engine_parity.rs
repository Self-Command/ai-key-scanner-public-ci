//! End-to-end parity tests for the verification primitives ported from
//! Python `validation.py`, `verification/quota.py`, `model_discovery.py` and
//! `probes.py`.

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use akc_verify::catalog::{Protocol, RouteOrigin, RouteSpec};
use akc_verify::model_discovery::{
    DiscoveryOptions, ModelAuthMode, ModelProbeOptions, both_auth_refused, discover_models,
    model_auth_modes, model_list_url_candidates, probe_models,
};
use akc_verify::probes::{
    BusinessStatus, Headers, HttpRequest, HttpResponse, ProbeVerdict, Transport, TransportError,
    assess_model_response, business_error, business_status, classify_probe_response,
};
use akc_verify::quota::{
    QuotaProbeStatus, assess_quota_response, attach_quota_failure, probe_quota, quota_headers,
    quota_request,
};
use akc_verify::select::{QuotaSource, select_routes};
use akc_verify::state::{AuthStatus, CapabilityStatus, PublicStatus, QuotaStatus};
use chrono::Utc;
use serde_json::{Value, json};

fn route(provider: &str, models_endpoint: &str, base_url: &str) -> RouteSpec {
    RouteSpec {
        provider_id: provider.to_owned(),
        family: provider.to_owned(),
        preset_id: provider.to_owned(),
        region: String::new(),
        plan: String::new(),
        protocol: Protocol::OpenAiChat,
        base_url: base_url.to_owned(),
        auth_endpoint: models_endpoint.to_owned(),
        models_endpoint: models_endpoint.to_owned(),
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    }
}

fn response(status: u16, body: impl Into<Vec<u8>>) -> HttpResponse {
    HttpResponse {
        status,
        headers: Headers::new(),
        body: body.into(),
    }
}

fn json_response(status: u16, payload: &Value) -> HttpResponse {
    response(status, serde_json::to_vec(payload).expect("json response"))
}

#[derive(Default)]
struct QueueTransport {
    responses: Mutex<Vec<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl QueueTransport {
    fn new(responses: Vec<HttpResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into_iter().map(Ok).collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<HttpRequest> {
        self.requests.lock().expect("requests").clone()
    }
}

impl Transport for QueueTransport {
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests
            .lock()
            .expect("capture request")
            .push(request.clone());
        let mut responses = self.responses.lock().expect("pop response");
        if responses.is_empty() {
            return Err(TransportError::Network("no response".to_owned()));
        }
        responses.remove(0)
    }
}

fn deepseek_route_and_source() -> (RouteSpec, QuotaSource) {
    let selection = select_routes("deepseek", "", "");
    let selected = selection
        .routes
        .iter()
        .find(|route| route.quota_source.is_some())
        .expect("deepseek has a quota route");
    (
        selected.route.clone(),
        selected.quota_source.clone().expect("quota source"),
    )
}

#[test]
fn deepseek_quota_has_valid_zero_and_exhausted_states() {
    let (route, source) = deepseek_route_and_source();
    assert_eq!(source.url, "https://api.deepseek.com/user/balance");
    assert_eq!(source.kind, "balance");
    assert_eq!(source.method, "GET");
    assert!(source.body.is_empty());
    assert_eq!(source.fields, vec!["balance_infos"]);

    let transport = QueueTransport::new(vec![json_response(
        200,
        &json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "4.15"},
                {"currency": "USD", "total_balance": "9.90"}
            ]
        }),
    )]);
    let result = probe_quota(
        &transport,
        &route,
        &source,
        "deepseek",
        "sk-test",
        &Headers::new(),
        Duration::from_secs(5),
    );
    assert_eq!(result.status, QuotaProbeStatus::Valid);
    assert_eq!(result.quota_status, QuotaStatus::Has);
    assert_eq!(result.auth_status, AuthStatus::Valid);
    assert_eq!(result.capability_status, CapabilityStatus::Ok);
    assert_eq!(
        result.evidence.as_ref().and_then(|item| item.remaining),
        Some(14.05)
    );
    assert_eq!(result.public_status(), PublicStatus::Valid);
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "https://api.deepseek.com/user/balance");
    assert_eq!(requests[0].method, akc_verify::probes::HttpMethod::Get);
    assert_eq!(
        requests[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-test")
    );

    for (payload, expected) in [
        (
            json!({"balance_infos": [{"currency": "CNY", "total_balance": "0"}]}),
            QuotaStatus::Zero,
        ),
        (
            json!({
                "is_available": false,
                "balance_infos": [{"currency": "CNY", "total_balance": "4.15"}]
            }),
            QuotaStatus::Exhausted,
        ),
    ] {
        let result = assess_quota_response("deepseek", &source, 200, &payload, "");
        assert_eq!(result.status, QuotaProbeStatus::Valid);
        assert_eq!(result.quota_status, expected);
        assert_eq!(result.public_status(), PublicStatus::ValidNoQuota);
    }
}

#[test]
fn deepseek_quota_401_and_business_errors_never_become_invalid() {
    let (route, source) = deepseek_route_and_source();
    let transport = QueueTransport::new(vec![json_response(
        401,
        &json!({"error": {"message": "Authentication Fails"}}),
    )]);
    let result = probe_quota(
        &transport,
        &route,
        &source,
        "deepseek",
        "sk-test",
        &Headers::new(),
        Duration::from_secs(5),
    );
    assert_eq!(result.status, QuotaProbeStatus::Unknown);
    assert_eq!(result.quota_status, QuotaStatus::QueryFailed);
    assert_eq!(result.auth_status, AuthStatus::Unchecked);
    assert_eq!(result.http_status, 401);
    assert!(result.error.contains("Authentication Fails"));

    for payload in [
        json!({"code": 1000, "msg": "身份验证失败", "success": false}),
        json!({"status": "error", "message": "invalid api key"}),
        json!({"base_resp": {"status_code": 1000, "status_msg": "unauthorized"}}),
    ] {
        let result = assess_quota_response("deepseek", &source, 200, &payload, "");
        assert_eq!(result.status, QuotaProbeStatus::Unknown);
        assert_eq!(result.quota_status, QuotaStatus::QueryFailed);
        assert_eq!(result.auth_status, AuthStatus::Unchecked);
        assert!(!result.error.is_empty());
    }

    let exhausted = assess_quota_response(
        "deepseek",
        &source,
        200,
        &json!({"error": {"message": "insufficient quota"}}),
        "",
    );
    assert_eq!(exhausted.status, QuotaProbeStatus::ValidNoQuota);
    assert_eq!(exhausted.quota_status, QuotaStatus::Exhausted);
    assert_eq!(exhausted.auth_status, AuthStatus::Valid);
    assert_eq!(exhausted.public_status(), PublicStatus::ValidNoQuota);

    let schema = assess_quota_response("deepseek", &source, 200, &json!({"unexpected": true}), "");
    assert_eq!(schema.status, QuotaProbeStatus::Unknown);
    assert_eq!(schema.quota_status, QuotaStatus::QueryFailed);
    assert!(schema.error.contains("missing_balance_infos"));
}

#[test]
fn failed_deepseek_quota_stays_query_failed_after_a_model_success() {
    let (_quota_route, source) = deepseek_route_and_source();
    let quota = assess_quota_response(
        "deepseek",
        &source,
        401,
        &json!({"error": {"message": "Authentication Fails"}}),
        "",
    );
    assert_eq!(quota.quota_status, QuotaStatus::QueryFailed);

    let model_route = route(
        "deepseek",
        "https://api.deepseek.com/models",
        "https://api.deepseek.com/chat/completions",
    );
    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "deepseek-chat"}]})),
        json_response(200, &json!({"choices": [{"message": {"content": "ok"}}]})),
    ]);
    let mut result = probe_models(
        &transport,
        &model_route,
        "sk-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Valid);
    attach_quota_failure(&mut result, Some(&quota));
    assert_eq!(result.verdict, ProbeVerdict::Valid);
    assert_eq!(result.auth_status, AuthStatus::Valid);
    assert_eq!(result.quota_status, QuotaStatus::QueryFailed);
    assert!(result.error.contains("quota error:"));
}

#[test]
fn quota_auth_override_method_body_and_extra_headers_match_python() {
    let (route, mut source) = deepseek_route_and_source();
    let bearer = quota_headers(&route, &source, "dummy-key", &Headers::new());
    assert_eq!(
        bearer.get("Authorization").map(String::as_str),
        Some("Bearer dummy-key")
    );

    source.auth = "raw".to_owned();
    let raw = quota_headers(&route, &source, "dummy-key", &Headers::new());
    assert_eq!(
        raw.get("Authorization").map(String::as_str),
        Some("dummy-key")
    );

    source.auth = "x-api-key".to_owned();
    let mut extra = Headers::new();
    extra.insert("X-Test".to_owned(), "1".to_owned());
    let x_key = quota_headers(&route, &source, "dummy-key", &extra);
    assert_eq!(
        x_key.get("x-api-key").map(String::as_str),
        Some("dummy-key")
    );
    assert!(!x_key.contains_key("Authorization"));
    assert_eq!(x_key.get("X-Test").map(String::as_str), Some("1"));

    source.method = "POST".to_owned();
    source.body = r#"{"probe":true}"#.to_owned();
    let request = quota_request(
        &route,
        &source,
        "dummy-key",
        &Headers::new(),
        Duration::from_secs(5),
    )
    .expect("quota request");
    assert_eq!(request.method, akc_verify::probes::HttpMethod::Post);
    assert_eq!(
        request.body.as_deref(),
        Some(br#"{"probe":true}"#.as_slice())
    );
}

fn source_urls(provider: &str) -> BTreeSet<String> {
    select_routes(provider, "", "")
        .routes
        .iter()
        .filter_map(|route| route.quota_source.as_ref())
        .map(|source| source.url.clone())
        .collect()
}

#[test]
fn every_python_quota_provider_still_constructs_a_source() {
    const PROVIDERS: [&str; 36] = [
        "302ai",
        "aigocode",
        "aihubmix",
        "cherryin",
        "clinepass",
        "cloudflare-jev",
        "commandcode",
        "dashscope",
        "deepseek",
        "fireworks",
        "fireworks-nexus",
        "gmicloud",
        "kilo",
        "kimi-code",
        "kimi-code-cn",
        "mistral",
        "modelscope",
        "moonshot",
        "moonshot-cn",
        "nvidia",
        "ollama-cloud",
        "opencode-go",
        "opencode-zen",
        "openrouter",
        "pipellm",
        "qwen",
        "qwen-cn",
        "siliconflow",
        "stepfun",
        "stepfun-cn",
        "together",
        "vercel",
        "vercel-jev",
        "yylx",
        "zai",
        "zhipu",
    ];
    for provider in PROVIDERS {
        assert!(
            !source_urls(provider).is_empty(),
            "{provider} lost its Python quota source"
        );
    }

    let moonshot = source_urls("moonshot");
    assert_eq!(
        moonshot,
        BTreeSet::from([
            "https://api.kimi.ai/coding/v1/usages".to_owned(),
            "https://api.kimi.com/coding/v1/usages".to_owned(),
            "https://api.moonshot.ai/v1/users/me/balance".to_owned(),
            "https://api.moonshot.cn/v1/users/me/balance".to_owned(),
        ])
    );
    assert_eq!(
        source_urls("siliconflow"),
        BTreeSet::from([
            "https://api.siliconflow.cn/v1/user/info".to_owned(),
            "https://api.siliconflow.com/v1/user/info".to_owned(),
        ])
    );
    let zhipu_sources: Vec<QuotaSource> = select_routes("zhipu", "", "")
        .routes
        .iter()
        .filter_map(|route| route.quota_source.clone())
        .collect();
    assert!(zhipu_sources.iter().any(|source| {
        source.url == "https://open.bigmodel.cn/api/biz/account/query-customer-account-report"
            && source.auth == "bearer"
            && source.fields == ["data.totalBalance".to_owned(), "data.balance".to_owned()]
    }));
    assert!(source_urls("minimax").is_empty());
    assert_eq!(
        source_urls("302ai"),
        BTreeSet::from([
            "https://api.302.ai/api/usage/token".to_owned(),
            "https://api.302.ai/v1/usage".to_owned(),
        ])
    );
    assert_eq!(
        source_urls("dashscope"),
        BTreeSet::from([
            "https://dashscope-intl.aliyuncs.com/api/v1/quotas".to_owned(),
            "https://dashscope.aliyuncs.com/api/v1/quotas".to_owned(),
        ])
    );
    assert_eq!(
        source_urls("yylx"),
        BTreeSet::from([
            "https://app.yylx.io/api/usage/token".to_owned(),
            "https://app.yylx.io/v1/usage".to_owned(),
            "https://cn.yylx.io/api/usage/token".to_owned(),
            "https://cn.yylx.io/v1/usage".to_owned(),
            "https://global.yylx.io/api/usage/token".to_owned(),
            "https://global.yylx.io/v1/usage".to_owned(),
        ])
    );
}

#[test]
fn model_url_candidates_and_auth_modes_match_python() {
    assert_eq!(
        model_list_url_candidates("https://relay.example.com", "openai"),
        vec![
            "https://relay.example.com".to_owned(),
            "https://relay.example.com/models".to_owned(),
            "https://relay.example.com/v1/models".to_owned(),
        ]
    );
    assert_eq!(
        model_list_url_candidates("https://api.example.com/v1/models", "openai"),
        vec!["https://api.example.com/v1/models".to_owned()]
    );
    assert_eq!(
        model_list_url_candidates("https://relay.example.com/openai", "openai"),
        vec![
            "https://relay.example.com/openai".to_owned(),
            "https://relay.example.com/openai/models".to_owned(),
            "https://relay.example.com/openai/v1/models".to_owned(),
            "https://relay.example.com/api/v1/models".to_owned(),
        ]
    );

    assert_eq!(
        model_auth_modes(&route(
            "zai",
            "https://api.z.ai/api/v1/models",
            "https://api.z.ai/api/v1/chat/completions"
        )),
        vec![
            ModelAuthMode::Provider,
            ModelAuthMode::Both,
            ModelAuthMode::XApiKey
        ]
    );
    assert_eq!(
        model_auth_modes(&route(
            "anthropic",
            "https://api.anthropic.com/v1/models",
            "https://api.anthropic.com/v1/messages"
        )),
        vec![
            ModelAuthMode::Provider,
            ModelAuthMode::Both,
            ModelAuthMode::Bearer
        ]
    );
    assert_eq!(
        model_auth_modes(&route(
            "google_ai",
            "https://generativelanguage.googleapis.com/v1beta/models",
            ""
        )),
        vec![ModelAuthMode::Provider]
    );
    assert!(both_auth_refused(
        401,
        "x-api-key and Authorization cannot both be sent together"
    ));
    assert!(!both_auth_refused(401, "invalid api key"));
}

#[test]
fn model_discovery_paginates_applies_extra_headers_and_keeps_limit() {
    let transport = QueueTransport::new(vec![
        json_response(
            200,
            &json!({
                "data": [{"id": "model-a"}],
                "has_more": true,
                "last_id": "cursor-1"
            }),
        ),
        json_response(200, &json!({"data": [{"id": "model-b"}]})),
    ]);
    let route = route(
        "openai",
        "https://api.example.test/v1/models",
        "https://api.example.test/v1/chat/completions",
    );
    let mut options = DiscoveryOptions::default();
    options
        .extra_headers
        .insert("X-Test".to_owned(), "1".to_owned());
    let catalog = discover_models(&transport, &route, "sk-test", Utc::now(), &options);
    assert_eq!(catalog.models, vec!["model-a", "model-b"]);
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].headers.get("X-Test").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        requests[0].headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-test")
    );
    assert!(requests[1].url.contains("after_id=cursor-1"));
    assert!(requests[1].url.contains("limit=1000"));
    assert!(requests[1].timeout <= requests[0].timeout);
}

struct SlowTransport {
    slept: Mutex<Duration>,
}

impl Transport for SlowTransport {
    fn execute(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let delay = Duration::from_millis(120);
        std::thread::sleep(delay);
        *self.slept.lock().expect("slept") = delay;
        Ok(json_response(
            200,
            &json!({"data": [], "has_more": true, "last_id": "next"}),
        ))
    }
}

#[test]
fn model_discovery_has_an_overall_deadline() {
    let transport = SlowTransport {
        slept: Mutex::new(Duration::ZERO),
    };
    let route = route(
        "openai",
        "https://api.example.test/v1/models",
        "https://api.example.test/v1/chat/completions",
    );
    let options = DiscoveryOptions {
        timeout: Duration::from_millis(100),
        ..DiscoveryOptions::default()
    };
    let started = Instant::now();
    let catalog = discover_models(&transport, &route, "sk-test", Utc::now(), &options);
    assert!(started.elapsed() >= Duration::from_millis(120));
    assert_eq!(catalog.http_status, 0);
    assert!(catalog.error.contains("deadline"));
    assert!(catalog.models.is_empty());
}

#[test]
fn minimal_request_is_required_before_a_model_list_proves_auth() {
    let route = route(
        "openai",
        "https://api.example.test/v1/models",
        "https://api.example.test/v1/chat/completions",
    );
    let transport = QueueTransport::new(vec![json_response(
        200,
        &json!({"data": [{"id": "chat-model"}]}),
    )]);
    let result = probe_models(
        &transport,
        &route,
        "sk-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions {
            allow_minimal_request: false,
            ..ModelProbeOptions::default()
        },
    );
    assert_eq!(result.verdict, ProbeVerdict::Unknown);
    assert_eq!(result.auth_status, AuthStatus::Unchecked);
    assert!(
        result
            .error
            .contains("model-list success alone is not accepted")
    );
    assert_eq!(transport.requests().len(), 1);

    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "chat-model"}]})),
        json_response(200, &json!({"choices": [{"message": {"content": "ok"}}]})),
    ]);
    let result = probe_models(
        &transport,
        &route,
        "sk-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Valid);
    assert_eq!(result.auth_status, AuthStatus::Valid);
    assert_eq!(result.selected_model, "chat-model");
    assert_eq!(transport.requests().len(), 2);
}

#[test]
fn model_access_denied_and_balance_429_are_valid_no_quota() {
    let route = route(
        "zai",
        "https://api.z.ai/api/v1/models",
        "https://api.z.ai/api/v1/chat/completions",
    );
    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "glm-4.5-flash"}]})),
        json_response(403, &json!({"error": "model_access_denied"})),
    ]);
    let result = probe_models(
        &transport,
        &route,
        "zai-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::ValidNoQuota);
    assert_eq!(result.auth_status, AuthStatus::Valid);
    assert_eq!(result.capability_status, CapabilityStatus::Restricted);
    assert_eq!(result.quota_status, QuotaStatus::Zero);
    assert_eq!(result.failed_models, vec!["glm-4.5-flash"]);

    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "chat-model"}]})),
        json_response(
            429,
            &json!({"error": {"message": "Insufficient balance or no resource package"}}),
        ),
    ]);
    let result = probe_models(
        &transport,
        &route,
        "zai-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::ValidNoQuota);
    assert_eq!(result.quota_status, QuotaStatus::Exhausted);
}

#[test]
fn minimal_request_401_convicts_but_network_and_500_do_not() {
    let route = route(
        "deepseek",
        "https://api.deepseek.com/models",
        "https://api.deepseek.com/chat/completions",
    );
    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "deepseek-chat"}]})),
        json_response(401, &json!({"error": {"message": "Authentication Fails"}})),
    ]);
    let result = probe_models(
        &transport,
        &route,
        "sk-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Invalid);
    assert_eq!(result.auth_status, AuthStatus::Invalid);
    assert_eq!(result.http_status, 401);

    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "deepseek-chat"}]})),
        json_response(401, &json!({})),
    ]);
    let result = probe_models(
        &transport,
        &route,
        "sk-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Invalid);
    assert_eq!(result.http_status, 401);

    let transport = QueueTransport::new(vec![
        json_response(200, &json!({"data": [{"id": "deepseek-chat"}]})),
        json_response(500, &json!({"error": "upstream unavailable"})),
    ]);
    let result = probe_models(
        &transport,
        &route,
        "sk-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Unknown);
    assert_ne!(result.auth_status, AuthStatus::Invalid);
}

#[test]
fn account_only_provider_is_the_200_listing_exception() {
    let route = route("huggingface", "https://huggingface.co/api/whoami-v2", "");
    let transport = QueueTransport::new(vec![json_response(
        200,
        &json!({"data": [{"id": "account"}]}),
    )]);
    let result = probe_models(
        &transport,
        &route,
        "hf-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Valid);
    assert_eq!(result.auth_status, AuthStatus::Valid);
    assert_eq!(result.capability_status, CapabilityStatus::NotApplicable);
    assert_eq!(transport.requests().len(), 1);

    let transport = QueueTransport::new(vec![json_response(200, &json!({"data": []}))]);
    let result = probe_models(
        &transport,
        &route,
        "hf-test",
        Utc::now(),
        &DiscoveryOptions::default(),
        &ModelProbeOptions::default(),
    );
    assert_eq!(result.verdict, ProbeVerdict::Valid);
    assert_eq!(result.auth_status, AuthStatus::Valid);
}

#[test]
fn business_error_and_response_classification_match_the_python_order() {
    for payload in [
        json!({}),
        json!({"error": null}),
        json!({"error": {}}),
        json!({"error": ""}),
        json!({"error": [], "data": null}),
        json!({"data": {"ok": true}}),
        json!({"choices": [{"message": {"content": "hi"}}]}),
    ] {
        assert_eq!(business_error(&payload), "", "{payload}");
    }
    for payload in [
        json!({"error": {"message": "invalid api key"}}),
        json!({"error": "insufficient_quota"}),
        json!({"success": false, "msg": "denied"}),
        json!({"ok": false, "message": "denied"}),
        json!({"status": "error", "error": "boom"}),
        json!({"base_resp": {"status_code": 1001, "status_msg": "bad"}}),
    ] {
        assert_ne!(business_error(&payload), "", "{payload}");
    }
    assert_eq!(
        business_status("api key quota exceeded"),
        BusinessStatus::ValidNoQuota
    );
    assert_eq!(business_status("invalid api key"), BusinessStatus::Invalid);
    assert_eq!(
        business_status("too many requests"),
        BusinessStatus::RateLimited
    );

    let denied = assess_model_response(403, &json!({"error": "model_access_denied"}), "");
    assert_eq!(denied.verdict, ProbeVerdict::ValidNoQuota);
    assert_eq!(denied.quota_status, QuotaStatus::Zero);

    let exhausted = assess_model_response(
        429,
        &json!({"error": "Insufficient balance or no resource package"}),
        "",
    );
    assert_eq!(exhausted.verdict, ProbeVerdict::ValidNoQuota);
    assert_eq!(exhausted.quota_status, QuotaStatus::Exhausted);

    let payment = assess_model_response(402, &json!({}), "");
    assert_eq!(payment.verdict, ProbeVerdict::Unknown);
    assert_eq!(payment.auth_status, AuthStatus::Unchecked);
    assert_eq!(payment.quota_status, QuotaStatus::Exhausted);

    let bad_request =
        assess_model_response(400, &json!({"error": {"message": "API key not valid"}}), "");
    assert_eq!(bad_request.verdict, ProbeVerdict::Invalid);

    let envelope = classify_probe_response(
        200,
        &json!({"base_resp": {"status_code": 1004, "status_msg": "cookie missing"}}),
        "",
        "minimax",
        "model",
    );
    assert!(!envelope.response_ok);
}
