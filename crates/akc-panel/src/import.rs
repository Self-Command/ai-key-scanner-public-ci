//! 0.3.0 SQLite -> PostgreSQL importer (Task 5.2 / `SPEC.md` 9.3).
//!
//! The 0.3.0 panel stored nine tables in `panel.db` (SQLAlchemy/SQLite).  This
//! importer maps them column by column into the thirteen PostgreSQL tables:
//!
//! * `raw_key_encrypted`, `line_text_encrypted` and every `appsetting` row with
//!   `encrypted = true` are decrypted with the **old** `secret_key` and
//!   re-encrypted with the **new** one (Fernet, `DESIGN.md` 6.2);
//! * every write is an idempotent UPSERT, so a failed import can be re-run;
//! * JSON text columns are parsed (`''` becomes `{}`/`[]`), timestamps are
//!   parsed into `timestamptz`, and the 0.3.0 string timestamps stay text;
//! * the report counts imported/skipped/errored rows per table and never
//!   contains a plaintext secret.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sqlx::PgPool;
use thiserror::Error;

use crate::crypto::Sealer;

/// The nine 0.3.0 panel tables, in dependency order.
pub const LEGACY_TABLES: [&str; 9] = [
    "user",
    "scanrun",
    "runevent",
    "repository",
    "finding",
    "validationrecord",
    "keywordstat",
    "auditlog",
    "appsetting",
];

/// Errors that stop an import before it starts.
#[derive(Debug, Error)]
pub enum ImportError {
    /// The SQLite file could not be opened/read.
    #[error("failed to read the legacy database: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The PostgreSQL URL is unusable.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),

    /// The file does not look like a 0.3.0 panel database.
    #[error("legacy database is missing table {0}")]
    MissingTable(String),
}

/// Counter of one legacy table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableReport {
    /// Table name.
    pub table: String,
    /// Rows written (inserted or updated).
    pub imported: usize,
    /// Rows skipped because a required value was missing.
    pub skipped: usize,
    /// Rows that failed and were left out.
    pub errors: usize,
}

/// Result of one import run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Per-table counters.
    pub tables: Vec<TableReport>,
}

impl ImportReport {
    /// Total imported rows.
    #[must_use]
    pub fn imported(&self) -> usize {
        self.tables.iter().map(|table| table.imported).sum()
    }

    /// Total skipped rows.
    #[must_use]
    pub fn skipped(&self) -> usize {
        self.tables.iter().map(|table| table.skipped).sum()
    }

    /// Total failed rows.
    #[must_use]
    pub fn errors(&self) -> usize {
        self.tables.iter().map(|table| table.errors).sum()
    }

    fn table_mut(&mut self, table: &str) -> &mut TableReport {
        if let Some(index) = self.tables.iter().position(|item| item.table == table) {
            return &mut self.tables[index];
        }
        self.tables.push(TableReport {
            table: table.to_owned(),
            ..TableReport::default()
        });
        let last = self.tables.len() - 1;
        &mut self.tables[last]
    }
}

/// Options of `akc-panel import-legacy`.
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// Path of the 0.3.0 `panel.db`.
    pub source: PathBuf,
    /// 0.3.0 `secret_key` (decrypts the old ciphertexts).
    pub old_secret: String,
    /// Current `secret_key` (encrypts the imported ciphertexts).
    pub new_secret: String,
}

/// One legacy row with column names.
pub type LegacyRow = HashMap<String, Value>;

/// Import every legacy table.
///
/// # Errors
///
/// Returns [`ImportError`] when the SQLite file cannot be read or a table is
/// missing.  Per-row failures are counted in the report instead.
pub async fn import_legacy(
    options: &ImportOptions,
    pool: &PgPool,
) -> Result<ImportReport, ImportError> {
    let connection = open_legacy(&options.source)?;
    let old = Sealer::new(&options.old_secret);
    let new = Sealer::new(&options.new_secret);
    let mut report = ImportReport::default();
    for table in LEGACY_TABLES {
        let rows = read_table(&connection, table)?;
        match table {
            "user" => import_users(pool, &rows, &mut report).await?,
            "scanrun" => import_runs(pool, &rows, &mut report).await?,
            "runevent" => import_events(pool, &rows, &mut report).await?,
            "repository" => import_repositories(pool, &rows, &mut report).await?,
            "finding" => import_findings(pool, &rows, &old, &new, &mut report).await?,
            "validationrecord" => import_validations(pool, &rows, &mut report).await?,
            "keywordstat" => import_keywords(pool, &rows, &mut report).await?,
            "auditlog" => import_audit(pool, &rows, &mut report).await?,
            "appsetting" => import_settings(pool, &rows, &old, &new, &mut report).await?,
            other => {
                return Err(ImportError::MissingTable(other.to_owned()));
            }
        }
    }
    Ok(report)
}

