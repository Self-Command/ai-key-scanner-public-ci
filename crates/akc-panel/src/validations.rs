//! `GET /api/validations` and the manual validation path (Task 5.5/5.6).
//!
//! Manual validation (`POST /api/findings/{id}/validate` and the bulk
//! `revalidate` action) keeps the 0.3.0 request shape and the bab5024 safety
//! contract: the engine is `akc-verify` (route selection, probes, three-axis
//! classification), the panel only performs IO and persistence.  A failed probe
//! can never produce `INVALID`: only a real provider rejection does
//! (`DESIGN.md` 5.4, `SPEC.md` 13).
//!
//! Custom endpoints become a synthetic [`RouteSpec`] with
//! `route_origin = manual` and an options fingerprint that hashes the endpoint,
//! the header set and the API key fingerprint -- never the plaintext key.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use akc_verify::catalog::{Protocol, RouteOrigin, RouteSpec, family_for_provider, provider_routes};
use akc_verify::model_discovery::{DiscoveryOptions, discover_models, select_models_for_probe};
use akc_verify::probes::{
    Headers, HttpMethod, HttpRequest, HttpResponse, Transport, TransportError, auth_headers,
    display_url, execute_probe, http_status_text, is_account_only, probe_request,
    quota_exhaustion_text,
};
use akc_verify::select::{QuotaSource, SelectedRoute, SelectionStatus, select_routes};
use akc_verify::state::{AuthStatus, CapabilityStatus, ProbeOutcome, classify_http_status_default};
use axum::Json;
use axum::extract::State;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{ApiError, ApiQuery, ApiResult, AppState, iso_utc, non_empty, page_params};
use crate::auth::CurrentUser;
use crate::crypto::{key_fingerprint, sha256_hex};
use crate::store::{
    FindingDedupe, FindingRow as FindingStoreRow, FindingSort, ValidationFilter, ValidationWrite,
};
use akc_verify::probes::USER_AGENT;

/// Default page size of `GET /api/validations`.
pub const DEFAULT_PAGE_SIZE: u32 = 50;

/// Largest accepted page size of `GET /api/validations`.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Manual validation mode (`fixtures/api/endpoints.md` 7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ManualMode {
    /// Every declared quota endpoint, then every declared model endpoint.
    #[default]
    All,
    /// Quota/account probe only.
    Quota,
    /// Model-list plus chat/model probe.
    Models,
}

impl ManualMode {
    /// Parse `all`/`auto`/`quota`/`models`; any other string is a 422.
    ///
    /// # Errors
    ///
    /// `422 {"mode": "mode must be quota or models"}`.
    pub fn parse(value: &str) -> Result<Self, ApiError> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "all" => Ok(Self::All),
            "quota" => Ok(Self::Quota),
            "models" => Ok(Self::Models),
            other => Err(ApiError::validation_field(
                "mode",
                format!("mode must be all, quota or models: {other}"),
            )),
        }
    }

    /// The 0.3.0 method label of one probe.
    #[must_use]
    pub fn method(self) -> &'static str {
        match self {
            Self::All => "manual_auto",
            Self::Quota => "manual_quota",
            Self::Models => "manual_models",
        }
    }
}

/// Request of one manual validation run.
#[derive(Debug, Clone, Default)]
pub struct ManualRequest {
    /// Probe mode.
    pub mode: ManualMode,
    /// Endpoint override (`""` uses the catalog route).
    pub endpoint: String,
    /// Header overrides.
    pub headers: BTreeMap<String, String>,
    /// Restrict the sweep to these endpoint URLs (empty means all).
    pub routes: Vec<String>,
}

/// Everything one manual validation produced.
#[derive(Debug, Clone)]
pub struct ManualReport {
    /// Panel-facing status.
    pub status: String,
    /// `manual_quota` / `manual_models`.
    pub method: String,
    /// Error text (never contains the key).
    pub error: String,
    /// Decisive HTTP status.
    pub http_status: i32,
    /// Probe endpoint (key material redacted).
    pub endpoint: String,
    /// Probe latency.
    pub latency_ms: i32,
    /// `QUOTA_OK`/`QUOTA_ERROR`/`QUOTA_NOT_CHECKED`/`NO_QUOTA_ENDPOINT`/`""`.
    pub quota_status: String,
    /// Quota kind.
    pub quota_kind: String,
    /// Provider quota payload.
    pub quota_raw: String,
    /// Quota limit display string.
    pub quota_limit: String,
    /// Quota used display string.
    pub quota_used: String,
    /// Quota remaining display string.
    pub quota_remaining: String,
    /// Models discovered.
    pub models: Vec<String>,
    /// Model that proved the key.
    pub selected_model: String,
    /// Models that were probed and failed.
    pub failed_models: Vec<String>,
    /// Raw probe attempts.
    pub attempts: Value,
    /// Probe instant (ISO-8601).
    pub checked_at: String,
    /// `AUTH_*` axis.
    pub auth_status: String,
    /// `CAPABILITY_*` axis.
    pub capability_status: String,
    /// Routes that were selected but not probed.
    pub unprobed_routes: u32,
    /// Route identity.
    pub route: RouteSpec,
    /// Credential family.
    pub family: String,
    /// Canonical options object hashed into the evidence cache key.
    pub options: Value,
    /// Panel-facing `manual` payload.
    pub extra: Value,
}

impl ManualReport {
    fn empty(route: RouteSpec, mode: ManualMode) -> Self {
        Self {
            status: "UNKNOWN".to_owned(),
            method: mode.method().to_owned(),
            error: String::new(),
            http_status: 0,
            endpoint: route.base_url.clone(),
            latency_ms: 0,
            quota_status: String::new(),
            quota_kind: String::new(),
            quota_raw: String::new(),
            quota_limit: String::new(),
            quota_used: String::new(),
            quota_remaining: String::new(),
            models: Vec::new(),
            selected_model: String::new(),
            failed_models: Vec::new(),
            attempts: Value::Array(Vec::new()),
            checked_at: iso_utc(Utc::now()),
            auth_status: AuthStatus::Unchecked.as_str().to_owned(),
            capability_status: CapabilityStatus::Unproven.as_str().to_owned(),
            unprobed_routes: 0,
            family: route.family.clone(),
            route,
            options: Value::Object(serde_json::Map::new()),
            extra: Value::Object(serde_json::Map::new()),
        }
    }

    /// The `manual` object returned next to the finding.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("status".to_owned(), json!(self.status));
        object.insert("auth_status".to_owned(), json!(self.auth_status));
        object.insert(
            "capability_status".to_owned(),
            json!(self.capability_status),
        );
        object.insert("method".to_owned(), json!(self.method));
        object.insert("error".to_owned(), json!(self.error));
        object.insert("http_status".to_owned(), json!(self.http_status));
        object.insert("endpoint".to_owned(), json!(self.endpoint));
        object.insert("latency_ms".to_owned(), json!(self.latency_ms));
        object.insert("quota_status".to_owned(), json!(self.quota_status));
        object.insert("quota_kind".to_owned(), json!(self.quota_kind));
        object.insert("quota_raw".to_owned(), json!(self.quota_raw));
        object.insert("quota_limit".to_owned(), json!(self.quota_limit));
        object.insert("quota_used".to_owned(), json!(self.quota_used));
        object.insert("quota_remaining".to_owned(), json!(self.quota_remaining));
        object.insert("quota_display".to_owned(), json!(self.quota_display()));
        object.insert("models".to_owned(), json!(self.models));
        object.insert("selected_model".to_owned(), json!(self.selected_model));
        object.insert("failed_models".to_owned(), json!(self.failed_models));
        object.insert("attempts".to_owned(), self.attempts.clone());
        object.insert("checked_at".to_owned(), json!(self.checked_at));
        object.insert("raw_payload".to_owned(), json!(self.quota_raw));
        Value::Object(object)
    }

    #[must_use]
    pub fn quota_display(&self) -> String {
        match self.quota_status.as_str() {
            "QUOTA_QUERY_FAILED" | "QUOTA_ERROR" => "额度查询失败".to_owned(),
            "QUOTA_NOT_APPLICABLE" | "QUOTA_UNSUPPORTED" | "NO_QUOTA_ENDPOINT" => {
                "无额度接口".to_owned()
            }
            "QUOTA_NOT_CHECKED" => "额度未检查".to_owned(),
            "QUOTA_NOT_RETURNED" => "未返回额度".to_owned(),
            "QUOTA_ZERO" | "QUOTA_EXHAUSTED" => "无可用额度".to_owned(),
            "QUOTA_HAS" | "QUOTA_OK" => {
                for value in [&self.quota_remaining, &self.quota_used, &self.quota_limit] {
                    if !value.is_empty() {
                        return format!("额度 {value}");
                    }
                }
                "额度已获取".to_owned()
            }
            _ => String::new(),
        }
    }
}

/// A transport that never reaches the network.
///
/// Tests and the in-memory router use it: a manual validation then reports
/// `UNKNOWN`/`PENDING`, never `INVALID` (`DESIGN.md` 5.4).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableTransport;

impl Transport for UnavailableTransport {
    fn execute(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        Err(TransportError::Other(
            "validation transport is not configured".to_owned(),
        ))
    }
}

