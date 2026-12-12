//! Persistence interfaces for the panel API (Task 5.1 / 5.3).
//!
//! The HTTP layer never talks to PostgreSQL directly: it depends on the three
//! object-safe traits in this module.  Production wires [`PostgresStore`] over
//! the panel pool ([`crate::db::Db`]); tests and local development wire
//! [`crate::memory::MemoryStore`], which keeps the whole API exercisable without
//! a database (`SPEC.md` 14).

use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::QueryBuilder;
use sqlx::postgres::{PgPool, Postgres};
use thiserror::Error;

use crate::crypto::Sealer;
use crate::db::Db;
use crate::ingest::IngestReport;

/// Run statuses that hold a concurrency slot (`DESIGN.md` 5.6).
pub const ACTIVE_STATUSES: [&str; 3] = ["queued", "running", "stopping"];

/// Run statuses after which no more events can arrive (`DESIGN.md` 5.6).
pub const TERMINAL_STATUSES: [&str; 4] = ["completed", "partial", "failed", "stopped"];

/// Whether `status` is one of [`ACTIVE_STATUSES`].
#[must_use]
pub fn is_active_status(status: &str) -> bool {
    ACTIVE_STATUSES.contains(&status)
}

/// Whether `status` is one of [`TERMINAL_STATUSES`].
#[must_use]
pub fn is_terminal_status(status: &str) -> bool {
    TERMINAL_STATUSES.contains(&status)
}

/// Errors returned by a [`AuthStore`], [`RunStore`], [`AuditStore`] or
/// [`PanelStore`].
#[derive(Debug, Error)]
pub enum StoreError {
    /// The database rejected the statement or is unreachable.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    /// The evidence write path rejected the row.
    #[error("evidence error: {0}")]
    Evidence(#[from] crate::evidence::EvidenceError),

    /// The request cannot be answered by this store (programming error).
    #[error("{0}")]
    Invalid(String),
}

/// Result alias for store operations.
pub type StoreResult<T> = Result<T, StoreError>;

/// One panel login row (`"user"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRecord {
    /// Surrogate key.
    pub id: i64,
    /// Login name.
    pub username: String,
    /// Argon2 PHC hash; never serialized to clients.
    pub password_hash: String,
    /// Set by the last successful login.
    pub last_login_at: Option<DateTime<Utc>>,
}

/// One security-relevant audit row (`auditlog`).
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEntry {
    /// Action name, e.g. `login` or `run.start` (`DESIGN.md` 7).
    pub action: String,
    /// Object of the action (username, run id, ...).
    pub target: String,
    /// Client IP (already resolved from `X-Forwarded-For`).
    pub ip: String,
    /// Client user agent, truncated to 500 characters like 0.3.0.
    pub user_agent: String,
    /// Structured payload.
    pub payload: Value,
    /// Creation instant supplied by the caller.
    pub created_at: DateTime<Utc>,
}

/// A `scanrun` row about to be inserted.
#[derive(Debug, Clone, PartialEq)]
pub struct NewRun {
    /// Run identifier (uuid4 hex).
    pub id: String,
    /// Initial status, always `queued`.
    pub status: String,
    /// Normalized `ScanRequest` JSON.
    pub params: Value,
    /// Absolute per-run directory.
    pub run_dir: String,
    /// Absolute artifact directory (`run_dir/out`).
    pub out_dir: String,
    /// SQLite scan-state database shared by all runs of one mode.
    pub state_db: String,
    /// Creation instant supplied by the caller.
    pub created_at: DateTime<Utc>,
}

/// A `scanrun` row as the API serializes it.
#[derive(Debug, Clone, PartialEq)]
pub struct RunRecord {
    /// Run identifier.
    pub id: String,
    /// One of the statuses in `ck_scanrun_status` plus `deleted`.
    pub status: String,
    /// Normalized `ScanRequest` JSON.
    pub params: Value,
    /// Scanner `report.json` summary; empty object when absent.
    pub summary: Value,
    /// Derived progress; empty object when absent.
    pub progress: Value,
    /// Absolute per-run directory.
    pub run_dir: String,
    /// Absolute artifact directory.
    pub out_dir: String,
    /// SQLite scan-state database path.
    pub state_db: String,
    /// Scanner process id while it runs.
    pub pid: Option<i32>,
    /// Process exit code once it finished.
    pub exit_code: Option<i32>,
    /// Startup/runtime error text.
    pub error: String,
    /// Creation instant.
    pub created_at: DateTime<Utc>,
    /// Start instant.
    pub started_at: Option<DateTime<Utc>>,
    /// Finish instant.
    pub finished_at: Option<DateTime<Utc>>,
    /// Soft-delete instant.
    pub deleted_at: Option<DateTime<Utc>>,
}

/// One `runevent` row.
#[derive(Debug, Clone, PartialEq)]
pub struct RunEventRecord {
    /// Database id; the SSE `id:` field and the `after_id` cursor.
    pub id: i64,
    /// Scanner sequence number inside the run.
    pub seq: i64,
    /// Scan event name (`pipeline_start`, `finding`, ...).
    pub event: String,
    /// `payload_json` as a JSON value.
    pub payload: Value,
    /// Creation instant.
    pub created_at: DateTime<Utc>,
}

/// Event names folded into the run-repository snapshot.
pub const RUN_REPOSITORY_EVENTS: [&str; 8] = [
    "repo_discovered",
    "repo_queued",
    "repo_scan_start",
    "repo_scan_done",
    "repo_skipped",
    "repo_retry",
    "repo_cleanup_done",
    "repo_cleanup_failed",
];

/// Filters accepted by `GET /api/runs` (`fixtures/api/endpoints.md` 5.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFilter {
    /// One-based page number.
    pub page: u32,
    /// Page size (`1..=200`).
    pub page_size: u32,
    /// Exact status match; `None` excludes `deleted`.
    pub status: Option<String>,
    /// Substring match on `params_json.scan_mode`.
    pub scan_mode: Option<String>,
    /// Substring match on `params_json.discovery_mode`.
    pub discovery_mode: Option<String>,
    /// Substring match on the run id.
    pub q: Option<String>,
}

impl Default for RunFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 20,
            status: None,
            scan_mode: None,
            discovery_mode: None,
            q: None,
        }
    }
}

/// One page of runs plus the filtered total.
#[derive(Debug, Clone, PartialEq)]
pub struct RunPage {
    /// Runs ordered by `created_at desc`.
    pub items: Vec<RunRecord>,
    /// Number of runs matching the filters.
    pub total: i64,
}

/// Terminal state written by the launcher watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFinish {
    /// One of [`TERMINAL_STATUSES`].
    pub status: String,
    /// Process exit code, when one exists.
    pub exit_code: Option<i32>,
    /// Error text; empty keeps the previously stored text.
    pub error: String,
    /// Finish instant.
    pub finished_at: DateTime<Utc>,
}

/// Panel login persistence (`"user"`).
#[async_trait]
pub trait AuthStore: Send + Sync {
    /// Look a user up by surrogate key.
    async fn user_by_id(&self, id: i64) -> StoreResult<Option<UserRecord>>;

    /// Look a user up by login name.
    async fn user_by_username(&self, username: &str) -> StoreResult<Option<UserRecord>>;

    /// Store a successful login instant and return the stored value.
    async fn touch_login(&self, id: i64, at: DateTime<Utc>) -> StoreResult<Option<DateTime<Utc>>>;

    /// Replace the Argon2 PHC hash of `id`.
    async fn set_password_hash(&self, id: i64, password_hash: &str) -> StoreResult<()>;
}

/// Security audit persistence (`auditlog`).
#[async_trait]
pub trait AuditStore: Send + Sync {
    /// Append one audit row.
    async fn record_audit(&self, entry: &AuditEntry) -> StoreResult<()>;
}

/// Scan-run and run-event persistence (`scanrun`, `runevent`).
#[async_trait]
pub trait RunStore: Send + Sync {
    /// Insert a `queued` run.
    async fn insert_run(&self, run: &NewRun) -> StoreResult<()>;

    /// Load one run, including soft-deleted ones.
    async fn get_run(&self, run_id: &str) -> StoreResult<Option<RunRecord>>;

    /// List runs with the 0.3.0 filters and pagination.
    async fn list_runs(&self, filter: &RunFilter) -> StoreResult<RunPage>;

    /// Number of runs holding a concurrency slot.
    async fn count_active_runs(&self) -> StoreResult<i64>;

    /// Number of active runs whose `scan_mode` equals `scan_mode`.
    async fn count_active_runs_in_mode(&self, scan_mode: &str) -> StoreResult<i64>;

    /// Mark a run `running` and record the child process id.
    async fn mark_started(
        &self,
        run_id: &str,
        pid: Option<i32>,
        started_at: DateTime<Utc>,
    ) -> StoreResult<()>;

    /// Mark a run `failed` before it ever started.
    async fn mark_failed(
        &self,
        run_id: &str,
        error: &str,
        finished_at: DateTime<Utc>,
    ) -> StoreResult<()>;

    /// Mark an active run `stopping`.
    async fn mark_stopping(&self, run_id: &str) -> StoreResult<()>;

    /// Store the terminal state of a launched run.
    async fn finish_run(&self, run_id: &str, finish: &RunFinish) -> StoreResult<()>;

