//! `GET/PUT /api/schedule` and `POST /api/schedule/run-now` (Task 5.6).
//!
//! The schedule lives in `appsetting` under `schedule_config`, exactly like
//! 0.3.0 (`services/scheduler.py`).  `next_run_at` is computed in the panel's
//! local timezone and serialized as an offset-aware RFC 3339 string
//! (`fixtures/api/endpoints.md` 0.5), while runs themselves stay UTC.

use axum::Json;
use axum::extract::State;
use chrono::{Datelike, Duration, Local, SecondsFormat, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{ApiError, ApiJson, ApiResult, AppState, check_bound, check_choice, to_json};
use crate::auth::CurrentUser;
use crate::runs::{RunView, ScanRequest, launch_run};
use crate::settings::stored_setting;
use crate::store::{LatestRun, SettingRow};

/// `appsetting` key of the schedule.
pub const SCHEDULE_KEY: &str = "schedule_config";

/// Nightly schedule time used when none was configured.
pub const DEFAULT_DAILY_TIME: &str = "03:00";

/// The schedule as the API returns it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, Deserialize)]
#[serde(default)]
pub struct ScheduleConfig {
    /// Whether the scheduler is active.
    pub enabled: bool,
    /// `interval` or `daily`.
    pub mode: String,
    /// Interval in minutes (`1..=10080`).
    pub interval_minutes: i64,
    /// `HH:MM` local time for `daily`.
    pub daily_time: String,
    /// `head` or `full-history`.
    pub scan_mode: String,
    /// Discovery target.
    pub max_repos: i64,
    /// Look-back window.
    pub since_days: i64,
    /// Maximum stars.
    pub max_stars: i64,
    /// Maximum forks.
    pub max_forks: i64,
    /// Minimum stars.
    pub min_stars: i64,
    /// Minimum forks.
    pub min_forks: i64,
    /// Keyword discovery only.
    pub keyword_only: bool,
    /// HEAD workers.
    pub head_workers: i64,
    /// Full-history workers.
    pub history_workers: i64,
    /// Fetch workers.
    pub fetch_workers: i64,
    /// Full scan parameters captured by the scan form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_params: Option<ScanRequest>,
    /// Next due instant (`+local` offset) or `null`.
    pub next_run_at: Option<String>,
    /// Last launch instant (`+local` offset) or `null`.
    pub last_run_at: Option<String>,
    /// Last launched run id.
    pub last_run_id: Option<String>,
    /// Last launch error.
    pub last_error: String,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: "interval".to_owned(),
            interval_minutes: 60,
            daily_time: DEFAULT_DAILY_TIME.to_owned(),
            scan_mode: "head".to_owned(),
            max_repos: 100,
            since_days: 7,
            max_stars: 5,
            max_forks: 5,
            min_stars: 0,
            min_forks: 0,
            keyword_only: true,
            head_workers: 8,
            history_workers: 4,
            fetch_workers: 6,
            scan_params: None,
            next_run_at: None,
            last_run_at: None,
            last_run_id: None,
            last_error: String::new(),
        }
    }
}

/// `PUT /api/schedule` body: every field optional, whole replacement.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct ScheduleUpdate {
    /// Whether the scheduler is active.
    pub enabled: bool,
    /// `interval` or `daily`.
    pub mode: String,
    /// Interval in minutes.
    pub interval_minutes: i64,
    /// `HH:MM` local time.
    pub daily_time: String,
    /// `head` or `full-history`.
    pub scan_mode: String,
    /// Discovery target.
    pub max_repos: i64,
    /// Look-back window.
    pub since_days: i64,
    /// Maximum stars.
    pub max_stars: i64,
    /// Maximum forks.
    pub max_forks: i64,
    /// Minimum stars.
    pub min_stars: i64,
    /// Minimum forks.
    pub min_forks: i64,
    /// Keyword discovery only.
    pub keyword_only: bool,
    /// HEAD workers (0.3.0 default when the client omits the field).
    #[serde(default = "default_head_workers")]
    pub head_workers: i64,
    /// History workers (0.3.0 default when the client omits the field).
    #[serde(default = "default_history_workers")]
    pub history_workers: i64,
    /// Fetch workers (0.3.0 default when the client omits the field).
    #[serde(default = "default_fetch_workers")]
    pub fetch_workers: i64,
    /// Full scan parameters captured by the scan form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_params: Option<ScanRequest>,
}

