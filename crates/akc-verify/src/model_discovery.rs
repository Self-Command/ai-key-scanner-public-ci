//! Model discovery: defensive parsing, a two-tier TTL cache, single-flight
//! de-duplication and the probe limits from the worker configuration.
//!
//! Ported from `verification/model_discovery.py`, `verification/model_cache.py`
//! and the pagination/model-priority helpers in `validation.py` (`bab5024`),
//! with two deliberate changes:
//!
//! * the authenticated cache key uses the credential fingerprint, never the raw
//!   API key, so a cache key can be logged safely;
//! * public model listings (`models_unauthenticated`) are keyed by
//!   `(provider, url)` and shared across credentials, while authenticated
//!   listings stay per-credential (DESIGN §5.4 "两档缓存").
//!
//! There is no static fallback model list. An empty or failed discovery is
//! recorded with its error and produces an empty `ModelCatalog`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::catalog::{RouteSpec, url_path};
use crate::probes::{
    ANTHROPIC_VERSION, AuthScheme, Headers, HttpMethod, HttpRequest, ProbeAssessment, ProbeVerdict,
    Transport, USER_AGENT, assess_model_response, auth_failure_text, auth_headers,
    auth_scheme_for_provider, business_error, business_status, classify_status, http_status_text,
    is_account_only, probe_request, quota_exhaustion_text,
};
use crate::state::{AuthStatus, CapabilityStatus, ProbeOutcome, QuotaStatus};

/// Model-list page size used when following `last_id` pagination.
pub const MODEL_LIST_PAGE_LIMIT: usize = 1000;
/// Hard page limit before discovery stops with an error.
pub const MODEL_LIST_MAX_PAGES: usize = 20;
/// Default model catalog TTL (one hour).
pub const DEFAULT_MODEL_CACHE_TTL: Duration = Duration::from_secs(3600);
/// Default cap on models actually probed for one credential.
pub const MODEL_DISCOVERY_MAX_MODELS: usize = 50;
/// Upper clamp for [`MODEL_DISCOVERY_MAX_MODELS`]-style configuration.
pub const MODEL_DISCOVERY_MAX_MODELS_CAP: usize = 500;
/// Default worker concurrency for model probes.
pub const MODEL_DISCOVERY_CONCURRENCY: usize = 8;
/// Hard clamp for model-probe concurrency.
pub const MODEL_DISCOVERY_CONCURRENCY_CAP: usize = 32;

/// Authentication variants attempted for a model list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelAuthMode {
    /// The provider's native scheme.
    #[serde(rename = "provider")]
    Provider,
    /// Send both `Authorization` and `x-api-key`; some relays require this.
    #[serde(rename = "both")]
    Both,
    /// `x-api-key` only.
    #[serde(rename = "x-api-key")]
    XApiKey,
    /// `Authorization: Bearer`.
    #[serde(rename = "bearer")]
    Bearer,
}

impl ModelAuthMode {
    /// The diagnostic label.
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelAuthMode::Provider => "provider",
            ModelAuthMode::Both => "both",
            ModelAuthMode::XApiKey => "x-api-key",
            ModelAuthMode::Bearer => "bearer",
        }
    }
}

/// Python `validation.py::_model_auth_modes`.
#[must_use]
pub fn model_auth_modes(route: &RouteSpec) -> Vec<ModelAuthMode> {
    if auth_scheme_for_provider(&route.provider_id) == AuthScheme::Query {
        return vec![ModelAuthMode::Provider];
    }
    let native = match auth_scheme_for_provider(&route.provider_id) {
        AuthScheme::Bearer => "bearer",
        AuthScheme::XApiKey => "x-api-key",
        AuthScheme::XiApiKey => "xi-api-key",
        AuthScheme::ApiKey => "api-key",
        AuthScheme::Key => "key",
        AuthScheme::Query => "query",
        AuthScheme::SigV4 => "sigv4",
    };
    let mut modes = vec![ModelAuthMode::Provider];
    for mode in [
        ModelAuthMode::Both,
        ModelAuthMode::XApiKey,
        ModelAuthMode::Bearer,
    ] {
        if mode.as_str() != native {
            modes.push(mode);
        }
    }
    modes
}

/// Whether `"both"` authentication itself was refused by the provider.
#[must_use]
pub fn both_auth_refused(status_code: u16, body: &str) -> bool {
    if status_code != 401 {
        return false;
    }
    let text = body.to_ascii_lowercase();
    if !text.contains("x-api-key") || !text.contains("authorization") {
        return false;
    }
    [
        "同时",
        "并存",
        "共存",
        "只能使用一个",
        "只能选择一个",
        "只能有一个",
        "cannot both",
        "can't both",
        "can not both",
        "cannot be both",
        "not both",
        "together",
        "at the same time",
        "simultaneous",
        "mutually exclusive",
        "only one of",
        "only one auth",
        "only one header",
        "both present",
        "both be present",
        "both provided",
        "both be provided",
    ]
    .iter()
    .any(|token| text.contains(token))
}

/// Where a model list came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelSourceKind {
    /// Public listing that needs no credential.
    #[serde(rename = "public_models")]
    PublicModels,
    /// Listing that requires the credential and can prove authentication.
    #[serde(rename = "authenticated_models")]
    AuthenticatedModels,
    /// The provider only exposes an account surface; no model list exists.
    #[serde(rename = "account_only")]
    AccountOnly,
}

impl ModelSourceKind {
    /// The string stored in the catalog payload.
    pub const fn as_str(self) -> &'static str {
        match self {
            ModelSourceKind::PublicModels => "public_models",
            ModelSourceKind::AuthenticatedModels => "authenticated_models",
            ModelSourceKind::AccountOnly => "account_only",
        }
    }
}

/// One parsed model list plus its cache metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCatalog {
    /// Usable, de-duplicated model ids in first-seen order.
    pub models: Vec<String>,
    /// Where the list came from.
    pub source_kind: ModelSourceKind,
    /// The endpoint that produced it.
    pub models_source: String,
    /// Number of raw rows seen (including rows rejected by the parser).
    pub raw_count: usize,
    /// Number of usable model ids.
    pub usable_count: usize,
    /// Fetch time (UTC).
    pub fetched_at: DateTime<Utc>,
    /// Cache expiry (UTC).
    pub expires_at: DateTime<Utc>,
    /// Whether a credential was accepted by an authenticated listing.
    pub auth_proven: bool,
    /// Parse/HTTP error; empty on a clean non-empty result.
    pub error: String,
    /// Last HTTP status observed (0 when no response arrived).
    pub http_status: u16,
    /// Every model-list request made while producing this catalog.
    #[serde(default)]
    pub attempts: Vec<crate::state::ProbeOutcome>,
}

