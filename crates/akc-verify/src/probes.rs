//! Probe construction and response classification for the five keyed
//! protocols (`openai_chat`, `responses`, `anthropic`, `gemini`, `decision`).
//!
//! This module is HTTP-library agnostic: callers implement [`Transport`] (the
//! production `reqwest` adapter lands with the worker in M4.5; tests use a
//! mock). Request construction is pure, so payload/header parity with
//! `verification/probes.py` and `validation.py::_probe_chat` is testable
//! without a socket.
//!
//! Security rule: a 2xx model list is **not** authentication evidence, except
//! for the five account-only providers where the account endpoint is the only
//! surface a key can reach. [`classify_models_listing`] enforces this; the raw
//! `classify_http_status` still implements the baseline's generic rule so the
//! two layers stay independently testable.

use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::catalog::{Protocol, RouteSpec, url_path};
use crate::state::{
    AuthStatus, CapabilityStatus, ProbeOutcome, ProviderSemantics, QuotaStatus,
    classify_http_status,
};

/// HTTP headers in a deterministic, case-preserving map.
pub type Headers = BTreeMap<String, String>;

/// Stable user agent shared by probes and model discovery.
pub const USER_AGENT: &str = concat!("gitee-key-scan/", env!("CARGO_PKG_VERSION"));

/// Anthropic requires this header on every Messages request.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

/// The `INCOMPLETE_CREDENTIAL` diagnostic for multi-field credentials.
pub const INCOMPLETE_CREDENTIAL: &str = "INCOMPLETE_CREDENTIAL";

/// Providers for which a successful account/model endpoint is the only
/// authentication proof available (there is no model inference to probe).
pub const ACCOUNT_ONLY_PROVIDERS: [&str; 5] =
    ["huggingface", "replicate", "stability", "elevenlabs", "fal"];

/// Whether a provider is account-only per the baseline.
pub fn is_account_only(provider_id: &str) -> bool {
    ACCOUNT_ONLY_PROVIDERS.contains(&provider_id)
}

/// A provider- or transport-level verdict before public projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProbeVerdict {
    /// The request succeeded.
    #[serde(rename = "VALID")]
    Valid,
    /// Authentication succeeded, but the requested capability is restricted.
    #[serde(rename = "VALID_LIMITED")]
    ValidLimited,
    /// Authentication succeeded, but the account cannot currently spend quota.
    #[serde(rename = "VALID_NO_QUOTA")]
    ValidNoQuota,
    /// A real provider rejection proved the credential dead.
    #[serde(rename = "INVALID")]
    Invalid,
    /// The provider refused access without proving the credential dead.
    #[serde(rename = "FORBIDDEN")]
    Forbidden,
    /// The provider rate-limited the request.
    #[serde(rename = "RATE_LIMITED")]
    RateLimited,
    /// Nothing conclusive was learned.
    #[serde(rename = "UNKNOWN")]
    Unknown,
}

impl ProbeVerdict {
    /// The database / API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            ProbeVerdict::Valid => "VALID",
            ProbeVerdict::ValidLimited => "VALID_LIMITED",
            ProbeVerdict::ValidNoQuota => "VALID_NO_QUOTA",
            ProbeVerdict::Invalid => "INVALID",
            ProbeVerdict::Forbidden => "FORBIDDEN",
            ProbeVerdict::RateLimited => "RATE_LIMITED",
            ProbeVerdict::Unknown => "UNKNOWN",
        }
    }
}

impl fmt::Display for ProbeVerdict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The credential meaning of a provider's HTTP-level error string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BusinessStatus {
    /// The credential authenticated; billing/quota refused the spend.
    #[serde(rename = "VALID_NO_QUOTA")]
    ValidNoQuota,
    /// The credential authenticated; the caller must slow down.
    #[serde(rename = "RATE_LIMITED")]
    RateLimited,
    /// The provider explicitly rejected the credential.
    #[serde(rename = "INVALID")]
    Invalid,
    /// The error does not identify the credential's state.
    #[serde(rename = "UNKNOWN")]
    Unknown,
}

