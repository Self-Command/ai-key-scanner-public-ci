//! Findings API (Task 5.5).
//!
//! Seven endpoints: list/get/bulk/manual validate/reveal/state/export.  The
//! contract is 0.3.0's (`fixtures/api/endpoints.md` 7): page defaults to 50 with
//! a 200 cap, filters are pushed into SQL, `raw_key` is always the masked key
//! except for the two explicit exceptions (`reveal` and `?masked=false`), which
//! require CSRF and write an audit row (`DESIGN.md` 5.5, D20).

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{
    ApiError, ApiJson, ApiQuery, ApiResult, AppState, check_bound, check_choice, csrf_ok, iso_utc,
    non_empty, page_params,
};
use crate::auth::CurrentUser;
use crate::crypto::key_fingerprint;
use crate::pipeline::manual::{self, ManualOptions};
use crate::pipeline::validation::manual_validation_eligible;
use crate::store::{
    FAKE_STATUSES, FindingDedupe, FindingFilter, FindingRow, FindingSort, ValidationRow,
};
use crate::validations::{
    ManualMode, ManualRequest, manual_validate, valid_manual_endpoint, validation_write,
};

/// Default page size of `GET /api/findings`.
pub const DEFAULT_PAGE_SIZE: u32 = 50;

/// Largest accepted page size of `GET /api/findings`.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Largest accepted `ids` array of `POST /api/findings/bulk`.
pub const MAX_BULK_IDS: usize = 100;

/// Concurrency cap of the bulk revalidation probes.
const BULK_CONCURRENCY: usize = 6;

/// The 34 CSV columns of `GET /api/findings/export`, in Python order.
pub const EXPORT_COLUMNS: [&str; 34] = [
    "repo",
    "platform",
    "scheme",
    "host",
    "repo_id",
    "repo_key",
    "web_url",
    "provider",
    "key_type",
    "candidate_class",
    "key_verdict",
    "context_class",
    "context_flags",
    "candidate_reasons",
    "filter_version",
    "base_url_hint",
    "route_hint",
    "status",
    "reasons",
    "raw_key",
    "fingerprint",
    "path",
    "line",
    "scope",
    "repo_url",
    "file_url",
    "source_ref",
    "source_ref_kind",
    "blob_oid",
    "confidence",
    "match_reason",
    "validation_status",
    "quota_status",
    "quota_kind",
];

const FINDING_STATES: [&str; 4] = ["new", "handled", "ignored", "false_positive"];

/// Query of `GET /api/findings` (0.3.0 parameters).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FindingQuery {
    /// One-based page.
    pub page: Option<u32>,
    /// Page size.
    pub page_size: Option<u32>,
    /// Exact run id.
    pub run_id: Option<String>,
    /// Exact repository.
    pub repo: Option<String>,
    /// Exact provider.
    pub provider: Option<String>,
    /// Exact finding status.
    pub status: Option<String>,
    /// Derived outcome.
    pub outcome: Option<String>,
    /// Derived user-facing status.
    pub display_status: Option<String>,
    /// Exact handling state.
    pub state: Option<String>,
    /// Include fake findings.
    pub include_fake: Option<bool>,
    /// Exclude findings of failed/stopped runs.
    pub include_incomplete: Option<bool>,
    /// Include findings whose run was soft-deleted.
    pub include_deleted_runs: Option<bool>,
    /// Exact candidate class.
    pub candidate_class: Option<String>,
    /// Exact scope.
    pub scope: Option<String>,
    /// Path substring.
    pub path: Option<String>,
    /// Exact quota status.
    pub quota_status: Option<String>,
    /// `priority`, `newest` or `quota`.
    pub sort: Option<FindingSort>,
    /// `occurrence` or `key`.
    pub dedupe: Option<FindingDedupe>,
    /// Free-text substring.
    pub q: Option<String>,
}

impl FindingQuery {
    fn into_filter(self) -> ApiResult<FindingFilter> {
        let (page, page_size) =
            page_params(self.page, self.page_size, DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE)?;
        let display_status = non_empty(self.display_status);
        let include_fake =
            self.include_fake.unwrap_or(false) || display_status.as_deref() == Some("fake");
        Ok(FindingFilter {
            page,
            page_size,
            run_id: non_empty(self.run_id),
            repo: non_empty(self.repo),
            provider: non_empty(self.provider),
            status: non_empty(self.status),
            outcome: if display_status.is_some() {
                None
            } else {
                non_empty(self.outcome)
            },
            display_status,
            state: non_empty(self.state),
            include_fake,
            include_incomplete: self.include_incomplete.unwrap_or(true),
            include_deleted_runs: self.include_deleted_runs.unwrap_or(true),
            candidate_class: non_empty(self.candidate_class),
            scope: non_empty(self.scope),
            path: non_empty(self.path),
            quota_status: non_empty(self.quota_status),
            q: non_empty(self.q),
            sort: self.sort.unwrap_or_default(),
            dedupe: self.dedupe.unwrap_or_default(),
            cursor: None,
        })
    }
}

/// `POST /api/findings/bulk` body (`extra="forbid"` in 0.3.0).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BulkFindingsRequest {
    /// Finding ids (`1..=100`).
    pub ids: Vec<i64>,
    /// `set_state` or `revalidate`.
    pub action: String,
    /// New state for `set_state`.
    #[serde(default)]
    pub state: String,
    /// `all`, `auto`, `quota` or `models`.
    #[serde(default = "default_bulk_mode")]
    pub mode: String,
    /// Endpoint override for `revalidate`.
    #[serde(default)]
    pub endpoint: String,
    /// Header overrides for `revalidate`.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Restrict the sweep to these endpoint URLs.
    #[serde(default)]
    pub routes: Vec<String>,
}

fn default_bulk_mode() -> String {
    "all".to_owned()
}

/// `PUT /api/findings/{id}/state` body.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateRequest {
    /// `new`, `handled`, `ignored` or `false_positive`.
    pub state: String,
}

/// `POST /api/findings/{id}/validate` body (`extra="forbid"`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualValidationRequest {
    /// `all`, `auto`, `quota` or `models`.
    #[serde(default = "default_manual_mode")]
    pub mode: String,
    /// Endpoint override.
    #[serde(default)]
    pub endpoint: String,
    /// Key override; `""` decrypts the stored key.
    #[serde(default)]
    pub api_key: String,
    /// Header overrides.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Restrict the sweep to these endpoint URLs.
    #[serde(default)]
    pub routes: Vec<String>,
}

fn default_manual_mode() -> String {
    "all".to_owned()
}

/// Query of `GET /api/findings/export`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ExportQuery {
    /// Mask the key (default `true`); `false` requires CSRF and writes audit.
    pub masked: Option<bool>,
    /// Filters (no paging).
    pub run_id: Option<String>,
    /// Exact repository.
    pub repo: Option<String>,
    /// Exact provider.
    pub provider: Option<String>,
    /// Exact status.
    pub status: Option<String>,
    /// Derived outcome.
    pub outcome: Option<String>,
    /// Exact candidate class.
    pub candidate_class: Option<String>,
    /// Exact state.
    pub state: Option<String>,
    /// Include fake findings.
    pub include_fake: Option<bool>,
    /// Exclude incomplete runs.
    pub include_incomplete: Option<bool>,
    /// Include findings whose run was soft-deleted.
    pub include_deleted_runs: Option<bool>,
    /// Exact scope.
    pub scope: Option<String>,
    /// Path substring.
    pub path: Option<String>,
    /// Exact quota status.
    pub quota_status: Option<String>,
    /// Free-text substring.
    pub q: Option<String>,
}

impl ExportQuery {
    fn mask(&self) -> bool {
        self.masked.unwrap_or(true)
    }

