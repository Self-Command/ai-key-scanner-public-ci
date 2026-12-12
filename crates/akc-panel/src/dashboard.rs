//! `GET /api/dashboard/summary` and `/timeseries` (Task 5.7).
//!
//! The summary is one `count(*) FILTER` statement plus the two grouped counts
//! (`DESIGN.md` 6.2); the timeseries is a single grouped date scan.  Both are
//! served by [`crate::store::PanelStore`], so the PostgreSQL implementation can
//! push them down without the HTTP layer writing SQL.

use axum::Json;
use axum::extract::State;
use chrono::{Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{ApiError, ApiQuery, ApiResult, AppState};
use crate::auth::CurrentUser;
use crate::store::NameCount;

/// Default span of the dashboard timeseries.
pub const DEFAULT_DAYS: i64 = 14;

/// Smallest span the endpoint accepts (0.3.0 clamps instead of failing).
pub const MIN_DAYS: i64 = 1;

/// Largest span the endpoint accepts (0.3.0 clamps instead of failing).
pub const MAX_DAYS: i64 = 90;

/// Query of `GET /api/dashboard/timeseries`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TimeseriesQuery {
    /// Number of days, clamped to `1..=90`.
    pub days: Option<i64>,
}

fn counts_value(counts: &[NameCount]) -> Vec<Value> {
    counts
        .iter()
        .map(|entry| json!({"name": entry.name, "count": entry.count}))
        .collect()
}

/// `GET /api/dashboard/summary`.
///
/// # Errors
///
/// `401` without a session; `500` on store failure.
pub async fn summary(State(state): State<AppState>, _user: CurrentUser) -> ApiResult<Json<Value>> {
    let summary = state
        .panel_store
        .dashboard_summary()
        .await
        .map_err(|error| ApiError::from_store(&error, "dashboard.summary"))?;
    Ok(Json(json!({
        "runs_total": summary.runs_total,
        "active_runs": summary.active_runs,
        "findings_total": summary.findings_total,
        "survivors": summary.survivors,
        "valid": summary.valid,
        "repositories_total": summary.repositories_total,
        "validations_total": summary.validations_total,
        "coverage": summary.coverage,
        "by_provider": counts_value(&summary.by_provider),
        "by_status": counts_value(&summary.by_status),
    })))
}

/// `GET /api/dashboard/timeseries`: fixed `days` buckets ending today (UTC).
///
/// # Errors
///
/// `401` without a session; `422` when `days` is not an integer; `500` on store
/// failure.
pub async fn timeseries(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<TimeseriesQuery>,
) -> ApiResult<Json<Value>> {
    let days = query.days.unwrap_or(DEFAULT_DAYS).clamp(MIN_DAYS, MAX_DAYS);
    let now = Utc::now();
    let start = now - Duration::days(days - 1);
    let counts = state
        .panel_store
        .finding_timeseries(start)
        .await
        .map_err(|error| ApiError::from_store(&error, "dashboard.timeseries"))?;
    let by_date: std::collections::HashMap<&str, i64> = counts
        .iter()
        .map(|entry| (entry.name.as_str(), entry.count))
        .collect();
    let today = now.date_naive();
    let mut items = Vec::with_capacity(usize::try_from(days).unwrap_or(1));
    for offset in (0..days).rev() {
        let date = today - Duration::days(offset);
        let key = date.format("%Y-%m-%d").to_string();
        items.push(json!({
            "date": key,
            "count": by_date.get(key.as_str()).copied().unwrap_or(0),
        }));
    }
    Ok(Json(json!({ "items": items })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_clamped_like_the_0_3_0_code() {
        assert_eq!(0_i64.clamp(MIN_DAYS, MAX_DAYS), 1);
        assert_eq!(500_i64.clamp(MIN_DAYS, MAX_DAYS), 90);
        assert_eq!(DEFAULT_DAYS, 14);
    }
}