impl ModelCatalog {
    /// Whether this catalog is expired at `now`.
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }

    /// `fetched_at` in the repository's 0.3.0-compatible RFC3339 form.
    pub fn fetched_at_rfc3339(&self) -> String {
        akc_core::format_rfc3339(self.fetched_at)
    }

    /// `expires_at` in the repository's 0.3.0-compatible RFC3339 form.
    pub fn expires_at_rfc3339(&self) -> String {
        akc_core::format_rfc3339(self.expires_at)
    }

    /// Whether discovery produced no usable model.
    pub fn is_empty(&self) -> bool {
        self.models.is_empty()
    }
}

/// Metadata attached to a parsed catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelCatalogMeta {
    /// Source kind.
    pub source_kind: ModelSourceKind,
    /// Source endpoint.
    pub models_source: String,
    /// Whether the credential was accepted.
    pub auth_proven: bool,
    /// HTTP status.
    pub http_status: u16,
    /// Error text.
    pub error: String,
}

impl ModelCatalogMeta {
    /// Build metadata for one source endpoint.
    #[must_use]
    pub fn new(source_kind: ModelSourceKind, models_source: impl Into<String>) -> Self {
        Self {
            source_kind,
            models_source: models_source.into(),
            auth_proven: false,
            http_status: 0,
            error: String::new(),
        }
    }

    /// Build metadata for a public listing.
    #[must_use]
    pub fn public(models_source: impl Into<String>) -> Self {
        Self::new(ModelSourceKind::PublicModels, models_source)
    }

    /// Build metadata for an authenticated listing.
    #[must_use]
    pub fn authenticated(models_source: impl Into<String>) -> Self {
        Self::new(ModelSourceKind::AuthenticatedModels, models_source)
    }

    /// Set the HTTP status.
    #[must_use]
    pub fn with_http_status(mut self, http_status: u16) -> Self {
        self.http_status = http_status;
        self
    }

    /// Set the error text.
    #[must_use]
    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = error.into();
        self
    }

    /// Set whether the credential was proven accepted.
    #[must_use]
    pub fn with_auth_proven(mut self, auth_proven: bool) -> Self {
        self.auth_proven = auth_proven;
        self
    }
}

/// One parsed model-list page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPage {
    /// Usable model ids on this page.
    pub models: Vec<String>,
    /// Raw row count on this page.
    pub raw_count: usize,
    /// Whether the provider announced another page.
    pub has_more: bool,
    /// Pagination cursor.
    pub last_id: String,
}

fn number_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn model_rows(payload: &Value) -> Vec<&Value> {
    if let Some(object) = payload.as_object() {
        for key in ["data", "models", "value", "modelSummaries"] {
            if let Some(Value::Array(rows)) = object.get(key) {
                return rows.iter().collect();
            }
        }
        return Vec::new();
    }
    match payload {
        Value::Array(rows) => rows.iter().collect(),
        _ => Vec::new(),
    }
}

fn model_id(row: &Value) -> Option<String> {
    let object = row.as_object()?;
    let mut value = object
        .get("id")
        .or_else(|| object.get("modelId"))
        .or_else(|| object.get("name"))
        .and_then(number_text)
        .unwrap_or_default();
    if value.is_empty() {
        value = ["slug", "model", "model_id", "model_name", "display_name"]
            .iter()
            .find_map(|key| object.get(*key).and_then(number_text))
            .unwrap_or_default();
    }
    let mut value = value.trim().to_owned();
    if value.is_empty() {
        return None;
    }
    if value.contains("/models/")
        && (value.starts_with("projects/")
            || value.starts_with("publishers/")
            || value.starts_with("models/"))
    {
        value = value.rsplit_once("/models/")?.1.to_owned();
    }
    if let Some(rest) = value.strip_prefix("models/") {
        value = rest.to_owned();
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        return None;
    }
    if value.chars().any(char::is_whitespace) {
        return None;
    }
    if let Some(Value::Array(methods)) = object.get("supportedGenerationMethods")
        && !methods.is_empty()
        && !methods.iter().any(|method| {
            matches!(
                method.as_str(),
                Some("generateContent") | Some("streamGenerateContent")
            )
        })
    {
        return None;
    }
    Some(value)
}

fn model_ids(rows: &[&Value]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for row in rows {
        if let Some(id) = model_id(row)
            && seen.insert(id.clone())
        {
            models.push(id);
        }
    }
    models
}

/// Parse the model rows of one payload without pagination metadata.
pub fn parse_model_ids(payload: &Value) -> Vec<String> {
    model_ids(&model_rows(payload))
}

/// Parse one page of a model list, including `has_more` / `last_id`.
#[must_use]
pub fn parse_model_page(payload: &Value) -> ModelPage {
    let (rows, has_more, last_id) = if let Some(object) = payload.as_object() {
        let data = object.get("data");
        let models = object.get("models");
        let rows = match data {
            Some(Value::Array(values)) if !values.is_empty() => values.iter().collect(),
            _ => match models {
                Some(Value::Array(values)) => values.iter().collect(),
                _ => Vec::new(),
            },
        };
        let has_more = object
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let last_id = object
            .get("last_id")
            .and_then(number_text)
            .unwrap_or_default();
        (rows, has_more, last_id)
    } else if let Value::Array(values) = payload {
        (values.iter().collect(), false, String::new())
    } else {
        (Vec::new(), false, String::new())
    };
    ModelPage {
        models: model_ids(&rows),
        raw_count: rows.len(),
        has_more,
        last_id,
    }
}

/// Parse one model-list payload into a catalog.
#[must_use]
pub fn parse_model_catalog(
    payload: &Value,
    now: DateTime<Utc>,
    ttl: Duration,
    meta: &ModelCatalogMeta,
) -> ModelCatalog {
    let rows = model_rows(payload);
    let models = model_ids(&rows);
    let ttl_seconds = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX).max(1);
    let expires_at = now + chrono::Duration::seconds(ttl_seconds);
    ModelCatalog {
        usable_count: models.len(),
        models,
        source_kind: meta.source_kind,
        models_source: meta.models_source.clone(),
        raw_count: rows.len(),
        fetched_at: now,
        expires_at,
        auth_proven: meta.auth_proven,
        error: meta.error.clone(),
        http_status: meta.http_status,
        attempts: Vec::new(),
    }
}

