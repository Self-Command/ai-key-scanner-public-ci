//! Runs API and the scan-process launcher (Task 5.3).
//!
//! `POST /api/runs` inserts a `queued` `scanrun`, starts the scanner through
//! the [`RunLauncher`] abstraction, and serves the run object back.  The
//! production launcher ([`CliLauncher`]) spawns `gitee-key-scan`; tests
//! implement [`RunLauncher`] and never start a real scan.
//!
//! Concurrency matches 0.3.0: at most four active runs overall
//! (`429 too many active scans (max 4)`) and one active run per `scan_mode`
//! (`409 another <mode> scan is already active; ...`).

use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Child;

use akc_report::CSV_FIELDS;

use crate::app::{
    ApiError, ApiJson, ApiQuery, ApiResult, AppState, ClientContext, PanelConfig, iso_utc,
};
use crate::auth::CurrentUser;
use crate::crypto::Sealer;
use crate::ingest::{
    classify_finish, collect_raw_keys, mask_text_with_keys, mask_value_with_keys,
    normalize_raw_keys,
};
use crate::keywords::{KeywordConfig, engine_config_json, load_config};
use crate::sse::Realtime;
use crate::store::{
    FindingFilter, NewRun, RUN_REPOSITORY_EVENTS, RunEventRecord, RunFilter, RunFinish, RunRecord,
    RunStore, is_active_status, is_terminal_status,
};

/// Artifact names `GET /api/runs/{run_id}/download/{name}` serves and
/// `Run.files` reports (`fixtures/api/endpoints.md` 5.9).
pub const ALLOWED_DOWNLOADS: [&str; 5] = [
    "report.json",
    "report.md",
    "candidates.csv",
    "validation.json",
    "events.jsonl",
];

/// Upper bound for one sanitized artifact.
///
/// JSON artifacts must be parsed to mask nested values; reading an unbounded
/// file into memory would let one corrupt or hostile artifact exhaust the
/// panel. Oversized downloads fail closed instead of being served raw.
const MAX_SANITIZED_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Upper bound for one sanitized line-oriented artifact.
const MAX_SANITIZED_DOWNLOAD_LINES: usize = 2_000_000;

/// Upper bound for decrypted raw keys loaded from the finding table.
const MAX_DOWNLOAD_KEYS: usize = 500_000;

/// Upper bound for the summed plaintext bytes of those raw keys.
const MAX_DOWNLOAD_KEY_BYTES: usize = 64 * 1024 * 1024;

/// Default page size of `GET /api/runs`.
pub const DEFAULT_PAGE_SIZE: u32 = 20;

/// Largest accepted page size of `GET /api/runs`.
pub const MAX_PAGE_SIZE: u32 = 200;

/// Default event limit of `GET /api/runs/{run_id}/events`.
pub const DEFAULT_EVENT_LIMIT: i64 = 500;

/// Largest accepted event limit of `GET /api/runs/{run_id}/events`.
pub const MAX_EVENT_LIMIT: i64 = 2000;

/// Default page size of `GET /api/runs/{run_id}/repositories`.
pub const DEFAULT_REPOSITORY_PAGE_SIZE: u32 = 50;

/// Largest accepted page size of `GET /api/runs/{run_id}/repositories`.
pub const MAX_REPOSITORY_PAGE_SIZE: u32 = 500;

/// How often the watcher polls the child and tails `events.jsonl`.
///
/// 0.3.0's `JobManager._watch_loop` ingested every 0.5 s (`DESIGN.md` 5.6 asks
/// for 0.5–1 s), so the same tick drives the process poll and the ingest.
const WATCH_INTERVAL: Duration = Duration::from_millis(50);

/// Consecutive ingest failures after which a run is aborted.
///
/// 0.3.0 killed the scanner and marked the run `failed` after five failed
/// ingests; a transient failure is retried on the next tick.
const MAX_INGEST_FAILURES: u32 = 5;

/// Topics refreshed once a run reaches a terminal status.
const FINISH_TOPICS: [&str; 6] = [
    "finding.updated",
    "repository.updated",
    "validation.updated",
    "coverage.updated",
    "keyword.updated",
    "audit.updated",
];

/// `CREATE_NEW_PROCESS_GROUP` (`windows-sys` value, kept literal to avoid a
/// platform dependency in the panel crate).
#[cfg(windows)]
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// A child process handle shared between a launcher and its watcher.
pub type ChildHandle = Arc<tokio::sync::Mutex<Child>>;
type ChildRegistry = Arc<Mutex<HashMap<String, ChildHandle>>>;

/// `ScanRequest` body of `POST /api/runs` (0.3.0 `schemas.py`).
///
/// Every field is optional; the defaults are the 0.3.0 values.  Unknown fields
/// are ignored like pydantic's default `extra="ignore"`, and the object stored
/// in `params_json` is this normalized shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanRequest {
    /// `head` or `full-history`.
    pub scan_mode: String,
    /// `auto`, `keyword`, `range-id` or `manual`.
    pub discovery_mode: String,
    /// Discovery target repository count.
    pub max_repos: u32,
    /// Successful repository target (`0` uses the legacy max_repos-only mode).
    pub target_success: u32,
    /// Extra acceptance slots used to replace failed repositories.
    pub replacement_buffer: u32,
    /// Whole-run wall-clock budget in seconds.
    pub max_run_s: u64,
    /// Per-repository wall-clock budget in seconds.
    pub repo_timeout_s: u64,
    /// Scanner heartbeat interval in seconds.
    pub heartbeat_s: u64,
    /// Liveness threshold when no scanner heartbeat arrives.
    pub progress_timeout_s: u64,
    /// Discovery look-back window in days.
    pub since_days: u32,
    /// Repository creation lower bound (ISO-8601 string).
    pub created_after: String,
    /// Repository creation upper bound (ISO-8601 string).
    pub created_before: String,
    /// Maximum repository stars.
    pub max_stars: u32,
    /// Maximum repository forks.
    pub max_forks: u32,
    /// Minimum repository stars.
    pub min_stars: u32,
    /// Minimum repository forks.
    pub min_forks: u32,
    /// Keyword discovery only.
    pub keyword_only: bool,
    /// Explicit query pack for this run.
    pub queries: Vec<String>,
    /// Effective keyword engine configuration for this run.
    pub keyword_config: Option<KeywordConfig>,
    /// Scan only `repos`.
    pub manual_only: bool,
    /// Range-id discovery upper bound.
    pub range_top_id: u64,
    /// Range-id discovery cursor.
    pub range_cursor: u64,
    /// Range-id discovery lower bound.
    pub range_bottom_id: u64,
    /// Range-id batch size (`1..=2000`).
    pub range_id_batch: u32,
    /// Range-id probe workers (`1..=64`).
    pub range_id_workers: u32,
    /// Range-id boundary guard (`0..=100000`).
    pub range_boundary_guard: u32,
    /// `asc` or `desc`.
    pub range_direction: String,
    /// Range catalog database path.
    pub range_catalog_db: String,
    /// Explicit repositories (`owner/name` or URL).
    pub repos: Vec<String>,
    /// Validate findings at the end of the run.
    pub validate_findings: bool,
    /// `shallow` or `api`.
    pub head_mode: String,
    /// HEAD workers.
    pub head_workers: u32,
    /// Full-history workers.
    pub history_workers: u32,
    /// Fetch workers.
    pub fetch_workers: u32,
    /// Explicit Kingfisher binary.
    pub kingfisher_bin: String,
    /// Coverage database path.
    pub coverage_db: String,
    /// Skip repositories already covered at HEAD.
    pub skip_covered_head: bool,
    /// Rescan repositories whose HEAD moved.
    pub rescan_updated: bool,
    /// `off`, `on-push` or `always`.
    pub head_refresh: String,
    /// `off`, `full` or `incremental`.
    pub history_refresh: String,
    /// `trust` or `verify`.
    pub legacy_coverage: String,
    /// Require a strict SHA in coverage records.
    pub coverage_strict_sha: bool,
    /// Extra CLI arguments, validated by the launcher.
    pub advanced_args: Vec<String>,
}

impl Default for ScanRequest {
    fn default() -> Self {
        Self {
            scan_mode: "head".to_owned(),
            discovery_mode: "keyword".to_owned(),
            max_repos: 100,
            target_success: 0,
            replacement_buffer: 0,
            max_run_s: akc_core::config::DEFAULT_MAX_RUN_SECS,
            repo_timeout_s: akc_core::config::DEFAULT_REPO_TIMEOUT_SECS,
            heartbeat_s: akc_core::config::DEFAULT_SCAN_HEARTBEAT_SECS,
            progress_timeout_s: akc_core::config::DEFAULT_SCAN_PROGRESS_TIMEOUT_SECS,
            since_days: 3650,
            created_after: String::new(),
            created_before: String::new(),
            max_stars: 1_000_000,
            max_forks: 1_000_000,
            min_stars: 0,
            min_forks: 0,
            keyword_only: true,
            queries: Vec::new(),
            keyword_config: None,
            manual_only: false,
            range_top_id: 0,
            range_cursor: 0,
            range_bottom_id: 0,
            range_id_batch: 300,
            range_id_workers: 8,
            range_boundary_guard: 300,
            range_direction: "desc".to_owned(),
            range_catalog_db: String::new(),
            repos: Vec::new(),
            validate_findings: false,
            head_mode: "shallow".to_owned(),
            head_workers: 4,
            history_workers: 2,
            fetch_workers: 6,
            kingfisher_bin: String::new(),
            coverage_db: String::new(),
            skip_covered_head: true,
            rescan_updated: true,
            head_refresh: "on-push".to_owned(),
            history_refresh: "full".to_owned(),
            legacy_coverage: "verify".to_owned(),
            coverage_strict_sha: false,
            advanced_args: Vec::new(),
        }
    }
}

/// One rejected request field, rendered as a 0.3.0-style 422 item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldError {
    /// Request field name (`scan_mode`, `range_id_batch`, ...).
    pub field: &'static str,
    /// English message.
    pub message: String,
}

impl FieldError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl From<FieldError> for ApiError {
    fn from(error: FieldError) -> Self {
        ApiError::validation_field(error.field, error.message)
    }
}

impl ScanRequest {
    /// Validate the pydantic constraints of 0.3.0's `ScanRequest`.
    ///
    /// Numeric lower bounds are enforced by the unsigned field types; the
    /// choice lists and the bounded ranges are checked here.
    ///
    /// # Errors
    ///
    /// Returns the first [`FieldError`].
    pub fn validate(&self) -> Result<(), FieldError> {
        check_choice("scan_mode", &self.scan_mode, &["head", "full-history"])?;
        check_choice(
            "discovery_mode",
            &self.discovery_mode,
            &["auto", "keyword", "range-id", "manual"],
        )?;
        check_choice("range_direction", &self.range_direction, &["asc", "desc"])?;
        check_choice("head_mode", &self.head_mode, &["shallow", "api"])?;
        check_choice(
            "head_refresh",
            &self.head_refresh,
            &["off", "on-push", "always"],
        )?;
        check_choice(
            "history_refresh",
            &self.history_refresh,
            &["off", "full", "incremental"],
        )?;
        check_choice(
            "legacy_coverage",
            &self.legacy_coverage,
            &["trust", "verify"],
        )?;
        check_range("range_id_batch", self.range_id_batch, 1, 2000)?;
        check_range("range_id_workers", self.range_id_workers, 1, 64)?;
        check_range(
            "range_boundary_guard",
            self.range_boundary_guard,
            0,
            100_000,
        )?;
        if self.max_run_s == 0 {
            return Err(FieldError::new(
                "max_run_s",
                "max_run_s must be greater than zero",
            ));
        }
        if self.repo_timeout_s == 0 || self.heartbeat_s == 0 || self.progress_timeout_s == 0 {
            return Err(FieldError::new(
                "repo_timeout_s",
                "repo_timeout_s, heartbeat_s and progress_timeout_s must be greater than zero",
            ));
        }
        if self.replacement_buffer > 0 && self.target_success == 0 {
            return Err(FieldError::new(
                "replacement_buffer",
                "replacement_buffer requires target_success",
            ));
        }
        if self.replacement_buffer > 0
            && self.max_repos != self.target_success + self.replacement_buffer
        {
            return Err(FieldError::new(
                "max_repos",
                "max_repos must equal target_success + replacement_buffer",
            ));
        }
        Ok(())
    }
}

fn check_choice(field: &'static str, value: &str, choices: &[&str]) -> Result<(), FieldError> {
    if choices.contains(&value) {
        return Ok(());
    }
    Err(FieldError::new(
        field,
        format!("Input should be one of: {}", choices.join(", ")),
    ))
}

fn check_range(
    field: &'static str,
    value: u32,
    minimum: u32,
    maximum: u32,
) -> Result<(), FieldError> {
    if value < minimum {
        return Err(FieldError::new(
            field,
            format!("Input should be greater than or equal to {minimum}"),
        ));
    }
    if value > maximum {
        return Err(FieldError::new(
            field,
            format!("Input should be less than or equal to {maximum}"),
        ));
    }
    Ok(())
}

/// Everything a launcher needs to start one run.
#[derive(Debug, Clone)]
pub struct LaunchContext {
    /// Run identifier.
    pub run_id: String,
    /// Normalized request.
    pub request: ScanRequest,
    /// Per-run directory.
    pub run_dir: PathBuf,
    /// Artifact directory (`run_dir/out`).
    pub out_dir: PathBuf,
    /// SQLite scan-state database.
    pub state_db: PathBuf,
}

/// A successfully started scan process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Launched {
    /// Child process id.
    pub pid: Option<u32>,
}

/// Launcher failures, mapped to the 0.3.0 HTTP errors by the handlers.
#[derive(Debug, Error)]
pub enum LaunchError {
    /// The request cannot be turned into a command: `400`.
    #[error("{0}")]
    Invalid(String),

    /// The process could not be spawned: `500 failed to start scanner: ...`.
    #[error("{0}")]
    Spawn(String),

    /// No process is attached to the run: `409 run is not active`.
    #[error("run is not active")]
    NotActive,
}

/// The scan-process abstraction.
///
/// Implementations must be cheap to clone behind `Arc`; production uses
/// [`CliLauncher`], tests use their own fake.
#[async_trait]
pub trait RunLauncher: Send + Sync {
    /// Start one run and return its process id.
    async fn start(&self, context: &LaunchContext) -> Result<Launched, LaunchError>;

    /// Stop one run's process tree.
    async fn stop(&self, run_id: &str) -> Result<(), LaunchError>;
}

/// A launcher that never starts anything.
///
/// This is the default of [`AppState::new`]: auth and SSE tests cannot launch a
/// scan by accident.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopLauncher;

#[async_trait]
impl RunLauncher for NoopLauncher {
    async fn start(&self, _context: &LaunchContext) -> Result<Launched, LaunchError> {
        Err(LaunchError::Spawn(
            "scanner launching is disabled in this configuration".to_owned(),
        ))
    }

    async fn stop(&self, _run_id: &str) -> Result<(), LaunchError> {
        Err(LaunchError::NotActive)
    }
}

/// The production launcher: spawns `gitee-key-scan` and watches it.
pub struct CliLauncher {
    config: PanelConfig,
    store: Arc<dyn RunStore>,
    realtime: Realtime,
    /// Sealer used to encrypt the keys a `finding` event carries.
    sealer: Sealer,
    /// Optional panel database used to load the configured Gitee token.
    db: Option<crate::db::Db>,
    /// Whole-run timeout; `None` disables it (`AKC_PANEL_RUN_TIMEOUT_SECS`).
    run_timeout: Option<Duration>,
    /// No-output watchdog for the scanner event ledger.
    scan_progress_timeout: Option<Duration>,
    children: ChildRegistry,
    stopping: Arc<Mutex<HashSet<String>>>,
}

