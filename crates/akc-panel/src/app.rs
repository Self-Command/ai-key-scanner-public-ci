//! axum application: configuration, shared state, router and the panel guard
//! (Task 5.1).
//!
//! [`build_router`] is the test seam: it takes a complete [`AppState`] and
//! returns the same `Router` that [`serve`] runs.  [`serve`] binds the
//! container address `0.0.0.0:8000`; the host port mapping is restricted to
//! `127.0.0.1` by Compose (`DESIGN.md` 10).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{ConnectInfo, FromRequest, FromRequestParts, Query, Request, State};
use axum::http::header::{HOST, USER_AGENT};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header::SET_COOKIE};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Router, middleware};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;

use crate::auth::{LoginRateLimiter, SessionManager};
use crate::crypto::Sealer;
use crate::db::{Db, DbError};
use crate::memory::MemoryStore;
use crate::runs::{CliLauncher, NoopLauncher, RunLauncher};
use crate::sse::Realtime;
use crate::store::{
    AuditEntry, AuditStore, AuthStore, PanelStore, PostgresStore, RunStore, StoreError,
};
use crate::validations::UnavailableTransport;

/// API version reported by `/api/health` and `/api/meta/system`.
///
/// It is the historical constant `"0.1.0"` that 0.3.0 kept in its OpenAPI
/// document (`fixtures/api/endpoints.md` 0.0), not the package version.
pub const VERSION: &str = "0.1.0";

/// Panel bind address inside the container (`DESIGN.md` 10).
pub const DEFAULT_BIND: &str = "0.0.0.0:8000";

/// Session cookie name used by 0.3.0.
pub const DEFAULT_SESSION_COOKIE: &str = "panel_session";

/// CSRF double-submit cookie name used by 0.3.0.
pub const DEFAULT_CSRF_COOKIE: &str = "panel_csrf";

/// Session lifetime: seven days, matching 0.3.0's `SessionMiddleware`.
pub const DEFAULT_SESSION_TTL: Duration = Duration::from_secs(60 * 60 * 24 * 7);

/// Idle interval after which an SSE stream sends `: heartbeat`.
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(15);

/// Maximum concurrently active runs (`DESIGN.md` 5.6).
pub const DEFAULT_MAX_ACTIVE_RUNS: usize = 4;

/// Maximum concurrently active runs per `scan_mode`.
pub const DEFAULT_MAX_ACTIVE_RUNS_PER_MODE: usize = 1;

/// Failed login attempts allowed per window (`SPEC.md` 10).
pub const DEFAULT_LOGIN_RATE_LIMIT: usize = 5;

/// Login rate-limit window.
pub const DEFAULT_LOGIN_RATE_WINDOW: Duration = Duration::from_secs(60);

/// Hosts accepted by the `Host` header guard, matching 0.3.0's
/// `TrustedHostMiddleware` defaults.
pub const DEFAULT_ALLOWED_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "testserver"];

/// Postgres pool URL environment variable names, most specific first.
const DATABASE_URL_VARS: [&str; 3] = [
    "AKC_PANEL_DATABASE_URL",
    "PANEL_DATABASE_URL",
    "DATABASE_URL",
];

/// Session secret environment variable names, most specific first.
const SESSION_SECRET_VARS: [&str; 3] = [
    "AKC_PANEL_SESSION_SECRET",
    "AKC_PANEL_SECRET_KEY",
    "PANEL_SECRET_KEY",
];