fn default_head_workers() -> i64 {
    8
}

fn default_history_workers() -> i64 {
    4
}

fn default_fetch_workers() -> i64 {
    6
}

/// Normalize `HH:MM` to two digits (0.3.0 validator).
fn normalize_daily_time(value: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::validation_field("daily_time", "daily_time must be HH:MM");
    let (hour, minute) = value.split_once(':').ok_or_else(invalid)?;
    let hour: u32 = hour.trim().parse().map_err(|_| invalid())?;
    let minute: u32 = minute.trim().parse().map_err(|_| invalid())?;
    if hour > 23 || minute > 59 {
        return Err(invalid());
    }
    Ok(format!("{hour:02}:{minute:02}"))
}

fn local_stamp(instant: chrono::DateTime<Local>) -> String {
    instant.to_rfc3339_opts(SecondsFormat::Secs, false)
}

/// Next due instant of a schedule, in local time (`scheduler.compute_next_run`).
#[must_use]
pub fn compute_next_run(config: &ScheduleConfig) -> Option<String> {
    if !config.enabled {
        return None;
    }
    let now = Local::now();
    if config.mode == "daily" {
        let (hour, minute) = parse_hour_minute(&config.daily_time);
        let candidate = Local
            .with_ymd_and_hms(now.year(), now.month(), now.day(), hour, minute, 0)
            .single()?;
        let candidate = if candidate <= now {
            candidate + Duration::days(1)
        } else {
            candidate
        };
        return Some(local_stamp(candidate));
    }
    Some(local_stamp(
        now + Duration::minutes(config.interval_minutes.max(1)),
    ))
}

fn parse_hour_minute(value: &str) -> (u32, u32) {
    value
        .split_once(':')
        .and_then(|(hour, minute)| Some((hour.trim().parse().ok()?, minute.trim().parse().ok()?)))
        .unwrap_or((3, 0))
}

/// Parse a stored schedule, merged over the defaults.
fn parse_schedule(row: Option<&SettingRow>) -> ScheduleConfig {
    let Some(row) = row else {
        return ScheduleConfig::default();
    };
    serde_json::from_str(&row.value).unwrap_or_default()
}

/// Read the stored schedule.
///
/// # Errors
///
/// `500` on store failure.
pub async fn load_schedule(state: &AppState) -> ApiResult<ScheduleConfig> {
    let rows = state
        .panel_store
        .load_settings()
        .await
        .map_err(|error| ApiError::from_store(&error, "schedule.load"))?;
    Ok(parse_schedule(stored_setting(&rows, SCHEDULE_KEY).as_ref()))
}

async fn save_schedule(state: &AppState, config: ScheduleConfig) -> ApiResult<ScheduleConfig> {
    let value = serde_json::to_string(&config).map_err(|error| {
        tracing::error!(%error, "schedule is not serializable");
        ApiError::internal()
    })?;
    state
        .panel_store
        .save_setting(&SettingRow {
            key: SCHEDULE_KEY.to_owned(),
            value,
            encrypted: false,
            updated_at: Utc::now(),
        })
        .await
        .map_err(|error| ApiError::from_store(&error, "schedule.save"))?;
    Ok(config)
}