/// Tier of the model cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ModelCacheTier {
    /// Shared by `(provider, url)` across credentials.
    Public,
    /// Scoped to one credential fingerprint.
    Authenticated,
}

/// Key for one model-catalog cache entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelCacheKey {
    /// Provider id.
    pub provider_id: String,
    /// Model endpoint.
    pub url: String,
    /// Credential fingerprint for the authenticated tier; `None` for public.
    pub credential: Option<String>,
}

impl ModelCacheKey {
    /// Public-tier key, shared across credentials.
    #[must_use]
    pub fn public(provider_id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            url: url.into(),
            credential: None,
        }
    }

    /// Authenticated-tier key, scoped by credential fingerprint.
    #[must_use]
    pub fn authenticated(
        provider_id: impl Into<String>,
        url: impl Into<String>,
        fingerprint: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            url: url.into(),
            credential: Some(fingerprint.into()),
        }
    }

    /// Which cache tier this key belongs to.
    pub fn tier(&self) -> ModelCacheTier {
        if self.credential.is_some() {
            ModelCacheTier::Authenticated
        } else {
            ModelCacheTier::Public
        }
    }

    /// SHA-256 cache digest; the raw key is represented by its fingerprint, so
    /// the digest is safe to persist or log.
    pub fn digest(&self) -> String {
        let payload = format!(
            "{}\0{}\0{}",
            self.provider_id,
            self.url,
            self.credential.as_deref().unwrap_or_default()
        );
        hex(&Sha256::digest(payload.as_bytes()))
    }
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// TTL cache with a public and an authenticated tier plus single-flight.
#[derive(Default)]
pub struct ModelCatalogCache {
    entries: Mutex<HashMap<String, ModelCatalog>>,
    flights: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl std::fmt::Debug for ModelCatalogCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ModelCatalogCache")
            .field("entries", &lock(&self.entries).len())
            .finish_non_exhaustive()
    }
}

impl ModelCatalogCache {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a non-expired entry.
    pub fn get(&self, key: &ModelCacheKey, now: DateTime<Utc>) -> Option<ModelCatalog> {
        let digest = key.digest();
        let mut entries = lock(&self.entries);
        match entries.get(&digest) {
            Some(catalog) if !catalog.is_expired(now) => Some(catalog.clone()),
            Some(_) => {
                entries.remove(&digest);
                None
            }
            None => None,
        }
    }

    /// Insert (or replace) an entry.
    pub fn put(&self, key: &ModelCacheKey, catalog: ModelCatalog) {
        lock(&self.entries).insert(key.digest(), catalog);
    }

    /// Remove one entry.
    pub fn invalidate(&self, key: &ModelCacheKey) {
        lock(&self.entries).remove(&key.digest());
    }

    /// Remove every entry.
    pub fn clear(&self) {
        lock(&self.entries).clear();
    }

    /// Number of cached entries (including any not yet evicted after expiry).
    pub fn len(&self) -> usize {
        lock(&self.entries).len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Return the cached value or run `discover` exactly once for concurrent
    /// callers with the same key.
    ///
    /// The per-key mutex is held while `discover` runs; waiting callers re-check
    /// the cache after acquiring it. `discover` must not call
    /// [`Self::get_or_discover`] recursively for the same key.
    pub fn get_or_discover<F>(
        &self,
        key: &ModelCacheKey,
        now: DateTime<Utc>,
        discover: F,
    ) -> ModelCatalog
    where
        F: FnOnce() -> ModelCatalog,
    {
        if let Some(catalog) = self.get(key, now) {
            return catalog;
        }
        let digest = key.digest();
        let flight = {
            let mut flights = lock(&self.flights);
            Arc::clone(
                flights
                    .entry(digest.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        let _guard = lock(&flight);
        if let Some(catalog) = self.get(key, now) {
            return catalog;
        }
        let catalog = discover();
        lock(&self.entries).insert(digest, catalog.clone());
        catalog
    }
}

/// Tunables for one discovery call.
#[derive(Debug, Clone)]
pub struct DiscoveryOptions {
    /// Per-request timeout.
    pub timeout: Duration,
    /// Catalog TTL.
    pub ttl: Duration,
    /// Maximum pages to follow.
    pub max_pages: usize,
    /// Page size hint sent with `after_id`.
    pub page_limit: usize,
    /// User-supplied headers applied after provider defaults.
    pub extra_headers: Headers,
}

impl Default for DiscoveryOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(10),
            ttl: DEFAULT_MODEL_CACHE_TTL,
            max_pages: MODEL_LIST_MAX_PAGES,
            page_limit: MODEL_LIST_PAGE_LIMIT,
            extra_headers: Headers::new(),
        }
    }
}

fn append_query(url: &str, name: &str, value: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}{name}={value}")
}

fn versioned_base(base: &str) -> bool {
    url_path(base).split('/').any(|segment| {
        let mut chars = segment.chars();
        matches!(
            (chars.next(), chars.next()),
            (Some('v' | 'V'), Some(next)) if next.is_ascii_digit()
        )
    })
}

fn relay_openai_list(base: &str) -> String {
    let base = base.trim_end_matches('/');
    if !base.ends_with("/openai") || versioned_base(base) {
        return String::new();
    }
    format!("{}/api/v1/models", &base[..base.len() - "/openai".len()])
}

/// Python `validation.py::_model_list_urls`.
///
/// The first entry is the configured URL. Magpie relays frequently expose the
/// same list at `/models` or `/v1/models`, so both are retried before giving up.
#[must_use]
pub fn model_list_url_candidates(url: &str, provider: &str) -> Vec<String> {
    let configured = url.trim().trim_end_matches('/');
    if configured.is_empty() {
        return Vec::new();
    }
    let mut base = configured;
    if base.ends_with("/models") {
        base = &base[..base.len() - "/models".len()];
    }
    let mut candidates = vec![configured.to_owned()];
    let mut add = |value: String| {
        let value = value.trim_end_matches('/').to_owned();
        if !value.is_empty() && !candidates.contains(&value) {
            candidates.push(value);
        }
    };
    add(format!("{base}/models"));
    if provider == "anthropic" || !versioned_base(base) {
        add(format!("{base}/v1/models"));
        let mut root = base;
        for suffix in [
            "/anthropic",
            "/apps/anthropic",
            "/api/anthropic",
            "/v1",
            "/api",
            "/api/v1",
        ] {
            if let Some(stripped) = root.strip_suffix(suffix) {
                root = stripped;
            }
        }
        add(format!("{root}/v1/models"));
        add(format!("{root}/models"));
        add(relay_openai_list(base));
    }
    candidates
}