impl CliLauncher {
    /// Build a launcher for `config`, updating `store` and `realtime` as the
    /// child process runs.
    #[must_use]
    pub fn new(
        config: PanelConfig,
        store: Arc<dyn RunStore>,
        realtime: Realtime,
        db: Option<crate::db::Db>,
    ) -> Self {
        let sealer = Sealer::new(&config.secret_key);
        let run_timeout = (!config.run_timeout.is_zero()).then_some(config.run_timeout);
        let scan_progress_timeout =
            (!config.scan_progress_timeout.is_zero()).then_some(config.scan_progress_timeout);
        Self {
            config,
            store,
            realtime,
            sealer,
            db,
            run_timeout,
            scan_progress_timeout,
            children: Arc::new(Mutex::new(HashMap::new())),
            stopping: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn children(&self) -> MutexGuard<'_, HashMap<String, ChildHandle>> {
        self.children.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopping(&self) -> MutexGuard<'_, HashSet<String>> {
        self.stopping.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl RunLauncher for CliLauncher {
    async fn start(&self, context: &LaunchContext) -> Result<Launched, LaunchError> {
        let args = build_scan_command(context, &self.config)?;
        std::fs::create_dir_all(&context.out_dir)
            .map_err(|error| LaunchError::Spawn(error.to_string()))?;
        let stdout = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(context.run_dir.join("stdout.log"))
            .map_err(|error| LaunchError::Spawn(error.to_string()))?;
        let stderr = stdout
            .try_clone()
            .map_err(|error| LaunchError::Spawn(error.to_string()))?;

        let mut command = tokio::process::Command::new(&self.config.scanner_bin);
        command
            .args(&args)
            .current_dir(&self.config.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));
        if let Some(db) = &self.db
            && let Ok(Some(row)) = sqlx::query(
                "SELECT value_json, encrypted FROM appsetting WHERE key = 'gitee_token'",
            )
            .fetch_optional(db.pool())
            .await
        {
            let encrypted = row.try_get::<bool, _>("encrypted").unwrap_or(false);
            let raw = row.try_get::<String, _>("value_json").unwrap_or_default();
            let token = if encrypted {
                self.sealer.open(&raw)
            } else {
                serde_json::from_str::<String>(&raw).unwrap_or_default()
            };
            if !token.trim().is_empty() {
                command.env("GITEE_TOKEN", token);
            }
        }
        #[cfg(windows)]
        {
            command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.as_std_mut().process_group(0);
        }

        let child = command
            .spawn()
            .map_err(|error| LaunchError::Spawn(error.to_string()))?;
        let pid = child.id();
        let child: ChildHandle = Arc::new(tokio::sync::Mutex::new(child));
        self.children()
            .insert(context.run_id.clone(), Arc::clone(&child));
        let run_timeout = (context.request.max_run_s > 0)
            .then(|| Duration::from_secs(context.request.max_run_s))
            .or(self.run_timeout);
        let progress_timeout = (context.request.progress_timeout_s > 0)
            .then(|| Duration::from_secs(context.request.progress_timeout_s))
            .or(self.scan_progress_timeout);

        let watcher = RunWatcher::new(
            Arc::clone(&self.store),
            self.realtime.clone(),
            self.sealer.clone(),
            context.run_id.clone(),
            context.out_dir.clone(),
        );
        tokio::spawn(watch_run(
            watcher,
            Arc::clone(&child),
            Arc::clone(&self.children),
            Arc::clone(&self.stopping),
            run_timeout,
            progress_timeout,
        ));

        Ok(Launched { pid })
    }

    async fn stop(&self, run_id: &str) -> Result<(), LaunchError> {
        let child = self.children().get(run_id).cloned();
        let Some(child) = child else {
            return Err(LaunchError::NotActive);
        };
        self.stopping().insert(run_id.to_owned());
        let mut child = child.lock().await;
        if child
            .try_wait()
            .map_err(|error| LaunchError::Spawn(error.to_string()))?
            .is_some()
        {
            return Err(LaunchError::NotActive);
        }
        terminate(&mut child).await
    }
}

/// Kill the process tree; on Windows `taskkill /T /F` also ends grandchildren.
async fn terminate(child: &mut Child) -> Result<(), LaunchError> {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        terminate_unix_tree(pid);
        return Ok(());
    }
    #[cfg(windows)]
    if let Some(pid) = child.id() {
        let status = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if status.is_ok_and(|status| status.success()) {
            return Ok(());
        }
    }
    child
        .start_kill()
        .map_err(|error| LaunchError::Spawn(error.to_string()))
}

#[cfg(unix)]
fn terminate_unix_tree(root: u32) {
    let mut pids = vec![root];
    let mut frontier = vec![root];
    for _ in 0..8 {
        let mut next = Vec::new();
        for pid in &frontier {
            next.extend(children_of(*pid));
        }
        if next.is_empty() {
            break;
        }
        for pid in next {
            if !pids.contains(&pid) {
                pids.push(pid);
                frontier.push(pid);
            }
        }
    }
    for pid in pids.iter().rev() {
        signal_unix(*pid, "TERM");
    }
    std::thread::sleep(Duration::from_secs(5));
    for pid in pids.iter().rev() {
        signal_unix(*pid, "KILL");
    }
}

#[cfg(unix)]
fn children_of(parent: u32) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut children = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(rest) = stat.rsplit_once(')').map(|(_, rest)| rest.trim()) else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        if fields.get(1).and_then(|value| value.parse::<u32>().ok()) == Some(parent) {
            children.push(pid);
        }
    }
    children
}

#[cfg(unix)]
fn signal_unix(pid: u32, signal: &str) {
    let _ = std::process::Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Everything one run watcher needs besides the process handle.
///
/// The watcher owns the ingest → classify → publish pipeline of Task 5.4:
/// every tick tails `out/events.jsonl` through [`RunStore::ingest_events`]
/// (which commits findings, repositories, progress and the byte offset in one
/// transaction) and only then publishes `run.event`/`run.progress`/
/// `coverage.updated` (`DESIGN.md` 5.6).  When the process exits it performs the
/// final tail, ingests `candidates.csv` and `report.json`, classifies the run
/// with [`classify_finish`] and publishes `run.status` plus the refresh topics.
pub struct RunWatcher {
    store: Arc<dyn RunStore>,
    realtime: Realtime,
    sealer: Sealer,
    run_id: String,
    out_dir: PathBuf,
    /// Last byte offset announced to SSE; `None` until the first tick.
    offset: Option<u64>,
    /// Events stored over the whole run (ticks plus the final pass).
    events: usize,
    /// Findings upserted over the whole run, `candidates.csv` included.
    findings: usize,
    /// Repositories upserted over the whole run.
    repositories: usize,
}

/// The terminal state a watcher stored for one run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutcome {
    /// `completed`/`partial`/`failed`/`stopped`.
    pub status: String,
    /// Process exit code, when one exists.
    pub exit_code: Option<i32>,
    /// Error text; empty for `completed`.
    pub error: String,
    /// Events stored by the final ingest pass.
    pub events: usize,
    /// Findings upserted by the final ingest pass.
    pub findings: usize,
    /// Repositories upserted by the final ingest pass.
    pub repositories: usize,
}

impl RunWatcher {
    /// Build a watcher for one launched run.
    #[must_use]
    pub fn new(
        store: Arc<dyn RunStore>,
        realtime: Realtime,
        sealer: Sealer,
        run_id: String,
        out_dir: PathBuf,
    ) -> Self {
        Self {
            store,
            realtime,
            sealer,
            run_id,
            out_dir,
            offset: None,
            events: 0,
            findings: 0,
            repositories: 0,
        }
    }

    /// Run identifier being watched.
    #[must_use]
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// `out/events.jsonl` of the run.
    #[must_use]
    pub fn events_path(&self) -> PathBuf {
        self.out_dir.join("events.jsonl")
    }

    /// Ingest one tail and publish SSE when something new arrived.
    ///
    /// Returns whether the stored offset moved.
    ///
    /// # Errors
    ///
    /// Returns [`crate::store::StoreError`] when the tail or the transaction
    /// fails; the caller retries on the next tick.
    pub async fn poll(&mut self) -> crate::store::StoreResult<bool> {
        let report = self
            .store
            .ingest_events(&self.run_id, &self.events_path(), &self.sealer)
            .await?;
        self.events += report.events;
        self.findings += report.findings;
        self.repositories += report.repositories;
        let previous = self.offset.replace(report.offset);
        let changed = report.events > 0 || previous.is_some_and(|offset| offset != report.offset);
        if changed {
            self.publish_live(report.offset).await;
        }
        Ok(changed)
    }

    /// Publish the live SSE frames for a committed ingest pass.
    async fn publish_live(&self, offset: u64) {
        self.realtime.publish(
            "run.event",
            json!({"run_id": self.run_id, "event_offset": offset}),
        );
        self.publish_progress().await;
        self.realtime.publish(
            "coverage.updated",
            json!({"run_id": self.run_id, "live": true}),
        );
    }

    /// Publish the stored progress object (`run.progress`).
    async fn publish_progress(&self) {
        match self.store.get_run(&self.run_id).await {
            Ok(Some(run)) => {
                let now = Utc::now();
                let elapsed_s = run.started_at.map_or(0.0, |started_at| {
                    let end = run.finished_at.unwrap_or(now);
                    (end - started_at).num_milliseconds().max(0) as f64 / 1000.0
                });
                self.realtime.publish(
                    "run.progress",
                    json!({
                        "run_id": self.run_id,
                        "progress": run.progress,
                        "server_now": iso_utc(now),
                        "elapsed_s": elapsed_s,
                    }),
                );
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, run_id = %self.run_id, "failed to load progress"),
        }
    }

    /// Final ingest, artifact ingest and terminal classification.
    ///
    /// `stopped` wins over the exit code, and a process without an exit code
    /// fails; otherwise the 0.3.0 `partial` rule applies (fewer completed
    /// repositories than `max_repos`, manual runs excluded).
    pub async fn finish(&mut self, exit_code: Option<i32>, stopped: bool) -> RunOutcome {
        self.finish_inner(exit_code, stopped, None, None).await
    }

    /// Finish a run with an explicit error (timeout or ingest failure).
    pub async fn fail(&mut self, error: &str) -> RunOutcome {
        self.finish_inner(None, false, Some(error.to_owned()), None)
            .await
    }

    /// Finish a run as partial when the scanner was stopped by a deadline or
    /// liveness watchdog after some work had already been accepted.
    pub async fn partial(&mut self, error: &str) -> RunOutcome {
        self.finish_inner(
            None,
            false,
            Some(error.to_owned()),
            Some("partial".to_owned()),
        )
        .await
    }

    async fn finish_inner(
        &mut self,
        exit_code: Option<i32>,
        stopped: bool,
        forced_error: Option<String>,
        forced_status: Option<String>,
    ) -> RunOutcome {
        let mut forced_error = forced_error;
        match self
            .store
            .ingest_events(&self.run_id, &self.events_path(), &self.sealer)
            .await
        {
            Ok(report) => {
                self.events += report.events;
                self.findings += report.findings;
                self.repositories += report.repositories;
                if report.events > 0 {
                    self.offset = Some(report.offset);
                    self.publish_live(report.offset).await;
                }
            }
            Err(error) => {
                tracing::warn!(%error, run_id = %self.run_id, "final event ingest failed");
                forced_error.get_or_insert_with(|| format!("event ingestion failed: {error}"));
            }
        }
        match self
            .store
            .ingest_candidates(
                &self.run_id,
                &self.out_dir.join("candidates.csv"),
                &self.sealer,
            )
            .await
        {
            Ok(count) => self.findings += count,
            Err(error) => {
                tracing::warn!(%error, run_id = %self.run_id, "candidates ingest failed");
            }
        }
        let stored_summary = match self
            .store
            .store_report_summary(&self.run_id, &self.out_dir)
            .await
        {
            Ok(summary) => summary,
            Err(error) => {
                tracing::warn!(%error, run_id = %self.run_id, "report ingest failed");
                None
            }
        };
        match self
            .store
            .ingest_keyword_stats(
                &self.run_id,
                &self.out_dir.join(crate::keywords::KEYWORD_ENGINE_FILE),
            )
            .await
        {
            Ok(rows) => {
                if rows > 0 {
                    self.realtime.publish(
                        "keyword.updated",
                        json!({"run_id": self.run_id, "rows": rows}),
                    );
                }
            }
            Err(error) => {
                tracing::warn!(%error, run_id = %self.run_id, "keyword stat ingest failed");
            }
        }
        let run = self.store.get_run(&self.run_id).await;
        let run = match run {
            Ok(Some(run)) => run,
            Ok(None) => {
                let error = format!("run {} is missing from the store", self.run_id);
                self.record_finish("failed", exit_code, &error).await;
                return RunOutcome {
                    status: "failed".to_owned(),
                    exit_code,
                    error,
                    events: self.events,
                    findings: self.findings,
                    repositories: self.repositories,
                };
            }
            Err(error) => {
                let error = format!("failed to load the run: {error}");
                self.record_finish("failed", exit_code, &error).await;
                return RunOutcome {
                    status: "failed".to_owned(),
                    exit_code,
                    error,
                    events: self.events,
                    findings: self.findings,
                    repositories: self.repositories,
                };
            }
        };
        let summary = stored_summary.unwrap_or(run.summary);
        let (status, error) = match (forced_error, forced_status) {
            (Some(error), Some(status)) => (status, error),
            (Some(error), None) => ("failed".to_owned(), error),
            (None, _) => classify_finish(&run.params, &run.progress, &summary, exit_code, stopped),
        };
        self.record_finish(&status, exit_code, &error).await;
        RunOutcome {
            status,
            exit_code,
            error,
            events: self.events,
            findings: self.findings,
            repositories: self.repositories,
        }
    }

    /// Store the terminal row, then publish the 0.3.0 SSE fan-out.
    async fn record_finish(&self, status: &str, exit_code: Option<i32>, error: &str) {
        let finish = RunFinish {
            status: status.to_owned(),
            exit_code,
            error: error.to_owned(),
            finished_at: Utc::now(),
        };
        if let Err(store_error) = self.store.finish_run(&self.run_id, &finish).await {
            tracing::warn!(%store_error, run_id = %self.run_id, "failed to store the run finish");
        }
        self.realtime.publish(
            "run.status",
            json!({"run_id": self.run_id, "status": status, "error": error}),
        );
        for topic in FINISH_TOPICS {
            self.realtime.publish(topic, json!({"run_id": self.run_id}));
        }
        self.publish_progress().await;
    }
}

/// Poll `child`, tailing the event file every [`WATCH_INTERVAL`], then classify.
///
/// This is the whole lifecycle glue of `DESIGN.md` 5.6: a child failure is
/// classified by [`classify_finish`], a `stop` request becomes `stopped`, a
/// timeout or five consecutive ingest failures kill the process tree and mark
/// the run `failed`, and the final pass always re-reads the tail so no event
/// that was written just before exit is lost.
pub async fn watch_child(
    watcher: RunWatcher,
    child: ChildHandle,
    stopping: Arc<Mutex<HashSet<String>>>,
    timeout: Option<Duration>,
) -> RunOutcome {
    watch_child_with_progress(watcher, child, stopping, timeout, None).await
}