fn open_legacy(path: &Path) -> Result<Connection, ImportError> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(connection)
}

fn read_table(connection: &Connection, table: &str) -> Result<Vec<LegacyRow>, ImportError> {
    let mut statement = connection.prepare(&format!("SELECT * FROM \"{table}\""))?;
    let columns: Vec<String> = statement
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mut rows = statement.query([])?;
    let mut output = Vec::new();
    while let Some(row) = rows.next()? {
        let mut record = LegacyRow::new();
        for (index, name) in columns.iter().enumerate() {
            let value = row.get_ref(index)?;
            let value = match value {
                rusqlite::types::ValueRef::Null => Value::Null,
                rusqlite::types::ValueRef::Integer(number) => json!(number),
                rusqlite::types::ValueRef::Real(number) => json!(number),
                rusqlite::types::ValueRef::Text(text) => {
                    json!(String::from_utf8_lossy(text).into_owned())
                }
                rusqlite::types::ValueRef::Blob(blob) => json!(lossy_base64(blob)),
            };
            record.insert(name.clone(), value);
        }
        output.push(record);
    }
    Ok(output)
}

fn lossy_base64(blob: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(blob)
}

fn text(row: &LegacyRow, key: &str) -> String {
    match row.get(key) {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Number(value)) => value.to_string(),
        Some(Value::Bool(value)) => value.to_string(),
        _ => String::new(),
    }
}

fn number(row: &LegacyRow, key: &str) -> i64 {
    match row.get(key) {
        Some(Value::Number(value)) => value.as_i64().unwrap_or_default(),
        Some(Value::String(value)) => value.trim().parse().unwrap_or_default(),
        Some(Value::Bool(value)) => i64::from(*value),
        _ => 0,
    }
}

fn float(row: &LegacyRow, key: &str) -> f64 {
    match row.get(key) {
        Some(Value::Number(value)) => value.as_f64().unwrap_or_default(),
        Some(Value::String(value)) => value.trim().parse().unwrap_or_default(),
        _ => 0.0,
    }
}

fn boolean(row: &LegacyRow, key: &str) -> bool {
    match row.get(key) {
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_i64().unwrap_or_default() != 0,
        Some(Value::String(value)) => matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        _ => false,
    }
}

fn json_column(row: &LegacyRow, key: &str, fallback: Value) -> Value {
    let raw = text(row, key);
    if raw.trim().is_empty() {
        return fallback;
    }
    serde_json::from_str(&raw).unwrap_or(fallback)
}

/// Parse a 0.3.0 SQLite timestamp (`"2026-12-06 02:22:46.039257"` or RFC 3339).
#[must_use]
pub fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in [
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.from_utc_datetime(&parsed));
        }
        if let Ok(date) = chrono::NaiveDate::parse_from_str(value, format)
            && let Some(parsed) = date.and_hms_opt(0, 0, 0)
        {
            return Some(Utc.from_utc_datetime(&parsed));
        }
    }
    None
}

fn timestamp(row: &LegacyRow, key: &str) -> Option<DateTime<Utc>> {
    parse_timestamp(&text(row, key))
}

async fn import_users(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let username = text(row, "username");
        if username.is_empty() {
            report.table_mut("user").skipped += 1;
            continue;
        }
        sqlx::query(
            "INSERT INTO \"user\" (username, password_hash, created_at, last_login_at)
             VALUES ($1, $2, COALESCE($3, now()), $4)
             ON CONFLICT (username) DO UPDATE SET
                 password_hash = EXCLUDED.password_hash,
                 last_login_at = COALESCE(EXCLUDED.last_login_at, \"user\".last_login_at)",
        )
        .bind(&username)
        .bind(text(row, "password_hash"))
        .bind(timestamp(row, "created_at"))
        .bind(timestamp(row, "last_login_at"))
        .execute(pool)
        .await?;
        report.table_mut("user").imported += 1;
    }
    Ok(())
}