/// Runtime configuration of the panel process.
///
/// Tests build it with [`PanelConfig::default`] plus a temporary `runs_dir`;
/// [`PanelConfig::from_env`] is the deployment path and enforces the secret
/// length check from `DESIGN.md` 10.
#[derive(Debug, Clone)]
pub struct PanelConfig {
    /// Directory holding one subdirectory per run.
    pub runs_dir: PathBuf,
    /// Directory holding the per-mode SQLite scan-state databases.
    pub state_dir: PathBuf,
    /// Working directory of the scanner child process.
    pub workspace: PathBuf,
    /// Scanner executable ("gitee-key-scan" from `PATH` by default).
    pub scanner_bin: PathBuf,
    /// PostgreSQL URL; only read by [`serve`], never by the router.
    pub database_url: String,
    /// Listen address; `0.0.0.0:8000` inside the container.
    pub bind_addr: SocketAddr,
    /// HMAC key of the session cookie.
    pub session_secret: String,
    /// Fernet secret of the panel (0.3.0 `PANEL_SECRET_KEY`); defaults to the
    /// session secret because 0.3.0 used one key for both (`SPEC.md` 9.3).
    pub secret_key: String,
    /// Directory holding generated reports (0.3.0 `reports_dir`).
    pub reports_dir: PathBuf,
    /// Kingfisher binary configured through the environment (settings override).
    pub kingfisher_bin: String,
    /// Timeout of one manual validation probe, in seconds (`1..=300`).
    pub manual_validation_timeout: f64,
    /// Add the `Secure` attribute to both cookies.
    pub cookie_secure: bool,
    /// Session cookie name.
    pub session_cookie: String,
    /// CSRF cookie name.
    pub csrf_cookie: String,
    /// Session lifetime.
    pub session_ttl: Duration,
    /// SSE heartbeat interval.
    pub heartbeat: Duration,
    /// Global concurrency cap; `0` disables it.
    pub max_active_runs: usize,
    /// Per-`scan_mode` concurrency cap; `0` disables it.
    pub max_active_runs_per_mode: usize,
    /// Whole-run wall-clock timeout; [`Duration::ZERO`] disables it.
    ///
    /// A run that exceeds it has its process tree killed and is stored as
    /// `failed` with `scanner timed out after <n>s` (Task 5.4).
    pub run_timeout: Duration,
    /// Maximum time without a scanner heartbeat before the run is considered
    /// stalled and its process tree is terminated.
    pub scan_progress_timeout: Duration,
    /// Failed login attempts allowed per window.
    pub login_rate_limit: usize,
    /// Login rate-limit window.
    pub login_rate_window: Duration,
    /// Optional deployment-selected administrator username.
    pub admin_username: Option<String>,
    /// Accepted `Host` header values; `["*"]` disables the guard.
    pub allowed_hosts: Vec<String>,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            runs_dir: PathBuf::from("panel-data/runs"),
            state_dir: PathBuf::from("panel-data/state"),
            workspace: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            scanner_bin: PathBuf::from("gitee-key-scan"),
            database_url: String::new(),
            bind_addr: DEFAULT_BIND
                .parse()
                .unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 8000))),
            session_secret: String::new(),
            secret_key: String::new(),
            reports_dir: PathBuf::from("panel-data/reports"),
            kingfisher_bin: String::new(),
            manual_validation_timeout: 30.0,
            cookie_secure: false,
            session_cookie: DEFAULT_SESSION_COOKIE.to_owned(),
            csrf_cookie: DEFAULT_CSRF_COOKIE.to_owned(),
            session_ttl: DEFAULT_SESSION_TTL,
            heartbeat: DEFAULT_HEARTBEAT,
            max_active_runs: DEFAULT_MAX_ACTIVE_RUNS,
            max_active_runs_per_mode: DEFAULT_MAX_ACTIVE_RUNS_PER_MODE,
            run_timeout: Duration::from_secs(akc_core::config::DEFAULT_MAX_RUN_SECS),
            scan_progress_timeout: Duration::from_secs(
                akc_core::config::DEFAULT_SCAN_PROGRESS_TIMEOUT_SECS,
            ),
            login_rate_limit: DEFAULT_LOGIN_RATE_LIMIT,
            login_rate_window: DEFAULT_LOGIN_RATE_WINDOW,
            admin_username: None,
            allowed_hosts: DEFAULT_ALLOWED_HOSTS
                .iter()
                .map(|host| (*host).to_owned())
                .collect(),
        }
    }
}

/// Configuration errors that stop the process before it binds.
#[derive(Debug, Error)]
pub enum ConfigError {
    /// `DESIGN.md` 10 requires a secret of at least 32 characters.
    #[error("panel session secret must be at least 32 characters")]
    ShortSecret,

    /// The configured bind address is not a socket address.
    #[error("invalid panel bind address: {0}")]
    InvalidBind(String),
}

impl PanelConfig {
    /// Build a configuration for the given directories and secret.
    ///
    /// Other fields keep their defaults; no validation is performed.
    #[must_use]
    pub fn new(
        runs_dir: impl Into<PathBuf>,
        state_dir: impl Into<PathBuf>,
        session_secret: impl Into<String>,
    ) -> Self {
        let session_secret: String = session_secret.into();
        Self {
            runs_dir: runs_dir.into(),
            state_dir: state_dir.into(),
            secret_key: session_secret.clone(),
            session_secret,
            ..Self::default()
        }
    }