/// Build model-list headers for one authentication fallback variant.
#[must_use]
pub fn model_auth_headers(route: &RouteSpec, api_key: &str, mode: ModelAuthMode) -> Headers {
    if mode == ModelAuthMode::Provider {
        return auth_headers(route, api_key);
    }
    let mut headers = Headers::new();
    headers.insert("Accept".to_owned(), "application/json".to_owned());
    headers.insert("User-Agent".to_owned(), USER_AGENT.to_owned());
    if !api_key.is_empty() {
        match mode {
            ModelAuthMode::Both => {
                headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
                headers.insert("x-api-key".to_owned(), api_key.to_owned());
            }
            ModelAuthMode::XApiKey => {
                headers.insert("x-api-key".to_owned(), api_key.to_owned());
            }
            ModelAuthMode::Bearer => {
                headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
            }
            ModelAuthMode::Provider => {}
        }
    }
    if route.provider_id == "anthropic" {
        headers.insert("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned());
    }
    headers
}

fn empty_account_catalog(now: DateTime<Utc>, ttl: Duration, error: &str) -> ModelCatalog {
    let mut meta = ModelCatalogMeta::new(ModelSourceKind::AccountOnly, "");
    meta.error = error.to_owned();
    parse_model_catalog(&Value::Null, now, ttl, &meta)
}

struct FetchedModelPages {
    status_code: u16,
    error: String,
    models: Vec<String>,
    raw_count: usize,
    attempts: Vec<crate::state::ProbeOutcome>,
}

fn response_error_text(response: &crate::probes::HttpResponse) -> String {
    let body = response.text();
    let body: String = body.chars().take(500).collect();
    if body.trim().is_empty() {
        format!("http_{}", response.status)
    } else {
        body
    }
}

fn fetch_model_pages<T: Transport + ?Sized>(
    transport: &T,
    route: &RouteSpec,
    api_key: &str,
    url: &str,
    options: &DiscoveryOptions,
) -> FetchedModelPages {
    let deadline = Instant::now()
        + options
            .timeout
            .min(Duration::from_secs(30))
            .max(Duration::from_millis(100));
    let modes = model_auth_modes(route);
    let mut last_status = 0_u16;
    let mut last_error = String::new();
    let mut attempts: Vec<ProbeOutcome> = Vec::new();

    for (mode_index, mode) in modes.iter().copied().enumerate() {
        let mut headers = model_auth_headers(route, api_key, mode);
        for (name, value) in &options.extra_headers {
            headers.insert(name.clone(), value.clone());
        }
        let mut models: Vec<String> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut raw_count = 0_usize;
        let mut after = String::new();
        let mut failed = false;

        for page_index in 0..options.max_pages.max(1) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return FetchedModelPages {
                    status_code: 0,
                    error: "model list request deadline exceeded".to_owned(),
                    models: dedupe_models(models),
                    raw_count,
                    attempts: attempts.clone(),
                };
            }
            let mut request_url = url.to_owned();
            if route.provider_id == "google_ai" && !request_url.contains("key=") {
                request_url = append_query(&request_url, "key", api_key);
            }
            if !after.is_empty() {
                request_url = append_query(&request_url, "after_id", &after);
                request_url = append_query(&request_url, "limit", &options.page_limit.to_string());
            }
            let request_timeout = options.timeout.min(remaining);
            let mut request = HttpRequest::new(HttpMethod::Get, request_url, request_timeout);
            request.headers = headers.clone();
            let started = Instant::now();
            let (status, payload, error, auth_body) = match transport.execute(&request) {
                Ok(response) => {
                    let body = response.text();
                    let error = if (200..300).contains(&response.status) {
                        String::new()
                    } else {
                        response_error_text(&response)
                    };
                    (response.status, response.json(), error, body)
                }
                Err(error) => (0, Value::Null, error.to_string(), String::new()),
            };
            let latency_ms = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
            let attempt_error = redact_key(&error, api_key);
            let attempt_response = redact_key(&auth_body, api_key);
            last_status = status;
            last_error.clone_from(&error);
            attempts.push(ProbeOutcome {
                status_code: status,
                stage: "models".to_owned(),
                method: "GET".to_owned(),
                url: redact_key(&request.url, api_key),
                auth: mode.as_str().to_owned(),
                provider: route.provider_id.clone(),
                page: u32::try_from(page_index + 1).unwrap_or(u32::MAX),
                status_text: http_status_text(status).to_owned(),
                status: classify_status(status, &error).as_str().to_owned(),
                latency_ms,
                error: attempt_error,
                response: attempt_response.chars().take(4_000).collect(),
                models_endpoint: true,
                models_unauthenticated: route.models_unauthenticated,
                auth_protected: !route.models_unauthenticated,
                ..ProbeOutcome::default()
            });
            if !(200..300).contains(&status) {
                if mode == ModelAuthMode::Both && both_auth_refused(status, &auth_body) {
                    failed = true;
                    break;
                }
                if mode != ModelAuthMode::Both
                    && mode_index + 1 < modes.len()
                    && matches!(status, 401 | 403)
                {
                    failed = true;
                    break;
                }
                return FetchedModelPages {
                    status_code: status,
                    error,
                    models: dedupe_models(models),
                    raw_count,
                    attempts: attempts.clone(),
                };
            }
            let page = parse_model_page(&payload);
            raw_count += page.raw_count;
            for model in page.models {
                if seen.insert(model.clone()) {
                    models.push(model);
                }
            }
            if !page.has_more {
                let business = business_error(&payload);
                return FetchedModelPages {
                    status_code: status,
                    error: if models.is_empty() {
                        business
                    } else {
                        String::new()
                    },
                    models: dedupe_models(models),
                    raw_count,
                    attempts: attempts.clone(),
                };
            }
            if page.last_id.is_empty() || page.last_id == after {
                return FetchedModelPages {
                    status_code: status,
                    error: "model list is paged but did not provide a usable last_id".to_owned(),
                    models: dedupe_models(models),
                    raw_count,
                    attempts: attempts.clone(),
                };
            }
            after = page.last_id;
            if page_index + 1 == options.max_pages.max(1) {
                return FetchedModelPages {
                    status_code: status,
                    error: format!(
                        "model list still paging after {} pages",
                        options.max_pages.max(1)
                    ),
                    models: Vec::new(),
                    raw_count,
                    attempts: attempts.clone(),
                };
            }
        }
        if !failed {
            return FetchedModelPages {
                status_code: last_status,
                error: format!(
                    "model list still paging after {} pages",
                    options.max_pages.max(1)
                ),
                models: Vec::new(),
                raw_count: 0,
                attempts: attempts.clone(),
            };
        }
    }
    FetchedModelPages {
        status_code: last_status,
        error: last_error,
        models: Vec::new(),
        raw_count: 0,
        attempts,
    }
}