    fn to_filter(&self) -> FindingFilter {
        FindingFilter {
            page: 1,
            page_size: MAX_PAGE_SIZE,
            run_id: non_empty(self.run_id.clone()),
            repo: non_empty(self.repo.clone()),
            provider: non_empty(self.provider.clone()),
            status: non_empty(self.status.clone()),
            outcome: non_empty(self.outcome.clone()),
            display_status: None,
            state: non_empty(self.state.clone()),
            include_fake: self.include_fake.unwrap_or(false),
            include_incomplete: self.include_incomplete.unwrap_or(true),
            include_deleted_runs: self.include_deleted_runs.unwrap_or(true),
            candidate_class: non_empty(self.candidate_class.clone()),
            scope: non_empty(self.scope.clone()),
            path: non_empty(self.path.clone()),
            quota_status: non_empty(self.quota_status.clone()),
            q: non_empty(self.q.clone()),
            sort: FindingSort::Newest,
            dedupe: FindingDedupe::Occurrence,
            cursor: None,
        }
    }
}

pub(crate) fn effective_status(row: &FindingRow) -> String {
    row.validation
        .as_ref()
        .map(record_status)
        .filter(|status| !status.is_empty())
        .unwrap_or_else(|| public_validation_status(&row.validation_status))
}

fn is_fake(row: &FindingRow) -> bool {
    row.candidate_class == "CONFIRMED_FAKE" || FAKE_STATUSES.contains(&row.status.as_str())
}

/// 0.3.0 `_finding_outcome`.
#[must_use]
pub fn outcome(row: &FindingRow) -> &'static str {
    if is_fake(row) {
        return "fake";
    }
    let status = effective_status(row).to_uppercase();
    match status.as_str() {
        "CHECKING" => return "checking",
        "VALID" | "VALID_ACTIVE" | "VALID_NO_QUOTA" | "VALID_LIMITED" => return "valid",
        "INVALID" | "FORBIDDEN" | "RATE_LIMITED" => return "invalid",
        "NO_ENDPOINT"
        | "NO_SECRET"
        | "UNSUPPORTED_PROVIDER"
        | "UNKNOWN_PROVIDER"
        | "NO_KEY"
        | "UNKNOWN"
        | "PENDING"
        | "AUTH_UNKNOWN"
        | "CAPABILITY_UNKNOWN"
        | "QUOTA_UNKNOWN" => {
            return "pending";
        }
        _ => {}
    }
    if row.candidate_class == "CONTEXT_SUSPECT" {
        return "suspect";
    }
    if crate::store::ACTIVE_STATUSES.contains(&row.run_status.as_str()) {
        return "checking";
    }
    "pending"
}

pub(crate) fn public_validation_status(value: &str) -> String {
    let status = value.trim().to_ascii_uppercase();
    if matches!(
        status.as_str(),
        "UNKNOWN" | "AUTH_UNKNOWN" | "CAPABILITY_UNKNOWN" | "QUOTA_UNKNOWN"
    ) {
        "PENDING".to_owned()
    } else {
        status
    }
}

pub(crate) fn public_diagnostic_status(value: &str) -> String {
    public_validation_status(value)
}

pub(crate) fn public_quota_status(value: &str) -> String {
    let status = value.trim().to_ascii_uppercase();
    if status == "QUOTA_UNKNOWN" {
        "QUOTA_NOT_RETURNED".to_owned()
    } else {
        status
    }
}

pub(crate) fn verdict_proven(method: &str, http_status: i32) -> bool {
    http_status > 0
        && matches!(
            method.trim().to_ascii_lowercase().as_str(),
            "models" | "manual_models" | "minimal_request"
        )
}

pub(crate) fn verdict_channel_label(method: &str) -> String {
    let value = method.trim();
    match value.to_ascii_lowercase().as_str() {
        "models" | "manual_models" | "minimal_request" => "模型接口".to_owned(),
        "quota" | "manual_quota" | "account_probe" => "额度接口".to_owned(),
        "" | "none" => "未探测".to_owned(),
        _ => value.to_owned(),
    }
}

pub(crate) fn record_status(validation: &ValidationRow) -> String {
    let status = public_validation_status(&validation.status);
    if status == "INVALID" && !verdict_proven(&validation.method, validation.http_status) {
        "PENDING".to_owned()
    } else {
        status
    }
}

fn attempts_show_quota_failure(attempts: &Value) -> bool {
    attempts.as_array().is_some_and(|attempts| {
        attempts.iter().any(|attempt| {
            let quota_endpoint = attempt
                .get("quota_endpoint")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || attempt
                    .get("stage")
                    .and_then(Value::as_str)
                    .is_some_and(|stage| stage.eq_ignore_ascii_case("quota"))
                || attempt
                    .get("method")
                    .and_then(Value::as_str)
                    .is_some_and(|method| {
                        matches!(
                            method.trim().to_ascii_lowercase().as_str(),
                            "quota" | "manual_quota" | "account_probe"
                        )
                    });
            if !quota_endpoint {
                return false;
            }
            let status = attempt
                .get("status_code")
                .or_else(|| attempt.get("http_status"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let error = attempt
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|error| !error.trim().is_empty());
            status >= 400 || error
        })
    })
}

pub(crate) fn validation_quota_status(validation: &ValidationRow) -> String {
    let status = public_quota_status(&validation.quota_status);
    if matches!(
        status.as_str(),
        "" | "QUOTA_NOT_APPLICABLE"
            | "QUOTA_UNSUPPORTED"
            | "QUOTA_NOT_CHECKED"
            | "NO_QUOTA_ENDPOINT"
    ) && attempts_show_quota_failure(&validation.attempts)
    {
        "QUOTA_ERROR".to_owned()
    } else {
        status
    }
}

/// 0.3.0 `_quota_summary` (Chinese, mirrors the validation record).
#[must_use]
pub fn quota_summary(validation: &ValidationRow) -> String {
    let quota_status = validation_quota_status(validation);
    if matches!(quota_status.as_str(), "QUOTA_QUERY_FAILED" | "QUOTA_ERROR") {
        return "额度查询失败".to_owned();
    }
    if matches!(
        quota_status.as_str(),
        "QUOTA_NOT_APPLICABLE" | "QUOTA_UNSUPPORTED" | "NO_QUOTA_ENDPOINT"
    ) {
        return "无额度接口".to_owned();
    }
    if quota_status == "QUOTA_NOT_CHECKED" {
        return "额度未检查".to_owned();
    }
    if quota_status == "QUOTA_NOT_RETURNED" {
        return "未返回额度".to_owned();
    }
    if matches!(quota_status.as_str(), "QUOTA_ZERO" | "QUOTA_EXHAUSTED") {
        return "无可用额度".to_owned();
    }
    if !matches!(quota_status.as_str(), "QUOTA_HAS" | "QUOTA_OK") {
        return String::new();
    }
    let payload: Value = serde_json::from_str(&validation.quota_raw).unwrap_or(Value::Null);
    if let Some(balances) = payload.get("balance_infos").and_then(Value::as_array)
        && !balances.is_empty()
    {
        let mut parts = Vec::new();
        for balance in balances {
            let Some(object) = balance.as_object() else {
                continue;
            };
            let amount = object
                .get("total_balance")
                .map(|value| match value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            if amount.is_empty() {
                continue;
            }
            let currency = object
                .get("currency")
                .and_then(Value::as_str)
                .unwrap_or_default();
            parts.push(format!("{amount} {currency}").trim().to_owned());
        }
        if !parts.is_empty() {
            let suffix = if payload.get("is_available") == Some(&Value::Bool(false)) {
                "（余额不可用）"
            } else {
                ""
            };
            return format!("余额 {}{suffix}", parts.join(" / "));
        }
    }
    for value in [
        &validation.quota_remaining,
        &validation.quota_used,
        &validation.quota_limit,
    ] {
        if !value.is_empty() && value != "null" && value != "None" {
            return format!("额度 {value}");
        }
    }
    "额度已获取".to_owned()
}

fn numeric(value: &str) -> Option<f64> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "None" {
        None
    } else {
        trimmed.parse::<f64>().ok()
    }
}

fn finding_quota_display(row: &FindingRow) -> String {
    if let Some(validation) = &row.validation {
        return quota_summary(validation);
    }
    match public_quota_status(&row.quota_status).as_str() {
        "QUOTA_QUERY_FAILED" | "QUOTA_ERROR" => "额度查询失败".to_owned(),
        "QUOTA_NOT_APPLICABLE" | "QUOTA_UNSUPPORTED" | "NO_QUOTA_ENDPOINT" => {
            "无额度接口".to_owned()
        }
        "QUOTA_NOT_CHECKED" => "额度未检查".to_owned(),
        "QUOTA_NOT_RETURNED" => "未返回额度".to_owned(),
        "QUOTA_ZERO" | "QUOTA_EXHAUSTED" => "无可用额度".to_owned(),
        "QUOTA_HAS" | "QUOTA_OK" => "额度已获取".to_owned(),
        _ => String::new(),
    }
}

fn quota_rank(value: &str) -> u8 {
    match value {
        "QUOTA_HAS" | "QUOTA_OK" => 0,
        "QUOTA_NOT_RETURNED" => 1,
        "QUOTA_NOT_APPLICABLE"
        | "QUOTA_UNSUPPORTED"
        | "QUOTA_NOT_CHECKED"
        | "NO_QUOTA_ENDPOINT" => 2,
        "QUOTA_QUERY_FAILED" | "QUOTA_ERROR" => 3,
        "QUOTA_ZERO" => 4,
        "QUOTA_EXHAUSTED" => 5,
        _ => 3,
    }
}

pub(crate) fn display_status(row: &FindingRow) -> &'static str {
    if is_fake(row) {
        return "fake";
    }
    let status = effective_status(row).to_ascii_uppercase();
    if status == "CHECKING" {
        return "checking";
    }
    let quota_status = row
        .validation
        .as_ref()
        .map(validation_quota_status)
        .unwrap_or_else(|| public_quota_status(&row.quota_status));
    let remaining = row
        .validation
        .as_ref()
        .and_then(|validation| numeric(&validation.quota_remaining));
    let limit = row
        .validation
        .as_ref()
        .and_then(|validation| numeric(&validation.quota_limit));
    if matches!(
        status.as_str(),
        "VALID" | "VALID_ACTIVE" | "VALID_ZERO" | "VALID_NO_QUOTA"
    ) {
        if matches!(status.as_str(), "VALID_ZERO" | "VALID_NO_QUOTA")
            || matches!(quota_status.as_str(), "QUOTA_ZERO" | "QUOTA_EXHAUSTED")
            || remaining.is_some_and(|value| value <= 0.0)
            || limit.is_some_and(|value| value <= 0.0)
        {
            return "valid_no_quota";
        }
        return "valid";
    }
    match status.as_str() {
        "VALID_LIMITED" => "valid",
        "QUOTA_EXHAUSTED" => "valid_no_quota",
        "INVALID" | "FORBIDDEN" => "invalid",
        _ => "pending",
    }
}