/// The production transport: one shared blocking `ureq` agent.
///
/// `akc-verify`'s engine is synchronous, so the handler calls it through
/// `spawn_blocking`.  `ureq` is a true blocking client (no nested Tokio
/// runtime), so it can be constructed from the async panel process and shared
/// through a `OnceLock` without the `reqwest::blocking` runtime-drop panic.
pub struct HttpTransport {
    agent: Option<ureq::Agent>,
}

static HTTP_TRANSPORT: OnceLock<HttpTransport> = OnceLock::new();

impl HttpTransport {
    /// Build the shared transport.
    #[must_use]
    pub fn build() -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .user_agent(USER_AGENT)
            .build();
        Self { agent: Some(agent) }
    }

    /// The process-wide transport.
    #[must_use]
    pub fn shared() -> &'static Self {
        HTTP_TRANSPORT.get_or_init(Self::build)
    }
}

impl std::fmt::Debug for HttpTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HttpTransport")
            .field("configured", &self.agent.is_some())
            .finish()
    }
}

impl Transport for HttpTransport {
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let Some(agent) = &self.agent else {
            return Err(TransportError::Other(
                "http client is unavailable".to_owned(),
            ));
        };
        let method = match request.method {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
        };
        let mut builder = agent.request(method, &request.url).timeout(request.timeout);
        for (name, value) in &request.headers {
            builder = builder.set(name, value);
        }
        let result = match &request.body {
            Some(body) => builder.send_bytes(body),
            None => builder.call(),
        };
        let response = match result {
            Ok(response) => response,
            // 4xx/5xx are evidence, not transport failures: the validation
            // engine must see 401/402/403 bodies.
            Err(ureq::Error::Status(_, response)) => response,
            Err(ureq::Error::Transport(error)) => {
                return Err(TransportError::Network(error.to_string()));
            }
        };
        let status = response.status();
        let mut headers = Headers::new();
        for name in response.headers_names() {
            if let Some(value) = response.header(&name) {
                headers.insert(name, value.to_owned());
            }
        }
        let mut body = Vec::new();
        response
            .into_reader()
            .read_to_end(&mut body)
            .map_err(|error| TransportError::Network(error.to_string()))?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

#[must_use]
pub fn manual_route(provider: &str, endpoint: &str) -> RouteSpec {
    let family = family_for_provider(provider);
    let protocol = provider_routes(provider)
        .first()
        .map_or(Protocol::OpenAiChat, |route| route.protocol);
    let models_endpoint = derive_models_endpoint(endpoint);
    RouteSpec {
        provider_id: provider.to_owned(),
        family,
        preset_id: "manual".to_owned(),
        region: String::new(),
        plan: String::new(),
        protocol,
        base_url: endpoint.to_owned(),
        auth_endpoint: endpoint.to_owned(),
        models_endpoint,
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Manual,
        adapter_version: "manual".to_owned(),
    }
}

/// Whether a manual endpoint is empty (use the catalog) or an absolute HTTP(S)
/// URL. Rejecting a bare username or partial path prevents browser autofill
/// from turning a manual validation into a `RelativeUrlWithoutBase` probe.
#[must_use]
pub fn valid_manual_endpoint(endpoint: &str) -> bool {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return true;
    }
    if endpoint.chars().any(char::is_whitespace) {
        return false;
    }
    (endpoint.starts_with("http://") || endpoint.starts_with("https://"))
        && endpoint
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.is_empty())
}

fn derive_models_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(base) = trimmed.strip_suffix("/chat/completions") {
        return format!("{base}/models");
    }
    if trimmed.ends_with("/completions") || trimmed.ends_with("/responses") {
        return format!(
            "{}/models",
            trimmed.rsplit_once('/').map_or(trimmed, |(base, _)| base)
        );
    }
    format!("{trimmed}/models")
}

/// The options object hashed into the evidence cache key.
///
/// Only stable hashes leave the request: the endpoint, the header set and the
/// key fingerprint.  The plaintext key is never persisted (`DESIGN.md` 5.4).
#[must_use]
pub fn manual_options(endpoint: &str, headers: &BTreeMap<String, String>, api_key: &str) -> Value {
    let mut header_names: Vec<String> = headers.keys().cloned().collect();
    header_names.sort();
    let mut canonical = String::new();
    for name in header_names {
        canonical.push_str(&name.to_ascii_lowercase());
        canonical.push(':');
        canonical.push_str(headers.get(&name).map_or("", String::as_str));
        canonical.push('\n');
    }
    json!({
        "endpoint": endpoint,
        "headers_sha256": sha256_hex(&canonical),
        "api_key_sha256": key_fingerprint(api_key),
    })
}

fn timeout_for(state: &AppState) -> Duration {
    Duration::from_secs_f64(state.config.manual_validation_timeout.max(1.0))
}

/// Run one manual validation with the frozen engine.
///
/// This function performs IO; handlers call it inside `spawn_blocking`.
#[must_use]
pub fn manual_validate(
    state: &AppState,
    finding: &FindingStoreRow,
    api_key: &str,
    request: &ManualRequest,
) -> ManualReport {
    let provider = finding.provider.clone();
    let context = state.sealer.open(&finding.line_text_encrypted);
    let resolved = resolve_routes(&provider, api_key, &context, request, finding);
    let mut report = resolved.report;
    if resolved.routes.is_empty() && !report.error.is_empty() {
        // Resolution failed before any probe; the status is already precise.
        report.checked_at = iso_utc(Utc::now());
        return report;
    }

    let mut quota_reports: Vec<ManualReport> = Vec::new();
    let mut model_reports: Vec<ManualReport> = Vec::new();
    let mut seen_quota_urls: HashSet<String> = HashSet::new();

    if matches!(request.mode, ManualMode::All | ManualMode::Quota) {
        for (index, candidate) in resolved.routes.iter().enumerate() {
            report.unprobed_routes =
                u32::try_from(resolved.routes.len().saturating_sub(index + 1)).unwrap_or(0);
            let Some(source) = candidate.quota_source.as_ref() else {
                continue;
            };
            if !seen_quota_urls.insert(source.url.clone()) {
                continue;
            }
            let candidate_report = probe_quota(state, finding, candidate, api_key, request);
            if candidate_report.status == "VALID" {
                let mut selected = candidate_report;
                merge_attempts(&mut selected, &quota_reports);
                selected.checked_at = iso_utc(Utc::now());
                return selected;
            }
            quota_reports.push(candidate_report);
        }
        if request.mode == ManualMode::Quota {
            let mut selected = pick_result(&quota_reports, finding, request);
            merge_attempts(&mut selected, &quota_reports);
            return selected;
        }
    }

    if matches!(request.mode, ManualMode::All | ManualMode::Models) {
        for (index, candidate) in resolved.routes.iter().enumerate() {
            report.unprobed_routes =
                u32::try_from(resolved.routes.len().saturating_sub(index + 1)).unwrap_or(0);
            if candidate.route.models_endpoint.is_empty() && !is_account_only(&provider) {
                continue;
            }
            let candidate_report = probe_models(state, finding, &candidate.route, api_key, request);
            if candidate_report.status == "VALID" {
                let mut selected = candidate_report;
                attach_quota_failure(&mut selected, &quota_reports);
                merge_attempts(&mut selected, &quota_reports);
                selected.checked_at = iso_utc(Utc::now());
                return selected;
            }
            model_reports.push(candidate_report);
        }
    }

    if quota_reports.is_empty() && model_reports.is_empty() {
        report.status = if request.mode == ManualMode::Quota {
            "NO_QUOTA_ENDPOINT".to_owned()
        } else {
            "NO_ENDPOINT".to_owned()
        };
        report.quota_status = match request.mode {
            ManualMode::Quota => "NO_QUOTA_ENDPOINT",
            ManualMode::Models => "QUOTA_NOT_CHECKED",
            ManualMode::All => "",
        }
        .to_owned();
        report.error = if request.mode == ManualMode::Quota {
            "no matching quota endpoint".to_owned()
        } else {
            "no model-list endpoint".to_owned()
        };
        report.checked_at = iso_utc(Utc::now());
        return report;
    }

    let mut all_reports = quota_reports;
    all_reports.extend(model_reports);
    let mut selected = pick_result(&all_reports, finding, request);
    let quota_reports = all_reports
        .iter()
        .filter(|report| matches!(report.method.as_str(), "manual_quota" | "quota"))
        .cloned()
        .collect::<Vec<ManualReport>>();
    attach_quota_failure(&mut selected, &quota_reports);
    merge_attempts(&mut selected, &all_reports);
    selected
}

fn pick_result(
    reports: &[ManualReport],
    finding: &FindingStoreRow,
    request: &ManualRequest,
) -> ManualReport {
    if let Some(index) = reports
        .iter()
        .enumerate()
        .min_by_key(|(index, report)| (rank(&report.status), *index))
        .map(|(index, _)| index)
    {
        let mut selected = reports[index].clone();
        if selected.status == "INVALID" && !reports.iter().any(can_convict) {
            selected.status = "UNKNOWN".to_owned();
            selected.auth_status = AuthStatus::Unchecked.as_str().to_owned();
            selected.capability_status = CapabilityStatus::Unproven.as_str().to_owned();
        }
        selected.checked_at = iso_utc(Utc::now());
        return selected;
    }
    let mut report = ManualReport::empty(
        manual_route(&finding.provider, &request.endpoint),
        request.mode,
    );
    report.status = if request.mode == ManualMode::Quota {
        "NO_QUOTA_ENDPOINT".to_owned()
    } else {
        "NO_ENDPOINT".to_owned()
    };
    report.quota_status = match request.mode {
        ManualMode::Quota => "NO_QUOTA_ENDPOINT",
        ManualMode::Models => "QUOTA_NOT_CHECKED",
        ManualMode::All => "",
    }
    .to_owned();
    report.checked_at = iso_utc(Utc::now());
    report
}