    /// Append the `events.jsonl` tail, applying its findings, repositories,
    /// progress and the new `event_offset` in one transaction (Task 5.4).
    ///
    /// SSE publication happens after this returns.
    async fn ingest_events(
        &self,
        run_id: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> StoreResult<IngestReport>;

    /// Upsert every `candidates.csv` row as a `finding` of `run_id`.
    async fn ingest_candidates(
        &self,
        run_id: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> StoreResult<usize>;

    /// Refresh `summary_json` from `out/report.json`; `None` when absent.
    async fn store_report_summary(
        &self,
        run_id: &str,
        out_dir: &Path,
    ) -> StoreResult<Option<Value>>;

    /// Upsert the run's per-query statistics from `keyword-engine.json`.
    async fn ingest_keyword_stats(&self, run_id: &str, path: &Path) -> StoreResult<usize>;

    /// Soft-delete a run: `status="deleted"`, `deleted_at`, `pid=NULL`.
    async fn soft_delete(&self, run_id: &str, deleted_at: DateTime<Utc>) -> StoreResult<()>;

    /// Events of one run with `id > after_id`, ordered by `id`, capped at
    /// `limit`.
    async fn list_events(
        &self,
        run_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEventRecord>>;

    /// Repository lifecycle events only, with `id > after_id`, ordered by
    /// `id`, capped at `limit`.
    async fn list_repository_events(
        &self,
        run_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEventRecord>>;

    /// The status column of one run, for SSE stream termination.
    async fn run_status(&self, run_id: &str) -> StoreResult<Option<String>>;
}

/// PostgreSQL implementation of every panel store trait.
#[derive(Debug, Clone)]
pub struct PostgresStore {
    pool: PgPool,
}

impl PostgresStore {
    /// Wrap an already connected panel database.
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self {
            pool: db.pool().clone(),
        }
    }

    /// Wrap an existing pool (used by tests that manage migrations themselves).
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct UserRow {
    id: i64,
    username: String,
    password_hash: String,
    last_login_at: Option<DateTime<Utc>>,
}

impl From<UserRow> for UserRecord {
    fn from(row: UserRow) -> Self {
        Self {
            id: row.id,
            username: row.username,
            password_hash: row.password_hash,
            last_login_at: row.last_login_at,
        }
    }
}

#[async_trait]
impl AuthStore for PostgresStore {
    async fn user_by_id(&self, id: i64) -> StoreResult<Option<UserRecord>> {
        let row = sqlx::query_as::<_, UserRow>(
            r#"SELECT id, username, password_hash, last_login_at FROM "user" WHERE id = $1"#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(UserRecord::from))
    }

    async fn user_by_username(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        let row = sqlx::query_as::<_, UserRow>(
            r#"SELECT id, username, password_hash, last_login_at FROM "user" WHERE username = $1"#,
        )
        .bind(username)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(UserRecord::from))
    }

    async fn touch_login(&self, id: i64, at: DateTime<Utc>) -> StoreResult<Option<DateTime<Utc>>> {
        let row = sqlx::query_as::<_, (DateTime<Utc>,)>(
            r#"UPDATE "user" SET last_login_at = $2 WHERE id = $1 RETURNING last_login_at"#,
        )
        .bind(id)
        .bind(at)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|(at,)| at))
    }

    async fn set_password_hash(&self, id: i64, password_hash: &str) -> StoreResult<()> {
        sqlx::query(r#"UPDATE "user" SET password_hash = $2 WHERE id = $1"#)
            .bind(id)
            .bind(password_hash)
            .execute(&self.pool)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl AuditStore for PostgresStore {
    async fn record_audit(&self, entry: &AuditEntry) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO auditlog (action, target, ip, user_agent, payload_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(&entry.action)
        .bind(&entry.target)
        .bind(&entry.ip)
        .bind(&entry.user_agent)
        .bind(entry.payload.clone())
        .bind(entry.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

const RUN_COLUMNS: &str = "id, status, params_json, summary_json, progress_json, \
     run_dir, out_dir, state_db, pid, exit_code, error, created_at, started_at, \
     finished_at, deleted_at";

#[derive(Debug, sqlx::FromRow)]
struct RunRow {
    id: String,
    status: String,
    params_json: Value,
    summary_json: Value,
    progress_json: Value,
    run_dir: String,
    out_dir: String,
    state_db: String,
    pid: Option<i32>,
    exit_code: Option<i32>,
    error: String,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    deleted_at: Option<DateTime<Utc>>,
}

impl From<RunRow> for RunRecord {
    fn from(row: RunRow) -> Self {
        Self {
            id: row.id,
            status: row.status,
            params: row.params_json,
            summary: row.summary_json,
            progress: row.progress_json,
            run_dir: row.run_dir,
            out_dir: row.out_dir,
            state_db: row.state_db,
            pid: row.pid,
            exit_code: row.exit_code,
            error: row.error,
            created_at: row.created_at,
            started_at: row.started_at,
            finished_at: row.finished_at,
            deleted_at: row.deleted_at,
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct RunEventRow {
    id: i64,
    seq: i64,
    event: String,
    payload_json: Value,
    created_at: DateTime<Utc>,
}

impl From<RunEventRow> for RunEventRecord {
    fn from(row: RunEventRow) -> Self {
        Self {
            id: row.id,
            seq: row.seq,
            event: row.event,
            payload: row.payload_json,
            created_at: row.created_at,
        }
    }
}

fn push_run_filters(qb: &mut QueryBuilder<'_, Postgres>, filter: &RunFilter) {
    qb.push(" WHERE true");
    match &filter.status {
        Some(status) => {
            qb.push(" AND status = ").push_bind(status.clone());
        }
        None => {
            qb.push(" AND status <> 'deleted'");
        }
    }
    if let Some(scan_mode) = &filter.scan_mode {
        qb.push(" AND params_json ->> 'scan_mode' = ")
            .push_bind(scan_mode.clone());
    }
    if let Some(discovery_mode) = &filter.discovery_mode {
        qb.push(" AND params_json ->> 'discovery_mode' = ")
            .push_bind(discovery_mode.clone());
    }
    if let Some(q) = &filter.q {
        qb.push(" AND id LIKE ").push_bind(format!("%{q}%"));
    }
}

#[async_trait]
impl RunStore for PostgresStore {
    async fn insert_run(&self, run: &NewRun) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO scanrun
                 (id, status, params_json, run_dir, out_dir, state_db, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(&run.id)
        .bind(&run.status)
        .bind(run.params.clone())
        .bind(&run.run_dir)
        .bind(&run.out_dir)
        .bind(&run.state_db)
        .bind(run.created_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn get_run(&self, run_id: &str) -> StoreResult<Option<RunRecord>> {
        let sql = format!("SELECT {RUN_COLUMNS} FROM scanrun WHERE id = $1");
        let row = sqlx::query_as::<_, RunRow>(&sql)
            .bind(run_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(RunRecord::from))
    }

    async fn list_runs(&self, filter: &RunFilter) -> StoreResult<RunPage> {
        let mut count = QueryBuilder::<Postgres>::new("SELECT count(*) FROM scanrun");
        push_run_filters(&mut count, filter);
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;

        let mut page = QueryBuilder::<Postgres>::new(format!("SELECT {RUN_COLUMNS} FROM scanrun"));
        push_run_filters(&mut page, filter);
        page.push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(filter.page_size))
            .push(" OFFSET ")
            .push_bind(i64::from(filter.page.saturating_sub(1)) * i64::from(filter.page_size));
        let rows = page
            .build_query_as::<RunRow>()
            .fetch_all(&self.pool)
            .await?;
        Ok(RunPage {
            items: rows.into_iter().map(RunRecord::from).collect(),
            total,
        })
    }

    async fn count_active_runs(&self) -> StoreResult<i64> {
        let active: Vec<&str> = ACTIVE_STATUSES.to_vec();
        let count =
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM scanrun WHERE status = ANY($1)")
                .bind(active)
                .fetch_one(&self.pool)
                .await?;
        Ok(count)
    }

    async fn count_active_runs_in_mode(&self, scan_mode: &str) -> StoreResult<i64> {
        let active: Vec<&str> = ACTIVE_STATUSES.to_vec();
        let count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM scanrun
             WHERE status = ANY($1) AND params_json ->> 'scan_mode' = $2",
        )
        .bind(active)
        .bind(scan_mode)
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    async fn mark_started(
        &self,
        run_id: &str,
        pid: Option<i32>,
        started_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE scanrun
             SET status = 'running', pid = $2, started_at = $3, error = '', exit_code = NULL
             WHERE id = $1",
        )
        .bind(run_id)
        .bind(pid)
        .bind(started_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_failed(
        &self,
        run_id: &str,
        error: &str,
        finished_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        sqlx::query(
            "UPDATE scanrun SET status = 'failed', error = $2, finished_at = $3 WHERE id = $1",
        )
        .bind(run_id)
        .bind(error)
        .bind(finished_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn mark_stopping(&self, run_id: &str) -> StoreResult<()> {
        let active: Vec<&str> = ACTIVE_STATUSES.to_vec();
        sqlx::query("UPDATE scanrun SET status = 'stopping' WHERE id = $1 AND status = ANY($2)")
            .bind(run_id)
            .bind(active)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    async fn finish_run(&self, run_id: &str, finish: &RunFinish) -> StoreResult<()> {
        sqlx::query(
            "UPDATE scanrun
             SET status = $2,
                 exit_code = COALESCE($3, exit_code),
                 error = CASE WHEN $4 = '' THEN error ELSE $4 END,
                 finished_at = $5
             WHERE id = $1",
        )
        .bind(run_id)
        .bind(&finish.status)
        .bind(finish.exit_code)
        .bind(&finish.error)
        .bind(finish.finished_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn ingest_events(
        &self,
        run_id: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> StoreResult<IngestReport> {
        crate::ingest::ingest_events(&self.pool, run_id, path, sealer).await
    }

    async fn ingest_candidates(
        &self,
        run_id: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> StoreResult<usize> {
        crate::ingest::ingest_candidates(&self.pool, run_id, path, sealer).await
    }

    async fn store_report_summary(
        &self,
        run_id: &str,
        out_dir: &Path,
    ) -> StoreResult<Option<Value>> {
        crate::ingest::store_report_summary(&self.pool, run_id, out_dir).await
    }

    async fn ingest_keyword_stats(&self, run_id: &str, path: &Path) -> StoreResult<usize> {
        crate::ingest::ingest_keyword_stats(&self.pool, run_id, path).await
    }

    async fn soft_delete(&self, run_id: &str, deleted_at: DateTime<Utc>) -> StoreResult<()> {
        sqlx::query(
            "UPDATE scanrun SET status = 'deleted', deleted_at = $2, pid = NULL WHERE id = $1",
        )
        .bind(run_id)
        .bind(deleted_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_events(
        &self,
        run_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEventRecord>> {
        let rows = sqlx::query_as::<_, RunEventRow>(
            "SELECT id, seq, event, payload_json, created_at
             FROM runevent
             WHERE run_id = $1 AND id > $2
             ORDER BY id
             LIMIT $3",
        )
        .bind(run_id)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(RunEventRecord::from).collect())
    }

    async fn list_repository_events(
        &self,
        run_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEventRecord>> {
        let rows = sqlx::query_as::<_, RunEventRow>(
            "SELECT id, seq, event, payload_json, created_at
             FROM runevent
             WHERE run_id = $1
               AND id > $2
               AND event IN (
                   'repo_discovered',
                   'repo_queued',
                   'repo_scan_start',
                   'repo_scan_done',
                   'repo_skipped',
                   'repo_retry',
                   'repo_cleanup_done',
                   'repo_cleanup_failed'
               )
             ORDER BY id
             LIMIT $3",
        )
        .bind(run_id)
        .bind(after_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(RunEventRecord::from).collect())
    }

    async fn run_status(&self, run_id: &str) -> StoreResult<Option<String>> {
        Ok(
            sqlx::query_scalar::<_, String>("SELECT status FROM scanrun WHERE id = $1")
                .bind(run_id)
                .fetch_optional(&self.pool)
                .await?,
        )
    }
}

// ===========================================================================
// Panel read models and the `PanelStore` seam (Task 5.5-5.7)
// ===========================================================================
//
// The endpoints of `DESIGN.md` 7 need queries whose shape is fixed by the
// 0.3.0 contract (filters, ordering, `total` after dedupe).  Those queries live
// behind one trait so the HTTP layer never writes SQL and the in-memory store
// can answer the same contract in tests (`SPEC.md` 14).
//
// Ordering is the 0.3.0 `priority_sort_key` moved into PostgreSQL:
//
// ```text
// key = (validity_rank, quota_rank, -quota_score, -created_at)
// ```
//
// `validity_rank` is 0 for `VALID`, 1 for `VALID_LIMITED`, 2 otherwise;
// `quota_rank` is 0 when a numeric quota was parsed and 1 otherwise; the
// numeric component descends so the largest remaining quota sorts first.  The
// tuple is materialised as five ascending columns (`ord_validity`,
// `ord_quota`, `ord_numeric`, `created_at DESC`, `id DESC`) which is also the
// keyset cursor used by [`FindingCursor`].

/// 0.3.0 findings that are definitely fake and never validated.
pub const FAKE_STATUSES: [&str; 5] = [
    "PLACEHOLDER",
    "INVALID_FORMAT",
    "LIKELY_FAKE",
    "LOW_CONFIDENCE",
    "CANARY",
];

/// Whether `status` is one of [`FAKE_STATUSES`].
#[must_use]
pub fn is_fake_status(status: &str) -> bool {
    FAKE_STATUSES.contains(&status)
}

/// Run statuses that mean "the scan is unfinished" (`DESIGN.md` 7.1).
pub const INCOMPLETE_STATUSES: [&str; 2] = ["failed", "stopped"];

/// Ordering accepted by `/api/findings` and `/api/validations`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingSort {
    /// Validity, then quota size, then recency (0.3.0 default).
    #[default]
    Priority,
    /// `created_at desc`.
    Newest,
    /// Quota size first, then recency.
    Quota,
}

/// Dedupe mode accepted by `/api/findings` and `/api/validations`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FindingDedupe {
    /// Every occurrence is a row.
    #[default]
    Occurrence,
    /// One row per `(provider, fingerprint)`.
    Key,
}

/// Filters of `GET /api/findings` (`fixtures/api/endpoints.md` 7.1).
#[derive(Debug, Clone, PartialEq)]
pub struct FindingFilter {
    /// One-based page number.
    pub page: u32,
    /// Page size (`1..=200`).
    pub page_size: u32,
    /// Exact run id.
    pub run_id: Option<String>,
    /// Exact repository.
    pub repo: Option<String>,
    /// Exact provider.
    pub provider: Option<String>,
    /// Exact finding status.
    pub status: Option<String>,
    /// Derived outcome filter.
    pub outcome: Option<String>,
    /// Derived user-facing status filter.
    pub display_status: Option<String>,
    /// Exact handling state.
    pub state: Option<String>,
    /// Include fake findings.
    pub include_fake: bool,
    /// Exclude findings of failed/stopped runs.
    pub include_incomplete: bool,
    /// Include findings whose run was soft-deleted.
    pub include_deleted_runs: bool,
    /// Exact candidate class.
    pub candidate_class: Option<String>,
    /// Exact scope (`head`/`history`).
    pub scope: Option<String>,
    /// Path substring.
    pub path: Option<String>,
    /// Exact quota status.
    pub quota_status: Option<String>,
    /// Free-text substring over repo/masked key/fingerprint/path.
    pub q: Option<String>,
    /// Sort order.
    pub sort: FindingSort,
    /// Dedupe mode.
    pub dedupe: FindingDedupe,
    /// Internal keyset cursor; when set, `page` is ignored and the window starts
    /// after the cursor (the output is identical to the equivalent OFFSET page).
    pub cursor: Option<FindingCursor>,
}

impl Default for FindingFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 50,
            run_id: None,
            repo: None,
            provider: None,
            status: None,
            outcome: None,
            display_status: None,
            state: None,
            include_fake: false,
            include_incomplete: true,
            include_deleted_runs: true,
            candidate_class: None,
            scope: None,
            path: None,
            quota_status: None,
            q: None,
            sort: FindingSort::Priority,
            dedupe: FindingDedupe::Occurrence,
            cursor: None,
        }
    }
}

impl FindingFilter {
    /// Row offset of `page` (0.3.0 pagination).
    #[must_use]
    pub fn offset(&self) -> i64 {
        i64::from(self.page.saturating_sub(1)) * i64::from(self.page_size)
    }
}

/// Stable position inside the findings ordering.
///
/// The fields are the materialised sort tuple, so a cursor is comparable to a
/// row by construction.  `numeric` is the negated quota score: a larger value
/// sorts first, exactly like 0.3.0's `-score`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FindingCursor {
    /// Validity rank (`0` VALID, `1` VALID_LIMITED, `2` otherwise; zero for the
    /// non-priority sorts).
    pub validity: i32,
    /// Quota rank (`0` when a numeric quota exists, `1` otherwise; zero for the
    /// non-priority sorts).
    pub quota_rank: i32,
    /// Negated quota score.
    pub numeric: f64,
    /// Creation instant (`newest`/tie-break component).
    pub created_at: DateTime<Utc>,
    /// Row id (final tie-break, descending).
    pub id: i64,
}

impl Eq for FindingCursor {}

impl FindingCursor {}

/// One `validationrecord` row as the panel serializes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationRow {
    /// Surrogate key.
    pub id: i64,
    /// Owning run.
    pub run_id: String,
    /// Owning finding; `None` for records imported without a match.
    pub finding_id: Option<i64>,
    /// Provider id.
    pub provider: String,
    /// Owning credential.
    pub credential_id: Option<i64>,
    /// Probed route.
    pub route_id: Option<i64>,
    /// Evidence cache key.
    pub cache_key: String,
    /// Panel-facing status (`VALID`, `VALID_LIMITED`, `INVALID`, ...).
    pub status: String,
    /// Authentication axis (`AUTH_*`).
    pub auth_status: String,
    /// Capability axis (`CAPABILITY_*`).
    pub capability_status: String,
    /// Probe method.
    pub method: String,
    /// Decisive HTTP status; `0` when no response arrived.
    pub http_status: i32,
    /// Probe endpoint.
    pub endpoint: String,
    /// Probe latency.
    pub latency_ms: i32,
    /// Quota limit display string.
    pub quota_limit: String,
    /// Quota used display string.
    pub quota_used: String,
    /// Quota remaining display string.
    pub quota_remaining: String,
    /// Quota status (`QUOTA_OK`, ...).
    pub quota_status: String,
    /// Quota kind.
    pub quota_kind: String,
    /// Raw quota payload.
    pub quota_raw: String,
    /// Probe attempts (`attempts_json`).
    pub attempts: Value,
    /// Error text.
    pub error: String,
    /// When the probe ran; `None` when unknown.
    pub checked_at: Option<DateTime<Utc>>,
    /// Routes selected but not probed.
    pub unprobed_routes: i32,
}

/// One `finding` row plus its run status and latest validation record.
#[derive(Debug, Clone, PartialEq)]
pub struct FindingRow {
    /// Surrogate key.
    pub id: i64,
    /// Owning run.
    pub run_id: String,
    /// Status of the owning run (`""` when the run is gone).
    pub run_status: String,
    /// `owner/name`.
    pub repo: String,
    /// Platform id.
    pub platform: String,
    /// URL scheme.
    pub scheme: String,
    /// Repository host.
    pub host: String,
    /// Platform repository id.
    pub repo_id: Option<i64>,
    /// Repository key.
    pub repo_key: String,
    /// Repository web URL.
    pub web_url: String,
    /// Discovery source.
    pub repo_source: String,
    /// Provider id.
    pub provider: String,
    /// Key type label.
    pub key_type: String,
    /// Finding status (`UNVERIFIED` or a fake status).
    pub status: String,
    /// Candidate classification.
    pub candidate_class: String,
    /// Whether the finding was produced by the canary repository.
    pub is_canary: bool,
    /// Key-format verdict.
    pub key_verdict: String,
    /// Context classification.
    pub context_class: String,
    /// Context flags (`context_flags_json`).
    pub context_flags: Value,
    /// Candidate reasons (`candidate_reasons_json`).
    pub candidate_reasons: Value,
    /// Filter policy version.
    pub filter_version: String,
    /// Base URL discovered in context.
    pub base_url_hint: String,
    /// Route hint discovered in context.
    pub route_hint: String,
    /// Owning credential.
    pub credential_id: Option<i64>,
    /// Discovered route.
    pub credential_route_id: Option<i64>,
    /// Fake-filter reasons (`reasons_json`).
    pub reasons: Value,
    /// Encrypted raw key; never serialized.
    pub raw_key_encrypted: String,
    /// Encrypted source line; never serialized.
    pub line_text_encrypted: String,
    /// Masked key (`masked_key`).
    pub masked_key: String,
    /// Key fingerprint.
    pub fingerprint: String,
    /// Blob oid (history scope).
    pub blob_oid: String,
    /// Source ref.
    pub source_ref: String,
    /// Source ref kind.
    pub source_ref_kind: String,
    /// Source URL found in the file.
    pub source_url: String,
    /// File path inside the repository.
    pub path: String,
    /// One-based line number.
    pub line: i32,
    /// `head` or `history`.
    pub scope: String,
    /// Candidate confidence.
    pub confidence: f64,
    /// Why the candidate matched.
    pub match_reason: String,
    /// Query that discovered the repository.
    pub discovery_query: String,
    /// Denormalized validation status.
    pub validation_status: String,
    /// Denormalized validation method.
    pub validation_method: String,
    /// Denormalized quota status.
    pub quota_status: String,
    /// Denormalized quota kind.
    pub quota_kind: String,
    /// Denormalized quota payload.
    pub quota_raw: String,
    /// Handling state (`new`/`handled`/`ignored`/`false_positive`).
    pub state: String,
    /// Discovery instant.
    pub created_at: DateTime<Utc>,
    /// Latest validation record, when one exists.
    pub validation: Option<ValidationRow>,
    /// Credential route payload for the detail endpoint.
    pub credential_route: Option<Value>,
    /// Reusable verification evidence for the detail endpoint.
    pub verification_evidence: Option<Value>,
    /// Occurrences of `(provider, fingerprint)` inside the filtered set.
    pub occurrence_count: i64,
}

/// One page of findings.
#[derive(Debug, Clone, PartialEq)]
pub struct FindingPage {
    /// Rows in contract order.
    pub items: Vec<FindingRow>,
    /// Filtered total (deduped when `dedupe=key`).
    pub total: i64,
    /// Keyset position after `items`, for the internal page-walk.
    pub next_cursor: Option<FindingCursor>,
}

/// One `repository` row.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryRow {
    /// Surrogate key.
    pub id: i64,
    /// Gitee repository id.
    pub repo_id: Option<i64>,
    /// `owner/name`.
    pub full_name: String,
    /// Repository creation string (kept as text, `DESIGN.md` 6.2).
    pub created_at: String,
    /// First time any run saw the repository.
    pub first_seen_at: DateTime<Utc>,
    /// Star count.
    pub stars: i32,
    /// Fork count.
    pub forks: i32,
    /// Whether the repository is a fork.
    pub fork: bool,
    /// Discovery source.
    pub source: String,
    /// Last run that saw the repository.
    pub last_seen_run_id: String,
    /// `repo_discovered` payload subset.
    pub metadata: Value,
}

/// One page of repositories.
#[derive(Debug, Clone, PartialEq)]
pub struct RepositoryPage {
    /// Rows ordered by `first_seen_at desc`.
    pub items: Vec<RepositoryRow>,
    /// Filtered total.
    pub total: i64,
}

/// Filters of `GET /api/repositories` (`fixtures/api/endpoints.md` 8.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepositoryFilter {
    /// One-based page.
    pub page: u32,
    /// Page size.
    pub page_size: u32,
    /// `full_name` substring.
    pub q: Option<String>,
    /// Exact source.
    pub source: Option<String>,
}

impl Default for RepositoryFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 50,
            q: None,
            source: None,
        }
    }
}

/// One `keywordstat` row.
#[derive(Debug, Clone, PartialEq)]
pub struct KeywordRow {
    /// Surrogate key.
    pub id: i64,
    /// Owning run.
    pub run_id: String,
    /// Query string.
    pub query: String,
    /// Adaptive score.
    pub score: f64,
    /// Rounds the query ran in.
    pub runs: i32,
    /// Repositories returned.
    pub hits: i32,
    /// Repositories scanned.
    pub scans: i32,
    /// Surviving candidates.
    pub survivors: i32,
    /// Validated candidates.
    pub validated: i32,
    /// Valid credentials.
    pub valid: i32,
    /// Invalid credentials.
    pub invalid: i32,
    /// Findings whose validation could not reach a terminal verdict.
    pub unverifiable: i32,
    /// Distinct findings with a terminal validation bucket.
    pub validation_done: i32,
    /// Structured clone timeout count.
    pub failure_timeouts: i32,
    /// Deterministic query family key.
    pub family_key: String,
    /// High-value credentials.
    pub high_value: i32,
    /// Cooldown rounds left.
    pub cooldown: i32,
    /// Last hit timestamp string.
    pub last_hit: String,
    /// Recent hit counters (`recent_json`).
    pub recent: Value,
}

/// One page of keyword statistics.
#[derive(Debug, Clone, PartialEq)]
pub struct KeywordPage {
    /// Rows ordered by `score desc, id desc`.
    pub items: Vec<KeywordRow>,
    /// Filtered total.
    pub total: i64,
}

/// Filters of `GET /api/keywords` (`fixtures/api/endpoints.md` 9.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeywordFilter {
    /// One-based page.
    pub page: u32,
    /// Page size.
    pub page_size: u32,
    /// Exact run id.
    pub run_id: Option<String>,
    /// Query substring.
    pub q: Option<String>,
}

impl Default for KeywordFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 50,
            run_id: None,
            q: None,
        }
    }
}

/// Filters of `GET /api/validations` (`fixtures/api/endpoints.md` 11.1).
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationFilter {
    /// One-based page.
    pub page: u32,
    /// Page size.
    pub page_size: u32,
    /// Exact run id.
    pub run_id: Option<String>,
    /// Exact finding id.
    pub finding_id: Option<i64>,
    /// Exact provider.
    pub provider: Option<String>,
    /// Exact status.
    pub status: Option<String>,
    /// Derived user-facing status.
    pub display_status: Option<String>,
    /// Exact method.
    pub method: Option<String>,
    /// Exact quota status.
    pub quota_status: Option<String>,
    /// Sort order.
    pub sort: FindingSort,
    /// Dedupe mode.
    pub dedupe: FindingDedupe,
    /// Substring over endpoint/error/provider.
    pub q: Option<String>,
}

impl Default for ValidationFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 50,
            run_id: None,
            finding_id: None,
            provider: None,
            status: None,
            display_status: None,
            method: None,
            quota_status: None,
            sort: FindingSort::Priority,
            dedupe: FindingDedupe::Occurrence,
            q: None,
        }
    }
}

/// One validation row decorated for the validations list.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationListItem {
    /// The record itself.
    pub validation: ValidationRow,
    /// Fingerprint of the joined finding (`""` when none).
    pub fingerprint: String,
    /// Occurrences of `(provider, fingerprint)` inside the filtered set.
    pub occurrence_count: i64,
}

/// One page of validation records.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationPage {
    /// Rows in contract order.
    pub items: Vec<ValidationListItem>,
    /// Filtered total (deduped when `dedupe=key`).
    pub total: i64,
}

/// Filters of `GET /api/audit` (`fixtures/api/endpoints.md` 14.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFilter {
    /// One-based page.
    pub page: u32,
    /// Page size.
    pub page_size: u32,
    /// Exact action.
    pub action: Option<String>,
    /// Target substring.
    pub target: Option<String>,
    /// Substring over target/ip/user agent.
    pub q: Option<String>,
}

impl Default for AuditFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 100,
            action: None,
            target: None,
            q: None,
        }
    }
}