pub(crate) fn validation_display_status(validation: &ValidationRow) -> &'static str {
    let status = record_status(validation);
    if status == "CHECKING" {
        return "checking";
    }
    let quota_status = validation_quota_status(validation);
    let remaining = numeric(&validation.quota_remaining);
    let limit = numeric(&validation.quota_limit);
    if matches!(
        status.as_str(),
        "VALID" | "VALID_ACTIVE" | "VALID_LIMITED" | "VALID_NO_QUOTA"
    ) {
        if matches!(status.as_str(), "VALID_NO_QUOTA" | "VALID_ZERO")
            || matches!(quota_status.as_str(), "QUOTA_ZERO" | "QUOTA_EXHAUSTED")
            || remaining.is_some_and(|value| value <= 0.0)
            || limit.is_some_and(|value| value <= 0.0)
        {
            return "valid_no_quota";
        }
        return "valid";
    }
    match status.as_str() {
        "QUOTA_EXHAUSTED" => "valid_no_quota",
        "INVALID" | "FORBIDDEN" => "invalid",
        _ => "pending",
    }
}

pub(crate) fn validation_json(row: &ValidationRow) -> Value {
    let status = record_status(row);
    let proven = verdict_proven(&row.method, row.http_status);
    let quota_status = validation_quota_status(row);
    let quota_value = numeric(&row.quota_remaining)
        .or_else(|| numeric(&row.quota_limit))
        .unwrap_or(0.0);
    json!({
        "id": row.id,
        "run_id": row.run_id,
        "finding_id": row.finding_id,
        "provider": row.provider,
        "credential_id": row.credential_id,
        "route_id": row.route_id,
        "cache_key": row.cache_key,
        "status": status,
        "auth_status": public_diagnostic_status(&row.auth_status),
        "capability_status": public_diagnostic_status(&row.capability_status),
        "method": row.method,
        "verdict_channel": verdict_channel_label(&row.method),
        "verdict_proven": proven,
        "http_status": row.http_status,
        "endpoint": row.endpoint,
        "latency_ms": row.latency_ms,
        "quota_limit": row.quota_limit,
        "quota_used": row.quota_used,
        "quota_remaining": row.quota_remaining,
        "quota_status": quota_status,
        "quota_kind": row.quota_kind,
        "quota_summary": quota_summary(row),
        "quota_sort_value": quota_value,
        "quota_sort_unit": if row.quota_kind.is_empty() { "unknown".to_owned() } else { row.quota_kind.clone() },
        "quota_sort_rank": quota_rank(&validation_quota_status(row)),
        "quota_raw": row.quota_raw,
        "attempts": row.attempts,
        "error": row.error,
        "checked_at": row.checked_at.map_or_else(String::new, iso_utc),
    })
}

fn public_evidence(value: Option<&Value>) -> Option<Value> {
    let mut value = value?.clone();
    let Some(object) = value.as_object_mut() else {
        return Some(value);
    };
    if let Some(status) = object.get("auth_status").and_then(Value::as_str) {
        object.insert(
            "auth_status".to_owned(),
            json!(public_diagnostic_status(status)),
        );
    }
    if let Some(status) = object.get("capability_status").and_then(Value::as_str) {
        object.insert(
            "capability_status".to_owned(),
            json!(public_diagnostic_status(status)),
        );
    }
    if let Some(status) = object.get("quota_status").and_then(Value::as_str) {
        object.insert(
            "quota_status".to_owned(),
            json!(public_quota_status(status)),
        );
    }
    Some(value)
}

fn source_urls(row: &FindingRow) -> (String, String, String) {
    (
        row.web_url.clone(),
        row.source_url.clone(),
        row.source_ref.clone(),
    )
}

fn looks_masked(value: &str) -> bool {
    value.contains('*') || value.contains('•') || value.contains("...")
}

async fn finding_raw_key(state: &AppState, row: &FindingRow) -> ApiResult<String> {
    if let Some(credential_id) = row.credential_id
        && let Some(ciphertext) = state
            .panel_store
            .credential_key_ciphertext(credential_id)
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.credential_key"))?
    {
        let value = state.sealer.open(&ciphertext);
        if !value.is_empty() && !looks_masked(&value) {
            return Ok(value);
        }
    }
    let value = state.sealer.open(&row.raw_key_encrypted);
    if value.is_empty() || looks_masked(&value) {
        Ok(String::new())
    } else {
        Ok(value)
    }
}