fn redact_key(value: &str, api_key: &str) -> String {
    if api_key.is_empty() {
        value.to_owned()
    } else {
        value.replace(api_key, "***")
    }
}

fn dedupe_models(models: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    models
        .into_iter()
        .filter(|model| seen.insert(model.clone()))
        .collect()
}

fn discovery_candidate_rank(status_code: u16, error: &str) -> u8 {
    let status = if (200..300).contains(&status_code) && !error.is_empty() {
        ProbeVerdict::Unknown
    } else {
        classify_status(status_code, error)
    };
    match status {
        ProbeVerdict::Invalid => 5,
        ProbeVerdict::Forbidden => 4,
        ProbeVerdict::RateLimited => 3,
        ProbeVerdict::Valid => 2,
        _ => 1,
    }
}

/// Discover models for one route over a [`Transport`].
///
/// Includes the `validation.py::_models_check` URL and auth fallbacks:
///
/// * `/models`, `/v1/models` and the relay `/api/v1/models` candidates;
/// * native auth first, then `both`, `x-api-key` and `bearer` where distinct;
/// * one overall deadline, `last_id` pagination and extra header precedence.
///
/// A successful list is suitable for choosing a model to probe; it is not
/// authentication evidence by itself.
pub fn discover_models<T: Transport + ?Sized>(
    transport: &T,
    route: &RouteSpec,
    api_key: &str,
    now: DateTime<Utc>,
    options: &DiscoveryOptions,
) -> ModelCatalog {
    let endpoint = route.models_endpoint.trim();
    if endpoint.is_empty() {
        return empty_account_catalog(now, options.ttl, "no model-list endpoint");
    }
    let source_kind = if route.models_unauthenticated {
        ModelSourceKind::PublicModels
    } else {
        ModelSourceKind::AuthenticatedModels
    };
    let candidates = model_list_url_candidates(endpoint, &route.provider_id);
    let mut best: Option<(u8, String, FetchedModelPages)> = None;
    for candidate in candidates {
        let fetched = fetch_model_pages(transport, route, api_key, &candidate, options);
        let rank = discovery_candidate_rank(fetched.status_code, &fetched.error);
        if !fetched.models.is_empty() {
            let status_code = fetched.status_code;
            let FetchedModelPages {
                models,
                raw_count,
                attempts,
                ..
            } = fetched;
            let mut meta = ModelCatalogMeta::new(source_kind, candidate);
            meta.http_status = status_code;
            meta.auth_proven = !api_key.is_empty() && !route.models_unauthenticated;
            return catalog_from_parts(
                models,
                raw_count,
                now,
                options.ttl,
                &meta,
                meta.auth_proven,
                attempts,
            );
        }
        let reached_401 = fetched.status_code == 401;
        if best
            .as_ref()
            .is_none_or(|(best_rank, _, _)| rank > *best_rank)
        {
            best = Some((rank, candidate.clone(), fetched));
        }
        if reached_401 {
            break;
        }
    }
    let Some((_, source, fetched)) = best else {
        let mut meta = ModelCatalogMeta::new(source_kind, endpoint);
        meta.error = "empty model list".to_owned();
        return catalog_from_parts(Vec::new(), 0, now, options.ttl, &meta, false, Vec::new());
    };
    let mut meta = ModelCatalogMeta::new(source_kind, source);
    meta.http_status = fetched.status_code;
    meta.error = if fetched.error.is_empty() && (200..300).contains(&fetched.status_code) {
        "empty model list".to_owned()
    } else {
        fetched.error.clone()
    };
    catalog_from_parts(
        fetched.models,
        fetched.raw_count,
        now,
        options.ttl,
        &meta,
        false,
        fetched.attempts,
    )
}

fn catalog_from_parts(
    models: Vec<String>,
    raw_count: usize,
    now: DateTime<Utc>,
    ttl: Duration,
    meta: &ModelCatalogMeta,
    auth_proven: bool,
    attempts: Vec<crate::state::ProbeOutcome>,
) -> ModelCatalog {
    let ttl_seconds = i64::try_from(ttl.as_secs()).unwrap_or(i64::MAX).max(1);
    ModelCatalog {
        usable_count: models.len(),
        models,
        source_kind: meta.source_kind,
        models_source: meta.models_source.clone(),
        raw_count,
        fetched_at: now,
        expires_at: now + chrono::Duration::seconds(ttl_seconds),
        auth_proven,
        error: meta.error.clone(),
        http_status: meta.http_status,
        attempts,
    }
}

/// Discover through the two-tier cache.
///
/// Public listings use a `(provider, url)` key; authenticated listings use
/// `(provider, url, credential fingerprint)`. Failed/empty discoveries are not
/// cached so a transient error is retried on the next credential occurrence.
pub fn discover_models_cached<T: Transport + ?Sized>(
    cache: &ModelCatalogCache,
    transport: &T,
    route: &RouteSpec,
    api_key: &str,
    credential_fingerprint: &str,
    now: DateTime<Utc>,
    options: &DiscoveryOptions,
) -> ModelCatalog {
    let endpoint = route.models_endpoint.trim();
    if endpoint.is_empty() {
        return discover_models(transport, route, api_key, now, options);
    }
    let key = if route.models_unauthenticated {
        ModelCacheKey::public(route.provider_id.clone(), endpoint)
    } else {
        ModelCacheKey::authenticated(route.provider_id.clone(), endpoint, credential_fingerprint)
    };
    let catalog = cache.get_or_discover(&key, now, || {
        discover_models(transport, route, api_key, now, options)
    });
    if catalog.models.is_empty() {
        cache.invalidate(&key);
    }
    catalog
}