async fn import_runs(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let id = text(row, "id");
        if id.is_empty() {
            report.table_mut("scanrun").skipped += 1;
            continue;
        }
        let status = text(row, "status");
        let status = if status == "deleted" {
            "stopped"
        } else {
            status.as_str()
        };
        let status = if status.is_empty() { "queued" } else { status };
        sqlx::query(
            "INSERT INTO scanrun (id, status, params_json, run_dir, out_dir, state_db, pid,
                 event_offset, exit_code, error, summary_json, progress_json, created_at,
                 started_at, finished_at, deleted_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                 COALESCE($13, now()), $14, $15, $16)
             ON CONFLICT (id) DO UPDATE SET
                 status = EXCLUDED.status,
                 params_json = EXCLUDED.params_json,
                 summary_json = EXCLUDED.summary_json,
                 progress_json = EXCLUDED.progress_json,
                 exit_code = EXCLUDED.exit_code,
                 error = EXCLUDED.error,
                 event_offset = EXCLUDED.event_offset,
                 finished_at = EXCLUDED.finished_at,
                 deleted_at = EXCLUDED.deleted_at",
        )
        .bind(&id)
        .bind(status)
        .bind(json_column(row, "params_json", json!({})))
        .bind(text(row, "run_dir"))
        .bind(text(row, "out_dir"))
        .bind(text(row, "state_db"))
        .bind(if row.get("pid").is_none_or(Value::is_null) {
            None
        } else {
            Some(i32::try_from(number(row, "pid")).unwrap_or_default())
        })
        .bind(number(row, "event_offset"))
        .bind(if row.get("exit_code").is_none_or(Value::is_null) {
            None
        } else {
            Some(i32::try_from(number(row, "exit_code")).unwrap_or_default())
        })
        .bind(text(row, "error"))
        .bind(json_column(row, "summary_json", json!({})))
        .bind(json_column(row, "progress_json", json!({})))
        .bind(timestamp(row, "created_at"))
        .bind(timestamp(row, "started_at"))
        .bind(timestamp(row, "finished_at"))
        .bind(timestamp(row, "deleted_at"))
        .execute(pool)
        .await?;
        report.table_mut("scanrun").imported += 1;
    }
    Ok(())
}

async fn import_events(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let run_id = text(row, "run_id");
        if run_id.is_empty() {
            report.table_mut("runevent").skipped += 1;
            continue;
        }
        sqlx::query(
            "INSERT INTO runevent (run_id, seq, event, payload_json, created_at)
             VALUES ($1, $2, $3, $4, COALESCE($5, now()))
             ON CONFLICT (run_id, seq) DO UPDATE SET
                 event = EXCLUDED.event, payload_json = EXCLUDED.payload_json",
        )
        .bind(&run_id)
        .bind(number(row, "seq"))
        .bind(text(row, "event"))
        .bind(json_column(row, "payload_json", json!({})))
        .bind(timestamp(row, "created_at"))
        .execute(pool)
        .await?;
        report.table_mut("runevent").imported += 1;
    }
    Ok(())
}