/// Serialize one finding in the latest Python panel projection.
#[must_use]
pub fn finding_json(row: &FindingRow, listed: bool) -> Value {
    let (repo_url, file_url, file_ref) = source_urls(row);
    let validation = row.validation.as_ref().map(validation_json);
    let quota_kind = row.validation.as_ref().map_or_else(
        || row.quota_kind.clone(),
        |validation| validation.quota_kind.clone(),
    );
    let validation_status = row
        .validation
        .as_ref()
        .map(record_status)
        .unwrap_or_else(|| public_validation_status(&row.validation_status));
    let quota_status = row
        .validation
        .as_ref()
        .map(validation_quota_status)
        .unwrap_or_else(|| public_quota_status(&row.quota_status));
    let quota_sort_value = row
        .validation
        .as_ref()
        .and_then(|validation| {
            numeric(&validation.quota_remaining).or_else(|| numeric(&validation.quota_limit))
        })
        .unwrap_or(0.0);
    let mut payload = json!({
        "id": row.id,
        "run_id": row.run_id,
        "run_status": row.run_status,
        "outcome": outcome(row),
        "display_status": display_status(row),
        "repo": row.repo,
        "platform": row.platform,
        "scheme": row.scheme,
        "host": row.host,
        "repo_id": row.repo_id,
        "repo_key": row.repo_key,
        "web_url": row.web_url,
        "repo_source": row.repo_source,
        "provider": row.provider,
        "key_type": row.key_type,
        "status": row.status,
        "candidate_class": row.candidate_class,
        "key_verdict": row.key_verdict,
        "context_class": row.context_class,
        "context_flags": row.context_flags,
        "candidate_reasons": row.candidate_reasons,
        "filter_version": row.filter_version,
        "base_url_hint": row.base_url_hint,
        "route_hint": row.route_hint,
        "credential_id": row.credential_id,
        "credential_route_id": row.credential_route_id,
        "credential_route": row.credential_route,
        "verification_evidence": public_evidence(row.verification_evidence.as_ref()),
        "reasons": row.reasons,
        "raw_key": row.masked_key,
        "masked_key": row.masked_key,
        "fingerprint": row.fingerprint,
        "path": row.path,
        "line": row.line,
        "blob_oid": row.blob_oid,
        "source_ref": row.source_ref,
        "source_ref_kind": row.source_ref_kind,
        "source_url": row.source_url,
        "scope": row.scope,
        "repo_url": repo_url,
        "file_url": file_url,
        "file_ref": file_ref,
        "confidence": row.confidence,
        "match_reason": row.match_reason,
        "discovery_query": row.discovery_query,
        "validation_status": validation_status,
        "validation_method": row.validation_method,
        "quota_status": quota_status,
        "quota_kind": quota_kind,
        "quota_display": finding_quota_display(row),
        "quota_sort_value": quota_sort_value,
        "quota_sort_unit": if quota_kind.is_empty() { "unknown".to_owned() } else { quota_kind.clone() },
        "quota_sort_rank": quota_rank(&quota_status),
        "quota_summary": finding_quota_display(row),
        "quota_raw": row.quota_raw,
        "quota_limit": row.validation.as_ref().map_or_else(String::new, |v| v.quota_limit.clone()),
        "quota_used": row.validation.as_ref().map_or_else(String::new, |v| v.quota_used.clone()),
        "quota_remaining": row.validation.as_ref().map_or_else(String::new, |v| v.quota_remaining.clone()),
        "validation_http_status": row.validation.as_ref().map_or(0, |v| v.http_status),
        "validation_endpoint": row.validation.as_ref().map_or_else(String::new, |v| v.endpoint.clone()),
        "validation_error": row.validation.as_ref().map_or_else(String::new, |v| v.error.clone()),
        "validation_checked_at": row.validation.as_ref().and_then(|v| v.checked_at).map_or_else(String::new, iso_utc),
        "validation": validation,
        "raw_key_available": !row.raw_key_encrypted.is_empty(),
        "line_text_available": !row.line_text_encrypted.is_empty(),
        "state": row.state,
        "created_at": iso_utc(row.created_at),
        "source_info": {
            "repo": row.repo,
            "repo_url": repo_url,
            "platform": row.platform,
            "scheme": row.scheme,
            "host": row.host,
            "repo_id": row.repo_id,
            "repo_key": row.repo_key,
            "repo_source": row.repo_source,
            "path": row.path,
            "line": row.line,
            "file_url": file_url,
            "file_ref": file_ref,
            "source_ref_kind": row.source_ref_kind,
            "scope": row.scope,
            "blob_oid": row.blob_oid,
            "discovery_query": row.discovery_query,
            "run_id": row.run_id,
            "fingerprint": row.fingerprint,
        },
    });
    if listed && let Some(object) = payload.as_object_mut() {
        object.insert("occurrence_count".to_owned(), json!(row.occurrence_count));
    }
    payload
}

async fn load_finding(state: &AppState, finding_id: i64) -> ApiResult<FindingRow> {
    state
        .panel_store
        .find_finding(finding_id)
        .await
        .map_err(|error| ApiError::from_store(&error, "findings.get"))?
        .ok_or_else(|| ApiError::not_found("finding not found"))
}

fn parse_finding_id(value: &str) -> ApiResult<i64> {
    value
        .parse::<i64>()
        .map_err(|_| ApiError::not_found("finding not found"))
}

/// `GET /api/findings`.
///
/// # Errors
///
/// `401`; `422` for invalid paging/sort/dedupe; `500` on store failure.
pub async fn list_findings(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<FindingQuery>,
) -> ApiResult<Json<Value>> {
    let filter = query.into_filter()?;
    let page = state
        .panel_store
        .list_findings(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "findings.list"))?;
    let items: Vec<Value> = page
        .items
        .iter()
        .map(|row| finding_json(row, true))
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": page.total,
        "page": filter.page,
        "page_size": filter.page_size,
    })))
}

/// `GET /api/findings/{finding_id}`.
///
/// # Errors
///
/// `401`; `404 {"detail":"finding not found"}` (also for non-integer paths).
pub async fn get_finding(
    State(state): State<AppState>,
    _user: CurrentUser,
    axum::extract::Path(finding_id): axum::extract::Path<String>,
) -> ApiResult<Json<Value>> {
    let finding_id = parse_finding_id(&finding_id)?;
    let row = load_finding(&state, finding_id).await?;
    Ok(Json(finding_json(&row, false)))
}