    /// Read the deployment configuration from the environment.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError`] when the secret or the bind address is invalid.
    pub fn from_env() -> Result<Self, ConfigError> {
        let mut config = Self::default();

        if let Some(value) = env_first(&DATABASE_URL_VARS) {
            config.database_url = value;
        }
        if let Some(value) = env_first(&SESSION_SECRET_VARS) {
            config.session_secret = value;
        }
        if let Some(value) = env_first(&["AKC_PANEL_SECRET_KEY", "PANEL_SECRET_KEY"]) {
            config.secret_key = value;
        } else if !config.session_secret.is_empty() {
            config.secret_key.clone_from(&config.session_secret);
        }
        if let Some(value) = env_first(&["AKC_PANEL_REPORTS_DIR", "PANEL_REPORTS_DIR"]) {
            config.reports_dir = PathBuf::from(value);
        }
        if let Some(value) = env_first(&["AKC_PANEL_KINGFISHER_BIN", "PANEL_KINGFISHER_BIN"]) {
            config.kingfisher_bin = value;
        }
        if let Some(value) = env_first(&[
            "AKC_PANEL_MANUAL_VALIDATION_TIMEOUT",
            "PANEL_MANUAL_VALIDATION_TIMEOUT",
        ]) && let Ok(seconds) = value.parse::<f64>()
        {
            config.manual_validation_timeout = seconds.clamp(1.0, 300.0);
        }

        let runs_dir = env_first(&["AKC_PANEL_RUNS_DIR", "PANEL_RUNS_DIR"]);
        let state_dir = env_first(&["AKC_PANEL_STATE_DIR", "PANEL_STATE_DIR"]);
        if let Some(value) = &runs_dir {
            config.runs_dir = PathBuf::from(value);
        }
        if let Some(value) = state_dir {
            config.state_dir = PathBuf::from(value);
        } else if runs_dir.is_some() {
            config.state_dir = config
                .runs_dir
                .parent()
                .map_or_else(|| PathBuf::from("state"), |parent| parent.join("state"));
        }

        if let Some(value) = env_first(&["AKC_PANEL_WORKSPACE", "PANEL_WORKSPACE"]) {
            config.workspace = PathBuf::from(value);
        }
        if let Some(value) = env_first(&["AKC_PANEL_SCANNER_BIN", "PANEL_SCANNER_BIN"]) {
            config.scanner_bin = PathBuf::from(value);
        }
        if let Some(value) = env_first(&["AKC_PANEL_BIND", "PANEL_BIND"]) {
            config.bind_addr = value
                .parse()
                .map_err(|_| ConfigError::InvalidBind(value.clone()))?;
        }
        if let Some(value) = env_first(&["AKC_PANEL_COOKIE_SECURE", "PANEL_COOKIE_SECURE"]) {
            config.cookie_secure = matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            );
        }
        if let Some(value) = env_first(&["AKC_PANEL_ALLOWED_HOSTS", "PANEL_ALLOWED_HOSTS"]) {
            config.allowed_hosts = value
                .split(',')
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            for loopback in ["127.0.0.1", "localhost"] {
                if !config.allowed_hosts.iter().any(|host| host == loopback)
                    && !config.allowed_hosts.iter().any(|host| host == "*")
                {
                    config.allowed_hosts.push(loopback.to_owned());
                }
            }
        }
        if let Some(value) = env_first(&["AKC_PANEL_RUN_TIMEOUT_SECS", "PANEL_RUN_TIMEOUT_SECS"])
            && let Ok(seconds) = value.parse::<u64>()
        {
            config.run_timeout = Duration::from_secs(seconds);
        }
        if let Some(value) = env_first(&[
            "AKC_PANEL_SCAN_PROGRESS_TIMEOUT_SECS",
            "PANEL_SCAN_PROGRESS_TIMEOUT_SECS",
        ]) && let Ok(seconds) = value.parse::<u64>()
        {
            config.scan_progress_timeout = Duration::from_secs(seconds.max(1));
        }
        if let Some(value) = env_first(&["AKC_PANEL_ADMIN_USERNAME", "PANEL_ADMIN_USERNAME"]) {
            config.admin_username = Some(value);
        }

        config.validate()?;
        Ok(config)
    }

    /// Validate the deployment invariants.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::ShortSecret`] when the session secret is shorter
    /// than 32 characters.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.session_secret.chars().count() < 32 {
            return Err(ConfigError::ShortSecret);
        }
        Ok(())
    }

    /// Create `runs_dir`, `state_dir` and `reports_dir`.
    ///
    /// # Errors
    ///
    /// Propagates filesystem errors from `create_dir_all`.
    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.runs_dir)?;
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::create_dir_all(&self.reports_dir)?;
        Ok(())
    }

    /// Shared SQLite scan-state database for `scan_mode`
    /// (`config.py:state_db_for` in 0.3.0).
    #[must_use]
    pub fn state_db_for(&self, scan_mode: &str) -> PathBuf {
        let suffix = if scan_mode == "full-history" {
            "history"
        } else {
            "head"
        };
        self.state_dir.join(format!("state-{suffix}.db"))
    }

    /// Shared keyword-engine state for `scan_mode`.
    ///
    /// HEAD and full-history runs never share hit-rate evidence because their
    /// supply and scan semantics differ.
    #[must_use]
    pub fn keyword_state_for(&self, scan_mode: &str) -> PathBuf {
        let suffix = if scan_mode == "full-history" {
            "history"
        } else {
            "head"
        };
        self.state_dir.join(format!("keyword-{suffix}-engine.json"))
    }

    /// Append-only validation feedback consumed by the CLI scheduler.
    #[must_use]
    pub fn keyword_feedback_for(&self, scan_mode: &str) -> PathBuf {
        let suffix = if scan_mode == "full-history" {
            "history"
        } else {
            "head"
        };
        self.state_dir
            .join(format!("keyword-feedback-{suffix}.jsonl"))
    }
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