impl BusinessStatus {
    /// The database / API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            BusinessStatus::ValidNoQuota => "VALID_NO_QUOTA",
            BusinessStatus::RateLimited => "RATE_LIMITED",
            BusinessStatus::Invalid => "INVALID",
            BusinessStatus::Unknown => "UNKNOWN",
        }
    }
}

/// One response assessed across all three verification axes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeAssessment {
    /// Provider-facing verdict.
    pub verdict: ProbeVerdict,
    /// Authentication axis.
    pub auth_status: AuthStatus,
    /// Capability axis.
    pub capability_status: CapabilityStatus,
    /// Quota axis.
    pub quota_status: QuotaStatus,
    /// HTTP status, or zero when no response arrived.
    pub http_status: u16,
    /// Provider or transport error text.
    pub error: String,
}

impl ProbeAssessment {
    fn new(
        verdict: ProbeVerdict,
        auth_status: AuthStatus,
        capability_status: CapabilityStatus,
        quota_status: QuotaStatus,
        http_status: u16,
        error: impl Into<String>,
    ) -> Self {
        Self {
            verdict,
            auth_status,
            capability_status,
            quota_status,
            http_status,
            error: error.into(),
        }
    }
}

/// Python `validation.py::_business_error`.
///
/// Detects both explicit error envelopes and providers that signal failure in
/// `base_resp`, `success`/`ok`, or `status` while returning HTTP 200.
#[must_use]
pub fn business_error(payload: &Value) -> String {
    let Some(object) = payload.as_object() else {
        return String::new();
    };
    if let Some(base) = object.get("base_resp").and_then(Value::as_object)
        && let Some(code) = base.get("status_code")
        && !base_status_ok(code)
    {
        let message = base
            .get("status_msg")
            .map(scalar_text)
            .unwrap_or_default()
            .trim()
            .to_owned();
        return format!(
            "business {}: {}",
            scalar_text(code),
            if message.is_empty() {
                "provider error"
            } else {
                &message
            }
        );
    }
    let failed_flag = object.get("success").and_then(Value::as_bool) == Some(false)
        || object.get("ok").and_then(Value::as_bool) == Some(false);
    let status_flag = object.get("status").map(scalar_text).is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "error" | "failed" | "failure"
        )
    });
    if failed_flag || status_flag {
        let message = ["msg", "message", "error"]
            .iter()
            .find_map(|key| object.get(*key).filter(|value| json_truthy(Some(value))))
            .map(scalar_text)
            .unwrap_or_else(|| "provider reported failure".to_owned());
        return truncate_chars(&format!("business failure: {message}"), 300);
    }
    if let Some(error) = object.get("error") {
        let has_error = match error {
            Value::Object(value) => value.keys().any(|key| !key.trim().is_empty()),
            other => json_truthy(Some(other)),
        };
        if has_error && !json_truthy(object.get("data")) {
            return truncate_chars(&format!("business error: {}", scalar_text(error)), 300);
        }
    }
    String::new()
}

/// Python `validation.py::_business_status`.
///
/// Ordering is deliberate: quota/billing messages prove authentication and
/// must win over generic phrases such as `"api key"`.
#[must_use]
pub fn business_status(message: &str) -> BusinessStatus {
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
        return BusinessStatus::ValidNoQuota;
    }
    if ["rate limit", "rate_limit", "too many requests", "限流"]
        .iter()
        .any(|token| lowered.contains(token))
    {
        return BusinessStatus::RateLimited;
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
        return BusinessStatus::Invalid;
    }
    BusinessStatus::Unknown
}

/// Python `validation.py::_auth_failure_text`.
#[must_use]
pub fn auth_failure_text(value: &str) -> bool {
    let text = value.to_ascii_lowercase();
    [
        "api key not valid",
        "invalid api key",
        "invalid_api_key",
        "api_key_invalid",
        "invalid authentication",
        "authentication failed",
        "authentication fails",
        "invalid token",
        "token invalid",
        "unauthorized",
        "密钥无效",
        "无效的密钥",
        "认证失败",
        "鉴权失败",
    ]
    .iter()
    .any(|token| text.contains(token))
}