/// `POST /api/findings/bulk`.
///
/// # Errors
///
/// `401`, `403` (CSRF), `404` when no id exists, `422` for invalid bodies.
pub async fn bulk_findings(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    ApiJson(payload): ApiJson<BulkFindingsRequest>,
) -> ApiResult<Json<Value>> {
    check_bound("ids", payload.ids.len(), 1, MAX_BULK_IDS)?;
    check_choice("action", &payload.action, &["set_state", "revalidate"])?;
    let requested_mode = payload.mode.trim().to_ascii_lowercase();
    check_choice("mode", &requested_mode, &["all", "auto", "quota", "models"])?;
    if !valid_manual_endpoint(&payload.endpoint) {
        return Err(ApiError::validation_field(
            "endpoint",
            "endpoint must be empty or an absolute http(s) URL",
        ));
    }
    if !payload.state.is_empty() {
        check_choice("state", &payload.state, &FINDING_STATES)?;
    }
    let mut ids = payload.ids.clone();
    ids.sort_unstable();
    ids.dedup();
    let rows = state
        .panel_store
        .findings_by_ids(&ids)
        .await
        .map_err(|error| ApiError::from_store(&error, "findings.bulk"))?;
    if rows.is_empty() {
        return Err(ApiError::not_found("findings not found"));
    }
    if payload.action == "set_state" {
        let state_value = if payload.state.is_empty() {
            "new"
        } else {
            payload.state.as_str()
        };
        let hit_ids: Vec<i64> = rows.iter().map(|row| row.id).collect();
        state
            .panel_store
            .update_finding_states(&hit_ids, state_value)
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.bulk_state"))?;
        state
            .audit(
                "finding.bulk_state",
                "",
                &context,
                json!({"count": rows.len(), "state": payload.state}),
            )
            .await;
        state.realtime.publish(
            "finding.updated",
            json!({"ids": hit_ids, "state": state_value}),
        );
        let updated = state
            .panel_store
            .findings_by_ids(&ids)
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.bulk"))?;
        let items: Vec<Value> = updated.iter().map(|row| finding_json(row, false)).collect();
        return Ok(Json(json!({"updated": rows.len(), "items": items})));
    }

    let mode = match requested_mode.as_str() {
        "quota" => ManualMode::Quota,
        "models" => ManualMode::Models,
        _ => ManualMode::All,
    };
    let mut groups: BTreeMap<(String, String), Vec<FindingRow>> = BTreeMap::new();
    for row in rows.iter().filter(|row| {
        !is_fake(row)
            && manual_validation_eligible(
                &row.status,
                &row.candidate_class,
                &row.key_verdict,
                row.is_canary,
            )
    }) {
        groups
            .entry((row.provider.clone(), row.fingerprint.clone()))
            .or_default()
            .push(row.clone());
    }
    if groups.is_empty() {
        return Ok(Json(json!({
            "updated": 0,
            "items": [],
            "skipped": rows.len(),
        })));
    }
    if state.db.is_some() {
        let total_rows = rows.len();
        let db = state.db.as_ref().ok_or_else(ApiError::internal)?;
        if !manual::worker_online(db.pool())
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.bulk_validate"))?
        {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "validation worker is offline",
            ));
        }
        let groups: Vec<Vec<FindingRow>> = groups.into_values().collect();
        let mut targets = Vec::new();
        for group in groups {
            let representative = &group[0];
            let key = finding_raw_key(&state, representative)
                .await
                .unwrap_or_default();
            if key.is_empty() {
                continue;
            }
            let ids: Vec<i64> = group.iter().map(|row| row.id).collect();
            let options = ManualOptions {
                mode: requested_mode.clone(),
                endpoint: payload.endpoint.clone(),
                headers: payload.headers.clone(),
                routes: payload.routes.clone(),
                api_key: key,
            };
            let Some(group_id) = manual::enqueue_many(
                db.pool(),
                &state.sealer,
                &ids,
                &options,
                0.0,
                manual_request_ttl(Duration::from_secs_f64(
                    state.config.manual_validation_timeout.max(1.0),
                )),
            )
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.bulk_validate"))?
            else {
                continue;
            };
            targets.push((ids, group_id));
        }

        let wait_timeout = Duration::from_secs_f64(state.config.manual_validation_timeout.max(1.0));
        let results = futures::stream::iter(targets)
            .map(|(ids, group_id)| {
                let state = state.clone();
                async move {
                    let report = manual::wait_for_group(&state, group_id, wait_timeout)
                        .await
                        .ok();
                    (ids, report)
                }
            })
            .buffer_unordered(BULK_CONCURRENCY)
            .collect::<Vec<(Vec<i64>, Option<crate::validations::ManualReport>)>>()
            .await;

        let mut updated = 0_usize;
        let mut items = Vec::new();
        for (ids, report) in results {
            let Some(report) = report else {
                continue;
            };
            for finding_id in ids {
                let Ok(Some(finding)) = state.panel_store.find_finding(finding_id).await else {
                    continue;
                };
                updated += 1;
                items.push(json!({
                    "finding_id": finding_id,
                    "status": public_validation_status(&report.status),
                    "method": report.method,
                    "quota_status": public_quota_status(&report.quota_status),
                    "run_id": finding.run_id,
                }));
                state.realtime.publish(
                    "finding.updated",
                    json!({"finding_id": finding_id, "run_id": finding.run_id}),
                );
            }
        }
        state
            .audit(
                "finding.bulk_validate",
                "",
                &context,
                json!({
                    "count": updated,
                    "mode": payload.mode,
                    "endpoint": payload.endpoint,
                }),
            )
            .await;
        state.realtime.publish(
            "validation.updated",
            json!({"count": updated, "bulk": true}),
        );
        return Ok(Json(json!({
            "updated": updated,
            "items": items,
            "skipped": total_rows - updated,
        })));
    }
    let request = ManualRequest {
        mode,
        endpoint: payload.endpoint.clone(),
        headers: payload.headers.clone(),
        routes: payload.routes.clone(),
    };
    let total_rows = rows.len();
    let outcomes: Vec<(Vec<i64>, crate::validations::ManualReport)> =
        futures::stream::iter(groups.into_values())
            .map(|group| {
                let state = state.clone();
                let request = request.clone();
                async move {
                    let ids: Vec<i64> = group.iter().map(|row| row.id).collect();
                    let representative = group[0].clone();
                    let key = finding_raw_key(&state, &representative)
                        .await
                        .unwrap_or_default();
                    if key.is_empty() {
                        return (ids, None);
                    }
                    let report = tokio::task::spawn_blocking(move || {
                        manual_validate(&state, &representative, &key, &request)
                    })
                    .await
                    .ok();
                    (ids, report)
                }
            })
            .buffer_unordered(BULK_CONCURRENCY)
            .collect::<Vec<(Vec<i64>, Option<crate::validations::ManualReport>)>>()
            .await
            .into_iter()
            .filter_map(|(ids, report)| report.map(|report| (ids, report)))
            .collect();

    let mut updated = 0_usize;
    let mut items: Vec<Value> = Vec::new();
    for (ids, report) in &outcomes {
        for finding_id in ids {
            let finding = match state.panel_store.find_finding(*finding_id).await {
                Ok(Some(finding)) => finding,
                _ => continue,
            };
            let write = validation_write(&finding, report, "");
            match state.panel_store.apply_validation(&write).await {
                Ok(record) => {
                    updated += 1;
                    items.push(json!({
                        "finding_id": finding_id,
                        "status": public_validation_status(&record.status),
                        "method": record.method,
                        "quota_status": public_quota_status(&record.quota_status),
                    }));
                    state.realtime.publish(
                        "finding.updated",
                        json!({"finding_id": finding_id, "run_id": finding.run_id}),
                    );
                }
                Err(error) => {
                    tracing::warn!(%error, finding_id, "bulk revalidation failed to persist");
                }
            }
        }
    }
    state
        .audit(
            "finding.bulk_validate",
            "",
            &context,
            json!({
                "count": updated,
                "mode": payload.mode,
                "endpoint": payload.endpoint,
            }),
        )
        .await;
    state.realtime.publish(
        "validation.updated",
        json!({"count": updated, "bulk": true}),
    );
    Ok(Json(json!({
        "updated": updated,
        "items": items,
        "skipped": total_rows - updated,
    })))
}

