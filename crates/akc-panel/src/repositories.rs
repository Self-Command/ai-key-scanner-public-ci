//! `GET /api/repositories` and `GET /api/coverage` (Task 5.5).
//!
//! The coverage endpoint mirrors 0.3.0's four-step run selection and its
//! `summary.coverage` / live-derivation fallbacks (`fixtures/api/endpoints.md`
//! 8.2).  Repository identity is the cross-run `repo_key` row; the API shape is
//! the 0.3.0 one (`repo_url`, `metadata`, ...).

use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{ApiError, ApiQuery, ApiResult, AppState, iso_utc, non_empty, page_params};
use crate::auth::CurrentUser;
use crate::store::{LatestRun, RepositoryFilter, RunRecord};

/// Default page size of `GET /api/repositories`.
pub const DEFAULT_PAGE_SIZE: u32 = 50;

/// Largest accepted page size of `GET /api/repositories`.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Query of `GET /api/repositories`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RepositoryQuery {
    /// One-based page.
    pub page: Option<u32>,
    /// Page size.
    pub page_size: Option<u32>,
    /// `full_name` substring.
    pub q: Option<String>,
    /// Exact source.
    pub source: Option<String>,
}

/// Query of `GET /api/coverage`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CoverageQuery {
    /// Explicit run id; `None` picks the newest relevant run.
    pub run_id: Option<String>,
}

/// `GET /api/repositories`.
///
/// # Errors
///
/// `401` without a session; `422` for invalid paging; `500` on store failure.
pub async fn list_repositories(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<RepositoryQuery>,
) -> ApiResult<Json<Value>> {
    let (page, page_size) = page_params(
        query.page,
        query.page_size,
        DEFAULT_PAGE_SIZE,
        MAX_PAGE_SIZE,
    )?;
    let filter = RepositoryFilter {
        page,
        page_size,
        q: non_empty(query.q),
        source: non_empty(query.source),
    };
    let result = state
        .panel_store
        .list_repositories(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "repositories.list"))?;
    let items: Vec<Value> = result
        .items
        .iter()
        .map(|row| {
            let repo_url = format!(
                "https://gitee.com/{}",
                pct_encode_path(row.full_name.trim_matches('/'), true)
            );
            json!({
                "id": row.id,
                "repo_id": row.repo_id,
                "full_name": row.full_name,
                "repo_url": repo_url,
                "created_at": row.created_at,
                "first_seen_at": iso_utc(row.first_seen_at),
                "stars": row.stars,
                "forks": row.forks,
                "fork": row.fork,
                "source": row.source,
                "last_seen_run_id": row.last_seen_run_id,
                "metadata": row.metadata,
            })
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": result.total,
        "page": page,
        "page_size": page_size,
    })))
}

async fn select_run(state: &AppState, run_id: Option<String>) -> ApiResult<Option<RunRecord>> {
    if let Some(run_id) = run_id {
        return state
            .run_store
            .get_run(&run_id)
            .await
            .map_err(|error| ApiError::from_store(&error, "coverage.run"))
            .and_then(|run| run.ok_or_else(|| ApiError::not_found("run not found")))
            .map(Some);
    }
    for kind in [LatestRun::Active, LatestRun::Completed, LatestRun::Any] {
        let run = state
            .panel_store
            .latest_run(kind)
            .await
            .map_err(|error| ApiError::from_store(&error, "coverage.latest_run"))?;
        if run.is_some() {
            return Ok(run);
        }
    }
    Ok(None)
}

fn non_empty_object(value: Option<&Value>) -> Option<Value> {
    match value {
        Some(Value::Object(map)) if !map.is_empty() => value.cloned(),
        Some(Value::Array(items)) if !items.is_empty() => value.cloned(),
        _ => None,
    }
}