/// One `auditlog` row.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditRow {
    /// Surrogate key.
    pub id: i64,
    /// Action name.
    pub action: String,
    /// Object of the action.
    pub target: String,
    /// Client IP.
    pub ip: String,
    /// Client user agent.
    pub user_agent: String,
    /// Structured payload.
    pub payload: Value,
    /// Creation instant.
    pub created_at: DateTime<Utc>,
}

/// One page of audit rows.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditPage {
    /// Rows ordered by `created_at desc`.
    pub items: Vec<AuditRow>,
    /// Filtered total.
    pub total: i64,
}

/// One `appsetting` row, still in its stored representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingRow {
    /// Setting key.
    pub key: String,
    /// Stored text: JSON for plain values, a Fernet token when `encrypted`.
    pub value: String,
    /// Whether `value` is ciphertext.
    pub encrypted: bool,
    /// Last write instant.
    pub updated_at: DateTime<Utc>,
}

/// `{name, count}` pair used by dashboard, coverage and repositories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameCount {
    /// Group name (`unknown` when the column was empty).
    pub name: String,
    /// Number of rows.
    pub count: i64,
}

/// `GET /api/dashboard/summary` aggregates (`fixtures/api/endpoints.md` 3.1).
#[derive(Debug, Clone, PartialEq)]
pub struct DashboardSummary {
    /// Runs that are not soft-deleted.
    pub runs_total: i64,
    /// Runs in `queued`/`running`/`stopping`.
    pub active_runs: i64,
    /// Every finding, fakes included.
    pub findings_total: i64,
    /// Findings with status `UNVERIFIED`.
    pub survivors: i64,
    /// Validation records with `VALID`/`VALID_LIMITED`.
    pub valid: i64,
    /// Repository rows.
    pub repositories_total: i64,
    /// Validation rows.
    pub validations_total: i64,
    /// `summary.coverage` of the newest non-deleted run.
    pub coverage: Value,
    /// Top 12 providers by finding count.
    pub by_provider: Vec<NameCount>,
    /// All finding statuses by count.
    pub by_status: Vec<NameCount>,
}