/// `POST /api/findings/{finding_id}/validate`.
///
/// # Errors
///
/// `400` when no temporary or stored/credential key is available; `401`; `403`;
/// `404`; `422`;
/// `503` when the durable worker is offline; `504` when the wait times out.
pub async fn validate_finding(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    axum::extract::Path(finding_id): axum::extract::Path<String>,
    ApiJson(payload): ApiJson<ManualValidationRequest>,
) -> ApiResult<Json<Value>> {
    let finding_id = parse_finding_id(&finding_id)?;
    let mode = ManualMode::parse(&payload.mode)?;
    if !valid_manual_endpoint(&payload.endpoint) {
        return Err(ApiError::validation_field(
            "endpoint",
            "endpoint must be empty or an absolute http(s) URL",
        ));
    }
    let finding = load_finding(&state, finding_id).await?;
    if is_fake(&finding) {
        state
            .audit(
                "finding.manual_validate_skipped_fake",
                &finding_id.to_string(),
                &context,
                json!({"reason": "skipped_fake"}),
            )
            .await;
        return Ok(Json(json!({
            "skipped": true,
            "reason": "skipped_fake",
            "finding": finding_json(&finding, false),
            "manual": {
                "status": "FAKE",
                "method": "none",
                "http_status": 0,
                "endpoint": "",
                "latency_ms": 0,
                "quota_status": "NOT_APPLICABLE",
                "quota_kind": "",
                "quota_raw": "",
                "error": "skipped_fake",
                "attempts": [],
                "models": [],
                "selected_model": "",
                "failed_models": [],
                "raw_payload": "",
            },
        })));
    }
    if !manual_validation_eligible(
        &finding.status,
        &finding.candidate_class,
        &finding.key_verdict,
        finding.is_canary,
    ) {
        return Err(ApiError::validation_field(
            "finding_id",
            "finding is not eligible for manual validation",
        ));
    }
    let api_key = if payload.api_key.trim().is_empty() {
        finding_raw_key(&state, &finding).await?
    } else {
        payload.api_key.trim().to_owned()
    };
    if api_key.is_empty() {
        return Err(ApiError::bad_request(
            "当前保存的 Key 无法解密：PANEL_SECRET_KEY 与该 finding 加密时使用的密钥不一致。\
             请在“临时 Key”输入框粘贴原 Key，或重新扫描生成新 finding。",
        ));
    }
    let request = ManualRequest {
        mode,
        endpoint: payload.endpoint.clone(),
        headers: payload.headers.clone(),
        routes: payload.routes.clone(),
    };
    let report = if state.db.is_none() {
        manual::validate_in_memory(&state, &finding, api_key.clone(), request).await?
    } else {
        let db = state.db.as_ref().ok_or_else(ApiError::internal)?;
        let pool = db.pool();
        if !manual::worker_online(pool)
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.validate"))?
        {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "validation worker is offline",
            ));
        }
        let options = ManualOptions {
            mode: payload.mode.clone(),
            endpoint: payload.endpoint.clone(),
            headers: payload.headers.clone(),
            routes: payload.routes.clone(),
            api_key: api_key.clone(),
        };
        let wait_timeout = Duration::from_secs_f64(state.config.manual_validation_timeout.max(1.0));
        let ttl = manual_request_ttl(wait_timeout);
        let Some(group_id) = manual::enqueue(pool, &state.sealer, finding_id, &options, 0.0, ttl)
            .await
            .map_err(|error| ApiError::from_store(&error, "findings.validate"))?
        else {
            return Err(ApiError::validation_field(
                "finding_id",
                "finding is not eligible for validation",
            ));
        };
        manual::wait_for_group(&state, group_id, wait_timeout).await?
    };
    let updated = load_finding(&state, finding_id).await?;
    state
        .audit(
            "finding.manual_validate",
            &finding_id.to_string(),
            &context,
            json!({
                "mode": payload.mode,
                "endpoint": redacted_endpoint(&report),
                "api_key_fingerprint": key_fingerprint(&api_key),
                "header_count": payload.headers.len(),
                "status": public_validation_status(&report.status),
                "method": report.method,
            }),
        )
        .await;
    state.realtime.publish(
        "finding.updated",
        json!({"finding_id": finding_id, "run_id": finding.run_id}),
    );
    state
        .realtime
        .publish("validation.updated", json!({"finding_id": finding_id}));
    Ok(Json(manual_success_json(&updated, &report)))
}

fn manual_request_ttl(wait_timeout: Duration) -> Duration {
    wait_timeout.saturating_mul(4).max(Duration::from_secs(300))
}

fn redacted_endpoint(report: &crate::validations::ManualReport) -> String {
    report.endpoint.clone()
}

/// Build the 0.3.0 manual-validation response envelope.
pub(crate) fn manual_success_json(
    finding: &FindingRow,
    report: &crate::validations::ManualReport,
) -> Value {
    let mut manual = report.to_json();
    if let Some(validation) = &finding.validation
        && let Some(object) = manual.as_object_mut()
    {
        object.insert("status".to_owned(), json!(record_status(validation)));
        object.insert(
            "auth_status".to_owned(),
            json!(public_diagnostic_status(&validation.auth_status)),
        );
        object.insert(
            "capability_status".to_owned(),
            json!(public_diagnostic_status(&validation.capability_status)),
        );
        object.insert("method".to_owned(), json!(validation.method));
        object.insert("http_status".to_owned(), json!(validation.http_status));
        object.insert("endpoint".to_owned(), json!(validation.endpoint));
        object.insert("latency_ms".to_owned(), json!(validation.latency_ms));
        object.insert(
            "quota_status".to_owned(),
            json!(validation_quota_status(validation)),
        );
        object.insert("quota_limit".to_owned(), json!(validation.quota_limit));
        object.insert("quota_used".to_owned(), json!(validation.quota_used));
        object.insert(
            "quota_remaining".to_owned(),
            json!(validation.quota_remaining),
        );
        object.insert("quota_kind".to_owned(), json!(validation.quota_kind));
        object.insert("quota_raw".to_owned(), json!(validation.quota_raw));
        object.insert("quota_display".to_owned(), json!(quota_summary(validation)));
        object.insert("error".to_owned(), json!(validation.error));
        object.insert(
            "checked_at".to_owned(),
            json!(validation.checked_at.map_or_else(String::new, iso_utc)),
        );
        object.insert("attempts".to_owned(), validation.attempts.clone());
    }
    json!({
        "finding": finding_json(finding, false),
        "manual": manual,
    })
}

/// `POST /api/findings/{finding_id}/reveal` (explicit plaintext exception).
///
/// # Errors
///
/// `401`, `403` (CSRF), `404`.
pub async fn reveal_finding(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    axum::extract::Path(finding_id): axum::extract::Path<String>,
) -> ApiResult<Json<Value>> {
    let finding_id = parse_finding_id(&finding_id)?;
    let finding = load_finding(&state, finding_id).await?;
    let raw_key = finding_raw_key(&state, &finding).await?;
    let line_text = state.sealer.open(&finding.line_text_encrypted);
    state
        .audit(
            "finding.reveal",
            &finding_id.to_string(),
            &context,
            json!({"repo": finding.repo, "path": finding.path}),
        )
        .await;
    Ok(Json(json!({
        "raw_key": raw_key,
        "line_text": line_text,
    })))
}

/// `PUT /api/findings/{finding_id}/state`.
///
/// # Errors
///
/// `401`, `403` (CSRF), `404`, `422` for an unknown state.
pub async fn update_finding_state(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    axum::extract::Path(finding_id): axum::extract::Path<String>,
    ApiJson(payload): ApiJson<StateRequest>,
) -> ApiResult<Json<Value>> {
    let finding_id = parse_finding_id(&finding_id)?;
    check_choice("state", &payload.state, &FINDING_STATES)?;
    load_finding(&state, finding_id).await?;
    state
        .panel_store
        .update_finding_states(&[finding_id], &payload.state)
        .await
        .map_err(|error| ApiError::from_store(&error, "findings.state"))?;
    state
        .audit(
            "finding.state",
            &finding_id.to_string(),
            &context,
            json!({"state": payload.state}),
        )
        .await;
    state.realtime.publish(
        "finding.updated",
        json!({"finding_id": finding_id, "state": payload.state}),
    );
    let row = load_finding(&state, finding_id).await?;
    Ok(Json(finding_json(&row, false)))
}

fn csv_safe(value: &str) -> String {
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{value}")
    } else {
        value.to_owned()
    }
}

