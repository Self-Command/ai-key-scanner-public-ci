//! Incremental `events.jsonl` ingest (Task 5.4).
//!
//! 0.3.0 tailed the scan's event file with `seek(offset)` and stored the new
//! byte offset in `scanrun.event_offset` (`jobs/ingest.py`).  This module keeps
//! that contract:
//!
//! * [`tail_events`] reads only complete lines after `offset`, so a half-written
//!   last line is retried on the next tick;
//! * high-frequency `file_scanned`/`file_skipped` events are aggregated into
//!   counters and never written to `runevent` (`DESIGN.md` 5.6);
//! * `repo_discovered` and `finding` events are upserted into `repository` and
//!   `finding` inside the same transaction as the events, the progress object
//!   and the offset;
//! * the caller publishes SSE **after** the transaction commits.
//!
//! The end of a run ingests the static artifacts too: `candidates.csv` becomes
//! `finding` rows and `report.json` becomes `scanrun.summary_json`
//! ([`ingest_candidates`], [`store_report_summary`]) exactly like 0.3.0's
//! `ingest_artifacts`.  [`classify_finish`] is the panel's terminal rule: fewer
//! completed repositories than `max_repos` means `partial` with the 0.3.0
//! Chinese summary (`SPEC.md` 8), never `completed`.
//!
//! The `RunStore` implementations in [`crate::store`] and [`crate::memory`] own
//! the two backends; the parsing helpers here are shared so both apply the same
//! masking, aggregation and progress rules.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;
use serde_json::{Map, Value, json};
use sqlx::types::Json;
use sqlx::{PgPool, Postgres, Row, Transaction};
use tracing::warn;

use akc_classify::{
    CandidateClass, FakeFilterConfig, LegacyStatus, classify_candidate, infer_provider_from_key,
};

use crate::crypto::{Sealer, mask_key};
use crate::pipeline::validation::{ValidationInput, enqueue_member};
use crate::store::{FAKE_STATUSES, FindingRow, KeywordRow, RepositoryRow, StoreError, StoreResult};

/// Largest `runevent.payload_json` before 0.3.0's compact replacement kicks in.
pub const MAX_EVENT_PAYLOAD_CHARS: usize = 50_000;

/// Events that are aggregated instead of persisted one row each.
pub const NOISE_EVENTS: [&str; 2] = ["file_scanned", "file_skipped"];

/// The frozen ingest artifacts do not carry the scanner's min-confidence
/// setting. Recorded status and reasons are the authoritative low-confidence
/// signals, so ingest applies no extra threshold of its own.
const AUTO_VALIDATION_MIN_CONFIDENCE: f64 = 0.0;

/// One incremental read of `events.jsonl`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct EventTail {
    /// Complete records after the previous offset, in file order.
    pub records: Vec<Value>,
    /// Offset the next read must start at.
    pub next_offset: u64,
    /// Noise events that were aggregated instead of persisted.
    pub noise: u64,
}

/// Read complete JSON lines starting at `offset` (`seek(offset)` semantics).
///
/// A trailing partial line is left unconsumed: `next_offset` points at the last
/// complete newline, so the next tick re-reads it.
///
/// # Errors
///
/// Propagates filesystem errors from reading the event file.
pub fn tail_events(path: &Path, offset: u64) -> std::io::Result<EventTail> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(EventTail {
                records: Vec::new(),
                next_offset: offset,
                noise: 0,
            });
        }
        Err(error) => return Err(error),
    };
    let start = usize::try_from(offset).unwrap_or(usize::MAX);
    if start >= data.len() {
        return Ok(EventTail {
            records: Vec::new(),
            next_offset: offset,
            noise: 0,
        });
    }
    let chunk = &data[start..];
    let Some(last_newline) = chunk.iter().rposition(|byte| *byte == b'\n') else {
        return Ok(EventTail {
            records: Vec::new(),
            next_offset: offset,
            noise: 0,
        });
    };
    let complete = &chunk[..=last_newline];
    let mut records = Vec::new();
    let mut noise = 0_u64;
    for line in complete.split(|byte| *byte == b'\n') {
        let Ok(text) = std::str::from_utf8(line) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if record
            .get("event")
            .and_then(Value::as_str)
            .is_some_and(|event| NOISE_EVENTS.contains(&event))
        {
            noise += 1;
            continue;
        }
        records.push(record);
    }
    Ok(EventTail {
        records,
        next_offset: offset + u64::try_from(last_newline + 1).unwrap_or(0),
        noise,
    })
}

fn int_field(record: &Value, key: &str) -> i64 {
    record
        .get(key)
        .and_then(|value| match value {
            Value::Number(number) => number.as_i64(),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        })
        .unwrap_or_default()
}

fn float_field(record: &Value, key: &str) -> f64 {
    record
        .get(key)
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse().ok(),
            _ => None,
        })
        .unwrap_or_default()
}