/// Watch a child and additionally treat a silent event ledger as stalled.
pub async fn watch_child_with_progress(
    mut watcher: RunWatcher,
    child: ChildHandle,
    stopping: Arc<Mutex<HashSet<String>>>,
    timeout: Option<Duration>,
    progress_timeout: Option<Duration>,
) -> RunOutcome {
    let run_id = watcher.run_id().to_owned();
    let started = Instant::now();
    let events_path = watcher.events_path();
    let mut ingest_failures = 0_u32;
    let mut exit_code = None;
    let mut stopped = false;
    let mut forced_error: Option<String> = None;
    let mut deadline_error: Option<String> = None;
    loop {
        tokio::time::sleep(WATCH_INTERVAL).await;
        let stop_requested = stopping
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&run_id);
        let polled = {
            let mut handle = child.lock().await;
            handle.try_wait()
        };
        match polled {
            Ok(Some(status)) => {
                exit_code = status.code();
                stopped = stop_requested;
                break;
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, %run_id, "failed to poll the scanner process");
                break;
            }
        }
        if stop_requested {
            let mut handle = child.lock().await;
            let _ = terminate(&mut handle).await;
            stopped = true;
            break;
        }
        if let Some(limit) = progress_timeout {
            let last_event = std::fs::metadata(&events_path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .unwrap_or_default();
            if last_event >= limit {
                tracing::warn!(%run_id, seconds = limit.as_secs(), "scanner stalled");
                let mut handle = child.lock().await;
                let _ = terminate(&mut handle).await;
                deadline_error = Some(format!("run_stalled after {}s", limit.as_secs()));
                break;
            }
        }
        match watcher.poll().await {
            Ok(_) => ingest_failures = 0,
            Err(error) => {
                ingest_failures += 1;
                tracing::warn!(
                    %error,
                    %run_id,
                    failures = ingest_failures,
                    "event ingestion failed"
                );
                if ingest_failures >= MAX_INGEST_FAILURES {
                    let mut handle = child.lock().await;
                    let _ = terminate(&mut handle).await;
                    forced_error = Some("event ingestion failed".to_owned());
                    break;
                }
            }
        }
        if let Some(limit) = timeout
            && started.elapsed() >= limit
        {
            tracing::warn!(%run_id, seconds = limit.as_secs(), "scanner timed out");
            let mut handle = child.lock().await;
            let _ = terminate(&mut handle).await;
            deadline_error = Some(format!("run_deadline_exceeded after {}s", limit.as_secs()));
            break;
        }
    }
    let outcome = match (deadline_error, forced_error) {
        (Some(error), _) => watcher.partial(&error).await,
        (None, Some(error)) => watcher.fail(&error).await,
        (None, None) => watcher.finish(exit_code, stopped).await,
    };
    tracing::info!(
        %run_id,
        status = %outcome.status,
        events = outcome.events,
        findings = outcome.findings,
        "run finished"
    );
    outcome
}

/// Background task of [`CliLauncher`]: watch one child and clean its registry.
async fn watch_run(
    watcher: RunWatcher,
    child: ChildHandle,
    children: ChildRegistry,
    stopping: Arc<Mutex<HashSet<String>>>,
    timeout: Option<Duration>,
    progress_timeout: Option<Duration>,
) {
    let run_id = watcher.run_id().to_owned();
    let _outcome = watch_child_with_progress(
        watcher,
        child,
        Arc::clone(&stopping),
        timeout,
        progress_timeout,
    )
    .await;
    stopping
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&run_id);
    children
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&run_id);
}

/// Build the scanner command line (`jobs/commands.py:build_scan_command`).
///
/// Only flags that exist in the Rust CLI are emitted; the 0.3.0 discovery
/// switches removed by D13 (`range-*`, `discovery-mode`, `*-refresh`,
/// `skip-covered-head`, ...) are recorded in `params_json` but cannot be
/// forwarded.
///
/// # Errors
///
/// Returns [`LaunchError::Invalid`] for arguments the panel manages itself or
/// for requests that cannot be launched (`manual_only` without repos).
pub fn build_scan_command(
    context: &LaunchContext,
    config: &PanelConfig,
) -> Result<Vec<String>, LaunchError> {
    let request = &context.request;
    validate_advanced_args(&request.advanced_args)?;
    if request.manual_only && request.repos.is_empty() {
        return Err(LaunchError::Invalid(
            "manual_only requires at least one repo".to_owned(),
        ));
    }
    if request.discovery_mode == "manual" && request.repos.is_empty() {
        return Err(LaunchError::Invalid(
            "manual discovery requires at least one repo".to_owned(),
        ));
    }

    let manual = request.manual_only || !request.repos.is_empty();
    let head_mode = if request.scan_mode == "full-history" {
        "shallow"
    } else {
        &request.head_mode
    };
    let mut command = vec![if manual { "scan" } else { "pipeline" }.to_owned()];
    push_pair(&mut command, "--run-id", &context.run_id);
    push_pair(&mut command, "--out", &path_string(&context.out_dir));
    push_pair(&mut command, "--state-db", &path_string(&context.state_db));
    push_pair(&mut command, "--scan-mode", &request.scan_mode);
    let effective_mode = if request.keyword_only {
        "keyword"
    } else {
        request.discovery_mode.as_str()
    };
    push_pair(&mut command, "--discovery-mode", effective_mode);
    push_pair(
        &mut command,
        "--range-top-id",
        &request.range_top_id.to_string(),
    );
    push_pair(
        &mut command,
        "--range-cursor",
        &request.range_cursor.to_string(),
    );
    push_pair(
        &mut command,
        "--range-bottom-id",
        &request.range_bottom_id.to_string(),
    );
    push_pair(
        &mut command,
        "--range-id-batch",
        &request.range_id_batch.to_string(),
    );
    push_pair(
        &mut command,
        "--range-id-workers",
        &request.range_id_workers.to_string(),
    );
    push_pair(
        &mut command,
        "--range-boundary-guard",
        &request.range_boundary_guard.to_string(),
    );
    push_pair(&mut command, "--range-direction", &request.range_direction);
    push_pair(&mut command, "--max-repos", &request.max_repos.to_string());
    push_pair(
        &mut command,
        "--target-success",
        &request.target_success.to_string(),
    );
    push_pair(
        &mut command,
        "--replacement-buffer",
        &request.replacement_buffer.to_string(),
    );
    push_pair(&mut command, "--max-run", &request.max_run_s.to_string());
    push_pair(
        &mut command,
        "--repo-timeout",
        &request.repo_timeout_s.to_string(),
    );
    push_pair(
        &mut command,
        "--scan-heartbeat",
        &request.heartbeat_s.to_string(),
    );
    push_pair(
        &mut command,
        "--scan-progress-timeout",
        &request.progress_timeout_s.to_string(),
    );
    push_pair(
        &mut command,
        "--since-days",
        &request.since_days.to_string(),
    );
    push_pair(&mut command, "--max-stars", &request.max_stars.to_string());
    push_pair(&mut command, "--max-forks", &request.max_forks.to_string());
    push_pair(&mut command, "--min-stars", &request.min_stars.to_string());
    push_pair(&mut command, "--min-forks", &request.min_forks.to_string());
    push_pair(&mut command, "--head-mode", head_mode);
    push_pair(
        &mut command,
        "--head-workers",
        &request.head_workers.to_string(),
    );
    push_pair(
        &mut command,
        "--history-workers",
        &request.history_workers.to_string(),
    );
    push_pair(
        &mut command,
        "--fetch-workers",
        &request.fetch_workers.to_string(),
    );
    push_pair(&mut command, "--output-format", "all");
    if !request.created_after.is_empty() {
        push_pair(&mut command, "--created-after", &request.created_after);
    }
    if !request.created_before.is_empty() {
        push_pair(&mut command, "--created-before", &request.created_before);
    }
    if request.keyword_only {
        command.push("--keyword-only".to_owned());
    }
    for query in &request.queries {
        push_pair(&mut command, "--query", query);
    }
    if request.keyword_config.is_some() {
        let keyword_config = context.run_dir.join("keyword-config.json");
        push_pair(
            &mut command,
            "--keyword-config",
            &path_string(&keyword_config),
        );
    }
    push_pair(
        &mut command,
        "--keyword-stats",
        &path_string(&config.keyword_state_for(&request.scan_mode)),
    );
    push_pair(
        &mut command,
        "--keyword-feedback",
        &path_string(&config.keyword_feedback_for(&request.scan_mode)),
    );
    if request.validate_findings {
        command.push("--validate-findings".to_owned());
    }
    if !request.kingfisher_bin.is_empty() {
        push_pair(&mut command, "--kingfisher-bin", &request.kingfisher_bin);
    }
    if manual {
        for repo in &request.repos {
            push_pair(&mut command, "--repo", repo);
        }
    }
    // The panel stores cleartext artifacts (0.3.0 `--raw`) and masks at the API
    // boundary (`DESIGN.md` 5.5, D20).
    command.push("--raw".to_owned());
    command.extend(request.advanced_args.iter().cloned());
    Ok(command)
}

fn push_pair(command: &mut Vec<String>, flag: &str, value: &str) {
    command.push(flag.to_owned());
    command.push(value.to_owned());
}

/// Options the panel owns; a client may not override them through
/// `advanced_args` (0.3.0 `MANAGED_OPTIONS`).
const MANAGED_OPTIONS: [&str; 28] = [
    "--out",
    "--state-db",
    "--scan-mode",
    "--max-repos",
    "--target-success",
    "--replacement-buffer",
    "--max-run",
    "--repo-timeout",
    "--scan-heartbeat",
    "--scan-progress-timeout",
    "--run-id",
    "--raw",
    "--masked",
    "--kingfisher-bin",
    "--output-format",
    "--validate-findings",
    "--discovery-mode",
    "--query",
    "--keyword-config",
    "--keyword-stats",
    "--keyword-feedback",
    "--range-top-id",
    "--range-cursor",
    "--range-bottom-id",
    "--range-id-batch",
    "--range-id-workers",
    "--range-boundary-guard",
    "--range-direction",
];

fn validate_advanced_args(args: &[String]) -> Result<(), LaunchError> {
    let mut index = 0;
    while index < args.len() {
        let option = &args[index];
        if !option.starts_with("--") {
            return Err(LaunchError::Invalid(format!(
                "advanced argument is not an option: {option}"
            )));
        }
        if MANAGED_OPTIONS.contains(&option.as_str()) {
            return Err(LaunchError::Invalid(format!(
                "advanced argument is managed by the panel: {option}"
            )));
        }
        let has_value = args
            .get(index + 1)
            .is_some_and(|value| !value.starts_with("--"));
        index += if has_value { 2 } else { 1 };
    }
    Ok(())
}

fn path_string(path: &FsPath) -> String {
    path.to_string_lossy().into_owned()
}

/// The `Run` object every run endpoint returns (`fixtures/api/endpoints.md` 5).
#[derive(Debug, Clone, Serialize)]
pub struct RunView {
    /// Run identifier (uuid4 hex).
    pub id: String,
    /// `queued`/`running`/`stopping`/`completed`/`partial`/`failed`/`stopped`/`deleted`.
    pub status: String,
    /// Normalized `ScanRequest`.
    pub params: Value,
    /// `report.json` summary; `{}` when absent.
    pub summary: Value,
    /// Derived progress; `{}` when absent.
    pub progress: Value,
    /// Absolute per-run directory.
    pub run_dir: String,
    /// Absolute artifact directory.
    pub out_dir: String,
    /// SQLite scan-state database.
    pub state_db: String,
    /// Child process id.
    pub pid: Option<i32>,
    /// Process exit code.
    pub exit_code: Option<i32>,
    /// Startup/runtime error.
    pub error: String,
    /// Creation instant.
    pub created_at: String,
    /// Start instant.
    pub started_at: Option<String>,
    /// Finish instant.
    pub finished_at: Option<String>,
    /// Server wall clock at response time.
    pub server_now: String,
    /// Elapsed wall-clock seconds from `started_at` to now/finish.
    pub elapsed_s: f64,
    /// Soft-delete instant.
    pub deleted_at: Option<String>,
    /// Artifacts that exist in `out_dir`.
    pub files: Vec<String>,
}

impl RunView {
    /// Render a stored run.
    #[must_use]
    pub fn from_record(record: &RunRecord) -> Self {
        let now = Utc::now();
        let elapsed_s = record.started_at.map_or(0.0, |started_at| {
            let end = record.finished_at.unwrap_or(now);
            (end - started_at).num_milliseconds().max(0) as f64 / 1000.0
        });
        Self {
            id: record.id.clone(),
            status: record.status.clone(),
            params: record.params.clone(),
            summary: record.summary.clone(),
            progress: record.progress.clone(),
            run_dir: record.run_dir.clone(),
            out_dir: record.out_dir.clone(),
            state_db: record.state_db.clone(),
            pid: record.pid,
            exit_code: record.exit_code,
            error: record.error.clone(),
            created_at: iso_utc(record.created_at),
            started_at: record.started_at.map(iso_utc),
            finished_at: record.finished_at.map(iso_utc),
            server_now: iso_utc(now),
            elapsed_s,
            deleted_at: record.deleted_at.map(iso_utc),
            files: artifact_files(&record.out_dir),
        }
    }
}

fn artifact_files(out_dir: &str) -> Vec<String> {
    ALLOWED_DOWNLOADS
        .iter()
        .copied()
        .filter(|name| FsPath::new(out_dir).join(name).is_file())
        .map(str::to_owned)
        .collect()
}

/// Query of `GET /api/runs`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListRunsQuery {
    /// One-based page number.
    pub page: Option<u32>,
    /// Page size.
    pub page_size: Option<u32>,
    /// Exact status; when absent, `deleted` is excluded.
    pub status: Option<String>,
    /// Exact `params_json.scan_mode`.
    pub scan_mode: Option<String>,
    /// Exact `params_json.discovery_mode`.
    pub discovery_mode: Option<String>,
    /// Substring of the run id.
    pub q: Option<String>,
}

/// Query of `GET /api/runs/{run_id}/events`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListEventsQuery {
    /// Strict cursor; only events with a larger id are returned.
    pub after_id: Option<i64>,
    /// Maximum events to return.
    pub limit: Option<i64>,
}

/// Query of `GET /api/runs/{run_id}/repositories`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListRunRepositoriesQuery {
    /// `all`, `discovered`, `queued`, `scanning`, `done`, `failed` or `skipped`.
    pub state: Option<String>,
    /// Case-insensitive substring over repo, source and discovery query.
    pub query: Option<String>,
    /// One-based page number.
    pub page: Option<u32>,
    /// Page size (`1..=500`).
    pub page_size: Option<u32>,
    /// Only return rows whose `last_event_seq` is greater than this value.
    ///
    /// When greater than zero, `state` and `query` are deliberately ignored so
    /// a status transition cannot be lost by the client's previous filters.
    pub after_seq: Option<i64>,
}

/// One repository folded from the run's lifecycle events.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RunRepositoryItem {
    /// `owner/name`.
    pub repo: String,
    /// Gitee repository id, when an event supplied one.
    pub repo_id: Option<i64>,
    /// Repository page, derived from `owner/name` when no URL was supplied.
    pub web_url: String,
    /// `discovered`, `queued`, `scanning`, `done`, `failed` or `skipped`.
    pub status: String,
    /// Latest lifecycle stage (`discovered`, `scanning`, `done`, `cleanup`, ...).
    pub stage: String,
    /// Discovery source.
    pub source: String,
    /// Keyword or discovery query that found the repository.
    pub discovery_query: String,
    /// Gitee repository creation timestamp.
    pub created_at: String,
    /// Stars at discovery time.
    pub stars: u64,
    /// Forks at discovery time.
    pub forks: u64,
    /// Scanned branch or ref.
    pub branch: String,
    /// Time the repository entered the run.
    pub discovered_at: String,
    /// Time scanning started.
    pub started_at: String,
    /// Time the latest scan or cleanup finished.
    pub finished_at: String,
    /// Per-repository scan duration in seconds.
    pub duration_s: f64,
    /// Raw candidates.
    pub raw: u64,
    /// Obvious fakes dropped.
    pub fake: u64,
    /// Surviving candidates.
    pub survivors: u64,
    /// Files scanned in this repository.
    pub files_scanned: u64,
    /// Bytes scanned in this repository.
    pub bytes_scanned: u64,
    /// Cache cleanup duration in milliseconds.
    pub cleanup_ms: u64,
    /// Unique surviving candidates, when the scanner reported them.
    pub unique: u64,
    /// Scanner completion status (`done`, `partial`, `skipped`, ...).
    pub scan_status: String,
    /// Reasons a partial scan did not cover every eligible file/byte.
    pub partial_reasons: Vec<String>,
    /// Scan error; empty on success.
    pub error: String,
    /// Why the repository was skipped, when reported.
    pub skip_reason: String,
    /// `done`, `pending` or `failed`; empty when no cleanup event was seen.
    pub cleanup_state: String,
    /// Cleanup failure or residual-cache error; never mixed with scan `error`.
    pub cleanup_error: String,
    /// Number of retries reported by `repo_retry`.
    pub retry_count: u64,
    /// Highest scanner sequence number applied to this row.
    pub last_event_seq: i64,
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