async fn import_repositories(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let full_name = text(row, "full_name");
        if full_name.is_empty() {
            report.table_mut("repository").skipped += 1;
            continue;
        }
        let repo_key = full_name.to_ascii_lowercase();
        sqlx::query(
            "INSERT INTO repository (full_name, repo_key, web_url, repo_id, created_at,
                 first_seen_at, stars, forks, fork, source, metadata_json, last_seen_run_id)
             VALUES ($1, $2, $3, $4, $5, COALESCE($6, now()), $7, $8, $9, $10, $11, $12)
             ON CONFLICT (platform, scheme, host, repo_key) DO UPDATE SET
                 full_name = EXCLUDED.full_name,
                 last_seen_run_id = EXCLUDED.last_seen_run_id,
                 stars = EXCLUDED.stars,
                 forks = EXCLUDED.forks,
                 fork = EXCLUDED.fork,
                 source = EXCLUDED.source,
                 metadata_json = EXCLUDED.metadata_json",
        )
        .bind(&full_name)
        .bind(&repo_key)
        .bind(format!("https://gitee.com/{full_name}"))
        .bind(if row.get("repo_id").is_none_or(Value::is_null) {
            None
        } else {
            Some(number(row, "repo_id"))
        })
        .bind(text(row, "created_at"))
        .bind(timestamp(row, "first_seen_at"))
        .bind(i32::try_from(number(row, "stars")).unwrap_or_default())
        .bind(i32::try_from(number(row, "forks")).unwrap_or_default())
        .bind(boolean(row, "fork"))
        .bind(text(row, "source"))
        .bind(json_column(row, "metadata_json", json!({})))
        .bind(text(row, "last_seen_run_id"))
        .execute(pool)
        .await?;
        report.table_mut("repository").imported += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn import_findings(
    pool: &PgPool,
    rows: &[LegacyRow],
    old: &Sealer,
    new: &Sealer,
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let run_id = text(row, "run_id");
        if run_id.is_empty() {
            report.table_mut("finding").skipped += 1;
            continue;
        }
        let raw = new.reseal(&text(row, "raw_key_encrypted"), old);
        let line = new.reseal(&text(row, "line_text_encrypted"), old);
        let (Some(raw), Some(line)) = (raw, line) else {
            // Wrong old secret: importing the row would lose the key material.
            report.table_mut("finding").errors += 1;
            continue;
        };
        sqlx::query(
            "INSERT INTO finding (run_id, repo, repo_source, provider, key_type, status,
                 reasons_json, raw_key_encrypted, line_text_encrypted, masked_key, fingerprint,
                 blob_oid, path, line, scope, confidence, match_reason, discovery_query,
                 validation_status, validation_method, quota_status, quota_kind, quota_raw,
                 state, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                 $17, $18, $19, $20, $21, $22, $23, $24, COALESCE($25, now()))
             ON CONFLICT (run_id, fingerprint, repo, path, line, scope) DO UPDATE SET
                 status = EXCLUDED.status,
                 reasons_json = EXCLUDED.reasons_json,
                 raw_key_encrypted = EXCLUDED.raw_key_encrypted,
                 line_text_encrypted = EXCLUDED.line_text_encrypted,
                 masked_key = EXCLUDED.masked_key,
                 validation_status = EXCLUDED.validation_status,
                 validation_method = EXCLUDED.validation_method,
                 quota_status = EXCLUDED.quota_status,
                 quota_kind = EXCLUDED.quota_kind,
                 quota_raw = EXCLUDED.quota_raw,
                 state = EXCLUDED.state",
        )
        .bind(&run_id)
        .bind(text(row, "repo"))
        .bind(text(row, "repo_source"))
        .bind(text(row, "provider"))
        .bind(text(row, "key_type"))
        .bind(text(row, "status"))
        .bind(json_column(row, "reasons_json", json!([])))
        .bind(raw)
        .bind(line)
        .bind(text(row, "masked_key"))
        .bind(text(row, "fingerprint"))
        .bind(text(row, "blob_oid"))
        .bind(text(row, "path"))
        .bind(i32::try_from(number(row, "line")).unwrap_or_default())
        .bind(text(row, "scope"))
        .bind(float(row, "confidence"))
        .bind(text(row, "match_reason"))
        .bind(text(row, "discovery_query"))
        .bind(text(row, "validation_status"))
        .bind(text(row, "validation_method"))
        .bind(text(row, "quota_status"))
        .bind(text(row, "quota_kind"))
        .bind(text(row, "quota_raw"))
        .bind({
            let state = text(row, "state");
            if state.is_empty() {
                "new".to_owned()
            } else {
                state
            }
        })
        .bind(timestamp(row, "created_at"))
        .execute(pool)
        .await?;
        report.table_mut("finding").imported += 1;
    }
    Ok(())
}