/// Errors raised while starting the server.
#[derive(Debug, Error)]
pub enum ServeError {
    /// Invalid configuration.
    #[error(transparent)]
    Config(#[from] ConfigError),

    /// PostgreSQL is unreachable.
    #[error(transparent)]
    Database(#[from] DbError),

    /// Startup bootstrap or reconciliation failed.
    #[error(transparent)]
    Store(#[from] StoreError),

    /// The listener or the filesystem failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// The three persistence traits the router needs.
///
/// Production calls [`StoreSet::postgres`]; tests call [`StoreSet::memory`].
#[derive(Clone)]
pub struct StoreSet {
    /// Login persistence.
    pub auth: Arc<dyn AuthStore>,
    /// Run and run-event persistence.
    pub runs: Arc<dyn RunStore>,
    /// Audit persistence.
    pub audit: Arc<dyn AuditStore>,
    /// Findings, repositories, keywords, validations, settings and dashboard.
    pub panel: Arc<dyn PanelStore>,
}

impl StoreSet {
    /// Wire the PostgreSQL implementation over an existing pool.
    #[must_use]
    pub fn postgres(db: &Db) -> Self {
        let store = Arc::new(PostgresStore::new(db.clone()));
        let auth: Arc<dyn AuthStore> = store.clone();
        let runs: Arc<dyn RunStore> = store.clone();
        let audit: Arc<dyn AuditStore> = store.clone();
        let panel: Arc<dyn PanelStore> = store;
        Self {
            auth,
            runs,
            audit,
            panel,
        }
    }

    /// Wire the in-memory implementation (tests, local development).
    #[must_use]
    pub fn memory(store: MemoryStore) -> Self {
        let store = Arc::new(store);
        let auth: Arc<dyn AuthStore> = store.clone();
        let runs: Arc<dyn RunStore> = store.clone();
        let audit: Arc<dyn AuditStore> = store.clone();
        let panel: Arc<dyn PanelStore> = store;
        Self {
            auth,
            runs,
            audit,
            panel,
        }
    }
}

/// Everything a handler needs.
///
/// `db` is `None` when the router runs on in-memory stores: `/api/health` then
/// reports `"degraded"` instead of probing PostgreSQL.
#[derive(Clone)]
pub struct AppState {
    /// Panel database handle (production only).
    pub db: Option<Db>,
    /// Runtime configuration.
    pub config: PanelConfig,
    /// Fan-out broker behind both SSE endpoints.
    pub realtime: Realtime,
    /// Signed session-cookie codec.
    pub sessions: SessionManager,
    /// Per-IP login throttle.
    pub limiter: Arc<LoginRateLimiter>,
    /// Login persistence.
    pub auth_store: Arc<dyn AuthStore>,
    /// Run persistence.
    pub run_store: Arc<dyn RunStore>,
    /// Audit persistence.
    pub audit_store: Arc<dyn AuditStore>,
    /// Findings/settings/dashboard persistence.
    pub panel_store: Arc<dyn PanelStore>,
    /// Fernet sealer of the panel secret.
    pub sealer: Sealer,
    /// HTTP transport of the manual validation probes.
    pub transport: Arc<dyn akc_verify::probes::Transport>,
    /// Scan-process launcher.
    pub launcher: Arc<dyn RunLauncher>,
}

impl AppState {
    /// Build state whose launcher refuses to start processes.
    ///
    /// This is the constructor for handlers that never launch a scan (auth and
    /// SSE tests).
    #[must_use]
    pub fn new(config: PanelConfig, stores: StoreSet) -> Self {
        Self::with_launcher(config, stores, Arc::new(NoopLauncher))
    }

    /// Build state with an explicit launcher (the test seam for `runs`).
    #[must_use]
    pub fn with_launcher(
        config: PanelConfig,
        stores: StoreSet,
        launcher: Arc<dyn RunLauncher>,
    ) -> Self {
        let sessions = SessionManager::new(
            &config.session_secret,
            config.session_cookie.clone(),
            config.csrf_cookie.clone(),
            config.cookie_secure,
            config.session_ttl,
        );
        let limiter = LoginRateLimiter::new(config.login_rate_limit, config.login_rate_window);
        let sealer = Sealer::new(&config.secret_key);
        Self {
            db: None,
            config,
            realtime: Realtime::new(),
            sessions,
            limiter: Arc::new(limiter),
            auth_store: stores.auth,
            run_store: stores.runs,
            audit_store: stores.audit,
            panel_store: stores.panel,
            sealer,
            transport: Arc::new(UnavailableTransport),
            launcher,
        }
    }

    /// Replace the manual-validation transport (test seam).
    #[must_use]
    pub fn with_transport(mut self, transport: Arc<dyn akc_verify::probes::Transport>) -> Self {
        self.transport = transport;
        self
    }

    /// Build production state over a connected database.
    #[must_use]
    pub fn postgres(config: PanelConfig, db: Db) -> Self {
        let stores = StoreSet::postgres(&db);
        let realtime = Realtime::new();
        let launcher: Arc<dyn RunLauncher> = Arc::new(CliLauncher::new(
            config.clone(),
            stores.runs.clone(),
            realtime.clone(),
            Some(db.clone()),
        ));
        let sessions = SessionManager::new(
            &config.session_secret,
            config.session_cookie.clone(),
            config.csrf_cookie.clone(),
            config.cookie_secure,
            config.session_ttl,
        );
        let limiter = LoginRateLimiter::new(config.login_rate_limit, config.login_rate_window);
        let sealer = Sealer::new(&config.secret_key);
        Self {
            db: Some(db),
            config,
            realtime,
            sessions,
            limiter: Arc::new(limiter),
            auth_store: stores.auth,
            run_store: stores.runs,
            audit_store: stores.audit,
            panel_store: stores.panel,
            sealer,
            transport: Arc::new(crate::validations::HttpTransport::build()),
            launcher,
        }
    }

    /// Append an audit row and announce it; failures are logged, not raised.
    pub async fn audit(&self, action: &str, target: &str, context: &ClientContext, payload: Value) {
        let entry = AuditEntry {
            action: action.to_owned(),
            target: target.to_owned(),
            ip: context.ip.clone(),
            user_agent: context.user_agent.clone(),
            payload,
            created_at: Utc::now(),
        };
        if let Err(error) = self.audit_store.record_audit(&entry).await {
            tracing::warn!(%error, action, "failed to write audit log");
        }
        self.realtime
            .publish("audit.updated", json!({"action": action, "target": target}));
    }

    /// Probe PostgreSQL with `SELECT 1`.
    async fn database_ok(&self) -> bool {
        match &self.db {
            Some(db) => sqlx::query_scalar::<_, i32>("SELECT 1")
                .fetch_one(db.pool())
                .await
                .is_ok(),
            None => false,
        }
    }
}

/// Build the complete panel router.
///
/// The returned router is state-free; every handler receives [`AppState`]
/// through the nested `/api` router.  The 44 method-level endpoints of
/// `fixtures/api/endpoints.md` are registered here, plus the additive
/// run-repository snapshot endpoint; `auth`, `runs`, `events` and `health`
/// keep their 0.3.0 contract (Task 5.1/5.3/5.8), the rest is Task 5.2/5.4-5.7.
pub fn build_router(state: AppState) -> Router {
    let api: Router<AppState> = Router::new()
        .route("/health", get(health))
        .route("/auth/csrf", get(crate::auth::csrf))
        .route("/auth/me", get(crate::auth::me))
        .route("/auth/login", post(crate::auth::login))
        .route("/auth/logout", post(crate::auth::logout))
        .route("/auth/password", post(crate::auth::change_password))
        .route("/events/stream", get(crate::sse::panel_stream))
        .route("/dashboard/summary", get(crate::dashboard::summary))
        .route("/dashboard/timeseries", get(crate::dashboard::timeseries))
        .route(
            "/runs",
            get(crate::runs::list_runs).post(crate::runs::create_run),
        )
        .route(
            "/runs/{run_id}",
            get(crate::runs::get_run).delete(crate::runs::delete_run),
        )
        .route("/runs/{run_id}/stop", post(crate::runs::stop_run))
        .route("/runs/{run_id}/retry", post(crate::runs::retry_run))
        .route("/runs/{run_id}/events", get(crate::runs::list_events))
        .route(
            "/runs/{run_id}/repositories",
            get(crate::runs::list_run_repositories),
        )
        .route(
            "/runs/{run_id}/events/stream",
            get(crate::sse::run_events_stream),
        )
        .route("/runs/{run_id}/download/{name}", get(crate::runs::download))
        .route(
            "/schedule",
            get(crate::schedule::get_schedule).put(crate::schedule::update_schedule),
        )
        .route("/schedule/run-now", post(crate::schedule::run_now))
        .route("/findings", get(crate::findings::list_findings))
        .route("/findings/export", get(crate::findings::export_findings))
        .route("/findings/bulk", post(crate::findings::bulk_findings))
        .route("/findings/{finding_id}", get(crate::findings::get_finding))
        .route(
            "/findings/{finding_id}/validate",
            post(crate::findings::validate_finding),
        )
        .route(
            "/findings/{finding_id}/reveal",
            post(crate::findings::reveal_finding),
        )
        .route(
            "/findings/{finding_id}/state",
            axum::routing::put(crate::findings::update_finding_state),
        )
        .route("/repositories", get(crate::repositories::list_repositories))
        .route("/coverage", get(crate::repositories::coverage))
        .route("/keywords", get(crate::keywords::list_keywords))
        .route("/keywords/catalog", get(crate::keywords::get_catalog))
        .route(
            "/keywords/config",
            get(crate::keywords::get_config).put(crate::keywords::update_config),
        )
        .route("/keywords/live", get(crate::keywords::get_live))
        .route("/meta/catalog", get(crate::meta::get_catalog))
        .route("/meta/providers", get(crate::meta::get_providers))
        .route("/meta/system", get(crate::meta::get_system))
        .route("/validations", get(crate::validations::list_validations))
        .route(
            "/revalidation",
            get(crate::revalidation::get_revalidation)
                .put(crate::revalidation::update_revalidation),
        )
        .route(
            "/settings",
            get(crate::settings::get_settings).put(crate::settings::update_settings),
        )
        .route("/audit", get(crate::audit::list_audit));

    Router::new()
        .nest("/api", api)
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state, guard))
}

/// `GET /api/health` (`fixtures/api/endpoints.md` 1.1).
///
/// Always `200`: the database probe only changes `status` to `"degraded"`.
async fn health(State(state): State<AppState>) -> Json<Value> {
    let database_ok = state.database_ok().await;
    Json(json!({
        "status": if database_ok { "ok" } else { "degraded" },
        "version": VERSION,
        "database_ok": database_ok,
        "disk_free_bytes": disk_free_bytes(&state.config.runs_dir),
        "checked_at": Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
    }))
}

/// Free bytes on the volume that holds `runs_dir`.
///
/// 0.3.0 reported `shutil.disk_usage(path).free`; `fs2::statvfs` is the same
/// platform call without an `unsafe` block.  When the path cannot be inspected
/// (missing volume, unsupported platform) the key is present with `0` rather
/// than failing `/api/health`.
fn disk_free_bytes(path: &Path) -> u64 {
    fs2::statvfs(path).map_or(0, |stats| stats.available_space())
}

/// Cross-cutting guard: `Host` allow-list and CSRF double submit.
///
/// The CSRF check covers every `POST/PUT/PATCH/DELETE /api/*` except
/// `/api/auth/csrf` and `/api/health`, exactly like 0.3.0's middleware.
async fn guard(State(state): State<AppState>, request: Request, next: Next) -> Response {
    if !host_allowed(&state.config.allowed_hosts, request.headers()) {
        return ApiError::bad_request("Invalid host header").into_response();
    }
    if requires_csrf(request.method(), request.uri().path()) && !csrf_ok(&state, request.headers())
    {
        return ApiError::forbidden("CSRF token missing or invalid").into_response();
    }
    next.run(request).await
}

/// Whether the request carries a matching CSRF cookie/header pair.
///
/// Used by the guard for every write method and, as the documented exception,
/// by `GET /api/findings/export?masked=false` (`fixtures/api/endpoints.md` 7.7).
#[must_use]
pub fn csrf_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let cookie = crate::auth::cookie_value(headers, &state.config.csrf_cookie);
    let header = headers
        .get("x-csrf-token")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    match (cookie, header) {
        (Some(cookie), Some(header)) => {
            crate::auth::constant_time_eq(cookie.as_bytes(), header.as_bytes())
        }
        _ => false,
    }
}

/// Whether a request must present `X-CSRF-Token`.
fn requires_csrf(method: &Method, path: &str) -> bool {
    if !matches!(
        *method,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) {
        return false;
    }
    path.starts_with("/api/") && path != "/api/auth/csrf" && path != "/api/health"
}

/// Whether the `Host` header is in `allowed_hosts`.
fn host_allowed(allowed_hosts: &[String], headers: &HeaderMap) -> bool {
    if allowed_hosts.iter().any(|host| host == "*") {
        return true;
    }
    let Some(host) = headers.get(HOST) else {
        // HTTP/1.0 clients and `oneshot` tests may omit the header; 0.3.0 only
        // rejected hosts it was given.
        return true;
    };
    let Ok(host) = host.to_str() else {
        return false;
    };
    let host = host.trim();
    let name = if host.starts_with('[') {
        host.split(']')
            .next()
            .unwrap_or(host)
            .trim_start_matches('[')
    } else {
        host.rsplit_once(':').map_or(host, |(name, _)| name)
    };
    allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(name))
}