fn to_filter(query: ListRunsQuery) -> Result<RunFilter, ApiError> {
    let page = query.page.unwrap_or(1);
    if page < 1 {
        return Err(ApiError::validation_field(
            "page",
            "Input should be greater than or equal to 1",
        ));
    }
    let page_size = query.page_size.unwrap_or(DEFAULT_PAGE_SIZE);
    if !(1..=MAX_PAGE_SIZE).contains(&page_size) {
        return Err(ApiError::validation_field(
            "page_size",
            format!("Input should be between 1 and {MAX_PAGE_SIZE}"),
        ));
    }
    Ok(RunFilter {
        page,
        page_size,
        status: non_empty(query.status),
        scan_mode: non_empty(query.scan_mode),
        discovery_mode: non_empty(query.discovery_mode),
        q: non_empty(query.q),
    })
}

fn to_event_limit(query: &ListEventsQuery) -> Result<(i64, i64), ApiError> {
    let after_id = query.after_id.unwrap_or(0);
    if after_id < 0 {
        return Err(ApiError::validation_field(
            "after_id",
            "Input should be greater than or equal to 0",
        ));
    }
    let limit = query.limit.unwrap_or(DEFAULT_EVENT_LIMIT);
    if !(1..=MAX_EVENT_LIMIT).contains(&limit) {
        return Err(ApiError::validation_field(
            "limit",
            format!("Input should be between 1 and {MAX_EVENT_LIMIT}"),
        ));
    }
    Ok((after_id, limit))
}

fn to_repository_query(
    query: ListRunRepositoriesQuery,
) -> Result<(String, Option<String>, u32, u32, i64), ApiError> {
    let state = non_empty(query.state)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "all".to_owned());
    if ![
        "all",
        "discovered",
        "queued",
        "scanning",
        "done",
        "failed",
        "skipped",
    ]
    .contains(&state.as_str())
    {
        return Err(ApiError::validation_field(
            "state",
            "Input should be one of: all, discovered, queued, scanning, done, failed, skipped",
        ));
    }
    let page = query.page.unwrap_or(1);
    if page < 1 {
        return Err(ApiError::validation_field(
            "page",
            "Input should be greater than or equal to 1",
        ));
    }
    let page_size = query.page_size.unwrap_or(DEFAULT_REPOSITORY_PAGE_SIZE);
    if !(1..=MAX_REPOSITORY_PAGE_SIZE).contains(&page_size) {
        return Err(ApiError::validation_field(
            "page_size",
            format!("Input should be between 1 and {MAX_REPOSITORY_PAGE_SIZE}"),
        ));
    }
    let text = non_empty(query.query)
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty());
    let after_seq = query.after_seq.unwrap_or(0);
    if after_seq < 0 {
        return Err(ApiError::validation_field(
            "after_seq",
            "Input should be greater than or equal to 0",
        ));
    }
    Ok((state, text, page, page_size, after_seq))
}

