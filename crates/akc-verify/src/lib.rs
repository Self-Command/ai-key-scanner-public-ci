//! Verification engine for ai-key-scanner (M4 core).
//!
//! `akc-verify` is pure logic: it owns the frozen route catalog, route
//! selection, probe request construction, quota parsing, model discovery, the
//! three-axis state machine and evidence ranking. It performs no database
//! writes, never stores a raw key, and ships no HTTP client. Production IO
//! plugs into the [`probes::Transport`] trait; the panel persists evidence via
//! `akc-panel::evidence`.
//!
//! Ported from `ai-key-scanner` @ `bab5024`:
//!
//! * `verification/registry.py` → [`catalog`],
//! * `validation.py::_candidate_specs` / `route_score` /
//!   `_expand_quota_routes` / `_quota_sources_for` → [`select`],
//! * `verification/probes.py` and `validation.py::_probe_chat` → [`probes`],
//! * `verification/quota.py`, `_extract_quota` and
//!   `services/validation_results.py::resolve_quota_update` → [`quota`],
//! * `verification/model_discovery.py` / `model_cache.py` and the model
//!   pagination helpers → [`model_discovery`],
//! * `verification/state.py` → [`state`],
//! * `verification/persistence.py` and `credential_service.py::_route_key` →
//!   [`evidence`].
//!
//! # Safety contract
//!
//! * No real HTTP evidence ⇒ never `INVALID`. Unprobed routes are counted and
//!   excluded from aggregation.
//! * `models` 200 alone is not authentication evidence; only the five
//!   account-only providers accept it.
//! * A quota failure never changes the authentication verdict.
//! * `multi_field` credentials yield [`select::INCOMPLETE_CREDENTIAL`].
//! * Route selection never falls back to the family.

#![forbid(unsafe_code)]

pub mod catalog;
pub mod evidence;
pub mod model_discovery;
pub mod probes;
pub mod quota;
pub mod select;
pub mod state;

pub use catalog::{
    Catalog, CatalogError, CatalogStats, Protocol, RouteOrigin, RouteSpec,
    catalog as route_catalog, family_for_provider, provider_routes, routes, routes_for_family,
    url_host, url_path,
};
pub use evidence::{
    ADAPTER_VERSION, EVIDENCE_CAPABILITY_PROVEN, EVIDENCE_LADDER, EVIDENCE_NONE, EVIDENCE_REJECTED,
    EVIDENCE_UNREACHED, EVIDENCE_VALID, EVIDENCE_VERSION, EvidenceFacts, MIN_REUSABLE_STRENGTH,
    evidence_cache_key, evidence_strength, evidence_strength_for_route, is_reusable_strength,
    options_fingerprint, route_key,
};
pub use model_discovery::{
    DiscoveryOptions, ModelAuthMode, ModelCacheKey, ModelCacheTier, ModelCatalog,
    ModelCatalogCache, ModelCatalogMeta, ModelPage, ModelProbeOptions, ModelProbeResult,
    ModelSourceKind, both_auth_refused, discover_models, discover_models_cached,
    minimal_request_required, model_auth_headers, model_auth_modes, model_list_url_candidates,
    parse_model_catalog, parse_model_ids, parse_model_page, probe_concurrency, probe_models,
    select_models_for_probe,
};
pub use probes::{
    ACCOUNT_ONLY_PROVIDERS, ANTHROPIC_VERSION, AuthScheme, BusinessStatus, Headers, HttpMethod,
    HttpRequest, HttpResponse, INCOMPLETE_CREDENTIAL, ProbeAssessment, ProbeError, ProbeVerdict,
    Transport, TransportError, assess_model_response, auth_failure_text, auth_headers,
    auth_scheme_for_provider, business_error, business_status, classify_models_listing,
    classify_models_listing_default, classify_probe_response, classify_status, display_url,
    effective_protocol, execute_probe, is_account_only, model_access_denied, probe_allowed,
    probe_payload, probe_request, quota_exhaustion_text,
};
pub use quota::{
    QuotaEvidence, QuotaProbeResult, QuotaProbeStatus, QuotaUpdate, assess_quota_response,
    attach_quota_failure, extract_quota, normalize_quota_payload, probe_quota, quota_headers,
    quota_request, resolve_quota_update,
};
pub use select::{
    QuotaSource, SelectedRoute, Selection, SelectionStatus, select_routes, select_routes_in,
};
pub use state::{
    AuthStatus, CapabilityStatus, FAKE_STATUSES, MODEL_PROBE_METHODS, NO_PROBE_METHODS,
    PUBLIC_STATUSES, ProbeOutcome, ProbeSemantic, ProviderSemantics, PublicStatus,
    QUOTA_PROBE_METHODS, QuotaStatus, RouteAggregate, RouteEvidence, aggregate_route_evidence,
    classify_all_probe_failures, classify_http_status, classify_http_status_default,
    is_fake_status, project, public_status_for, verdict_channel_label, verdict_proven,
};
