//! Quota payload normalisation, ported from `verification/quota.py` and the
//! payload readers in `validation.py` (`bab5024`).
//!
//! Quota is deliberately a *side channel*: [`resolve_quota_update`] returns a
//! quota-only value and has no authentication parameter. A failed quota read
//! can therefore never change the auth/capability verdict — the caller only
//! copies the quota fields.
//!
//! Supported shapes (in baseline evaluation order):
//!
//! * DeepSeek `balance_infos` (or any provider exposing that array),
//! * SiliconFlow `totalBalance`,
//! * OpenRouter `data.total_credits` / `data.total_usage`,
//! * Moonshot/Kimi `data.cash_balance` / `data.available_balance`,
//! * Zhipu/Z.ai flat balances and plan `limits`,
//! * MiniMax `model_remains` / `data.remains` / `remains`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::catalog::RouteSpec;
use crate::probes::{
    ANTHROPIC_VERSION, BusinessStatus, Headers, HttpMethod, HttpRequest, ProbeVerdict, Transport,
    USER_AGENT, auth_headers, business_error, business_status, classify_status, http_status_text,
};
use crate::select::QuotaSource;
use crate::state::{AuthStatus, CapabilityStatus, ProbeOutcome, QuotaStatus};

/// One normalised quota read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaEvidence {
    /// The quota axis value.
    pub status: QuotaStatus,
    /// Quota kind (`wallet`, `credits`, `percentage`, `plan_window`, `quota`).
    pub kind: String,
    /// Upper limit/balance, when the schema provides one.
    pub limit: Option<f64>,
    /// Consumed amount, when the schema provides one.
    pub used: Option<f64>,
    /// Remaining amount, when the schema provides one.
    pub remaining: Option<f64>,
    /// Currency code/name as reported by the provider.
    pub currency: String,
    /// Unit (`BALANCE`, `PERCENT`, ...) as reported by the provider.
    pub unit: String,
    /// Reset timestamp as reported by the provider.
    pub reset_at: String,
    /// Whether the payload matched a schema this module understands.
    pub schema_ok: bool,
    /// A stable reason string, used for diagnostics and tests.
    pub reason: String,
}

impl QuotaEvidence {
    /// A failed quota read.
    #[must_use]
    pub fn query_failed(reason: impl Into<String>) -> Self {
        Self {
            status: QuotaStatus::QueryFailed,
            kind: String::new(),
            limit: None,
            used: None,
            remaining: None,
            currency: String::new(),
            unit: String::new(),
            reset_at: String::new(),
            schema_ok: false,
            reason: reason.into(),
        }
    }

    /// A provider with no known quota surface.
    #[must_use]
    pub fn not_applicable(reason: impl Into<String>) -> Self {
        Self {
            status: QuotaStatus::NotApplicable,
            kind: String::new(),
            limit: None,
            used: None,
            remaining: None,
            currency: String::new(),
            unit: String::new(),
            reset_at: String::new(),
            schema_ok: false,
            reason: reason.into(),
        }
    }

    /// The route exposed no quota endpoint at all.
    #[must_use]
    pub fn no_quota_endpoint() -> Self {
        Self::not_applicable("no_quota_endpoint")
    }

    fn parsed(status: QuotaStatus, kind: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            status,
            kind: kind.into(),
            limit: None,
            used: None,
            remaining: None,
            currency: String::new(),
            unit: String::new(),
            reset_at: String::new(),
            schema_ok: true,
            reason: reason.into(),
        }
    }

    /// Whether the quota read failed (and therefore must not affect auth).
    pub fn failed(&self) -> bool {
        self.status == QuotaStatus::QueryFailed
    }

    /// Whether this evidence represents "there was no quota surface".
    pub fn is_no_quota_endpoint(&self) -> bool {
        self.status == QuotaStatus::NotApplicable && self.reason == "no_quota_endpoint"
    }
}