fn payload_string(payload: &Value, key: &str) -> String {
    payload
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn payload_first_string(payload: &Value, keys: &[&str]) -> String {
    keys.iter()
        .map(|key| payload_string(payload, key))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

fn payload_i64(payload: &Value, key: &str) -> Option<i64> {
    payload.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn payload_u64(payload: &Value, key: &str) -> Option<u64> {
    payload.get(key).and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn payload_f64(payload: &Value, key: &str) -> Option<f64> {
    payload.get(key).and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn payload_string_list(payload: &Value, key: &str) -> Vec<String> {
    match payload.get(key) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

fn repository_web_url(payload: &Value, repo: &str) -> String {
    let explicit = payload_first_string(payload, &["html_url", "web_url"]);
    if !explicit.is_empty() {
        explicit
    } else if repo.contains("://") {
        repo.to_owned()
    } else if repo.is_empty() {
        String::new()
    } else {
        format!("https://gitee.com/{repo}")
    }
}

fn repository_terminal(status: &str) -> bool {
    matches!(status, "done" | "failed" | "skipped")
}

fn repository_stage(payload: &Value, fallback: &str) -> String {
    let stage = payload_string(payload, "stage");
    if !stage.is_empty() {
        stage
    } else {
        let scope = payload_string(payload, "scan_scope");
        if !scope.is_empty() {
            scope
        } else {
            fallback.to_owned()
        }
    }
}

fn apply_repository_discovered(
    row: &mut RunRepositoryItem,
    payload: &Value,
    event: &RunEventRecord,
) {
    if let Some(repo_id) = payload_i64(payload, "repo_id") {
        row.repo_id = Some(repo_id);
    }
    let web_url = repository_web_url(payload, &row.repo);
    if !web_url.is_empty() {
        row.web_url = web_url;
    }
    let source = payload_string(payload, "source");
    if !source.is_empty() {
        row.source = source;
    }
    let discovery_query = payload_first_string(payload, &["discovery_query", "query"]);
    if !discovery_query.is_empty() {
        row.discovery_query = discovery_query;
    }
    let created_at = payload_string(payload, "created_at");
    if !created_at.is_empty() {
        row.created_at = created_at;
    }
    if let Some(stars) = payload_u64(payload, "stars") {
        row.stars = stars;
    }
    if let Some(forks) = payload_u64(payload, "forks") {
        row.forks = forks;
    }
    let branch = payload_first_string(payload, &["default_branch", "branch"]);
    if row.branch.is_empty() && !branch.is_empty() {
        row.branch = branch;
    }
    if row.discovered_at.is_empty() {
        row.discovered_at = iso_utc(event.created_at);
    }
    if matches!(row.status.as_str(), "discovered" | "queued") {
        row.status = "queued".to_owned();
        row.stage = repository_stage(payload, "queued");
    }
}

fn apply_repository_start(row: &mut RunRepositoryItem, payload: &Value, event: &RunEventRecord) {
    let branch = payload_first_string(payload, &["branch", "ref"]);
    if !branch.is_empty() {
        row.branch = branch;
    }
    if row.started_at.is_empty() {
        row.started_at = iso_utc(event.created_at);
    }
    if !repository_terminal(&row.status) {
        row.status = "scanning".to_owned();
        row.stage = repository_stage(payload, "scanning");
    }
}

fn apply_repository_queued(row: &mut RunRepositoryItem, payload: &Value) {
    if matches!(row.status.as_str(), "discovered" | "queued") {
        row.status = "queued".to_owned();
        row.stage = repository_stage(payload, "queued");
    }
}

fn apply_repository_skipped(
    row: &mut RunRepositoryItem,
    payload: &Value,
    event: &RunEventRecord,
    created_by_skip: bool,
) {
    if !created_by_skip
        && matches!(
            row.status.as_str(),
            "queued" | "scanning" | "done" | "failed"
        )
    {
        return;
    }
    row.status = "skipped".to_owned();
    let reason = payload_first_string(payload, &["skip_reason", "reason"]);
    if !reason.is_empty() {
        row.skip_reason = reason;
    }
    let source = payload_string(payload, "source");
    if !source.is_empty() {
        row.source = source;
    }
    let discovery_query = payload_first_string(payload, &["discovery_query", "query"]);
    if !discovery_query.is_empty() {
        row.discovery_query = discovery_query;
    }
    row.stage = repository_stage(payload, "skipped");
    row.finished_at = iso_utc(event.created_at);
}

fn apply_repository_retry(row: &mut RunRepositoryItem, payload: &Value, event: &RunEventRecord) {
    if matches!(row.status.as_str(), "done" | "skipped") {
        return;
    }
    let retry_count =
        payload_u64(payload, "attempt").unwrap_or_else(|| row.retry_count.saturating_add(1));
    row.retry_count = row.retry_count.max(retry_count);
    let error = payload_string(payload, "error");
    if !error.is_empty() {
        row.error = error;
    }
    row.skip_reason.clear();
    row.finished_at.clear();
    if row.started_at.is_empty() {
        row.started_at = iso_utc(event.created_at);
    }
    row.status = "scanning".to_owned();
    row.stage = repository_stage(payload, "scanning");
}

fn apply_repository_done(row: &mut RunRepositoryItem, payload: &Value, event: &RunEventRecord) {
    row.finished_at = iso_utc(event.created_at);
    if let Some(duration_s) = payload_f64(payload, "duration_s") {
        row.duration_s = duration_s;
    }
    if let Some(raw) = payload_u64(payload, "raw") {
        row.raw = raw;
    }
    if let Some(fake) = payload_u64(payload, "fake") {
        row.fake = fake;
    }
    if let Some(survivors) = payload_u64(payload, "survivors") {
        row.survivors = survivors;
    }
    if let Some(files_scanned) = payload_u64(payload, "files_scanned") {
        row.files_scanned = files_scanned;
    }
    if let Some(bytes_scanned) = payload_u64(payload, "bytes_scanned") {
        row.bytes_scanned = bytes_scanned;
    }
    if let Some(cleanup_ms) = payload_u64(payload, "cleanup_ms") {
        row.cleanup_ms = cleanup_ms;
    }
    if let Some(unique) = payload_u64(payload, "unique") {
        row.unique = unique;
    }
    row.scan_status = payload_string(payload, "scan_status");
    row.partial_reasons = payload_string_list(payload, "partial_reasons");
    row.error = payload_string(payload, "error");
    row.skip_reason = payload_string(payload, "skip_reason");
    let cleanup_state = payload_string(payload, "cleanup_state");
    if !cleanup_state.is_empty() {
        row.cleanup_state = cleanup_state;
    }
    row.status = if row.scan_status == "skipped" {
        "skipped".to_owned()
    } else if row.scan_status == "partial" {
        "done".to_owned()
    } else if !row.error.is_empty() {
        "failed".to_owned()
    } else {
        "done".to_owned()
    };
    let stage_fallback = if row.scan_status.is_empty() {
        row.status.clone()
    } else {
        row.scan_status.clone()
    };
    row.stage = repository_stage(payload, &stage_fallback);
}

fn apply_repository_cleanup_done(
    row: &mut RunRepositoryItem,
    payload: &Value,
    event: &RunEventRecord,
) {
    let residual = payload
        .get("residual")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if residual {
        row.cleanup_state = "failed".to_owned();
        let error = payload_string(payload, "error");
        row.cleanup_error = if error.is_empty() {
            "cleanup residual remains".to_owned()
        } else {
            error
        };
    } else {
        row.cleanup_state = "done".to_owned();
        row.cleanup_error.clear();
    }
    if let Some(cleanup_ms) =
        payload_u64(payload, "cleanup_ms").or_else(|| payload_u64(payload, "duration_ms"))
    {
        row.cleanup_ms = cleanup_ms;
    }
    row.stage = repository_stage(payload, "cleanup");
    row.finished_at = iso_utc(event.created_at);
}

fn apply_repository_cleanup_failed(
    row: &mut RunRepositoryItem,
    payload: &Value,
    event: &RunEventRecord,
) {
    row.cleanup_state = "failed".to_owned();
    let error = payload_string(payload, "error");
    row.cleanup_error = if error.is_empty() {
        "cleanup failed".to_owned()
    } else {
        error
    };
    if let Some(cleanup_ms) =
        payload_u64(payload, "cleanup_ms").or_else(|| payload_u64(payload, "duration_ms"))
    {
        row.cleanup_ms = cleanup_ms;
    }
    row.stage = repository_stage(payload, "cleanup");
    row.finished_at = iso_utc(event.created_at);
}

/// Fold repository lifecycle events into one row per repository.
///
/// Events are ordered by `(seq, id)`, so a duplicated or replayed event cannot
/// create a second row. A terminal scan result is not downgraded by a later
/// (but out-of-order) `repo_scan_start` or duplicate `repo_discovered` event.
#[must_use]
pub fn fold_repository_events(events: &[RunEventRecord]) -> Vec<RunRepositoryItem> {
    let mut ordered: Vec<&RunEventRecord> = events
        .iter()
        .filter(|event| RUN_REPOSITORY_EVENTS.contains(&event.event.as_str()))
        .collect();
    ordered.sort_by_key(|event| (event.seq, event.id));

    let mut rows: HashMap<String, RunRepositoryItem> = HashMap::new();
    for event in ordered {
        let repo = payload_string(&event.payload, "repo");
        if repo.is_empty() {
            continue;
        }
        let created_by_skip = !rows.contains_key(&repo);
        let row = rows
            .entry(repo.clone())
            .or_insert_with(|| RunRepositoryItem {
                repo: repo.clone(),
                repo_id: None,
                web_url: format!("https://gitee.com/{repo}"),
                status: "queued".to_owned(),
                stage: "queued".to_owned(),
                source: String::new(),
                discovery_query: String::new(),
                created_at: String::new(),
                stars: 0,
                forks: 0,
                branch: String::new(),
                discovered_at: String::new(),
                started_at: String::new(),
                finished_at: String::new(),
                duration_s: 0.0,
                raw: 0,
                fake: 0,
                survivors: 0,
                files_scanned: 0,
                bytes_scanned: 0,
                cleanup_ms: 0,
                unique: 0,
                scan_status: String::new(),
                partial_reasons: Vec::new(),
                error: String::new(),
                skip_reason: String::new(),
                cleanup_state: String::new(),
                cleanup_error: String::new(),
                retry_count: 0,
                last_event_seq: 0,
            });
        row.last_event_seq = row.last_event_seq.max(event.seq);
        match event.event.as_str() {
            "repo_discovered" => {
                apply_repository_discovered(row, &event.payload, event);
            }
            "repo_scan_start" => {
                apply_repository_start(row, &event.payload, event);
            }
            "repo_queued" => {
                apply_repository_queued(row, &event.payload);
            }
            "repo_skipped" => {
                apply_repository_skipped(row, &event.payload, event, created_by_skip);
            }
            "repo_retry" => {
                apply_repository_retry(row, &event.payload, event);
            }
            "repo_scan_done" => {
                apply_repository_done(row, &event.payload, event);
            }
            "repo_cleanup_done" => {
                apply_repository_cleanup_done(row, &event.payload, event);
            }
            "repo_cleanup_failed" => {
                apply_repository_cleanup_failed(row, &event.payload, event);
            }
            _ => {}
        }
    }

    let mut rows: Vec<RunRepositoryItem> = rows.into_values().collect();
    rows.sort_by(|left, right| {
        repository_sort_priority(&left.status)
            .cmp(&repository_sort_priority(&right.status))
            .then_with(|| right.last_event_seq.cmp(&left.last_event_seq))
            .then_with(|| left.repo.cmp(&right.repo))
    });
    rows
}

fn repository_sort_priority(status: &str) -> u8 {
    match status {
        "scanning" => 0,
        "queued" => 1,
        "discovered" => 2,
        _ => 3,
    }
}

fn repository_matches_query(row: &RunRepositoryItem, query: &str) -> bool {
    row.repo.to_lowercase().contains(query)
        || row.source.to_lowercase().contains(query)
        || row.discovery_query.to_lowercase().contains(query)
}

fn interrupt_unfinished_repositories(
    rows: &mut [RunRepositoryItem],
    run_status: &str,
    synthetic_seq: i64,
) -> bool {
    if !is_terminal_status(run_status) && run_status != "deleted" {
        return false;
    }
    let mut changed = false;
    for row in rows {
        if matches!(row.status.as_str(), "scanning" | "queued" | "discovered") {
            row.status = "failed".to_owned();
            row.stage = "interrupted".to_owned();
            // A stopped run may have no repo_scan_done event. Advance the
            // synthetic row cursor so after_seq incrementals return this
            // derived state exactly once.
            row.last_event_seq = row.last_event_seq.max(synthetic_seq);
            changed = true;
            if row.error.is_empty() {
                row.error = format!("run {run_status} before repository completed");
            }
        }
    }
    changed
}

async fn all_run_repository_events(
    state: &AppState,
    run_id: &str,
) -> ApiResult<Vec<RunEventRecord>> {
    let mut events = Vec::new();
    let mut after_id = 0_i64;
    loop {
        let page = state
            .run_store
            .list_repository_events(run_id, after_id, MAX_EVENT_LIMIT)
            .await
            .map_err(|error| ApiError::from_store(&error, "runs.list_repository_events"))?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        let next_id = page.last().map_or(after_id, |event| event.id);
        events.extend(page);
        if next_id <= after_id || page_len < usize::try_from(MAX_EVENT_LIMIT).unwrap_or(usize::MAX)
        {
            break;
        }
        after_id = next_id;
    }
    Ok(events)
}

/// `GET /api/runs`.
///
/// # Errors
///
/// `401` without a session, `422` for invalid pagination, `500` on store
/// failure.
pub async fn list_runs(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<ListRunsQuery>,
) -> ApiResult<Json<Value>> {
    let filter = to_filter(query)?;
    let page = state
        .run_store
        .list_runs(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.list"))?;
    let items: Vec<RunView> = page.items.iter().map(RunView::from_record).collect();
    Ok(Json(json!({
        "items": items,
        "total": page.total,
        "page": filter.page,
        "page_size": filter.page_size,
    })))
}

/// Promote the newest run-local keyword snapshot when the shared file is
/// missing or older.
///
/// This is the recovery path for a failed shared-state write: the next launch
/// cannot silently fall back to an older shared file while a newer snapshot
/// already contains the learned statistics.
async fn reconcile_shared_keyword_state(state: &AppState, scan_mode: &str) {
    let shared = state.config.keyword_state_for(scan_mode);
    let filter = RunFilter {
        page: 1,
        page_size: 50,
        scan_mode: Some(scan_mode.to_owned()),
        ..RunFilter::default()
    };
    let runs = match state.run_store.list_runs(&filter).await {
        Ok(page) => page.items,
        Err(error) => {
            tracing::warn!(%error, scan_mode, "could not list runs for keyword-state recovery");
            return;
        }
    };
    let candidates = runs
        .iter()
        .map(|run| PathBuf::from(&run.out_dir).join(crate::keywords::KEYWORD_ENGINE_FILE));
    if let Some(snapshot) = promote_newer_keyword_snapshot(&shared, candidates) {
        tracing::info!(
            shared = %shared.display(),
            snapshot = %snapshot.display(),
            "promoted a newer keyword snapshot into shared state"
        );
    }
}

fn promote_newer_keyword_snapshot(
    shared: &FsPath,
    snapshots: impl IntoIterator<Item = PathBuf>,
) -> Option<PathBuf> {
    let shared_modified = std::fs::read(shared)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(is_keyword_snapshot)
        .and_then(|_| {
            std::fs::metadata(shared)
                .and_then(|metadata| metadata.modified())
                .ok()
        });
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for snapshot in snapshots {
        let Ok(metadata) = std::fs::metadata(&snapshot) else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if shared_modified.is_some_and(|shared| modified <= shared) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&snapshot) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if !is_keyword_snapshot(&value) {
            continue;
        }
        if newest
            .as_ref()
            .is_none_or(|(current, _)| modified > *current)
        {
            newest = Some((modified, snapshot));
        }
    }
    let (_, snapshot) = newest?;
    if let Some(parent) = shared.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file_name = shared
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("keyword-engine.json");
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp = shared.with_file_name(format!(
        "{file_name}.{}.{nonce}.promote.tmp",
        std::process::id()
    ));
    if std::fs::copy(&snapshot, &temp).is_err() {
        let _ = std::fs::remove_file(&temp);
        return None;
    }
    if let Err(first_error) = std::fs::rename(&temp, shared) {
        // Unix rename replaces atomically. Windows refuses to replace an
        // existing destination, so keep the old file as a rollback copy until
        // the promoted file is in place.
        if !shared.exists() {
            let _ = std::fs::remove_file(&temp);
            tracing::warn!(
                shared = %shared.display(),
                error = %first_error,
                "could not promote keyword snapshot"
            );
            return None;
        }
        let backup = shared.with_file_name(format!("{file_name}.{nonce}.promote.bak"));
        if std::fs::rename(shared, &backup).is_err() {
            let _ = std::fs::remove_file(&temp);
            return None;
        }
        if std::fs::rename(&temp, shared).is_err() {
            let _ = std::fs::rename(&backup, shared);
            let _ = std::fs::remove_file(&temp);
            return None;
        }
        let _ = std::fs::remove_file(&backup);
    }
    if !shared.exists() {
        return None;
    }
    Some(snapshot)
}

fn is_keyword_snapshot(value: &Value) -> bool {
    value.get("queries").and_then(Value::as_array).is_some()
        || value.get("stats").and_then(Value::as_object).is_some()
}

/// `POST /api/runs`.
///
/// # Errors
///
/// `422` for invalid params, `429`/`409` for the concurrency caps, `400` when
/// the launcher rejects the command, `500` when the process cannot start.
pub async fn create_run(
    State(state): State<AppState>,
    context: ClientContext,
    _user: CurrentUser,
    ApiJson(payload): ApiJson<ScanRequest>,
) -> ApiResult<Response> {
    payload.validate().map_err(ApiError::from)?;
    let view = launch_run(&state, &context, payload).await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// Insert the run row, start the process and return the stored run.
pub(crate) async fn launch_run(
    state: &AppState,
    context: &ClientContext,
    request: ScanRequest,
) -> ApiResult<RunView> {
    let config = &state.config;
    let active = state
        .run_store
        .count_active_runs()
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.count_active"))?;
    if config.max_active_runs > 0 && active >= i64::try_from(config.max_active_runs).unwrap_or(0) {
        return Err(ApiError::too_many(format!(
            "too many active scans (max {})",
            config.max_active_runs
        )));
    }
    let active_in_mode = state
        .run_store
        .count_active_runs_in_mode(&request.scan_mode)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.count_active_mode"))?;
    if config.max_active_runs_per_mode > 0
        && active_in_mode >= i64::try_from(config.max_active_runs_per_mode).unwrap_or(0)
    {
        return Err(ApiError::conflict(format!(
            "another {} scan is already active; wait for it to finish to keep repository \
             state deduplicated",
            request.scan_mode
        )));
    }
    reconcile_shared_keyword_state(state, &request.scan_mode).await;

    let run_id = crate::auth::random_hex(16);
    let run_dir = config.runs_dir.join(&run_id);
    let out_dir = run_dir.join("out");
    let state_db = config.state_db_for(&request.scan_mode);
    let mut request = request;
    if request.keyword_only {
        request.discovery_mode = "keyword".to_owned();
    }
    let mut keyword = match request.keyword_config.clone() {
        Some(config) => config,
        None => load_config(state).await?,
    };
    let mut queries = Vec::new();
    let mut seen = HashSet::new();
    for query in request.queries.iter().chain(keyword.custom_queries.iter()) {
        let query = query.trim();
        if !query.is_empty() && seen.insert(query.to_lowercase()) {
            queries.push(query.to_owned());
        }
    }
    keyword.custom_queries = queries.clone();
    request.queries = queries;
    request.keyword_config = Some(keyword.clone());
    tokio::fs::create_dir_all(&run_dir)
        .await
        .map_err(|source| {
            ApiError::internal_detail(format!(
                "failed to create run directory {}: {source}",
                run_dir.display()
            ))
        })?;
    let engine_config = serde_json::to_string_pretty(&engine_config_json(&keyword))
        .map_err(|error| ApiError::internal_detail(error.to_string()))?;
    tokio::fs::write(run_dir.join("keyword-config.json"), engine_config)
        .await
        .map_err(|source| {
            ApiError::internal_detail(format!(
                "failed to write keyword config in {}: {source}",
                run_dir.display()
            ))
        })?;
    let params = serde_json::to_value(&request).map_err(|error| {
        tracing::error!(%error, "ScanRequest failed to serialize");
        ApiError::internal()
    })?;
    let created_at = Utc::now();
    let new_run = NewRun {
        id: run_id.clone(),
        status: "queued".to_owned(),
        params,
        run_dir: path_string(&run_dir),
        out_dir: path_string(&out_dir),
        state_db: path_string(&state_db),
        created_at,
    };
    state
        .run_store
        .insert_run(&new_run)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.insert"))?;

    let launch = LaunchContext {
        run_id: run_id.clone(),
        request,
        run_dir,
        out_dir,
        state_db,
    };
    match state.launcher.start(&launch).await {
        Ok(launched) => {
            let started_at = Utc::now();
            state
                .run_store
                .mark_started(
                    &run_id,
                    launched.pid.and_then(|pid| i32::try_from(pid).ok()),
                    started_at,
                )
                .await
                .map_err(|error| ApiError::from_store(&error, "runs.mark_started"))?;
            state
                .realtime
                .publish("run.status", json!({"run_id": run_id, "status": "running"}));
            state
                .audit(
                    "run.start",
                    &run_id,
                    context,
                    json!({"scan_mode": launch.request.scan_mode}),
                )
                .await;
            let record = state
                .run_store
                .get_run(&run_id)
                .await
                .map_err(|error| ApiError::from_store(&error, "runs.get"))?
                .ok_or_else(ApiError::internal)?;
            Ok(RunView::from_record(&record))
        }
        Err(LaunchError::Invalid(message)) => {
            fail_run(state, &run_id, &message).await;
            Err(ApiError::bad_request(message))
        }
        Err(LaunchError::Spawn(message)) => {
            let detail = format!("failed to start scanner: {message}");
            fail_run(state, &run_id, &detail).await;
            Err(ApiError::internal_detail(detail))
        }
        Err(LaunchError::NotActive) => {
            let detail = "failed to start scanner: launcher is not tracking the run".to_owned();
            fail_run(state, &run_id, &detail).await;
            Err(ApiError::internal_detail(detail))
        }
    }
}

async fn fail_run(state: &AppState, run_id: &str, error: &str) {
    if let Err(store_error) = state.run_store.mark_failed(run_id, error, Utc::now()).await {
        tracing::warn!(%store_error, %run_id, "failed to store the launch failure");
    }
    state.realtime.publish(
        "run.status",
        json!({"run_id": run_id, "status": "failed", "error": error}),
    );
}

/// `GET /api/runs/{run_id}`.
///
/// # Errors
///
/// `404 {"detail":"run not found"}`.
pub async fn get_run(
    State(state): State<AppState>,
    _user: CurrentUser,
    Path(run_id): Path<String>,
) -> ApiResult<Json<RunView>> {
    let record = load_run(&state, &run_id).await?;
    Ok(Json(RunView::from_record(&record)))
}

/// `POST /api/runs/{run_id}/stop`.
///
/// # Errors
///
/// `404` when the run does not exist, `409 {"detail":"run is not active"}`
/// when no process is attached.
pub async fn stop_run(
    State(state): State<AppState>,
    context: ClientContext,
    _user: CurrentUser,
    Path(run_id): Path<String>,
) -> ApiResult<Json<RunView>> {
    let record = load_run(&state, &run_id).await?;
    if is_terminal_status(&record.status) || record.status == "deleted" {
        return Err(ApiError::conflict("run is not active"));
    }
    match state.launcher.stop(&run_id).await {
        Ok(()) => {}
        Err(LaunchError::NotActive) => return Err(ApiError::conflict("run is not active")),
        Err(error) => {
            return Err(ApiError::internal_detail(format!(
                "failed to stop scanner: {error}"
            )));
        }
    }
    state
        .run_store
        .mark_stopping(&run_id)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.mark_stopping"))?;
    state.realtime.publish(
        "run.status",
        json!({"run_id": run_id, "status": "stopping"}),
    );
    state.audit("run.stop", &run_id, &context, json!({})).await;
    let record = load_run(&state, &run_id).await?;
    Ok(Json(RunView::from_record(&record)))
}

/// `POST /api/runs/{run_id}/retry`: a new run with `--resume --retry-failed`.
///
/// # Errors
///
/// `404`, `409` when the run is active or deleted, `400` when its parameters
/// are invalid, plus every `POST /api/runs` error.
pub async fn retry_run(
    State(state): State<AppState>,
    context: ClientContext,
    _user: CurrentUser,
    Path(run_id): Path<String>,
) -> ApiResult<Response> {
    let record = load_run(&state, &run_id).await?;
    if is_active_status(&record.status) {
        return Err(ApiError::conflict("run is still active"));
    }
    if record.status == "deleted" {
        return Err(ApiError::conflict("deleted run cannot be retried"));
    }
    let mut request: ScanRequest = serde_json::from_value(record.params.clone())
        .map_err(|_| ApiError::bad_request("run parameters are invalid"))?;
    for flag in ["--resume", "--retry-failed"] {
        if !request.advanced_args.iter().any(|arg| arg == flag) {
            request.advanced_args.push(flag.to_owned());
        }
    }
    request.validate().map_err(ApiError::from)?;
    let view = launch_run(&state, &context, request).await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// `DELETE /api/runs/{run_id}`: soft delete and remove `run_dir`.
///
/// # Errors
///
/// `404`, `409 {"detail":"run is still active"}`.
pub async fn delete_run(
    State(state): State<AppState>,
    context: ClientContext,
    _user: CurrentUser,
    Path(run_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let record = load_run(&state, &run_id).await?;
    if is_active_status(&record.status) {
        return Err(ApiError::conflict("run is still active"));
    }
    state
        .run_store
        .soft_delete(&run_id, Utc::now())
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.soft_delete"))?;
    if !record.run_dir.is_empty() {
        tokio::fs::remove_dir_all(&record.run_dir).await.ok();
    }
    state
        .audit("run.delete", &run_id, &context, json!({}))
        .await;
    state
        .realtime
        .publish("run.deleted", json!({"run_id": run_id}));
    state
        .realtime
        .publish("finding.updated", json!({"run_id": run_id}));
    state
        .realtime
        .publish("coverage.updated", json!({"run_id": run_id}));
    Ok(Json(json!({"ok": true})))
}

/// `GET /api/runs/{run_id}/events`.
///
/// # Errors
///
/// `404 {"detail":"run not found"}`; `422` for an invalid cursor or limit.
pub async fn list_events(
    State(state): State<AppState>,
    _user: CurrentUser,
    Path(run_id): Path<String>,
    ApiQuery(query): ApiQuery<ListEventsQuery>,
) -> ApiResult<Json<Value>> {
    let (after_id, limit) = to_event_limit(&query)?;
    load_run(&state, &run_id).await?;
    let events = state
        .run_store
        .list_events(&run_id, after_id, limit)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.list_events"))?;
    let items: Vec<Value> = events
        .iter()
        .map(|event| {
            json!({
                "id": event.id,
                "seq": event.seq,
                "event": event.event,
                "payload": event_payload(&event.payload),
                "created_at": iso_utc(event.created_at),
            })
        })
        .collect();
    Ok(Json(json!({ "items": items })))
}

/// `GET /api/runs/{run_id}/repositories`.
///
/// The response is folded from the run's existing `runevent` rows. No
/// repository snapshot table is introduced and no raw key material is read.
///
/// # Errors
///
/// `404 {"detail":"run not found"}`, `422` for invalid filters/pagination, and
/// `500` when the event store fails.
pub async fn list_run_repositories(
    State(state): State<AppState>,
    _user: CurrentUser,
    Path(run_id): Path<String>,
    ApiQuery(query): ApiQuery<ListRunRepositoriesQuery>,
) -> ApiResult<Json<Value>> {
    let (selected_state, text_query, page, page_size, after_seq) = to_repository_query(query)?;
    let record = load_run(&state, &run_id).await?;
    let events = all_run_repository_events(&state, &run_id).await?;
    let mut last_seq = events.iter().map(|event| event.seq).max().unwrap_or(0);
    let last_event_id = events.iter().map(|event| event.id).max().unwrap_or(0);
    let mut rows = fold_repository_events(&events);
    let synthetic_seq = last_seq.saturating_add(1);
    if interrupt_unfinished_repositories(&mut rows, &record.status, synthetic_seq) {
        last_seq = synthetic_seq;
    }
    let filtered: Vec<RunRepositoryItem> = rows
        .into_iter()
        .filter(|row| row.last_event_seq > after_seq)
        .filter(|row| after_seq > 0 || selected_state == "all" || row.status == selected_state)
        .filter(|row| {
            after_seq > 0
                || text_query
                    .as_deref()
                    .is_none_or(|query| repository_matches_query(row, query))
        })
        .collect();
    let total = filtered.len();
    let offset = u64::from(page.saturating_sub(1)).saturating_mul(u64::from(page_size));
    let offset = usize::try_from(offset).unwrap_or(usize::MAX);
    let items: Vec<RunRepositoryItem> = filtered
        .into_iter()
        .skip(offset)
        .take(page_size as usize)
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": total,
        "page": page,
        "page_size": page_size,
        "last_seq": last_seq,
        "last_event_id": last_event_id,
    })))
}

/// 0.3.0 `_safe_event_payload`: objects pass through, anything else is wrapped.
fn event_payload(payload: &Value) -> Value {
    match payload {
        Value::Object(_) => payload.clone(),
        other => json!({ "payload": other }),
    }
}

/// `GET /api/runs/{run_id}/download/{name}`.
///
/// # Errors
///
/// `404 {"detail":"file not found"}` for an unknown or missing artifact,
/// `404 {"detail":"run not found"}`, `409` while the run is active, `400
/// {"detail":"invalid path"}` when the artifact escapes `out_dir`.
pub async fn download(
    State(state): State<AppState>,
    _user: CurrentUser,
    Path((run_id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    if !ALLOWED_DOWNLOADS.contains(&name.as_str()) {
        return Err(ApiError::not_found("file not found"));
    }
    let record = load_run(&state, &run_id).await?;
    if is_active_status(&record.status) {
        return Err(ApiError::conflict(
            "run files are available after the run finishes",
        ));
    }
    let root = FsPath::new(&record.out_dir).to_path_buf();
    let resolved = tokio::fs::canonicalize(root.join(&name))
        .await
        .map_err(|_| ApiError::not_found("file not found"))?;
    let root_resolved = tokio::fs::canonicalize(&root)
        .await
        .unwrap_or_else(|_| root.clone());
    if !resolved.starts_with(&root_resolved) {
        return Err(ApiError::bad_request("invalid path"));
    }
    let bytes = read_download_artifact_once(&resolved)
        .await?
        .ok_or_else(|| ApiError::not_found("file not found"))?;
    let db_keys = export_run_raw_keys(&state, &run_id).await?;
    let artifact_name = name.clone();
    let sanitized = tokio::task::spawn_blocking(move || {
        sanitize_download_artifact(&artifact_name, &bytes, &db_keys)
    })
    .await
    .map_err(|_| ApiError::internal())??;
    let disposition = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
        .map_err(|_| ApiError::internal())?;
    Ok((
        StatusCode::OK,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static(download_content_type(&name)),
            ),
            (CONTENT_DISPOSITION, disposition),
        ],
        sanitized,
    )
        .into_response())
}

fn download_content_type(name: &str) -> &'static str {
    match name {
        "report.json" | "validation.json" => "application/json",
        "report.md" => "text/markdown; charset=utf-8",
        "candidates.csv" => "text/csv; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    }
}

async fn read_download_artifact_once(path: &FsPath) -> ApiResult<Option<Vec<u8>>> {
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(ApiError::not_found("file not found")),
    };
    let metadata = file.metadata().await.map_err(|_| ApiError::internal())?;
    if metadata.len() > MAX_SANITIZED_DOWNLOAD_BYTES {
        return Err(download_too_large());
    }
    let capacity = usize::try_from(metadata.len()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    let mut limited = file.take(MAX_SANITIZED_DOWNLOAD_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| ApiError::not_found("file not found"))?;
    if bytes.len() as u64 > MAX_SANITIZED_DOWNLOAD_BYTES {
        return Err(download_too_large());
    }
    Ok(Some(bytes))
}

async fn export_run_raw_keys(state: &AppState, run_id: &str) -> ApiResult<Vec<String>> {
    let filter = FindingFilter {
        run_id: Some(run_id.to_owned()),
        include_fake: true,
        include_incomplete: true,
        include_deleted_runs: true,
        ..FindingFilter::default()
    };
    let rows = state
        .panel_store
        .export_findings(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.download.findings"))?;
    let mut keys = Vec::with_capacity(rows.len());
    for row in rows {
        let ciphertext = if row.raw_key_encrypted.is_empty() {
            match row.credential_id {
                Some(credential_id) => state
                    .panel_store
                    .credential_key_ciphertext(credential_id)
                    .await
                    .map_err(|error| ApiError::from_store(&error, "runs.download.credential"))?
                    .unwrap_or_default(),
                None => String::new(),
            }
        } else {
            row.raw_key_encrypted
        };
        if ciphertext.is_empty() {
            continue;
        }
        let key = state.sealer.open(&ciphertext);
        if key.is_empty() {
            return Err(ApiError::internal_detail(
                "failed to decrypt a stored raw key; refusing to serve artifacts",
            ));
        }
        keys.push(key);
    }
    Ok(keys)
}

fn download_too_large() -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "artifact is too large to sanitize safely",
    )
}

fn artifact_text<'a>(name: &str, bytes: &'a [u8]) -> ApiResult<&'a str> {
    std::str::from_utf8(bytes).map_err(|_| {
        ApiError::internal_detail(format!(
            "{name} is not valid UTF-8; refusing to serve unsanitized bytes"
        ))
    })
}

fn merge_raw_keys(db_keys: &[String], artifact_keys: Vec<String>) -> ApiResult<Vec<String>> {
    merge_raw_keys_with_limits(
        db_keys,
        artifact_keys,
        MAX_DOWNLOAD_KEYS,
        MAX_DOWNLOAD_KEY_BYTES,
    )
}

fn merge_raw_keys_with_limits(
    db_keys: &[String],
    artifact_keys: Vec<String>,
    max_keys: usize,
    max_bytes: usize,
) -> ApiResult<Vec<String>> {
    let mut keys = Vec::with_capacity(db_keys.len() + artifact_keys.len());
    keys.extend_from_slice(db_keys);
    keys.extend(artifact_keys);
    normalize_raw_keys(&mut keys);
    enforce_raw_key_limits(&keys, max_keys, max_bytes)?;
    Ok(keys)
}

fn enforce_raw_key_limits(keys: &[String], max_keys: usize, max_bytes: usize) -> ApiResult<()> {
    if keys.len() > max_keys {
        return Err(download_too_large());
    }
    let mut total_bytes = 0usize;
    for key in keys {
        total_bytes = total_bytes.saturating_add(key.len());
        if total_bytes > max_bytes {
            return Err(download_too_large());
        }
    }
    Ok(())
}

fn sanitize_download_artifact(name: &str, bytes: &[u8], db_keys: &[String]) -> ApiResult<Vec<u8>> {
    match name {
        "events.jsonl" => sanitize_events_jsonl(bytes, db_keys),
        "candidates.csv" => sanitize_candidates_csv(bytes, db_keys),
        "report.json" | "validation.json" => sanitize_json(name, bytes, db_keys),
        "report.md" => sanitize_markdown(bytes, db_keys),
        _ => Err(ApiError::not_found("file not found")),
    }
}

fn sanitize_events_jsonl(bytes: &[u8], db_keys: &[String]) -> ApiResult<Vec<u8>> {
    let text = artifact_text("events.jsonl", bytes)?;
    let mut artifact_keys = Vec::new();
    let mut line_count = 0usize;
    for (index, raw_line) in text.split_inclusive('\n').enumerate() {
        let body = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let body = body.strip_suffix('\r').unwrap_or(body);
        line_count += 1;
        if line_count > MAX_SANITIZED_DOWNLOAD_LINES {
            return Err(download_too_large());
        }
        if body.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(body).map_err(|_| {
            ApiError::internal_detail(format!(
                "events.jsonl line {} is not valid JSON; refusing to serve it",
                index + 1
            ))
        })?;
        collect_raw_keys(&value, &mut artifact_keys);
    }
    let keys = merge_raw_keys(db_keys, artifact_keys)?;
    let mut sanitized = Vec::with_capacity(bytes.len());
    for (index, raw_line) in text.split_inclusive('\n').enumerate() {
        let (body, newline) = if let Some(body) = raw_line.strip_suffix("\r\n") {
            (body, "\r\n")
        } else if let Some(body) = raw_line.strip_suffix('\n') {
            (body, "\n")
        } else {
            (raw_line, "")
        };
        if body.trim().is_empty() {
            sanitized.extend_from_slice(newline.as_bytes());
            continue;
        }
        let value: Value = serde_json::from_str(body).map_err(|_| {
            ApiError::internal_detail(format!(
                "events.jsonl line {} is not valid JSON; refusing to serve it",
                index + 1
            ))
        })?;
        let masked = mask_value_with_keys(&value, &keys);
        let encoded = serde_json::to_vec(&masked).map_err(|_| ApiError::internal())?;
        sanitized.extend_from_slice(&encoded);
        sanitized.extend_from_slice(newline.as_bytes());
    }
    Ok(sanitized)
}

fn sanitize_candidates_csv(bytes: &[u8], db_keys: &[String]) -> ApiResult<Vec<u8>> {
    let text = artifact_text("candidates.csv", bytes)?;
    let rows = parse_strict_candidates_csv(text)?;
    let raw_key_index = CSV_FIELDS
        .iter()
        .position(|field| *field == "raw_key")
        .expect("CSV_FIELDS contains raw_key");
    let mut artifact_keys = Vec::new();
    for row in &rows {
        let key = &row[raw_key_index];
        if !key.is_empty() {
            artifact_keys.push(key.clone());
        }
    }
    let keys = merge_raw_keys(db_keys, artifact_keys)?;
    let mut sanitized = Vec::with_capacity(bytes.len());
    sanitized.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    let header: Vec<String> = CSV_FIELDS.iter().map(|field| (*field).to_owned()).collect();
    write_csv_record(&mut sanitized, &header);
    for row in rows {
        let mut fields = Vec::with_capacity(CSV_FIELDS.len());
        for (index, value) in row.into_iter().enumerate() {
            let masked = if index == raw_key_index {
                crate::crypto::mask_key(&value)
            } else {
                mask_text_with_keys(&value, &keys)
            };
            fields.push(masked);
        }
        write_csv_record(&mut sanitized, &fields);
    }
    Ok(sanitized)
}

fn parse_strict_candidates_csv(text: &str) -> ApiResult<Vec<Vec<String>>> {
    let text = text
        .strip_prefix('\u{feff}')
        .ok_or_else(|| csv_contract_error("missing UTF-8 BOM"))?;
    if !text.ends_with("\r\n") {
        return Err(csv_contract_error(
            "file is truncated or does not end with CRLF",
        ));
    }

    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut after_quote = false;
    let mut characters = text.chars().peekable();
    let mut record_count = 0usize;
    while let Some(character) = characters.next() {
        if quoted {
            match character {
                '"' if characters.peek() == Some(&'"') => {
                    characters.next();
                    field.push('"');
                }
                '"' => {
                    quoted = false;
                    after_quote = true;
                }
                _ => field.push(character),
            }
            continue;
        }
        if after_quote {
            match character {
                ',' => {
                    row.push(std::mem::take(&mut field));
                    after_quote = false;
                }
                '\r' if characters.peek() == Some(&'\n') => {
                    characters.next();
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                    after_quote = false;
                    record_count += 1;
                    if record_count > MAX_SANITIZED_DOWNLOAD_LINES {
                        return Err(download_too_large());
                    }
                }
                _ => return Err(csv_contract_error("characters after a closing quote")),
            }
            continue;
        }
        match character {
            '"' if field.is_empty() => quoted = true,
            '"' => return Err(csv_contract_error("quote inside an unquoted field")),
            ',' => row.push(std::mem::take(&mut field)),
            '\r' if characters.peek() == Some(&'\n') => {
                characters.next();
                row.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut row));
                record_count += 1;
                if record_count > MAX_SANITIZED_DOWNLOAD_LINES {
                    return Err(download_too_large());
                }
            }
            '\r' | '\n' => return Err(csv_contract_error("records must use CRLF")),
            _ => field.push(character),
        }
    }
    if quoted {
        return Err(csv_contract_error("unclosed quoted field"));
    }
    if after_quote || !field.is_empty() || !row.is_empty() {
        return Err(csv_contract_error("truncated record"));
    }
    if records.is_empty() {
        return Err(csv_contract_error("missing header"));
    }
    let header = records.remove(0);
    if header.as_slice() != CSV_FIELDS {
        return Err(csv_contract_error(
            "header does not match the fixed 22-column contract",
        ));
    }
    for (index, record) in records.iter().enumerate() {
        if record.len() != CSV_FIELDS.len() {
            return Err(csv_contract_error(format!(
                "row {} has {} columns, expected {}",
                index + 2,
                record.len(),
                CSV_FIELDS.len()
            )));
        }
    }
    Ok(records)
}