fn csv_field(value: &str) -> String {
    if value.contains(['"', ',', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

/// `GET /api/findings/export` (CSV, 34 columns, CRLF, no BOM).
///
/// # Errors
///
/// `401`; `403 {"detail":"CSRF token missing or invalid"}` when `masked=false`
/// without a matching CSRF pair; `422`; `500`.
pub async fn export_findings(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    headers: HeaderMap,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<ExportQuery>,
) -> ApiResult<Response> {
    let masked = query.mask();
    if !masked && !csrf_ok(&state, &headers) {
        return Err(ApiError::forbidden("CSRF token missing or invalid"));
    }
    let filter = query.to_filter();
    let rows = state
        .panel_store
        .export_findings(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "findings.export"))?;
    let mut body = String::new();
    body.push_str(&EXPORT_COLUMNS.join(","));
    body.push_str("\r\n");
    for row in &rows {
        let (repo_url, file_url, source_ref) = source_urls(row);
        let key = if masked {
            row.masked_key.clone()
        } else {
            state.sealer.open(&row.raw_key_encrypted)
        };
        let join = |value: &Value| {
            value
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().unwrap_or_default().to_owned())
                        .collect::<Vec<String>>()
                        .join(";")
                })
                .unwrap_or_default()
        };
        let reasons = join(&row.reasons);
        let context_flags = join(&row.context_flags);
        let candidate_reasons = join(&row.candidate_reasons);
        let fields = [
            csv_safe(&row.repo),
            csv_safe(&row.platform),
            csv_safe(&row.scheme),
            csv_safe(&row.host),
            row.repo_id
                .map(|value| value.to_string())
                .unwrap_or_default(),
            csv_safe(&row.repo_key),
            csv_safe(&row.web_url),
            csv_safe(&row.provider),
            csv_safe(&row.key_type),
            csv_safe(&row.candidate_class),
            csv_safe(&row.key_verdict),
            csv_safe(&row.context_class),
            csv_safe(&context_flags),
            csv_safe(&candidate_reasons),
            csv_safe(&row.filter_version),
            csv_safe(&row.base_url_hint),
            csv_safe(&row.route_hint),
            csv_safe(&row.status),
            csv_safe(&reasons),
            csv_safe(&key),
            csv_safe(&row.fingerprint),
            csv_safe(&row.path),
            row.line.to_string(),
            csv_safe(&row.scope),
            repo_url,
            file_url,
            csv_safe(&source_ref),
            csv_safe(&row.source_ref_kind),
            csv_safe(&row.blob_oid),
            format!("{}", row.confidence),
            csv_safe(&row.match_reason),
            csv_safe(&public_validation_status(&row.validation_status)),
            csv_safe(&public_quota_status(&row.quota_status)),
            csv_safe(&row.quota_kind),
        ];
        body.push_str(
            &fields
                .iter()
                .map(|field| csv_field(field))
                .collect::<Vec<String>>()
                .join(","),
        );
        body.push_str("\r\n");
    }
    state
        .audit(
            "finding.export",
            "",
            &context,
            json!({"masked": masked, "count": rows.len()}),
        )
        .await;
    let filename = if masked {
        "findings-masked.csv"
    } else {
        "findings-raw.csv"
    };
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\""))
        .map_err(|_| ApiError::internal())?;
    Ok((
        StatusCode::OK,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            ),
            (CONTENT_DISPOSITION, disposition),
        ],
        body,
    )
        .into_response())
}