/// `GET /api/coverage`.
///
/// # Errors
///
/// `401`; `404 {"detail":"run not found"}` for an unknown explicit run; `500`
/// on store failure.
pub async fn coverage(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<CoverageQuery>,
) -> ApiResult<Json<Value>> {
    let run = select_run(&state, non_empty(query.run_id)).await?;
    let repositories_total = state
        .panel_store
        .repository_total()
        .await
        .map_err(|error| ApiError::from_store(&error, "coverage.repositories"))?;
    let by_source = state
        .panel_store
        .repository_source_counts()
        .await
        .map_err(|error| ApiError::from_store(&error, "coverage.by_source"))?;
    let by_source: Vec<Value> = by_source
        .iter()
        .map(|entry| json!({"name": entry.name, "count": entry.count}))
        .collect();
    let Some(run) = run else {
        return Ok(Json(json!({
            "latest_run_id": "",
            "run_status": "",
            "run_created_at": null,
            "run_started_at": null,
            "run_finished_at": null,
            "run_error": "",
            "params": {},
            "progress": {},
            "coverage": {},
            "source_health": {},
            "repositories_total": repositories_total,
            "by_source": by_source,
            "run_by_source": [],
        })));
    };
    let summary = non_empty_object(Some(&run.summary)).unwrap_or_else(|| json!({}));
    let events = state
        .panel_store
        .run_events(&run.id)
        .await
        .map_err(|error| ApiError::from_store(&error, "coverage.events"))?;
    let live_coverage = live_coverage(&run.params, &run.status);
    let coverage = non_empty_object(summary.get("coverage")).unwrap_or(live_coverage);
    let source_health = non_empty_object(
        summary
            .get("summary")
            .and_then(|summary| summary.get("source_health")),
    )
    .unwrap_or_else(|| live_source_health(&run.params, &events));
    let run_by_source: Vec<Value> = run_source_counts(&events)
        .into_iter()
        .map(|(name, count)| json!({"name": name, "count": count}))
        .collect();
    Ok(Json(json!({
        "latest_run_id": run.id,
        "run_status": run.status,
        "run_created_at": iso_utc(run.created_at),
        "run_started_at": run.started_at.map(iso_utc),
        "run_finished_at": run.finished_at.map(iso_utc),
        "run_error": run.error,
        "params": run.params,
        "progress": run.progress,
        "coverage": coverage,
        "source_health": source_health,
        "repositories_total": repositories_total,
        "by_source": by_source,
        "run_by_source": run_by_source,
    })))
}

/// The live coverage projection of 0.3.0 `_live_coverage`.
#[must_use]
pub fn live_coverage(params: &Value, status: &str) -> Value {
    if !params.is_object() || params.as_object().is_some_and(serde_json::Map::is_empty) {
        return json!({});
    }
    let mode = params
        .get("scan_mode")
        .and_then(Value::as_str)
        .unwrap_or("head");
    let advanced: Vec<String> = params
        .get("advanced_args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let value = |flag: &str| -> String {
        advanced
            .iter()
            .position(|argument| argument == flag)
            .and_then(|index| advanced.get(index + 1).cloned())
            .unwrap_or_default()
    };
    let head_mode = params
        .get("head_mode")
        .and_then(Value::as_str)
        .unwrap_or("shallow");
    if mode == "full-history" {
        let mut bounds = serde_json::Map::new();
        for (key, flag) in [
            ("branch", "--branch"),
            ("since", "--history-since"),
            ("since_hours", "--history-since-hours"),
            ("since_commit", "--history-since-commit"),
            ("until", "--history-until"),
            ("max_commits", "--history-max-commits"),
            ("pages", "--history-pages"),
        ] {
            let item = value(flag);
            if !item.is_empty() {
                bounds.insert(key.to_owned(), Value::String(item));
            }
        }
        let exhaustive = if bounds.is_empty() {
            Value::Null
        } else {
            Value::Bool(false)
        };
        let note = if matches!(status, "queued" | "running" | "stopping") {
            "扫描仍在运行，最终完整性以 report.json 为准。"
        } else {
            "历史边界来自任务参数；最终完整性以报告为准。"
        };
        return json!({
            "mode": "full_history_only",
            "head_coverage": "disabled (full-history mode)",
            "history_coverage": "Kingfisher full history; live bounds from task parameters",
            "history_bounds": bounds,
            "exhaustive_full_history": exhaustive,
            "exhaustive_note": note,
            "detector": "Kingfisher",
        });
    }
    json!({
        "mode": "head_only",
        "head_coverage": if head_mode == "api" {
            "Gitee API default branch tree; truncated tree is flagged"
        } else {
            "shallow clone / Kingfisher HEAD; truncated tree is flagged"
        },
        "history_coverage": "disabled (HEAD-only mode)",
        "history_bounds": [],
        "exhaustive_full_history": false,
        "exhaustive_note": "本次只扫描 HEAD，不扫描历史。",
        "detector": if head_mode == "api" {
            "builtin rules via Gitee tree/blob API"
        } else {
            "builtin rules + Kingfisher HEAD"
        },
    })
}