fn can_convict(report: &ManualReport) -> bool {
    report.status == "INVALID"
        && report.http_status > 0
        && matches!(
            report.method.trim().to_ascii_lowercase().as_str(),
            "models" | "manual_models" | "minimal_request"
        )
}

fn merge_attempts(report: &mut ManualReport, reports: &[ManualReport]) {
    let mut attempts = Vec::new();
    let mut seen = HashSet::new();
    for other in reports {
        if let Some(items) = other.attempts.as_array() {
            for item in items {
                if seen.insert(item.to_string()) {
                    attempts.push(item.clone());
                }
            }
        }
    }
    if let Some(items) = report.attempts.as_array() {
        for item in items {
            if seen.insert(item.to_string()) {
                attempts.push(item.clone());
            }
        }
    }
    report.attempts = Value::Array(attempts);
}

fn attach_quota_failure(selected: &mut ManualReport, quota_reports: &[ManualReport]) {
    if matches!(selected.method.as_str(), "manual_quota" | "quota") {
        return;
    }
    let Some(quota) = quota_reports.iter().find(|report| {
        matches!(
            report.quota_status.as_str(),
            "QUOTA_ERROR" | "QUOTA_QUERY_FAILED"
        )
    }) else {
        return;
    };
    selected.quota_status = "QUOTA_ERROR".to_owned();
    selected.quota_limit.clone_from(&quota.quota_limit);
    selected.quota_used.clone_from(&quota.quota_used);
    selected.quota_remaining.clone_from(&quota.quota_remaining);
    selected.quota_raw.clone_from(&quota.quota_raw);
    let quota_error = quota.error.trim();
    if quota_error.is_empty() {
        return;
    }
    let current = selected.error.trim();
    selected.error = if current.is_empty() {
        format!("quota error: {quota_error}")
    } else {
        format!("{current}; quota error: {quota_error}")
    };
    selected.error = truncate(&selected.error, 500);
}

/// Lower is stronger: `VALID` beats `INVALID` beats `UNKNOWN`.
fn rank(status: &str) -> u8 {
    match status {
        "VALID" => 0,
        "VALID_LIMITED" => 1,
        "VALID_NO_QUOTA" => 2,
        "INVALID" => 3,
        "FORBIDDEN" => 4,
        "RATE_LIMITED" => 5,
        "NO_ENDPOINT" | "NO_SECRET" | "NO_KEY" | "UNKNOWN_PROVIDER" => 6,
        _ => 7,
    }
}

struct Resolved {
    routes: Vec<SelectedRoute>,
    report: ManualReport,
}

fn resolve_routes(
    provider: &str,
    api_key: &str,
    context: &str,
    request: &ManualRequest,
    finding: &FindingStoreRow,
) -> Resolved {
    let fallback_route = manual_route(provider, &request.endpoint);
    if request.endpoint.is_empty()
        && provider_routes(provider).is_empty()
        && family_for_provider(provider) == provider
    {
        let mut report = ManualReport::empty(fallback_route, request.mode);
        report.status = "UNKNOWN_PROVIDER".to_owned();
        report.error = format!("unknown provider: {provider}");
        return Resolved {
            routes: Vec::new(),
            report,
        };
    }

    let selection = select_routes(provider, api_key, context);
    let pinned: HashSet<String> = request
        .routes
        .iter()
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
        .collect();

    let mut routes = if !request.endpoint.is_empty() {
        endpoint_override_routes(provider, &request.endpoint, &selection)
    } else {
        selection
            .routes
            .iter()
            .filter_map(|selected| recoverable_route(provider, selected))
            .collect()
    };

    if !pinned.is_empty() {
        let filtered: Vec<SelectedRoute> = routes
            .iter()
            .filter(|candidate| candidate_matches(candidate, &pinned))
            .cloned()
            .collect();
        if !filtered.is_empty() {
            routes = filtered;
        }
    }
    dedupe_routes(&mut routes);
    let mut report = ManualReport::empty(fallback_route.clone(), request.mode);
    report.options.clone_from(&manual_options(
        if request.endpoint.is_empty() {
            &fallback_route.base_url
        } else {
            &request.endpoint
        },
        &request.headers,
        api_key,
    ));
    if !request.endpoint.is_empty() {
        report.endpoint = redact_url(&request.endpoint);
    }
    if routes.is_empty() {
        match selection.status {
            SelectionStatus::UnknownProvider => {
                report.status = "UNKNOWN_PROVIDER".to_owned();
                report.error = format!("unknown provider: {provider}");
            }
            SelectionStatus::IncompleteCredential => {
                report.status = "NO_SECRET".to_owned();
                report.error = "credential needs extra fields".to_owned();
            }
            SelectionStatus::Unsupported => {
                report.status = "NO_ENDPOINT".to_owned();
                report.error = "provider has no probeable endpoint".to_owned();
            }
            SelectionStatus::Ok => {
                report.status = "NO_ENDPOINT".to_owned();
                report.error = "no probeable route".to_owned();
            }
        }
    }
    let _ = finding;
    Resolved { routes, report }
}

fn recoverable_route(provider: &str, selected: &SelectedRoute) -> Option<SelectedRoute> {
    if selected.route.is_probeable() {
        return Some(selected.clone());
    }
    if provider != "google_ai" && !is_account_only(provider) {
        return None;
    }
    if selected.route.models_endpoint.trim().is_empty() {
        return None;
    }
    let mut route = selected.route.clone();
    route.supported = true;
    if provider == "google_ai" {
        route.protocol = Protocol::Gemini;
        route.base_url.clear();
    }
    Some(SelectedRoute {
        route,
        quota_source: selected.quota_source.clone(),
    })
}

fn endpoint_override_routes(
    provider: &str,
    endpoint: &str,
    selection: &akc_verify::select::Selection,
) -> Vec<SelectedRoute> {
    let mut routes: Vec<SelectedRoute> = selection
        .routes
        .iter()
        .filter_map(|selected| recoverable_route(provider, selected))
        .collect();
    if routes.is_empty() {
        let mut route = manual_override_route(provider, endpoint);
        route.supported = true;
        routes.push(SelectedRoute {
            route,
            quota_source: Some(synthetic_quota_source(endpoint)),
        });
    }
    let quota_source = selection
        .routes
        .iter()
        .filter_map(|selected| selected.quota_source.as_ref())
        .find(|source| source.url.trim() == endpoint.trim())
        .cloned()
        .unwrap_or_else(|| synthetic_quota_source(endpoint));
    for candidate in &mut routes {
        candidate.route.auth_endpoint = endpoint.to_owned();
        candidate.route.models_endpoint = endpoint.to_owned();
        candidate.route.models_unauthenticated = false;
        candidate.quota_source = Some(quota_source.clone());
    }
    routes
}

fn manual_override_route(provider: &str, endpoint: &str) -> RouteSpec {
    let mut route = manual_route(provider, endpoint);
    route.models_endpoint = endpoint.to_owned();
    route.auth_endpoint = endpoint.to_owned();
    if provider_routes(provider).is_empty() {
        route.base_url = derive_chat_endpoint(endpoint);
    }
    route
}

fn derive_chat_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(base) = trimmed.strip_suffix("/models") {
        return format!("{base}/chat/completions");
    }
    if trimmed.ends_with("/chat/completions")
        || trimmed.ends_with("/messages")
        || trimmed.ends_with("/responses")
        || trimmed.contains(":generateContent")
    {
        return trimmed.to_owned();
    }
    if trimmed.ends_with("/v1") || trimmed.ends_with("/v4") {
        return format!("{trimmed}/chat/completions");
    }
    trimmed.to_owned()
}

fn synthetic_quota_source(endpoint: &str) -> QuotaSource {
    QuotaSource {
        kind: "quota".to_owned(),
        url: endpoint.to_owned(),
        auth: String::new(),
        method: "GET".to_owned(),
        body: String::new(),
        fields: Vec::new(),
        note: "manual endpoint".to_owned(),
    }
}

fn candidate_matches(candidate: &SelectedRoute, pinned: &HashSet<String>) -> bool {
    candidate
        .quota_source
        .as_ref()
        .is_some_and(|source| pinned.contains(source.url.trim()))
        || candidate
            .route
            .endpoint_urls()
            .iter()
            .any(|url| pinned.contains(url.trim()))
}

fn dedupe_routes(routes: &mut Vec<SelectedRoute>) {
    let mut seen = HashSet::new();
    routes.retain(|candidate| {
        let quota = candidate
            .quota_source
            .as_ref()
            .map_or("", |source| source.url.as_str());
        seen.insert((
            candidate.route.protocol,
            candidate.route.base_url.clone(),
            candidate.route.models_endpoint.clone(),
            quota.to_owned(),
        ))
    });
}

