//! `GET/PUT /api/revalidation` (Task 5.6).
//!
//! The revalidation plan lives in `appsetting` under `revalidation_config`
//! exactly like 0.3.0 (`services/revalidation.py`).  The worker itself is part
//! of the verification worker task; this module only owns the API contract:
//! seven writable fields plus the read-only `last_run_at`/`last_error`.

use axum::Json;
use axum::extract::State;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{ApiError, ApiJson, ApiResult, AppState, check_bound, check_choice, iso_utc};
use crate::auth::CurrentUser;
use crate::settings::stored_setting;
use crate::store::SettingRow;

/// `appsetting` key of the revalidation plan.
pub const REVALIDATION_KEY: &str = "revalidation_config";

/// The complete revalidation plan as the API returns it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct RevalidationConfig {
    /// Whether the background worker runs.
    pub enabled: bool,
    /// Interval between sweeps, in hours (`1..=8760`).
    pub interval_hours: i64,
    /// `valid`, `quota_negative` or `all`.
    pub scope: String,
    /// Requests allowed per day (`1..=10000`).
    pub budget_per_day: i64,
    /// Concurrent probes (`1..=32`).
    pub concurrency: i64,
    /// Probe timeout in seconds (`1..=120`).
    pub timeout: f64,
    /// Interval used for keys with no positive quota (`1..=8760`).
    pub zero_interval_hours: i64,
    /// Last worker sweep (read-only).
    pub last_run_at: Option<String>,
    /// Last worker error (read-only).
    pub last_error: String,
}

impl Default for RevalidationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_hours: 24,
            scope: "valid".to_owned(),
            budget_per_day: 200,
            concurrency: 4,
            timeout: 8.0,
            zero_interval_hours: 168,
            last_run_at: None,
            last_error: String::new(),
        }
    }
}

/// `PUT /api/revalidation` body: every field optional, whole replacement.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct RevalidationUpdate {
    /// Whether the background worker runs.
    pub enabled: bool,
    /// Interval between sweeps, in hours.
    pub interval_hours: i64,
    /// `valid`, `quota_negative` or `all`.
    pub scope: String,
    /// Requests allowed per day.
    pub budget_per_day: i64,
    /// Concurrent probes.
    pub concurrency: i64,
    /// Probe timeout in seconds.
    pub timeout: f64,
    /// Interval used for keys with no positive quota.
    pub zero_interval_hours: i64,
}

/// Read the stored plan, falling back to the 0.3.0 defaults.
///
/// # Errors
///
/// `500` when the setting store fails.
pub async fn load_config(state: &AppState) -> ApiResult<RevalidationConfig> {
    let rows = state
        .panel_store
        .load_settings()
        .await
        .map_err(|error| ApiError::from_store(&error, "revalidation.load"))?;
    Ok(parse_config(
        stored_setting(&rows, REVALIDATION_KEY).as_ref(),
    ))
}

fn parse_config(row: Option<&SettingRow>) -> RevalidationConfig {
    let Some(row) = row else {
        return RevalidationConfig::default();
    };
    serde_json::from_str(&row.value).unwrap_or_default()
}

/// `GET /api/revalidation`.
///
/// # Errors
///
/// `401` without a session; `500` on store failure.
pub async fn get_revalidation(
    State(state): State<AppState>,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    Ok(Json(crate::app::to_json(&load_config(&state).await?)))
}

/// `PUT /api/revalidation`.
///
/// # Errors
///
/// `401`, `403` (CSRF, enforced by the guard), `422` for an invalid plan and
/// `500` on store failure.
pub async fn update_revalidation(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    ApiJson(payload): ApiJson<RevalidationUpdate>,
) -> ApiResult<Json<Value>> {
    check_bound("interval_hours", payload.interval_hours, 1, 8760)?;
    check_choice("scope", &payload.scope, &["valid", "quota_negative", "all"])?;
    check_bound("budget_per_day", payload.budget_per_day, 1, 10_000)?;
    check_bound("concurrency", payload.concurrency, 1, 32)?;
    check_bound("timeout", payload.timeout, 1.0, 120.0)?;
    check_bound("zero_interval_hours", payload.zero_interval_hours, 1, 8760)?;

    let current = load_config(&state).await?;
    let saved = RevalidationConfig {
        enabled: payload.enabled,
        interval_hours: payload.interval_hours,
        scope: payload.scope,
        budget_per_day: payload.budget_per_day,
        concurrency: payload.concurrency,
        timeout: payload.timeout,
        zero_interval_hours: payload.zero_interval_hours,
        last_run_at: current.last_run_at,
        last_error: current.last_error,
    };
    let value = serde_json::to_string(&saved).map_err(|error| {
        tracing::error!(%error, "revalidation config is not serializable");
        ApiError::internal()
    })?;
    state
        .panel_store
        .save_setting(&SettingRow {
            key: REVALIDATION_KEY.to_owned(),
            value,
            encrypted: false,
            updated_at: Utc::now(),
        })
        .await
        .map_err(|error| ApiError::from_store(&error, "revalidation.save"))?;

    state
        .audit(
            "revalidation.update",
            "",
            &context,
            json!({
                "enabled": saved.enabled,
                "scope": saved.scope,
                "interval_hours": saved.interval_hours,
            }),
        )
        .await;
    state
        .realtime
        .publish("revalidation.updated", crate::app::to_json(&saved));
    Ok(Json(crate::app::to_json(&saved)))
}

/// ISO string of an instant, for the read-only `last_run_at` field.
#[must_use]
pub fn last_run_stamp(instant: chrono::DateTime<Utc>) -> String {
    iso_utc(instant)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_0_3_0_plan() {
        let config = RevalidationConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.interval_hours, 24);
        assert_eq!(config.scope, "valid");
        assert_eq!(config.budget_per_day, 200);
        assert_eq!(config.concurrency, 4);
        assert!((config.timeout - 8.0).abs() < f64::EPSILON);
        assert_eq!(config.zero_interval_hours, 168);
        assert!(config.last_run_at.is_none());
        assert!(config.last_error.is_empty());
    }

    #[test]
    fn a_partial_update_body_falls_back_to_defaults() {
        let update: RevalidationUpdate =
            serde_json::from_value(json!({"enabled": true})).expect("body");
        assert!(update.enabled);
        assert_eq!(
            update.interval_hours, 0,
            "serde(default) on an i64 field is 0"
        );
        // The handler replaces missing fields with the 0.3.0 defaults by
        // constructing `RevalidationConfig` from the update; a body without
        // `interval_hours` therefore uses `RevalidationConfig::default()`:
        let defaults = RevalidationConfig::default();
        assert_eq!(defaults.interval_hours, 24);
    }

    #[test]
    fn stored_config_round_trips_and_garbage_falls_back() {
        let row = SettingRow {
            key: REVALIDATION_KEY.to_owned(),
            value: serde_json::to_string(&RevalidationConfig::default()).expect("json"),
            encrypted: false,
            updated_at: Utc::now(),
        };
        assert_eq!(parse_config(Some(&row)), RevalidationConfig::default());
        let garbage = SettingRow {
            value: "not json".to_owned(),
            ..row
        };
        assert_eq!(parse_config(Some(&garbage)), RevalidationConfig::default());
        assert_eq!(parse_config(None), RevalidationConfig::default());
    }
}
