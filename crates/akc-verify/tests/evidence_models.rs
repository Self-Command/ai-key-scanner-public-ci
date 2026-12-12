//! Evidence ranking/cache identity and model discovery through the Transport
//! abstraction (mock HTTP only).

use std::collections::VecDeque;
use std::sync::Mutex;

use akc_verify::catalog::{Protocol, RouteOrigin, RouteSpec};
use akc_verify::evidence::{
    ADAPTER_VERSION, EVIDENCE_CAPABILITY_PROVEN, EVIDENCE_NONE, EVIDENCE_REJECTED,
    EVIDENCE_UNREACHED, EVIDENCE_VALID, EVIDENCE_VERSION, EvidenceFacts, MIN_REUSABLE_STRENGTH,
    evidence_cache_key, evidence_strength, evidence_strength_for_route, is_reusable_strength,
    options_fingerprint, route_key,
};
use akc_verify::model_discovery::{
    DiscoveryOptions, ModelCacheKey, ModelCatalogCache, ModelCatalogMeta, ModelSourceKind,
    discover_models, discover_models_cached, parse_model_ids, probe_concurrency,
    select_models_for_probe,
};
use akc_verify::probes::{HttpRequest, HttpResponse, Transport, TransportError};
use akc_verify::state::{AuthStatus, ProbeOutcome, RouteEvidence};
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::json;

#[test]
fn evidence_ladder_matches_the_baseline() {
    let cases = [
        (
            EvidenceFacts::new("VALID", "AUTH_VALID", "CAPABILITY_OK", "models", 200),
            EVIDENCE_CAPABILITY_PROVEN,
        ),
        (
            EvidenceFacts::new("VALID", "", "", "quota", 200),
            EVIDENCE_VALID,
        ),
        (
            EvidenceFacts::new("VALID_NO_QUOTA", "", "", "models", 200),
            EVIDENCE_VALID,
        ),
        (
            EvidenceFacts::new("INVALID", "", "", "models", 401),
            EVIDENCE_REJECTED,
        ),
        (
            EvidenceFacts::new("INVALID", "", "", "models", 0),
            EVIDENCE_UNREACHED,
        ),
        (
            EvidenceFacts::new("INVALID", "", "", "quota", 200),
            EVIDENCE_UNREACHED,
        ),
        (
            EvidenceFacts::new("INVALID", "", "", "none", 401),
            EVIDENCE_UNREACHED,
        ),
        (
            EvidenceFacts::new("UNKNOWN", "", "", "none", 0),
            EVIDENCE_NONE,
        ),
    ];
    for (facts, expected) in cases {
        assert_eq!(evidence_strength(&facts), expected, "{facts:?}");
    }
    assert_eq!(MIN_REUSABLE_STRENGTH, EVIDENCE_REJECTED);
    assert!(is_reusable_strength(EVIDENCE_REJECTED));
    assert!(!is_reusable_strength(EVIDENCE_UNREACHED));

    let mut route = RouteEvidence::new("p");
    route.checked = true;
    route.auth_status = AuthStatus::Invalid;
    route.attempts = vec![ProbeOutcome::new(401)];
    // RouteEvidence has no method field; its projection is conservative.
    assert_eq!(evidence_strength_for_route(&route), EVIDENCE_UNREACHED);
}

#[test]
fn cache_keys_are_versioned_options_sensitive_and_python_compatible() {
    let options = json!({
        "mode": "quota",
        "endpoint": "https://example.test/v1/models",
        "headers": {"X-Test": "a b"},
    });
    assert_eq!(
        options_fingerprint(Some(&options)),
        "9ad42c0ff6ce58dec28f8f786d37109a"
    );
    assert_eq!(
        options_fingerprint(None),
        "44136fa355b3678a1146ad16f7e8649e"
    );
    assert_eq!(
        options_fingerprint(Some(&json!({}))),
        options_fingerprint(None)
    );

    let key = evidence_cache_key("openai", "fp123", "rk456", Some(&options));
    assert_eq!(key.len(), 64);
    assert_eq!(
        key,
        "5b7a6b412c4e584ce04673a2d414c04637efb1b435ca7356ccadf7fdae8b4472"
    );
    // Key order in the options object cannot change the identity.
    let reordered = json!({
        "headers": {"X-Test": "a b"},
        "endpoint": "https://example.test/v1/models",
        "mode": "quota",
    });
    assert_eq!(
        evidence_cache_key("openai", "fp123", "rk456", Some(&reordered)),
        key
    );
    assert_ne!(
        evidence_cache_key("openai", "fp123", "other-route", Some(&options)),
        key
    );
    assert_eq!(ADAPTER_VERSION, "v2");
    assert_eq!(EVIDENCE_VERSION, "1");
}