/// Which run the coverage/keyword views fall back to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatestRun {
    /// `queued`/`running`/`stopping`, newest first.
    Active,
    /// `completed`/`partial`, by `finished_at desc, created_at desc`.
    Completed,
    /// Any non-deleted run, newest first.
    Any,
}

/// One route probe result ready for persistence (Task 5.4).
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationWrite {
    /// Owning run.
    pub run_id: String,
    /// Owning finding.
    pub finding_id: i64,
    /// Provider id.
    pub provider: String,
    /// Canonical family (credential identity).
    pub family: String,
    /// Key fingerprint (credential identity, never the key).
    pub fingerprint: String,
    /// Panel-facing status.
    pub status: String,
    /// Probe method (`manual_models`, `manual_quota`, ...).
    pub method: String,
    /// Decisive HTTP status.
    pub http_status: i32,
    /// Probe endpoint (already free of key material).
    pub endpoint: String,
    /// Probe latency.
    pub latency_ms: i32,
    /// Quota limit display string.
    pub quota_limit: String,
    /// Quota used display string.
    pub quota_used: String,
    /// Quota remaining display string.
    pub quota_remaining: String,
    /// Quota kind.
    pub quota_kind: String,
    /// Quota status (`QUOTA_OK`, ...).
    pub quota_status: String,
    /// Raw quota payload (response body, no key material).
    pub quota_raw: String,
    /// Error text.
    pub error: String,
    /// Probe attempts.
    pub attempts: Value,
    /// Probe instant.
    pub checked_at: DateTime<Utc>,
    /// Authentication axis (`AUTH_*`).
    pub auth_status: String,
    /// Capability axis (`CAPABILITY_*`).
    pub capability_status: String,
    /// Count of routes that were never probed (excluded from aggregation).
    pub unprobed_routes: u32,
    /// Route identity the evidence belongs to.
    pub route: crate::evidence::RouteSpec,
    /// Canonical options fingerprint input (endpoint/header/key hashes).
    pub options: Value,
}

/// Everything the panel endpoints need that is not run/auth persistence.
#[async_trait]
pub trait PanelStore: Send + Sync {
    /// Every `appsetting` row.
    async fn load_settings(&self) -> StoreResult<Vec<SettingRow>>;

    /// Upsert one `appsetting` row.
    async fn save_setting(&self, setting: &SettingRow) -> StoreResult<()>;

    /// `GET /api/findings`.
    async fn list_findings(&self, filter: &FindingFilter) -> StoreResult<FindingPage>;

    /// `GET /api/findings/{id}`.
    async fn find_finding(&self, id: i64) -> StoreResult<Option<FindingRow>>;

    /// Encrypted key material for a credential, when available.
    async fn credential_key_ciphertext(&self, credential_id: i64) -> StoreResult<Option<String>>;

    /// `POST /api/findings/bulk`: the rows of `ids` in id order.
    async fn findings_by_ids(&self, ids: &[i64]) -> StoreResult<Vec<FindingRow>>;

    /// `PUT /api/findings/{id}/state` and the bulk `set_state` action.
    async fn update_finding_states(&self, ids: &[i64], state: &str) -> StoreResult<i64>;

    /// `GET /api/findings/export`: every filtered row, no page.
    async fn export_findings(&self, filter: &FindingFilter) -> StoreResult<Vec<FindingRow>>;

    /// Persist one route probe result and the finding's denormalized columns.
    async fn apply_validation(&self, write: &ValidationWrite) -> StoreResult<ValidationRow>;

    /// `GET /api/repositories`.
    async fn list_repositories(&self, filter: &RepositoryFilter) -> StoreResult<RepositoryPage>;

    /// `by_source` of `/api/coverage`.
    async fn repository_source_counts(&self) -> StoreResult<Vec<NameCount>>;

    /// Total repository rows.
    async fn repository_total(&self) -> StoreResult<i64>;

    /// `GET /api/keywords`.
    async fn list_keywords(&self, filter: &KeywordFilter) -> StoreResult<KeywordPage>;

    /// `GET /api/validations`.
    async fn list_validations(&self, filter: &ValidationFilter) -> StoreResult<ValidationPage>;

    /// `GET /api/audit`.
    async fn list_audits(&self, filter: &AuditFilter) -> StoreResult<AuditPage>;

    /// Counts shared by `/api/dashboard/summary`.
    async fn dashboard_summary(&self) -> StoreResult<DashboardSummary>;

    /// Daily finding counts from `start` (UTC), keyed by `YYYY-MM-DD`.
    async fn finding_timeseries(&self, start: DateTime<Utc>) -> StoreResult<Vec<NameCount>>;

    /// Newest run of a category (`DESIGN.md` 7 `/api/coverage`).
    async fn latest_run(&self, kind: LatestRun) -> StoreResult<Option<RunRecord>>;

    /// `(event, payload)` of one run in id order, for coverage/source health.
    async fn run_events(&self, run_id: &str) -> StoreResult<Vec<(String, Value)>>;
}

/// SQL expression of the 0.3.0 quota score for the aliased validation row `v`.
///
/// 0.3.0 parsed `quota_remaining`, then `quota_raw`, then `quota_limit`, and
/// accepted both bare numbers and JSON payloads.  The SQL mirrors the common
/// shapes: bare numbers and the numeric fields 0.3.0 looked at.  Anything else
/// yields `NULL`, which sorts as "no quota" exactly like Python's `None`.
const QUOTA_SCORE_SQL: &str = r#"COALESCE(
    CASE WHEN btrim(v.quota_remaining) ~ '^-?[0-9]+(\.[0-9]+)?$'
         THEN btrim(v.quota_remaining)::float8 END,
    CASE WHEN btrim(v.quota_raw) ~ '^-?[0-9]+(\.[0-9]+)?$'
         THEN btrim(v.quota_raw)::float8 END,
    (regexp_match(v.quota_raw,
        '"(remaining|balance|available|quota_remaining|total_balance|credits_remaining|available_balance)"\s*:\s*(-?[0-9]+(\.[0-9]+)?)'))[2]::float8,
    CASE WHEN btrim(v.quota_limit) ~ '^-?[0-9]+(\.[0-9]+)?$'
         THEN btrim(v.quota_limit)::float8 END
)"#;

/// SQL expression of the public, verdict-guarded status.
const FINDING_EFFECTIVE_STATUS_SQL: &str = "CASE \
     WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) IN \
         ('UNKNOWN', 'AUTH_UNKNOWN', 'CAPABILITY_UNKNOWN', 'QUOTA_UNKNOWN') THEN 'PENDING' \
     WHEN v.id IS NOT NULL \
       AND COALESCE(NULLIF(v.status, ''), f.validation_status) = 'INVALID' \
       AND NOT (v.http_status > 0 AND lower(COALESCE(v.method, '')) IN \
           ('models', 'manual_models', 'minimal_request')) THEN 'PENDING' \
     ELSE COALESCE(NULLIF(v.status, ''), f.validation_status) END";

/// SQL expression of the effective quota status (validation-row first).
const FINDING_QUOTA_STATUS_SQL: &str = "COALESCE(NULLIF(v.quota_status, ''), f.quota_status, '')";

const FINDING_DISPLAY_STATUS_SQL: &str = "CASE \
     WHEN f.candidate_class = 'CONFIRMED_FAKE' OR f.status IN \
         ('PLACEHOLDER', 'INVALID_FORMAT', 'LIKELY_FAKE', 'LOW_CONFIDENCE', 'CANARY') \
       THEN 'fake' \
     WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) = 'CHECKING' THEN 'checking' \
     WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) IN \
         ('VALID', 'VALID_ACTIVE', 'VALID_ZERO', 'VALID_NO_QUOTA') THEN \
       CASE WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) IN \
                  ('VALID_ZERO', 'VALID_NO_QUOTA') \
                  OR COALESCE(NULLIF(v.quota_status, ''), f.quota_status, '') IN \
                     ('QUOTA_ZERO', 'QUOTA_EXHAUSTED') \
                  OR (btrim(v.quota_remaining) ~ '^-?[0-9]+(\\.[0-9]+)?$' \
                      AND btrim(v.quota_remaining)::float8 <= 0) \
                  OR (btrim(v.quota_limit) ~ '^-?[0-9]+(\\.[0-9]+)?$' \
                      AND btrim(v.quota_limit)::float8 <= 0) \
            THEN 'valid_no_quota' ELSE 'valid' END \
     WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) = 'VALID_LIMITED' THEN 'valid' \
     WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) = 'QUOTA_EXHAUSTED' \
       THEN 'valid_no_quota' \
     WHEN COALESCE(NULLIF(v.status, ''), f.validation_status) IN ('INVALID', 'FORBIDDEN') \
          AND (v.id IS NULL OR (v.http_status > 0 \
               AND lower(COALESCE(v.method, '')) IN \
                   ('models', 'manual_models', 'minimal_request'))) \
       THEN 'invalid' \
     ELSE 'pending' END";

fn finding_validity_expr() -> String {
    format!(
        "CASE ({FINDING_DISPLAY_STATUS_SQL}) \
         WHEN 'valid' THEN 0 WHEN 'valid_no_quota' THEN 1 \
         WHEN 'invalid' THEN 2 ELSE 3 END"
    )
}

fn validation_validity_expr() -> String {
    format!(
        "CASE ({VALIDATION_DISPLAY_STATUS_SQL}) \
         WHEN 'valid' THEN 0 WHEN 'valid_no_quota' THEN 1 \
         WHEN 'invalid' THEN 2 ELSE 3 END"
    )
}

const VALIDATION_DISPLAY_STATUS_SQL: &str = "CASE \
     WHEN v.status = 'CHECKING' THEN 'checking' \
     WHEN v.status IN ('VALID', 'VALID_ACTIVE', 'VALID_LIMITED', 'VALID_NO_QUOTA') THEN \
       CASE WHEN v.status IN ('VALID_NO_QUOTA', 'VALID_ZERO') \
                  OR v.quota_status IN ('QUOTA_ZERO', 'QUOTA_EXHAUSTED') \
                  OR (btrim(v.quota_remaining) ~ '^-?[0-9]+(\\.[0-9]+)?$' \
                      AND btrim(v.quota_remaining)::float8 <= 0) \
                  OR (btrim(v.quota_limit) ~ '^-?[0-9]+(\\.[0-9]+)?$' \
                      AND btrim(v.quota_limit)::float8 <= 0) \
            THEN 'valid_no_quota' ELSE 'valid' END \
     WHEN v.status = 'QUOTA_EXHAUSTED' THEN 'valid_no_quota' \
     WHEN v.status IN ('INVALID', 'FORBIDDEN') \
          AND v.http_status > 0 \
          AND lower(COALESCE(v.method, '')) IN ('models', 'manual_models', 'minimal_request') \
       THEN 'invalid' \
     ELSE 'pending' END";