fn csv_contract_error(message: impl Into<String>) -> ApiError {
    ApiError::internal_detail(format!(
        "candidates.csv is not a strict 22-column CRLF CSV: {}",
        message.into()
    ))
}

fn write_csv_record(out: &mut Vec<u8>, fields: &[String]) {
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        write_csv_field(out, field);
    }
    out.extend_from_slice(b"\r\n");
}

fn write_csv_field(out: &mut Vec<u8>, field: &str) {
    let needs_quotes = field
        .bytes()
        .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
    if !needs_quotes {
        out.extend_from_slice(field.as_bytes());
        return;
    }
    out.push(b'"');
    for byte in field.bytes() {
        if byte == b'"' {
            out.extend_from_slice(b"\"\"");
        } else {
            out.push(byte);
        }
    }
    out.push(b'"');
}

fn sanitize_json(name: &str, bytes: &[u8], db_keys: &[String]) -> ApiResult<Vec<u8>> {
    let text = artifact_text(name, bytes)?;
    let value: Value = serde_json::from_str(text).map_err(|_| {
        ApiError::internal_detail(format!("{name} is not valid JSON; refusing to serve it"))
    })?;
    let mut artifact_keys = Vec::new();
    collect_raw_keys(&value, &mut artifact_keys);
    let keys = merge_raw_keys(db_keys, artifact_keys)?;
    let mut masked = mask_value_with_keys(&value, &keys);
    if name == "report.json" {
        force_raw_keys_in_report_false(&mut masked)?;
    }
    let mut sanitized = serde_json::to_vec_pretty(&masked).map_err(|_| ApiError::internal())?;
    sanitized.push(b'\n');
    Ok(sanitized)
}