/// The schedule object plus the `last_run` run object.
///
/// # Errors
///
/// `500` on store failure.
async fn payload(state: &AppState, config: &ScheduleConfig) -> ApiResult<Value> {
    let last_run = match &config.last_run_id {
        Some(run_id) if !run_id.is_empty() => state
            .run_store
            .get_run(run_id)
            .await
            .map_err(|error| ApiError::from_store(&error, "schedule.last_run"))?
            .map(|record| RunView::from_record(&record)),
        _ => None,
    };
    let mut object = to_json(config);
    if let Some(run) = last_run
        && let Some(map) = object.as_object_mut()
    {
        map.insert("last_run".to_owned(), to_json(&run));
    } else if let Some(map) = object.as_object_mut() {
        map.insert("last_run".to_owned(), Value::Null);
    }
    Ok(object)
}

/// `GET /api/schedule`.
///
/// # Errors
///
/// `401` without a session; `500` on store failure.
pub async fn get_schedule(
    State(state): State<AppState>,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    let config = load_schedule(&state).await?;
    Ok(Json(payload(&state, &config).await?))
}

/// `PUT /api/schedule` (whole replacement, recomputed `next_run_at`).
///
/// # Errors
///
/// `401`, `403` (CSRF), `422` for invalid values and `500` on store failure.
pub async fn update_schedule(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    ApiJson(update): ApiJson<ScheduleUpdate>,
) -> ApiResult<Json<Value>> {
    check_choice("mode", &update.mode, &["interval", "daily"])?;
    check_bound("interval_minutes", update.interval_minutes, 1, 10_080)?;
    if let Some(params) = &update.scan_params {
        params.validate().map_err(ApiError::from)?;
    } else {
        check_choice("scan_mode", &update.scan_mode, &["head", "full-history"])?;
        check_bound("max_repos", update.max_repos, 1, i64::MAX)?;
        check_bound("since_days", update.since_days, 0, i64::MAX)?;
        check_bound("max_stars", update.max_stars, 0, i64::MAX)?;
        check_bound("max_forks", update.max_forks, 0, i64::MAX)?;
        check_bound("min_stars", update.min_stars, 0, i64::MAX)?;
        check_bound("min_forks", update.min_forks, 0, i64::MAX)?;
        check_bound("head_workers", update.head_workers, 1, i64::MAX)?;
        check_bound("history_workers", update.history_workers, 1, i64::MAX)?;
        check_bound("fetch_workers", update.fetch_workers, 1, i64::MAX)?;
    }
    let daily_time = normalize_daily_time(&update.daily_time)?;

    let current = load_schedule(&state).await?;
    let mut config = ScheduleConfig {
        enabled: update.enabled,
        mode: update.mode,
        interval_minutes: update.interval_minutes,
        daily_time,
        scan_mode: update.scan_mode,
        max_repos: update.max_repos,
        since_days: update.since_days,
        max_stars: update.max_stars,
        max_forks: update.max_forks,
        min_stars: update.min_stars,
        min_forks: update.min_forks,
        keyword_only: update.keyword_only,
        head_workers: update.head_workers,
        history_workers: update.history_workers,
        fetch_workers: update.fetch_workers,
        scan_params: update.scan_params.clone(),
        next_run_at: None,
        last_run_at: current.last_run_at,
        last_run_id: current.last_run_id,
        last_error: current.last_error,
    };
    if let Some(params) = &update.scan_params {
        config.scan_mode.clone_from(&params.scan_mode);
        config.max_repos = i64::from(params.max_repos);
        config.since_days = i64::from(params.since_days);
        config.max_stars = i64::from(params.max_stars);
        config.max_forks = i64::from(params.max_forks);
        config.min_stars = i64::from(params.min_stars);
        config.min_forks = i64::from(params.min_forks);
        config.keyword_only = params.keyword_only;
        config.head_workers = i64::from(params.head_workers);
        config.history_workers = i64::from(params.history_workers);
        config.fetch_workers = i64::from(params.fetch_workers);
    }
    config.next_run_at = compute_next_run(&config);
    let saved = save_schedule(&state, config).await?;
    state
        .audit(
            "schedule.update",
            "",
            &context,
            json!({
                "enabled": saved.enabled,
                "mode": saved.mode,
                "next_run_at": saved.next_run_at,
            }),
        )
        .await;
    state.realtime.publish("schedule.updated", to_json(&saved));
    Ok(Json(payload(&state, &saved).await?))
}