/// Sort components `(validity, quota_rank, numeric)` for a findings query.
fn finding_sort_exprs(sort: FindingSort) -> (String, String, String) {
    let quota_rank = format!("CASE WHEN ({QUOTA_SCORE_SQL}) IS NULL THEN 1 ELSE 0 END");
    let numeric = format!("-COALESCE(({QUOTA_SCORE_SQL}), 0)::float8");
    match sort {
        FindingSort::Priority => (finding_validity_expr(), quota_rank, numeric),
        FindingSort::Quota => ("0".to_owned(), quota_rank, numeric),
        FindingSort::Newest => ("0".to_owned(), "0".to_owned(), "0::float8".to_owned()),
    }
}

/// Sort components `(validity, quota_rank, numeric)` for a validations query.
fn validation_sort_exprs(sort: FindingSort) -> (String, String, String) {
    let quota_rank = format!("CASE WHEN ({QUOTA_SCORE_SQL}) IS NULL THEN 1 ELSE 0 END");
    let numeric = format!("-COALESCE(({QUOTA_SCORE_SQL}), 0)::float8");
    match sort {
        FindingSort::Priority => (validation_validity_expr(), quota_rank, numeric),
        FindingSort::Quota => ("0".to_owned(), quota_rank, numeric),
        FindingSort::Newest => ("0".to_owned(), "0".to_owned(), "0::float8".to_owned()),
    }
}

const FINDING_SELECT: &str = "f.id, f.run_id, f.repo, f.platform, f.scheme, f.host, f.repo_id, \
     f.repo_key, f.web_url, f.repo_source, f.provider, f.key_type, f.status, f.candidate_class, \
     f.is_canary, f.key_verdict, f.context_class, f.context_flags_json, f.candidate_reasons_json, \
     f.filter_version, f.base_url_hint, f.route_hint, f.credential_id, f.credential_route_id, \
     f.reasons_json, f.raw_key_encrypted, f.line_text_encrypted, f.masked_key, f.fingerprint, \
     f.blob_oid, f.source_ref, f.source_ref_kind, f.source_url, f.path, f.line, f.scope, \
     f.confidence, f.match_reason, f.discovery_query, f.validation_status, f.validation_method, \
     f.quota_status, f.quota_kind, f.quota_raw, f.state, f.created_at, r.status AS run_status";

const VALIDATION_SELECT: &str = "v.id AS v_id, v.run_id AS v_run_id, \
     v.finding_id AS v_finding_id, v.provider AS v_provider, \
     v.credential_id AS v_credential_id, v.route_id AS v_route_id, v.cache_key AS v_cache_key, \
     v.status AS v_status, v.auth_status AS v_auth_status, \
     v.capability_status AS v_capability_status, v.method AS v_method, \
     v.http_status AS v_http_status, v.endpoint AS v_endpoint, \
     v.latency_ms AS v_latency_ms, v.quota_limit AS v_quota_limit, v.quota_used AS v_quota_used, \
     v.quota_remaining AS v_quota_remaining, v.quota_status AS v_quota_status, \
     v.quota_kind AS v_quota_kind, v.quota_raw AS v_quota_raw, v.attempts_json AS v_attempts, \
     v.error AS v_error, v.checked_at AS v_checked_at, \
     v.unprobed_routes AS v_unprobed_routes";

/// `LEFT JOIN LATERAL` picking the newest validation record of a finding.
const LATEST_VALIDATION_JOIN: &str = "LEFT JOIN LATERAL (
         SELECT v2.* FROM validationrecord v2
         WHERE v2.finding_id = f.id
         ORDER BY v2.id DESC
         LIMIT 1
     ) v ON true";

fn push_finding_filters(
    query: &mut QueryBuilder<'_, Postgres>,
    filter: &FindingFilter,
) -> StoreResult<()> {
    if filter.cursor.is_some() && filter.dedupe != FindingDedupe::Occurrence {
        return Err(StoreError::Invalid(
            "keyset paging is only defined for occurrence dedupe".to_owned(),
        ));
    }
    query.push(" WHERE true");
    if !filter.include_incomplete {
        query
            .push(" AND r.status NOT IN (")
            .push_bind(INCOMPLETE_STATUSES[0])
            .push(", ")
            .push_bind(INCOMPLETE_STATUSES[1])
            .push(")");
    }
    if !filter.include_deleted_runs {
        query.push(" AND r.deleted_at IS NULL");
    }
    if let Some(run_id) = &filter.run_id {
        query.push(" AND f.run_id = ").push_bind(run_id.clone());
    }
    if let Some(repo) = &filter.repo {
        query.push(" AND f.repo = ").push_bind(repo.clone());
    }
    if let Some(provider) = &filter.provider {
        query.push(" AND f.provider = ").push_bind(provider.clone());
    }
    if let Some(outcome) = &filter.outcome {
        push_outcome_filter(query, outcome);
    }
    if let Some(display_status) = &filter.display_status {
        push_display_status_filter(query, display_status);
    }
    if let Some(status) = &filter.status {
        query.push(" AND f.status = ").push_bind(status.clone());
    } else if !filter.include_fake && filter.outcome.as_deref() != Some("fake") {
        query.push(" AND f.status NOT IN (");
        for (index, status) in FAKE_STATUSES.iter().enumerate() {
            if index > 0 {
                query.push(", ");
            }
            query.push_bind((*status).to_owned());
        }
        query.push(")");
        query.push(" AND f.candidate_class <> 'CONFIRMED_FAKE'");
    }
    if let Some(state) = &filter.state {
        query.push(" AND f.state = ").push_bind(state.clone());
    }
    if let Some(candidate_class) = &filter.candidate_class {
        query
            .push(" AND f.candidate_class = ")
            .push_bind(candidate_class.clone());
    }
    if let Some(scope) = &filter.scope {
        query.push(" AND f.scope = ").push_bind(scope.clone());
    }
    if let Some(path) = &filter.path {
        query
            .push(" AND f.path ILIKE ")
            .push_bind(format!("%{path}%"));
    }
    if let Some(quota_status) = &filter.quota_status {
        query
            .push(" AND f.quota_status = ")
            .push_bind(quota_status.clone());
    }
    if let Some(q) = &filter.q {
        let pattern = format!("%{q}%");
        query.push(" AND (f.repo ILIKE ").push_bind(pattern.clone());
        query
            .push(" OR f.masked_key ILIKE ")
            .push_bind(pattern.clone());
        query
            .push(" OR f.fingerprint ILIKE ")
            .push_bind(pattern.clone());
        query.push(" OR f.path ILIKE ").push_bind(pattern);
        query.push(")");
    }
    Ok(())
}

/// The `outcome` filter of 0.3.0 (`_statement`).
fn push_outcome_filter(query: &mut QueryBuilder<'_, Postgres>, outcome: &str) {
    match outcome {
        "fake" => {
            query.push(" AND (f.candidate_class = 'CONFIRMED_FAKE' OR f.status IN (");
            for (index, status) in FAKE_STATUSES.iter().enumerate() {
                if index > 0 {
                    query.push(", ");
                }
                query.push_bind((*status).to_owned());
            }
            query.push("))");
        }
        "valid" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" IN (");
            query
                .push_bind("VALID")
                .push(", ")
                .push_bind("VALID_LIMITED")
                .push(", ")
                .push_bind("VALID_ACTIVE");
            query.push(")");
        }
        "valid_no_quota" => {
            push_exclude_fake(query);
            query.push(" AND ").push(FINDING_EFFECTIVE_STATUS_SQL).push(
                " IN ('VALID', 'VALID_LIMITED') AND f.quota_status IN \
                 ('QUOTA_ZERO', 'QUOTA_EXHAUSTED', 'VALID_ZERO')",
            );
        }
        "limited" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" = ")
                .push_bind("VALID_LIMITED");
        }
        "invalid" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" IN (");
            for (index, status) in ["INVALID", "FORBIDDEN", "RATE_LIMITED"].iter().enumerate() {
                if index > 0 {
                    query.push(", ");
                }
                query.push_bind((*status).to_owned());
            }
            query.push(")");
        }
        "unverifiable" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" IN (");
            for (index, status) in [
                "NO_ENDPOINT",
                "NO_SECRET",
                "UNSUPPORTED_PROVIDER",
                "UNKNOWN_PROVIDER",
                "NO_KEY",
                "UNKNOWN",
            ]
            .iter()
            .enumerate()
            {
                if index > 0 {
                    query.push(", ");
                }
                query.push_bind((*status).to_owned());
            }
            query.push(")");
        }
        "suspect" => {
            push_exclude_fake(query);
            query.push(
                " AND f.candidate_class = 'CONTEXT_SUSPECT' \
                 AND f.validation_status NOT IN \
                     ('VALID', 'VALID_LIMITED', 'INVALID', 'FORBIDDEN', 'RATE_LIMITED')",
            );
        }
        "checking" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" IN ('', 'CHECKING')");
            query.push(" AND r.status IN ('queued', 'running', 'stopping')");
        }
        "pending" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" = ''");
            query.push(" AND r.status NOT IN ('queued', 'running', 'stopping')");
        }
        _ => {}
    }
}

fn push_display_status_filter(query: &mut QueryBuilder<'_, Postgres>, display_status: &str) {
    match display_status {
        "fake" => {
            query.push(" AND (f.candidate_class = 'CONFIRMED_FAKE' OR f.status IN (");
            push_fake_status_list(query);
            query.push("))");
        }
        "checking" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" = 'CHECKING'");
        }
        "valid_no_quota" => {
            push_exclude_fake(query);
            query.push(" AND (");
            push_valid_no_quota_condition(query);
            query.push(")");
        }
        "valid" => {
            push_exclude_fake(query);
            query.push(" AND ").push(FINDING_EFFECTIVE_STATUS_SQL).push(
                " IN ('VALID', 'VALID_ACTIVE', 'VALID_LIMITED', \
                     'VALID_ZERO', 'VALID_NO_QUOTA')",
            );
            query.push(" AND NOT (");
            push_valid_no_quota_condition(query);
            query.push(")");
        }
        "invalid" => {
            push_exclude_fake(query);
            query
                .push(" AND ")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(" IN ('INVALID', 'FORBIDDEN')");
        }
        "pending" => {
            push_exclude_fake(query);
            query
                .push(" AND COALESCE(")
                .push(FINDING_EFFECTIVE_STATUS_SQL)
                .push(
                    ", '') NOT IN \
                 ('VALID', 'VALID_ACTIVE', 'VALID_LIMITED', 'VALID_ZERO', \
                  'VALID_NO_QUOTA', 'INVALID', 'FORBIDDEN', 'CHECKING', 'QUOTA_EXHAUSTED')",
                );
        }
        _ => {
            query.push(" AND false");
        }
    }
}

fn push_valid_no_quota_condition(query: &mut QueryBuilder<'_, Postgres>) {
    query
        .push(FINDING_EFFECTIVE_STATUS_SQL)
        .push(
            " IN ('VALID', 'VALID_ACTIVE', 'VALID_ZERO', 'VALID_NO_QUOTA') \
             AND (",
        )
        .push(FINDING_EFFECTIVE_STATUS_SQL)
        .push(" IN ('VALID_ZERO', 'VALID_NO_QUOTA') OR ")
        .push(FINDING_QUOTA_STATUS_SQL)
        .push(" IN ('QUOTA_ZERO', 'QUOTA_EXHAUSTED') OR ")
        .push(
            "(btrim(v.quota_remaining) ~ '^-?[0-9]+(\\.[0-9]+)?$' \
              AND btrim(v.quota_remaining)::float8 <= 0) OR \
             (btrim(v.quota_limit) ~ '^-?[0-9]+(\\.[0-9]+)?$' \
              AND btrim(v.quota_limit)::float8 <= 0)) \
             OR ",
        )
        .push(FINDING_EFFECTIVE_STATUS_SQL)
        .push(" = 'QUOTA_EXHAUSTED'");
}

fn push_fake_status_list(query: &mut QueryBuilder<'_, Postgres>) {
    for (index, status) in FAKE_STATUSES.iter().enumerate() {
        if index > 0 {
            query.push(", ");
        }
        query.push_bind((*status).to_owned());
    }
}

fn push_exclude_fake(query: &mut QueryBuilder<'_, Postgres>) {
    query.push(" AND f.status NOT IN (");
    push_fake_status_list(query);
    query.push(") AND f.candidate_class <> 'CONFIRMED_FAKE'");
}

