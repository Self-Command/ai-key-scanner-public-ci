//! Probe request construction (five protocols) and quota parsing.

use std::time::Duration;

use akc_verify::catalog::{Protocol, RouteOrigin, RouteSpec};
use akc_verify::probes::{
    ACCOUNT_ONLY_PROVIDERS, ANTHROPIC_VERSION, INCOMPLETE_CREDENTIAL, ProbeError, auth_headers,
    classify_models_listing_default, classify_probe_response, display_url, effective_protocol,
    probe_payload, probe_request,
};
use akc_verify::quota::{
    QuotaEvidence, extract_quota, normalize_quota_payload, resolve_quota_update,
};
use akc_verify::state::{AuthStatus, CapabilityStatus, QuotaStatus};
use serde_json::{Value, json};

fn route(provider: &str, protocol: Protocol, base_url: &str) -> RouteSpec {
    RouteSpec {
        provider_id: provider.to_owned(),
        family: provider.to_owned(),
        preset_id: provider.to_owned(),
        region: String::new(),
        plan: String::new(),
        protocol,
        base_url: base_url.to_owned(),
        auth_endpoint: String::new(),
        models_endpoint: String::new(),
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    }
}

fn body(request: &akc_verify::probes::HttpRequest) -> Value {
    serde_json::from_slice(request.body.as_ref().expect("probe has a body"))
        .expect("probe body is JSON")
}

#[test]
fn five_protocol_payloads_and_auth_headers() {
    assert_eq!(
        probe_payload(Protocol::OpenAiChat, "m").unwrap(),
        json!({"model": "m", "messages": [{"role": "user", "content": "Hi"}], "max_tokens": 1})
    );
    assert_eq!(
        probe_payload(Protocol::Responses, "m").unwrap(),
        json!({"model": "m", "input": "Hi", "max_output_tokens": 1})
    );
    assert_eq!(
        probe_payload(Protocol::Anthropic, "m").unwrap(),
        json!({"model": "m", "max_tokens": 1, "messages": [{"role": "user", "content": "Hi"}]})
    );
    assert_eq!(
        probe_payload(Protocol::Gemini, "m").unwrap(),
        json!({"contents": [{"parts": [{"text": "Hi"}]}], "generationConfig": {"maxOutputTokens": 1}})
    );
    assert_eq!(
        probe_payload(Protocol::Decision, "m").unwrap(),
        json!({"model": "m", "messages": [{"role": "user", "content": "Hi"}], "max_tokens": 1})
    );
    assert!(probe_payload(Protocol::MultiField, "m").is_none());

    let openai = auth_headers(
        &route(
            "openai",
            Protocol::OpenAiChat,
            "https://api.openai.com/v1/chat/completions",
        ),
        "sk-x",
    );
    assert_eq!(
        openai.get("Authorization").map(String::as_str),
        Some("Bearer sk-x")
    );

    let anthropic = auth_headers(
        &route(
            "anthropic",
            Protocol::Anthropic,
            "https://api.anthropic.com/v1/messages",
        ),
        "sk-ant",
    );
    assert_eq!(
        anthropic.get("x-api-key").map(String::as_str),
        Some("sk-ant")
    );
    assert_eq!(
        anthropic.get("anthropic-version").map(String::as_str),
        Some(ANTHROPIC_VERSION)
    );
    assert!(!anthropic.contains_key("Authorization"));

    let gemini = auth_headers(
        &route(
            "google_ai",
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta/models/x:generateContent",
        ),
        "g-key",
    );
    assert!(!gemini.contains_key("Authorization"));
    assert!(!gemini.contains_key("x-api-key"));
}

#[test]
fn probe_requests_use_the_endpoint_shape_not_only_the_catalog_protocol() {
    let anthropic = route(
        "anthropic",
        Protocol::OpenAiChat,
        "https://api.anthropic.com/v1/messages",
    );
    assert_eq!(effective_protocol(&anthropic), Protocol::Anthropic);
    let request = probe_request(&anthropic, "k", "claude", Duration::from_secs(6)).unwrap();
    assert_eq!(body(&request)["max_tokens"], json!(1));
    assert_eq!(request.url, "https://api.anthropic.com/v1/messages");

    let gemini = route(
        "google_ai",
        Protocol::Gemini,
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-pro:generateContent",
    );
    let request = probe_request(&gemini, "secret", "gemini-pro", Duration::from_secs(6)).unwrap();
    assert!(request.url.contains("key=secret"));
    assert!(!request.url.contains("?key=secret&"));
    assert_eq!(
        display_url(&gemini, "secret"),
        "https://generativelanguage.googleapis.com/v1beta/models/gemini-pro:generateContent?key=***"
    );

    let decision = route(
        "volcengine-decision",
        Protocol::Decision,
        "https://ark.cn-beijing.volces.com/api/v3/chat/completions",
    );
    let request = probe_request(&decision, "k", "m", Duration::from_secs(6)).unwrap();
    assert_eq!(body(&request)["model"], json!("m"));
}

#[test]
fn multi_field_is_incomplete_credential() {
    let error = probe_request(
        &route("huggingface", Protocol::MultiField, ""),
        "k",
        "m",
        Duration::from_secs(6),
    )
    .unwrap_err();
    assert_eq!(
        error,
        ProbeError::IncompleteCredential {
            provider: "huggingface".to_owned()
        }
    );
    assert_eq!(error.code(), Some(INCOMPLETE_CREDENTIAL));
}