/// Outcome of the quota phase. It intentionally has no `INVALID`/`FORBIDDEN`
/// variant: a quota/account route can never convict a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum QuotaProbeStatus {
    /// No quota endpoint was declared for this route.
    #[serde(rename = "NO_QUOTA_ENDPOINT")]
    NoEndpoint,
    /// The quota surface answered with a schema the engine understood.
    #[serde(rename = "VALID")]
    Valid,
    /// The provider explicitly reported billing/quota exhaustion.
    #[serde(rename = "VALID_NO_QUOTA")]
    ValidNoQuota,
    /// The quota request was rate-limited.
    #[serde(rename = "RATE_LIMITED")]
    RateLimited,
    /// The quota read was unavailable or inconclusive.
    #[serde(rename = "UNKNOWN")]
    Unknown,
}

impl QuotaProbeStatus {
    /// The database / API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            QuotaProbeStatus::NoEndpoint => "NO_QUOTA_ENDPOINT",
            QuotaProbeStatus::Valid => "VALID",
            QuotaProbeStatus::ValidNoQuota => "VALID_NO_QUOTA",
            QuotaProbeStatus::RateLimited => "RATE_LIMITED",
            QuotaProbeStatus::Unknown => "UNKNOWN",
        }
    }
}

/// One quota probe, with both the provider verdict and the quota side channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaProbeResult {
    /// Provider-facing quota-phase verdict.
    pub status: QuotaProbeStatus,
    /// Quota axis. `QueryFailed` is a diagnostic, never an auth verdict.
    pub quota_status: QuotaStatus,
    /// Authentication axis.
    pub auth_status: AuthStatus,
    /// Capability axis.
    pub capability_status: CapabilityStatus,
    /// HTTP status, or zero when no response arrived.
    pub http_status: u16,
    /// Quota endpoint actually requested.
    pub endpoint: String,
    /// Provider or transport error text.
    pub error: String,
    /// Parsed quota evidence when the schema matched.
    pub evidence: Option<QuotaEvidence>,
    /// The raw probe outcome, suitable for evidence persistence.
    pub attempt: Option<ProbeOutcome>,
}

impl QuotaProbeResult {
    /// A missing quota surface.
    #[must_use]
    pub fn no_endpoint(provider: &str) -> Self {
        Self {
            status: QuotaProbeStatus::NoEndpoint,
            quota_status: QuotaStatus::NotApplicable,
            auth_status: AuthStatus::Unchecked,
            capability_status: CapabilityStatus::Unproven,
            http_status: 0,
            endpoint: String::new(),
            error: "no quota endpoint".to_owned(),
            evidence: None,
            attempt: None,
        }
        .with_attempt(provider)
    }

    fn with_attempt(mut self, provider: &str) -> Self {
        self.attempt = Some(ProbeOutcome {
            provider: provider.to_owned(),
            quota_endpoint: true,
            auth_protected: true,
            ..ProbeOutcome::default()
        });
        self
    }

    /// Public status implied by this quota read.
    #[must_use]
    pub fn public_status(&self) -> crate::state::PublicStatus {
        crate::state::public_status_for(self.auth_status, self.capability_status, self.quota_status)
    }
}

/// Pick the first non-null property from a list of candidate names.
///
/// Used where Python explicitly falls back after `None` (Moonshot's
/// `cash_balance` → `available_balance`).
fn first_non_null<'a>(
    object: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| !value.is_null())
}

/// Python's `mapping.get(first, mapping.get(second, default))`: a present key
/// wins even when its value is `null`.
fn first_present<'a>(
    object: &'a serde_json::Map<String, Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    keys.iter().find_map(|key| object.get(*key))
}

fn has_key(value: &Value, key: &str) -> bool {
    value.get(key).is_some()
}

fn as_number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// Read a dotted path, returning `None` for missing, null or empty-string values.
fn first_path<'a>(data: &'a Value, paths: &[&str]) -> Option<&'a Value> {
    for path in paths {
        let mut current = Some(data);
        let mut found = true;
        for part in path.split('.') {
            match current.and_then(|value| value.get(part)) {
                Some(value) => current = Some(value),
                None => {
                    found = false;
                    break;
                }
            }
        }
        if let Some(value) = current
            && found
            && !value.is_null()
            && value != &Value::String(String::new())
        {
            return Some(value);
        }
    }
    None
}