/// Python `validation.py::_quota_exhaustion_text`.
#[must_use]
pub fn quota_exhaustion_text(value: &str) -> bool {
    let text = value.to_ascii_lowercase();
    [
        "insufficient balance",
        "insufficient_quota",
        "no resource package",
        "resource package",
        "please recharge",
        "quota exhausted",
        "balance is insufficient",
        "余额不足",
        "额度不足",
        "无资源包",
        "资源包不足",
        "请充值",
    ]
    .iter()
    .any(|token| text.contains(token))
}

/// Whether a 403 says the key authenticated but cannot access this model.
#[must_use]
pub fn model_access_denied(status_code: u16, error: &str) -> bool {
    if status_code != 403 {
        return false;
    }
    let text = error.to_ascii_lowercase();
    [
        "model_access_denied",
        "no permission to access model",
        "permission denied",
    ]
    .iter()
    .any(|token| text.contains(token))
}

/// Python `validation.py::_classify` over HTTP status and error text.
#[must_use]
pub fn classify_status(status: u16, error: &str) -> ProbeVerdict {
    if (200..300).contains(&status) {
        return ProbeVerdict::Valid;
    }
    match status {
        401 => ProbeVerdict::Invalid,
        403 => ProbeVerdict::Forbidden,
        429 => ProbeVerdict::RateLimited,
        0 => ProbeVerdict::Unknown,
        400 | 404 | 405 | 422 => {
            if auth_failure_text(error) {
                ProbeVerdict::Invalid
            } else {
                ProbeVerdict::Unknown
            }
        }
        500.. => ProbeVerdict::Unknown,
        _ => {
            if error.is_empty() {
                ProbeVerdict::Unknown
            } else {
                ProbeVerdict::Invalid
            }
        }
    }
}

/// Assess one minimal-request response using the Python validation semantics.
///
/// This function classifies an already-issued model request. A model-list 200
/// is not passed here; callers must issue the minimal request first.
#[must_use]
pub fn assess_model_response(
    status_code: u16,
    payload: &Value,
    transport_error: &str,
) -> ProbeAssessment {
    let mut error = if transport_error.trim().is_empty() {
        String::new()
    } else {
        transport_error.trim().to_owned()
    };
    if (200..300).contains(&status_code) {
        let business = business_error(payload);
        if !business.is_empty() {
            return match business_status(&business) {
                BusinessStatus::ValidNoQuota => ProbeAssessment::new(
                    ProbeVerdict::ValidNoQuota,
                    AuthStatus::Valid,
                    CapabilityStatus::Restricted,
                    QuotaStatus::Exhausted,
                    status_code,
                    business,
                ),
                BusinessStatus::RateLimited => ProbeAssessment::new(
                    ProbeVerdict::RateLimited,
                    AuthStatus::Unchecked,
                    CapabilityStatus::Unproven,
                    QuotaStatus::NotApplicable,
                    status_code,
                    business,
                ),
                BusinessStatus::Invalid => ProbeAssessment::new(
                    ProbeVerdict::Invalid,
                    AuthStatus::Invalid,
                    CapabilityStatus::Unproven,
                    QuotaStatus::NotApplicable,
                    status_code,
                    business,
                ),
                BusinessStatus::Unknown => ProbeAssessment::new(
                    ProbeVerdict::Unknown,
                    AuthStatus::Unchecked,
                    CapabilityStatus::Unproven,
                    QuotaStatus::NotApplicable,
                    status_code,
                    business,
                ),
            };
        }
        if error.is_empty() {
            return ProbeAssessment::new(
                ProbeVerdict::Valid,
                AuthStatus::Valid,
                CapabilityStatus::Ok,
                QuotaStatus::NotApplicable,
                status_code,
                "",
            );
        }
        return ProbeAssessment::new(
            ProbeVerdict::Unknown,
            AuthStatus::Unchecked,
            CapabilityStatus::Unproven,
            QuotaStatus::NotApplicable,
            status_code,
            error,
        );
    }

    if error.is_empty() {
        error = payload_error_text(payload);
    }
    if status_code == 429 && quota_exhaustion_text(&error) {
        return ProbeAssessment::new(
            ProbeVerdict::ValidNoQuota,
            AuthStatus::Valid,
            CapabilityStatus::Restricted,
            QuotaStatus::Exhausted,
            status_code,
            error,
        );
    }
    if model_access_denied(status_code, &error) {
        return ProbeAssessment::new(
            ProbeVerdict::ValidNoQuota,
            AuthStatus::Valid,
            CapabilityStatus::Restricted,
            QuotaStatus::Zero,
            status_code,
            error,
        );
    }
    let outcome = ProbeOutcome {
        status_code,
        error: error.clone(),
        ..ProbeOutcome::default()
    };
    let (auth_status, capability_status) =
        classify_http_status(&outcome, &ProviderSemantics::new());
    let quota_status = if status_code == 402 {
        QuotaStatus::Exhausted
    } else {
        QuotaStatus::NotApplicable
    };
    let verdict = match classify_status(status_code, &error) {
        ProbeVerdict::Valid => ProbeVerdict::Valid,
        ProbeVerdict::Invalid => ProbeVerdict::Invalid,
        ProbeVerdict::Forbidden => ProbeVerdict::Forbidden,
        ProbeVerdict::RateLimited => ProbeVerdict::RateLimited,
        _ => ProbeVerdict::Unknown,
    };
    ProbeAssessment::new(
        verdict,
        auth_status,
        capability_status,
        quota_status,
        status_code,
        error,
    )
}

