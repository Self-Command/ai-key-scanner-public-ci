//! SQLite repository state used by resume, retry and cross-run deduplication.
//!
//! [`StateStore`] preserves the 0.3.0 `state.py` prefix of the `repos` table
//! and appends Rust-only scan-version columns, so an existing `--state-db` is
//! migrated in place and remains readable by the Python tool.
//!
//! # Behaviour carried over from 0.3.0
//!
//! * [`StateStore::open`] creates the parent directory, enables WAL,
//!   `synchronous=NORMAL` and a 30 s busy timeout, then resets every
//!   `scanning` row to `discovered` with [`RECOVERED_ERROR`]. Without that
//!   reset a crashed process would hide the repository from discovery forever.
//! * Repository names are stored lowercased and every lookup lowercases its
//!   argument.
//! * [`StateStore::add_repo`] is an upsert that refreshes the discovery
//!   metadata but never rewrites `status` or `discovered_at`, so re-discovering
//!   a repository cannot clobber the progress of a running scan.
//! * [`StateStore::mark_done`] writes `failed` only when the error is
//!   non-empty (Python truthiness), and keeps at most 1000 characters of it.
//! * [`StateStore::pending_repos`] returns `discovered` and `scanning` rows and
//!   optionally `failed` ones, ordered by `discovered_at, full_name`.
//!
//! # Deliberate API differences
//!
//! * [`StateStore::pending_repos`] takes `Option<usize>` instead of Python's
//!   `limit=0` sentinel: `None` is unlimited, `Some(0)` returns no rows.
//! * [`StateStore::mark_done`] takes a [`ScanOutcome`] instead of
//!   `(RepoInfo, RepoScanResult)` and receives the detector explicitly instead
//!   of reading it from repository metadata at write time.
//! * [`StateStore::close`] consumes the store because SQLite can only report
//!   close errors once the connection is owned.
//!
//! All access is serialized through an internal `Mutex<Connection>`, which
//! makes `StateStore` `Send + Sync`. Every fallible operation returns
//! [`Result`]; no method panics.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use akc_core::format_rfc3339;
use akc_core::models::{RepoInfo, RepoStatus, ScanMode};
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;

/// How long SQLite waits for a competing writer before failing with `busy`.
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

/// Error written to a row that [`StateStore::open`] recovers from `scanning`.
pub const RECOVERED_ERROR: &str = "interrupted scan recovered for retry";

/// Maximum number of characters kept from a scan error (0.3.0 slices at 1000).
const MAX_ERROR_CHARS: usize = 1000;

/// Schema of the `repos` table.
///
/// The first fourteen columns are the 0.3.0 contract. The appended columns
/// persist mode-specific completion and the Gitee update identity used by
/// [`StateStore::should_scan`]; `open` adds them to older databases.
const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS repos (
    full_name TEXT PRIMARY KEY,
    created_at TEXT NOT NULL DEFAULT '',
    stars INTEGER NOT NULL DEFAULT 0,
    forks INTEGER NOT NULL DEFAULT 0,
    source TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'discovered',
    error TEXT NOT NULL DEFAULT '',
    discovered_at TEXT NOT NULL DEFAULT '',
    started_at TEXT NOT NULL DEFAULT '',
    completed_at TEXT NOT NULL DEFAULT '',
    duration_s REAL NOT NULL DEFAULT 0,
    files_total INTEGER NOT NULL DEFAULT 0,
    files_scanned INTEGER NOT NULL DEFAULT 0,
    detector TEXT NOT NULL DEFAULT '',
    pushed_at TEXT NOT NULL DEFAULT '',
    updated_at TEXT NOT NULL DEFAULT '',
    repo_version TEXT NOT NULL DEFAULT '',
    head_scanned INTEGER NOT NULL DEFAULT 0,
    history_scanned INTEGER NOT NULL DEFAULT 0,
    head_version TEXT NOT NULL DEFAULT '',
    history_version TEXT NOT NULL DEFAULT '',
    failure_kind TEXT NOT NULL DEFAULT '',
    retryable INTEGER NOT NULL DEFAULT 0
)";

const ADD_REPO_SQL: &str = "
INSERT INTO repos
    (full_name, created_at, stars, forks, source, status, discovered_at,
     pushed_at, updated_at, repo_version)