/// timestamp helper for tests.
#[must_use]
pub fn now_iso() -> String {
    iso_utc(Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::ValidationRow;

    fn finding() -> FindingRow {
        FindingRow {
            id: 1,
            run_id: "run-1".to_owned(),
            run_status: "completed".to_owned(),
            repo: "acme/demo".to_owned(),
            platform: "gitee".to_owned(),
            scheme: "https".to_owned(),
            host: "gitee.com".to_owned(),
            repo_id: None,
            repo_key: String::new(),
            web_url: "https://gitee.com/acme/demo".to_owned(),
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
            raw_key_encrypted: "token".to_owned(),
            line_text_encrypted: String::new(),
            masked_key: "sk-pro****abcd".to_owned(),
            fingerprint: "fingerprint".to_owned(),
            blob_oid: String::new(),
            source_ref: "master".to_owned(),
            source_ref_kind: "branch".to_owned(),
            source_url: "https://gitee.com/acme/demo/blob/master/config/settings.env#L12"
                .to_owned(),
            path: "config/settings.env".to_owned(),
            line: 12,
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

    #[test]
    fn finding_shape_keeps_the_masked_key_and_source_info() {
        let payload = finding_json(&finding(), false);
        assert_eq!(payload["raw_key"], payload["masked_key"]);
        assert_eq!(payload["repo_url"], "https://gitee.com/acme/demo");
        assert_eq!(
            payload["file_url"],
            "https://gitee.com/acme/demo/blob/master/config/settings.env#L12"
        );
        assert_eq!(payload["outcome"], "pending");
        assert_eq!(payload["source_info"]["fingerprint"], "fingerprint");
        assert!(payload.get("occurrence_count").is_none());
        let listed = finding_json(&finding(), true);
        assert_eq!(listed["occurrence_count"], 1);
    }

    #[test]
    fn outcomes_follow_the_0_3_0_priority() {
        let mut fake = finding();
        fake.status = "LIKELY_FAKE".to_owned();
        assert_eq!(outcome(&fake), "fake");

        let mut valid = finding();
        valid.validation_status = "VALID".to_owned();
        assert_eq!(outcome(&valid), "valid");

        let mut limited = finding();
        limited.validation_status = "VALID_LIMITED".to_owned();
        assert_eq!(outcome(&limited), "valid");

        let mut invalid = finding();
        invalid.validation_status = "RATE_LIMITED".to_owned();
        assert_eq!(outcome(&invalid), "invalid");

        let mut unknown = finding();
        unknown.validation_status = "NO_ENDPOINT".to_owned();
        assert_eq!(outcome(&unknown), "pending");

        let mut no_quota = finding();
        no_quota.validation_status = "VALID_NO_QUOTA".to_owned();
        assert_eq!(outcome(&no_quota), "valid");

        let mut checking = finding();
        checking.run_status = "running".to_owned();
        assert_eq!(outcome(&checking), "checking");
    }

    #[test]
    fn validation_record_takes_priority_over_the_finding_column() {
        let mut row = finding();
        row.validation_status = "VALID".to_owned();
        row.validation = Some(ValidationRow {
            id: 7,
            run_id: "run-1".to_owned(),
            finding_id: Some(1),
            provider: "openai".to_owned(),
            credential_id: None,
            route_id: None,
            cache_key: String::new(),
            status: "INVALID".to_owned(),
            auth_status: "AUTH_INVALID".to_owned(),
            capability_status: "CAPABILITY_UNPROVEN".to_owned(),
            method: "manual_models".to_owned(),
            http_status: 401,
            endpoint: "https://api.openai.com/v1".to_owned(),
            latency_ms: 12,
            quota_limit: String::new(),
            quota_used: String::new(),
            quota_remaining: String::new(),
            quota_status: String::new(),
            quota_kind: String::new(),
            quota_raw: String::new(),
            attempts: json!([]),
            error: "unauthorized".to_owned(),
            checked_at: Some(Utc::now()),
            unprobed_routes: 0,
        });
        assert_eq!(outcome(&row), "invalid");
        let payload = finding_json(&row, false);
        assert_eq!(payload["validation_status"], "INVALID");
        assert_eq!(payload["validation"]["status"], "INVALID");
        assert_eq!(payload["validation_error"], "unauthorized");
    }

    #[test]
    fn legacy_quota_attempt_failure_is_not_projected_as_no_endpoint() {
        let mut row = finding();
        row.provider = "deepseek".to_owned();
        row.validation_status = "INVALID".to_owned();
        row.validation_method = "manual_models".to_owned();
        row.validation = Some(ValidationRow {
            id: 7,
            run_id: "run-1".to_owned(),
            finding_id: Some(1),
            provider: "deepseek".to_owned(),
            credential_id: None,
            route_id: None,
            cache_key: String::new(),
            status: "INVALID".to_owned(),
            auth_status: "AUTH_INVALID".to_owned(),
            capability_status: "CAPABILITY_UNPROVEN".to_owned(),
            method: "manual_models".to_owned(),
            http_status: 401,
            endpoint: "https://api.deepseek.com/models".to_owned(),
            latency_ms: 12,
            quota_limit: String::new(),
            quota_used: String::new(),
            quota_remaining: String::new(),
            quota_status: "QUOTA_NOT_APPLICABLE".to_owned(),
            quota_kind: "balance".to_owned(),
            quota_raw: String::new(),
            attempts: json!([
                {
                    "status_code": 401,
                    "provider": "deepseek",
                    "quota_endpoint": true,
                    "error": "quota endpoint returned http 401"
                },
                {
                    "status_code": 401,
                    "provider": "deepseek",
                    "models_endpoint": true,
                    "error": "model list rejected the key (http 401)"
                }
            ]),
            error: "model list rejected the key (http 401)".to_owned(),
            checked_at: Some(Utc::now()),
            unprobed_routes: 0,
        });

        let payload = finding_json(&row, false);
        assert_eq!(payload["display_status"], "invalid");
        assert_eq!(payload["validation"]["quota_status"], "QUOTA_ERROR");
        assert_eq!(payload["quota_display"], "额度查询失败");
        assert_eq!(payload["quota_summary"], "额度查询失败");
    }

    #[test]
    fn legacy_python_attempts_also_recover_quota_failure() {
        let mut row = finding();
        row.provider = "deepseek".to_owned();
        row.validation_status = "VALID".to_owned();
        row.validation_method = "manual_models".to_owned();
        row.validation = Some(ValidationRow {
            id: 8,
            run_id: "run-1".to_owned(),
            finding_id: Some(1),
            provider: "deepseek".to_owned(),
            credential_id: None,
            route_id: None,
            cache_key: String::new(),
            status: "VALID".to_owned(),
            auth_status: "AUTH_VALID".to_owned(),
            capability_status: "CAPABILITY_OK".to_owned(),
            method: "manual_models".to_owned(),
            http_status: 200,
            endpoint: "https://api.deepseek.com/v1/chat/completions".to_owned(),
            latency_ms: 50,
            quota_limit: String::new(),
            quota_used: String::new(),
            quota_remaining: String::new(),
            quota_status: "QUOTA_NOT_APPLICABLE".to_owned(),
            quota_kind: "balance".to_owned(),
            quota_raw: String::new(),
            attempts: json!([
                {
                    "stage": "quota",
                    "method": "GET",
                    "url": "https://api.deepseek.com/user/balance",
                    "auth": "",
                    "model": "",
                    "page": 0,
                    "http_status": 200,
                    "status_text": "OK",
                    "status": "UNKNOWN",
                    "latency_ms": 12,
                    "error": "quota schema mismatch: balance_infos missing",
                    "response": "{\"unexpected\":true}"
                },
                {
                    "stage": "model_probe",
                    "method": "POST",
                    "url": "https://api.deepseek.com/v1/chat/completions",
                    "auth": "",
                    "model": "deepseek-chat",
                    "page": 0,
                    "http_status": 200,
                    "status_text": "OK",
                    "status": "VALID",
                    "latency_ms": 40,
                    "error": "",
                    "response": "{}"
                }
            ]),
            error: String::new(),
            checked_at: Some(Utc::now()),
            unprobed_routes: 0,
        });

        let payload = finding_json(&row, false);
        assert_eq!(payload["validation"]["quota_status"], "QUOTA_ERROR");
        assert_eq!(payload["quota_display"], "额度查询失败");
        assert_eq!(payload["quota_summary"], "额度查询失败");
    }

    #[test]
    fn quota_summaries_match_the_chinese_strings() {
        let mut validation = ValidationRow {
            id: 1,
            run_id: "run-1".to_owned(),
            finding_id: Some(1),
            provider: "deepseek".to_owned(),
            credential_id: None,
            route_id: None,
            cache_key: String::new(),
            status: "VALID".to_owned(),
            auth_status: "AUTH_VALID".to_owned(),
            capability_status: "CAPABILITY_OK".to_owned(),
            method: "quota".to_owned(),
            http_status: 200,
            endpoint: String::new(),
            latency_ms: 1,
            quota_limit: String::new(),
            quota_used: String::new(),
            quota_remaining: String::new(),
            quota_status: "QUOTA_ERROR".to_owned(),
            quota_kind: String::new(),
            quota_raw: String::new(),
            attempts: json!([]),
            error: String::new(),
            checked_at: None,
            unprobed_routes: 0,
        };
        assert_eq!(quota_summary(&validation), "额度查询失败");
        validation.quota_status = "QUOTA_NOT_CHECKED".to_owned();
        assert_eq!(quota_summary(&validation), "额度未检查");
        validation.quota_status = "NO_QUOTA_ENDPOINT".to_owned();
        assert_eq!(quota_summary(&validation), "无额度接口");
        validation.quota_status = "QUOTA_OK".to_owned();
        validation.quota_raw =
            json!({"balance_infos": [{"total_balance": "12.5", "currency": "CNY"}]}).to_string();
        assert_eq!(quota_summary(&validation), "余额 12.5 CNY");
        validation.quota_raw = String::new();
        validation.quota_remaining = "42".to_owned();
        assert_eq!(quota_summary(&validation), "额度 42");
        validation.quota_remaining.clear();
        validation.quota_status = "QUOTA_ZERO".to_owned();
        assert_eq!(quota_summary(&validation), "无可用额度");
        validation.quota_status = "QUOTA_EXHAUSTED".to_owned();
        assert_eq!(quota_summary(&validation), "无可用额度");
    }

    #[test]
    fn csv_fields_escape_and_prefix_formulas() {
        assert_eq!(csv_safe("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_safe("-1"), "'-1");
        assert_eq!(csv_safe("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_field("plain"), "plain");
    }

    #[test]
    fn non_integer_paths_are_not_found() {
        assert!(parse_finding_id("abc").is_err());
        assert_eq!(parse_finding_id("12").expect("id"), 12);
    }

    #[test]
    fn manual_validation_request_accepts_the_original_panel_shape() {
        let payload: ManualValidationRequest = serde_json::from_value(json!({
            "mode": "all",
            "endpoint": "",
            "api_key": "",
            "headers": {},
            "routes": ["https://api.example.test/v1"],
        }))
        .expect("the 0.3.0 panel request must deserialize");

        assert_eq!(payload.mode, "all");
        assert_eq!(payload.routes, vec!["https://api.example.test/v1"]);
    }

    #[test]
    fn manual_validation_request_defaults_to_all_routes() {
        let payload: ManualValidationRequest =
            serde_json::from_value(json!({ "routes": [] })).expect("default request");
        assert_eq!(payload.mode, "all");
    }

    #[test]
    fn manual_requests_remain_queued_for_at_least_five_minutes() {
        assert_eq!(
            manual_request_ttl(Duration::from_secs(30)),
            Duration::from_secs(300)
        );
        assert_eq!(
            manual_request_ttl(Duration::from_secs(120)),
            Duration::from_secs(480)
        );
    }

    #[test]
    fn export_columns_are_the_0_3_0_order() {
        assert_eq!(EXPORT_COLUMNS.len(), 34);
        assert_eq!(EXPORT_COLUMNS[0], "repo");
        assert_eq!(EXPORT_COLUMNS[19], "raw_key");
        assert_eq!(EXPORT_COLUMNS[33], "quota_kind");
    }
}