/// Client address and user agent, resolved once per request.
#[derive(Debug, Clone, Default)]
pub struct ClientContext {
    /// `X-Forwarded-For` first segment, else the TCP peer address.
    pub ip: String,
    /// User agent truncated to 500 characters (0.3.0 `audit.py`).
    pub user_agent: String,
}

impl FromRequestParts<AppState> for ClientContext {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let forwarded = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default();
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(address)| address.ip().to_string())
            .unwrap_or_default();
        let ip = if forwarded.is_empty() {
            peer
        } else {
            forwarded
        };
        let user_agent = parts
            .headers
            .get(USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.chars().take(500).collect())
            .unwrap_or_default();
        Ok(Self { ip, user_agent })
    }
}

/// An error rendered as `{"detail": ...}` (`DESIGN.md` 7).
#[derive(Debug)]
pub struct ApiError {
    /// HTTP status code.
    pub status: StatusCode,
    /// `detail` value: a string, or FastAPI's array of validation errors.
    pub detail: Value,
}

impl ApiError {
    /// Build an error from a status and a plain string detail.
    #[must_use]
    pub fn new(status: StatusCode, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: Value::String(detail.into()),
        }
    }

    /// `400 {"detail": "<message>"}`.
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    /// `401 {"detail": "<message>"}`.
    #[must_use]
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, message)
    }

    /// `403 {"detail": "<message>"}`.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, message)
    }

    /// `404 {"detail": "<message>"}`.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    /// `409 {"detail": "<message>"}`.
    #[must_use]
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// `422 {"detail": [...]}`; the body-level variant of a validation error.
    #[must_use]
    pub fn validation(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!([validation_item("body", message)]),
        }
    }

    /// `422 {"detail": [...]}` pointing at one request field.
    #[must_use]
    pub fn validation_field(field: &str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNPROCESSABLE_ENTITY,
            detail: json!([validation_item(field, message)]),
        }
    }

    /// `429 {"detail": "<message>"}`.
    #[must_use]
    pub fn too_many(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, message)
    }

    /// `500 {"detail": "internal error"}`; the cause is logged, not exposed.
    #[must_use]
    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
    }

    /// `500 {"detail": "<message>"}` for failures the operator must see.
    #[must_use]
    pub fn internal_detail(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, message)
    }

    /// Log a store failure and convert it to a 500.
    #[must_use]
    pub fn from_store(error: &crate::store::StoreError, action: &str) -> Self {
        tracing::error!(%error, action, "panel store failure");
        Self::internal()
    }
}