VALUES (?1, ?2, ?3, ?4, ?5, 'discovered', ?6, ?7, ?8, ?9)
ON CONFLICT(full_name) DO UPDATE SET
    created_at = excluded.created_at,
    stars = excluded.stars,
    forks = excluded.forks,
    source = excluded.source,
    pushed_at = CASE WHEN excluded.pushed_at = '' THEN repos.pushed_at
                     ELSE excluded.pushed_at END,
    updated_at = CASE WHEN excluded.updated_at = '' THEN repos.updated_at
                      ELSE excluded.updated_at END,
    repo_version = CASE WHEN excluded.repo_version = '' THEN repos.repo_version
                        ELSE excluded.repo_version END";

const MARK_STARTED_SQL: &str = "
INSERT INTO repos(full_name, status, started_at)
VALUES (?1, 'scanning', ?2)
ON CONFLICT(full_name) DO UPDATE SET
    status = 'scanning',
    started_at = excluded.started_at";

const MARK_DONE_SQL: &str = "
UPDATE repos SET
    status = ?1,
    error = ?2,
    completed_at = ?3,
    duration_s = ?4,
    files_total = ?5,
    files_scanned = ?6,
    detector = ?7,
    failure_kind = ?8,
    retryable = ?9,
    head_scanned = CASE WHEN ?10 AND ?11 = 'head' THEN 1 ELSE head_scanned END,
    head_version = CASE WHEN ?10 AND ?11 = 'head' THEN ?12 ELSE head_version END,
    history_scanned = CASE WHEN ?10 AND ?11 = 'full-history' THEN 1 ELSE history_scanned END,
    history_version = CASE WHEN ?10 AND ?11 = 'full-history' THEN ?12 ELSE history_version END
WHERE full_name = ?13";

const STATUS_SQL: &str = "SELECT status FROM repos WHERE full_name = ?1";

const PENDING_SQL: &str = "
SELECT full_name, created_at, stars, forks, status
FROM repos
WHERE status IN ('discovered', 'scanning')
   OR (status = 'failed' AND (retryable = 1 OR ?1))
ORDER BY discovered_at, full_name
LIMIT ?2";

const COUNTS_SQL: &str = "SELECT status, COUNT(*) FROM repos GROUP BY status";

const ADDED_COLUMNS: &[(&str, &str)] = &[
    ("pushed_at", "TEXT NOT NULL DEFAULT ''"),
    ("updated_at", "TEXT NOT NULL DEFAULT ''"),
    ("repo_version", "TEXT NOT NULL DEFAULT ''"),
    ("head_scanned", "INTEGER NOT NULL DEFAULT 0"),
    ("history_scanned", "INTEGER NOT NULL DEFAULT 0"),
    ("head_version", "TEXT NOT NULL DEFAULT ''"),
    ("history_version", "TEXT NOT NULL DEFAULT ''"),
    ("failure_kind", "TEXT NOT NULL DEFAULT ''"),
    ("retryable", "INTEGER NOT NULL DEFAULT 0"),
];

/// Errors returned by [`StateStore`].
#[derive(Debug, Error)]
pub enum StoreError {
    /// SQLite rejected the operation, or the database is busy/locked.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The state database's parent directory could not be created.
    #[error("failed to create state database directory {path}: {source}")]
    CreateDir {
        /// Directory that could not be created.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: std::io::Error,
    },

    /// A previous panic poisoned the connection mutex.
    #[error("state store lock was poisoned by a panicking thread")]
    Poisoned,
}

/// Result type used by [`StateStore`].
pub type Result<T> = std::result::Result<T, StoreError>;

/// Per-status repository counters, the typed form of 0.3.0's `counts()`.
///
/// `total` counts every row, including rows whose `status` is not one of the
/// four lifecycle values (those land in `other`). `finished` is `done +
/// failed`, the value the pipeline uses to report progress.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Repositories discovered but not yet scanned.
    pub discovered: u64,
    /// Repositories currently owned by a scanner.
    pub scanning: u64,
    /// Repositories that completed successfully.
    pub done: u64,
    /// Repositories that failed.
    pub failed: u64,
    /// Rows with an unrecognized status.
    pub other: u64,
    /// Every row in the table.
    pub total: u64,
    /// `done + failed`.
    pub finished: u64,
}