fn force_raw_keys_in_report_false(value: &mut Value) -> ApiResult<()> {
    let Some(root) = value.as_object_mut() else {
        return Err(ApiError::internal_detail(
            "report.json root is not an object; refusing to serve it",
        ));
    };
    let scope = root.entry("scope").or_insert_with(|| json!({}));
    let Some(scope) = scope.as_object_mut() else {
        return Err(ApiError::internal_detail(
            "report.json scope is not an object; refusing to serve it",
        ));
    };
    scope.insert("raw_keys_in_report".to_owned(), Value::Bool(false));
    Ok(())
}

fn sanitize_markdown(bytes: &[u8], db_keys: &[String]) -> ApiResult<Vec<u8>> {
    let text = artifact_text("report.md", bytes)?;
    let keys = merge_raw_keys(db_keys, Vec::new())?;
    Ok(mask_text_with_keys(text, &keys).into_bytes())
}

/// Recover `scanrun` rows left active by a previous panel process.
///
/// This deliberately happens after `AppState`/`CliLauncher` exists: the old
/// implementation only reconciled validation claims, leaving a `running`
/// row with no child watcher after a panel restart. A live PID is terminated
/// as a tree; a run that already wrote `pipeline_done` is still finalized by
/// the normal watcher on the next request, but this conservative pass cannot
/// leave the active-run quota permanently occupied.
pub async fn recover_active_runs(state: &AppState) {
    for status in ["queued", "running", "stopping"] {
        let filter = RunFilter {
            status: Some(status.to_owned()),
            page_size: 200,
            ..RunFilter::default()
        };
        let Ok(page) = state.run_store.list_runs(&filter).await else {
            continue;
        };
        for run in page.items {
            if let Some(pid) = run.pid.filter(|pid| *pid > 0) {
                if pid_matches_run(pid as u32, &run.id) {
                    terminate_pid_tree(pid as u32);
                } else {
                    tracing::warn!(
                        run_id = %run.id,
                        pid,
                        "not terminating a stale scanrun pid: command line does not match the run"
                    );
                }
            }
            let terminal = if status == "stopping" {
                "stopped"
            } else {
                "partial"
            };
            let error = if status == "queued" {
                "stale_queued_run_recovered_at_panel_startup"
            } else {
                "orphaned_scanrun_recovered_at_panel_startup"
            };
            let _ = state
                .run_store
                .finish_run(
                    &run.id,
                    &RunFinish {
                        status: terminal.to_owned(),
                        exit_code: None,
                        error: error.to_owned(),
                        finished_at: Utc::now(),
                    },
                )
                .await;
            tracing::warn!(run_id = %run.id, status, %error, "recovered active scanrun");
        }
    }
}

#[cfg(unix)]
fn terminate_pid_tree(pid: u32) {
    terminate_unix_tree(pid);
}

#[cfg(unix)]
fn pid_matches_run(pid: u32, run_id: &str) -> bool {
    let Ok(command) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    command
        .split(|byte| *byte == 0)
        .any(|arg| arg == run_id.as_bytes())
}

#[cfg(windows)]
fn pid_matches_run(pid: u32, run_id: &str) -> bool {
    let output = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            &format!("(Get-CimInstance Win32_Process -Filter \"ProcessId={pid}\").CommandLine"),
        ])
        .output();
    output.is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains(run_id))
}