/// One quota probe.
fn probe_quota(
    state: &AppState,
    finding: &FindingStoreRow,
    candidate: &SelectedRoute,
    api_key: &str,
    request: &ManualRequest,
) -> ManualReport {
    let route = &candidate.route;
    let mut report = ManualReport::empty(route.clone(), ManualMode::Quota);
    report
        .options
        .clone_from(&manual_options(&route.base_url, &request.headers, api_key));
    let Some(source) = candidate.quota_source.as_ref() else {
        report.status = "NO_QUOTA_ENDPOINT".to_owned();
        report.quota_status = "NO_QUOTA_ENDPOINT".to_owned();
        report.error = "no matching quota endpoint".to_owned();
        return report;
    };
    let url = if source.url.is_empty() {
        route.base_url.clone()
    } else {
        source.url.clone()
    };
    let method = if source.method.eq_ignore_ascii_case("post") {
        HttpMethod::Post
    } else {
        HttpMethod::Get
    };
    let mut http = HttpRequest::new(method, url.clone(), timeout_for(state));
    http.headers = auth_headers(route, api_key);
    apply_auth_override(&mut http.headers, &source.auth, api_key);
    if !source.body.is_empty() {
        http.body = Some(source.body.clone().into_bytes());
    }
    for (name, value) in &request.headers {
        http.headers.insert(name.clone(), value.clone());
    }
    let mut attempt = ProbeOutcome {
        status_code: 0,
        stage: "quota".to_owned(),
        method: if method == HttpMethod::Post {
            "POST"
        } else {
            "GET"
        }
        .to_owned(),
        url: redact_url(&url),
        auth: if source.auth.is_empty() {
            route.provider_id.clone()
        } else {
            source.auth.clone()
        },
        provider: finding.provider.clone(),
        quota_endpoint: true,
        auth_protected: true,
        ..ProbeOutcome::default()
    };
    let started = Instant::now();
    let outcome = state.transport.execute(&http);
    report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    match outcome {
        Ok(response) => {
            attempt.status_code = response.status;
            attempt.status_text = http_status_text(response.status).to_owned();
            attempt.latency_ms = report.latency_ms;
            report.http_status = i32::from(response.status);
            report.endpoint = redact_url(&url);
            let payload = response.json();
            report.quota_raw = redact_text(
                &truncate(&serde_json::to_string(&payload).unwrap_or_default(), 4000),
                api_key,
            );
            report.quota_kind.clone_from(&source.kind);
            attempt.response = report.quota_raw.clone();
            let (auth, capability) = classify_http_status_default(&attempt);
            report.auth_status = auth.as_str().to_owned();
            report.capability_status = capability.as_str().to_owned();
            let business = quota_business_error(&payload);
            if !business.is_empty() {
                match business_status(&business) {
                    "VALID_NO_QUOTA" => {
                        report.status = "VALID_NO_QUOTA".to_owned();
                        report.auth_status = AuthStatus::Valid.as_str().to_owned();
                        report.capability_status = CapabilityStatus::Restricted.as_str().to_owned();
                        report.quota_status = "QUOTA_EXHAUSTED".to_owned();
                    }
                    "RATE_LIMITED" => {
                        report.status = "RATE_LIMITED".to_owned();
                        report.auth_status = AuthStatus::Unchecked.as_str().to_owned();
                        report.capability_status = CapabilityStatus::Unproven.as_str().to_owned();
                        report.quota_status = "QUOTA_ERROR".to_owned();
                    }
                    _ => {
                        report.status = "UNKNOWN".to_owned();
                        report.auth_status = AuthStatus::Unchecked.as_str().to_owned();
                        report.capability_status = CapabilityStatus::Unproven.as_str().to_owned();
                        report.quota_status = "QUOTA_ERROR".to_owned();
                    }
                }
                report.error = redact_text(&business, api_key);
            } else if (200..300).contains(&response.status) {
                if source.fields.is_empty() {
                    report.status = "VALID".to_owned();
                    report.quota_status = "QUOTA_UNSUPPORTED".to_owned();
                    report.auth_status = AuthStatus::Valid.as_str().to_owned();
                    report.capability_status = CapabilityStatus::NotApplicable.as_str().to_owned();
                } else {
                    let evidence = akc_verify::quota::normalize_quota_payload(
                        &payload,
                        &finding.provider,
                        &source.kind,
                    );
                    if evidence.schema_ok {
                        attempt.quota_schema_ok = true;
                        report.status = "VALID".to_owned();
                        report.quota_status = evidence.status.as_str().to_owned();
                        report.auth_status = AuthStatus::Valid.as_str().to_owned();
                        report.capability_status = CapabilityStatus::Ok.as_str().to_owned();
                        report.quota_limit = evidence.limit.map(format_number).unwrap_or_default();
                        report.quota_used = evidence.used.map(format_number).unwrap_or_default();
                        report.quota_remaining =
                            evidence.remaining.map(format_number).unwrap_or_default();
                    } else {
                        report.status = "UNKNOWN".to_owned();
                        report.auth_status = AuthStatus::Unchecked.as_str().to_owned();
                        report.capability_status = CapabilityStatus::Unproven.as_str().to_owned();
                        report.quota_status = "QUOTA_ERROR".to_owned();
                        report.error = format!("quota schema mismatch: {}", evidence.reason);
                    }
                }
            } else {
                if matches!(auth, AuthStatus::Invalid | AuthStatus::Forbidden) {
                    attempt.auth_evidence = false;
                    report.status = "UNKNOWN".to_owned();
                    report.auth_status = AuthStatus::Unchecked.as_str().to_owned();
                    report.capability_status = CapabilityStatus::Unproven.as_str().to_owned();
                } else {
                    report.status = derive_status(
                        auth,
                        capability,
                        report.quota_status.as_str(),
                        response.status,
                    );
                }
                report.quota_status = "QUOTA_ERROR".to_owned();
                report.error = format!("quota endpoint returned http {}", response.status);
            }
        }
        Err(error) => {
            report.status = "UNKNOWN".to_owned();
            report.error = redact_text(&error.to_string(), api_key);
            report.quota_status = "QUOTA_ERROR".to_owned();
            attempt.latency_ms = report.latency_ms;
            attempt.status = "UNKNOWN".to_owned();
            attempt.error = report.error.clone();
            attempt.response = report.error.clone();
        }
    }
    if attempt.status.is_empty() {
        attempt.status = report.status.clone();
    }
    report.attempts = json!([serde_json::to_value(&attempt).unwrap_or_default()]);
    report.checked_at = iso_utc(Utc::now());
    report
}

fn apply_auth_override(headers: &mut Headers, auth: &str, api_key: &str) {
    match auth.to_ascii_lowercase().as_str() {
        "raw" => {
            headers.insert("Authorization".to_owned(), api_key.to_owned());
        }
        "bearer" => {
            headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
        }
        "key" => {
            headers.insert("Authorization".to_owned(), format!("Key {api_key}"));
        }
        "x-api-key" => {
            headers.insert("x-api-key".to_owned(), api_key.to_owned());
        }
        "xi-api-key" => {
            headers.insert("xi-api-key".to_owned(), api_key.to_owned());
        }
        "api-key" => {
            headers.insert("api-key".to_owned(), api_key.to_owned());
        }
        _ => {}
    }
}

fn quota_business_error(payload: &Value) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    if let Some(base) = object.get("base_resp").and_then(Value::as_object) {
        let code = base.get("status_code");
        let code_ok = match code {
            None | Some(Value::Null) => true,
            Some(Value::Number(number)) => matches!(number.as_i64(), Some(0 | 200)),
            Some(Value::String(value)) => value == "0" || value == "200",
            Some(_) => false,
        };
        if !code_ok {
            let message = base
                .get("status_msg")
                .and_then(Value::as_str)
                .unwrap_or("provider error");
            return format!("business {code:?}: {message}");
        }
    }
    let failed_flag = object.get("success").and_then(Value::as_bool) == Some(false)
        || object.get("ok").and_then(Value::as_bool) == Some(false);
    let status_flag = object
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "error" | "failed" | "failure"
            )
        });
    if failed_flag || status_flag {
        let message = object
            .get("msg")
            .or_else(|| object.get("message"))
            .or_else(|| object.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("provider reported failure");
        return format!("business failure: {message}");
    }
    if let Some(error) = object.get("error") {
        let has_error = match error {
            Value::Object(value) => !value.is_empty(),
            Value::Array(value) => !value.is_empty(),
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            Value::String(value) => !value.is_empty(),
        };
        if has_error
            && // A data body is the original envelope's success shape.
            !matches!(object.get("data"), Some(Value::Array(values)) if !values.is_empty())
            && !matches!(object.get("data"), Some(Value::Object(value)) if !value.is_empty())
        {
            return match error {
                Value::String(text) => format!("business error: {text}"),
                other => format!("business error: {other}"),
            };
        }
    }
    String::new()
}

fn business_status(message: &str) -> &'static str {
    let lowered = message.to_ascii_lowercase();
    if [
        "insufficient_quota",
        "insufficient quota",
        "quota exceeded",
        "quota_exceeded",
        "exceeded your current quota",
        "billing",
        "credit balance",
        "no credit",
        "payment required",
        "余额不足",
        "额度不足",
        "配额不足",
        "欠费",
    ]
    .iter()
    .any(|token| lowered.contains(token))
    {
        return "VALID_NO_QUOTA";
    }
    if ["rate limit", "rate_limit", "too many requests", "限流"]
        .iter()
        .any(|token| lowered.contains(token))
    {
        return "RATE_LIMITED";
    }
    if [
        "invalid api key",
        "invalid_api_key",
        "invalid token",
        "invalid_token",
        "invalid key",
        "incorrect api key",
        "unauthorized",
        "unauthenticated",
        "authentication failed",
        "authentication_error",
        "invalidauthentication",
        "expired",
        "revoked",
        "身份验证失败",
        "认证失败",
        "鉴权失败",
        "密钥无效",
        "无效的密钥",
        "未授权",
        "密钥已过期",
        "登录已过期",
        "token 无效",
        "令牌无效",
    ]
    .iter()
    .any(|token| lowered.contains(token))
    {
        return "INVALID";
    }
    "UNKNOWN"
}