/// Outcome of one repository scan, persisted by [`StateStore::mark_done`].
///
/// A `None` or empty [`ScanOutcome::error`] marks the repository `done`; any
/// non-empty error marks it `failed`. This mirrors 0.3.0's truthiness check.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScanOutcome {
    /// Failure reason, if the scan failed.
    pub error: Option<String>,
    /// Wall-clock scan duration in seconds.
    pub duration_s: f64,
    /// Blobs listed for the repository (`blobs_total` in 0.3.0).
    pub files_total: u64,
    /// Blobs actually scanned (`blobs_scanned` in 0.3.0).
    pub files_scanned: u64,
    /// Detector that produced the result (`builtin`, `api`, `kingfisher`, ...).
    pub detector: String,
    /// Mode that produced this result; `None` keeps the legacy row shape.
    pub scan_mode: Option<ScanMode>,
    /// Repository update identity observed while scanning.
    pub repo_version: String,
}

/// The Gitee update identity used for cross-run rescan decisions.
///
/// `pushed_at` changes when code is pushed; `updated_at` is included because
/// some Gitee API responses only advance that field. If both are absent the
/// version is empty, which fails closed: a completed repository is not scanned
/// again without positive evidence of an update.
pub fn repo_version(repo: &RepoInfo) -> String {
    let pushed = repo.pushed_at.trim();
    let updated = repo.updated_at.trim();
    if pushed.is_empty() && updated.is_empty() {
        String::new()
    } else {
        format!("{pushed}\n{updated}")
    }
}

/// SQLite-backed repository state shared by sequential scan runs.
///
/// The type is `Send + Sync`; clone-free sharing across threads works through
/// an `Arc<StateStore>`.
pub struct StateStore {
    path: PathBuf,
    conn: Mutex<Connection>,
}

impl StateStore {
    /// Open (or create) the state database at `path`.
    ///
    /// Creates missing parent directories, configures WAL,
    /// `synchronous=NORMAL` and a 30 s busy timeout, creates the 0.3.0 schema
    /// if needed, and recovers rows left in `scanning` by a previous process.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::CreateDir`] when the parent directory cannot be
    /// created and [`StoreError::Sqlite`] when the database cannot be opened,
    /// configured or migrated.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent).map_err(|source| StoreError::CreateDir {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let conn = Connection::open(&path)?;
        // 0.3.0 used `sqlite3.connect(..., timeout=30)`, which is
        // `PRAGMA busy_timeout=30000`.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA_SQL)?;
        migrate_columns(&conn)?;
        backfill_failure_kinds(&conn)?;

        let recovered = conn.execute(
            "UPDATE repos SET status = ?1, error = ?2 WHERE status = ?3",
            params![
                RepoStatus::Discovered.as_str(),
                RECOVERED_ERROR,
                RepoStatus::Scanning.as_str()
            ],
        )?;
        if recovered > 0 {
            tracing::warn!(
                rows = recovered,
                "reset interrupted repository scans to discovered for retry"
            );
        }
        tracing::debug!(path = %path.display(), "opened scan state database");