#[cfg(windows)]
fn terminate_pid_tree(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

async fn load_run(state: &AppState, run_id: &str) -> ApiResult<RunRecord> {
    state
        .run_store
        .get_run(run_id)
        .await
        .map_err(|error| ApiError::from_store(&error, "runs.get"))?
        .ok_or_else(|| ApiError::not_found("run not found"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::parse_candidates_csv;

    fn context(request: ScanRequest) -> LaunchContext {
        LaunchContext {
            run_id: "run-1".to_owned(),
            request,
            run_dir: PathBuf::from("/runs/run-1"),
            out_dir: PathBuf::from("/runs/run-1/out"),
            state_db: PathBuf::from("/state/state-head.db"),
        }
    }

    #[test]
    fn defaults_use_the_production_keyword_window() {
        let request = ScanRequest::default();
        assert_eq!(request.scan_mode, "head");
        assert_eq!(request.discovery_mode, "keyword");
        assert!(request.keyword_only);
        assert_eq!(request.max_repos, 100);
        assert_eq!(request.since_days, 3650);
        assert_eq!(request.max_stars, 1_000_000);
        assert_eq!(request.max_forks, 1_000_000);
        assert_eq!(request.range_id_batch, 300);
        assert_eq!(request.range_id_workers, 8);
        assert_eq!(request.range_boundary_guard, 300);
        assert_eq!(request.range_direction, "desc");
        assert_eq!(request.head_mode, "shallow");
        assert_eq!(request.head_workers, 4);
        assert_eq!(request.history_workers, 2);
        assert_eq!(request.fetch_workers, 6);
        assert_eq!(request.head_refresh, "on-push");
        assert_eq!(request.history_refresh, "full");
        assert_eq!(request.legacy_coverage, "verify");
        assert!(request.skip_covered_head);
        assert!(request.rescan_updated);
        assert!(request.advanced_args.is_empty());
        assert!(request.repos.is_empty());
    }

    #[test]
    fn repository_fold_keeps_one_row_and_the_latest_terminal_values() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at,
        };
        let events = vec![
            event(
                1,
                1,
                "repo_scan_done",
                json!({
                    "repo": "a/b",
                    "raw": 7,
                    "fake": 2,
                    "survivors": 5,
                    "duration_s": 3.5,
                    "error": "",
                }),
            ),
            event(
                2,
                2,
                "repo_scan_start",
                json!({"repo": "a/b", "branch": "main"}),
            ),
            event(
                3,
                3,
                "repo_discovered",
                json!({"repo": "a/b", "source": "keyword", "stars": 4}),
            ),
            event(
                4,
                4,
                "repo_discovered",
                json!({"repo": "a/b", "source": "keyword", "stars": 4}),
            ),
            event(
                5,
                5,
                "repo_discovered",
                json!({"repo": "c/d", "source": "keyword"}),
            ),
            event(
                6,
                6,
                "repo_scan_done",
                json!({
                    "repo": "c/d",
                    "raw": 1,
                    "fake": 1,
                    "survivors": 0,
                    "duration_s": 0.5,
                    "error": "",
                    "raw_key": "RAW_KEY_SENTINEL_123",
                }),
            ),
        ];

        let rows = fold_repository_events(&events);
        assert_eq!(rows.len(), 2);
        let a = rows.iter().find(|row| row.repo == "a/b").expect("a/b");
        assert_eq!(a.status, "done");
        assert_eq!(a.raw, 7);
        assert_eq!(a.fake, 2);
        assert_eq!(a.survivors, 5);
        assert_eq!(a.duration_s, 3.5);
        assert_eq!(a.last_event_seq, 4);
        let c = rows.iter().find(|row| row.repo == "c/d").expect("c/d");
        assert_eq!(c.status, "done");
        assert_eq!(c.raw, 1);
        assert_eq!(c.last_event_seq, 6);
        let serialized = serde_json::to_string(&rows).expect("serialize rows");
        assert!(!serialized.contains("RAW_KEY_SENTINEL_123"));
    }

    #[test]
    fn repository_fold_does_not_downgrade_scanning_on_duplicate_discovery() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at,
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_discovered",
                json!({"repo": "e/f", "source": "keyword"}),
            ),
            event(
                2,
                2,
                "repo_scan_start",
                json!({"repo": "e/f", "branch": "main"}),
            ),
            event(
                3,
                3,
                "repo_discovered",
                json!({"repo": "e/f", "source": "keyword", "stars": 9}),
            ),
            event(
                4,
                4,
                "repo_cleanup_done",
                json!({"repo": "e/f", "residual": false}),
            ),
        ]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "scanning");
        assert_eq!(rows[0].stage, "cleanup");
        assert_eq!(rows[0].stars, 9);
        assert_eq!(rows[0].cleanup_state, "done");
    }

    #[test]
    fn repository_fold_orders_active_rows_before_terminal_rows() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at,
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_discovered",
                json!({"repo": "done/repo", "source": "keyword"}),
            ),
            event(
                2,
                2,
                "repo_scan_done",
                json!({"repo": "done/repo", "error": ""}),
            ),
            event(
                3,
                3,
                "repo_discovered",
                json!({"repo": "new/repo", "source": "keyword"}),
            ),
            event(
                4,
                4,
                "repo_discovered",
                json!({"repo": "active/repo", "source": "keyword"}),
            ),
            event(
                5,
                5,
                "repo_scan_start",
                json!({"repo": "active/repo", "branch": "main"}),
            ),
        ]);
        let repos: Vec<&str> = rows.iter().map(|row| row.repo.as_str()).collect();
        assert_eq!(repos, ["active/repo", "new/repo", "done/repo"]);
    }

    #[test]
    fn repository_fold_exposes_queued_skipped_and_retry_states() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at + chrono::Duration::seconds(seq),
        };
        let rows = fold_repository_events(&[
            event(1, 1, "repo_queued", json!({"repo": "queued/repo"})),
            event(
                2,
                2,
                "repo_skipped",
                json!({
                    "repo": "skipped/repo",
                    "skip_reason": "forked repository",
                    "source": "manual",
                    "query": "claude api key",
                }),
            ),
            event(
                3,
                3,
                "repo_scan_done",
                json!({"repo": "retry/repo", "error": "clone failed"}),
            ),
            event(
                4,
                4,
                "repo_retry",
                json!({
                    "repo": "retry/repo",
                    "attempt": 1,
                    "error": "clone failed",
                }),
            ),
        ]);
        let queued = rows
            .iter()
            .find(|row| row.repo == "queued/repo")
            .expect("queued");
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.stage, "queued");
        let skipped = rows
            .iter()
            .find(|row| row.repo == "skipped/repo")
            .expect("skipped");
        assert_eq!(skipped.status, "skipped");
        assert_eq!(skipped.skip_reason, "forked repository");
        assert_eq!(skipped.source, "manual");
        assert_eq!(skipped.discovery_query, "claude api key");
        let retried = rows
            .iter()
            .find(|row| row.repo == "retry/repo")
            .expect("retry");
        assert_eq!(retried.status, "scanning");
        assert_eq!(retried.retry_count, 1);
    }

    #[test]
    fn repository_discovered_is_queued_until_scan_start() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at + chrono::Duration::seconds(seq),
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_discovered",
                json!({"repo": "queued/repo", "source": "keyword"}),
            ),
            event(
                2,
                2,
                "repo_discovered",
                json!({"repo": "scanning/repo", "source": "keyword"}),
            ),
            event(
                3,
                3,
                "repo_scan_start",
                json!({"repo": "scanning/repo", "branch": "main"}),
            ),
        ]);
        let queued = rows
            .iter()
            .find(|row| row.repo == "queued/repo")
            .expect("queued");
        assert_eq!(queued.status, "queued");
        assert_eq!(queued.stage, "queued");
        let scanning = rows
            .iter()
            .find(|row| row.repo == "scanning/repo")
            .expect("scanning");
        assert_eq!(scanning.status, "scanning");
    }

    #[test]
    fn repository_skipped_does_not_downgrade_terminal_rows() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at + chrono::Duration::seconds(seq),
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_scan_done",
                json!({"repo": "done/repo", "error": ""}),
            ),
            event(
                2,
                2,
                "repo_skipped",
                json!({"repo": "done/repo", "skip_reason": "late skip"}),
            ),
            event(
                3,
                3,
                "repo_scan_done",
                json!({"repo": "failed/repo", "error": "clone failed"}),
            ),
            event(
                4,
                4,
                "repo_skipped",
                json!({"repo": "failed/repo", "skip_reason": "late skip"}),
            ),
        ]);
        let done = rows
            .iter()
            .find(|row| row.repo == "done/repo")
            .expect("done");
        assert_eq!(done.status, "done");
        let failed = rows
            .iter()
            .find(|row| row.repo == "failed/repo")
            .expect("failed");
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.error, "clone failed");
    }

    #[test]
    fn repository_skipped_does_not_downgrade_active_rows() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at + chrono::Duration::seconds(seq),
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_discovered",
                json!({"repo": "queued/repo", "source": "keyword"}),
            ),
            event(
                2,
                2,
                "repo_skipped",
                json!({"repo": "queued/repo", "skip_reason": "late skip"}),
            ),
            event(
                3,
                3,
                "repo_scan_start",
                json!({"repo": "scanning/repo", "branch": "main"}),
            ),
            event(
                4,
                4,
                "repo_skipped",
                json!({"repo": "scanning/repo", "skip_reason": "late skip"}),
            ),
            event(
                5,
                5,
                "repo_skipped",
                json!({
                    "repo": "skipped/repo",
                    "skip_reason": "forked repository",
                    "source": "manual",
                    "query": "claude api key",
                }),
            ),
        ]);
        let queued = rows
            .iter()
            .find(|row| row.repo == "queued/repo")
            .expect("queued");
        assert_eq!(queued.status, "queued");
        let scanning = rows
            .iter()
            .find(|row| row.repo == "scanning/repo")
            .expect("scanning");
        assert_eq!(scanning.status, "scanning");
        let skipped = rows
            .iter()
            .find(|row| row.repo == "skipped/repo")
            .expect("skipped");
        assert_eq!(skipped.status, "skipped");
        assert_eq!(skipped.source, "manual");
        assert_eq!(skipped.discovery_query, "claude api key");
    }

    #[test]
    fn repository_scan_done_uses_scan_status_and_keeps_partial_reasons() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at + chrono::Duration::seconds(seq),
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_scan_done",
                json!({
                    "repo": "skip-reason/repo",
                    "skip_reason": "coverage budget",
                    "error": "",
                }),
            ),
            event(
                2,
                2,
                "repo_scan_done",
                json!({
                    "repo": "partial/repo",
                    "scan_status": "partial",
                    "partial_reasons": ["total_bytes", "max_files"],
                    "skip_reason": "file budget",
                    "error": "",
                }),
            ),
            event(
                3,
                3,
                "repo_scan_done",
                json!({
                    "repo": "skipped/repo",
                    "scan_status": "skipped",
                    "skip_reason": "forked repository",
                    "error": "",
                }),
            ),
        ]);
        let skip_reason = rows
            .iter()
            .find(|row| row.repo == "skip-reason/repo")
            .expect("skip reason");
        assert_eq!(skip_reason.status, "done");
        assert_eq!(skip_reason.skip_reason, "coverage budget");
        let partial = rows
            .iter()
            .find(|row| row.repo == "partial/repo")
            .expect("partial");
        assert_eq!(partial.status, "done");
        assert_eq!(partial.scan_status, "partial");
        assert_eq!(
            partial.partial_reasons,
            ["total_bytes".to_owned(), "max_files".to_owned()]
        );
        let skipped = rows
            .iter()
            .find(|row| row.repo == "skipped/repo")
            .expect("skipped");
        assert_eq!(skipped.status, "skipped");
    }

    #[test]
    fn repository_fold_retry_success_and_cleanup_keep_errors_separate() {
        let at = Utc::now();
        let event = |id, seq, name: &str, payload: Value| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload,
            created_at: at + chrono::Duration::seconds(seq),
        };
        let rows = fold_repository_events(&[
            event(
                1,
                1,
                "repo_scan_done",
                json!({"repo": "cleanup/repo", "error": "scan failed"}),
            ),
            event(
                2,
                2,
                "repo_cleanup_failed",
                json!({
                    "repo": "cleanup/repo",
                    "error": "cache locked",
                }),
            ),
            event(
                3,
                3,
                "repo_cleanup_done",
                json!({
                    "repo": "cleanup/repo",
                    "residual": false,
                }),
            ),
            event(
                4,
                4,
                "repo_scan_done",
                json!({"repo": "retry/repo", "error": "clone failed"}),
            ),
            event(
                5,
                5,
                "repo_retry",
                json!({
                    "repo": "retry/repo",
                    "attempt": 1,
                    "error": "clone failed",
                }),
            ),
            event(
                6,
                6,
                "repo_scan_start",
                json!({"repo": "retry/repo", "branch": "main"}),
            ),
            event(
                7,
                7,
                "repo_scan_done",
                json!({
                    "repo": "retry/repo",
                    "raw": 4,
                    "fake": 1,
                    "survivors": 3,
                    "unique": 3,
                    "error": "",
                }),
            ),
            event(
                8,
                8,
                "repo_scan_done",
                json!({"repo": "failed/repo", "error": "scan failed"}),
            ),
            event(
                9,
                9,
                "repo_cleanup_failed",
                json!({
                    "repo": "failed/repo",
                    "error": "cache locked",
                }),
            ),
        ]);

        let cleanup = rows
            .iter()
            .find(|row| row.repo == "cleanup/repo")
            .expect("cleanup");
        assert_eq!(cleanup.cleanup_state, "done");
        assert_eq!(cleanup.cleanup_error, "");
        assert_eq!(cleanup.error, "scan failed");
        assert_eq!(
            cleanup.finished_at,
            iso_utc(at + chrono::Duration::seconds(3))
        );

        let retried = rows
            .iter()
            .find(|row| row.repo == "retry/repo")
            .expect("retry");
        assert_eq!(retried.status, "done");
        assert_eq!(retried.error, "");
        assert_eq!(retried.retry_count, 1);
        assert_eq!(retried.unique, 3);

        let failed = rows
            .iter()
            .find(|row| row.repo == "failed/repo")
            .expect("failed cleanup");
        assert_eq!(failed.error, "scan failed");
        assert_eq!(failed.cleanup_error, "cache locked");
        assert_eq!(failed.cleanup_state, "failed");
    }

    #[test]
    fn scan_request_ignores_unknown_fields_and_fills_defaults() {
        let request: ScanRequest =
            serde_json::from_value(json!({"scan_mode": "full-history", "future": 1})).unwrap();
        assert_eq!(request.scan_mode, "full-history");
        assert_eq!(request.max_repos, 100);
        let stored = serde_json::to_value(&request).unwrap();
        assert!(stored.get("future").is_none());
        assert_eq!(stored["range_id_batch"], 300);
    }

    #[test]
    fn scan_request_validation_rejects_out_of_range_values() {
        assert!(
            ScanRequest {
                scan_mode: "bogus".to_owned(),
                ..ScanRequest::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ScanRequest {
                range_id_batch: 0,
                ..ScanRequest::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ScanRequest {
                range_id_workers: 65,
                ..ScanRequest::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ScanRequest {
                range_boundary_guard: 100_001,
                ..ScanRequest::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ScanRequest {
                replacement_buffer: 2,
                ..ScanRequest::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            ScanRequest {
                max_repos: 21,
                target_success: 20,
                replacement_buffer: 2,
                ..ScanRequest::default()
            }
            .validate()
            .is_err()
        );
        assert!(ScanRequest::default().validate().is_ok());
        assert!(
            ScanRequest {
                max_repos: 22,
                target_success: 20,
                replacement_buffer: 2,
                ..ScanRequest::default()
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn command_carries_the_managed_flags() {
        let command = build_scan_command(&context(ScanRequest::default()), &PanelConfig::default())
            .expect("command builds");
        assert_eq!(command[0], "pipeline");
        for expected in [
            "--run-id",
            "run-1",
            "--out",
            "--state-db",
            "--scan-mode",
            "head",
            "--max-repos",
            "100",
            "--target-success",
            "--replacement-buffer",
            "--raw",
            "--output-format",
            "all",
        ] {
            assert!(
                command.iter().any(|argument| argument == expected),
                "command is missing {expected}: {command:?}"
            );
        }
        assert!(!command.iter().any(|argument| argument == "--json"));
    }

    #[test]
    fn a_newer_keyword_snapshot_repairs_a_missing_shared_file() {
        let directory = tempfile::tempdir().expect("temp dir");
        let shared = directory.path().join("keyword-head-engine.json");
        let invalid = directory.path().join("invalid.json");
        std::fs::write(&invalid, b"{not-json").expect("invalid snapshot");
        let snapshot = directory.path().join("run/out/keyword-engine.json");
        std::fs::create_dir_all(snapshot.parent().expect("snapshot parent")).expect("snapshot dir");
        std::fs::write(
            &snapshot,
            serde_json::to_vec(&json!({
                "queries": ["alpha"],
                "stats": {"alpha": {"runs": 1, "hits": 1}}
            }))
            .expect("snapshot json"),
        )
        .expect("snapshot");

        let promoted = promote_newer_keyword_snapshot(&shared, vec![invalid, snapshot.clone()])
            .expect("promote snapshot");
        assert_eq!(promoted, snapshot);
        let repaired = std::fs::read_to_string(&shared).expect("repaired shared state");
        assert!(repaired.contains("\"alpha\""));

        std::fs::write(&shared, b"{corrupt").expect("corrupt shared state");
        let promoted_again = promote_newer_keyword_snapshot(&shared, vec![snapshot])
            .expect("replace a corrupt shared snapshot");
        assert!(
            promoted_again.ends_with("keyword-engine.json"),
            "the valid run snapshot must repair a corrupt shared file"
        );
    }

    #[test]
    fn command_uses_scan_when_repos_are_given() {
        let request = ScanRequest {
            manual_only: true,
            repos: vec!["acme/demo".to_owned()],
            ..ScanRequest::default()
        };
        let command =
            build_scan_command(&context(request), &PanelConfig::default()).expect("command builds");
        assert_eq!(command[0], "scan");
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--repo", "acme/demo"])
        );
    }

    #[test]
    fn keyword_only_runs_still_carry_queries_and_the_keyword_config() {
        let request = ScanRequest {
            discovery_mode: "auto".to_owned(),
            keyword_only: true,
            queries: vec!["panel query".to_owned()],
            keyword_config: Some(crate::keywords::KeywordConfig::default()),
            ..ScanRequest::default()
        };
        let command =
            build_scan_command(&context(request), &PanelConfig::default()).expect("command builds");
        assert!(command.iter().any(|argument| argument == "--keyword-only"));
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--discovery-mode", "keyword"])
        );
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--query", "panel query"])
        );
        assert!(
            command
                .iter()
                .any(|argument| argument == "--keyword-config")
        );
        assert!(
            command.windows(2).any(|pair| pair[0] == "--keyword-stats"
                && pair[1].ends_with("keyword-head-engine.json")),
            "shared keyword state must be a panel-managed argument: {command:?}"
        );
    }

    #[test]
    fn command_rejects_managed_advanced_args() {
        let request = ScanRequest {
            advanced_args: vec!["--out".to_owned(), "/tmp".to_owned()],
            ..ScanRequest::default()
        };
        assert!(matches!(
            build_scan_command(&context(request), &PanelConfig::default()),
            Err(LaunchError::Invalid(_))
        ));

        let request = ScanRequest {
            target_success: 5,
            ..ScanRequest::default()
        };
        let command =
            build_scan_command(&context(request), &PanelConfig::default()).expect("command builds");
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--target-success", "5"])
        );

        let request = ScanRequest {
            advanced_args: vec!["not-an-option".to_owned()],
            ..ScanRequest::default()
        };
        assert!(build_scan_command(&context(request), &PanelConfig::default()).is_err());
    }

    #[test]
    fn command_forwards_run_and_scan_budgets() {
        let request = ScanRequest {
            max_run_s: 123,
            repo_timeout_s: 45,
            heartbeat_s: 7,
            progress_timeout_s: 99,
            ..ScanRequest::default()
        };
        let command =
            build_scan_command(&context(request), &PanelConfig::default()).expect("command builds");
        assert!(command.windows(2).any(|pair| pair == ["--max-run", "123"]));
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--repo-timeout", "45"])
        );
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--scan-heartbeat", "7"])
        );
        assert!(
            command
                .windows(2)
                .any(|pair| pair == ["--scan-progress-timeout", "99"])
        );
    }

    #[test]
    fn manual_only_requires_repositories() {
        let request = ScanRequest {
            manual_only: true,
            ..ScanRequest::default()
        };
        assert!(matches!(
            build_scan_command(&context(request), &PanelConfig::default()),
            Err(LaunchError::Invalid(_))
        ));
    }

    #[test]
    fn run_ids_are_32_hex_characters() {
        let id = crate::auth::random_hex(16);
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|character| character.is_ascii_hexdigit()));
    }

    #[test]
    fn run_view_lists_existing_artifacts_in_whitelist_order() {
        let directory = tempfile::tempdir().expect("tempdir");
        std::fs::write(directory.path().join("report.json"), b"{}").expect("write report");
        std::fs::write(directory.path().join("events.jsonl"), b"").expect("write events");
        std::fs::write(directory.path().join("ignored.txt"), b"").expect("write ignored");

        let record = RunRecord {
            id: "run-1".to_owned(),
            status: "completed".to_owned(),
            params: json!({}),
            summary: json!({}),
            progress: json!({}),
            run_dir: directory.path().display().to_string(),
            out_dir: directory.path().display().to_string(),
            state_db: String::new(),
            pid: None,
            exit_code: Some(0),
            error: String::new(),
            created_at: Utc::now(),
            started_at: None,
            finished_at: None,
            deleted_at: None,
        };
        assert_eq!(
            RunView::from_record(&record).files,
            vec!["report.json".to_owned(), "events.jsonl".to_owned()]
        );
    }

    #[test]
    fn event_payloads_keep_objects_and_wrap_scalars() {
        assert_eq!(
            event_payload(&json!({"event": "finding"})),
            json!({"event": "finding"})
        );
        assert_eq!(event_payload(&json!([1, 2])), json!({"payload": [1, 2]}));
    }

    #[test]
    fn sanitize_candidates_csv_keeps_quoted_newlines_and_22_columns() {
        let key = ["sk", "-live-", "0123456789abcdef0123"].concat();
        let header = CSV_FIELDS.join(",");
        let row = format!(
            "acme/demo,keyword,openai,openai_key,UNVERIFIED,label,{key},fp-csv,\
             app.py,1,\"KEY={key}, next\nline\",head,,0.95,assignment,False,,,,,,openai api key"
        );
        let csv = format!("\u{feff}{header}\r\n{row}\r\n");
        let sanitized = sanitize_candidates_csv(csv.as_bytes(), std::slice::from_ref(&key))
            .expect("sanitize CSV");

        assert!(sanitized.starts_with(&[0xEF, 0xBB, 0xBF]));
        let text = std::str::from_utf8(&sanitized).expect("UTF-8");
        assert!(!text.contains(&key));
        let rows = parse_candidates_csv(text);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].len(), 22, "the fixed column count survives");
        assert!(
            rows[0]["line_text"].contains("next\nline"),
            "a quoted newline must not split the CSV row"
        );
    }

    #[test]
    fn sanitize_candidates_csv_rejects_a_non_contract_header() {
        let error = sanitize_candidates_csv(b"repo,raw_key\r\n", &[])
            .expect_err("broken header must fail closed");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[test]
    fn sanitize_events_jsonl_rejects_an_invalid_line_instead_of_serving_it() {
        let error = sanitize_events_jsonl(b"{\"raw_key\":\"x\"}\nnot-json\n", &[])
            .expect_err("invalid JSONL must fail closed");
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn strict_candidate_row(line_text: &str) -> Vec<String> {
        [
            "acme/demo",
            "keyword",
            "openai",
            "openai_key",
            "UNVERIFIED",
            "label",
            "",
            "fp-csv",
            "app.py",
            "1",
            line_text,
            "head",
            "",
            "0.95",
            "assignment",
            "False",
            "",
            "",
            "",
            "",
            "",
            "openai api key",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn strict_csv(header: &str, row: &[String]) -> String {
        format!("\u{feff}{header}\r\n{}\r\n", row.join(","))
    }

    #[test]
    fn strict_csv_rejects_malformed_rows() {
        let header = CSV_FIELDS.join(",");
        let valid = strict_csv(&header, &strict_candidate_row("KEY=clean"));
        assert!(sanitize_candidates_csv(valid.as_bytes(), &[]).is_ok());

        let unclosed = strict_csv(&header, &strict_candidate_row("\"unclosed"));
        let truncated = valid.strip_suffix("\r\n").expect("row terminator");
        let mut short_row = strict_candidate_row("KEY=clean");
        short_row.pop();
        let short = strict_csv(&header, &short_row);
        let bare_lf = valid.replace("\r\n", "\n");
        let mut duplicate_fields: Vec<&str> = CSV_FIELDS.to_vec();
        duplicate_fields[CSV_FIELDS.len() - 1] = "repo";
        let duplicate = strict_csv(
            &duplicate_fields.join(","),
            &strict_candidate_row("KEY=clean"),
        );
        let missing = strict_csv(
            &CSV_FIELDS[..CSV_FIELDS.len() - 1].join(","),
            &strict_candidate_row("KEY=clean"),
        );

        for malformed in [
            unclosed,
            truncated.to_owned(),
            short,
            bare_lf,
            duplicate,
            missing,
        ] {
            let error = sanitize_candidates_csv(malformed.as_bytes(), &[])
                .expect_err("malformed CSV must fail closed");
            assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        }
    }

    #[test]
    fn sanitizers_handle_empty_and_non_utf8_inputs() {
        assert!(
            sanitize_events_jsonl(b"", &[])
                .expect("empty JSONL is safe")
                .is_empty()
        );
        assert!(sanitize_events_jsonl(&[0xff, 0xfe], &[]).is_err());
        assert!(sanitize_candidates_csv(b"", &[]).is_err());
        assert!(sanitize_candidates_csv(&[0xff, 0xfe], &[]).is_err());
        assert!(sanitize_json("report.json", b"", &[]).is_err());
        assert!(sanitize_json("validation.json", &[0xff, 0xfe], &[]).is_err());
        assert!(
            sanitize_markdown(b"", &[])
                .expect("empty Markdown is safe")
                .is_empty()
        );
        assert!(sanitize_markdown(&[0xff, 0xfe], &[]).is_err());
    }

    #[test]
    fn report_json_forces_raw_keys_in_report_false() {
        let output = sanitize_json(
            "report.json",
            br#"{"scope":{"raw_keys_in_report":true},"repos":[]}"#,
            &[],
        )
        .expect("sanitize report");
        let value: Value = serde_json::from_slice(&output).expect("JSON");
        assert_eq!(value["scope"]["raw_keys_in_report"], false);
    }

    #[test]
    fn masking_handles_longest_keys_and_unicode() {
        let short = "sk-live-short-ABCDEFGH";
        let long = format!("{short}-TAIL-0123456789");
        let unicode = "密钥-live-测试-0123456789";
        let keys = merge_raw_keys(
            &[short.to_owned(), long.clone(), unicode.to_owned()],
            Vec::new(),
        )
        .expect("key limits");
        let output = sanitize_markdown(format!("{short}\n{long}\n{unicode}\n").as_bytes(), &keys)
            .expect("sanitize Markdown");
        let text = std::str::from_utf8(&output).expect("UTF-8");
        assert!(!text.contains(short));
        assert!(!text.contains(&long));
        assert!(!text.contains("TAIL-0123456789"));
        assert!(!text.contains(unicode));
    }

    #[test]
    fn final_key_limits_apply_after_artifact_merge() {
        let db = vec!["db-key".to_owned()];
        let artifact = vec!["artifact-key-1".to_owned(), "artifact-key-2".to_owned()];

        let error = merge_raw_keys_with_limits(&db, artifact.clone(), 2, 1024)
            .expect_err("merged key count exceeds the limit");
        assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);

        let error = merge_raw_keys_with_limits(&db, artifact, 100, 8)
            .expect_err("merged key bytes exceed the limit");
        assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);

        assert!(merge_raw_keys_with_limits(&db, vec!["artifact".to_owned()], 2, 1024).is_ok());
    }
}