fn base_status_ok(code: &Value) -> bool {
    match code {
        Value::Null => true,
        Value::Bool(value) => !*value,
        Value::Number(number) => matches!(number.as_i64(), Some(0 | 200)),
        Value::String(value) => value == "0" || value == "200",
        _ => false,
    }
}

fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn payload_error_text(payload: &Value) -> String {
    if let Some(object) = payload.as_object() {
        if let Some(error) = object.get("error").filter(|value| json_truthy(Some(value))) {
            return scalar_text(error);
        }
        if let Some(message) = object.get("message").and_then(Value::as_str)
            && !message.is_empty()
        {
            return message.to_owned();
        }
    }
    String::new()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// How a provider expects the API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthScheme {
    /// `Authorization: Bearer {key}`.
    Bearer,
    /// `x-api-key: {key}` (Anthropic).
    XApiKey,
    /// `xi-api-key: {key}` (ElevenLabs).
    XiApiKey,
    /// `api-key: {key}` (Azure OpenAI).
    ApiKey,
    /// `Authorization: Key {key}` (fal).
    Key,
    /// `?key={key}` query parameter (Google AI).
    Query,
    /// AWS SigV4; not supported by this HTTP adapter.
    SigV4,
}

/// The baseline `ProviderSpec.auth` value for a provider.
pub fn auth_scheme_for_provider(provider_id: &str) -> AuthScheme {
    match provider_id {
        "anthropic" => AuthScheme::XApiKey,
        "google_ai" => AuthScheme::Query,
        "elevenlabs" => AuthScheme::XiApiKey,
        "fal" => AuthScheme::Key,
        "azure_openai" => AuthScheme::ApiKey,
        "aws_bedrock" => AuthScheme::SigV4,
        _ => AuthScheme::Bearer,
    }
}

/// HTTP method used by probe requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    /// GET.
    Get,
    /// POST.
    Post,
}

impl HttpMethod {
    /// The wire method name.
    pub const fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
        }
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One HTTP request produced by a probe or model discovery.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// Request method.
    pub method: HttpMethod,
    /// Absolute URL (may contain the API key for `Query` auth; never log it raw).
    pub url: String,
    /// Request headers.
    pub headers: Headers,
    /// Request body, if any.
    pub body: Option<Vec<u8>>,
    /// Per-request timeout.
    pub timeout: Duration,
}

impl HttpRequest {
    /// Build an empty request.
    #[must_use]
    pub fn new(method: HttpMethod, url: impl Into<String>, timeout: Duration) -> Self {
        Self {
            method,
            url: url.into(),
            headers: Headers::new(),
            body: None,
            timeout,
        }
    }