fn string_field(record: &Value, key: &str) -> String {
    record
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn string_list_field(record: &Value, key: &str) -> Vec<String> {
    match record.get(key) {
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => text
            .split(';')
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Port of `_apply_progress_event` without the removed `range_*` families.
pub fn apply_progress_event(progress: &mut Map<String, Value>, record: &Value) {
    let event = string_field(record, "event");
    match event.as_str() {
        "pipeline_start" => {
            progress.insert(
                "max_repos".to_owned(),
                json!(int_field(record, "max_repos")),
            );
            progress.insert(
                "discovery_mode".to_owned(),
                json!(string_field(record, "discovery_mode")),
            );
            progress.insert("mode".to_owned(), json!(string_field(record, "scan_mode")));
            progress.insert(
                "started_at".to_owned(),
                record.get("ts").cloned().unwrap_or(json!("")),
            );
            progress.insert("finished".to_owned(), json!(false));
        }
        "repo_discovered" => {
            let discovered = int_field(record, "n").max(
                progress
                    .get("discovered")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("discovered".to_owned(), json!(discovered));
        }
        "discovery_done" => {
            let discovered = int_field(record, "discovered").max(
                progress
                    .get("discovered")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("discovered".to_owned(), json!(discovered));
            let completion_reason = string_field(record, "completion_reason");
            if !completion_reason.is_empty() {
                progress.insert(
                    "discovery_completion_reason".to_owned(),
                    json!(completion_reason.clone()),
                );
                progress.insert("completion_reason".to_owned(), json!(completion_reason));
            }
            let terminal_reason = record
                .pointer("/health/stats/terminal_reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !terminal_reason.is_empty() {
                progress.insert(
                    "discovery_terminal_reason".to_owned(),
                    json!(terminal_reason),
                );
            }
        }
        "discovery_progress" => {
            let discovered = int_field(record, "discovered").max(
                progress
                    .get("discovered")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("discovered".to_owned(), json!(discovered));
            progress.insert(
                "discovery_stage".to_owned(),
                json!(string_field(record, "stage")),
            );
            progress.insert(
                "discovery_query".to_owned(),
                json!(string_field(record, "query")),
            );
            progress.insert(
                "discovery_channel".to_owned(),
                json!(string_field(record, "channel")),
            );
            progress.insert(
                "discovery_queries".to_owned(),
                json!(int_field(record, "queries")),
            );
            progress.insert(
                "discovery_queries_run".to_owned(),
                json!(int_field(record, "queries_run")),
            );
            progress.insert(
                "discovery_requests".to_owned(),
                json!(int_field(record, "requests")),
            );
            progress.insert(
                "discovery_hits".to_owned(),
                json!(int_field(record, "hits")),
            );
            progress.insert(
                "discovery_gated".to_owned(),
                json!(int_field(record, "gated")),
            );
            progress.insert(
                "discovery_elapsed_s".to_owned(),
                json!(float_field(record, "elapsed_s")),
            );
            progress.insert(
                "discovery_rounds".to_owned(),
                json!(int_field(record, "rounds")),
            );
            progress.insert(
                "discovery_errors".to_owned(),
                json!(int_field(record, "errors")),
            );
            progress.insert(
                "discovery_since_days".to_owned(),
                json!(int_field(record, "since_days")),
            );
            progress.insert(
                "discovery_relax_level".to_owned(),
                json!(int_field(record, "relax_level")),
            );
            progress.insert(
                "discovery_terminal_reason".to_owned(),
                json!(string_field(record, "terminal_reason")),
            );
        }
        "repo_scan_start" => {
            let started = progress.get("started").and_then(Value::as_i64).unwrap_or(0) + 1;
            progress.insert("started".to_owned(), json!(started));
            progress.insert(
                "current_repo".to_owned(),
                json!(string_field(record, "repo")),
            );
        }
        "repo_scan_done" => {
            let completed = int_field(record, "progressed").max(
                progress
                    .get("completed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("completed".to_owned(), json!(completed));
            // `repo_scan_done.error` is an empty string on success (0.3.0
            // payload); only a non-empty string / non-null value is a failure.
            let has_error = match record.get("error") {
                None | Some(Value::Null) => false,
                Some(Value::String(message)) => !message.is_empty(),
                Some(_) => true,
            };
            if has_error {
                let failed = progress.get("failed").and_then(Value::as_i64).unwrap_or(0) + 1;
                progress.insert("failed".to_owned(), json!(failed));
            }
            let raw = progress
                .get("raw_candidates")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + int_field(record, "raw");
            progress.insert("raw_candidates".to_owned(), json!(raw));
            let fake = progress
                .get("fake_candidates")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + int_field(record, "fake");
            progress.insert("fake_candidates".to_owned(), json!(fake));
            let repo = string_field(record, "repo");
            if !repo.is_empty() {
                progress.insert("current_repo".to_owned(), json!(repo));
            }
            progress.insert(
                "last_duration_s".to_owned(),
                json!(float_field(record, "duration_s")),
            );
        }
        "repo_retry" => {
            let retries = progress
                .get("repo_retries")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            progress.insert("repo_retries".to_owned(), json!(retries));
        }
        "rate_limit_wait" => {
            let waits = progress
                .get("rate_limit_waits")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            progress.insert("rate_limit_waits".to_owned(), json!(waits));
            let seconds = progress
                .get("rate_limit_wait_seconds")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                + float_field(record, "seconds");
            progress.insert("rate_limit_wait_seconds".to_owned(), json!(seconds));
        }
        "finding" => {
            let events = progress
                .get("finding_events")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                + 1;
            progress.insert("finding_events".to_owned(), json!(events));
            if record.get("new_fingerprint").and_then(Value::as_bool) != Some(false) {
                let survivors = progress
                    .get("survivors")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    + 1;
                progress.insert("survivors".to_owned(), json!(survivors));
            }
            progress.insert(
                "last_finding_repo".to_owned(),
                json!(string_field(record, "repo")),
            );
        }
        "pipeline_done" => {
            progress.insert("finished".to_owned(), json!(true));
            let completed = int_field(record, "repos").max(
                progress
                    .get("completed")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("completed".to_owned(), json!(completed));
            let raw = int_field(record, "raw").max(
                progress
                    .get("raw_candidates")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("raw_candidates".to_owned(), json!(raw));
            let fake = int_field(record, "fake").max(
                progress
                    .get("fake_candidates")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("fake_candidates".to_owned(), json!(fake));
            let unique = int_field(record, "unique").max(int_field(record, "survivors"));
            let survivors = unique.max(
                progress
                    .get("survivors")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            );
            progress.insert("survivors".to_owned(), json!(survivors));
            progress.insert(
                "duration_s".to_owned(),
                json!(float_field(record, "duration_s")),
            );
            progress.insert(
                "target_repos".to_owned(),
                json!(int_field(record, "target_repos")),
            );
            progress.insert(
                "shortfall".to_owned(),
                json!(int_field(record, "shortfall")),
            );
            progress.insert(
                "owner_capped".to_owned(),
                json!(int_field(record, "owner_capped")),
            );
            progress.insert(
                "completion_reason".to_owned(),
                json!(string_field(record, "completion_reason")),
            );
            progress.insert("current_repo".to_owned(), json!(""));
        }
        _ => {}
    }
    progress.insert(
        "updated_at".to_owned(),
        record.get("ts").cloned().unwrap_or(json!("")),
    );
}

/// Apply every record to a progress object, in order.
#[must_use]
pub fn progress_from_records(records: &[Value]) -> Value {
    let mut progress = Map::new();
    for record in records {
        apply_progress_event(&mut progress, record);
    }
    Value::Object(progress)
}

/// Apply a tail to the progress already stored for the run.
///
/// 0.3.0 read `scanrun.progress_json`, applied the new events on top and wrote
/// it back; counters such as `started`/`raw_candidates` are cumulative, so a
/// tail must never replace the stored object.  `None`/non-object inputs start
/// from an empty object.
pub fn apply_records(progress: Option<&Value>, records: &[Value]) -> Value {
    let mut progress = progress
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for record in records {
        apply_progress_event(&mut progress, record);
    }
    Value::Object(progress)
}

/// The `(event, payload)` pair written to `runevent` for one raw record.
///
/// The payload is masked (0.3.0 masked `finding` records before storing them)
/// and truncated to [`MAX_EVENT_PAYLOAD_CHARS`] with the 0.3.0 compact shape.
#[must_use]
pub fn prepared_event(record: &Value, sealer: &Sealer) -> (String, Value) {
    let masked = mask_event(record, sealer);
    (string_field(record, "event"), truncate_event(&masked))
}

/// 0.3.0 `_event_json`: keep short payloads, compact long ones.
#[must_use]
pub fn truncate_event(record: &Value) -> Value {
    let encoded = serde_json::to_string(record).unwrap_or_default();
    if encoded.chars().count() <= MAX_EVENT_PAYLOAD_CHARS {
        return record.clone();
    }
    let mut compact = Map::new();
    compact.insert("event".to_owned(), json!(string_field(record, "event")));
    compact.insert("truncated".to_owned(), json!(true));
    let mut keys: Vec<&String> = record
        .as_object()
        .map(|object| object.keys().collect())
        .unwrap_or_default();
    keys.sort();
    compact.insert(
        "keys".to_owned(),
        json!(
            keys.iter()
                .take(100)
                .map(|key| key.as_str())
                .collect::<Vec<_>>()
        ),
    );
    for key in ["repo", "provider", "path", "fingerprint", "status", "error"] {
        if let Some(text) = record.get(key).and_then(Value::as_str) {
            compact.insert(
                key.to_owned(),
                json!(text.chars().take(500).collect::<String>()),
            );
        }
    }
    Value::Object(compact)
}

/// Merge the `finding` validation counters into a progress object.
///
/// 0.3.0's `_refresh_validation_counts` recomputed these keys after every
/// ingest pass; the buckets come from the store ([`crate::store::RunStore`]).
pub fn merge_validation_counts(progress: &mut Map<String, Value>, counts: &BTreeMap<String, i64>) {
    let bucket = |name: &str| counts.get(name).copied().unwrap_or(0);
    let valid = bucket("valid");
    let invalid = bucket("invalid");
    let unverifiable = bucket("unverifiable");
    progress.insert("validation_pending".to_owned(), json!(bucket("pending")));
    progress.insert("validation_checking".to_owned(), json!(bucket("checking")));
    progress.insert(
        "validation_done".to_owned(),
        json!(valid + invalid + unverifiable),
    );
    progress.insert("valid".to_owned(), json!(valid));
    progress.insert("invalid".to_owned(), json!(invalid));
    progress.insert("unverifiable".to_owned(), json!(unverifiable));
}

/// Re-run the candidate policy for findings already in PostgreSQL.
///
/// `candidates.csv` is the frozen 0.3.0 report shape and does not carry the
/// candidate-policy columns. Older runs were ingested before the panel
/// recomputed them, so their fake keys were left as `UNVERIFIED` and reached
/// the validator as `UNKNOWN`. This backfill makes the panel's fake filter and
/// candidate labels correct for existing rows too.
///
/// # Errors
///
/// Returns [`StoreError`] when the query or update fails.
pub async fn reclassify_findings(
    pool: &PgPool,
    sealer: &Sealer,
    run_id: Option<&str>,
) -> StoreResult<usize> {
    let rows = sqlx::query(
        "SELECT id, run_id, raw_key_encrypted, line_text_encrypted, path, provider,
                confidence, status, validation_status
         FROM finding
         WHERE ($1::text IS NULL OR run_id = $1)",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?;
    let mut changed = 0_usize;
    for row in rows {
        use sqlx::Row;
        let id: i64 = row.try_get("id")?;
        let raw_key = sealer.open(row.try_get::<String, _>("raw_key_encrypted")?.as_str());
        let line_text = sealer.open(row.try_get::<String, _>("line_text_encrypted")?.as_str());
        let path: String = row.try_get("path")?;
        let stored_provider: String = row.try_get("provider")?;
        let inferred = infer_provider_from_key(&raw_key);
        let provider = if inferred.is_empty() {
            stored_provider
        } else {
            inferred.to_owned()
        };
        let base_confidence: f64 = row.try_get("confidence")?;
        let policy = classify_candidate(
            &raw_key,
            &path,
            &line_text,
            &line_text,
            &provider,
            &FakeFilterConfig::default(),
        );
        let reasons = serde_json::to_value(&policy.reasons).unwrap_or_else(|_| json!([]));
        let context_flags =
            serde_json::to_value(&policy.context_flags).unwrap_or_else(|_| json!([]));
        let confidence = (base_confidence - policy.confidence_penalty).max(0.0);
        let status = if policy.candidate_class == CandidateClass::ContextSuspect {
            "LOW_CONFIDENCE"
        } else {
            policy.status.as_str()
        };
        sqlx::query(
            "UPDATE finding SET
                 candidate_class = $2,
                 key_verdict = $3,
                 context_class = $4,
                 context_flags_json = $5,
                 candidate_reasons_json = $6,
                 reasons_json = $6,
                 filter_version = $7,
                 status = CASE WHEN status = 'CANARY' THEN status ELSE $8 END,
                 confidence = $9,
                 validation_status = CASE
                     WHEN $8 IN ('PLACEHOLDER', 'INVALID_FORMAT', 'LIKELY_FAKE',
                                 'LOW_CONFIDENCE', 'CANARY') THEN ''
                     WHEN validation_status IN ('CHECKING', 'UNKNOWN')
                          AND NOT EXISTS (SELECT 1 FROM scanrun r
                                          WHERE r.id = finding.run_id
                                            AND r.status IN ('running', 'queued', 'stopping'))
                     THEN ''
                     ELSE validation_status
                 END
             WHERE id = $1",
        )
        .bind(id)
        .bind(policy.candidate_class.as_str())
        .bind(policy.key_verdict.as_str())
        .bind(policy.context_class.as_str())
        .bind(&context_flags)
        .bind(&reasons)
        .bind(&policy.filter_version)
        .bind(status)
        .bind(confidence)
        .execute(pool)
        .await?;
        changed += 1;
    }
    Ok(changed)
}

/// The validation bucket of one finding (`_refresh_validation_counts`).
#[must_use]
pub fn validation_bucket(
    status: &str,
    candidate_class: &str,
    key_verdict: &str,
    validation_status: &str,
) -> &'static str {
    if FAKE_STATUSES.contains(&status) {
        return "fake";
    }
    match validation_status {
        "CHECKING" => "checking",
        "" if candidate_class == "CONTEXT_SUSPECT"
            || (!key_verdict.is_empty() && key_verdict != "FORMAT_VALID") =>
        {
            "unverifiable"
        }
        "" => "pending",
        "VALID" => "valid",
        "INVALID" | "FORBIDDEN" | "RATE_LIMITED" => "invalid",
        _ => "unverifiable",
    }
}

/// Bucket counts for [`merge_validation_counts`] from in-memory findings.
#[must_use]
pub fn validation_counts_of<'a, I>(rows: I) -> BTreeMap<String, i64>
where
    I: IntoIterator<Item = &'a FindingRow>,
{
    let mut counts = BTreeMap::new();
    for row in rows {
        let bucket = validation_bucket(
            &row.status,
            &row.candidate_class,
            &row.key_verdict,
            &row.validation_status,
        );
        *counts.entry(bucket.to_owned()).or_insert(0) += 1;
    }
    counts
}

/// The 0.3.0 `partial` decision after the scanner exited.
///
/// * a stopped run is `stopped`, whatever its exit code;
/// * a process that ended without an exit code (killed by a signal, a tree
///   kill or a timeout) is `failed`;
/// * a non-zero exit code is `failed`, unless the report explicitly says the
///   run was `partial` with at least one completed and one failed repository
///   (an old scanner may still exit 1 after isolating a repository failure);
/// * fewer completed repositories than `max_repos` is `partial` with the 0.3.0
///   Chinese summary, never `completed` (`SPEC.md` 8);
/// * manual runs (`manual_only` or explicit `repos`) are never `partial` for
///   a shortfall; they become `partial` only when some repositories failed and
///   at least one completed.
#[must_use]
pub fn classify_finish(
    params: &Value,
    progress: &Value,
    summary: &Value,
    exit_code: Option<i32>,
    stopped: bool,
) -> (String, String) {
    if stopped {
        return ("stopped".to_owned(), String::new());
    }
    let report_status = summary
        .get("summary")
        .and_then(|summary| summary.get("status"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let report_done = summary
        .get("summary")
        .and_then(|summary| summary.get("repos_done"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let report_failed = summary
        .get("summary")
        .and_then(|summary| summary.get("repos_failed"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    match exit_code {
        None => {
            return (
                "failed".to_owned(),
                "scanner process ended without an exit code".to_owned(),
            );
        }
        Some(0) => {}
        Some(_) if report_status == "partial" && report_done > 0 && report_failed > 0 => {}
        Some(code) => {
            return (
                "failed".to_owned(),
                format!("scanner exited with code {code}"),
            );
        }
    }
    if report_status == "failed" {
        return (
            "failed".to_owned(),
            "run summary reported a failed run".to_owned(),
        );
    }
    if report_status == "partial" && report_done > 0 && report_failed > 0 {
        return (
            "partial".to_owned(),
            format!(
                "部分仓库扫描失败，已完成 {report_done} 个、失败 {report_failed} 个；已跳过失败仓库并继续扫描其余仓库。"
            ),
        );
    }
    if params
        .get("manual_only")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || params
            .get("repos")
            .and_then(Value::as_array)
            .is_some_and(|repos| !repos.is_empty())
    {
        return ("completed".to_owned(), String::new());
    }
    let target = progress
        .get("target_repos")
        .and_then(Value::as_i64)
        .filter(|target| *target > 0)
        .or_else(|| {
            params
                .get("target_success")
                .and_then(Value::as_i64)
                .filter(|target| *target > 0)
        })
        .or_else(|| params.get("max_repos").and_then(Value::as_i64))
        .unwrap_or(0);
    if target <= 0 {
        return ("completed".to_owned(), String::new());
    }
    let mut completed = progress
        .get("completed")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if completed == 0 {
        completed = summary
            .get("summary")
            .and_then(|summary| summary.get("repos_scanned"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
    }
    if completed >= target {
        return ("completed".to_owned(), String::new());
    }
    let terminal = progress
        .get("completion_reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let detail = match terminal {
        "max_repos_reached" => {
            "接受预算已用尽，仍有仓库未达到目标；可提高接受预算或缩短单仓扫描时间。"
        }
        "query_space_exhausted"
        | "replenish_budget_exhausted"
        | "hard_cap_reached"
        | "replenish_disabled" => {
            "关键词供给已耗尽或补词预算用完；可扩大时间范围、增加补词轮次或补充关键词。"
        }
        _ => "关键词/仓库供给未能补足目标；请查看关键词引擎的终态原因。",
    };
    let error = format!(
        "未达到目标仓库数：已完成 {}/{}。{detail}",
        completed.max(0),
        target
    );
    ("partial".to_owned(), error)
}

fn int_field_any(record: &Value, keys: &[&str]) -> i64 {
    keys.iter()
        .map(|key| int_field(record, key))
        .find(|value| *value != 0)
        .unwrap_or_default()
}

fn bool_field(record: &Value, key: &str) -> bool {
    record.get(key).is_some_and(|value| match value {
        Value::Bool(flag) => *flag,
        Value::String(text) => text.eq_ignore_ascii_case("true"),
        Value::Number(number) => number.as_i64().is_some_and(|number| number != 0),
        _ => false,
    })
}

/// Build the `finding` row a `finding` event or `candidates.csv` row describes.
///
/// The field mapping matches the PostgreSQL upsert: missing identity
/// (`fingerprint` and `raw_key` both empty) is rejected, an empty status
/// defaults to `UNVERIFIED`, and the raw key and source line are stored only
/// sealed.
#[must_use]
pub fn finding_row(run_id: &str, record: &Value, sealer: &Sealer) -> Option<FindingRow> {
    let fingerprint = string_field(record, "fingerprint");
    let raw_key = string_field(record, "raw_key");
    if fingerprint.is_empty() && raw_key.is_empty() {
        return None;
    }
    let path = string_field(record, "path");
    let line_text = string_field(record, "line_text");
    let stored_provider = string_field(record, "provider");
    let inferred = infer_provider_from_key(&raw_key);
    let provider = if inferred.is_empty() {
        stored_provider
    } else {
        inferred.to_owned()
    };
    let policy = (!raw_key.is_empty()).then(|| {
        classify_candidate(
            &raw_key,
            &path,
            &line_text,
            &line_text,
            &provider,
            &FakeFilterConfig::default(),
        )
    });
    let recorded_status = if bool_field(record, "is_canary") {
        "CANARY".to_owned()
    } else {
        string_field(record, "status")
    };
    let is_canary = recorded_status == "CANARY";
    let status = if is_canary {
        recorded_status
    } else if policy
        .as_ref()
        .is_some_and(|policy| policy.candidate_class == CandidateClass::ContextSuspect)
    {
        "LOW_CONFIDENCE".to_owned()
    } else {
        policy.as_ref().map_or_else(
            || {
                if recorded_status.is_empty() {
                    "UNVERIFIED".to_owned()
                } else {
                    recorded_status.clone()
                }
            },
            |policy| policy.status.as_str().to_owned(),
        )
    };
    let confidence = policy.as_ref().map_or_else(
        || float_field(record, "confidence"),
        |policy| (float_field(record, "confidence") - policy.confidence_penalty).max(0.0),
    );
    let masked_key = if raw_key.is_empty() {
        string_field(record, "masked_key")
    } else {
        mask_key(&raw_key)
    };
    Some(FindingRow {
        id: 0,
        run_id: run_id.to_owned(),
        run_status: String::new(),
        repo: string_field(record, "repo"),
        platform: string_field(record, "platform"),
        scheme: string_field(record, "scheme"),
        host: string_field(record, "host"),
        repo_id: record.get("repo_id").and_then(Value::as_i64),
        repo_key: string_field(record, "repo_key"),
        web_url: string_field(record, "web_url"),
        repo_source: string_field(record, "repo_source"),
        provider,
        key_type: string_field(record, "key_type"),
        status: if status.is_empty() {
            "UNVERIFIED".to_owned()
        } else {
            status
        },
        is_canary,
        candidate_class: policy.as_ref().map_or_else(
            || string_field(record, "candidate_class"),
            |policy| policy.candidate_class.as_str().to_owned(),
        ),
        key_verdict: policy.as_ref().map_or_else(
            || string_field(record, "key_verdict"),
            |policy| policy.key_verdict.as_str().to_owned(),
        ),
        context_class: policy.as_ref().map_or_else(
            || string_field(record, "context_class"),
            |policy| policy.context_class.as_str().to_owned(),
        ),
        context_flags: policy.as_ref().map_or_else(
            || {
                record
                    .get("context_flags")
                    .cloned()
                    .unwrap_or_else(|| json!([]))
            },
            |policy| json!(policy.context_flags),
        ),
        candidate_reasons: policy.as_ref().map_or_else(
            || {
                record
                    .get("candidate_reasons")
                    .cloned()
                    .unwrap_or_else(|| json!([]))
            },
            |policy| json!(policy.reasons),
        ),
        filter_version: policy.as_ref().map_or_else(
            || string_field(record, "filter_version"),
            |policy| policy.filter_version.clone(),
        ),
        base_url_hint: string_field(record, "base_url_hint"),
        route_hint: string_field(record, "route_hint"),
        credential_id: None,
        credential_route_id: None,
        reasons: record.get("reasons").cloned().unwrap_or_else(|| {
            policy
                .as_ref()
                .map_or_else(|| json!([]), |policy| json!(policy.reasons))
        }),
        raw_key_encrypted: sealer.seal(&raw_key),
        line_text_encrypted: sealer.seal(&line_text),
        masked_key,
        fingerprint,
        blob_oid: string_field(record, "blob_oid"),
        source_ref: string_field(record, "source_ref"),
        source_ref_kind: string_field(record, "source_ref_kind"),
        source_url: string_field(record, "source_url"),
        path,
        line: i32::try_from(int_field(record, "line")).unwrap_or_default(),
        scope: string_field(record, "scope"),
        confidence,
        match_reason: string_field(record, "match_reason"),
        discovery_query: string_field(record, "discovery_query"),
        validation_status: string_field(record, "validation_status"),
        validation_method: string_field(record, "validation_method"),
        quota_status: string_field(record, "quota_status"),
        quota_kind: string_field(record, "quota_kind"),
        quota_raw: string_field(record, "quota_raw"),
        state: "new".to_owned(),
        created_at: Utc::now(),
        validation: None,
        credential_route: None,
        verification_evidence: None,
        occurrence_count: 1,
    })
}

/// Build the `repository` row a `repo_discovered` record describes.
///
/// `None` when the record carries no `owner/name`.
#[must_use]
pub fn repository_row(run_id: &str, record: &Value) -> Option<RepositoryRow> {
    let full_name = {
        let repo = string_field(record, "repo");
        if repo.is_empty() {
            string_field(record, "full_name")
        } else {
            repo
        }
    };
    if full_name.is_empty() {
        return None;
    }
    let repo_id = int_field(record, "repo_id");
    Some(RepositoryRow {
        id: 0,
        repo_id: (repo_id != 0).then_some(repo_id),
        full_name,
        created_at: string_field(record, "created_at"),
        first_seen_at: Utc::now(),
        stars: i32::try_from(int_field_any(record, &["stars", "stargazers_count"]))
            .unwrap_or_default(),
        forks: i32::try_from(int_field_any(record, &["forks", "forks_count"])).unwrap_or_default(),
        fork: bool_field(record, "fork"),
        source: string_field(record, "source"),
        last_seen_run_id: run_id.to_owned(),
        metadata: record.clone(),
    })
}

/// One `candidates.csv` row as a `finding` record.
///
/// The 22-column 0.3.0 header is mapped by name (like Python's `DictReader`);
/// `reasons` is `;`-separated and unknown columns are ignored.
#[must_use]
pub fn candidate_record(row: &BTreeMap<String, String>) -> Value {
    let text = |key: &str| row.get(key).cloned().unwrap_or_default();
    let reason_text = text("reasons");
    let reasons: Vec<&str> = reason_text
        .split(';')
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .collect();
    json!({
        "event": "finding",
        "repo": text("repo"),
        "repo_source": text("repo_source"),
        "provider": text("provider"),
        "key_type": text("key_type"),
        "status": text("status"),
        "reasons": reasons,
        "raw_key": text("raw_key"),
        "fingerprint": text("fingerprint"),
        "path": text("path"),
        "line": text("line").trim().parse::<i64>().unwrap_or_default(),
        "line_text": text("line_text"),
        "scope": text("scope"),
        "blob_oid": text("blob_oid"),
        "confidence": text("confidence").trim().parse::<f64>().unwrap_or_default(),
        "match_reason": text("match_reason"),
        "is_canary": text("is_canary").eq_ignore_ascii_case("true"),
        "validation_status": text("validation_status"),
        "validation_method": text("validation_method"),
        "quota_status": text("quota_status"),
        "quota_kind": text("quota_kind"),
        "quota_raw": text("quota_raw"),
        "discovery_query": text("discovery_query"),
    })
}

/// Parse RFC 4180 CSV text into header-keyed rows.
///
/// A leading UTF-8 BOM is stripped (0.3.0 opened the artifact as
/// `utf-8-sig`); quoted fields may contain commas, quotes and newlines.
#[must_use]
pub fn parse_candidates_csv(text: &str) -> Vec<BTreeMap<String, String>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        if quoted {
            match character {
                '"' if characters.peek() == Some(&'"') => {
                    characters.next();
                    field.push('"');
                }
                '"' => quoted = false,
                _ => field.push(character),
            }
            continue;
        }
        match character {
            '"' if field.is_empty() => quoted = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut row));
            }
            _ => field.push(character),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        records.push(row);
    }
    let Some(headers) = records.first().cloned() else {
        return Vec::new();
    };
    records
        .into_iter()
        .skip(1)
        .filter(|row| row.iter().any(|value| !value.is_empty()))
        .map(|row| {
            headers
                .iter()
                .enumerate()
                .map(|(index, header)| {
                    (header.clone(), row.get(index).cloned().unwrap_or_default())
                })
                .collect()
        })
        .collect()
}

/// Read `candidates.csv` into `finding` records (missing file = no records).
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] when the file exists but cannot be read.
pub fn read_candidates(path: &Path) -> StoreResult<Vec<Value>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(StoreError::Invalid(format!(
                "failed to read {}: {error}",
                path.display()
            )));
        }
    };
    Ok(parse_candidates_csv(&text)
        .iter()
        .map(candidate_record)
        .collect())
}

/// Replace every raw key occurrence with its masked form (0.3.0 `_mask_value`).
#[must_use]
pub fn mask_event(record: &Value, sealer: &Sealer) -> Value {
    let mut raw_keys = Vec::new();
    collect_raw_keys(record, &mut raw_keys);
    normalize_raw_keys(&mut raw_keys);
    let _ = sealer;
    mask_value_with_keys(record, &raw_keys)
}

/// Collect every non-empty `raw_key` string in `value`, recursively.
///
/// The download boundary uses this to build one run-wide key set before
/// sanitizing any artifact, so a key that appears in `line_text` or
/// `quota_raw` is masked even when its `raw_key` field lives in another file.
pub fn collect_raw_keys(value: &Value, output: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                if key == "raw_key" {
                    if let Some(text) = item.as_str()
                        && !text.is_empty()
                    {
                        output.push(text.to_owned());
                    }
                } else {
                    collect_raw_keys(item, output);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_raw_keys(item, output);
            }
        }
        _ => {}
    }
}

/// Sort raw keys longest-first, then lexicographically, and remove duplicates.
///
/// Longest-first matters when one key is a prefix/substring of another.
pub fn normalize_raw_keys(keys: &mut Vec<String>) {
    keys.sort_unstable_by(|left, right| {
        right
            .chars()
            .count()
            .cmp(&left.chars().count())
            .then_with(|| left.cmp(right))
    });
    keys.dedup();
}

/// Clone `value` and replace every planned key occurrence in every string.
#[must_use]
pub fn mask_value_with_keys(value: &Value, keys: &[String]) -> Value {
    let mut masked = value.clone();
    for key in keys {
        if key.is_empty() {
            continue;
        }
        mask_value(&mut masked, key, &crate::crypto::mask_key(key));
    }
    masked
}

/// Replace every planned key occurrence in `text`, longest key first.
#[must_use]
pub fn mask_text_with_keys(text: &str, keys: &[String]) -> String {
    let mut masked = text.to_owned();
    for key in keys {
        if key.is_empty() || !masked.contains(key.as_str()) {
            continue;
        }
        masked = masked.replace(key.as_str(), &crate::crypto::mask_key(key));
    }
    masked
}

fn mask_value(value: &mut Value, needle: &str, replacement: &str) {
    match value {
        Value::String(text) => {
            if text.contains(needle) {
                *text = text.replace(needle, replacement);
            }
        }
        Value::Array(items) => {
            for item in items {
                mask_value(item, needle, replacement);
            }
        }
        Value::Object(map) => {
            if map.keys().any(|key| key.contains(needle)) {
                let old = std::mem::take(map);
                let mut masked = serde_json::Map::with_capacity(old.len());
                for (key, mut item) in old {
                    let key = key.replace(needle, replacement);
                    mask_value(&mut item, needle, replacement);
                    masked.insert(key, item);
                }
                *map = masked;
            } else {
                for item in map.values_mut() {
                    mask_value(item, needle, replacement);
                }
            }
        }
        _ => {}
    }
}

/// Summary stored in `scanrun.summary_json` (0.3.0 `ingest_report`).
#[must_use]
pub fn summary_envelope(report: &Value) -> Value {
    let summary = report.get("summary").cloned().unwrap_or_else(|| json!({}));
    json!({
        "summary": summary,
        "coverage": summary.get("coverage").cloned().unwrap_or_else(|| json!({})),
        "keyword_engine": summary.get("keyword_engine").cloned().unwrap_or_else(|| json!({})),
    })
}

/// Counters of one PG ingest pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReport {
    /// Events written to `runevent`.
    pub events: usize,
    /// Findings upserted.
    pub findings: usize,
    /// Repositories upserted.
    pub repositories: usize,
    /// Noise events aggregated.
    pub noise: u64,
    /// New `event_offset`.
    pub offset: u64,
}

/// Append the tail of `events.jsonl` for one run and commit it.
///
/// The transaction locks the `scanrun` row, reads the stored `event_offset`
/// and `progress_json`, applies the new events on top (counters are cumulative)
/// and writes the events, the upserted findings/repositories, the refreshed
/// validation counters, the new offset and the progress object together.  A
/// crash can therefore only lose the unread tail (it is retried on the next
/// tick).  SSE publication is the caller's job and must happen after this
/// returns.
///
/// # Errors
///
/// Returns [`StoreError`] on filesystem or database failures.
pub async fn ingest_events(
    pool: &PgPool,
    run_id: &str,
    path: &Path,
    sealer: &Sealer,
) -> StoreResult<IngestReport> {
    let mut transaction = pool.begin().await?;
    let row = sqlx::query_as::<_, (i64, Value)>(
        "SELECT event_offset, progress_json FROM scanrun WHERE id = $1 FOR UPDATE",
    )
    .bind(run_id)
    .fetch_optional(&mut *transaction)
    .await?;
    let Some((offset, stored_progress)) = row else {
        return Err(StoreError::Invalid(format!("run {run_id} not found")));
    };
    let start_offset = u64::try_from(offset).unwrap_or(0);
    let tail = tail_events(path, start_offset).map_err(|error| {
        StoreError::Invalid(format!("failed to read {}: {error}", path.display()))
    })?;
    if tail.records.is_empty() && tail.next_offset == start_offset {
        return Ok(IngestReport {
            offset: start_offset,
            noise: tail.noise,
            ..IngestReport::default()
        });
    }

    let mut next_seq: i64 = sqlx::query_scalar::<_, i64>(
        "SELECT COALESCE(max(seq), 0) FROM runevent WHERE run_id = $1",
    )
    .bind(run_id)
    .fetch_one(&mut *transaction)
    .await?;
    let mut report = IngestReport {
        noise: tail.noise,
        offset: tail.next_offset,
        ..IngestReport::default()
    };
    for record in &tail.records {
        let (event, payload) = prepared_event(record, sealer);
        next_seq += 1;
        sqlx::query(
            "INSERT INTO runevent (run_id, seq, event, payload_json, created_at)
             VALUES ($1, $2, $3, $4, now())
             ON CONFLICT (run_id, seq) DO UPDATE SET payload_json = EXCLUDED.payload_json",
        )
        .bind(run_id)
        .bind(next_seq)
        .bind(&event)
        .bind(&payload)
        .execute(&mut *transaction)
        .await?;
        report.events += 1;
        match event.as_str() {
            "repo_discovered" => {
                upsert_repository(&mut transaction, run_id, record).await?;
                report.repositories += 1;
            }
            "finding" => {
                let stored = upsert_finding(&mut transaction, run_id, record, sealer).await?;
                report.findings += usize::from(stored);
            }
            _ => {}
        }
    }
    let mut progress = apply_records(Some(&stored_progress), &tail.records);
    if let Some(map) = progress.as_object_mut() {
        let counts = validation_counts_with(&mut *transaction, run_id).await?;
        merge_validation_counts(map, &counts);
        if !map.contains_key("updated_at") {
            map.insert("updated_at".to_owned(), json!(Utc::now().to_rfc3339()));
        }
    }
    sqlx::query("UPDATE scanrun SET event_offset = $2, progress_json = $3 WHERE id = $1")
        .bind(run_id)
        .bind(i64::try_from(tail.next_offset).unwrap_or(i64::MAX))
        .bind(&progress)
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await?;
    Ok(report)
}

/// Upsert every `candidates.csv` row as a `finding` of `run_id`.
///
/// 0.3.0 ran this after the scanner exited so candidates that never made it to
/// a `finding` event (for example the report-only path) are still visible.  The
/// identity is the same `(run_id, fingerprint, repo, path, line, scope)` unique
/// key as the event path, so re-ingesting is idempotent.
///
/// # Errors
///
/// Returns [`StoreError`] on filesystem or database failures.
pub async fn ingest_candidates(
    pool: &PgPool,
    run_id: &str,
    path: &Path,
    sealer: &Sealer,
) -> StoreResult<usize> {
    let records = read_candidates(path)?;
    if records.is_empty() {
        return Ok(0);
    }
    let mut transaction = pool.begin().await?;
    let mut count = 0_usize;
    for record in &records {
        if upsert_finding(&mut transaction, run_id, record, sealer).await? {
            count += 1;
        }
    }
    transaction.commit().await?;
    Ok(count)
}

async fn upsert_repository(
    transaction: &mut Transaction<'_, Postgres>,
    run_id: &str,
    record: &Value,
) -> StoreResult<()> {
    let full_name = {
        let repo = string_field(record, "repo");
        if repo.is_empty() {
            string_field(record, "full_name")
        } else {
            repo
        }
    };
    if full_name.is_empty() {
        return Ok(());
    }
    let repo_key = full_name.to_ascii_lowercase();
    let metadata = json!({
        "stars": int_field(record, "stars"),
        "forks": int_field(record, "forks"),
        "source": string_field(record, "source"),
    });
    sqlx::query(
        "INSERT INTO repository (full_name, repo_key, web_url, repo_id, created_at, stars, forks,
             fork, source, last_seen_run_id, metadata_json)
         VALUES ($1, $2, $3, NULLIF($4, 0), $5, $6, $7, $8, $9, $10, $11)
         ON CONFLICT (platform, scheme, host, repo_key) DO UPDATE SET
             last_seen_run_id = EXCLUDED.last_seen_run_id,
             created_at = CASE WHEN EXCLUDED.created_at = '' THEN repository.created_at
                               ELSE EXCLUDED.created_at END,
             stars = CASE WHEN EXCLUDED.stars = 0 THEN repository.stars ELSE EXCLUDED.stars END,
             forks = CASE WHEN EXCLUDED.forks = 0 THEN repository.forks ELSE EXCLUDED.forks END,
             fork = EXCLUDED.fork,
             source = CASE WHEN EXCLUDED.source = '' THEN repository.source ELSE EXCLUDED.source END,
             metadata_json = EXCLUDED.metadata_json,
             repo_id = COALESCE(EXCLUDED.repo_id, repository.repo_id)",
    )
    .bind(&full_name)
    .bind(&repo_key)
    .bind(format!("https://gitee.com/{full_name}"))
    .bind(int_field(record, "repo_id"))
    .bind(string_field(record, "created_at"))
    .bind(i32::try_from(int_field(record, "stars")).unwrap_or_default())
    .bind(i32::try_from(int_field(record, "forks")).unwrap_or_default())
    .bind(record.get("fork").and_then(Value::as_bool).unwrap_or(false))
    .bind(string_field(record, "source"))
    .bind(run_id)
    .bind(metadata)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn upsert_finding(
    transaction: &mut Transaction<'_, Postgres>,
    run_id: &str,
    record: &Value,
    sealer: &Sealer,
) -> StoreResult<bool> {
    let fingerprint = string_field(record, "fingerprint");
    let raw_key = string_field(record, "raw_key");
    if fingerprint.is_empty() && raw_key.is_empty() {
        return Ok(false);
    }
    let repo = string_field(record, "repo");
    let path = string_field(record, "path");
    let line = int_field(record, "line");
    let scope = string_field(record, "scope");
    let masked_key = if raw_key.is_empty() {
        string_field(record, "masked_key")
    } else {
        crate::crypto::mask_key(&raw_key)
    };
    let raw_encrypted = sealer.seal(&raw_key);
    let line_text = string_field(record, "line_text");
    let line_encrypted = sealer.seal(&line_text);
    let stored_provider = string_field(record, "provider");
    let inferred = infer_provider_from_key(&raw_key);
    let provider = if inferred.is_empty() {
        stored_provider
    } else {
        inferred.to_owned()
    };
    let base_confidence = float_field(record, "confidence");
    // The CLI's `candidates.csv` is intentionally the 0.3.0 report shape and
    // does not carry the candidate-policy columns. Re-run the same classifier
    // the scanner uses so the panel's fake filter and candidate labels are not
    // blank: without this every placeholder looked UNVERIFIED forever.
    let policy = (!raw_key.is_empty()).then(|| {
        classify_candidate(
            &raw_key,
            &path,
            &line_text,
            &line_text,
            &provider,
            &FakeFilterConfig::default(),
        )
    });
    let recorded_status = string_field(record, "status");
    let recorded_reasons = string_list_field(record, "reasons");
    let low_confidence_reason = recorded_reasons
        .iter()
        .any(|reason| reason == "below_min_confidence");
    let recorded_low_confidence =
        recorded_status == LegacyStatus::LowConfidence.as_str() || low_confidence_reason;
    let is_canary = bool_field(record, "is_canary") || recorded_status == "CANARY";
    let status = if is_canary {
        "CANARY".to_owned()
    } else if recorded_low_confidence {
        LegacyStatus::LowConfidence.as_str().to_owned()
    } else if policy
        .as_ref()
        .is_some_and(|policy| policy.candidate_class == CandidateClass::ContextSuspect)
    {
        // Test/example/build context: keep the richer label but hide it from
        // the default survivor list, matching the operator-facing fake filter.
        "LOW_CONFIDENCE".to_owned()
    } else {
        policy.as_ref().map_or_else(
            || {
                if recorded_status.is_empty() {
                    "UNVERIFIED".to_owned()
                } else {
                    recorded_status.clone()
                }
            },
            |policy| policy.status.as_str().to_owned(),
        )
    };
    let candidate_class = policy.as_ref().map_or_else(
        || string_field(record, "candidate_class"),
        |policy| policy.candidate_class.as_str().to_owned(),
    );
    let key_verdict = policy.as_ref().map_or_else(
        || string_field(record, "key_verdict"),
        |policy| policy.key_verdict.as_str().to_owned(),
    );
    let context_class = policy.as_ref().map_or_else(
        || string_field(record, "context_class"),
        |policy| policy.context_class.as_str().to_owned(),
    );
    let candidate_reasons = policy.as_ref().map_or_else(
        || {
            record
                .get("candidate_reasons")
                .cloned()
                .unwrap_or_else(|| json!([]))
        },
        |policy| json!(policy.reasons),
    );
    let context_flags = policy.as_ref().map_or_else(
        || {
            record
                .get("context_flags")
                .cloned()
                .unwrap_or_else(|| json!([]))
        },
        |policy| json!(policy.context_flags),
    );
    let filter_version = policy.as_ref().map_or_else(
        || string_field(record, "filter_version"),
        |policy| policy.filter_version.clone(),
    );
    let confidence = policy.as_ref().map_or(base_confidence, |policy| {
        (base_confidence - policy.confidence_penalty).max(0.0)
    });
    let status_for_row = if status.is_empty() {
        "UNVERIFIED".to_owned()
    } else {
        status
    };
    let mut stored_reasons = record
        .get("reasons")
        .cloned()
        .unwrap_or_else(|| candidate_reasons.clone());
    if low_confidence_reason {
        if let Some(reasons) = stored_reasons.as_array_mut() {
            if !reasons
                .iter()
                .any(|reason| reason == "below_min_confidence")
            {
                reasons.push(json!("below_min_confidence"));
            }
        }
    }
    let inserted = sqlx::query(
        "INSERT INTO finding (run_id, repo, repo_source, provider, key_type,
             candidate_class, key_verdict, context_class, context_flags_json,
             candidate_reasons_json, filter_version, status, reasons_json,
             raw_key_encrypted, line_text_encrypted, masked_key, fingerprint, blob_oid, path, line,
             scope, confidence, match_reason, discovery_query, validation_status,
             validation_method, quota_status, quota_kind, quota_raw, created_at, is_canary)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
             $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28, $29, now(), $31)
         ON CONFLICT (run_id, fingerprint, repo, path, line, scope) DO UPDATE SET
             candidate_class = EXCLUDED.candidate_class,
             key_verdict = EXCLUDED.key_verdict,
             context_class = EXCLUDED.context_class,
             context_flags_json = EXCLUDED.context_flags_json,
             candidate_reasons_json = EXCLUDED.candidate_reasons_json,
             filter_version = EXCLUDED.filter_version,
             status = CASE
                 WHEN EXCLUDED.status = ANY($30) THEN EXCLUDED.status
                 WHEN finding.validation_status NOT IN ('', 'CHECKING', 'PENDING', 'UNKNOWN', 'RATE_LIMITED')
                     THEN finding.status
                 ELSE EXCLUDED.status
             END,
             is_canary = finding.is_canary OR EXCLUDED.is_canary,
             reasons_json = EXCLUDED.reasons_json,
             masked_key = EXCLUDED.masked_key,
             confidence = EXCLUDED.confidence,
             raw_key_encrypted = CASE WHEN EXCLUDED.raw_key_encrypted = ''
                                      THEN finding.raw_key_encrypted
                                      ELSE EXCLUDED.raw_key_encrypted END,
             line_text_encrypted = CASE WHEN EXCLUDED.line_text_encrypted = ''
                                        THEN finding.line_text_encrypted
                                        ELSE EXCLUDED.line_text_encrypted END,
             provider = CASE WHEN EXCLUDED.provider = '' THEN finding.provider
                             ELSE EXCLUDED.provider END,
             validation_status = CASE WHEN EXCLUDED.validation_status = ''
                                      THEN finding.validation_status
                                      ELSE EXCLUDED.validation_status END
         RETURNING id, run_id, provider, fingerprint, status, candidate_class, key_verdict,
             confidence, reasons_json, is_canary",
    )
    .bind(run_id)
    .bind(&repo)
    .bind(string_field(record, "repo_source"))
    .bind(&provider)
    .bind(string_field(record, "key_type"))
    .bind(&candidate_class)
    .bind(&key_verdict)
    .bind(&context_class)
    .bind(&context_flags)
    .bind(&candidate_reasons)
    .bind(&filter_version)
    .bind(&status_for_row)
    .bind(&stored_reasons)
    .bind(raw_encrypted)
    .bind(line_encrypted)
    .bind(masked_key)
    .bind(&fingerprint)
    .bind(string_field(record, "blob_oid"))
    .bind(path)
    .bind(i32::try_from(line).unwrap_or_default())
    .bind(scope)
    .bind(confidence)
    .bind(string_field(record, "match_reason"))
    .bind(string_field(record, "discovery_query"))
    .bind(string_field(record, "validation_status"))
    .bind(string_field(record, "validation_method"))
    .bind(string_field(record, "quota_status"))
    .bind(string_field(record, "quota_kind"))
    .bind(string_field(record, "quota_raw"))
    .bind(FAKE_STATUSES.to_vec())
    .bind(is_canary)
    .fetch_one(&mut **transaction)
    .await?;
    let finding_id: i64 = inserted.try_get("id")?;
    let reasons: Json<Vec<String>> = inserted.try_get("reasons_json")?;
    let validation = ValidationInput {
        run_id: inserted.try_get("run_id")?,
        finding_id,
        provider: inserted.try_get("provider")?,
        fingerprint: inserted.try_get("fingerprint")?,
        route_options_hash: String::new(),
        route_context_hash: String::new(),
        confidence: inserted.try_get("confidence")?,
        reasons: reasons.0,
        is_canary: inserted.try_get("is_canary")?,
        status: inserted.try_get("status")?,
        candidate_class: inserted.try_get("candidate_class")?,
        key_verdict: inserted.try_get("key_verdict")?,
    };
    // The finding insert and automatic group membership commit or roll back
    // together. `enqueue_member` re-reads this row, so its persisted gate is
    // authoritative even though these fields came from the upsert.
    if enqueue_member(transaction, &validation, AUTO_VALIDATION_MIN_CONFIDENCE)
        .await?
        .is_none()
    {
        sqlx::query(
            "UPDATE validationmember
             SET state = 'cancelled',
                 cancel_requested_at = COALESCE(cancel_requested_at, now())
             WHERE finding_id = $1
               AND state = 'queued'",
        )
        .bind(finding_id)
        .execute(&mut **transaction)
        .await?;
    }
    // The legacy worker is retired. Drop only a stale per-finding outbox row
    // so an old process cannot probe this finding a second time.
    sqlx::query("DELETE FROM validationjob WHERE finding_id = $1")
        .bind(finding_id)
        .execute(&mut **transaction)
        .await?;
    Ok(true)
}

/// Read the per-query statistics from a `keyword-engine.json` snapshot.
///
/// The file is run-local, so a missing snapshot is an empty projection rather
/// than an error. Only fields present in the `keywordstat` schema are exposed;
/// scheduler-only fields stay in the engine state.
pub fn read_keyword_stats(run_id: &str, path: &Path) -> StoreResult<Vec<KeywordRow>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(StoreError::Invalid(format!(
                "failed to read {}: {error}",
                path.display()
            )));
        }
    };
    let root: Value = serde_json::from_str(&text).map_err(|error| {
        StoreError::Invalid(format!(
            "failed to decode keyword snapshot {}: {error}",
            path.display()
        ))
    })?;
    let Some(stats) = root.get("stats").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::with_capacity(stats.len());
    for (query, stat) in stats {
        if query.trim().is_empty() {
            continue;
        }
        let runs = stat.get("runs").and_then(Value::as_u64).unwrap_or(0);
        let hits = stat.get("hits").and_then(Value::as_u64).unwrap_or(0);
        let score = stat
            .get("score")
            .and_then(Value::as_f64)
            .unwrap_or_else(|| hits as f64 / runs.max(1) as f64);
        rows.push(KeywordRow {
            id: 0,
            run_id: run_id.to_owned(),
            query: query.clone(),
            score,
            runs: clamp_i64_i32(runs),
            hits: clamp_i64_i32(hits),
            scans: clamp_i64_i32(stat.get("scans").and_then(Value::as_u64).unwrap_or(0)),
            survivors: clamp_i64_i32(stat.get("survivors").and_then(Value::as_u64).unwrap_or(0)),
            validated: clamp_i64_i32(stat.get("validated").and_then(Value::as_u64).unwrap_or(0)),
            valid: clamp_i64_i32(stat.get("valid").and_then(Value::as_u64).unwrap_or(0)),
            invalid: clamp_i64_i32(stat.get("invalid").and_then(Value::as_u64).unwrap_or(0)),
            unverifiable: clamp_i64_i32(
                stat.get("unverifiable")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ),
            validation_done: clamp_i64_i32(
                stat.get("validation_done")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| stat.get("validated").and_then(Value::as_u64).unwrap_or(0)),
            ),
            failure_timeouts: clamp_i64_i32(
                stat.get("failure_timeouts")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            ),
            family_key: String::new(),
            high_value: clamp_i64_i32(stat.get("high_value").and_then(Value::as_u64).unwrap_or(0)),
            cooldown: clamp_i64_i32(stat.get("cooldown").and_then(Value::as_u64).unwrap_or(0)),
            last_hit: stat
                .get("last_hit")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            recent: stat.get("recent").cloned().unwrap_or_else(|| json!([])),
        });
    }
    Ok(rows)
}

fn clamp_i64_i32(value: u64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// Project a run-local keyword snapshot into `keywordstat`.
///
/// Re-ingesting the same run upserts the same `(run_id, query)` rows, so a
/// watcher retry cannot duplicate keyword statistics.
pub async fn ingest_keyword_stats(pool: &PgPool, run_id: &str, path: &Path) -> StoreResult<usize> {
    let rows = read_keyword_stats(run_id, path)?;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut transaction = pool.begin().await?;
    for row in &rows {
        sqlx::query(
            "INSERT INTO keywordstat
                 (run_id, query, score, runs, hits, scans, survivors, validated,
                  valid, invalid, unverifiable, validation_done, high_value,
                  failure_timeouts, family_key, validation_revision, legacy_validation,
                  cooldown, last_hit, recent_json)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20)
             ON CONFLICT (run_id, query) DO UPDATE SET
                 score = EXCLUDED.score,
                 runs = EXCLUDED.runs,
                 hits = EXCLUDED.hits,
                 scans = EXCLUDED.scans,
                 survivors = EXCLUDED.survivors,
                 cooldown = EXCLUDED.cooldown,
                 last_hit = EXCLUDED.last_hit,
                 recent_json = EXCLUDED.recent_json",
        )
        .bind(&row.run_id)
        .bind(&row.query)
        .bind(row.score)
        .bind(row.runs)
        .bind(row.hits)
        .bind(row.scans)
        .bind(row.survivors)
        .bind(row.validated)
        .bind(row.valid)
        .bind(row.invalid)
        .bind(row.unverifiable)
        .bind(row.validation_done)
        .bind(row.high_value)
        .bind(row.failure_timeouts)
        .bind(&row.family_key)
        .bind(0_i64)
        .bind(false)
        .bind(row.cooldown)
        .bind(&row.last_hit)
        .bind(Json(row.recent.clone()))
        .execute(&mut *transaction)
        .await?;
    }
    refresh_keyword_validation_projection(&mut transaction, run_id).await?;
    transaction.commit().await?;
    Ok(rows.len())
}

async fn refresh_keyword_validation_projection(
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: &str,
) -> StoreResult<()> {
    sqlx::query(
        "WITH latest AS (
             SELECT DISTINCT ON (finding_id)
                    finding_id, discovery_query, bucket, generation
               FROM keywordfeedback
              WHERE run_id = $1
              ORDER BY finding_id, generation DESC
         ),
         agg AS (
             SELECT discovery_query,
                    count(*) FILTER (WHERE bucket = 'valid')::int AS valid_count,
                    count(*) FILTER (WHERE bucket = 'invalid')::int AS invalid_count,
                    count(*) FILTER (WHERE bucket = 'unverifiable')::int AS unverifiable_count,
                    max(generation) AS revision
               FROM latest
              GROUP BY discovery_query
         )
         UPDATE keywordstat AS k
            SET valid = agg.valid_count,
                invalid = agg.invalid_count,
                unverifiable = agg.unverifiable_count,
                validation_done = agg.valid_count + agg.invalid_count + agg.unverifiable_count,
                validated = agg.valid_count + agg.invalid_count + agg.unverifiable_count,
                validation_revision = GREATEST(k.validation_revision, agg.revision),
                legacy_validation = false
           FROM agg
          WHERE k.run_id = $1
            AND k.query = agg.discovery_query
            AND k.validation_revision < agg.revision",
    )
    .bind(run_id)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Refresh `scanrun.summary_json` from `out/report.json` (0.3.0 `ingest_report`).
///
/// Returns the stored envelope, or `None` when the artifact is absent or not
/// valid JSON (the previous summary then stays in place).
///
/// # Errors
///
/// Returns [`StoreError`] when the database write fails.
pub async fn store_report_summary(
    pool: &PgPool,
    run_id: &str,
    out_dir: &Path,
) -> StoreResult<Option<Value>> {
    let Some(summary) = read_report_summary(out_dir) else {
        return Ok(None);
    };
    sqlx::query("UPDATE scanrun SET summary_json = $2 WHERE id = $1")
        .bind(run_id)
        .bind(&summary)
        .execute(pool)
        .await?;
    Ok(Some(summary))
}

/// Read `out/report.json` as the `scanrun.summary_json` envelope.
///
/// Shared by the PostgreSQL and in-memory stores; a missing or malformed
/// artifact yields `None` exactly like 0.3.0's `ingest_report`.
#[must_use]
pub fn read_report_summary(out_dir: &Path) -> Option<Value> {
    let path = out_dir.join("report.json");
    let text = std::fs::read_to_string(&path).ok()?;
    let report = match serde_json::from_str::<Value>(&text) {
        Ok(report) => report,
        Err(error) => {
            warn!(path = %path.display(), %error, "report.json is not valid JSON");
            return None;
        }
    };
    Some(summary_envelope(&report))
}

/// Count fake-status findings per run, for the `validation_*` progress keys.
///
/// # Errors
///
/// Returns [`StoreError`] when the database read fails.
pub async fn validation_counts(pool: &PgPool, run_id: &str) -> StoreResult<BTreeMap<String, i64>> {
    validation_counts_with(pool, run_id).await
}

/// [`validation_counts`] over any PostgreSQL executor (pool or transaction).
///
/// # Errors
///
/// Returns [`StoreError`] when the database read fails.
pub async fn validation_counts_with<'e, E>(
    executor: E,
    run_id: &str,
) -> StoreResult<BTreeMap<String, i64>>
where
    E: sqlx::Executor<'e, Database = Postgres>,
{
    let rows = sqlx::query_as::<_, (String, i64)>(
        "WITH bucketed AS (
             SELECT CASE
                        WHEN f.status = ANY($2) THEN 'fake'
                        WHEN f.validation_status = 'CHECKING'
                             OR group_state = 'claimed' THEN 'checking'
                        WHEN f.validation_status = 'VALID' THEN 'valid'
                        WHEN f.validation_status IN ('INVALID', 'FORBIDDEN', 'RATE_LIMITED')
                             THEN 'invalid'
                        WHEN f.validation_status = ''
                             AND group_state = 'dead' THEN 'unverifiable'
                        WHEN f.validation_status = ''
                             AND f.candidate_class = 'CANDIDATE'
                             AND f.key_verdict = 'FORMAT_VALID'
                             AND group_state IN ('', 'queued') THEN 'pending'
                        WHEN f.validation_status = '' THEN 'unverifiable'
                        ELSE 'unverifiable'
                    END AS bucket
             FROM finding f
             LEFT JOIN LATERAL (
                 SELECT g.state AS group_state
                 FROM validationmember m
                 JOIN validationgroup g ON g.id = m.group_id
                 WHERE m.finding_id = f.id
                 ORDER BY g.id DESC
                 LIMIT 1
             ) latest ON true
             WHERE f.run_id = $1
         )
         SELECT bucket, count(*) FROM bucketed GROUP BY bucket",
    )
    .bind(run_id)
    .bind(FAKE_STATUSES.to_vec())
    .fetch_all(executor)
    .await?;
    Ok(rows.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    use sqlx::PgPool;

    use crate::db::Db;

    fn unique(label: &str) -> String {
        format!(
            "validation-ingest-{label}-{}",
            uuid::Uuid::new_v4().simple()
        )
    }

    #[test]
    fn keyword_snapshot_projects_the_schema_subset_and_is_idempotent() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("keyword-engine.json");
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&json!({
                "queries": ["alpha"],
                "stats": {
                    "alpha": {
                        "runs": 4,
                        "hits": 2,
                        "scans": 3,
                        "survivors": 1,
                        "validated": 1,
                        "valid": 1,
                        "high_value": 0,
                        "cooldown": 0,
                        "last_hit": "2026-12-09 12:00:00",
                        "recent": [0, 2]
                    }
                }
            }))
            .expect("json"),
        )
        .expect("write snapshot");

        let first = read_keyword_stats("run-a", &path).expect("first projection");
        let second = read_keyword_stats("run-a", &path).expect("second projection");
        assert_eq!(first, second, "reading a complete snapshot is idempotent");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].query, "alpha");
        assert_eq!(first[0].score, 0.5);
        assert_eq!(first[0].survivors, 1);
        assert_eq!(first[0].recent, json!([0, 2]));
        assert!(
            read_keyword_stats("run-a", &directory.path().join("missing.json"))
                .expect("missing snapshot")
                .is_empty()
        );
    }

    async fn postgres_pool() -> Option<PgPool> {
        let Some(url) = std::env::var("AKC_TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
        else {
            let _ = writeln!(
                std::io::stderr(),
                "SKIP: AKC_TEST_DATABASE_URL is not set; PostgreSQL ingest tests were not run."
            );
            return None;
        };
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        Some(db.pool().clone())
    }

    fn eligible_key() -> String {
        ["sk-", "J9k0L1m2N3p4Q5r6"].concat()
    }

    fn finding_record(
        raw_key: &str,
        fingerprint: &str,
        path: &str,
        confidence: f64,
        is_canary: bool,
    ) -> Value {
        json!({
            "event": "finding",
            "repo": "validation-ingest/repo",
            "repo_source": "keyword",
            "provider": "openai",
            "key_type": "openai_key",
            "status": "UNVERIFIED",
            "reasons": [],
            "raw_key": raw_key,
            "fingerprint": fingerprint,
            "path": path,
            "line": 7,
            "line_text": "",
            "scope": "head",
            "confidence": confidence,
            "is_canary": is_canary,
        })
    }

    fn finding_record_with_metadata(
        raw_key: &str,
        fingerprint: &str,
        path: &str,
        confidence: f64,
        is_canary: bool,
        status: &str,
        reasons: Value,
    ) -> Value {
        let mut record = finding_record(raw_key, fingerprint, path, confidence, is_canary);
        record["status"] = json!(status);
        record["reasons"] = reasons;
        record
    }

    async fn seed_run(pool: &PgPool, run_id: &str) {
        sqlx::query(
            "INSERT INTO scanrun (id, status, pipeline_mode)
             VALUES ($1, 'running', 'queue')",
        )
        .bind(run_id)
        .execute(pool)
        .await
        .expect("insert test run");
    }

    async fn cleanup(pool: &PgPool, run_id: &str, fingerprints: &[String]) {
        let mut transaction = pool.begin().await.expect("begin cleanup");
        sqlx::query("DELETE FROM validationgroup WHERE fingerprint = ANY($1)")
            .bind(fingerprints)
            .execute(&mut *transaction)
            .await
            .expect("delete validation groups");
        sqlx::query("DELETE FROM finding WHERE run_id = $1")
            .bind(run_id)
            .execute(&mut *transaction)
            .await
            .expect("delete findings");
        sqlx::query("DELETE FROM scanrun WHERE id = $1")
            .bind(run_id)
            .execute(&mut *transaction)
            .await
            .expect("delete run");
        transaction.commit().await.expect("commit cleanup");
    }

    fn record(event: &str) -> Value {
        json!({"event": event, "ts": "2026-12-06T10:00:00+00:00"})
    }

    #[test]
    fn tail_reads_only_complete_lines_and_stops_at_the_partial_one() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("events.jsonl");
        let mut file = std::fs::File::create(&path).expect("create");
        writeln!(
            file,
            "{}",
            json!({"event": "pipeline_start", "max_repos": 10})
        )
        .expect("write");
        write!(file, "{}", json!({"event": "repo_scan_start"})).expect("partial write");
        file.flush().expect("flush");

        let first = tail_events(&path, 0).expect("tail");
        assert_eq!(first.records.len(), 1);
        assert!(first.next_offset > 0);
        let second = tail_events(&path, first.next_offset).expect("tail");
        assert!(second.records.is_empty());
        assert_eq!(second.next_offset, first.next_offset);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        writeln!(file).expect("newline");
        let third = tail_events(&path, first.next_offset).expect("tail");
        assert_eq!(third.records.len(), 1);
        assert_eq!(third.records[0]["event"], "repo_scan_start");
    }

    #[test]
    fn noise_events_are_counted_not_returned() {
        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("events.jsonl");
        let content = [
            record("file_scanned"),
            record("file_skipped"),
            record("repo_scan_done"),
        ]
        .iter()
        .map(|record| record.to_string())
        .collect::<Vec<String>>()
        .join("\n");
        std::fs::write(&path, format!("{content}\n")).expect("write");
        let tail = tail_events(&path, 0).expect("tail");
        assert_eq!(tail.noise, 2);
        assert_eq!(tail.records.len(), 1);
        assert_eq!(tail.records[0]["event"], "repo_scan_done");
    }

    #[test]
    fn missing_files_are_not_an_error() {
        let directory = tempfile::tempdir().expect("tempdir");
        let tail = tail_events(&directory.path().join("absent.jsonl"), 0).expect("tail");
        assert!(tail.records.is_empty());
        assert_eq!(tail.next_offset, 0);
    }

    #[test]
    fn progress_counts_repositories_and_findings() {
        let mut progress = Map::new();
        apply_progress_event(
            &mut progress,
            &json!({"event": "pipeline_start", "max_repos": 5, "discovery_mode": "auto",
                    "scan_mode": "head"}),
        );
        apply_progress_event(
            &mut progress,
            &json!({"event": "repo_scan_start", "repo": "a/b"}),
        );
        apply_progress_event(
            &mut progress,
            &json!({"event": "repo_scan_done", "repo": "a/b", "progressed": 1, "raw": 2,
                    "fake": 1}),
        );
        apply_progress_event(
            &mut progress,
            &json!({"event": "finding", "repo": "a/b", "raw_key": "sk-live"}),
        );
        apply_progress_event(
            &mut progress,
            &json!({"event": "pipeline_done", "repos": 1, "raw": 2, "fake": 1, "unique": 1}),
        );
        assert_eq!(progress["max_repos"], 5);
        assert_eq!(progress["started"], 1);
        assert_eq!(progress["completed"], 1);
        assert_eq!(progress["raw_candidates"], 2);
        assert_eq!(progress["survivors"], 1);
        assert_eq!(progress["finished"], true);
    }

    #[test]
    fn discovery_progress_updates_the_live_projection_without_finishing() {
        let progress = progress_from_records(&[
            json!({"event": "pipeline_start", "max_repos": 10, "scan_mode": "head",
                   "discovery_mode": "keyword", "ts": "2026-12-07T00:00:00+00:00"}),
            json!({"event": "discovery_progress", "stage": "widget", "query": "openai api key",
                   "queries": 1073, "queries_run": 4, "channel": "keyword",
                   "requests": 7, "hits": 12, "discovered": 1, "gated": 3,
                   "elapsed_s": 1.5, "ts": "2026-12-07T00:00:02+00:00"}),
        ]);

        assert_eq!(progress["discovery_stage"], "widget");
        assert_eq!(progress["discovery_query"], "openai api key");
        assert_eq!(progress["discovery_queries"], 1073);
        assert_eq!(progress["discovery_queries_run"], 4);
        assert_eq!(progress["discovery_channel"], "keyword");
        assert_eq!(progress["discovery_requests"], 7);
        assert_eq!(progress["discovery_hits"], 12);
        assert_eq!(progress["discovered"], 1);
        assert_eq!(progress["finished"], false);
        assert_eq!(progress["updated_at"], "2026-12-07T00:00:02+00:00");
    }

    #[test]
    fn discovery_terminal_reason_reaches_the_live_progress_projection() {
        let progress = progress_from_records(&[
            json!({"event": "pipeline_start", "max_repos": 500, "scan_mode": "head",
                   "discovery_mode": "keyword", "ts": "2026-12-07T00:00:00+00:00"}),
            json!({"event": "discovery_progress", "stage": "done", "channel": "keyword",
                   "query": "", "page": 0, "queries": 1073, "queries_run": 5,
                   "discovered": 215, "gated": 12, "terminal_reason": "max_repos_reached",
                   "ts": "2026-12-07T00:00:10+00:00"}),
            json!({"event": "discovery_done", "discovered": 215,
                   "completion_reason": "max_repos_reached",
                   "health": {"stats": {"terminal_reason": "max_repos_reached"}},
                   "ts": "2026-12-07T00:00:11+00:00"}),
        ]);

        assert_eq!(progress["discovery_terminal_reason"], "max_repos_reached");
        assert_eq!(progress["discovery_completion_reason"], "max_repos_reached");
        assert_eq!(progress["completion_reason"], "max_repos_reached");
    }

    #[test]
    fn completion_uses_target_repos_before_the_acceptance_budget() {
        let params = json!({"max_repos": 600, "target_success": 500});
        let progress = json!({
            "completed": 500,
            "target_repos": 500,
            "shortfall": 0,
            "completion_reason": "target_reached"
        });
        let (status, error) = classify_finish(&params, &progress, &json!({}), Some(0), false);
        assert_eq!(status, "completed");
        assert!(error.is_empty());
    }

    #[test]
    fn an_acceptance_budget_shortfall_does_not_claim_keyword_exhaustion() {
        let params = json!({"max_repos": 600, "target_success": 500});
        let progress = json!({
            "completed": 215,
            "target_repos": 500,
            "shortfall": 285,
            "completion_reason": "max_repos_reached"
        });
        let (status, error) = classify_finish(&params, &progress, &json!({}), Some(0), false);
        assert_eq!(status, "partial");
        assert!(error.contains("已完成 215/500"), "{error}");
        assert!(error.contains("接受预算已用尽"), "{error}");
        assert!(!error.contains("关键词供给已耗尽"), "{error}");
    }

    #[test]
    fn completion_rules_follow_the_panel_contract() {
        let params = json!({"max_repos": 5});
        // shortfall -> partial with a Chinese summary
        let (status, error) = classify_finish(
            &params,
            &json!({"completed": 2}),
            &json!({}),
            Some(0),
            false,
        );
        assert_eq!(status, "partial");
        assert!(error.contains("未达到目标仓库数"));
        // met the target -> completed
        let (status, error) = classify_finish(
            &params,
            &json!({"completed": 5}),
            &json!({}),
            Some(0),
            false,
        );
        assert_eq!(status, "completed");
        assert!(error.is_empty());
        // summary fallback
        let (status, _) = classify_finish(
            &params,
            &json!({}),
            &json!({"summary": {"repos_scanned": 5}}),
            Some(0),
            false,
        );
        assert_eq!(status, "completed");
        // stopped wins over the exit code
        let (status, _) =
            classify_finish(&params, &json!({"completed": 1}), &json!({}), Some(0), true);
        assert_eq!(status, "stopped");
        // non-zero exit code -> failed
        let (status, error) = classify_finish(
            &params,
            &json!({"completed": 5}),
            &json!({}),
            Some(3),
            false,
        );
        assert_eq!(status, "failed");
        assert_eq!(error, "scanner exited with code 3");
        // manual runs are never partial
        let (status, _) = classify_finish(
            &json!({"max_repos": 5, "repos": ["a/b"]}),
            &json!({"completed": 1}),
            &json!({}),
            Some(0),
            false,
        );
        assert_eq!(status, "completed");
    }

    #[test]
    fn a_partial_repository_failure_is_not_a_failed_run() {
        let params = json!({"max_repos": 500});
        let progress = json!({"completed": 10, "target_repos": 500});
        let summary = json!({
            "summary": {
                "status": "partial",
                "repos_done": 9,
                "repos_failed": 1
            }
        });

        let (status, error) = classify_finish(&params, &progress, &summary, Some(1), false);
        assert_eq!(status, "partial");
        assert!(error.contains("失败 1 个"), "{error}");
        assert!(error.contains("继续扫描其余仓库"), "{error}");
    }

    #[test]
    fn ineligible_candidates_are_not_reported_as_validation_pending() {
        assert_eq!(
            validation_bucket("UNVERIFIED", "CANDIDATE", "FORMAT_INVALID", ""),
            "unverifiable"
        );
        assert_eq!(
            validation_bucket("LOW_CONFIDENCE", "CONTEXT_SUSPECT", "FORMAT_VALID", ""),
            "fake"
        );
        assert_eq!(
            validation_bucket("UNVERIFIED", "CANDIDATE", "FORMAT_VALID", ""),
            "pending"
        );
    }

    #[test]
    fn event_masking_replaces_raw_keys_everywhere() {
        let sealer = Sealer::new("panel-test-secret");
        let record = json!({
            "event": "finding",
            "raw_key": "sk-live-abcdefghijkl",
            "line_text": "TOKEN=sk-live-abcdefghijkl",
            "nested": {"raw_key": "sk-live-abcdefghijkl"},
        });
        let masked = mask_event(&record, &sealer);
        let text = masked.to_string();
        assert!(!text.contains("sk-live-abcdefghijkl"));
        assert!(text.contains("****"));
    }

    #[test]
    fn event_masking_also_masks_nested_object_keys_and_arrays() {
        let sealer = Sealer::new("panel-test-secret");
        let key = ["sk", "-live-", "nested-0123456789"].concat();
        let mut nested = serde_json::Map::new();
        nested.insert(
            key.clone(),
            json!({
                "line_text": format!("TOKEN={key}"),
                "items": [{"quota_raw": key}],
            }),
        );
        let record = json!({"event": "finding", "raw_key": key.clone(), "outer": nested});

        let masked = mask_event(&record, &sealer);
        let text = masked.to_string();
        assert!(!text.contains(&key), "{text}");
        assert!(text.contains("****"), "{text}");
    }

    #[test]
    fn finding_rows_use_v5_policy_and_keep_canaries_out_of_validation() {
        let sealer = Sealer::new("panel-test-secret");
        let valid = "X9y0Z1a2B3c4D5e6".repeat(2);
        let canary = finding_row(
            "run-1",
            &json!({
                "repo": "owner/repo",
                "raw_key": valid,
                "fingerprint": "fp-canary",
                "path": "src/app.rs",
                "line": 7,
                "scope": "head",
                "is_canary": true,
            }),
            &sealer,
        )
        .expect("canary row");
        assert_eq!(canary.status, "CANARY");
        assert_eq!(canary.filter_version, "candidate-policy-v5");
        assert_ne!(canary.raw_key_encrypted, valid);
        assert!(!canary.masked_key.contains(&valid));

        let fake = finding_row(
            "run-1",
            &json!({
                "repo": "owner/repo",
                "raw_key": "sk-your-openai-api-key-here",
                "fingerprint": "fp-fake",
                "path": "src/app.rs",
                "line": 8,
                "scope": "head",
            }),
            &sealer,
        )
        .expect("fake row");
        assert_eq!(fake.candidate_class, "CONFIRMED_FAKE");
        assert_eq!(fake.status, "PLACEHOLDER");
        assert_eq!(fake.key_verdict, "PLACEHOLDER");

        let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let mismatch_key: String = (0..32)
            .map(|index| alphabet[(index * 11 + 3) % alphabet.len()] as char)
            .collect();
        let mismatch = finding_row(
            "run-1",
            &json!({
                "repo": "owner/repo",
                "raw_key": mismatch_key,
                "fingerprint": "fp-mismatch",
                "path": "src/app.rs",
                "provider": "openai",
                "line": 9,
                "scope": "head",
            }),
            &sealer,
        )
        .expect("mismatch row");
        assert_eq!(mismatch.candidate_class, "CANDIDATE");
        assert_eq!(mismatch.status, "UNVERIFIED");
        assert_eq!(mismatch.key_verdict, "FORMAT_INVALID");
        assert_eq!(mismatch.provider, "openai");
        assert_eq!(mismatch.filter_version, "candidate-policy-v5");
    }

    #[test]
    fn summary_envelope_keeps_the_three_sections() {
        let report = json!({"summary": {"repos_scanned": 3, "coverage": {"mode": "head_only"},
                                        "keyword_engine": {"seed_count": 1}}});
        let envelope = summary_envelope(&report);
        assert_eq!(envelope["summary"]["repos_scanned"], 3);
        assert_eq!(envelope["coverage"]["mode"], "head_only");
        assert_eq!(envelope["keyword_engine"]["seed_count"], 1);
    }

    #[test]
    fn finding_upsert_assigns_is_canary_once() {
        let source = include_str!("ingest.rs");
        let update = source
            .split("ON CONFLICT (run_id, fingerprint, repo, path, line, scope) DO UPDATE SET")
            .nth(1)
            .expect("finding conflict clause");
        let assignments = update
            .split("RETURNING")
            .next()
            .expect("finding conflict assignments");
        assert_eq!(assignments.matches("is_canary = ").count(), 1);
    }

    #[tokio::test]
    async fn postgres_ingest_enqueues_eligible_finding_in_the_same_transaction() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("eligible-run");
        let fingerprint = unique("eligible-fingerprint");
        seed_run(&pool, &run_id).await;
        let sealer = Sealer::new("validation-ingest-test-secret");
        let record = finding_record(&eligible_key(), &fingerprint, "src/config.py", 0.95, false);

        let mut transaction = pool.begin().await.expect("begin finding ingest");
        assert!(
            upsert_finding(&mut transaction, &run_id, &record, &sealer)
                .await
                .expect("upsert eligible finding")
        );

        let findings: i64 = sqlx::query_scalar("SELECT count(*) FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&mut *transaction)
            .await
            .expect("count findings in transaction");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&mut *transaction)
                .await
                .expect("count members in transaction");
        let legacy_jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationjob j
             JOIN finding f ON f.id = j.finding_id
             WHERE f.run_id = $1",
        )
        .bind(&run_id)
        .fetch_one(&mut *transaction)
        .await
        .expect("count legacy jobs in transaction");
        let (mode, route_options_hash, route_context_hash, revision): (
            String,
            String,
            String,
            i64,
        ) = sqlx::query_as(
            "SELECT mode, route_options_hash, route_context_hash, member_revision
                 FROM validationgroup WHERE fingerprint = $1",
        )
        .bind(&fingerprint)
        .fetch_one(&mut *transaction)
        .await
        .expect("read automatic group");
        let member_finding: i64 = sqlx::query_scalar(
            "SELECT m.finding_id
             FROM validationmember m
             JOIN finding f ON f.id = m.finding_id
             WHERE f.run_id = $1 AND f.fingerprint = $2",
        )
        .bind(&run_id)
        .bind(&fingerprint)
        .fetch_one(&mut *transaction)
        .await
        .expect("read member finding");
        let finding_id: i64 =
            sqlx::query_scalar("SELECT id FROM finding WHERE run_id = $1 AND fingerprint = $2")
                .bind(&run_id)
                .bind(&fingerprint)
                .fetch_one(&mut *transaction)
                .await
                .expect("read finding id");

        assert_eq!(findings, 1);
        assert_eq!(members, 1);
        assert_eq!(legacy_jobs, 0);
        assert_eq!(mode, "auto");
        assert_eq!(route_options_hash, "");
        assert_eq!(route_context_hash, "");
        assert_eq!(revision, 1);
        assert_eq!(member_finding, finding_id);

        transaction.commit().await.expect("commit finding ingest");
        cleanup(&pool, &run_id, std::slice::from_ref(&fingerprint)).await;
    }

    #[tokio::test]
    async fn postgres_ingest_rejects_all_ineligible_findings_before_enqueue() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("ineligible-run");
        seed_run(&pool, &run_id).await;
        let sealer = Sealer::new("validation-ingest-test-secret");
        let cases = [
            (
                "fake",
                format!("sk-test-{}", eligible_key()),
                "src/config.py",
                0.95,
                false,
            ),
            (
                "context",
                eligible_key(),
                "tests/test_client.py",
                0.95,
                false,
            ),
            ("canary", eligible_key(), "src/config.py", 0.95, true),
            (
                "low-confidence",
                eligible_key(),
                "src/config.py",
                0.6,
                false,
            ),
        ];
        let mut fingerprints = Vec::new();

        for (label, raw_key, path, confidence, is_canary) in cases {
            let fingerprint = unique(&format!("{label}-fingerprint"));
            let mut record = finding_record(&raw_key, &fingerprint, path, confidence, is_canary);
            if label == "low-confidence" {
                record["status"] = json!("LOW_CONFIDENCE");
            }
            let mut transaction = pool.begin().await.expect("begin finding ingest");
            assert!(
                upsert_finding(&mut transaction, &run_id, &record, &sealer)
                    .await
                    .expect("upsert ineligible finding")
            );
            transaction.commit().await.expect("commit finding ingest");
            let persisted_canary: bool =
                sqlx::query_scalar("SELECT is_canary FROM finding WHERE fingerprint = $1")
                    .bind(&fingerprint)
                    .fetch_one(&pool)
                    .await
                    .expect("read persisted canary");
            assert_eq!(persisted_canary, is_canary, "{label}");
            fingerprints.push(fingerprint);
        }

        let groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = ANY($1) AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprints)
        .fetch_one(&pool)
        .await
        .expect("count groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .expect("count members");
        let legacy_jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationjob j
             JOIN finding f ON f.id = j.finding_id
             WHERE f.run_id = $1",
        )
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .expect("count legacy jobs");

        assert_eq!(groups, 0);
        assert_eq!(members, 0);
        assert_eq!(legacy_jobs, 0);
        cleanup(&pool, &run_id, &fingerprints).await;
    }

    #[tokio::test]
    async fn postgres_ingest_repeat_does_not_duplicate_membership_or_revision() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("repeat-run");
        let fingerprint = unique("repeat-fingerprint");
        seed_run(&pool, &run_id).await;
        let sealer = Sealer::new("validation-ingest-test-secret");
        let record = finding_record(&eligible_key(), &fingerprint, "src/config.py", 0.95, false);

        for _ in 0..2 {
            let mut transaction = pool.begin().await.expect("begin finding ingest");
            assert!(
                upsert_finding(&mut transaction, &run_id, &record, &sealer)
                    .await
                    .expect("upsert repeated finding")
            );
            transaction.commit().await.expect("commit repeated ingest");
        }

        let findings: i64 = sqlx::query_scalar("SELECT count(*) FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("count findings");
        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&pool)
                .await
                .expect("count groups");
        let active_groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = $1 AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprint)
        .fetch_one(&pool)
        .await
        .expect("count active groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .expect("count members");
        let revision: i64 = sqlx::query_scalar(
            "SELECT member_revision FROM validationgroup WHERE fingerprint = $1",
        )
        .bind(&fingerprint)
        .fetch_one(&pool)
        .await
        .expect("read member revision");
        let legacy_jobs: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationjob j
             JOIN finding f ON f.id = j.finding_id
             WHERE f.run_id = $1",
        )
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .expect("count legacy jobs");

        assert_eq!(findings, 1);
        assert_eq!(groups, 1);
        assert_eq!(active_groups, 1);
        assert_eq!(members, 1);
        assert_eq!(revision, 1);
        assert_eq!(legacy_jobs, 0);
        cleanup(&pool, &run_id, std::slice::from_ref(&fingerprint)).await;
    }

    #[tokio::test]
    async fn postgres_ingest_preserves_recorded_low_confidence_and_reasons() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("recorded-low-confidence-run");
        seed_run(&pool, &run_id).await;
        let sealer = Sealer::new("validation-ingest-test-secret");
        let cases = [
            ("recorded-status", "LOW_CONFIDENCE", json!([]), false),
            (
                "recorded-reason",
                "UNVERIFIED",
                json!(["below_min_confidence"]),
                true,
            ),
        ];
        let mut fingerprints = Vec::new();

        for (label, status, reasons, reason_recorded) in cases {
            let fingerprint = unique(&format!("{label}-fingerprint"));
            let record = finding_record_with_metadata(
                &eligible_key(),
                &fingerprint,
                "src/config.py",
                0.6,
                false,
                status,
                reasons,
            );
            let mut transaction = pool.begin().await.expect("begin finding ingest");
            assert!(
                upsert_finding(&mut transaction, &run_id, &record, &sealer)
                    .await
                    .expect("upsert low-confidence finding")
            );
            transaction.commit().await.expect("commit finding ingest");

            let (persisted_status, persisted_reasons): (String, Json<Vec<String>>) =
                sqlx::query_as("SELECT status, reasons_json FROM finding WHERE fingerprint = $1")
                    .bind(&fingerprint)
                    .fetch_one(&pool)
                    .await
                    .expect("read persisted low-confidence finding");
            assert_eq!(persisted_status, "LOW_CONFIDENCE", "{label}");
            if reason_recorded {
                assert!(
                    persisted_reasons
                        .0
                        .iter()
                        .any(|reason| reason == "below_min_confidence"),
                    "{label}"
                );
            }
            fingerprints.push(fingerprint);
        }

        let groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = ANY($1) AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprints)
        .fetch_one(&pool)
        .await
        .expect("count active groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .expect("count members");

        assert_eq!(groups, 0);
        assert_eq!(members, 0);
        cleanup(&pool, &run_id, &fingerprints).await;
    }

    #[tokio::test]
    async fn postgres_ingest_accepts_reason_free_unverified_below_half_confidence() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("below-half-confidence-run");
        let fingerprint = unique("below-half-confidence-fingerprint");
        seed_run(&pool, &run_id).await;
        let sealer = Sealer::new("validation-ingest-test-secret");
        let record = finding_record(&eligible_key(), &fingerprint, "src/config.py", 0.49, false);

        let mut transaction = pool.begin().await.expect("begin finding ingest");
        assert!(
            upsert_finding(&mut transaction, &run_id, &record, &sealer)
                .await
                .expect("upsert below-half-confidence finding")
        );
        transaction.commit().await.expect("commit finding ingest");

        let groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = $1 AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprint)
        .fetch_one(&pool)
        .await
        .expect("count active groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .expect("count members");
        assert_eq!(groups, 1);
        assert_eq!(members, 1);
        cleanup(&pool, &run_id, std::slice::from_ref(&fingerprint)).await;
    }

    #[tokio::test]
    async fn postgres_ingest_cancels_member_when_reingest_becomes_ineligible() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let sealer = Sealer::new("validation-ingest-test-secret");
        let cases = ["canary", "fake", "below-min-confidence"];

        for label in cases {
            let run_id = unique(&format!("reingest-{label}-run"));
            let fingerprint = unique(&format!("reingest-{label}-fingerprint"));
            seed_run(&pool, &run_id).await;
            let eligible =
                finding_record(&eligible_key(), &fingerprint, "src/config.py", 0.95, false);
            let mut transaction = pool.begin().await.expect("begin eligible ingest");
            assert!(
                upsert_finding(&mut transaction, &run_id, &eligible, &sealer)
                    .await
                    .expect("upsert eligible finding")
            );
            transaction.commit().await.expect("commit eligible ingest");

            let mut ineligible = eligible.clone();
            match label {
                "canary" => ineligible["is_canary"] = json!(true),
                "fake" => {
                    ineligible["raw_key"] = json!(format!("sk-test-{}", eligible_key()));
                }
                "below-min-confidence" => {
                    ineligible["reasons"] = json!(["below_min_confidence"]);
                }
                _ => unreachable!("known re-ingest cases"),
            }
            let mut transaction = pool.begin().await.expect("begin ineligible re-ingest");
            assert!(
                upsert_finding(&mut transaction, &run_id, &ineligible, &sealer)
                    .await
                    .expect("re-ingest ineligible finding")
            );
            transaction
                .commit()
                .await
                .expect("commit ineligible re-ingest");

            let (state, cancel_requested_at): (String, Option<chrono::DateTime<Utc>>) =
                sqlx::query_as(
                    "SELECT m.state, m.cancel_requested_at
                     FROM validationmember m
                     JOIN finding f ON f.id = m.finding_id
                     WHERE m.run_id = $1 AND f.fingerprint = $2",
                )
                .bind(&run_id)
                .bind(&fingerprint)
                .fetch_one(&pool)
                .await
                .expect("read re-ingested member");
            let queued: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM validationmember m
                 JOIN finding f ON f.id = m.finding_id
                 WHERE m.run_id = $1 AND f.fingerprint = $2 AND m.state = 'queued'",
            )
            .bind(&run_id)
            .bind(&fingerprint)
            .fetch_one(&pool)
            .await
            .expect("count queued members");
            let groups: i64 =
                sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                    .bind(&fingerprint)
                    .fetch_one(&pool)
                    .await
                    .expect("count validation groups");

            assert_eq!(state, "cancelled", "{label}");
            assert!(cancel_requested_at.is_some(), "{label}");
            assert_eq!(queued, 0, "{label}");
            assert_eq!(groups, 1, "{label}");
            cleanup(&pool, &run_id, std::slice::from_ref(&fingerprint)).await;
        }
    }

    #[tokio::test]
    async fn postgres_ingest_rolls_back_finding_and_membership_together() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("rollback-run");
        let fingerprint = unique("rollback-fingerprint");
        seed_run(&pool, &run_id).await;
        let sealer = Sealer::new("validation-ingest-test-secret");
        let record = finding_record(&eligible_key(), &fingerprint, "src/config.py", 0.95, false);
        let mut transaction = pool.begin().await.expect("begin finding ingest");

        assert!(
            upsert_finding(&mut transaction, &run_id, &record, &sealer)
                .await
                .expect("upsert eligible finding")
        );
        let findings: i64 = sqlx::query_scalar("SELECT count(*) FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&mut *transaction)
            .await
            .expect("count findings before failure");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&mut *transaction)
                .await
                .expect("count members before failure");
        assert_eq!(findings, 1);
        assert_eq!(members, 1);

        assert!(
            sqlx::query("SELECT 1 / 0")
                .execute(&mut *transaction)
                .await
                .is_err(),
            "the forced database failure must abort the transaction"
        );
        transaction.rollback().await.expect("rollback ingest");

        let findings: i64 = sqlx::query_scalar("SELECT count(*) FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&pool)
            .await
            .expect("count findings after rollback");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .expect("count members after rollback");
        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&pool)
                .await
                .expect("count groups after rollback");
        assert_eq!(findings, 0);
        assert_eq!(members, 0);
        assert_eq!(groups, 0);
        cleanup(&pool, &run_id, std::slice::from_ref(&fingerprint)).await;
    }
}