fn finding_row(row: &sqlx::postgres::PgRow) -> FindingRow {
    use sqlx::Row as _;
    let validation = row
        .try_get::<Option<i64>, _>("v_id")
        .ok()
        .flatten()
        .map(|id| ValidationRow {
            id,
            run_id: row.try_get("v_run_id").unwrap_or_default(),
            finding_id: row.try_get("v_finding_id").ok().flatten(),
            provider: row.try_get("v_provider").unwrap_or_default(),
            credential_id: row.try_get("v_credential_id").ok().flatten(),
            route_id: row.try_get("v_route_id").ok().flatten(),
            cache_key: row.try_get("v_cache_key").unwrap_or_default(),
            status: row.try_get("v_status").unwrap_or_default(),
            auth_status: row.try_get("v_auth_status").unwrap_or_default(),
            capability_status: row.try_get("v_capability_status").unwrap_or_default(),
            method: row.try_get("v_method").unwrap_or_default(),
            http_status: row.try_get("v_http_status").unwrap_or_default(),
            endpoint: row.try_get("v_endpoint").unwrap_or_default(),
            latency_ms: row.try_get("v_latency_ms").unwrap_or_default(),
            quota_limit: row.try_get("v_quota_limit").unwrap_or_default(),
            quota_used: row.try_get("v_quota_used").unwrap_or_default(),
            quota_remaining: row.try_get("v_quota_remaining").unwrap_or_default(),
            quota_status: row.try_get("v_quota_status").unwrap_or_default(),
            quota_kind: row.try_get("v_quota_kind").unwrap_or_default(),
            quota_raw: row.try_get("v_quota_raw").unwrap_or_default(),
            attempts: row
                .try_get::<Value, _>("v_attempts")
                .unwrap_or_else(|_| Value::Array(Vec::new())),
            error: row.try_get("v_error").unwrap_or_default(),
            checked_at: row.try_get("v_checked_at").ok().flatten(),
            unprobed_routes: row.try_get("v_unprobed_routes").unwrap_or_default(),
        });
    FindingRow {
        id: row.get("id"),
        run_id: row.get("run_id"),
        run_status: row.try_get("run_status").unwrap_or_default(),
        repo: row.get("repo"),
        platform: row.get("platform"),
        scheme: row.get("scheme"),
        host: row.get("host"),
        repo_id: row.try_get("repo_id").ok().flatten(),
        repo_key: row.get("repo_key"),
        web_url: row.get("web_url"),
        repo_source: row.get("repo_source"),
        provider: row.get("provider"),
        key_type: row.get("key_type"),
        status: row.get("status"),
        candidate_class: row.get("candidate_class"),
        is_canary: row.try_get("is_canary").unwrap_or(false),
        key_verdict: row.get("key_verdict"),
        context_class: row.get("context_class"),
        context_flags: row
            .try_get::<Value, _>("context_flags_json")
            .unwrap_or_else(|_| Value::Array(Vec::new())),
        candidate_reasons: row
            .try_get::<Value, _>("candidate_reasons_json")
            .unwrap_or_else(|_| Value::Array(Vec::new())),
        filter_version: row.get("filter_version"),
        base_url_hint: row.get("base_url_hint"),
        route_hint: row.get("route_hint"),
        credential_id: row.try_get("credential_id").ok().flatten(),
        credential_route_id: row.try_get("credential_route_id").ok().flatten(),
        reasons: row
            .try_get::<Value, _>("reasons_json")
            .unwrap_or_else(|_| Value::Array(Vec::new())),
        raw_key_encrypted: row.get("raw_key_encrypted"),
        line_text_encrypted: row.get("line_text_encrypted"),
        masked_key: row.get("masked_key"),
        fingerprint: row.get("fingerprint"),
        blob_oid: row.get("blob_oid"),
        source_ref: row.get("source_ref"),
        source_ref_kind: row.get("source_ref_kind"),
        source_url: row.get("source_url"),
        path: row.get("path"),
        line: row.get("line"),
        scope: row.get("scope"),
        confidence: row.get("confidence"),
        match_reason: row.get("match_reason"),
        discovery_query: row.get("discovery_query"),
        validation_status: row.get("validation_status"),
        validation_method: row.get("validation_method"),
        quota_status: row.get("quota_status"),
        quota_kind: row.get("quota_kind"),
        quota_raw: row.get("quota_raw"),
        state: row.get("state"),
        created_at: row.get("created_at"),
        validation,
        credential_route: None,
        verification_evidence: None,
        occurrence_count: row.try_get("occurrence_count").unwrap_or(1),
    }
}

fn validation_row(row: &sqlx::postgres::PgRow) -> ValidationRow {
    use sqlx::Row as _;
    ValidationRow {
        id: row.get("id"),
        run_id: row.get("run_id"),
        finding_id: row.try_get("finding_id").ok().flatten(),
        provider: row.get("provider"),
        credential_id: row.try_get("credential_id").ok().flatten(),
        route_id: row.try_get("route_id").ok().flatten(),
        cache_key: row.get("cache_key"),
        status: row.get("status"),
        auth_status: row.get("auth_status"),
        capability_status: row.get("capability_status"),
        method: row.get("method"),
        http_status: row.get("http_status"),
        endpoint: row.get("endpoint"),
        latency_ms: row.get("latency_ms"),
        quota_limit: row.get("quota_limit"),
        quota_used: row.get("quota_used"),
        quota_remaining: row.get("quota_remaining"),
        quota_status: row.get("quota_status"),
        quota_kind: row.get("quota_kind"),
        quota_raw: row.get("quota_raw"),
        attempts: row
            .try_get::<Value, _>("attempts_json")
            .unwrap_or_else(|_| Value::Array(Vec::new())),
        error: row.get("error"),
        checked_at: row.try_get("checked_at").ok().flatten(),
        unprobed_routes: row.get("unprobed_routes"),
    }
}

fn cursor_of(row: &sqlx::postgres::PgRow) -> Option<FindingCursor> {
    use sqlx::Row as _;
    Some(FindingCursor {
        validity: row.try_get("ord_validity").ok()?,
        quota_rank: row.try_get("ord_quota").ok()?,
        numeric: row.try_get("ord_numeric").ok()?,
        created_at: row.try_get("created_at").ok()?,
        id: row.try_get("id").ok()?,
    })
}