fn validation_item(field: &str, message: impl Into<String>) -> Value {
    let loc = if field == "body" {
        json!(["body"])
    } else {
        json!(["body", field])
    };
    json!({
        "type": "value_error",
        "loc": loc,
        "msg": message.into(),
        "input": Value::Null,
    })
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"detail": self.detail}))).into_response()
    }
}

/// Result alias for handlers.
pub type ApiResult<T> = Result<T, ApiError>;

/// Treat an empty query-string value like the absent 0.3.0 default.
#[must_use]
pub fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

/// Resolve `page`/`page_size` with the 0.3.0 defaults, bounds and 422 text.
///
/// # Errors
///
/// Returns `422` when `page < 1` or `page_size` is outside `1..=max_size`.
pub fn page_params(
    page: Option<u32>,
    page_size: Option<u32>,
    default_size: u32,
    max_size: u32,
) -> ApiResult<(u32, u32)> {
    let page = page.unwrap_or(1);
    if page < 1 {
        return Err(ApiError::validation_field(
            "page",
            "Input should be greater than or equal to 1",
        ));
    }
    let page_size = page_size.unwrap_or(default_size);
    if page_size < 1 {
        return Err(ApiError::validation_field(
            "page_size",
            "Input should be greater than or equal to 1",
        ));
    }
    if page_size > max_size {
        return Err(ApiError::validation_field(
            "page_size",
            format!("Input should be less than or equal to {max_size}"),
        ));
    }
    Ok((page, page_size))
}