async fn import_validations(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let run_id = text(row, "run_id");
        if run_id.is_empty() {
            report.table_mut("validationrecord").skipped += 1;
            continue;
        }
        let finding_id = if row.get("finding_id").is_none_or(Value::is_null) {
            None
        } else {
            Some(number(row, "finding_id"))
        };
        // 0.3.0 allowed NULL finding_id rows, which the unique key cannot dedupe.
        if finding_id.is_none() {
            let exists: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM validationrecord
                 WHERE run_id = $1 AND finding_id IS NULL AND provider = $2
                   AND status = $3 AND endpoint = $4 LIMIT 1",
            )
            .bind(&run_id)
            .bind(text(row, "provider"))
            .bind(text(row, "status"))
            .bind(text(row, "endpoint"))
            .fetch_optional(pool)
            .await?;
            if exists.is_some() {
                report.table_mut("validationrecord").skipped += 1;
                continue;
            }
        }
        sqlx::query(
            "INSERT INTO validationrecord (run_id, finding_id, provider, status, method,
                 http_status, endpoint, latency_ms, quota_limit, quota_used, quota_remaining,
                 quota_status, quota_kind, quota_raw, attempts_json, error, checked_at,
                 unprobed_routes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                 $17, 0)
             ON CONFLICT (run_id, finding_id) DO UPDATE SET
                 provider = EXCLUDED.provider,
                 status = EXCLUDED.status,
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
                 checked_at = EXCLUDED.checked_at",
        )
        .bind(&run_id)
        .bind(finding_id)
        .bind(text(row, "provider"))
        .bind(text(row, "status"))
        .bind(text(row, "method"))
        .bind(i32::try_from(number(row, "http_status")).unwrap_or_default())
        .bind(text(row, "endpoint"))
        .bind(i32::try_from(number(row, "latency_ms")).unwrap_or_default())
        .bind(text(row, "quota_limit"))
        .bind(text(row, "quota_used"))
        .bind(text(row, "quota_remaining"))
        .bind(text(row, "quota_status"))
        .bind(text(row, "quota_kind"))
        .bind(text(row, "quota_raw"))
        .bind(json_column(row, "attempts_json", json!([])))
        .bind(text(row, "error"))
        .bind(timestamp(row, "checked_at"))
        .execute(pool)
        .await?;
        report.table_mut("validationrecord").imported += 1;
    }
    Ok(())
}

async fn import_keywords(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let run_id = text(row, "run_id");
        let query = text(row, "query");
        if run_id.is_empty() || query.is_empty() {
            report.table_mut("keywordstat").skipped += 1;
            continue;
        }
        sqlx::query(
            "INSERT INTO keywordstat (run_id, query, score, runs, hits, scans, survivors,
                 validated, valid, high_value, cooldown, last_hit, recent_json)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT (run_id, query) DO UPDATE SET
                 score = EXCLUDED.score, runs = EXCLUDED.runs, hits = EXCLUDED.hits,
                 scans = EXCLUDED.scans, survivors = EXCLUDED.survivors,
                 validated = EXCLUDED.validated, valid = EXCLUDED.valid,
                 high_value = EXCLUDED.high_value, cooldown = EXCLUDED.cooldown,
                 last_hit = EXCLUDED.last_hit, recent_json = EXCLUDED.recent_json",
        )
        .bind(&run_id)
        .bind(&query)
        .bind(float(row, "score"))
        .bind(i32::try_from(number(row, "runs")).unwrap_or_default())
        .bind(i32::try_from(number(row, "hits")).unwrap_or_default())
        .bind(i32::try_from(number(row, "scans")).unwrap_or_default())
        .bind(i32::try_from(number(row, "survivors")).unwrap_or_default())
        .bind(i32::try_from(number(row, "validated")).unwrap_or_default())
        .bind(i32::try_from(number(row, "valid")).unwrap_or_default())
        .bind(i32::try_from(number(row, "high_value")).unwrap_or_default())
        .bind(i32::try_from(number(row, "cooldown")).unwrap_or_default())
        .bind(text(row, "last_hit"))
        .bind(json_column(row, "recent_json", json!([])))
        .execute(pool)
        .await?;
        report.table_mut("keywordstat").imported += 1;
    }
    Ok(())
}

async fn import_audit(
    pool: &PgPool,
    rows: &[LegacyRow],
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let action = text(row, "action");
        if action.is_empty() {
            report.table_mut("auditlog").skipped += 1;
            continue;
        }
        let legacy_id = number(row, "id");
        let inserted = sqlx::query(
            "INSERT INTO auditlog (id, action, target, ip, user_agent, payload_json, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, COALESCE($7, now()))
             ON CONFLICT (id) DO NOTHING",
        )
        .bind(legacy_id)
        .bind(&action)
        .bind(text(row, "target"))
        .bind(text(row, "ip"))
        .bind(text(row, "user_agent"))
        .bind(json_column(row, "payload_json", json!({})))
        .bind(timestamp(row, "created_at"))
        .execute(pool)
        .await?;
        if inserted.rows_affected() == 0 {
            report.table_mut("auditlog").skipped += 1;
        } else {
            report.table_mut("auditlog").imported += 1;
        }
    }
    sqlx::query(
        "SELECT setval(pg_get_serial_sequence('auditlog', 'id'),
                       COALESCE((SELECT max(id) FROM auditlog), 1))",
    )
    .execute(pool)
    .await?;
    Ok(())
}