fn redact_text(text: &str, api_key: &str) -> String {
    if api_key.is_empty() {
        text.to_owned()
    } else {
        text.replace(api_key, "***")
    }
}

fn model_list_attempts(
    route: &RouteSpec,
    api_key: &str,
    catalog: &akc_verify::model_discovery::ModelCatalog,
) -> Vec<ProbeOutcome> {
    if !catalog.attempts.is_empty() {
        return catalog.attempts.clone();
    }
    vec![ProbeOutcome {
        status_code: catalog.http_status,
        stage: "models".to_owned(),
        method: "GET".to_owned(),
        url: redact_url(&display_url(route, api_key)),
        provider: route.provider_id.clone(),
        status_text: http_status_text(catalog.http_status).to_owned(),
        status: akc_verify::probes::classify_status(catalog.http_status, &catalog.error)
            .as_str()
            .to_owned(),
        error: redact_text(&catalog.error, api_key),
        response_ok: (200..300).contains(&catalog.http_status) && catalog.error.is_empty(),
        models_endpoint: true,
        models_unauthenticated: route.models_unauthenticated,
        auth_protected: !route.models_unauthenticated,
        ..ProbeOutcome::default()
    }]
}

/// Model-list discovery plus chat/model probes.
fn probe_models(
    state: &AppState,
    finding: &FindingStoreRow,
    route: &RouteSpec,
    api_key: &str,
    request: &ManualRequest,
) -> ManualReport {
    let mut report = ManualReport::empty(route.clone(), ManualMode::Models);
    report.quota_status = if request.mode == ManualMode::Models {
        "QUOTA_NOT_CHECKED".to_owned()
    } else {
        // `All` always runs the quota phase first. Reaching this function with
        // no quota source means this provider genuinely has none.
        "NO_QUOTA_ENDPOINT".to_owned()
    };
    report
        .options
        .clone_from(&manual_options(&route.base_url, &request.headers, api_key));
    let timeout = timeout_for(state);
    let started = Instant::now();
    let mut list_attempts: Vec<ProbeOutcome> = Vec::new();

    let mut models = Vec::new();
    let mut list_status = 0_u16;
    if !route.models_endpoint.is_empty() {
        let catalog = discover_models(
            state.transport.as_ref(),
            route,
            api_key,
            Utc::now(),
            &DiscoveryOptions {
                timeout,
                extra_headers: request.headers.iter().fold(
                    Headers::new(),
                    |mut headers, (name, value)| {
                        headers.insert(name.clone(), value.clone());
                        headers
                    },
                ),
                ..DiscoveryOptions::default()
            },
        );
        list_attempts = model_list_attempts(route, api_key, &catalog);
        list_status = catalog.http_status;
        models = catalog.models.clone();
        report.models = models.clone();
        report.error = redact_text(&catalog.error, api_key);
        if is_account_only(&route.provider_id) && (200..300).contains(&catalog.http_status) {
            report.auth_status = AuthStatus::Valid.as_str().to_owned();
            report.capability_status = CapabilityStatus::NotApplicable.as_str().to_owned();
            report.status = "VALID".to_owned();
            report.http_status = i32::from(catalog.http_status);
            report.method = "account_probe".to_owned();
            report.endpoint = redact_url(&display_url(route, api_key));
            report.attempts = json!(list_attempts);
            report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
            report.checked_at = iso_utc(Utc::now());
            return report;
        }
        if catalog.http_status == 401 && !route.models_unauthenticated {
            report.auth_status = AuthStatus::Invalid.as_str().to_owned();
            report.capability_status = CapabilityStatus::Unproven.as_str().to_owned();
            report.status = "INVALID".to_owned();
            report.http_status = i32::from(catalog.http_status);
            report.method = "manual_models".to_owned();
            report.error = "model list rejected the key (http 401)".to_owned();
            report.endpoint = redact_url(&display_url(route, api_key));
            report.attempts = json!(list_attempts);
            report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
            report.checked_at = iso_utc(Utc::now());
            return report;
        }
        if !(200..300).contains(&catalog.http_status) && !route.models_unauthenticated {
            let status_code = catalog.http_status;
            let (auth, capability) = classify_http_status_default(&ProbeOutcome {
                status_code,
                provider: route.provider_id.clone(),
                error: catalog.error.clone(),
                models_endpoint: true,
                models_unauthenticated: false,
                auth_protected: true,
                ..ProbeOutcome::default()
            });
            report.http_status = i32::from(status_code);
            report.method = "manual_models".to_owned();
            report.endpoint = redact_url(&display_url(route, api_key));
            report.attempts = json!(list_attempts);
            report.auth_status = auth.as_str().to_owned();
            report.capability_status = capability.as_str().to_owned();
            report.status = match status_code {
                403 => "FORBIDDEN",
                429 => "RATE_LIMITED",
                _ => "UNKNOWN",
            }
            .to_owned();
            report.error = if status_code == 0 {
                "no HTTP response".to_owned()
            } else {
                format!("no authentication evidence (http {status_code})")
            };
            report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
            report.checked_at = iso_utc(Utc::now());
            return report;
        }
        if (200..300).contains(&catalog.http_status) && models.is_empty() {
            report.status = "UNKNOWN".to_owned();
            report.error = if catalog.error.is_empty() {
                "model list is empty; cannot prove the key is usable".to_owned()
            } else {
                redact_text(&catalog.error, api_key)
            };
            report.http_status = i32::from(catalog.http_status);
            report.method = "manual_models".to_owned();
            report.endpoint = redact_url(&display_url(route, api_key));
            report.attempts = json!(list_attempts);
            report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
            report.checked_at = iso_utc(Utc::now());
            return report;
        }
    }

    let mut minimal_attempts: Vec<ProbeOutcome> = Vec::new();
    let selected = select_models_for_probe(&models, 50);
    let mut first_status = if list_status == 0 { 0 } else { list_status };
    for model in &selected {
        let mut probe_route = route.clone();
        if route.provider_id == "google_ai" || route.protocol == Protocol::Gemini {
            probe_route.base_url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
            );
        }
        let request_probe = match probe_request(&probe_route, api_key, model, timeout) {
            Ok(mut request_probe) => {
                for (name, value) in &request.headers {
                    request_probe.headers.insert(name.clone(), value.clone());
                }
                request_probe
            }
            Err(error) => {
                report.status = "NO_ENDPOINT".to_owned();
                report.error = error.to_string();
                report.attempts = json!(list_attempts);
                return report;
            }
        };
        let mut outcome = execute_probe(
            state.transport.as_ref(),
            &request_probe,
            &route.provider_id,
            model,
        );
        outcome.error = redact_text(&outcome.error, api_key);
        outcome.response = redact_text(&outcome.response, api_key);
        if first_status == 0 {
            first_status = outcome.status_code;
        }
        let (auth, capability) = classify_http_status_default(&outcome);
        if auth == AuthStatus::Valid {
            report.auth_status = auth.as_str().to_owned();
            report.capability_status = capability.as_str().to_owned();
            report.status = if capability == CapabilityStatus::Restricted {
                "VALID_LIMITED"
            } else {
                "VALID"
            }
            .to_owned();
            report.selected_model.clone_from(model);
            report.http_status = i32::from(outcome.status_code);
            minimal_attempts.push(outcome);
            report.attempts = json!([list_attempts, minimal_attempts].concat());
            report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
            report.checked_at = iso_utc(Utc::now());
            return report;
        }
        report.failed_models.push(model.clone());
        minimal_attempts.push(outcome);
    }

    let combined_error = minimal_attempts
        .iter()
        .map(|attempt| attempt.error.as_str())
        .filter(|error| !error.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let model_permission_denied = minimal_attempts.iter().any(|attempt| {
        attempt.status_code == 403 && attempt.error.to_ascii_lowercase().contains("permission")
    });
    if model_permission_denied || quota_exhaustion_text(&combined_error) {
        report.auth_status = AuthStatus::Valid.as_str().to_owned();
        report.capability_status = CapabilityStatus::Restricted.as_str().to_owned();
        report.status = "VALID_NO_QUOTA".to_owned();
        report.quota_status = if quota_exhaustion_text(&combined_error) {
            "QUOTA_EXHAUSTED".to_owned()
        } else {
            "QUOTA_ZERO".to_owned()
        };
        report.http_status = minimal_attempts
            .first()
            .map_or(i32::from(first_status), |attempt| {
                i32::from(attempt.status_code)
            });
        report.endpoint = redact_url(&display_url(route, api_key));
        report.attempts = json!([list_attempts, minimal_attempts].concat());
        report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
        report.checked_at = iso_utc(Utc::now());
        return report;
    }

    // No probe proved the key.  Never claim INVALID without a real rejection.
    let mut certificate = None;
    for attempt in &minimal_attempts {
        let (auth, capability) = classify_http_status_default(attempt);
        if auth == AuthStatus::Invalid {
            certificate = Some((AuthStatus::Invalid, capability));
            break;
        }
        if auth == AuthStatus::Forbidden && certificate.is_none() {
            certificate = Some((AuthStatus::Forbidden, capability));
        }
    }
    let status_code = minimal_attempts
        .last()
        .map_or(first_status, |attempt| attempt.status_code);
    report.http_status = i32::from(status_code);
    report.endpoint = redact_url(&display_url(route, api_key));
    report.attempts = json!([list_attempts, minimal_attempts].concat());
    report.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    match certificate {
        Some((auth, capability)) => {
            report.auth_status = auth.as_str().to_owned();
            report.capability_status = capability.as_str().to_owned();
            report.quota_status = "QUOTA_NOT_APPLICABLE".to_owned();
            report.status = if auth == AuthStatus::Invalid {
                "INVALID"
            } else {
                "FORBIDDEN"
            }
            .to_owned();
        }
        None => {
            report.status = if status_code == 429 {
                "RATE_LIMITED".to_owned()
            } else if status_code == 0 && route.models_endpoint.is_empty() {
                "NO_ENDPOINT".to_owned()
            } else {
                "UNKNOWN".to_owned()
            };
            report.error = if status_code == 0 {
                "no HTTP response".to_owned()
            } else {
                format!("no authentication evidence (http {status_code})")
            };
        }
    }
    let _ = finding;
    report.checked_at = iso_utc(Utc::now());
    report
}