#[test]
fn route_key_matches_the_panel_identity() {
    let route = RouteSpec {
        provider_id: "openai".to_owned(),
        family: "openai".to_owned(),
        preset_id: "openai".to_owned(),
        region: String::new(),
        plan: "vendor".to_owned(),
        protocol: Protocol::OpenAiChat,
        base_url: "https://api.openai.com/v1/chat/completions".to_owned(),
        auth_endpoint: String::new(),
        models_endpoint: String::new(),
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    };
    assert_eq!(
        route_key("openai", "fp123", &route),
        "72407de06fc0a0d7b05220ca04b82bffec2ed237"
    );
}

fn route(provider: &str, endpoint: &str, public: bool) -> RouteSpec {
    RouteSpec {
        provider_id: provider.to_owned(),
        family: provider.to_owned(),
        preset_id: provider.to_owned(),
        region: String::new(),
        plan: String::new(),
        protocol: Protocol::OpenAiChat,
        base_url: "https://example.test/v1/chat/completions".to_owned(),
        auth_endpoint: endpoint.to_owned(),
        models_endpoint: endpoint.to_owned(),
        models_unauthenticated: public,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    }
}

struct MockTransport {
    responses: Mutex<VecDeque<Result<HttpResponse, TransportError>>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl MockTransport {
    fn new(responses: Vec<Result<HttpResponse, TransportError>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl Transport for MockTransport {
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.requests.lock().unwrap().push(request.clone());
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Err(TransportError::Network("no response".to_owned())))
    }
}

fn response(status: u16, body: &str) -> HttpResponse {
    HttpResponse {
        status,
        headers: Default::default(),
        body: body.as_bytes().to_vec(),
    }
}

#[test]
fn model_parser_and_probe_selection_are_defensive() {
    let payload = json!([
        {"id": "models/gemini-pro"},
        {"id": "projects/p/models/projects-p"},
        {"id": "https://example.test/model"},
        {"id": "has space"},
        {"modelId": "m2"},
        {"slug": "m3"},
        {"id": "embed", "supportedGenerationMethods": ["embedContent"]},
        {"id": "chat", "supportedGenerationMethods": ["generateContent"]}
    ]);
    assert_eq!(
        parse_model_ids(&payload),
        vec!["gemini-pro", "projects-p", "m2", "m3", "chat"]
    );

    let models = vec![
        "text-embedding-3".to_owned(),
        "gpt-4o".to_owned(),
        "some-model".to_owned(),
        "gpt-4o".to_owned(),
    ];
    assert_eq!(
        select_models_for_probe(&models, 2),
        vec!["gpt-4o".to_owned(), "some-model".to_owned()]
    );
    assert_eq!(probe_concurrency(999, 3), 3);
    assert_eq!(probe_concurrency(0, 3), 1);
}

#[test]
fn public_listings_share_a_cache_entry_across_credentials() {
    let cache = ModelCatalogCache::new();
    let transport = MockTransport::new(vec![Ok(response(200, r#"{"data":[{"id":"m"}]}"#))]);
    let now = Utc::now();
    let options = DiscoveryOptions::default();
    let public = route("openai", "https://api.example.test/v1/models", true);

    let first = discover_models_cached(
        &cache,
        &transport,
        &public,
        "",
        "fingerprint-1",
        now,
        &options,
    );
    assert_eq!(first.models, vec!["m"]);
    assert_eq!(first.source_kind, ModelSourceKind::PublicModels);
    assert!(!first.auth_proven);

    let second = discover_models_cached(
        &cache,
        &transport,
        &public,
        "",
        "fingerprint-2",
        now,
        &options,
    );
    assert_eq!(second.models, vec!["m"]);
    assert_eq!(transport.request_count(), 1, "public tier is shared");
    assert_eq!(first.fetched_at_rfc3339(), second.fetched_at_rfc3339());
}

#[test]
fn authenticated_listings_are_per_credential_and_ttl_expire() {
    let cache = ModelCatalogCache::new();
    let transport = MockTransport::new(vec![
        Ok(response(200, r#"{"data":[{"id":"a"}]}"#)),
        Ok(response(200, r#"{"data":[{"id":"b"}]}"#)),
        Ok(response(200, r#"{"data":[{"id":"c"}]}"#)),
    ]);
    let now = Utc::now();
    let options = DiscoveryOptions::default();
    let private = route("openai", "https://api.example.test/v1/models", false);

    let first = discover_models_cached(&cache, &transport, &private, "k1", "fp-1", now, &options);
    assert_eq!(first.models, vec!["a"]);
    assert!(first.auth_proven);

    let other = discover_models_cached(&cache, &transport, &private, "k2", "fp-2", now, &options);
    assert_eq!(other.models, vec!["b"]);
    assert_eq!(transport.request_count(), 2, "auth tier is per credential");

    let later = now + ChronoDuration::seconds(3601);
    let expired =
        discover_models_cached(&cache, &transport, &private, "k1", "fp-1", later, &options);
    assert_eq!(expired.models, vec!["c"]);
    assert_eq!(transport.request_count(), 3, "expired entries refetch");
}

#[test]
fn discovery_reports_errors_and_never_falls_back_to_static_models() {
    let now = Utc::now();
    let options = DiscoveryOptions::default();

    let transport = MockTransport::new(vec![
        Ok(response(401, r#"{"error":"bad"}"#)),
        Ok(response(401, r#"{"error":"bad"}"#)),
    ]);
    let private = route("openai", "https://api.example.test/v1/models", false);
    let catalog = discover_models(&transport, &private, "k", now, &options);
    assert_eq!(catalog.http_status, 401);
    assert_eq!(catalog.error, r#"{"error":"bad"}"#);
    assert!(catalog.models.is_empty());

    let transport = MockTransport::new(vec![Ok(response(200, r#"{"data":[]}"#))]);
    let catalog = discover_models(&transport, &private, "k", now, &options);
    assert_eq!(catalog.error, "empty model list");
    assert!(catalog.models.is_empty());

    let account_only = route("huggingface", "", false);
    let transport = MockTransport::new(vec![]);
    let catalog = discover_models(&transport, &account_only, "k", now, &options);
    assert_eq!(catalog.source_kind, ModelSourceKind::AccountOnly);
    assert_eq!(catalog.error, "no model-list endpoint");
    assert!(catalog.models.is_empty());
}

#[test]
fn cache_key_tiers_are_distinct() {
    let public = ModelCacheKey::public("p", "https://example.test/models");
    let credential = ModelCacheKey::authenticated("p", "https://example.test/models", "fp");
    assert_ne!(public.digest(), credential.digest());
    assert_eq!(public.digest().len(), 64);
    assert_eq!(
        public.tier(),
        akc_verify::model_discovery::ModelCacheTier::Public
    );
    assert_eq!(
        credential.tier(),
        akc_verify::model_discovery::ModelCacheTier::Authenticated
    );
    assert_eq!(
        ModelCatalogMeta::authenticated("u").source_kind,
        ModelSourceKind::AuthenticatedModels
    );
    assert_eq!(
        ModelCatalogMeta::public("u").source_kind,
        ModelSourceKind::PublicModels
    );
    assert_eq!(
        ModelCatalogMeta::new(ModelSourceKind::AccountOnly, "").source_kind,
        ModelSourceKind::AccountOnly
    );
}