    /// Add one header.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Attach a raw body.
    #[must_use]
    pub fn with_body(mut self, body: Vec<u8>) -> Self {
        self.body = Some(body);
        self
    }
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut redacted = BTreeMap::new();
        for (name, value) in &self.headers {
            let key = name.to_ascii_lowercase();
            let value = if matches!(
                key.as_str(),
                "authorization" | "x-api-key" | "xi-api-key" | "api-key"
            ) {
                "***"
            } else {
                value.as_str()
            };
            redacted.insert(name.clone(), value.to_owned());
        }
        formatter
            .debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &redacted)
            .field("body", &self.body.as_ref().map(|body| body.len()))
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// One HTTP response returned by a [`Transport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers.
    pub headers: Headers,
    /// Raw response body.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Decode the body as UTF-8 (lossy).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// Parse the body as JSON; `Null` when it is not valid JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// Whether the status is 2xx.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Transport failure. `status_code == 0` outcomes use these messages.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// DNS/connect/TLS failure.
    #[error("network error: {0}")]
    Network(String),
    /// Request budget expired.
    #[error("request timed out")]
    Timeout,
    /// Any other transport failure.
    #[error("transport error: {0}")]
    Other(String),
}

/// HTTP transport abstraction.
///
/// The production `reqwest` adapter belongs to the worker task; keeping this
/// trait synchronous means the pure engine and its tests need no async runtime.
pub trait Transport: Send + Sync {
    /// Send one request and return the raw response.
    ///
    /// # Errors
    ///
    /// Returns [`TransportError`] when no HTTP response was received.
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;
}

/// A request could not be built into a probe.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// A `multi_field` route has no keyed endpoint.
    #[error("{INCOMPLETE_CREDENTIAL}: route {provider} needs extra credential fields")]
    IncompleteCredential {
        /// Provider id.
        provider: String,
    },
    /// A keyed route somehow has no `base_url`.
    #[error("route {provider} has no base URL")]
    NoEndpoint {
        /// Provider id.
        provider: String,
    },
    /// No model could be selected for a protocol that needs one.
    #[error("protocol {0} requires a model id")]
    MissingModel(Protocol),
    /// The payload could not be serialised.
    #[error("probe payload could not be encoded: {0}")]
    Serialize(String),
}

impl ProbeError {
    /// Stable diagnostic code for this error, when one exists.
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            ProbeError::IncompleteCredential { .. } => Some(INCOMPLETE_CREDENTIAL),
            _ => None,
        }
    }
}

/// Build the auth headers for one route.
///
/// The provider's own scheme is used (never protocol-based guessing), matching
/// `_auth_headers`: a relay exposing Anthropic-shaped URLs still authenticates
/// with `Authorization: Bearer`, while only provider `anthropic` gets
/// `x-api-key` plus `anthropic-version`.
pub fn auth_headers(route: &RouteSpec, api_key: &str) -> Headers {
    let mut headers = Headers::new();
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    headers.insert("User-Agent".to_owned(), USER_AGENT.to_owned());
    if !api_key.is_empty() {
        match auth_scheme_for_provider(&route.provider_id) {
            AuthScheme::Bearer => {
                headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
            }
            AuthScheme::XApiKey => {
                headers.insert("x-api-key".to_owned(), api_key.to_owned());
            }
            AuthScheme::XiApiKey => {
                headers.insert("xi-api-key".to_owned(), api_key.to_owned());
            }
            AuthScheme::ApiKey => {
                headers.insert("api-key".to_owned(), api_key.to_owned());
            }
            AuthScheme::Key => {
                headers.insert("Authorization".to_owned(), format!("Key {api_key}"));
            }
            AuthScheme::Query | AuthScheme::SigV4 => {}
        }
    }
    if route.provider_id == "anthropic" {
        headers.insert("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned());
    }
    headers
}

/// Resolve the protocol that actually describes the endpoint shape.
///
/// The frozen catalog maps a provider's `chat_url` to `openai_chat` even when
/// that URL is Anthropic's `/v1/messages` (provider `anthropic`). Python's
/// `_protocol_targets` re-classifies that URL as `anthropic`; this function
/// does the same so the request body matches the endpoint.
pub fn effective_protocol(route: &RouteSpec) -> Protocol {
    if route.protocol == Protocol::OpenAiChat {
        let path = url_path(&route.base_url)
            .trim_end_matches('/')
            .to_ascii_lowercase();
        if path.ends_with("/messages") {
            return Protocol::Anthropic;
        }
        if path.contains(":generatecontent") {
            return Protocol::Gemini;
        }
    }
    route.protocol
}

/// The minimal request body for one protocol, exactly as `probes.py` builds it.
///
/// Returns `None` for `multi_field`.
#[must_use]
pub fn probe_payload(protocol: Protocol, model: &str) -> Option<Value> {
    match protocol {
        Protocol::MultiField => None,
        Protocol::Anthropic => Some(serde_json::json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "Hi"}],
        })),
        Protocol::Responses => Some(serde_json::json!({
            "model": model,
            "input": "Hi",
            "max_output_tokens": 1,
        })),
        Protocol::Gemini => Some(serde_json::json!({
            "contents": [{"parts": [{"text": "Hi"}]}],
            "generationConfig": {"maxOutputTokens": 1},
        })),
        Protocol::OpenAiChat | Protocol::Decision => Some(serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "Hi"}],
            "max_tokens": 1,
        })),
    }
}