/// Live `source_health` projection (0.3.0 `_live_source_health`).
#[must_use]
pub fn live_source_health(params: &Value, events: &[(String, Value)]) -> Value {
    let mut sources = serde_json::Map::new();
    let mut discovered = 0_i64;
    let mut eligible = 0_i64;
    let mut health = json!({});
    for (event, payload) in events {
        if event == "repo_discovered" {
            discovered += 1;
            let source = payload
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let current = sources
                .entry(source.to_owned())
                .or_insert_with(|| json!({"queries": 0, "hits": 0, "eligible": 0, "errors": 0}));
            if let Some(object) = current.as_object_mut() {
                if let Some(hits) = object.get_mut("hits") {
                    *hits = json!(hits.as_i64().unwrap_or(0) + 1);
                }
                if let Some(eligible) = object.get_mut("eligible") {
                    *eligible = json!(eligible.as_i64().unwrap_or(0) + 1);
                }
            }
        } else if event == "discovery_done" {
            if let Some(value) = payload.get("health").filter(|value| value.is_object()) {
                health = value.clone();
                if let Some(found) = health.get("sources").and_then(Value::as_object) {
                    sources.clone_from(found);
                }
            }
            if let Some(value) = payload.get("discovered").and_then(Value::as_i64) {
                eligible = value;
            }
        }
    }
    let since_days = params.get("since_days").cloned().unwrap_or(json!(""));
    json!({
        "live": true,
        "since_days": since_days,
        "sources": sources,
        "candidates_seen": discovered,
        "eligible": eligible,
        "coverage_note": "运行中实时聚合；任务完成后由 report.json 覆盖。",
        "health": health,
    })
}

/// `repo_discovered` counts by source (0.3.0 `_run_source_counts`).
#[must_use]
pub fn run_source_counts(events: &[(String, Value)]) -> Vec<(String, i64)> {
    let mut counts: std::collections::BTreeMap<String, i64> = std::collections::BTreeMap::new();
    for (event, payload) in events {
        if event != "repo_discovered" {
            continue;
        }
        let source = payload
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        *counts.entry(source).or_insert(0) += 1;
    }
    let mut counts: Vec<(String, i64)> = counts.into_iter().collect();
    counts.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
    counts
}

/// Percent-encode a path, keeping `/` when `keep_slash` (0.3.0 `urllib.quote`).
#[must_use]
pub fn pct_encode_path(value: &str, keep_slash: bool) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                encoded.push(char::from(byte));
            }
            b'/' if keep_slash => encoded.push('/'),
            other => {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{other:02X}");
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_coverage_is_derived_from_the_run_parameters() {
        let coverage = live_coverage(&json!({"scan_mode": "head", "head_mode": "api"}), "running");
        assert_eq!(coverage["mode"], json!("head_only"));
        assert_eq!(coverage["exhaustive_full_history"], json!(false));
        assert!(
            coverage["head_coverage"]
                .as_str()
                .unwrap_or_default()
                .contains("Gitee API")
        );
        assert_eq!(live_coverage(&json!({}), ""), json!({}));
    }

    #[test]
    fn full_history_bounds_come_from_advanced_arguments() {
        let coverage = live_coverage(
            &json!({
                "scan_mode": "full-history",
                "advanced_args": ["--branch", "dev", "--history-pages", "3"],
            }),
            "completed",
        );
        assert_eq!(coverage["mode"], json!("full_history_only"));
        assert_eq!(coverage["history_bounds"]["branch"], json!("dev"));
        assert_eq!(coverage["history_bounds"]["pages"], json!("3"));
        assert_eq!(coverage["exhaustive_full_history"], json!(false));
    }

    #[test]
    fn source_health_aggregates_discovered_events() {
        let events = vec![
            ("repo_discovered".to_owned(), json!({"source": "keyword"})),
            ("repo_discovered".to_owned(), json!({"source": "keyword"})),
            ("repo_discovered".to_owned(), json!({"source": "manual"})),
            (
                "discovery_done".to_owned(),
                json!({"discovered": 3, "health": {"sources": {"keyword": {"hits": 2}}}}),
            ),
        ];
        let health = live_source_health(&json!({"since_days": 7}), &events);
        assert_eq!(health["live"], json!(true));
        assert_eq!(health["sources"]["keyword"]["hits"], json!(2));
        assert_eq!(health["eligible"], json!(3));
        let counts = run_source_counts(&events);
        assert_eq!(counts[0], ("keyword".to_owned(), 2));
    }

    #[test]
    fn urls_keep_their_slashes() {
        assert_eq!(pct_encode_path("owner/name", true), "owner/name");
        assert_eq!(
            pct_encode_path("owner/名 字", true),
            "owner/%E5%90%8D%20%E5%AD%97"
        );
    }
}