fn scan_request(config: &ScheduleConfig) -> ScanRequest {
    config.scan_params.clone().unwrap_or_else(|| ScanRequest {
        scan_mode: config.scan_mode.clone(),
        max_repos: u32::try_from(config.max_repos).unwrap_or(1),
        since_days: u32::try_from(config.since_days).unwrap_or_default(),
        max_stars: u32::try_from(config.max_stars).unwrap_or_default(),
        max_forks: u32::try_from(config.max_forks).unwrap_or_default(),
        min_stars: u32::try_from(config.min_stars).unwrap_or_default(),
        min_forks: u32::try_from(config.min_forks).unwrap_or_default(),
        keyword_only: config.keyword_only,
        head_mode: "shallow".to_owned(),
        head_workers: u32::try_from(config.head_workers).unwrap_or(1),
        history_workers: u32::try_from(config.history_workers).unwrap_or(1),
        fetch_workers: u32::try_from(config.fetch_workers).unwrap_or(1),
        ..ScanRequest::default()
    })
}

/// `POST /api/schedule/run-now`: launch a scan with the stored schedule.
///
/// # Errors
///
/// `401`, `403` (CSRF), `409` when the launcher refuses (capacity or per-mode
/// conflict) and `500` on store failure.
pub async fn run_now(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    let current = load_schedule(&state).await?;
    let request = scan_request(&current);
    let mut config = current.clone();
    match launch_run(&state, &context, request).await {
        Ok(view) => {
            config.last_run_at = Some(local_stamp(Local::now()));
            config.last_run_id = Some(view.id.clone());
            config.last_error = String::new();
            config.next_run_at = compute_next_run(&config);
            let saved = save_schedule(&state, config).await?;
            state
                .audit("schedule.run", &view.id, &context, json!({}))
                .await;
            state.realtime.publish("schedule.updated", to_json(&saved));
            state.realtime.publish(
                "run.status",
                json!({"run_id": view.id, "status": "queued", "scheduled": true}),
            );
            Ok(Json(json!({
                "ok": true,
                "run": to_json(&view),
                "schedule": payload(&state, &saved).await?,
            })))
        }
        Err(error) => {
            let detail = error.detail.as_str().map_or_else(
                || "scheduled scan could not start".to_owned(),
                str::to_owned,
            );
            config.last_error.clone_from(&detail);
            config.next_run_at = Some(local_stamp(Local::now() + Duration::minutes(1)));
            let saved = save_schedule(&state, config).await?;
            state.realtime.publish("schedule.updated", to_json(&saved));
            Err(ApiError::conflict(detail))
        }
    }
}

/// Background scheduler loop. It evaluates the persisted schedule every 30s.
pub async fn run_scheduler(state: AppState) {
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        if let Err(error) = scheduler_tick(&state).await {
            tracing::warn!(?error, "scheduled scan tick failed");
        }
    }
}