async fn import_settings(
    pool: &PgPool,
    rows: &[LegacyRow],
    old: &Sealer,
    new: &Sealer,
    report: &mut ImportReport,
) -> Result<(), ImportError> {
    for row in rows {
        let key = text(row, "key");
        if key.is_empty() {
            report.table_mut("appsetting").skipped += 1;
            continue;
        }
        let stored = text(row, "value_json");
        let encrypted = boolean(row, "encrypted");
        let value = if encrypted {
            match new.reseal(&stored, old) {
                Some(value) => value,
                None => {
                    report.table_mut("appsetting").errors += 1;
                    continue;
                }
            }
        } else {
            stored
        };
        sqlx::query(
            "INSERT INTO appsetting (key, value_json, encrypted, updated_at)
             VALUES ($1, $2, $3, COALESCE($4, now()))
             ON CONFLICT (key) DO UPDATE SET
                 value_json = EXCLUDED.value_json,
                 encrypted = EXCLUDED.encrypted,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(&key)
        .bind(value)
        .bind(encrypted)
        .bind(timestamp(row, "updated_at"))
        .execute(pool)
        .await?;
        report.table_mut("appsetting").imported += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_tables_match_the_0_3_0_set() {
        assert_eq!(LEGACY_TABLES.len(), 9);
        assert!(LEGACY_TABLES.contains(&"finding"));
        assert!(LEGACY_TABLES.contains(&"appsetting"));
    }

    #[test]
    fn timestamps_parse_both_sqlite_and_rfc3339_forms() {
        assert_eq!(
            parse_timestamp("2026-12-06 02:22:46.039257"),
            Some(
                chrono::NaiveDate::from_ymd_opt(2026, 12, 6)
                    .expect("date")
                    .and_hms_micro_opt(2, 22, 46, 39257)
                    .expect("time")
                    .and_utc()
            )
        );
        assert_eq!(
            parse_timestamp("2026-12-06T02:22:46Z"),
            Some(
                chrono::NaiveDate::from_ymd_opt(2026, 12, 6)
                    .expect("date")
                    .and_hms_opt(2, 22, 46)
                    .expect("time")
                    .and_utc()
            )
        );
        assert_eq!(parse_timestamp(""), None);
        assert_eq!(parse_timestamp("not a time"), None);
    }

    #[test]
    fn json_columns_map_empty_text_to_the_canonical_shape() {
        let mut row = LegacyRow::new();
        row.insert("reasons_json".to_owned(), json!("[]"));
        row.insert("summary_json".to_owned(), json!(""));
        assert_eq!(json_column(&row, "reasons_json", json!({})), json!([]));
        assert_eq!(json_column(&row, "summary_json", json!({})), json!({}));
        row.insert("bad".to_owned(), json!("{not json"));
        assert_eq!(json_column(&row, "bad", json!([])), json!([]));
    }

    #[test]
    fn scalar_helpers_accept_numbers_and_strings() {
        let mut row = LegacyRow::new();
        row.insert("stars".to_owned(), json!("12"));
        row.insert("forks".to_owned(), json!(3));
        row.insert("fork".to_owned(), json!(1));
        row.insert("score".to_owned(), json!(1.5));
        assert_eq!(number(&row, "stars"), 12);
        assert_eq!(number(&row, "forks"), 3);
        assert!(boolean(&row, "fork"));
        assert!((float(&row, "score") - 1.5).abs() < f64::EPSILON);
    }

    #[test]
    fn report_totals_add_up_and_never_include_ciphertext() {
        let mut report = ImportReport::default();
        report.table_mut("finding").imported = 2;
        report.table_mut("finding").errors = 1;
        report.table_mut("appsetting").imported = 1;
        assert_eq!(report.imported(), 3);
        assert_eq!(report.errors(), 1);
        let debug = format!("{report:?}");
        assert!(!debug.contains("gAAAA"));
    }
}