#[test]
fn models_200_needs_account_only_for_auth_proof() {
    let payload = json!({"data": [{"id": "gpt-4"}]});
    assert_eq!(
        classify_models_listing_default("openai", false, 200, &payload, ""),
        (AuthStatus::Unchecked, CapabilityStatus::Unproven)
    );
    assert_eq!(
        classify_models_listing_default("openai", true, 200, &payload, ""),
        (AuthStatus::Unchecked, CapabilityStatus::Unproven)
    );
    assert_eq!(
        classify_models_listing_default("huggingface", false, 200, &payload, ""),
        (AuthStatus::Valid, CapabilityStatus::Ok)
    );
    for provider in ACCOUNT_ONLY_PROVIDERS {
        assert_eq!(
            classify_models_listing_default(provider, false, 200, &payload, ""),
            (AuthStatus::Valid, CapabilityStatus::Ok),
            "{provider}"
        );
    }
    assert_eq!(
        classify_models_listing_default("openai", false, 401, &Value::Null, ""),
        (AuthStatus::Invalid, CapabilityStatus::Unproven)
    );
    assert_eq!(
        classify_models_listing_default("openai", false, 429, &Value::Null, ""),
        (AuthStatus::Unchecked, CapabilityStatus::Unproven)
    );
}

#[test]
fn probe_response_error_envelopes_do_not_become_success() {
    let outcome = classify_probe_response(
        200,
        &json!({"error": {"message": "invalid api key"}}),
        "",
        "openai",
        "gpt",
    );
    assert!(!outcome.response_ok);
    assert!(outcome.error.contains("invalid api key"));
}

#[test]
fn quota_normalisation_covers_wallet_credits_plan_and_unknowns() {
    let deepseek = normalize_quota_payload(
        &json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "12.5"},
                {"currency": "USD", "total_balance": "2.5"}
            ]
        }),
        "deepseek",
        "",
    );
    assert_eq!(deepseek.status, QuotaStatus::Has);
    assert_eq!(deepseek.remaining, Some(15.0));
    assert_eq!(deepseek.kind, "wallet");
    assert!(deepseek.schema_ok);

    let silicon = normalize_quota_payload(&json!({"totalBalance": 4.5}), "siliconflow", "");
    assert_eq!(silicon.remaining, Some(4.5));
    assert_eq!(silicon.unit, "BALANCE");

    let openrouter = normalize_quota_payload(
        &json!({"data": {"total_credits": 10.0, "total_usage": 12.0}}),
        "openrouter",
        "",
    );
    assert_eq!(openrouter.status, QuotaStatus::Zero);
    assert_eq!(openrouter.remaining, Some(-2.0));
    assert_eq!(openrouter.currency, "USD");

    let moonshot =
        normalize_quota_payload(&json!({"data": {"available_balance": "3"}}), "moonshot", "");
    assert_eq!(moonshot.remaining, Some(3.0));
    assert_eq!(moonshot.currency, "CNY");

    let zhipu = normalize_quota_payload(
        &json!({"data": {"limits": [{"percentage": 25}]}}),
        "zhipu",
        "",
    );
    assert_eq!(zhipu.status, QuotaStatus::Has);
    assert_eq!(zhipu.remaining, Some(75.0));
    assert_eq!(zhipu.unit, "PERCENT");

    let minimax =
        normalize_quota_payload(&json!({"model_remains": [{"remains": 1}]}), "minimax", "");
    assert_eq!(minimax.status, QuotaStatus::Has);
    assert_eq!(minimax.reason, "plan_remains_present");

    let unknown = normalize_quota_payload(&json!({"foo": 1}), "unknown", "");
    assert_eq!(unknown.status, QuotaStatus::NotApplicable);
    let unsupported = normalize_quota_payload(&json!({}), "unknown", "wallet");
    assert_eq!(unsupported.status, QuotaStatus::QueryFailed);
    assert_eq!(unsupported.reason, "unsupported_schema");
    assert_eq!(
        normalize_quota_payload(&json!([]), "deepseek", "").reason,
        "non_object_payload"
    );
}

#[test]
fn dotted_extraction_and_quota_update_resolution() {
    let payload = json!({"data": {"limit": 100, "used": 40}});
    let fields = vec!["data.limit".to_owned(), "data.used".to_owned()];
    assert_eq!(
        extract_quota(&payload, &fields),
        (Some(100.0), Some(40.0), Some(60.0))
    );

    let existing = QuotaEvidence {
        status: QuotaStatus::Has,
        kind: "wallet".to_owned(),
        limit: None,
        used: None,
        remaining: Some(9.0),
        currency: String::new(),
        unit: String::new(),
        reset_at: String::new(),
        schema_ok: true,
        reason: String::new(),
    };
    let preserved = resolve_quota_update(Some(&existing), None);
    assert!(preserved.preserved);
    assert_eq!(preserved.status, QuotaStatus::Has);
    assert_eq!(preserved.remaining, Some(9.0));

    let failure = QuotaEvidence::query_failed("boom");
    let failed = resolve_quota_update(Some(&existing), Some(&failure));
    assert_eq!(failed.status, QuotaStatus::QueryFailed);
    assert!(failed.failed());
    assert!(!failed.preserved);
}