fn derive_status(
    auth: AuthStatus,
    capability: CapabilityStatus,
    quota_status: &str,
    http_status: u16,
) -> String {
    match auth {
        AuthStatus::Valid => {
            if capability == CapabilityStatus::Restricted {
                return "VALID_LIMITED".to_owned();
            }
            if quota_status == "QUOTA_OK" && http_status == 402 {
                return "VALID_LIMITED".to_owned();
            }
            "VALID".to_owned()
        }
        AuthStatus::Invalid => "INVALID".to_owned(),
        AuthStatus::Forbidden => "FORBIDDEN".to_owned(),
        AuthStatus::Unchecked => {
            if http_status == 429 {
                "RATE_LIMITED".to_owned()
            } else {
                "UNKNOWN".to_owned()
            }
        }
    }
}

fn format_number(value: f64) -> String {
    if (value.fract()).abs() < f64::EPSILON {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Redact `key=` query parameters (Gemini probes carry the key in the URL).
#[must_use]
pub fn redact_url(url: &str) -> String {
    let mut output = String::with_capacity(url.len());
    for (index, part) in url.split('&').enumerate() {
        if index > 0 {
            output.push('&');
        }
        if let Some((name, value)) = part.split_once('=') {
            let name = name.rsplit('?').next().unwrap_or(name);
            if name.eq_ignore_ascii_case("key") {
                let prefix = part.split_once('=').map_or(part, |(prefix, _)| prefix);
                output.push_str(prefix);
                output.push_str("=REDACTED");
                continue;
            }
            let _ = value;
        }
        output.push_str(part);
    }
    output
}

/// Query of `GET /api/validations`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ValidationQuery {
    /// One-based page.
    pub page: Option<u32>,
    /// Page size.
    pub page_size: Option<u32>,
    /// Exact run id.
    pub run_id: Option<String>,
    /// Exact finding id.
    pub finding_id: Option<i64>,
    /// Exact provider.
    pub provider: Option<String>,
    /// Exact status.
    pub status: Option<String>,
    /// Derived user-facing status.
    pub display_status: Option<String>,
    /// Exact method.
    pub method: Option<String>,
    /// Exact quota status.
    pub quota_status: Option<String>,
    /// `priority`, `newest` or `quota`.
    pub sort: Option<FindingSort>,
    /// `occurrence` or `key`.
    pub dedupe: Option<FindingDedupe>,
    /// Substring over endpoint/error/provider.
    pub q: Option<String>,
}

/// Build the `ValidationWrite` of one manual report.
#[must_use]
pub fn validation_write(
    finding: &FindingStoreRow,
    report: &ManualReport,
    api_key: &str,
) -> ValidationWrite {
    let attempts = serde_json::to_string(&report.attempts)
        .map(|value| redact_text(&value, api_key))
        .ok()
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_else(|| report.attempts.clone());
    ValidationWrite {
        run_id: finding.run_id.clone(),
        finding_id: finding.id,
        provider: finding.provider.clone(),
        family: report.family.clone(),
        fingerprint: if finding.fingerprint.is_empty() {
            key_fingerprint(api_key)
        } else {
            finding.fingerprint.clone()
        },
        status: report.status.clone(),
        method: report.method.clone(),
        http_status: report.http_status,
        endpoint: report.endpoint.clone(),
        latency_ms: report.latency_ms,
        quota_limit: report.quota_limit.clone(),
        quota_used: report.quota_used.clone(),
        quota_remaining: report.quota_remaining.clone(),
        quota_kind: report.quota_kind.clone(),
        quota_status: report.quota_status.clone(),
        quota_raw: redact_text(&report.quota_raw, api_key),
        error: redact_text(&report.error, api_key),
        attempts,
        checked_at: Utc::now(),
        auth_status: report.auth_status.clone(),
        capability_status: report.capability_status.clone(),
        unprobed_routes: report.unprobed_routes,
        route: report.route.clone(),
        options: report.options.clone(),
    }
}

/// `GET /api/validations`.
///
/// # Errors
///
/// `401` without a session; `422` for invalid paging; `500` on store failure.
pub async fn list_validations(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<ValidationQuery>,
) -> ApiResult<Json<Value>> {
    let (page, page_size) = page_params(
        query.page,
        query.page_size,
        DEFAULT_PAGE_SIZE,
        MAX_PAGE_SIZE,
    )?;
    if let Some(finding_id) = query.finding_id
        && finding_id < 1
    {
        return Err(ApiError::validation_field(
            "finding_id",
            "Input should be greater than or equal to 1",
        ));
    }
    let filter = ValidationFilter {
        page,
        page_size,
        run_id: non_empty(query.run_id),
        finding_id: query.finding_id,
        provider: non_empty(query.provider),
        status: non_empty(query.status),
        display_status: non_empty(query.display_status),
        method: non_empty(query.method),
        quota_status: non_empty(query.quota_status),
        sort: query.sort.unwrap_or_default(),
        dedupe: query.dedupe.unwrap_or_default(),
        q: non_empty(query.q),
    };
    let result = state
        .panel_store
        .list_validations(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "validations.list"))?;
    let items: Vec<Value> = result
        .items
        .iter()
        .map(|item| {
            let row = &item.validation;
            let mut payload = crate::findings::validation_json(row);
            if let Some(object) = payload.as_object_mut() {
                object.insert("fingerprint".to_owned(), json!(item.fingerprint));
                object.insert("occurrence_count".to_owned(), json!(item.occurrence_count));
                object.insert(
                    "display_status".to_owned(),
                    json!(crate::findings::validation_display_status(row)),
                );
                object.insert(
                    "quota_display".to_owned(),
                    json!(crate::findings::quota_summary(row)),
                );
            }
            payload
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": result.total,
        "page": page,
        "page_size": page_size,
    })))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use crate::app::{PanelConfig, StoreSet};
    use crate::memory::MemoryStore;

    use super::*;

    #[derive(Debug, Clone, Copy)]
    enum Reply {
        Status(u16),
        NetworkFailure,
    }

    struct FakeTransport {
        reply: Reply,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl FakeTransport {
        fn new(reply: Reply) -> Self {
            Self {
                reply,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .expect("capture validation requests")
                .clone()
        }
    }

    impl Transport for FakeTransport {
        fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.requests
                .lock()
                .expect("capture validation request")
                .push(request.clone());
            match self.reply {
                Reply::Status(status) => Ok(HttpResponse {
                    status,
                    headers: Headers::new(),
                    body: Vec::new(),
                }),
                Reply::NetworkFailure => Err(TransportError::Network(
                    "synthetic network failure".to_owned(),
                )),
            }
        }
    }

    struct RoutingTransport {
        post_ok: bool,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl RoutingTransport {
        fn new(post_ok: bool) -> Self {
            Self {
                post_ok,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .expect("capture validation requests")
                .clone()
        }
    }

    impl Transport for RoutingTransport {
        fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.requests
                .lock()
                .expect("capture validation request")
                .push(request.clone());
            let response =
                if request.method == HttpMethod::Get && request.url.contains("/user/balance") {
                    HttpResponse {
                        status: 401,
                        headers: Headers::new(),
                        body: br#"{"error":"quota auth failed"}"#.to_vec(),
                    }
                } else if request.method == HttpMethod::Get && request.url.contains("/models") {
                    HttpResponse {
                        status: 200,
                        headers: Headers::new(),
                        body: br#"{"data":[{"id":"gpt-4o-mini"}]}"#.to_vec(),
                    }
                } else if request.method == HttpMethod::Post {
                    HttpResponse {
                        status: if self.post_ok { 200 } else { 401 },
                        headers: Headers::new(),
                        body: if self.post_ok {
                            br#"{"choices":[]}"#.to_vec()
                        } else {
                            br#"{"error":"invalid key"}"#.to_vec()
                        },
                    }
                } else {
                    HttpResponse {
                        status: 401,
                        headers: Headers::new(),
                        body: Vec::new(),
                    }
                };
            Ok(response)
        }
    }

    struct BillingTransport;

    impl Transport for BillingTransport {
        fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            if request.method == HttpMethod::Get && request.url.contains("/models") {
                return Ok(HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: br#"{"data":[{"id":"gpt-4o-mini"}]}"#.to_vec(),
                });
            }
            Ok(HttpResponse {
                status: 402,
                headers: Headers::new(),
                body: br#"{"error":"insufficient balance"}"#.to_vec(),
            })
        }
    }

    fn test_state<T>(transport: Arc<T>) -> AppState
    where
        T: Transport + 'static,
    {
        let config = PanelConfig::new(
            std::env::temp_dir().join("akc-validation-401-runs"),
            std::env::temp_dir().join("akc-validation-401-state"),
            "validation-401-test-panel-secret",
        );
        AppState::new(config, StoreSet::memory(MemoryStore::new())).with_transport(transport)
    }

    fn finding() -> FindingStoreRow {
        FindingStoreRow {
            id: 1,
            run_id: "run-validation-401".to_owned(),
            run_status: "completed".to_owned(),
            repo: "acme/demo".to_owned(),
            platform: "gitee".to_owned(),
            scheme: "https".to_owned(),
            host: "gitee.com".to_owned(),
            repo_id: None,
            repo_key: String::new(),
            web_url: String::new(),
            repo_source: "keyword".to_owned(),
            provider: "openai".to_owned(),
            key_type: "openai_key".to_owned(),
            status: "UNVERIFIED".to_owned(),
            is_canary: false,
            candidate_class: "CANDIDATE".to_owned(),
            key_verdict: "FORMAT_VALID".to_owned(),
            context_class: "NONE".to_owned(),
            context_flags: json!([]),
            candidate_reasons: json!([]),
            filter_version: String::new(),
            base_url_hint: String::new(),
            route_hint: String::new(),
            credential_id: None,
            credential_route_id: None,
            reasons: json!([]),
            raw_key_encrypted: String::new(),
            line_text_encrypted: String::new(),
            masked_key: "sk-test****".to_owned(),
            fingerprint: "validation-401-fingerprint".to_owned(),
            blob_oid: String::new(),
            source_ref: String::new(),
            source_ref_kind: String::new(),
            source_url: String::new(),
            path: "config/settings.env".to_owned(),
            line: 1,
            scope: "head".to_owned(),
            confidence: 0.9,
            match_reason: "label".to_owned(),
            discovery_query: "openai api key".to_owned(),
            validation_status: String::new(),
            validation_method: String::new(),
            quota_status: String::new(),
            quota_kind: String::new(),
            quota_raw: String::new(),
            state: "new".to_owned(),
            created_at: Utc::now(),
            validation: None,
            credential_route: None,
            verification_evidence: None,
            occurrence_count: 1,
        }
    }

    fn model_route(models_unauthenticated: bool) -> RouteSpec {
        let mut route = manual_route("openai", "https://relay.example.test/v1");
        route.models_unauthenticated = models_unauthenticated;
        route
    }

    fn models_request() -> ManualRequest {
        ManualRequest {
            mode: ManualMode::Models,
            ..ManualRequest::default()
        }
    }

    fn deepseek_finding() -> FindingStoreRow {
        let mut finding = finding();
        finding.provider = "deepseek".to_owned();
        finding.key_type = "deepseek_key".to_owned();
        finding
    }

    #[test]
    fn all_mode_falls_through_quota_401_to_a_real_model_request() {
        let transport = Arc::new(RoutingTransport::new(true));
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::All,
            ..ManualRequest::default()
        };

        let report = manual_validate(
            &state,
            &deepseek_finding(),
            "sk-deepseek-quota-fallback",
            &request,
        );

        assert_eq!(report.status, "VALID");
        assert_eq!(report.method, "manual_models");
        assert_eq!(report.selected_model, "gpt-4o-mini");
        assert_ne!(report.auth_status, "AUTH_INVALID");
        assert_eq!(report.quota_status, "QUOTA_ERROR");
        assert_eq!(report.quota_display(), "额度查询失败");
        let requests = transport.requests();
        assert!(
            requests
                .iter()
                .any(|request| request.url.contains("/user/balance")),
            "quota must be attempted first"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.method == HttpMethod::Post),
            "a model-list 200 alone is not authentication evidence"
        );
        assert!(
            report
                .attempts
                .as_array()
                .is_some_and(|attempts| attempts.len() >= 2)
        );
    }

    #[test]
    fn models_only_marks_quota_unchecked_and_never_probes_the_quota_route() {
        let transport = Arc::new(RoutingTransport::new(true));
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::Models,
            ..ManualRequest::default()
        };

        let report = manual_validate(
            &state,
            &deepseek_finding(),
            "sk-model-only-attempt-shape",
            &request,
        );

        assert_eq!(report.status, "VALID");
        assert_eq!(report.quota_status, "QUOTA_NOT_CHECKED");
        assert_eq!(report.quota_display(), "额度未检查");
        assert!(
            transport
                .requests()
                .iter()
                .all(|request| !request.url.contains("/user/balance"))
        );
        let attempts = report.attempts.as_array().expect("attempts array");
        let list = attempts
            .iter()
            .find(|attempt| attempt["stage"] == "models")
            .expect("model-list attempt");
        assert_eq!(list["method"], "GET");
        assert_eq!(list["http_status"], 200);
        assert_eq!(list["status_text"], "OK");
        assert_eq!(list["status"], "VALID");
        assert!(
            list["url"]
                .as_str()
                .is_some_and(|url| url.contains("/models"))
        );
        let probe = attempts
            .iter()
            .find(|attempt| attempt["stage"] == "model_probe")
            .expect("minimal-request attempt");
        assert_eq!(probe["method"], "POST");
        assert_eq!(probe["http_status"], 200);
        assert_eq!(probe["status"], "VALID");
        assert_eq!(probe["model"], "gpt-4o-mini");
    }

    #[test]
    fn all_mode_without_a_catalog_quota_surface_reports_no_quota_endpoint() {
        let transport = Arc::new(RoutingTransport::new(true));
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::All,
            ..ManualRequest::default()
        };

        let report = manual_validate(&state, &finding(), "sk-openai-no-quota", &request);

        assert_eq!(report.status, "VALID");
        assert_eq!(report.quota_status, "NO_QUOTA_ENDPOINT");
        assert_eq!(report.quota_display(), "无额度接口");
    }

    #[test]
    fn model_quota_exhaustion_uses_the_full_python_vocabulary() {
        let state = test_state(Arc::new(BillingTransport));
        let request = ManualRequest {
            mode: ManualMode::Models,
            ..ManualRequest::default()
        };

        let report = manual_validate(&state, &finding(), "sk-model-billing-exhausted", &request);

        assert_eq!(report.status, "VALID_NO_QUOTA");
        assert_eq!(report.quota_status, "QUOTA_EXHAUSTED");
        assert_eq!(report.quota_display(), "无可用额度");
    }

    #[test]
    fn all_mode_keeps_a_failed_quota_probe_when_models_convict() {
        let transport = Arc::new(FakeTransport::new(Reply::Status(401)));
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::All,
            ..ManualRequest::default()
        };

        let report = manual_validate(&state, &deepseek_finding(), "validation-401-key", &request);

        assert_eq!(report.status, "INVALID");
        assert_eq!(report.method, "manual_models");
        assert_eq!(report.quota_status, "QUOTA_ERROR");
        assert_eq!(report.quota_display(), "额度查询失败");
        assert!(
            report
                .attempts
                .as_array()
                .is_some_and(|attempts| attempts.len() >= 2),
            "attempts must retain both the quota and model probes"
        );
        assert!(
            transport
                .requests()
                .iter()
                .any(|request| request.url.contains("/user/balance"))
        );
    }

    #[test]
    fn quota_only_rejection_cannot_convict_the_key() {
        let transport = Arc::new(RoutingTransport::new(true));
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::Quota,
            ..ManualRequest::default()
        };

        let report = manual_validate(
            &state,
            &deepseek_finding(),
            "sk-deepseek-quota-only",
            &request,
        );

        assert_eq!(report.status, "UNKNOWN");
        assert_eq!(report.auth_status, "AUTH_UNCHECKED");
        assert_eq!(report.quota_status, "QUOTA_ERROR");
        assert_ne!(report.status, "INVALID");
    }

    #[test]
    fn zero_balance_is_preserved_as_quota_zero() {
        struct ZeroBalanceTransport {
            requests: Mutex<Vec<HttpRequest>>,
        }
        impl Transport for ZeroBalanceTransport {
            fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
                self.requests
                    .lock()
                    .expect("capture validation request")
                    .push(request.clone());
                Ok(HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: br#"{"balance_infos":[{"total_balance":"0","currency":"CNY"}]}"#.to_vec(),
                })
            }
        }
        impl ZeroBalanceTransport {
            fn requests(&self) -> Vec<HttpRequest> {
                self.requests
                    .lock()
                    .expect("capture validation requests")
                    .clone()
            }
        }
        let transport = Arc::new(ZeroBalanceTransport {
            requests: Mutex::new(Vec::new()),
        });
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::Quota,
            ..ManualRequest::default()
        };

        let report = manual_validate(
            &state,
            &deepseek_finding(),
            "sk-deepseek-zero-balance",
            &request,
        );

        assert_eq!(report.status, "VALID");
        assert_eq!(report.quota_status, "QUOTA_ZERO");
        assert_eq!(report.quota_remaining, "0");
        let requests = transport.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url, "https://api.deepseek.com/user/balance");
    }

    #[test]
    fn quota_business_errors_distinguish_success_from_auth_and_billing() {
        assert_eq!(
            quota_business_error(&json!({"code": 200, "msg": "success"})),
            ""
        );
        assert_eq!(
            quota_business_error(&json!({"base_resp": {"status_code": 0}})),
            ""
        );
        let auth = quota_business_error(&json!({
            "base_resp": {"status_code": 1000, "status_msg": "身份验证失败"}
        }));
        assert!(auth.contains("1000"));
        assert_eq!(business_status(&auth), "INVALID");
        assert_eq!(
            business_status("insufficient_quota: credit balance is zero"),
            "VALID_NO_QUOTA"
        );
        assert_eq!(business_status("too many requests"), "RATE_LIMITED");
    }

    #[test]
    fn model_list_success_does_not_hide_a_rejected_minimal_request() {
        let transport = Arc::new(RoutingTransport::new(false));
        let state = test_state(transport.clone());
        let request = ManualRequest {
            mode: ManualMode::Models,
            ..ManualRequest::default()
        };

        let report = manual_validate(
            &state,
            &deepseek_finding(),
            "sk-deepseek-model-rejected",
            &request,
        );

        assert_eq!(report.status, "INVALID");
        assert_eq!(report.http_status, 401);
        assert!(
            transport
                .requests()
                .iter()
                .any(|request| request.method == HttpMethod::Post)
        );
    }

    #[test]
    fn authenticated_models_401_is_invalid_without_chat_probe() {
        let api_key = "sk-test-redaction-secret";
        let mut route = model_route(false);
        route.base_url = format!("https://relay.example.test/v1/chat/completions?key={api_key}");
        route.models_endpoint = format!("https://relay.example.test/v1/models?key={api_key}");
        let transport = Arc::new(FakeTransport::new(Reply::Status(401)));
        let state = test_state(transport.clone());

        let report = probe_models(&state, &finding(), &route, api_key, &models_request());

        assert_eq!(report.status, "INVALID");
        assert_eq!(report.auth_status, "AUTH_INVALID");
        assert_eq!(report.capability_status, "CAPABILITY_UNPROVEN");
        assert_eq!(report.http_status, 401);
        assert_eq!(report.method, "manual_models");
        assert_eq!(report.error, "model list rejected the key (http 401)");
        assert!(report.models.is_empty());
        assert!(!report.checked_at.is_empty());
        assert_eq!(report.attempts.as_array().expect("attempts array").len(), 2);
        assert_eq!(
            report.endpoint,
            "https://relay.example.test/v1/chat/completions?key=REDACTED"
        );
        assert!(!report.to_json().to_string().contains(api_key));
        assert!(!report.attempts.to_string().contains(api_key));

        let requests = transport.requests();
        assert_eq!(
            requests.len(),
            2,
            "the native auth mode and the compatibility `both` mode are tried"
        );
        assert!(
            requests
                .iter()
                .all(|request| request.method == HttpMethod::Get)
        );
        assert_eq!(requests[0].method, HttpMethod::Get);
        assert!(
            requests[0]
                .url
                .starts_with("https://relay.example.test/v1/models")
        );
    }

    #[test]
    fn public_models_401_remains_unknown() {
        let transport = Arc::new(FakeTransport::new(Reply::Status(401)));
        let state = test_state(transport.clone());

        let report = probe_models(
            &state,
            &finding(),
            &model_route(true),
            "sk-test",
            &models_request(),
        );

        assert_eq!(report.status, "UNKNOWN");
        assert_eq!(report.auth_status, "AUTH_UNCHECKED");
        assert_eq!(report.capability_status, "CAPABILITY_UNPROVEN");
        assert_eq!(report.http_status, 401);
        assert_eq!(report.method, "manual_models");
        assert_eq!(report.error, "no authentication evidence (http 401)");
        assert!(report.models.is_empty());
        assert!(!report.checked_at.is_empty());

        let requests = transport.requests();
        assert_eq!(
            requests.len(),
            2,
            "public endpoints also try the compatibility auth fallback"
        );
        assert!(
            requests
                .iter()
                .all(|request| request.method == HttpMethod::Get)
        );
    }

    #[test]
    fn transient_model_list_failures_keep_existing_statuses() {
        for (reply, expected_status, expected_http_status, expected_error) in [
            (Reply::NetworkFailure, "UNKNOWN", 0, "no HTTP response"),
            (
                Reply::Status(500),
                "UNKNOWN",
                500,
                "no authentication evidence (http 500)",
            ),
            (
                Reply::Status(429),
                "RATE_LIMITED",
                429,
                "no authentication evidence (http 429)",
            ),
        ] {
            let transport = Arc::new(FakeTransport::new(reply));
            let state = test_state(transport.clone());

            let report = probe_models(
                &state,
                &finding(),
                &model_route(false),
                "sk-test",
                &models_request(),
            );

            assert_eq!(report.status, expected_status, "{reply:?}");
            assert_eq!(report.http_status, expected_http_status, "{reply:?}");
            assert_eq!(report.error, expected_error, "{reply:?}");
            assert_ne!(report.status, "INVALID", "{reply:?}");
            assert_eq!(transport.requests().len(), 1, "{reply:?}");
        }
    }

    #[test]
    fn manual_routes_are_marked_as_manual() {
        let route = manual_route("openai", "https://relay.example.com/v1");
        assert_eq!(route.route_origin, RouteOrigin::Manual);
        assert_eq!(route.adapter_version, "manual");
        assert_eq!(route.base_url, "https://relay.example.com/v1");
        assert_eq!(route.models_endpoint, "https://relay.example.com/v1/models");
        assert_eq!(route.family, family_for_provider("openai"));
    }

    #[test]
    fn manual_endpoints_require_an_absolute_http_url_or_empty() {
        assert!(valid_manual_endpoint(""));
        assert!(valid_manual_endpoint("  https://api.example.test/v1  "));
        assert!(!valid_manual_endpoint("admin"));
        assert!(!valid_manual_endpoint("/v1/models"));
        assert!(!valid_manual_endpoint("ftp://example.test/v1"));
        assert!(!valid_manual_endpoint("https://"));
    }

    #[test]
    fn models_endpoint_is_derived_from_chat_urls() {
        assert_eq!(
            derive_models_endpoint("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/models"
        );
        assert_eq!(
            derive_models_endpoint("https://relay.example.com/v1/responses"),
            "https://relay.example.com/v1/models"
        );
        assert_eq!(
            derive_models_endpoint("https://relay.example.com/v1"),
            "https://relay.example.com/v1/models"
        );
    }

    #[test]
    fn options_never_contain_the_key() {
        let mut headers = BTreeMap::new();
        headers.insert("X-Custom".to_owned(), "value".to_owned());
        let options = manual_options("https://relay.example.com/v1", &headers, "sk-secret-key");
        let text = options.to_string();
        assert!(!text.contains("sk-secret-key"));
        assert_eq!(options["endpoint"], "https://relay.example.com/v1");
        assert_eq!(options["headers_sha256"].as_str().unwrap_or("").len(), 64);
        assert_eq!(options["api_key_sha256"].as_str().unwrap_or("").len(), 32);
    }

    #[test]
    fn urls_lose_query_keys() {
        assert_eq!(
            redact_url("https://generativelanguage.googleapis.com/v1/models?key=abc123"),
            "https://generativelanguage.googleapis.com/v1/models?key=REDACTED"
        );
        assert_eq!(
            redact_url("https://api.example.com/v1/models?alt=json"),
            "https://api.example.com/v1/models?alt=json"
        );
    }

    #[test]
    fn a_failed_probe_is_never_invalid() {
        let transport = UnavailableTransport;
        let request = HttpRequest::new(
            HttpMethod::Get,
            "https://relay.example.com/v1/models",
            Duration::from_secs(1),
        );
        let outcome = execute_probe(&transport, &request, "openai", "gpt");
        let (auth, _) = classify_http_status_default(&outcome);
        assert_eq!(auth, AuthStatus::Unchecked);
        assert_eq!(outcome.status_code, 0);
        assert_ne!(
            derive_status(auth, CapabilityStatus::Unproven, "", 0),
            "INVALID"
        );
    }

    #[test]
    fn manual_modes_parse_and_reject() {
        assert_eq!(ManualMode::parse("all").expect("ok"), ManualMode::All);
        assert_eq!(ManualMode::parse("auto").expect("ok"), ManualMode::All);
        assert_eq!(ManualMode::parse(" ALL ").expect("ok"), ManualMode::All);
        assert_eq!(ManualMode::parse("quota").expect("ok"), ManualMode::Quota);
        assert_eq!(ManualMode::parse("models").expect("ok"), ManualMode::Models);
        assert!(ManualMode::parse("other").is_err());
        assert_eq!(ManualMode::default(), ManualMode::All);
    }

    #[test]
    fn rank_prefers_stronger_outcomes() {
        assert!(rank("VALID") < rank("INVALID"));
        assert!(rank("INVALID") < rank("UNKNOWN"));
    }

    #[test]
    fn only_model_probes_can_convict() {
        let mut report = ManualReport::empty(manual_route("openai", ""), ManualMode::All);
        report.status = "INVALID".to_owned();
        report.http_status = 401;
        report.method = "manual_quota".to_owned();
        assert!(!can_convict(&report));
        report.method = "none".to_owned();
        assert!(!can_convict(&report));
        report.method = "manual_models".to_owned();
        assert!(can_convict(&report));
    }
}