        Ok(Self {
            path,
            conn: Mutex::new(conn),
        })
    }

    /// Path of the SQLite database backing this store.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Insert a repository or refresh its discovery metadata.
    ///
    /// The name is lowercased. On conflict only `created_at`, `stars`, `forks`
    /// and `source` are updated: `status` and `discovered_at` are preserved so
    /// that re-discovery never resets a scan that is already in progress.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the upsert fails.
    pub fn add_repo(&self, repo: &RepoInfo) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            ADD_REPO_SQL,
            params![
                repo.full_name.to_lowercase(),
                repo.created_at,
                repo.stars,
                repo.forks,
                repo.source,
                now(),
                repo.pushed_at,
                repo.updated_at,
                repo_version(repo),
            ],
        )?;
        Ok(())
    }

    /// Mark a repository as owned by a scanner (`status='scanning'`).
    ///
    /// Missing rows are created, matching 0.3.0's `INSERT ... ON CONFLICT`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the write fails.
    pub fn mark_started(&self, full_name: &str) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(MARK_STARTED_SQL, params![full_name.to_lowercase(), now()])?;
        Ok(())
    }

    /// Mark a repository as finished and persist the scan outcome.
    ///
    /// A `None` or empty [`ScanOutcome::error`] writes `done`; a non-empty one
    /// writes `failed`. The error text is truncated to 1000 characters and
    /// `completed_at` is stamped with the current UTC time.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the update fails.
    pub fn mark_done(&self, full_name: &str, outcome: &ScanOutcome) -> Result<()> {
        let raw_error = outcome.error.as_deref().unwrap_or("");
        let status = if raw_error.is_empty() {
            RepoStatus::Done
        } else {
            RepoStatus::Failed
        };
        let success = raw_error.is_empty();
        let scan_mode = outcome.scan_mode.map_or("", ScanMode::as_str);
        let error: String = raw_error.chars().take(MAX_ERROR_CHARS).collect();
        let (failure_kind, retryable) = classify_failure(&error);

        let conn = self.connection()?;
        conn.execute(
            MARK_DONE_SQL,
            params![
                status.as_str(),
                error,
                now(),
                outcome.duration_s,
                outcome.files_total,
                outcome.files_scanned,
                outcome.detector,
                failure_kind,
                retryable,
                success,
                scan_mode,
                outcome.repo_version,
                full_name.to_lowercase(),
            ],
        )?;
        Ok(())
    }

    /// Failed repositories that are known terminal and must not be fetched
    /// again unless the caller explicitly asks for `--retry-failed`.
    ///
    /// The index is built before discovery so the expensive repository-detail
    /// request can be skipped for a name the ledger already knows is dead.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the query fails.
    pub fn blocked_failed_names(&self, retry_failed: bool) -> Result<HashSet<String>> {
        if retry_failed {
            return Ok(HashSet::new());
        }
        let conn = self.connection()?;
        let mut stmt =
            conn.prepare("SELECT full_name FROM repos WHERE status = 'failed' AND retryable = 0")?;
        let mut rows = stmt.query([])?;
        let mut names = HashSet::new();
        while let Some(row) = rows.next()? {
            names.insert(row.get::<_, String>(0)?);
        }
        Ok(names)
    }

    /// Repositories that already completed the requested scan scope.
    ///
    /// This is a cheap pre-detail filter. It intentionally mirrors the
    /// conservative Python `has_attempted` behaviour: a completed row is not
    /// hydrated again in the same scope. A later refresh/version check can
    /// still make it eligible; this filter only avoids spending detail requests
    /// on repositories the ledger already knows are covered.
    pub fn covered_names(&self, mode: ScanMode) -> Result<HashSet<String>> {
        let conn = self.connection()?;
        let sql = match mode {
            ScanMode::FullHistory => "SELECT full_name FROM repos WHERE history_scanned = 1",
            ScanMode::Head => {
                "SELECT full_name FROM repos WHERE head_scanned = 1 OR history_scanned = 1"
            }
        };
        let mut stmt = conn.prepare(sql)?;
        let mut rows = stmt.query([])?;
        let mut names = HashSet::new();
        while let Some(row) = rows.next()? {
            names.insert(row.get::<_, String>(0)?.to_lowercase());
        }
        Ok(names)
    }

    /// The stored status of `full_name`, or `""` when the repository is
    /// unknown (0.3.0's sentinel).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the query fails.
    pub fn status(&self, full_name: &str) -> Result<String> {
        let conn = self.connection()?;
        let status = conn
            .query_row(STATUS_SQL, params![full_name.to_lowercase()], |row| {
                row.get::<_, String>(0)
            })
            .optional()?;
        Ok(status.unwrap_or_default())
    }

    /// Whether `full_name` has already been attempted.
    ///
    /// `done` rows always count as attempted. `failed` rows count unless
    /// `retry_failed` is set. `discovered`, `scanning` and unknown rows do not
    /// count, exactly like 0.3.0's `has_attempted`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the lookup fails.
    pub fn has_attempted(&self, full_name: &str, retry_failed: bool) -> Result<bool> {
        let status = self.status(full_name)?;
        if status == RepoStatus::Done.as_str() {
            Ok(true)
        } else if status == RepoStatus::Failed.as_str() {
            Ok(!retry_failed)
        } else {
            Ok(false)
        }
    }

    /// Whether this repository needs the requested scan mode now.
    ///
    /// Rules:
    /// * an unknown, discovered or scanning row is eligible;
    /// * a failed row follows `retry_failed`;
    /// * a completed HEAD row is eligible for full history at the same
    ///   repository version (HEAD information is a subset of history);
    /// * a completed full-history row is only eligible again when the current
    ///   Gitee `pushed_at`/`updated_at` identity differs;
    /// * a completed HEAD row is only eligible for another HEAD when that
    ///   identity differs.
    pub fn should_scan(&self, repo: &RepoInfo, mode: ScanMode, retry_failed: bool) -> Result<bool> {
        let conn = self.connection()?;
        let row = conn
            .query_row(
                "SELECT status, head_scanned, history_scanned, repo_version,
                        head_version, history_version, retryable
                 FROM repos WHERE full_name = ?1",
                params![repo.full_name.to_lowercase()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)? != 0,
                        row.get::<_, i64>(2)? != 0,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)? != 0,
                    ))
                },
            )
            .optional()?;
        let Some((
            status,
            head_scanned,
            history_scanned,
            stored_version,
            head_version,
            history_version,
            retryable,
        )) = row
        else {
            return Ok(true);
        };
        if status == RepoStatus::Failed.as_str() {
            return Ok(retry_failed || retryable);
        }
        if status != RepoStatus::Done.as_str() {
            return Ok(true);
        }

        let incoming_version = repo_version(repo);
        let current_version = if incoming_version.is_empty() {
            stored_version.clone()
        } else {
            incoming_version
        };
        if history_scanned {
            // Rule 3: a completed full-history scan is terminal for this repo
            // version, regardless of the next requested mode.
            return Ok(history_version != current_version);
        }
        if head_scanned {
            return Ok(match mode {
                // Rule 2: HEAD -> full history is always a scope upgrade.
                ScanMode::FullHistory => true,
                // Rule 1: another HEAD scan requires a repository update.
                ScanMode::Head => head_version != current_version,
            });
        }

        // Rows written before these columns existed are treated conservatively:
        // they are assumed to have completed HEAD, so full history is allowed
        // once while another HEAD is not repeated without an update.
        Ok(match mode {
            ScanMode::FullHistory => true,
            ScanMode::Head => stored_version != current_version,
        })
    }

    /// Repositories that still need a scan, newest work last.
    ///
    /// Rows are ordered by `discovered_at, full_name`. `discovered` and
    /// `scanning` rows are always returned; `failed` rows are included when
    /// `retry_failed` is set. `limit` of `None` means unlimited (0.3.0's
    /// `limit=0`); `Some(0)` returns no rows.
    ///
    /// Returned [`RepoInfo`] values carry only what the table stores: the
    /// canonical Gitee clone URL, `created_at`, `stars`, `forks`, the
    /// `resume` source and a `resume_status` metadata entry, matching 0.3.0.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the query fails.
    pub fn pending_repos(&self, retry_failed: bool, limit: Option<usize>) -> Result<Vec<RepoInfo>> {
        // SQLite treats a negative LIMIT as unlimited.
        let limit = limit.map_or(-1, |limit| i64::try_from(limit).unwrap_or(i64::MAX));

        let conn = self.connection()?;
        let mut stmt = conn.prepare(PENDING_SQL)?;
        let mut rows = stmt.query(params![retry_failed, limit])?;
        let mut repos = Vec::new();
        while let Some(row) = rows.next()? {
            let full_name: String = row.get(0)?;
            let created_at: String = row.get(1)?;
            let stars: u64 = row.get(2)?;
            let forks: u64 = row.get(3)?;
            let status: String = row.get(4)?;

            let mut repo = RepoInfo::new(full_name);
            repo.created_at = created_at;
            repo.stars = stars;
            repo.forks = forks;
            repo.source = "resume".to_owned();
            repo.metadata
                .insert("resume_status".to_owned(), status.into());
            repos.push(repo);
        }
        Ok(repos)
    }

    /// Count repositories by status.
    ///
    /// The result is computed from one `GROUP BY` query, so it is a consistent
    /// snapshot of the table.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the query fails.
    pub fn counts(&self) -> Result<Counts> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(COUNTS_SQL)?;
        let mut rows = stmt.query([])?;
        let mut counts = Counts::default();
        while let Some(row) = rows.next()? {
            let status: String = row.get(0)?;
            let count: u64 = row.get(1)?;
            counts.total += count;
            if status == RepoStatus::Discovered.as_str() {
                counts.discovered = count;
            } else if status == RepoStatus::Scanning.as_str() {
                counts.scanning = count;
            } else if status == RepoStatus::Done.as_str() {
                counts.done = count;
            } else if status == RepoStatus::Failed.as_str() {
                counts.failed = count;
            } else {
                counts.other += count;
            }
        }
        counts.finished = counts.done + counts.failed;
        Ok(counts)
    }

    /// Close the database, reporting any error SQLite raises while doing so.
    ///
    /// Dropping the store closes the connection too; this method exists for
    /// callers that want close errors and an explicit lifecycle (0.3.0's
    /// `close()`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Poisoned`] if a panicking thread poisoned the
    /// connection, or [`StoreError::Sqlite`] if SQLite fails to close it.
    pub fn close(self) -> Result<()> {
        let conn = self.conn.into_inner().map_err(|_| StoreError::Poisoned)?;
        conn.close().map_err(|(_, error)| StoreError::Sqlite(error))
    }

    /// Lock the connection, translating poisoning into an error.
    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| StoreError::Poisoned)
    }
}