/// Whether a successful model list needs a real minimal request before it can
/// prove authentication.
#[must_use]
pub fn minimal_request_required(provider_id: &str) -> bool {
    !is_account_only(provider_id)
}

/// Tunables for [`probe_models`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProbeOptions {
    /// Whether a minimal model request may be sent.
    pub allow_minimal_request: bool,
    /// Maximum models to probe after priority sorting.
    pub max_models: usize,
}

impl Default for ModelProbeOptions {
    fn default() -> Self {
        Self {
            allow_minimal_request: true,
            max_models: MODEL_DISCOVERY_MAX_MODELS,
        }
    }
}

/// Result of discovery followed by minimal model requests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProbeResult {
    /// Provider-facing verdict.
    pub verdict: ProbeVerdict,
    /// Authentication axis.
    pub auth_status: AuthStatus,
    /// Capability axis.
    pub capability_status: CapabilityStatus,
    /// Quota axis learned from model failures.
    pub quota_status: QuotaStatus,
    /// Model-list or decisive request status.
    pub http_status: u16,
    /// Endpoint that produced the decisive response.
    pub endpoint: String,
    /// Models considered for probing.
    pub models: Vec<String>,
    /// Model that accepted a minimal request.
    pub selected_model: String,
    /// Models whose minimal request failed.
    pub failed_models: Vec<String>,
    /// Raw model-list and minimal-request outcomes.
    pub attempts: Vec<ProbeOutcome>,
    /// Human-readable failure summary.
    pub error: String,
}

impl ModelProbeResult {
    fn new(route: &RouteSpec) -> Self {
        Self {
            verdict: ProbeVerdict::Unknown,
            auth_status: AuthStatus::Unchecked,
            capability_status: CapabilityStatus::Unproven,
            quota_status: QuotaStatus::NotApplicable,
            http_status: 0,
            endpoint: route.base_url.clone(),
            models: Vec::new(),
            selected_model: String::new(),
            failed_models: Vec::new(),
            attempts: Vec::new(),
            error: String::new(),
        }
    }

    fn apply_assessment(&mut self, assessment: &ProbeAssessment) {
        self.verdict = assessment.verdict;
        self.auth_status = assessment.auth_status;
        self.capability_status = assessment.capability_status;
        self.quota_status = assessment.quota_status;
        self.http_status = assessment.http_status;
        self.error.clone_from(&assessment.error);
    }
}

fn outcome_from_assessment(assessment: &ProbeAssessment, model: &str) -> ProbeOutcome {
    ProbeOutcome {
        status_code: assessment.http_status,
        model: model.to_owned(),
        error: assessment.error.clone(),
        response_ok: matches!(
            assessment.verdict,
            ProbeVerdict::Valid | ProbeVerdict::ValidLimited
        ),
        ..ProbeOutcome::default()
    }
}