fn append_query(url: &str, name: &str, value: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}{name}={value}")
}

/// Return the URL and a redacted display URL for query-key protocols.
fn query_key_url(url: &str, api_key: &str) -> (String, String) {
    if url.contains("key=") {
        return (url.to_owned(), redact_query_key(url));
    }
    (
        append_query(url, "key", api_key),
        append_query(url, "key", "***"),
    )
}

fn redact_query_key(url: &str) -> String {
    let mut output = String::with_capacity(url.len());
    let mut rest = url;
    while let Some(index) = rest.find("key=") {
        output.push_str(&rest[..index + 4]);
        output.push_str("***");
        let after = &rest[index + 4..];
        let end = after.find('&').unwrap_or(after.len());
        rest = &after[end..];
    }
    output.push_str(rest);
    output
}

/// Build the authenticated probe request for a route.
///
/// # Errors
///
/// Returns [`ProbeError::IncompleteCredential`] for a `multi_field` route,
/// [`ProbeError::NoEndpoint`] when a keyed route has no `base_url`, and
/// [`ProbeError::MissingModel`] when no model id is available.
pub fn probe_request(
    route: &RouteSpec,
    api_key: &str,
    model: &str,
    timeout: Duration,
) -> Result<HttpRequest, ProbeError> {
    if route.is_multi_field() {
        return Err(ProbeError::IncompleteCredential {
            provider: route.provider_id.clone(),
        });
    }
    if route.base_url.is_empty() {
        return Err(ProbeError::NoEndpoint {
            provider: route.provider_id.clone(),
        });
    }
    let protocol = effective_protocol(route);
    if model.is_empty() {
        return Err(ProbeError::MissingModel(protocol));
    }
    let payload =
        probe_payload(protocol, model).ok_or_else(|| ProbeError::IncompleteCredential {
            provider: route.provider_id.clone(),
        })?;
    let mut headers = auth_headers(route, api_key);
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());
    let (url, _display) = if protocol == Protocol::Gemini || route.provider_id == "google_ai" {
        query_key_url(&route.base_url, api_key)
    } else {
        (route.base_url.clone(), route.base_url.clone())
    };
    let body =
        serde_json::to_vec(&payload).map_err(|error| ProbeError::Serialize(error.to_string()))?;
    let mut request = HttpRequest::new(HttpMethod::Post, url, timeout);
    request.headers = headers;
    request.body = Some(body);
    Ok(request)
}

/// A display URL with the query key redacted.
#[must_use]
pub fn display_url(route: &RouteSpec, api_key: &str) -> String {
    if route.provider_id == "google_ai" || effective_protocol(route) == Protocol::Gemini {
        query_key_url(&route.base_url, api_key).1
    } else {
        route.base_url.clone()
    }
}