async fn scheduler_tick(state: &AppState) -> ApiResult<()> {
    let config = load_schedule(state).await?;
    if !config.enabled {
        return Ok(());
    }
    let Some(next_run_at) = config.next_run_at.as_deref() else {
        return Ok(());
    };
    let Ok(next_run_at) = chrono::DateTime::parse_from_rfc3339(next_run_at) else {
        tracing::warn!("schedule.next_run_at is not RFC3339");
        return Ok(());
    };
    if next_run_at.with_timezone(&Local) > Local::now() {
        return Ok(());
    }

    let context = crate::app::ClientContext {
        ip: "scheduler".to_owned(),
        user_agent: "akc-panel-scheduler".to_owned(),
    };
    let request = scan_request(&config);
    let mut config = config;
    match launch_run(state, &context, request).await {
        Ok(view) => {
            config.last_run_at = Some(local_stamp(Local::now()));
            config.last_run_id = Some(view.id.clone());
            config.last_error.clear();
            config.next_run_at = compute_next_run(&config);
            let saved = save_schedule(state, config).await?;
            state
                .audit(
                    "schedule.run",
                    &view.id,
                    &context,
                    json!({"scheduled": true}),
                )
                .await;
            state.realtime.publish("schedule.updated", to_json(&saved));
            state.realtime.publish(
                "run.status",
                json!({"run_id": view.id, "status": "queued", "scheduled": true}),
            );
        }
        Err(error) => {
            let detail = error.detail.as_str().map_or_else(
                || "scheduled scan could not start".to_owned(),
                str::to_owned,
            );
            config.last_error = detail;
            config.next_run_at = Some(local_stamp(Local::now() + Duration::minutes(5)));
            let saved = save_schedule(state, config).await?;
            state.realtime.publish("schedule.updated", to_json(&saved));
        }
    }
    Ok(())
}

/// The run id of the newest run, used by dashboard-style views.
#[must_use]
pub fn latest_run_id(run: &crate::store::RunRecord) -> String {
    run.id.clone()
}

/// Convenience used by tests: the newest non-deleted run.
///
/// # Errors
///
/// `500` on store failure.
pub async fn latest_run(state: &AppState) -> ApiResult<Option<crate::store::RunRecord>> {
    state
        .panel_store
        .latest_run(LatestRun::Any)
        .await
        .map_err(|error| ApiError::from_store(&error, "schedule.latest_run"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Timelike as _;

    #[test]
    fn defaults_match_the_0_3_0_schedule() {
        let config = ScheduleConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.mode, "interval");
        assert_eq!(config.interval_minutes, 60);
        assert_eq!(config.daily_time, "03:00");
        assert_eq!(config.head_workers, 8);
        assert_eq!(config.history_workers, 4);
        assert_eq!(config.fetch_workers, 6);
        assert!(config.keyword_only);
        assert!(config.next_run_at.is_none());
        assert!(config.scan_params.is_none());
    }

    #[test]
    fn full_scan_params_override_the_legacy_schedule_fields() {
        let config = ScheduleConfig {
            scan_mode: "head".to_owned(),
            max_repos: 1,
            scan_params: Some(ScanRequest {
                scan_mode: "full-history".to_owned(),
                discovery_mode: "keyword".to_owned(),
                max_repos: 12,
                skip_covered_head: false,
                ..ScanRequest::default()
            }),
            ..ScheduleConfig::default()
        };
        let request = scan_request(&config);
        assert_eq!(request.scan_mode, "full-history");
        assert_eq!(request.max_repos, 12);
        assert_eq!(request.discovery_mode, "keyword");
        assert!(!request.skip_covered_head);
    }

    #[test]
    fn daily_times_are_normalized() {
        assert_eq!(normalize_daily_time("3:5").expect("valid"), "03:05");
        assert_eq!(normalize_daily_time("23:59").expect("valid"), "23:59");
        assert!(normalize_daily_time("24:00").is_err());
        assert!(normalize_daily_time("03").is_err());
    }

    #[test]
    fn disabled_schedules_have_no_next_run() {
        let config = ScheduleConfig::default();
        assert!(compute_next_run(&config).is_none());
    }

    #[test]
    fn interval_schedules_are_in_the_future() {
        let config = ScheduleConfig {
            enabled: true,
            interval_minutes: 30,
            ..ScheduleConfig::default()
        };
        let next = compute_next_run(&config).expect("next run");
        assert!(
            next.contains('+') || next.contains('Z'),
            "offset-aware: {next}"
        );
        let now = Local::now();
        let next = chrono::DateTime::parse_from_rfc3339(&next).expect("rfc3339");
        assert!(next > now - Duration::seconds(1));
        assert!(next.hour() < 24);
    }
}