#[async_trait]
impl PanelStore for PostgresStore {
    async fn load_settings(&self) -> StoreResult<Vec<SettingRow>> {
        let rows = sqlx::query(
            "SELECT key, value_json, encrypted, updated_at FROM appsetting ORDER BY key",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| {
                use sqlx::Row as _;
                SettingRow {
                    key: row.get("key"),
                    value: row.get("value_json"),
                    encrypted: row.get("encrypted"),
                    updated_at: row.get("updated_at"),
                }
            })
            .collect())
    }

    async fn save_setting(&self, setting: &SettingRow) -> StoreResult<()> {
        sqlx::query(
            "INSERT INTO appsetting (key, value_json, encrypted, updated_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (key) DO UPDATE SET
                 value_json = EXCLUDED.value_json,
                 encrypted = EXCLUDED.encrypted,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(&setting.key)
        .bind(&setting.value)
        .bind(setting.encrypted)
        .bind(setting.updated_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_findings(&self, filter: &FindingFilter) -> StoreResult<FindingPage> {
        let (validity, quota_rank, numeric) = finding_sort_exprs(filter.sort);
        let mut count = QueryBuilder::<Postgres>::new(
            "SELECT count(*) FROM finding f JOIN scanrun r ON r.id = f.run_id \
             LEFT JOIN LATERAL (SELECT v2.* FROM validationrecord v2 \
                 WHERE v2.finding_id = f.id ORDER BY v2.id DESC LIMIT 1) v ON true",
        );
        push_finding_filters(&mut count, filter)?;
        let total: i64 = if filter.dedupe == FindingDedupe::Key {
            let mut distinct = QueryBuilder::<Postgres>::new(
                "SELECT count(*) FROM (SELECT DISTINCT f.provider, f.fingerprint \
                 FROM finding f JOIN scanrun r ON r.id = f.run_id \
                 LEFT JOIN LATERAL (SELECT v2.* FROM validationrecord v2 \
                     WHERE v2.finding_id = f.id ORDER BY v2.id DESC LIMIT 1) v ON true",
            );
            push_finding_filters(&mut distinct, filter)?;
            distinct
                .push(") d")
                .build_query_scalar::<i64>()
                .fetch_one(&self.pool)
                .await?
        } else {
            count
                .build_query_scalar::<i64>()
                .fetch_one(&self.pool)
                .await?
        };

        let mut page = QueryBuilder::<Postgres>::new(format!(
            "SELECT t.* FROM (SELECT {FINDING_SELECT}, {VALIDATION_SELECT}, \
             count(*) OVER (PARTITION BY f.provider, f.fingerprint) AS occurrence_count, \
             row_number() OVER (PARTITION BY f.provider, f.fingerprint ORDER BY \
                 {validity}, {quota_rank}, {numeric}, f.created_at DESC, f.id DESC) \
                 AS occurrence_rank, \
             {validity} AS ord_validity, {quota_rank} AS ord_quota, {numeric} AS ord_numeric \
             FROM finding f JOIN scanrun r ON r.id = f.run_id {LATEST_VALIDATION_JOIN}"
        ));
        push_finding_filters(&mut page, filter)?;
        page.push(") t");
        if filter.dedupe == FindingDedupe::Key {
            page.push(" WHERE t.occurrence_rank = 1");
        } else {
            page.push(" WHERE true");
        }
        if let Some(cursor) = &filter.cursor {
            page.push(" AND ((t.ord_validity, t.ord_quota, t.ord_numeric) > (")
                .push_bind(cursor.validity)
                .push(", ")
                .push_bind(cursor.quota_rank)
                .push(", ")
                .push_bind(cursor.numeric)
                .push(") OR ((t.ord_validity, t.ord_quota, t.ord_numeric) = (")
                .push_bind(cursor.validity)
                .push(", ")
                .push_bind(cursor.quota_rank)
                .push(", ")
                .push_bind(cursor.numeric)
                .push(") AND (t.created_at, t.id) < (")
                .push_bind(cursor.created_at)
                .push(", ")
                .push_bind(cursor.id)
                .push(")))");
        }
        page.push(
            " ORDER BY t.ord_validity, t.ord_quota, t.ord_numeric, t.created_at DESC, t.id DESC",
        );
        page.push(" LIMIT ")
            .push_bind(i64::from(filter.page_size))
            .push(" OFFSET ")
            .push_bind(filter.offset());
        let rows = page.build().fetch_all(&self.pool).await?;
        let items: Vec<FindingRow> = rows.iter().map(finding_row).collect();
        let next_cursor = if filter.cursor.is_some() || !items.is_empty() {
            rows.last().and_then(cursor_of)
        } else {
            None
        };
        Ok(FindingPage {
            items,
            total,
            next_cursor,
        })
    }

    async fn find_finding(&self, id: i64) -> StoreResult<Option<FindingRow>> {
        let sql = format!(
            "SELECT t.* FROM (SELECT {FINDING_SELECT}, {VALIDATION_SELECT}, \
             count(*) OVER (PARTITION BY f.provider, f.fingerprint) AS occurrence_count, \
             1 AS occurrence_rank, 0 AS ord_validity, 0 AS ord_quota, 0::float8 AS ord_numeric \
             FROM finding f LEFT JOIN scanrun r ON r.id = f.run_id \
             {LATEST_VALIDATION_JOIN} WHERE f.id = $1) t"
        );
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(mut finding) = row.as_ref().map(finding_row) else {
            return Ok(None);
        };
        if let Some(route_id) = finding.credential_route_id {
            finding.credential_route = sqlx::query_scalar::<_, Value>(
                "SELECT jsonb_build_object(
                     'id', id,
                     'preset_id', preset_id,
                     'provider_id', provider_id,
                     'region', region,
                     'plan', plan,
                     'protocol', protocol,
                     'base_url', base_url,
                     'route_origin', route_origin,
                     'auth_endpoint', auth_endpoint,
                     'models_endpoint', models_endpoint,
                     'models_unauthenticated', models_unauthenticated,
                     'supported', supported
                 )
                 FROM credentialroute WHERE id = $1",
            )
            .bind(route_id)
            .fetch_optional(&self.pool)
            .await?;
        }
        if let (Some(credential_id), Some(route_id)) =
            (finding.credential_id, finding.credential_route_id)
        {
            finding.verification_evidence = sqlx::query_scalar::<_, Value>(
                "SELECT jsonb_build_object(
                     'id', id,
                     'cache_key', cache_key,
                     'method', method,
                     'endpoint', endpoint,
                     'http_status', http_status,
                     'latency_ms', latency_ms,
                     'auth_status', auth_status,
                     'capability_status', capability_status,
                     'quota_status', quota_status,
                     'attempts', attempts_json,
                     'error', error_redacted,
                     'checked_at', checked_at,
                     'expires_at', expires_at
                 )
                 FROM verificationevidence
                 WHERE credential_id = $1 AND route_id = $2
                 ORDER BY id DESC
                 LIMIT 1",
            )
            .bind(credential_id)
            .bind(route_id)
            .fetch_optional(&self.pool)
            .await?;
        }
        Ok(Some(finding))
    }

    async fn credential_key_ciphertext(&self, credential_id: i64) -> StoreResult<Option<String>> {
        let row = sqlx::query_scalar::<_, String>(
            "SELECT raw_key_encrypted FROM credential WHERE id = $1",
        )
        .bind(credential_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.filter(|value| !value.is_empty()))
    }

    async fn findings_by_ids(&self, ids: &[i64]) -> StoreResult<Vec<FindingRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT t.* FROM (SELECT {FINDING_SELECT}, {VALIDATION_SELECT}, \
             count(*) OVER (PARTITION BY f.provider, f.fingerprint) AS occurrence_count, \
             1 AS occurrence_rank, 0 AS ord_validity, 0 AS ord_quota, 0::float8 AS ord_numeric \
             FROM finding f LEFT JOIN scanrun r ON r.id = f.run_id \
             {LATEST_VALIDATION_JOIN} WHERE f.id = ANY($1)) t ORDER BY t.id"
        );
        let rows = sqlx::query(&sql).bind(ids).fetch_all(&self.pool).await?;
        Ok(rows.iter().map(finding_row).collect())
    }

    async fn update_finding_states(&self, ids: &[i64], state: &str) -> StoreResult<i64> {
        if ids.is_empty() {
            return Ok(0);
        }
        let updated = sqlx::query("UPDATE finding SET state = $2 WHERE id = ANY($1)")
            .bind(ids)
            .bind(state)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(i64::try_from(updated).unwrap_or(i64::MAX))
    }

    async fn export_findings(&self, filter: &FindingFilter) -> StoreResult<Vec<FindingRow>> {
        let (validity, quota_rank, numeric) = finding_sort_exprs(FindingSort::Newest);
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "SELECT t.* FROM (SELECT {FINDING_SELECT}, {VALIDATION_SELECT}, \
             count(*) OVER (PARTITION BY f.provider, f.fingerprint) AS occurrence_count, \
             1 AS occurrence_rank, {validity} AS ord_validity, {quota_rank} AS ord_quota, \
             {numeric} AS ord_numeric \
             FROM finding f JOIN scanrun r ON r.id = f.run_id {LATEST_VALIDATION_JOIN}"
        ));
        push_finding_filters(&mut query, filter)?;
        query.push(") t ORDER BY t.created_at DESC, t.id DESC");
        let rows = query.build().fetch_all(&self.pool).await?;
        Ok(rows.iter().map(finding_row).collect())
    }

    async fn apply_validation(&self, write: &ValidationWrite) -> StoreResult<ValidationRow> {
        use crate::evidence::{
            RouteEvidenceRecord, persist_route_evidence_in_tx, upsert_credential,
        };
        let mut transaction = self.pool.begin().await?;
        let credential = upsert_credential(
            &mut transaction,
            &write.family,
            &write.fingerprint,
            &write.provider,
            &write.provider,
            None,
        )
        .await?;

        let mut route = crate::evidence::RouteEvidence::new(&write.provider);
        route.auth_status = write
            .auth_status
            .parse()
            .unwrap_or(crate::evidence::AuthStatus::Unchecked);
        route.capability_status = write
            .capability_status
            .parse()
            .unwrap_or(crate::evidence::CapabilityStatus::Unproven);
        route.quota_status = write
            .quota_status
            .parse()
            .unwrap_or(crate::evidence::QuotaStatus::NotApplicable);
        route.checked = true;
        route.unprobed_routes = usize::try_from(write.unprobed_routes).unwrap_or(usize::MAX);
        route.attempts = serde_json::from_value(write.attempts.clone()).unwrap_or_default();
        route.auth_protected = true;

        let mut record = RouteEvidenceRecord::new(write.method.clone(), route);
        record.endpoint.clone_from(&write.endpoint);
        record.http_status = u16::try_from(write.http_status).unwrap_or_default();
        record.latency_ms = write.latency_ms;
        record.quota_limit.clone_from(&write.quota_limit);
        record.quota_used.clone_from(&write.quota_used);
        record.quota_remaining.clone_from(&write.quota_remaining);
        record.quota_kind.clone_from(&write.quota_kind);
        record.quota_raw.clone_from(&write.quota_raw);
        record.error.clone_from(&write.error);
        record.checked_at = Some(write.checked_at);
        let (route_id, cache_key, _) = persist_route_evidence_in_tx(
            &mut transaction,
            &credential,
            &write.route,
            &record,
            Some(&write.options),
        )
        .await?;

        sqlx::query(
            "INSERT INTO validationrecord
                 (run_id, finding_id, provider, credential_id, route_id, cache_key,
                  status, auth_status, capability_status, method, http_status, endpoint,
                  latency_ms, quota_limit, quota_used, quota_remaining, quota_status,
                  quota_kind, quota_raw, attempts_json, error, checked_at, unprobed_routes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                     $14, $15, $16, $17, $18, $19, $20, $21, $22, $23)
             ON CONFLICT (finding_id) DO UPDATE SET
                 run_id = EXCLUDED.run_id,
                 provider = EXCLUDED.provider,
                 credential_id = EXCLUDED.credential_id,
                 route_id = EXCLUDED.route_id,
                 cache_key = EXCLUDED.cache_key,
                 status = EXCLUDED.status,
                 auth_status = EXCLUDED.auth_status,
                 capability_status = EXCLUDED.capability_status,
                 method = EXCLUDED.method,
                 http_status = EXCLUDED.http_status,
                 endpoint = EXCLUDED.endpoint,
                 latency_ms = EXCLUDED.latency_ms,
                 quota_limit = EXCLUDED.quota_limit,
                 quota_used = EXCLUDED.quota_used,
                 quota_remaining = EXCLUDED.quota_remaining,
                 quota_status = EXCLUDED.quota_status,
                 quota_kind = EXCLUDED.quota_kind,
                 quota_raw = EXCLUDED.quota_raw,
                 attempts_json = EXCLUDED.attempts_json,
                 error = EXCLUDED.error,
                 checked_at = EXCLUDED.checked_at,
                 unprobed_routes = EXCLUDED.unprobed_routes",
        )
        .bind(&write.run_id)
        .bind(write.finding_id)
        .bind(&write.provider)
        .bind(credential.id)
        .bind(route_id)
        .bind(&cache_key)
        .bind(&write.status)
        .bind(&write.auth_status)
        .bind(&write.capability_status)
        .bind(&write.method)
        .bind(write.http_status)
        .bind(&write.endpoint)
        .bind(write.latency_ms)
        .bind(&write.quota_limit)
        .bind(&write.quota_used)
        .bind(&write.quota_remaining)
        .bind(&write.quota_status)
        .bind(&write.quota_kind)
        .bind(&write.quota_raw)
        .bind(&write.attempts)
        .bind(&write.error)
        .bind(write.checked_at)
        .bind(i32::try_from(write.unprobed_routes).unwrap_or(i32::MAX))
        .execute(&mut *transaction)
        .await?;

        let mut promote = String::from(
            "UPDATE finding AS f SET validation_status = $2, \
             validation_method = $3, quota_status = $4, quota_kind = $5, quota_raw = $6, \
             credential_id = $7, credential_route_id = $8",
        );
        if write.status == "VALID" {
            promote.push_str(", status = CASE WHEN f.status IN ('");
            promote.push_str(&FAKE_STATUSES.join("', '"));
            promote.push_str("') THEN 'UNVERIFIED' ELSE f.status END");
        }
        promote.push_str(
            " FROM validationrecord AS v \
             WHERE f.id = $1 AND v.run_id = f.run_id AND v.finding_id = f.id",
        );
        sqlx::query(&promote)
            .bind(write.finding_id)
            .bind(&write.status)
            .bind(&write.method)
            .bind(&write.quota_status)
            .bind(&write.quota_kind)
            .bind(&write.quota_raw)
            .bind(credential.id)
            .bind(route_id)
            .execute(&mut *transaction)
            .await?;

        transaction.commit().await?;

        let row = sqlx::query(
            "SELECT id, run_id, finding_id, provider, credential_id, route_id, cache_key, \
             status, auth_status, capability_status, method, http_status, endpoint, \
             latency_ms, quota_limit, quota_used, quota_remaining, quota_status, quota_kind, \
             quota_raw, attempts_json, error, checked_at, unprobed_routes \
             FROM validationrecord WHERE run_id = $1 AND finding_id = $2",
        )
        .bind(&write.run_id)
        .bind(write.finding_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(sqlx::Error::RowNotFound)?;
        Ok(validation_row(&row))
    }

    async fn list_repositories(&self, filter: &RepositoryFilter) -> StoreResult<RepositoryPage> {
        let mut count = QueryBuilder::<Postgres>::new("SELECT count(*) FROM repository");
        push_repository_filters(&mut count, filter);
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;
        let mut page = QueryBuilder::<Postgres>::new(
            "SELECT id, repo_id, full_name, created_at, first_seen_at, stars, forks, fork, source, \
             last_seen_run_id, metadata_json FROM repository",
        );
        push_repository_filters(&mut page, filter);
        page.push(" ORDER BY first_seen_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(filter.page_size))
            .push(" OFFSET ")
            .push_bind(i64::from(filter.page.saturating_sub(1)) * i64::from(filter.page_size));
        let rows = page.build().fetch_all(&self.pool).await?;
        Ok(RepositoryPage {
            items: rows.iter().map(repository_row).collect(),
            total,
        })
    }

    async fn repository_source_counts(&self) -> StoreResult<Vec<NameCount>> {
        let rows = sqlx::query(
            "SELECT COALESCE(NULLIF(source, ''), 'unknown') AS name, count(*) AS count \
             FROM repository GROUP BY source",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(name_counts(&rows))
    }

    async fn repository_total(&self) -> StoreResult<i64> {
        Ok(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM repository")
                .fetch_one(&self.pool)
                .await?,
        )
    }

    async fn list_keywords(&self, filter: &KeywordFilter) -> StoreResult<KeywordPage> {
        let mut count = QueryBuilder::<Postgres>::new("SELECT count(*) FROM keywordstat");
        push_keyword_filters(&mut count, filter);
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;
        let mut page = QueryBuilder::<Postgres>::new(
            "SELECT id, run_id, query, score, runs, hits, scans, survivors, validated, valid, \
             invalid, unverifiable, validation_done, failure_timeouts, family_key, \
             high_value, cooldown, last_hit, recent_json FROM keywordstat",
        );
        push_keyword_filters(&mut page, filter);
        page.push(" ORDER BY score DESC, id DESC LIMIT ")
            .push_bind(i64::from(filter.page_size))
            .push(" OFFSET ")
            .push_bind(i64::from(filter.page.saturating_sub(1)) * i64::from(filter.page_size));
        let rows = page.build().fetch_all(&self.pool).await?;
        Ok(KeywordPage {
            items: rows.iter().map(keyword_row).collect(),
            total,
        })
    }

    async fn list_validations(&self, filter: &ValidationFilter) -> StoreResult<ValidationPage> {
        let (validity, quota_rank, numeric) = validation_sort_exprs(filter.sort);
        let mut count = QueryBuilder::<Postgres>::new(
            "SELECT count(*) FROM validationrecord v LEFT JOIN finding f ON f.id = v.finding_id",
        );
        push_validation_filters(&mut count, filter);
        let total: i64 = if filter.dedupe == FindingDedupe::Key {
            let mut distinct = QueryBuilder::<Postgres>::new(
                "SELECT count(*) FROM (SELECT DISTINCT v.provider, \
                 COALESCE(NULLIF(f.fingerprint, ''), 'finding:' || COALESCE(v.finding_id::text, 'None')) \
                 AS key FROM validationrecord v LEFT JOIN finding f ON f.id = v.finding_id",
            );
            push_validation_filters(&mut distinct, filter);
            distinct
                .push(") d")
                .build_query_scalar::<i64>()
                .fetch_one(&self.pool)
                .await?
        } else {
            count
                .build_query_scalar::<i64>()
                .fetch_one(&self.pool)
                .await?
        };

        let partition = "v.provider, COALESCE(NULLIF(f.fingerprint, ''), \
                         'finding:' || COALESCE(v.finding_id::text, 'None'))";
        let mut page = QueryBuilder::<Postgres>::new(format!(
            "SELECT t.* FROM (SELECT v.id, v.run_id, v.finding_id, v.provider, v.credential_id, \
             v.route_id, v.cache_key, v.status, v.auth_status, v.capability_status, v.method, \
             v.http_status, v.endpoint, v.latency_ms, v.quota_limit, v.quota_used, \
             v.quota_remaining, v.quota_status, v.quota_kind, v.quota_raw, v.attempts_json, \
             v.error, v.checked_at, v.unprobed_routes, \
             COALESCE(f.fingerprint, '') AS fingerprint, \
             count(*) OVER (PARTITION BY {partition}) AS occurrence_count, \
             row_number() OVER (PARTITION BY {partition} ORDER BY \
                 {validity}, {quota_rank}, {numeric}, v.id DESC) AS occurrence_rank, \
             {validity} AS ord_validity, {quota_rank} AS ord_quota, {numeric} AS ord_numeric \
             FROM validationrecord v LEFT JOIN finding f ON f.id = v.finding_id"
        ));
        push_validation_filters(&mut page, filter);
        page.push(") t");
        if filter.dedupe == FindingDedupe::Key {
            page.push(" WHERE t.occurrence_rank = 1");
        } else {
            page.push(" WHERE true");
        }
        page.push(" ORDER BY t.ord_validity, t.ord_quota, t.ord_numeric, t.id DESC");
        page.push(" LIMIT ")
            .push_bind(i64::from(filter.page_size))
            .push(" OFFSET ")
            .push_bind(i64::from(filter.page.saturating_sub(1)) * i64::from(filter.page_size));
        let rows = page.build().fetch_all(&self.pool).await?;
        let items = rows
            .iter()
            .map(|row| {
                use sqlx::Row as _;
                ValidationListItem {
                    validation: validation_row(row),
                    fingerprint: row.try_get("fingerprint").unwrap_or_default(),
                    occurrence_count: row.try_get("occurrence_count").unwrap_or(1),
                }
            })
            .collect();
        Ok(ValidationPage { items, total })
    }

    async fn list_audits(&self, filter: &AuditFilter) -> StoreResult<AuditPage> {
        let mut count = QueryBuilder::<Postgres>::new("SELECT count(*) FROM auditlog");
        push_audit_filters(&mut count, filter);
        let total: i64 = count.build_query_scalar().fetch_one(&self.pool).await?;
        let mut page = QueryBuilder::<Postgres>::new(
            "SELECT id, action, target, ip, user_agent, payload_json, created_at FROM auditlog",
        );
        push_audit_filters(&mut page, filter);
        page.push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(i64::from(filter.page_size))
            .push(" OFFSET ")
            .push_bind(i64::from(filter.page.saturating_sub(1)) * i64::from(filter.page_size));
        let rows = page.build().fetch_all(&self.pool).await?;
        Ok(AuditPage {
            items: rows
                .iter()
                .map(|row| {
                    use sqlx::Row as _;
                    AuditRow {
                        id: row.get("id"),
                        action: row.get("action"),
                        target: row.get("target"),
                        ip: row.get("ip"),
                        user_agent: row.get("user_agent"),
                        payload: row
                            .try_get::<Value, _>("payload_json")
                            .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
                        created_at: row.get("created_at"),
                    }
                })
                .collect(),
            total,
        })
    }

    async fn dashboard_summary(&self) -> StoreResult<DashboardSummary> {
        // One statement: `count(*) FILTER` for the run tallies plus scalar
        // subqueries for the other tables and the newest coverage payload.
        let row = sqlx::query(
            "SELECT
                count(*) FILTER (WHERE status <> 'deleted') AS runs_total,
                count(*) FILTER (WHERE status IN ('queued', 'running', 'stopping')) AS active_runs,
                (SELECT count(*) FROM finding) AS findings_total,
                (SELECT count(*) FROM finding WHERE status = 'UNVERIFIED') AS survivors,
                (SELECT count(*) FROM validationrecord
                    WHERE status IN ('VALID', 'VALID_LIMITED')) AS valid,
                (SELECT count(*) FROM repository) AS repositories_total,
                (SELECT count(*) FROM validationrecord) AS validations_total,
                (SELECT summary_json -> 'coverage' FROM scanrun
                    WHERE status <> 'deleted' ORDER BY created_at DESC, id DESC LIMIT 1) AS coverage
             FROM scanrun",
        )
        .fetch_one(&self.pool)
        .await?;
        use sqlx::Row as _;
        let mut grouped = sqlx::query(
            "SELECT 'provider' AS kind, COALESCE(NULLIF(provider, ''), 'unknown') AS name, \
                 count(*) AS count FROM finding GROUP BY provider
             UNION ALL
             SELECT 'status' AS kind, COALESCE(NULLIF(status, ''), 'unknown') AS name, \
                 count(*) AS count FROM finding GROUP BY status",
        )
        .fetch_all(&self.pool)
        .await?;
        let mut by_provider = Vec::new();
        let mut by_status = Vec::new();
        for row_group in &grouped {
            let kind: String = row_group.get("kind");
            let entry = NameCount {
                name: row_group.get("name"),
                count: row_group.get("count"),
            };
            if kind == "provider" {
                by_provider.push(entry);
            } else {
                by_status.push(entry);
            }
        }
        sort_counts(&mut by_provider);
        by_provider.truncate(12);
        sort_counts(&mut by_status);
        grouped.clear();
        Ok(DashboardSummary {
            runs_total: row.get("runs_total"),
            active_runs: row.get("active_runs"),
            findings_total: row.get("findings_total"),
            survivors: row.get("survivors"),
            valid: row.get("valid"),
            repositories_total: row.get("repositories_total"),
            validations_total: row.get("validations_total"),
            coverage: row
                .try_get("coverage")
                .unwrap_or(Value::Object(serde_json::Map::new())),
            by_provider,
            by_status,
        })
    }

    async fn finding_timeseries(&self, start: DateTime<Utc>) -> StoreResult<Vec<NameCount>> {
        let rows = sqlx::query(
            "SELECT to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD') AS name, \
             count(*) AS count FROM finding WHERE created_at >= $1 GROUP BY 1",
        )
        .bind(start)
        .fetch_all(&self.pool)
        .await?;
        Ok(name_counts(&rows))
    }

    async fn latest_run(&self, kind: LatestRun) -> StoreResult<Option<RunRecord>> {
        let sql = match kind {
            LatestRun::Active => format!(
                "SELECT {RUN_COLUMNS} FROM scanrun \
                 WHERE status IN ('queued', 'running', 'stopping') \
                 ORDER BY created_at DESC, id DESC LIMIT 1"
            ),
            LatestRun::Completed => format!(
                "SELECT {RUN_COLUMNS} FROM scanrun \
                 WHERE status IN ('completed', 'partial') \
                 ORDER BY finished_at DESC, created_at DESC, id DESC LIMIT 1"
            ),
            LatestRun::Any => format!(
                "SELECT {RUN_COLUMNS} FROM scanrun WHERE status <> 'deleted' \
                 ORDER BY created_at DESC, id DESC LIMIT 1"
            ),
        };
        let row = sqlx::query_as::<_, RunRow>(&sql)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row.map(RunRecord::from))
    }

    async fn run_events(&self, run_id: &str) -> StoreResult<Vec<(String, Value)>> {
        let rows =
            sqlx::query("SELECT event, payload_json FROM runevent WHERE run_id = $1 ORDER BY id")
                .bind(run_id)
                .fetch_all(&self.pool)
                .await?;
        use sqlx::Row as _;
        Ok(rows
            .iter()
            .map(|row| {
                (
                    row.get::<String, _>("event"),
                    row.try_get::<Value, _>("payload_json")
                        .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
                )
            })
            .collect())
    }
}

fn push_repository_filters(query: &mut QueryBuilder<'_, Postgres>, filter: &RepositoryFilter) {
    query.push(" WHERE true");
    if let Some(q) = &filter.q {
        query
            .push(" AND full_name ILIKE ")
            .push_bind(format!("%{q}%"));
    }
    if let Some(source) = &filter.source {
        query.push(" AND source = ").push_bind(source.clone());
    }
}

fn push_keyword_filters(query: &mut QueryBuilder<'_, Postgres>, filter: &KeywordFilter) {
    query.push(" WHERE true");
    if let Some(run_id) = &filter.run_id {
        query.push(" AND run_id = ").push_bind(run_id.clone());
    }
    if let Some(q) = &filter.q {
        query.push(" AND query ILIKE ").push_bind(format!("%{q}%"));
    }
}

fn push_validation_filters(query: &mut QueryBuilder<'_, Postgres>, filter: &ValidationFilter) {
    query.push(" WHERE true");
    if let Some(run_id) = &filter.run_id {
        query.push(" AND v.run_id = ").push_bind(run_id.clone());
    }
    if let Some(finding_id) = filter.finding_id {
        query.push(" AND v.finding_id = ").push_bind(finding_id);
    }
    if let Some(provider) = &filter.provider {
        query.push(" AND v.provider = ").push_bind(provider.clone());
    }
    if let Some(status) = &filter.status {
        query.push(" AND v.status = ").push_bind(status.clone());
    }
    if let Some(display_status) = &filter.display_status {
        query
            .push(" AND ")
            .push(VALIDATION_DISPLAY_STATUS_SQL)
            .push(" = ")
            .push_bind(display_status.clone());
    }
    if let Some(method) = &filter.method {
        query.push(" AND v.method = ").push_bind(method.clone());
    }
    if let Some(quota_status) = &filter.quota_status {
        query
            .push(" AND v.quota_status = ")
            .push_bind(quota_status.clone());
    }
    if let Some(q) = &filter.q {
        let pattern = format!("%{q}%");
        query
            .push(" AND (v.endpoint ILIKE ")
            .push_bind(pattern.clone());
        query.push(" OR v.error ILIKE ").push_bind(pattern.clone());
        query.push(" OR v.provider ILIKE ").push_bind(pattern);
        query.push(")");
    }
}

fn push_audit_filters(query: &mut QueryBuilder<'_, Postgres>, filter: &AuditFilter) {
    query.push(" WHERE true");
    if let Some(action) = &filter.action {
        query.push(" AND action = ").push_bind(action.clone());
    }
    if let Some(target) = &filter.target {
        query
            .push(" AND target ILIKE ")
            .push_bind(format!("%{target}%"));
    }
    if let Some(q) = &filter.q {
        let pattern = format!("%{q}%");
        query.push(" AND (target ILIKE ").push_bind(pattern.clone());
        query.push(" OR ip ILIKE ").push_bind(pattern.clone());
        query.push(" OR user_agent ILIKE ").push_bind(pattern);
        query.push(")");
    }
}

fn repository_row(row: &sqlx::postgres::PgRow) -> RepositoryRow {
    use sqlx::Row as _;
    RepositoryRow {
        id: row.get("id"),
        repo_id: row.try_get("repo_id").ok().flatten(),
        full_name: row.get("full_name"),
        created_at: row.get("created_at"),
        first_seen_at: row.get("first_seen_at"),
        stars: row.get("stars"),
        forks: row.get("forks"),
        fork: row.get("fork"),
        source: row.get("source"),
        last_seen_run_id: row.get("last_seen_run_id"),
        metadata: row
            .try_get::<Value, _>("metadata_json")
            .unwrap_or_else(|_| Value::Object(serde_json::Map::new())),
    }
}

fn keyword_row(row: &sqlx::postgres::PgRow) -> KeywordRow {
    use sqlx::Row as _;
    KeywordRow {
        id: row.get("id"),
        run_id: row.get("run_id"),
        query: row.get("query"),
        score: row.get("score"),
        runs: row.get("runs"),
        hits: row.get("hits"),
        scans: row.get("scans"),
        survivors: row.get("survivors"),
        validated: row.get("validated"),
        valid: row.get("valid"),
        invalid: row.get("invalid"),
        unverifiable: row.get("unverifiable"),
        validation_done: row.get("validation_done"),
        failure_timeouts: row.get("failure_timeouts"),
        family_key: row.get("family_key"),
        high_value: row.get("high_value"),
        cooldown: row.get("cooldown"),
        last_hit: row.get("last_hit"),
        recent: row
            .try_get::<Value, _>("recent_json")
            .unwrap_or_else(|_| Value::Array(Vec::new())),
    }
}

fn name_counts(rows: &[sqlx::postgres::PgRow]) -> Vec<NameCount> {
    use sqlx::Row as _;
    rows.iter()
        .map(|row| NameCount {
            name: row.get("name"),
            count: row.get("count"),
        })
        .collect()
}

/// Sort `{name, count}` pairs by descending count then ascending name.
pub fn sort_counts(counts: &mut [NameCount]) {
    counts.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.name.cmp(&right.name))
    });
}