/// Extract up to three numeric values using dotted paths.
///
/// Mirrors `_extract_quota`: limit, used, remaining in declaration order. When
/// only limit and used are present, remaining is derived as `limit - used`.
pub fn extract_quota(
    payload: &Value,
    fields: &[String],
) -> (Option<f64>, Option<f64>, Option<f64>) {
    let mut values: Vec<Option<f64>> = Vec::with_capacity(fields.len());
    for field in fields {
        let mut current = Some(payload);
        for part in field.split('.') {
            current = current.and_then(|value| value.get(part));
        }
        values.push(as_number(current));
    }
    if values.is_empty() {
        return (None, None, None);
    }
    let limit = values[0];
    let used = values.get(1).copied().flatten();
    let mut remaining = values.get(2).copied().flatten();
    if remaining.is_none()
        && let (Some(limit), Some(used)) = (limit, used)
    {
        remaining = Some(limit - used);
    }
    (limit, used, remaining)
}

fn balance_status(total: f64) -> QuotaStatus {
    if total <= 0.0 {
        QuotaStatus::Zero
    } else {
        QuotaStatus::Has
    }
}

/// Normalise one provider payload into [`QuotaEvidence`].
///
/// The branch order is the baseline order; changing it changes results for
/// payloads that match more than one shape.
pub fn normalize_quota_payload(payload: &Value, provider: &str, quota_kind: &str) -> QuotaEvidence {
    let Value::Object(object) = payload else {
        return QuotaEvidence::query_failed("non_object_payload");
    };
    let _ = object;
    let name = provider.to_ascii_lowercase();

    if name == "deepseek" || (has_key(payload, "balance_infos") && name != "zhipu" && name != "zai")
    {
        let Some(Value::Array(infos)) = payload.get("balance_infos") else {
            return QuotaEvidence::query_failed("missing_balance_infos");
        };
        if infos.is_empty() {
            return QuotaEvidence::query_failed("missing_balance_infos");
        }
        let mut total = 0.0_f64;
        let mut currency = String::new();
        let mut valid = false;
        for item in infos {
            let Some(item) = item.as_object() else {
                continue;
            };
            let raw = first_present(item, &["total_balance", "balance"]);
            let Some(value) = as_number(raw) else {
                continue;
            };
            total += value;
            if currency.is_empty() {
                currency = item
                    .get("currency")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
            }
            valid = true;
        }
        if !valid {
            return QuotaEvidence::query_failed("unparsable_balance");
        }
        let status = if payload.get("is_available") == Some(&Value::Bool(false)) {
            QuotaStatus::Exhausted
        } else {
            balance_status(total)
        };
        return QuotaEvidence {
            status,
            kind: "wallet".to_owned(),
            limit: Some(total),
            used: None,
            remaining: Some(total),
            currency,
            unit: String::new(),
            reset_at: String::new(),
            schema_ok: true,
            reason: String::new(),
        };
    }

    let siliconflow_total_balance = has_key(payload, "totalBalance")
        || payload
            .get("data")
            .is_some_and(|data| data.is_object() && has_key(data, "totalBalance"));
    if name == "siliconflow" || siliconflow_total_balance {
        let Some(raw) = first_path(payload, &["data.totalBalance", "totalBalance"]) else {
            return QuotaEvidence::query_failed("missing_total_balance");
        };
        let Some(remaining) = as_number(Some(raw)) else {
            return QuotaEvidence::query_failed("unparsable_total_balance");
        };
        let mut evidence = QuotaEvidence::parsed(balance_status(remaining), "wallet", "");
        evidence.remaining = Some(remaining);
        evidence.unit = "BALANCE".to_owned();
        return evidence;
    }

    let openrouter_credits = payload
        .get("data")
        .is_some_and(|data| has_key(data, "total_credits"));
    if name == "openrouter" || openrouter_credits {
        let data = payload.get("data").unwrap_or(&Value::Null);
        let total = data.get("total_credits").filter(|value| !value.is_null());
        let used = data.get("total_usage").filter(|value| !value.is_null());
        let Some(total_value) = as_number(total) else {
            if total.is_some() {
                return QuotaEvidence::query_failed("unparsable_credits");
            }
            return QuotaEvidence::query_failed("missing_credits");
        };
        let used_value = match used {
            Some(value) => match as_number(Some(value)) {
                Some(value) => value,
                None => return QuotaEvidence::query_failed("unparsable_credits"),
            },
            None => 0.0,
        };
        let remaining = total_value - used_value;
        return QuotaEvidence {
            status: balance_status(remaining),
            kind: "credits".to_owned(),
            limit: Some(total_value),
            used: Some(used_value),
            remaining: Some(remaining),
            currency: "USD".to_owned(),
            unit: String::new(),
            reset_at: String::new(),
            schema_ok: true,
            reason: String::new(),
        };
    }

    if name == "moonshot" || name == "kimi" {
        let Some(data) = payload.get("data").and_then(Value::as_object) else {
            return QuotaEvidence::query_failed("unexpected_balance_shape");
        };
        let cash = first_non_null(data, &["cash_balance", "available_balance"]);
        let Some(cash) = cash else {
            return QuotaEvidence::query_failed("missing_cash_balance");
        };
        let Some(value) = as_number(Some(cash)) else {
            return QuotaEvidence::query_failed("unparsable_cash_balance");
        };
        let mut evidence = QuotaEvidence::parsed(balance_status(value), "wallet", "");
        evidence.remaining = Some(value);
        evidence.currency = "CNY".to_owned();
        return evidence;
    }

    if name == "zhipu" || name == "zai" {
        if let Some(Value::Array(infos)) = payload.get("balance_infos") {
            let mut total = 0.0_f64;
            let mut currency = String::new();
            let mut parsed = false;
            for item in infos {
                let Some(item) = item.as_object() else {
                    continue;
                };
                let raw = first_present(item, &["total_balance", "balance"]);
                let Some(value) = as_number(raw) else {
                    continue;
                };
                total += value;
                if currency.is_empty() {
                    currency = item
                        .get("currency")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                }
                parsed = true;
            }
            if parsed {
                let mut evidence = QuotaEvidence::parsed(balance_status(total), "wallet", "");
                evidence.limit = Some(total);
                evidence.remaining = Some(total);
                evidence.currency = currency;
                return evidence;
            }
        }
        let Some(data) = payload.get("data").and_then(Value::as_object) else {
            return QuotaEvidence::query_failed("unexpected_plan_shape");
        };
        for field_name in ["totalBalance", "balance", "availableBalance"] {
            let Some(value) = as_number(data.get(field_name)) else {
                continue;
            };
            let currency = data
                .get("currency")
                .or_else(|| payload.get("currency"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut evidence = QuotaEvidence::parsed(balance_status(value), "wallet", "");
            evidence.limit = Some(value);
            evidence.remaining = Some(value);
            evidence.currency = currency;
            return evidence;
        }
        let Some(Value::Array(limits)) = data.get("limits") else {
            return QuotaEvidence::query_failed("missing_plan_limits");
        };
        if limits.is_empty() {
            return QuotaEvidence::query_failed("missing_plan_limits");
        }
        let mut remaining: Option<f64> = None;
        for item in limits.iter().rev() {
            let Some(item) = item.as_object() else {
                continue;
            };
            if let Some(value) = item.get("percentage").filter(|value| !value.is_null()) {
                remaining = as_number(Some(value)).map(|value| (100.0 - value).max(0.0));
                break;
            }
            if let Some(value) = item.get("remaining").filter(|value| !value.is_null()) {
                remaining = as_number(Some(value)).map(|value| value.max(0.0));
                break;
            }
        }
        let Some(remaining) = remaining else {
            let mut evidence = QuotaEvidence::parsed(
                QuotaStatus::Has,
                "percentage",
                "plan_limits_without_numeric_remaining",
            );
            evidence.schema_ok = true;
            return evidence;
        };
        let mut evidence = QuotaEvidence::parsed(
            if remaining <= 0.0 {
                QuotaStatus::Zero
            } else {
                QuotaStatus::Has
            },
            "percentage",
            "",
        );
        evidence.remaining = Some(remaining);
        evidence.unit = "PERCENT".to_owned();
        return evidence;
    }

    if name == "minimax" {
        let raw = first_path(payload, &["model_remains", "data.remains", "remains"]);
        match raw {
            Some(Value::Array(items)) => {
                if items.is_empty() {
                    return QuotaEvidence::query_failed("empty_plan_remains");
                }
                return QuotaEvidence::parsed(
                    QuotaStatus::Has,
                    "plan_window",
                    "plan_remains_present",
                );
            }
            Some(value) => {
                let Some(remaining) = as_number(Some(value)) else {
                    return QuotaEvidence::query_failed("unparsable_plan_remains");
                };
                let mut evidence =
                    QuotaEvidence::parsed(balance_status(remaining), "plan_window", "");
                evidence.remaining = Some(remaining);
                return evidence;
            }
            None => return QuotaEvidence::query_failed("missing_plan_remains"),
        }
    }

    if !quota_kind.is_empty() {
        let mut evidence = QuotaEvidence::query_failed("unsupported_schema");
        evidence.kind = quota_kind.to_owned();
        return evidence;
    }
    QuotaEvidence::not_applicable("no_known_schema")
}

/// Build the headers for a quota request.
///
/// Python's `_auth_headers(..., quota=True)` uses `quota_auth` when present and
/// otherwise falls back to the provider's normal scheme. The override replaces
/// the normal auth header set rather than adding to it.
#[must_use]
pub fn quota_headers(
    route: &RouteSpec,
    source: &QuotaSource,
    api_key: &str,
    extra_headers: &Headers,
) -> Headers {
    let mut headers = if source.auth.trim().is_empty() {
        auth_headers(route, api_key)
    } else {
        let mut headers = Headers::new();
        headers.insert("Accept".to_owned(), "application/json".to_owned());
        headers.insert("User-Agent".to_owned(), USER_AGENT.to_owned());
        if !api_key.is_empty() {
            match source.auth.trim().to_ascii_lowercase().as_str() {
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
        if route.provider_id == "anthropic" {
            headers.insert("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned());
        }
        headers
    };
    for (name, value) in extra_headers {
        headers.insert(name.clone(), value.clone());
    }
    headers
}

/// Build one quota request from its declared source.
#[must_use]
pub fn quota_request(
    route: &RouteSpec,
    source: &QuotaSource,
    api_key: &str,
    extra_headers: &Headers,
    timeout: std::time::Duration,
) -> Option<HttpRequest> {
    let url = source.url.trim();
    if url.is_empty() {
        return None;
    }
    let method = if source.method.eq_ignore_ascii_case("post") {
        HttpMethod::Post
    } else {
        HttpMethod::Get
    };
    let mut request = HttpRequest::new(method, url, timeout);
    request.headers = quota_headers(route, source, api_key, extra_headers);
    if !source.body.is_empty() {
        request.body = Some(source.body.as_bytes().to_vec());
    }
    Some(request)
}

/// Execute one quota request and classify it.
///
/// A quota/account route can produce `VALID`, `VALID_NO_QUOTA`,
/// `RATE_LIMITED`, or `UNKNOWN`; it can never produce `INVALID`/`FORBIDDEN`.
pub fn probe_quota<T: Transport + ?Sized>(
    transport: &T,
    route: &RouteSpec,
    source: &QuotaSource,
    provider: &str,
    api_key: &str,
    extra_headers: &Headers,
    timeout: std::time::Duration,
) -> QuotaProbeResult {
    let Some(request) = quota_request(route, source, api_key, extra_headers, timeout) else {
        return QuotaProbeResult::no_endpoint(provider);
    };
    match transport.execute(&request) {
        Ok(response) => {
            assess_quota_response(provider, source, response.status, &response.json(), "")
        }
        Err(error) => assess_quota_response(provider, source, 0, &Value::Null, &error.to_string()),
    }
}

/// Pure classification of one quota response.
///
/// This is the Rust counterpart of `validation.py::_quota_check`: business
/// errors and bare HTTP auth-shaped rejections are neutralised into failed
/// quota reads so the caller always falls through to model probes.
#[must_use]
pub fn assess_quota_response(
    provider: &str,
    source: &QuotaSource,
    status_code: u16,
    payload: &Value,
    transport_error: &str,
) -> QuotaProbeResult {
    let endpoint = source.url.trim().to_owned();
    let mut error = transport_error.trim().to_owned();
    if error.is_empty() && !(200..300).contains(&status_code) {
        error = response_error_text(payload);
    }
    let business = if (200..300).contains(&status_code) {
        business_error(payload)
    } else {
        String::new()
    };
    let mut status;
    let mut quota_status = QuotaStatus::QueryFailed;
    let mut auth_status;
    let capability_status;
    let mut evidence = None;

    if !business.is_empty() {
        error.clone_from(&business);
        match business_status(&business) {
            BusinessStatus::ValidNoQuota => {
                status = QuotaProbeStatus::ValidNoQuota;
                quota_status = QuotaStatus::Exhausted;
                auth_status = AuthStatus::Valid;
                capability_status = CapabilityStatus::Restricted;
            }
            BusinessStatus::RateLimited => {
                status = QuotaProbeStatus::RateLimited;
                auth_status = AuthStatus::Unchecked;
                capability_status = CapabilityStatus::Unproven;
            }
            BusinessStatus::Invalid => {
                status = QuotaProbeStatus::Unknown;
                auth_status = AuthStatus::Unchecked;
                capability_status = CapabilityStatus::Unproven;
            }
            BusinessStatus::Unknown => {
                status = QuotaProbeStatus::Unknown;
                auth_status = AuthStatus::Unchecked;
                capability_status = CapabilityStatus::Unproven;
            }
        }
    } else if (200..300).contains(&status_code) {
        status = QuotaProbeStatus::Valid;
        auth_status = AuthStatus::Valid;
        if source.fields.is_empty() {
            quota_status = QuotaStatus::NotApplicable;
            capability_status = CapabilityStatus::NotApplicable;
        } else {
            let parsed = normalize_quota_payload(payload, provider, &source.kind);
            if parsed.schema_ok {
                quota_status = parsed.status;
                capability_status = CapabilityStatus::Ok;
                evidence = Some(parsed);
            } else {
                status = QuotaProbeStatus::Unknown;
                auth_status = AuthStatus::Unchecked;
                capability_status = CapabilityStatus::Unproven;
                quota_status = QuotaStatus::QueryFailed;
                error = format!("quota schema mismatch: {}", parsed.reason);
            }
        }
    } else {
        match classify_status(status_code, &error) {
            ProbeVerdict::RateLimited => {
                status = QuotaProbeStatus::RateLimited;
            }
            ProbeVerdict::Invalid | ProbeVerdict::Forbidden => {
                // A quota route is not a credential surface. Keep the HTTP
                // evidence, but never let it convict the key.
                status = QuotaProbeStatus::Unknown;
            }
            _ => {
                status = QuotaProbeStatus::Unknown;
            }
        }
        auth_status = AuthStatus::Unchecked;
        capability_status = CapabilityStatus::Unproven;
        if error.is_empty() && status_code > 0 {
            error = format!("quota endpoint returned http {status_code}");
        }
    }

    if status != QuotaProbeStatus::Valid
        && status != QuotaProbeStatus::ValidNoQuota
        && quota_status != QuotaStatus::QueryFailed
    {
        quota_status = QuotaStatus::QueryFailed;
    }
    let quota_schema_ok = evidence.as_ref().is_some_and(|item| item.schema_ok);
    let attempt = ProbeOutcome {
        status_code,
        stage: "quota".to_owned(),
        method: source.method.to_uppercase(),
        url: endpoint.clone(),
        auth: source.auth.clone(),
        page: 0,
        status_text: http_status_text(status_code).to_owned(),
        status: status.as_str().to_owned(),
        latency_ms: 0,
        response: truncate_payload(payload),
        provider: provider.to_owned(),
        error: error.clone(),
        response_ok: status == QuotaProbeStatus::Valid,
        quota_endpoint: true,
        quota_schema_ok,
        auth_protected: true,
        ..ProbeOutcome::default()
    };
    QuotaProbeResult {
        status,
        quota_status,
        auth_status,
        capability_status,
        http_status: status_code,
        endpoint,
        error,
        evidence,
        attempt: Some(attempt),
    }
}

/// Python `validation.py::_attach_quota_failure`.
///
/// A model request may prove the key while the quota read failed. Copy the
/// failed quota state onto the successful model result so an empty
/// `quota_status` cannot later be defaulted to `QUOTA_NOT_APPLICABLE`.
pub fn attach_quota_failure(
    result: &mut crate::model_discovery::ModelProbeResult,
    quota: Option<&QuotaProbeResult>,
) {
    let Some(quota) = quota.filter(|quota| quota.quota_status == QuotaStatus::QueryFailed) else {
        return;
    };
    result.quota_status = QuotaStatus::QueryFailed;
    let quota_error = quota.error.trim();
    if quota_error.is_empty() {
        return;
    }
    let current = result.error.trim();
    result.error = if current.is_empty() {
        format!("quota error: {quota_error}")
    } else {
        format!("{current}; quota error: {quota_error}")
    };
    result.error = result.error.chars().take(500).collect();
}

fn response_error_text(payload: &Value) -> String {
    if let Some(error) = payload.get("error").filter(|value| !value.is_null()) {
        return match error {
            Value::String(value) => value.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
    }
    payload
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn truncate_payload(payload: &Value) -> String {
    serde_json::to_string(payload)
        .unwrap_or_default()
        .chars()
        .take(4_000)
        .collect()
}

/// Quota fields after resolving a new read against existing evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaUpdate {
    /// Resolved quota status.
    pub status: QuotaStatus,
    /// Quota kind.
    pub kind: String,
    /// Resolved limit.
    pub limit: Option<f64>,
    /// Resolved used amount.
    pub used: Option<f64>,
    /// Resolved remaining amount.
    pub remaining: Option<f64>,
    /// Currency.
    pub currency: String,
    /// Unit.
    pub unit: String,
    /// Whether the previous evidence was preserved.
    pub preserved: bool,
    /// Stable reason string.
    pub reason: String,
}

impl QuotaUpdate {
    /// Copy one evidence value into an update.
    #[must_use]
    pub fn from_evidence(evidence: &QuotaEvidence) -> Self {
        Self {
            status: evidence.status,
            kind: evidence.kind.clone(),
            limit: evidence.limit,
            used: evidence.used,
            remaining: evidence.remaining,
            currency: evidence.currency.clone(),
            unit: evidence.unit.clone(),
            preserved: false,
            reason: evidence.reason.clone(),
        }
    }

    /// The resolved status is a failed query.
    pub fn failed(&self) -> bool {
        self.status == QuotaStatus::QueryFailed
    }

    /// Any proved quota amount is present.
    pub fn has_amount(&self) -> bool {
        self.limit.is_some() || self.used.is_some() || self.remaining.is_some()
    }
}

fn existing_is_usable(existing: &QuotaEvidence) -> bool {
    existing.status == QuotaStatus::Has
        && (existing.limit.is_some() || existing.used.is_some() || existing.remaining.is_some())
}

/// Resolve a quota read against previously persisted quota evidence.
///
/// Port of `services/validation_results.py::resolve_quota_update`: when the new
/// result carries no quota surface (`incoming == None`) but the previous row
/// proved `QUOTA_HAS` with a usable amount, keep the previous values instead of
/// blanking them. Every branch is quota-only; authentication is never an input.
pub fn resolve_quota_update(
    existing: Option<&QuotaEvidence>,
    incoming: Option<&QuotaEvidence>,
) -> QuotaUpdate {
    let incoming_missing = incoming.is_none_or(QuotaEvidence::is_no_quota_endpoint);
    if incoming_missing {
        if let Some(existing) = existing
            && existing_is_usable(existing)
        {
            let mut update = QuotaUpdate::from_evidence(existing);
            update.preserved = true;
            return update;
        }
        return QuotaUpdate {
            status: QuotaStatus::NotApplicable,
            kind: String::new(),
            limit: None,
            used: None,
            remaining: None,
            currency: String::new(),
            unit: String::new(),
            preserved: false,
            reason: "no_quota_endpoint".to_owned(),
        };
    }
    let incoming = incoming.expect("incoming was checked above");
    QuotaUpdate::from_evidence(incoming)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deepseek_balance_infos_sum_and_exhaustion() {
        let payload = json!({
            "is_available": true,
            "balance_infos": [
                {"currency": "CNY", "total_balance": "12.5"},
                {"currency": "USD", "total_balance": "2.5"}
            ]
        });
        let evidence = normalize_quota_payload(&payload, "deepseek", "");
        assert_eq!(evidence.status, QuotaStatus::Has);
        assert_eq!(evidence.kind, "wallet");
        assert_eq!(evidence.remaining, Some(15.0));
        assert!(evidence.schema_ok);

        let exhausted = json!({
            "is_available": false,
            "balance_infos": [{"total_balance": "0"}]
        });
        assert_eq!(
            normalize_quota_payload(&exhausted, "deepseek", "").status,
            QuotaStatus::Exhausted
        );
    }

    #[test]
    fn siliconflow_openrouter_and_moonshot_shapes() {
        let silicon =
            normalize_quota_payload(&json!({"data": {"totalBalance": 4.5}}), "siliconflow", "");
        assert_eq!(silicon.remaining, Some(4.5));
        assert_eq!(silicon.unit, "BALANCE");

        let openrouter = normalize_quota_payload(
            &json!({"data": {"total_credits": 10.0, "total_usage": 11.0}}),
            "openrouter",
            "",
        );
        assert_eq!(openrouter.status, QuotaStatus::Zero);
        assert_eq!(openrouter.kind, "credits");
        assert_eq!(openrouter.remaining, Some(-1.0));

        let moonshot =
            normalize_quota_payload(&json!({"data": {"available_balance": "3"}}), "moonshot", "");
        assert_eq!(moonshot.remaining, Some(3.0));
        assert_eq!(moonshot.currency, "CNY");
    }

    #[test]
    fn zhipu_plan_limits_and_minimax_remains() {
        let percentage = normalize_quota_payload(
            &json!({"data": {"limits": [{"percentage": 80}, {"percentage": 25}]}}),
            "zhipu",
            "",
        );
        assert_eq!(percentage.status, QuotaStatus::Has);
        assert_eq!(percentage.remaining, Some(75.0));
        assert_eq!(percentage.unit, "PERCENT");

        let flat = normalize_quota_payload(
            &json!({"data": {"totalBalance": 0, "currency": "CNY"}}),
            "zai",
            "",
        );
        assert_eq!(flat.status, QuotaStatus::Zero);

        let remains =
            normalize_quota_payload(&json!({"model_remains": [{"remains": 1}]}), "minimax", "");
        assert_eq!(remains.status, QuotaStatus::Has);
        assert_eq!(remains.reason, "plan_remains_present");
    }

    #[test]
    fn missing_or_unknown_shapes_are_errors_not_zero() {
        assert_eq!(
            normalize_quota_payload(&json!({"foo": 1}), "unknown", "").status,
            QuotaStatus::NotApplicable
        );
        let unsupported = normalize_quota_payload(&json!({}), "unknown", "wallet");
        assert_eq!(unsupported.status, QuotaStatus::QueryFailed);
        assert_eq!(unsupported.reason, "unsupported_schema");
        assert_eq!(
            normalize_quota_payload(&json!([]), "deepseek", "").reason,
            "non_object_payload"
        );
    }

    #[test]
    fn dotted_extraction_derives_remaining() {
        let payload = json!({"data": {"limit": 100, "used": 40}});
        let fields = ["data.limit".to_owned(), "data.used".to_owned()];
        assert_eq!(
            extract_quota(&payload, &fields),
            (Some(100.0), Some(40.0), Some(60.0))
        );
    }

    #[test]
    fn explicit_null_total_balance_matches_python_key_lookup() {
        let deepseek = normalize_quota_payload(
            &json!({"balance_infos": [{"total_balance": null, "balance": 3}]}),
            "deepseek",
            "",
        );
        assert_eq!(deepseek.status, QuotaStatus::QueryFailed);
        assert_eq!(deepseek.reason, "unparsable_balance");

        let moonshot = normalize_quota_payload(
            &json!({"data": {"cash_balance": null, "available_balance": 2}}),
            "moonshot",
            "",
        );
        assert_eq!(moonshot.remaining, Some(2.0));

        let unparsable = normalize_quota_payload(
            &json!({"data": {"total_credits": 10, "total_usage": "n/a"}}),
            "openrouter",
            "",
        );
        assert_eq!(unparsable.status, QuotaStatus::QueryFailed);
        assert_eq!(unparsable.reason, "unparsable_credits");
    }

    #[test]
    fn resolve_keeps_previous_quota_when_new_probe_has_no_surface() {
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

        let no_endpoint = QuotaEvidence::no_quota_endpoint();
        let preserved = resolve_quota_update(Some(&existing), Some(&no_endpoint));
        assert!(preserved.preserved);
        assert_eq!(preserved.remaining, Some(9.0));

        let failure = QuotaEvidence::query_failed("boom");
        let update = resolve_quota_update(Some(&existing), Some(&failure));
        assert_eq!(update.status, QuotaStatus::QueryFailed);
        assert!(!update.preserved);
    }
}