/// Discover a model list, then issue minimal requests until one succeeds.
///
/// This is the `validation.py::_models_check` safety contract:
///
/// * a model-list 200 is never accepted as authentication by itself;
/// * account-only providers are the sole exception;
/// * only a minimal request with a real HTTP response may prove/deny access;
/// * `model_access_denied`, 429 balance errors and quota exhaustion become
///   `VALID_NO_QUOTA`;
/// * `http_status == 0` never convicts the credential.
pub fn probe_models<T: Transport + ?Sized>(
    transport: &T,
    route: &RouteSpec,
    api_key: &str,
    now: DateTime<Utc>,
    discovery: &DiscoveryOptions,
    options: &ModelProbeOptions,
) -> ModelProbeResult {
    let catalog = discover_models(transport, route, api_key, now, discovery);
    let mut result = ModelProbeResult::new(route);
    result.http_status = catalog.http_status;
    result.endpoint.clone_from(&catalog.models_source);
    if catalog.attempts.is_empty() {
        result.attempts.push(ProbeOutcome {
            status_code: catalog.http_status,
            stage: "models".to_owned(),
            method: "GET".to_owned(),
            url: redact_key(&catalog.models_source, api_key),
            provider: route.provider_id.clone(),
            status_text: http_status_text(catalog.http_status).to_owned(),
            status: classify_status(catalog.http_status, &catalog.error)
                .as_str()
                .to_owned(),
            error: catalog.error.clone(),
            response_ok: (200..300).contains(&catalog.http_status) && catalog.error.is_empty(),
            models_endpoint: true,
            models_unauthenticated: route.models_unauthenticated,
            auth_protected: !route.models_unauthenticated,
            ..ProbeOutcome::default()
        });
    } else {
        result.attempts.extend(catalog.attempts.clone());
    }

    let account_only_empty = is_account_only(&route.provider_id)
        && !route.models_unauthenticated
        && catalog.error == "empty model list";
    if (200..300).contains(&catalog.http_status) && !catalog.error.is_empty() && !account_only_empty
    {
        match business_status(&catalog.error) {
            crate::probes::BusinessStatus::ValidNoQuota => {
                result.verdict = ProbeVerdict::ValidNoQuota;
                result.auth_status = AuthStatus::Valid;
                result.capability_status = CapabilityStatus::Restricted;
                result.quota_status = QuotaStatus::Exhausted;
            }
            crate::probes::BusinessStatus::RateLimited => {
                result.verdict = ProbeVerdict::RateLimited;
            }
            crate::probes::BusinessStatus::Invalid => {
                result.verdict = ProbeVerdict::Invalid;
                result.auth_status = AuthStatus::Invalid;
            }
            crate::probes::BusinessStatus::Unknown => {}
        }
        result.error.clone_from(&catalog.error);
        return result;
    }
    if !(200..300).contains(&catalog.http_status) {
        let assessment = assess_model_response(catalog.http_status, &Value::Null, &catalog.error);
        result.apply_assessment(&assessment);
        return result;
    }
    if is_account_only(&route.provider_id) && !route.models_unauthenticated {
        result.verdict = ProbeVerdict::Valid;
        result.auth_status = AuthStatus::Valid;
        result.capability_status = CapabilityStatus::NotApplicable;
        result.models = catalog.models;
        result.error.clear();
        return result;
    }
    if catalog.models.is_empty() {
        result.verdict = ProbeVerdict::Unknown;
        result.error = if catalog.error.is_empty() {
            "model list is empty; cannot prove the key is usable".to_owned()
        } else {
            catalog.error
        };
        return result;
    }

    result.models = select_models_for_probe(&catalog.models, options.max_models);
    if !options.allow_minimal_request {
        result.error =
            "minimal request is disabled; model-list success alone is not accepted".to_owned();
        return result;
    }

    let mut combined_error = String::new();
    let mut reached_provider = false;
    let mut quota_zero = false;
    let mut quota_exhausted = false;
    let mut saw_rate_limit = false;
    let mut saw_forbidden = true;
    let mut all_invalid = true;
    let mut first_minimal_status = None;
    let probe_models = result.models.clone();
    for model in &probe_models {
        let mut probe_route = route.clone();
        if route.provider_id == "google_ai" || route.protocol == crate::catalog::Protocol::Gemini {
            probe_route.base_url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
            );
        }
        let request = match probe_request(&probe_route, api_key, model, discovery.timeout) {
            Ok(mut request) => {
                for (name, value) in &discovery.extra_headers {
                    request.headers.insert(name.clone(), value.clone());
                }
                request
            }
            Err(error) => {
                result.verdict = ProbeVerdict::Unknown;
                result.error = error.to_string();
                return result;
            }
        };
        let assessment = match transport.execute(&request) {
            Ok(response) => assess_model_response(response.status, &response.json(), ""),
            Err(error) => assess_model_response(0, &Value::Null, &error.to_string()),
        };
        let mut outcome = outcome_from_assessment(&assessment, model);
        outcome.stage = "model_probe".to_owned();
        outcome.method = "POST".to_owned();
        outcome.url = redact_key(&request.url, api_key);
        outcome.status_text = http_status_text(outcome.status_code).to_owned();
        outcome.status = assessment.verdict.as_str().to_owned();
        if first_minimal_status.is_none() {
            first_minimal_status = Some(outcome.status_code);
        }
        if outcome.status_code > 0 {
            reached_provider = true;
        }
        if !assessment.error.is_empty() {
            if !combined_error.is_empty() {
                combined_error.push(' ');
            }
            combined_error.push_str(&assessment.error);
        }
        if matches!(
            assessment.verdict,
            ProbeVerdict::Valid | ProbeVerdict::ValidLimited
        ) {
            result.apply_assessment(&assessment);
            result.selected_model.clone_from(model);
            result.endpoint = probe_route.base_url.clone();
            result.attempts.push(outcome);
            result.error.clear();
            return result;
        }
        if assessment.verdict == ProbeVerdict::ValidNoQuota {
            if assessment.quota_status == QuotaStatus::Exhausted {
                quota_exhausted = true;
            } else {
                quota_zero = true;
            }
        }
        if assessment.verdict == ProbeVerdict::RateLimited {
            saw_rate_limit = true;
        }
        if assessment.verdict != ProbeVerdict::Forbidden {
            saw_forbidden = false;
        }
        if outcome.status_code == 0 || assessment.verdict != ProbeVerdict::Invalid {
            all_invalid = false;
        }
        result.failed_models.push(model.clone());
        result.attempts.push(outcome);
    }

    result.endpoint = route.base_url.clone();
    result.http_status = first_minimal_status.unwrap_or(result.http_status);
    if reached_provider && (auth_failure_text(&combined_error) || all_invalid) {
        result.verdict = ProbeVerdict::Invalid;
        result.auth_status = AuthStatus::Invalid;
        result.capability_status = CapabilityStatus::Unproven;
        result.quota_status = QuotaStatus::NotApplicable;
    } else if quota_zero || quota_exhausted || quota_exhaustion_text(&combined_error) {
        result.verdict = ProbeVerdict::ValidNoQuota;
        result.auth_status = AuthStatus::Valid;
        result.capability_status = CapabilityStatus::Restricted;
        result.quota_status = if quota_exhausted || quota_exhaustion_text(&combined_error) {
            QuotaStatus::Exhausted
        } else {
            QuotaStatus::Zero
        };
    } else if saw_forbidden && !result.failed_models.is_empty() {
        result.verdict = ProbeVerdict::Forbidden;
        result.auth_status = AuthStatus::Forbidden;
        result.capability_status = CapabilityStatus::Unproven;
    } else if saw_rate_limit {
        result.verdict = ProbeVerdict::RateLimited;
        result.auth_status = AuthStatus::Unchecked;
        result.capability_status = CapabilityStatus::Unproven;
    } else if result
        .attempts
        .iter()
        .any(|attempt| attempt.status_code == 402)
    {
        result.quota_status = QuotaStatus::Exhausted;
    }
    result.error = if combined_error.is_empty() {
        "no model accepted a minimal request".to_owned()
    } else {
        combined_error
    };
    result
}

fn model_priority(model: &str) -> (u8, String) {
    let lowered = model.to_ascii_lowercase();
    let chat = [
        "chat", "gpt", "claude", "gemini", "glm", "deepseek", "qwen", "kimi", "llama", "mistral",
    ];
    let non_chat = [
        "embedding",
        "embed",
        "rerank",
        "tts",
        "whisper",
        "audio",
        "image",
        "dall-e",
        "moderation",
    ];
    let priority = if chat.iter().any(|token| lowered.contains(token)) {
        0
    } else if non_chat.iter().any(|token| lowered.contains(token)) {
        2
    } else {
        1
    };
    (priority, lowered)
}

/// Sort and cap the models that will receive a minimal request.
///
/// Chat-capable names come first, embeddings/audio/image last. The cap is
/// clamped to `1..=500`, matching `_models_check`.
#[must_use]
pub fn select_models_for_probe(models: &[String], max_models: usize) -> Vec<String> {
    let limit = max_models.clamp(1, MODEL_DISCOVERY_MAX_MODELS_CAP);
    let mut unique = Vec::new();
    let mut seen = HashSet::new();
    for model in models {
        if seen.insert(model.clone()) {
            unique.push(model.clone());
        }
    }
    unique.sort_by_key(|model| model_priority(model));
    unique.truncate(limit);
    unique
}