fn json_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(values)) => !values.is_empty(),
        Some(Value::Object(values)) => !values.is_empty(),
    }
}

/// Classify a non-model-list probe response into a [`ProbeOutcome`].
///
/// `transport_error` is the message returned by [`Transport`] when no response
/// arrived; an empty string means a response did arrive.
#[must_use]
pub fn classify_probe_response(
    status_code: u16,
    payload: &Value,
    transport_error: &str,
    provider: &str,
    model: &str,
) -> ProbeOutcome {
    let mut error = transport_error.trim().to_owned();
    let mut response_ok = false;
    if (200..300).contains(&status_code) {
        let business = business_error(payload);
        if !business.is_empty() {
            error = business;
        } else {
            response_ok = true;
        }
    }
    if error.is_empty()
        && let Some(message) = payload.get("message").and_then(Value::as_str)
        && !message.is_empty()
    {
        error = message.to_owned();
    }
    if error.is_empty() {
        error = payload_error_text(payload);
    }
    ProbeOutcome {
        status_code,
        provider: provider.to_owned(),
        model: model.to_owned(),
        error,
        response_ok,
        ..ProbeOutcome::default()
    }
}

/// Classify a model-list response without treating a bare 200 as auth evidence.
///
/// The account-only exception is intentional: HuggingFace's `whoami-v2`,
/// ElevenLabs' character limits and fal/stability/replicate account endpoints
/// are the only surfaces those keys can reach, so a successful authenticated
/// read *is* the proof. For every other provider the caller must still run a
/// model probe; a listing 200 returns `AUTH_UNCHECKED`.
pub fn classify_models_listing(
    provider: &str,
    models_unauthenticated: bool,
    status_code: u16,
    payload: &Value,
    transport_error: &str,
    semantics: &ProviderSemantics,
) -> (AuthStatus, CapabilityStatus) {
    let outcome = classify_probe_response(status_code, payload, transport_error, provider, "");
    if (200..300).contains(&status_code) && outcome.response_ok {
        if models_unauthenticated {
            return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
        }
        if is_account_only(provider) {
            return (AuthStatus::Valid, CapabilityStatus::Ok);
        }
        return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
    }
    let outcome = ProbeOutcome {
        models_endpoint: true,
        models_unauthenticated,
        account_only: is_account_only(provider),
        ..outcome
    };
    classify_http_status(&outcome, semantics)
}

/// [`classify_models_listing`] with no provider semantics.
pub fn classify_models_listing_default(
    provider: &str,
    models_unauthenticated: bool,
    status_code: u16,
    payload: &Value,
    transport_error: &str,
) -> (AuthStatus, CapabilityStatus) {
    classify_models_listing(
        provider,
        models_unauthenticated,
        status_code,
        payload,
        transport_error,
        &ProviderSemantics::new(),
    )
}

/// Whether probes are allowed in one of the baseline modes.
pub fn probe_allowed(_models_unauthenticated: bool, mode: &str) -> bool {
    !matches!(mode, "off" | "readonly")
}

/// Execute one probe request through a [`Transport`] and classify the result.
pub fn execute_probe<T: Transport + ?Sized>(
    transport: &T,
    request: &HttpRequest,
    provider: &str,
    model: &str,
) -> ProbeOutcome {
    let started = std::time::Instant::now();
    let mut outcome = match transport.execute(request) {
        Ok(response) => {
            let mut outcome =
                classify_probe_response(response.status, &response.json(), "", provider, model);
            outcome.response = truncate_chars(&response.text(), 4_000);
            outcome
        }
        Err(error) => ProbeOutcome::new(0)
            .with_provider(provider)
            .with_model(model)
            .with_error(error.to_string()),
    };
    outcome.stage = "model_probe".to_owned();
    outcome.method = match request.method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
    }
    .to_owned();
    outcome.url = redact_query_key(&request.url);
    outcome.status_text = http_status_text(outcome.status_code).to_owned();
    outcome.status = classify_status(outcome.status_code, &outcome.error)
        .as_str()
        .to_owned();
    if outcome.response.is_empty() && !outcome.error.is_empty() {
        outcome.response.clone_from(&outcome.error);
    }
    outcome.latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
    outcome
}