impl fmt::Debug for StateStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StateStore")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Add the Rust-only scan-state columns to a pre-existing 0.3.0 database.
fn migrate_columns(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(repos)")?;
    let mut rows = stmt.query([])?;
    let mut existing = std::collections::HashSet::new();
    while let Some(row) = rows.next()? {
        existing.insert(row.get::<_, String>(1)?);
    }
    drop(rows);
    drop(stmt);
    for (name, definition) in ADDED_COLUMNS {
        if existing.contains(*name) {
            continue;
        }
        conn.execute(
            &format!("ALTER TABLE repos ADD COLUMN {name} {definition}"),
            [],
        )?;
    }
    Ok(())
}

fn backfill_failure_kinds(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare(
        "SELECT full_name, error FROM repos WHERE status = 'failed' AND failure_kind = ''",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut updates = Vec::new();
    for row in rows {
        let (full_name, error) = row?;
        let (failure_kind, retryable) = classify_failure(&error);
        if !failure_kind.is_empty() {
            updates.push((full_name, failure_kind, retryable));
        }
    }
    drop(stmt);
    for (full_name, failure_kind, retryable) in updates {
        conn.execute(
            "UPDATE repos SET failure_kind = ?1, retryable = ?2 WHERE full_name = ?3",
            params![failure_kind, retryable, full_name],
        )?;
    }
    Ok(())
}

/// Classify a persisted scan error without changing the user-facing text.
///
/// Only infrastructure failures are retryable. A rate-limit or auth failure is
/// a property of the task's credentials, not of the repository, so it must not
/// become a permanent per-repository dead end.
fn classify_failure(error: &str) -> (&'static str, bool) {
    let text = error.to_ascii_lowercase();
    if text.contains("rate limit")
        || text.contains("too many requests")
        || text.contains("http 429")
    {
        ("rate_limited", true)
    } else if text.contains("http 401")
        || text.contains("http 403")
        || text.contains("authentication failed")
    {
        ("auth", true)
    } else if text.contains("gnutls")
        || text.contains("tls")
        || text.contains("connection reset")
        || text.contains("rpc failed")
        || text.contains("early eof")
        || text.contains("unexpected disconnect")
    {
        ("transport", true)
    } else if text.contains("timed out") {
        ("timeout", false)
    } else {
        ("", false)
    }
}

/// The current UTC instant formatted like Python's `datetime.isoformat()`.
fn now() -> String {
    format_rfc3339(Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_sets_the_required_pragmas() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = StateStore::open(dir.path().join("state.db")).expect("open store");
        let conn = store.connection().expect("lock connection");

        let journal: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("journal_mode");
        assert_eq!(journal, "wal");

        let synchronous: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .expect("synchronous");
        assert_eq!(synchronous, 1, "1 = NORMAL");

        let busy_timeout: i64 = conn
            .pragma_query_value(None, "busy_timeout", |row| row.get(0))
            .expect("busy_timeout");
        assert_eq!(busy_timeout, 30_000);
    }
}