/// Reject a value outside an inclusive numeric range with the 0.3.0 text.
///
/// # Errors
///
/// Returns `422` naming `field` when `value` is outside `min..=max`.
pub fn check_bound<T>(field: &str, value: T, min: T, max: T) -> ApiResult<()>
where
    T: PartialOrd + std::fmt::Display + Copy,
{
    if value < min {
        return Err(ApiError::validation_field(
            field,
            format!("Input should be greater than or equal to {min}"),
        ));
    }
    if value > max {
        return Err(ApiError::validation_field(
            field,
            format!("Input should be less than or equal to {max}"),
        ));
    }
    Ok(())
}

/// Reject a value outside a 0.3.0 choice list.
///
/// # Errors
///
/// Returns `422` naming `field` when `value` is not in `choices`.
pub fn check_choice(field: &str, value: &str, choices: &[&str]) -> ApiResult<()> {
    if choices.contains(&value) {
        return Ok(());
    }
    Err(ApiError::validation_field(
        field,
        format!("Input should be one of: {}", choices.join(", ")),
    ))
}

/// JSON response with optional `Set-Cookie` headers.
#[must_use]
pub fn json_response(status: StatusCode, cookies: Vec<String>, body: Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    for cookie in cookies {
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(SET_COOKIE, value);
        }
    }
    response
}