/// Human-readable HTTP reason phrase used in validation attempt details.
#[must_use]
pub fn http_status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::RouteOrigin;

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

    #[test]
    fn five_protocol_payloads_match_the_baseline() {
        assert_eq!(
            probe_payload(Protocol::Anthropic, "claude").unwrap(),
            serde_json::json!({
                "model": "claude",
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "Hi"}],
            })
        );
        assert_eq!(
            probe_payload(Protocol::Responses, "gpt").unwrap(),
            serde_json::json!({
                "model": "gpt",
                "input": "Hi",
                "max_output_tokens": 1,
            })
        );
        assert_eq!(
            probe_payload(Protocol::Gemini, "gemini").unwrap()["generationConfig"]["maxOutputTokens"],
            serde_json::json!(1)
        );
        assert_eq!(
            probe_payload(Protocol::OpenAiChat, "gpt").unwrap()["max_tokens"],
            serde_json::json!(1)
        );
        assert_eq!(
            probe_payload(Protocol::Decision, "m").unwrap()["model"],
            serde_json::json!("m")
        );
        assert_eq!(probe_payload(Protocol::MultiField, "m"), None);
    }

    #[test]
    fn auth_headers_follow_provider_scheme() {
        let bearer = auth_headers(
            &route(
                "openai",
                Protocol::OpenAiChat,
                "https://api.openai.com/v1/chat/completions",
            ),
            "sk-x",
        );
        assert_eq!(
            bearer.get("Authorization").map(String::as_str),
            Some("Bearer sk-x")
        );
        assert!(!bearer.contains_key("anthropic-version"));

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

        assert_eq!(auth_scheme_for_provider("google_ai"), AuthScheme::Query);
        assert_eq!(auth_scheme_for_provider("fal"), AuthScheme::Key);
        assert_eq!(auth_scheme_for_provider("azure_openai"), AuthScheme::ApiKey);
        assert_eq!(auth_scheme_for_provider("aws_bedrock"), AuthScheme::SigV4);
    }

    #[test]
    fn anthropic_messages_url_gets_anthropic_body_even_under_openai_chat() {
        let route = route(
            "anthropic",
            Protocol::OpenAiChat,
            "https://api.anthropic.com/v1/messages",
        );
        assert_eq!(effective_protocol(&route), Protocol::Anthropic);
        let request = probe_request(&route, "key", "claude", Duration::from_secs(6)).unwrap();
        assert_eq!(request.method, HttpMethod::Post);
        let body: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        assert_eq!(body["max_tokens"], serde_json::json!(1));
        assert_eq!(request.url, "https://api.anthropic.com/v1/messages");
    }

    #[test]
    fn gemini_uses_query_key_and_redacts_it() {
        let route = route(
            "google_ai",
            Protocol::Gemini,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-pro:generateContent",
        );
        let request =
            probe_request(&route, "secret", "gemini-pro", Duration::from_secs(6)).unwrap();
        assert!(request.url.contains("key=secret"));
        assert!(!request.headers.contains_key("Authorization"));
        assert_eq!(
            display_url(&route, "secret"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-pro:generateContent?key=***"
        );
    }

    #[test]
    fn multi_field_route_is_incomplete_credential() {
        let error = probe_request(
            &route("huggingface", Protocol::MultiField, ""),
            "key",
            "model",
            Duration::from_secs(6),
        )
        .unwrap_err();
        assert_eq!(error.code(), Some(INCOMPLETE_CREDENTIAL));
    }

    #[test]
    fn models_200_is_not_auth_evidence_except_account_only() {
        let payload = serde_json::json!({"data": [{"id": "gpt-4"}]});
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
    fn error_envelopes_are_not_success() {
        let outcome = classify_probe_response(
            200,
            &serde_json::json!({"error": {"message": "bad key"}}),
            "",
            "openai",
            "gpt",
        );
        assert!(!outcome.response_ok);
        assert!(outcome.error.contains("bad key"));
    }
}
