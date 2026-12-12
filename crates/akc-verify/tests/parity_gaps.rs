//! Regression tests for behaviours present in Python `validation.py` but not
//! yet reproduced by the Rust verification primitives.

use std::sync::Mutex;

use akc_verify::catalog::{Protocol, RouteOrigin, RouteSpec};
use akc_verify::model_discovery::{DiscoveryOptions, discover_models};
use akc_verify::probes::{Headers, HttpRequest, HttpResponse, Transport, TransportError};
use akc_verify::quota::normalize_quota_payload;
use akc_verify::select::select_routes;
use akc_verify::state::QuotaStatus;
use serde_json::json;

fn route(provider: &str, models_endpoint: &str) -> RouteSpec {
    RouteSpec {
        provider_id: provider.to_owned(),
        family: provider.to_owned(),
        preset_id: provider.to_owned(),
        region: String::new(),
        plan: String::new(),
        protocol: Protocol::OpenAiChat,
        base_url: "https://example.test/v1/chat/completions".to_owned(),
        auth_endpoint: models_endpoint.to_owned(),
        models_endpoint: models_endpoint.to_owned(),
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    }
}

#[derive(Default)]
struct QueueTransport {
    responses: Mutex<Vec<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl QueueTransport {
    fn new(responses: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            responses: Mutex::new(responses),
            requests: Mutex::new(Vec::new()),
        }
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

fn response(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: Headers::new(),
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn model_discovery_falls_back_from_base_url_to_v1_models() {
    let transport = QueueTransport::new(vec![
        Ok(response(404, "not found")),
        Ok(response(404, "not found")),
        Ok(response(200, r#"{"data":[{"id":"fallback-model"}]}"#)),
    ]);
    let route = route("openai", "https://relay.example.com");
    let catalog = discover_models(
        &transport,
        &route,
        "sk-test",
        chrono::Utc::now(),
        &DiscoveryOptions::default(),
    );

    assert_eq!(catalog.models, vec!["fallback-model"]);
    assert_eq!(catalog.models_source, "https://relay.example.com/v1/models");
}

#[test]
fn model_discovery_falls_back_to_x_api_key_after_both_auth_is_refused() {
    let transport = QueueTransport::new(vec![
        Ok(response(401, r#"{"error":"bearer rejected"}"#)),
        Ok(response(
            401,
            r#"{"error":"x-api-key and Authorization cannot both be sent together"}"#,
        )),
        Ok(response(200, r#"{"models":[{"id":"vendor-model"}]}"#)),
    ]);
    let route = route("zai", "https://api.z.ai/api/v1/models");
    let catalog = discover_models(
        &transport,
        &route,
        "zai-test",
        chrono::Utc::now(),
        &DiscoveryOptions::default(),
    );

    assert_eq!(catalog.models, vec!["vendor-model"]);
    let requests = transport.requests.lock().expect("requests");
    assert_eq!(requests.len(), 3);
    assert!(requests[0].headers.contains_key("Authorization"));
    assert!(requests[1].headers.contains_key("Authorization"));
    assert!(requests[1].headers.contains_key("x-api-key"));
    assert_eq!(
        requests[2].headers.get("x-api-key").map(String::as_str),
        Some("zai-test")
    );
    assert!(!requests[2].headers.contains_key("Authorization"));
}

#[test]
fn siliconflow_quota_source_matches_python_baseline() {
    let selection = select_routes("siliconflow", "", "");
    let sources: Vec<_> = selection
        .routes
        .iter()
        .filter_map(|route| route.quota_source.as_ref())
        .collect();
    assert!(!sources.is_empty());
    assert!(sources.iter().any(|source| {
        source.url == "https://api.siliconflow.cn/v1/user/info"
            && source.kind == "balance"
            && source.fields
                == [
                    "data.totalBalance".to_owned(),
                    "data.chargeBalance".to_owned(),
                    "data.balance".to_owned(),
                ]
    }));
}

#[test]
fn deepseek_explicit_null_total_balance_does_not_fall_back_to_balance() {
    let evidence = normalize_quota_payload(
        &json!({
            "balance_infos": [
                {"currency": "CNY", "total_balance": null, "balance": 3}
            ]
        }),
        "deepseek",
        "",
    );
    assert_eq!(evidence.status, QuotaStatus::QueryFailed);
    assert_eq!(evidence.reason, "unparsable_balance");
}

#[test]
fn moonshot_unparsable_cash_balance_keeps_the_python_reason() {
    let evidence = normalize_quota_payload(
        &json!({"data": {"available_balance": "not-a-number"}}),
        "moonshot",
        "",
    );
    assert_eq!(evidence.status, QuotaStatus::QueryFailed);
    assert_eq!(evidence.reason, "unparsable_cash_balance");
}