/// Wrapper around axum's `Json` that rejects with `422 {"detail": [...]}`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiJson<T>(pub T);

impl<T, S> FromRequest<S> for ApiJson<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(request, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(validation_from_json(&rejection)),
        }
    }
}

fn validation_from_json(rejection: &JsonRejection) -> ApiError {
    ApiError::validation(rejection.body_text())
}

/// Wrapper around axum's `Query` that rejects with `422 {"detail": [...]}`.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApiQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for ApiQuery<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        match Query::<T>::try_from_uri(&parts.uri) {
            Ok(Query(value)) => Ok(Self(value)),
            Err(rejection) => Err(validation_from_query(&rejection)),
        }
    }
}

fn validation_from_query(rejection: &QueryRejection) -> ApiError {
    ApiError::validation(rejection.body_text())
}

/// Format an instant the way 0.3.0's `datetime.isoformat()` does with pydantic:
/// UTC, `Z` suffix, and a fraction only when microseconds are non-zero.
#[must_use]
pub fn iso_utc(instant: DateTime<Utc>) -> String {
    let format = if instant.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    instant.to_rfc3339_opts(format, true)
}

/// Serialize a value that is known to be serializable.
#[must_use]
pub fn to_json<T: Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

/// Bind and serve the panel API with configuration from the environment.
///
/// # Errors
///
/// Returns [`ServeError`] when configuration, PostgreSQL, or the listener fail.
pub async fn serve() -> Result<(), ServeError> {
    let config = PanelConfig::from_env()?;
    serve_with(config).await
}

/// Bind and serve the panel API with an explicit configuration.
///
/// The listener is created here, so the container address from
/// [`PanelConfig::bind_addr`] (`0.0.0.0:8000`) is the only exposed surface.
///
/// # Errors
///
/// Returns [`ServeError`] when configuration, PostgreSQL, or the listener fail.
pub async fn serve_with(config: PanelConfig) -> Result<(), ServeError> {
    config.validate()?;
    config.ensure_dirs()?;

    let db = Db::connect(&config.database_url).await?;
    if !schema_is_current(&db).await {
        tracing::warn!(
            "panel database schema is not current; run the panel migrate command before serving"
        );
    }
    let pool = db.pool().clone();
    crate::pipeline::bootstrap::bootstrap(&pool, &config).await?;
    crate::pipeline::bootstrap::reconcile(&pool).await?;

    let state = AppState::postgres(config.clone(), db);
    crate::runs::recover_active_runs(&state).await;
    let validation_state = state.clone();
    tokio::spawn(async move {
        crate::pipeline::validation_worker::run(validation_state).await;
    });
    let feedback_state = state.clone();
    tokio::spawn(async move {
        crate::keyword_feedback::run(feedback_state).await;
    });
    let schedule_state = state.clone();
    tokio::spawn(async move {
        crate::schedule::run_scheduler(schedule_state).await;
    });
    let listener = tokio::net::TcpListener::bind(config.bind_addr).await?;
    tracing::info!(addr = %config.bind_addr, version = VERSION, "panel api listening");
    axum::serve(
        listener,
        build_router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// Whether every embedded migration has been applied to `db`.
async fn schema_is_current(db: &Db) -> bool {
    let expected = crate::db::MIGRATIONS.iter().count();
    let applied =
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM _sqlx_migrations WHERE success = true")
            .fetch_one(db.pool())
            .await;
    match applied {
        Ok(applied) => usize::try_from(applied).is_ok_and(|applied| applied == expected),
        Err(error) => {
            tracing::debug!(%error, "could not read _sqlx_migrations");
            false
        }
    }
}