/// Clamp worker-requested model-probe concurrency.
#[must_use]
pub fn probe_concurrency(requested: usize, model_count: usize) -> usize {
    requested
        .clamp(1, MODEL_DISCOVERY_CONCURRENCY_CAP)
        .min(model_count.max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Protocol, RouteOrigin};
    use crate::probes::{HttpResponse, TransportError};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_route(provider: &str, endpoint: &str, public: bool) -> RouteSpec {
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
        responses: Mutex<Vec<Result<HttpResponse, TransportError>>>,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl MockTransport {
        fn new(responses: Vec<Result<HttpResponse, TransportError>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl Transport for MockTransport {
        fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            lock(&self.requests).push(request.clone());
            let mut responses = lock(&self.responses);
            if responses.is_empty() {
                return Err(TransportError::Network("no response".to_owned()));
            }
            responses.remove(0)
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
    fn parser_accepts_all_known_row_containers_and_normalises_ids() {
        for key in ["data", "models", "value", "modelSummaries"] {
            let payload = serde_json::json!({key: [{"id": "a"}, {"id": "a"}, {"name": "b"}]});
            assert_eq!(parse_model_ids(&payload), vec!["a", "b"], "key {key}");
        }
        let payload = serde_json::json!([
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
    }

    #[test]
    fn pagination_reads_has_more_and_last_id() {
        let page = parse_model_page(&serde_json::json!({
            "data": [{"id": "a"}],
            "has_more": true,
            "last_id": "cursor-1",
        }));
        assert_eq!(page.models, vec!["a"]);
        assert!(page.has_more);
        assert_eq!(page.last_id, "cursor-1");
        assert_eq!(page.raw_count, 1);
    }

    #[test]
    fn cache_is_two_tier_and_ttl_aware() {
        let now = Utc::now();
        let cache = ModelCatalogCache::new();
        let public = ModelCacheKey::public("p", "https://example.test/models");
        let credential = ModelCacheKey::authenticated("p", "https://example.test/models", "fp-1");
        assert_ne!(public.digest(), credential.digest());
        assert_eq!(public.tier(), ModelCacheTier::Public);
        assert_eq!(credential.tier(), ModelCacheTier::Authenticated);

        let catalog = parse_model_catalog(
            &serde_json::json!({"data": [{"id": "m"}]}),
            now,
            Duration::from_secs(60),
            &ModelCatalogMeta::public("https://example.test/models"),
        );
        cache.put(&public, catalog);
        assert!(cache.get(&public, now).is_some());
        assert!(
            cache
                .get(&public, now + chrono::Duration::seconds(61))
                .is_none()
        );
    }

    #[test]
    fn get_or_discover_runs_once_for_the_same_key() {
        let cache = Arc::new(ModelCatalogCache::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let now = Utc::now();
        let key = ModelCacheKey::public("p", "https://example.test/models");
        let mut handles = Vec::new();
        for _ in 0..4 {
            let cache = Arc::clone(&cache);
            let calls = Arc::clone(&calls);
            let key = key.clone();
            handles.push(std::thread::spawn(move || {
                cache.get_or_discover(&key, now, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    parse_model_catalog(
                        &serde_json::json!({"data": [{"id": "m"}]}),
                        now,
                        Duration::from_secs(60),
                        &ModelCatalogMeta::public("https://example.test/models"),
                    )
                })
            }));
        }
        for handle in handles {
            assert_eq!(handle.join().unwrap().models, vec!["m"]);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn discovery_sends_auth_and_follows_pages() {
        let transport = MockTransport::new(vec![
            Ok(response(
                200,
                r#"{"data":[{"id":"a"}],"has_more":true,"last_id":"c1"}"#,
            )),
            Ok(response(200, r#"{"data":[{"id":"b"}],"has_more":false}"#)),
        ]);
        let route_spec = make_route("openai", "https://api.example.test/v1/models", false);
        let catalog = discover_models(
            &transport,
            &route_spec,
            "sk-secret",
            Utc::now(),
            &DiscoveryOptions::default(),
        );
        assert_eq!(catalog.models, vec!["a", "b"]);
        assert_eq!(catalog.source_kind, ModelSourceKind::AuthenticatedModels);
        assert!(catalog.auth_proven);
        assert!(catalog.error.is_empty());
        assert_eq!(catalog.raw_count, 2);

        let requests = lock(&transport.requests);
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].headers.get("Authorization").map(String::as_str),
            Some("Bearer sk-secret")
        );
        assert!(requests[1].url.contains("after_id=c1"));
        assert!(requests[1].url.contains("limit=1000"));
    }

    #[test]
    fn discovery_handles_errors_empty_lists_and_missing_endpoints() {
        let transport = MockTransport::new(vec![
            Ok(response(401, r#"{"error":"bad"}"#)),
            Ok(response(401, r#"{"error":"bad"}"#)),
        ]);
        let route_spec = make_route("openai", "https://api.example.test/v1/models", false);
        let catalog = discover_models(
            &transport,
            &route_spec,
            "k",
            Utc::now(),
            &DiscoveryOptions::default(),
        );
        assert_eq!(catalog.http_status, 401);
        assert_eq!(catalog.error, r#"{"error":"bad"}"#);
        assert!(catalog.models.is_empty());

        let transport = MockTransport::new(vec![Ok(response(200, r#"{"data":[]}"#))]);
        let catalog = discover_models(
            &transport,
            &route_spec,
            "k",
            Utc::now(),
            &DiscoveryOptions::default(),
        );
        assert_eq!(catalog.error, "empty model list");
        assert!(catalog.models.is_empty());

        let no_endpoint = make_route("huggingface", "", false);
        let transport = MockTransport::new(vec![]);
        let catalog = discover_models(
            &transport,
            &no_endpoint,
            "k",
            Utc::now(),
            &DiscoveryOptions::default(),
        );
        assert_eq!(catalog.source_kind, ModelSourceKind::AccountOnly);
        assert_eq!(catalog.error, "no model-list endpoint");
    }

    #[test]
    fn google_ai_gets_query_key() {
        let transport = MockTransport::new(vec![Ok(response(200, r#"{"models":[]}"#))]);
        let route_spec = make_route(
            "google_ai",
            "https://generativelanguage.googleapis.com/v1beta/models",
            false,
        );
        let _ = discover_models(
            &transport,
            &route_spec,
            "g-key",
            Utc::now(),
            &DiscoveryOptions::default(),
        );
        let requests = lock(&transport.requests);
        assert!(requests[0].url.contains("key=g-key"));
    }

    #[test]
    fn probe_selection_prioritises_chat_models_and_caps() {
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
}
