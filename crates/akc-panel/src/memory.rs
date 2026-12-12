//! In-memory panel stores.
//!
//! [`MemoryStore`] implements every panel persistence trait, so the HTTP layer
//! can be exercised end-to-end without PostgreSQL (`SPEC.md` 14).  Tests use it
//! as their fake user/run store; local development can seed it directly.
//!
//! The store is deliberately simple: vectors protected by one mutex, ordered
//! exactly like the SQL queries.  It is not intended for production traffic.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use chrono::{DateTime, Datelike, Utc};
use serde_json::Value;

use crate::crypto::Sealer;
use crate::ingest::{
    IngestReport, apply_progress_event, finding_row, merge_validation_counts, prepared_event,
    read_candidates, read_report_summary, repository_row, tail_events, validation_counts_of,
};
use crate::store::{
    ACTIVE_STATUSES, AuditEntry, AuditFilter, AuditPage, AuditRow, AuditStore, AuthStore,
    DashboardSummary, FAKE_STATUSES, FindingCursor, FindingDedupe, FindingFilter, FindingPage,
    FindingRow, FindingSort, INCOMPLETE_STATUSES, KeywordFilter, KeywordPage, KeywordRow,
    LatestRun, NameCount, NewRun, PanelStore, RUN_REPOSITORY_EVENTS, RepositoryFilter,
    RepositoryPage, RepositoryRow, RunEventRecord, RunFilter, RunFinish, RunPage, RunRecord,
    RunStore, SettingRow, StoreError, StoreResult, UserRecord, ValidationFilter,
    ValidationListItem, ValidationPage, ValidationRow, ValidationWrite, is_active_status,
};

/// A complete in-memory implementation of the panel stores.
#[derive(Debug, Clone, Default)]
pub struct MemoryStore {
    state: Arc<Mutex<MemoryState>>,
}

#[derive(Debug, Default)]
struct MemoryState {
    users: Vec<UserRecord>,
    next_user_id: i64,
    runs: Vec<RunRecord>,
    /// `scanrun.event_offset` per run (Task 5.4).
    event_offsets: HashMap<String, u64>,
    events: HashMap<String, Vec<RunEventRecord>>,
    next_event_id: i64,
    audits: Vec<AuditEntry>,
    findings: Vec<FindingRow>,
    next_finding_id: i64,
    /// Encrypted `credential.raw_key_encrypted` values keyed by credential id.
    credential_ciphertexts: HashMap<i64, String>,
    validations: Vec<ValidationRow>,
    next_validation_id: i64,
    repositories: Vec<RepositoryRow>,
    next_repository_id: i64,
    keywords: Vec<KeywordRow>,
    next_keyword_id: i64,
    settings: Vec<SettingRow>,
}

impl MemoryStore {
    /// Create an empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, MemoryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Insert a login row and return it (id starts at 1).
    pub fn insert_user(&self, username: &str, password_hash: &str) -> UserRecord {
        let mut state = self.lock();
        state.next_user_id += 1;
        let user = UserRecord {
            id: state.next_user_id,
            username: username.to_owned(),
            password_hash: password_hash.to_owned(),
            last_login_at: None,
        };
        state.users.push(user.clone());
        user
    }

    /// Overwrite the status column of one run (test seeding helper).
    pub fn set_run_status(&self, run_id: &str, status: &str) {
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id) {
            run.status = status.to_owned();
        }
    }

    /// Seed one encrypted credential key (test/development helper).
    pub fn insert_credential_key_ciphertext(&self, credential_id: i64, ciphertext: &str) {
        self.lock()
            .credential_ciphertexts
            .insert(credential_id, ciphertext.to_owned());
    }

    /// Append a run event and return it (ids and sequence numbers start at 1).
    pub fn append_event(
        &self,
        run_id: &str,
        event: &str,
        payload: Value,
        created_at: DateTime<Utc>,
    ) -> RunEventRecord {
        let mut state = self.lock();
        state.next_event_id += 1;
        let id = state.next_event_id;
        let seq = state
            .events
            .get(run_id)
            .map_or(1, |events| events.last().map_or(1, |event| event.seq + 1));
        let record = RunEventRecord {
            id,
            seq,
            event: event.to_owned(),
            payload,
            created_at,
        };
        state
            .events
            .entry(run_id.to_owned())
            .or_default()
            .push(record.clone());
        record
    }

    /// Every audit row written so far, in insertion order.
    #[must_use]
    pub fn audits(&self) -> Vec<AuditEntry> {
        self.lock().audits.clone()
    }

    /// Insert a finding row and return its assigned id (test seeding helper).
    ///
    /// The `validation` and `occurrence_count` fields are recomputed on every
    /// query, so they are ignored here.
    pub fn insert_finding(&self, mut finding: FindingRow) -> i64 {
        let mut state = self.lock();
        state.next_finding_id += 1;
        finding.id = state.next_finding_id;
        finding.validation = None;
        finding.occurrence_count = 1;
        state.findings.push(finding);
        state.next_finding_id
    }

    /// Insert a validation record and return its assigned id.
    pub fn insert_validation(&self, mut validation: ValidationRow) -> i64 {
        let mut state = self.lock();
        state.next_validation_id += 1;
        validation.id = state.next_validation_id;
        state.validations.push(validation);
        state.next_validation_id
    }

    /// Insert a repository row and return its assigned id.
    pub fn insert_repository(&self, mut repository: RepositoryRow) -> i64 {
        let mut state = self.lock();
        state.next_repository_id += 1;
        repository.id = state.next_repository_id;
        state.repositories.push(repository);
        state.next_repository_id
    }

    /// Insert a keyword statistic and return its assigned id.
    pub fn insert_keyword(&self, mut keyword: KeywordRow) -> i64 {
        let mut state = self.lock();
        state.next_keyword_id += 1;
        keyword.id = state.next_keyword_id;
        state.keywords.push(keyword);
        state.next_keyword_id
    }

    /// Upsert one `appsetting` row (test seeding helper).
    pub fn set_setting(&self, key: &str, value: &str, encrypted: bool) {
        let mut state = self.lock();
        let now = Utc::now();
        match state.settings.iter_mut().find(|item| item.key == key) {
            Some(item) => {
                item.value = value.to_owned();
                item.encrypted = encrypted;
                item.updated_at = now;
            }
            None => state.settings.push(SettingRow {
                key: key.to_owned(),
                value: value.to_owned(),
                encrypted,
                updated_at: now,
            }),
        }
    }

    /// Every run row, in insertion order.
    #[must_use]
    pub fn runs(&self) -> Vec<RunRecord> {
        self.lock().runs.clone()
    }

    /// Every finding row, in insertion order (test inspection helper).
    #[must_use]
    pub fn findings(&self) -> Vec<FindingRow> {
        self.lock().findings.clone()
    }

    /// Every repository row, in insertion order (test inspection helper).
    #[must_use]
    pub fn repositories(&self) -> Vec<RepositoryRow> {
        self.lock().repositories.clone()
    }

    /// The stored `scanrun.event_offset` of a run (`0` when unset).
    #[must_use]
    pub fn event_offset(&self, run_id: &str) -> u64 {
        self.lock().event_offsets.get(run_id).copied().unwrap_or(0)
    }

    /// Upsert one finding by the `(run, fingerprint, repo, path, line, scope)`
    /// unique key, merging non-empty fields like the PostgreSQL statement.
    fn upsert_finding_record(state: &mut MemoryState, mut row: FindingRow) {
        let identity = |candidate: &FindingRow| {
            candidate.run_id == row.run_id
                && candidate.fingerprint == row.fingerprint
                && candidate.repo == row.repo
                && candidate.path == row.path
                && candidate.line == row.line
                && candidate.scope == row.scope
        };
        if let Some(index) = state.findings.iter().position(identity) {
            let existing = &mut state.findings[index];
            if !row.repo_source.is_empty() {
                existing.repo_source = row.repo_source;
            }
            if !row.provider.is_empty() {
                existing.provider = row.provider;
            }
            if !row.key_type.is_empty() {
                existing.key_type = row.key_type;
            }
            existing.status = row.status;
            existing.reasons = row.reasons;
            if !row.masked_key.is_empty() {
                existing.masked_key = row.masked_key;
            }
            if !row.raw_key_encrypted.is_empty() {
                existing.raw_key_encrypted = row.raw_key_encrypted;
            }
            if !row.line_text_encrypted.is_empty() {
                existing.line_text_encrypted = row.line_text_encrypted;
            }
            if !row.match_reason.is_empty() {
                existing.match_reason = row.match_reason;
            }
            if !row.blob_oid.is_empty() {
                existing.blob_oid = row.blob_oid;
            }
            if !row.discovery_query.is_empty() {
                existing.discovery_query = row.discovery_query;
            }
            if !row.validation_status.is_empty() {
                existing.validation_status = row.validation_status;
            }
            if !row.validation_method.is_empty() {
                existing.validation_method = row.validation_method;
            }
            if !row.quota_status.is_empty() {
                existing.quota_status = row.quota_status;
            }
            if !row.quota_kind.is_empty() {
                existing.quota_kind = row.quota_kind;
            }
            if !row.quota_raw.is_empty() {
                existing.quota_raw = row.quota_raw;
            }
            if row.confidence != 0.0 {
                existing.confidence = row.confidence;
            }
            return;
        }
        state.next_finding_id += 1;
        row.id = state.next_finding_id;
        state.findings.push(row);
    }

    /// Upsert one repository by its case-insensitive full name.
    fn upsert_repository_record(state: &mut MemoryState, row: RepositoryRow) {
        if let Some(existing) = state
            .repositories
            .iter_mut()
            .find(|candidate| candidate.full_name.eq_ignore_ascii_case(&row.full_name))
        {
            existing.last_seen_run_id = row.last_seen_run_id;
            if !row.created_at.is_empty() {
                existing.created_at = row.created_at;
            }
            if row.stars != 0 {
                existing.stars = row.stars;
            }
            if row.forks != 0 {
                existing.forks = row.forks;
            }
            existing.fork = row.fork;
            if !row.source.is_empty() {
                existing.source = row.source;
            }
            existing.metadata = row.metadata;
            if row.repo_id.is_some() {
                existing.repo_id = row.repo_id;
            }
            return;
        }
        state.next_repository_id += 1;
        let mut row = row;
        row.id = state.next_repository_id;
        state.repositories.push(row);
    }

    /// Load one user through the [`AuthStore`] implementation.
    ///
    /// # Errors
    ///
    /// This implementation never fails.
    pub fn user(&self, id: i64) -> StoreResult<Option<UserRecord>> {
        Ok(self.lock().users.iter().find(|user| user.id == id).cloned())
    }
}

#[async_trait]
impl AuthStore for MemoryStore {
    async fn user_by_id(&self, id: i64) -> StoreResult<Option<UserRecord>> {
        self.user(id)
    }

    async fn user_by_username(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        Ok(self
            .lock()
            .users
            .iter()
            .find(|user| user.username == username)
            .cloned())
    }

    async fn touch_login(&self, id: i64, at: DateTime<Utc>) -> StoreResult<Option<DateTime<Utc>>> {
        let mut state = self.lock();
        match state.users.iter_mut().find(|user| user.id == id) {
            Some(user) => {
                user.last_login_at = Some(at);
                Ok(Some(at))
            }
            None => Ok(None),
        }
    }

    async fn set_password_hash(&self, id: i64, password_hash: &str) -> StoreResult<()> {
        if let Some(user) = self.lock().users.iter_mut().find(|user| user.id == id) {
            user.password_hash = password_hash.to_owned();
        }
        Ok(())
    }
}

#[async_trait]
impl AuditStore for MemoryStore {
    async fn record_audit(&self, entry: &AuditEntry) -> StoreResult<()> {
        self.lock().audits.push(entry.clone());
        Ok(())
    }
}

#[async_trait]
impl RunStore for MemoryStore {
    async fn insert_run(&self, run: &NewRun) -> StoreResult<()> {
        self.lock().runs.push(RunRecord {
            id: run.id.clone(),
            status: run.status.clone(),
            params: run.params.clone(),
            summary: Value::Object(serde_json::Map::new()),
            progress: Value::Object(serde_json::Map::new()),
            run_dir: run.run_dir.clone(),
            out_dir: run.out_dir.clone(),
            state_db: run.state_db.clone(),
            pid: None,
            exit_code: None,
            error: String::new(),
            created_at: run.created_at,
            started_at: None,
            finished_at: None,
            deleted_at: None,
        });
        Ok(())
    }

    async fn get_run(&self, run_id: &str) -> StoreResult<Option<RunRecord>> {
        Ok(self
            .lock()
            .runs
            .iter()
            .find(|run| run.id == run_id)
            .cloned())
    }

    async fn list_runs(&self, filter: &RunFilter) -> StoreResult<RunPage> {
        let state = self.lock();
        let mut items: Vec<RunRecord> = state
            .runs
            .iter()
            .filter(|run| match &filter.status {
                Some(status) => &run.status == status,
                None => run.status != "deleted",
            })
            .filter(|run| {
                filter.scan_mode.as_ref().is_none_or(|scan_mode| {
                    run.params.get("scan_mode").and_then(Value::as_str) == Some(scan_mode.as_str())
                })
            })
            .filter(|run| {
                filter.discovery_mode.as_ref().is_none_or(|discovery_mode| {
                    run.params.get("discovery_mode").and_then(Value::as_str)
                        == Some(discovery_mode.as_str())
                })
            })
            .filter(|run| {
                filter
                    .q
                    .as_ref()
                    .is_none_or(|q| run.id.contains(q.as_str()))
            })
            .cloned()
            .collect();
        items.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        let total = i64::try_from(items.len()).unwrap_or(i64::MAX);
        let offset = usize::try_from(filter.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(filter.page_size).unwrap_or(usize::MAX));
        let items = items
            .into_iter()
            .skip(offset)
            .take(usize::try_from(filter.page_size).unwrap_or(usize::MAX))
            .collect();
        Ok(RunPage { items, total })
    }

    async fn count_active_runs(&self) -> StoreResult<i64> {
        let count = self
            .lock()
            .runs
            .iter()
            .filter(|run| ACTIVE_STATUSES.contains(&run.status.as_str()))
            .count();
        Ok(i64::try_from(count).unwrap_or(i64::MAX))
    }

    async fn count_active_runs_in_mode(&self, scan_mode: &str) -> StoreResult<i64> {
        let count = self
            .lock()
            .runs
            .iter()
            .filter(|run| ACTIVE_STATUSES.contains(&run.status.as_str()))
            .filter(|run| run.params.get("scan_mode").and_then(Value::as_str) == Some(scan_mode))
            .count();
        Ok(i64::try_from(count).unwrap_or(i64::MAX))
    }

    async fn mark_started(
        &self,
        run_id: &str,
        pid: Option<i32>,
        started_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id) {
            run.status = "running".to_owned();
            run.pid = pid;
            run.started_at = Some(started_at);
            run.error.clear();
            run.exit_code = None;
        }
        Ok(())
    }

    async fn mark_failed(
        &self,
        run_id: &str,
        error: &str,
        finished_at: DateTime<Utc>,
    ) -> StoreResult<()> {
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id) {
            run.status = "failed".to_owned();
            run.error = error.to_owned();
            run.finished_at = Some(finished_at);
        }
        Ok(())
    }

    async fn mark_stopping(&self, run_id: &str) -> StoreResult<()> {
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id)
            && is_active_status(&run.status)
        {
            run.status = "stopping".to_owned();
        }
        Ok(())
    }

    async fn finish_run(&self, run_id: &str, finish: &RunFinish) -> StoreResult<()> {
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id) {
            run.status.clone_from(&finish.status);
            if finish.exit_code.is_some() {
                run.exit_code = finish.exit_code;
            }
            if !finish.error.is_empty() {
                run.error.clone_from(&finish.error);
            }
            run.finished_at = Some(finish.finished_at);
        }
        Ok(())
    }

    async fn ingest_events(
        &self,
        run_id: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> StoreResult<IngestReport> {
        let mut state = self.lock();
        let start_offset = state.event_offsets.get(run_id).copied().unwrap_or(0);
        let tail = tail_events(path, start_offset).map_err(|error| {
            StoreError::Invalid(format!("failed to read {}: {error}", path.display()))
        })?;
        let mut report = IngestReport {
            noise: tail.noise,
            offset: tail.next_offset,
            ..IngestReport::default()
        };
        if tail.records.is_empty() && tail.next_offset == start_offset {
            return Ok(report);
        }
        if !state.runs.iter().any(|run| run.id == run_id) {
            return Err(StoreError::Invalid(format!("run {run_id} not found")));
        }
        let mut progress = state
            .runs
            .iter()
            .find(|run| run.id == run_id)
            .and_then(|run| run.progress.as_object().cloned())
            .unwrap_or_default();
        for record in &tail.records {
            let (event, payload) = prepared_event(record, sealer);
            let seq = state
                .events
                .get(run_id)
                .and_then(|events| events.last())
                .map_or(1, |event| event.seq + 1);
            state.next_event_id += 1;
            let id = state.next_event_id;
            state
                .events
                .entry(run_id.to_owned())
                .or_default()
                .push(RunEventRecord {
                    id,
                    seq,
                    event: event.clone(),
                    payload,
                    created_at: Utc::now(),
                });
            report.events += 1;
            match event.as_str() {
                "repo_discovered" => {
                    if let Some(row) = repository_row(run_id, record) {
                        Self::upsert_repository_record(&mut state, row);
                        report.repositories += 1;
                    }
                }
                "finding" => {
                    if let Some(row) = finding_row(run_id, record, sealer) {
                        Self::upsert_finding_record(&mut state, row);
                        report.findings += 1;
                    }
                }
                _ => {}
            }
            apply_progress_event(&mut progress, record);
        }
        let counts = validation_counts_of(state.findings.iter().filter(|row| row.run_id == run_id));
        merge_validation_counts(&mut progress, &counts);
        if !progress.contains_key("updated_at") {
            progress.insert(
                "updated_at".to_owned(),
                Value::String(Utc::now().to_rfc3339()),
            );
        }
        if let Some(run) = state.runs.iter_mut().find(|run| run.id == run_id) {
            run.progress = Value::Object(progress);
        }
        state
            .event_offsets
            .insert(run_id.to_owned(), tail.next_offset);
        Ok(report)
    }

    async fn ingest_candidates(
        &self,
        run_id: &str,
        path: &Path,
        sealer: &Sealer,
    ) -> StoreResult<usize> {
        let records = read_candidates(path)?;
        if records.is_empty() {
            return Ok(0);
        }
        let mut state = self.lock();
        if !state.runs.iter().any(|run| run.id == run_id) {
            return Err(StoreError::Invalid(format!("run {run_id} not found")));
        }
        let mut count = 0_usize;
        for record in &records {
            if let Some(row) = finding_row(run_id, record, sealer) {
                Self::upsert_finding_record(&mut state, row);
                count += 1;
            }
        }
        Ok(count)
    }

    async fn store_report_summary(
        &self,
        run_id: &str,
        out_dir: &Path,
    ) -> StoreResult<Option<Value>> {
        let Some(summary) = read_report_summary(out_dir) else {
            return Ok(None);
        };
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id) {
            run.summary = summary.clone();
        }
        Ok(Some(summary))
    }

    async fn ingest_keyword_stats(&self, run_id: &str, path: &Path) -> StoreResult<usize> {
        let rows = crate::ingest::read_keyword_stats(run_id, path)?;
        if rows.is_empty() {
            return Ok(0);
        }
        let mut state = self.lock();
        for mut row in rows.iter().cloned() {
            if let Some(existing) = state
                .keywords
                .iter_mut()
                .find(|item| item.run_id == row.run_id && item.query == row.query)
            {
                row.id = existing.id;
                *existing = row;
            } else {
                state.next_keyword_id += 1;
                row.id = state.next_keyword_id;
                state.keywords.push(row);
            }
        }
        Ok(rows.len())
    }

    async fn soft_delete(&self, run_id: &str, deleted_at: DateTime<Utc>) -> StoreResult<()> {
        if let Some(run) = self.lock().runs.iter_mut().find(|run| run.id == run_id) {
            run.status = "deleted".to_owned();
            run.deleted_at = Some(deleted_at);
            run.pid = None;
        }
        Ok(())
    }

    async fn list_events(
        &self,
        run_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEventRecord>> {
        let mut events: Vec<RunEventRecord> = self
            .lock()
            .events
            .get(run_id)
            .map(|events| {
                events
                    .iter()
                    .filter(|event| event.id > after_id)
                    .take(usize::try_from(limit).unwrap_or(usize::MAX))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        events.sort_by_key(|event| event.id);
        Ok(events)
    }

    async fn list_repository_events(
        &self,
        run_id: &str,
        after_id: i64,
        limit: i64,
    ) -> StoreResult<Vec<RunEventRecord>> {
        let mut events: Vec<RunEventRecord> = self
            .lock()
            .events
            .get(run_id)
            .map(|events| {
                events
                    .iter()
                    .filter(|event| {
                        event.id > after_id && RUN_REPOSITORY_EVENTS.contains(&event.event.as_str())
                    })
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        events.sort_by_key(|event| event.id);
        events.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
        Ok(events)
    }

    async fn run_status(&self, run_id: &str) -> StoreResult<Option<String>> {
        Ok(self
            .lock()
            .runs
            .iter()
            .find(|run| run.id == run_id)
            .map(|run| run.status.clone()))
    }
}

// ===========================================================================
// In-memory PanelStore (Task 5.5-5.7)
// ===========================================================================
//
// The SQL implementation pushes filters, ordering and dedupe into PostgreSQL.
// This one answers the same contract in Rust: the same predicates, the same
// `priority_sort_key` ordering and the same `total` semantics, so the contract
// tests can assert response shapes without a database (`SPEC.md` 14).

/// Port of 0.3.0 `quota_metrics.quota_score`.
fn quota_score(quota_raw: &str, quota_remaining: &str, quota_limit: &str) -> Option<f64> {
    for value in [quota_remaining, quota_raw, quota_limit] {
        if let Some(score) = payload_score_text(value) {
            return Some(score);
        }
    }
    None
}

fn payload_score_text(payload: &str) -> Option<f64> {
    let text = payload.trim();
    if text.is_empty() {
        return None;
    }
    if !text.starts_with(['[', '{']) {
        return number_text(text);
    }
    let value: Value = serde_json::from_str(text).ok()?;
    payload_score(&value)
}

fn number_text(text: &str) -> Option<f64> {
    text.replace(',', "").trim().parse::<f64>().ok()
}

fn json_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => number_text(text),
        _ => None,
    }
}

fn payload_score(payload: &Value) -> Option<f64> {
    match payload {
        Value::String(_) => payload.as_str().and_then(payload_score_text),
        Value::Number(_) => json_number(payload),
        Value::Array(items) => items.iter().filter_map(payload_score).reduce(f64::max),
        Value::Object(map) => {
            if let Some(balances) = map.get("balance_infos").and_then(Value::as_array) {
                let values: Vec<f64> = balances
                    .iter()
                    .filter_map(|balance| {
                        let object = balance.as_object()?;
                        let value = object
                            .get("total_balance")
                            .or_else(|| object.get("balance"))?;
                        json_number(value)
                    })
                    .collect();
                if !values.is_empty() {
                    return Some(values.iter().sum());
                }
            }
            for name in [
                "remaining",
                "balance_remaining",
                "available_balance",
                "total_balance",
                "credits_remaining",
                "quota_remaining",
                "available",
                "balance",
            ] {
                if let Some(value) = map.get(name)
                    && let Some(number) = json_number(value)
                {
                    return Some(number);
                }
            }
            for (limit_name, used_name) in [
                ("total_credits", "total_usage"),
                ("character_limit", "character_count"),
                ("limit", "used"),
                ("quota", "used"),
            ] {
                let limit = map.get(limit_name).and_then(json_number);
                let used = map.get(used_name).and_then(json_number);
                if let Some(limit) = limit {
                    return Some(used.map_or(limit, |used| limit - used));
                }
            }
            for name in [
                "data",
                "result",
                "quota",
                "usage",
                "limits",
                "quotas",
                "model_remains",
            ] {
                if let Some(value) = map.get(name)
                    && let Some(score) = payload_score(value)
                {
                    return Some(score);
                }
            }
            None
        }
        _ => None,
    }
}

fn effective_status(row: &FindingRow) -> String {
    crate::findings::effective_status(row)
}

fn finding_cursor(row: &FindingRow, sort: FindingSort) -> FindingCursor {
    let score = row.validation.as_ref().and_then(|validation| {
        quota_score(
            &validation.quota_raw,
            &validation.quota_remaining,
            &validation.quota_limit,
        )
    });
    let (validity, quota_rank, numeric) = match sort {
        FindingSort::Priority => (
            match crate::findings::display_status(row) {
                "valid" => 0,
                "valid_no_quota" => 1,
                "invalid" => 2,
                _ => 3,
            },
            i32::from(score.is_none()),
            -score.unwrap_or(0.0),
        ),
        FindingSort::Quota => (0, i32::from(score.is_none()), -score.unwrap_or(0.0)),
        FindingSort::Newest => (0, 0, 0.0),
    };
    FindingCursor {
        validity,
        quota_rank,
        numeric,
        created_at: row.created_at,
        id: row.id,
    }
}

/// Total order of the findings page: the cursor tuple, ascending.
fn cursor_cmp(left: &FindingCursor, right: &FindingCursor) -> std::cmp::Ordering {
    left.validity
        .cmp(&right.validity)
        .then_with(|| left.quota_rank.cmp(&right.quota_rank))
        .then_with(|| left.numeric.total_cmp(&right.numeric))
        .then_with(|| right.created_at.cmp(&left.created_at))
        .then_with(|| right.id.cmp(&left.id))
}

fn validation_cursor(row: &ValidationRow, sort: FindingSort) -> (i32, i32, f64, i64) {
    let score = quota_score(&row.quota_raw, &row.quota_remaining, &row.quota_limit);
    let (validity, quota_rank) = match sort {
        FindingSort::Priority => (
            match crate::findings::validation_display_status(row) {
                "valid" => 0,
                "valid_no_quota" => 1,
                "invalid" => 2,
                _ => 3,
            },
            i32::from(score.is_none()),
        ),
        FindingSort::Quota => (0, i32::from(score.is_none())),
        FindingSort::Newest => (0, 0),
    };
    let numeric = match sort {
        FindingSort::Newest => 0.0,
        _ => -score.unwrap_or(0.0),
    };
    (validity, quota_rank, numeric, row.id)
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .to_ascii_lowercase()
        .contains(&needle.to_ascii_lowercase())
}

fn finding_matches(filter: &FindingFilter, row: &FindingRow) -> bool {
    if !filter.include_incomplete && INCOMPLETE_STATUSES.contains(&row.run_status.as_str()) {
        return false;
    }
    if !filter.include_deleted_runs && row.run_status == "deleted" {
        return false;
    }
    if let Some(run_id) = &filter.run_id
        && &row.run_id != run_id
    {
        return false;
    }
    if let Some(repo) = &filter.repo
        && &row.repo != repo
    {
        return false;
    }
    if let Some(provider) = &filter.provider
        && &row.provider != provider
    {
        return false;
    }
    let status = effective_status(row);
    let fake =
        row.candidate_class == "CONFIRMED_FAKE" || FAKE_STATUSES.contains(&row.status.as_str());
    if let Some(display_status) = &filter.display_status
        && crate::findings::display_status(row) != display_status
    {
        return false;
    }
    if let Some(outcome) = &filter.outcome {
        if outcome == "fake" {
            if !fake {
                return false;
            }
        } else {
            if fake {
                return false;
            }
            let active = ACTIVE_STATUSES.contains(&row.run_status.as_str());
            let matches = match outcome.as_str() {
                "valid" => {
                    matches!(status.as_str(), "VALID" | "VALID_ACTIVE" | "VALID_LIMITED")
                }
                "valid_no_quota" => {
                    matches!(status.as_str(), "VALID" | "VALID_LIMITED")
                        && matches!(
                            row.quota_status.as_str(),
                            "QUOTA_ZERO" | "QUOTA_EXHAUSTED" | "VALID_ZERO"
                        )
                }
                "limited" => status == "VALID_LIMITED",
                "invalid" => matches!(status.as_str(), "INVALID" | "FORBIDDEN" | "RATE_LIMITED"),
                "unverifiable" => matches!(
                    status.as_str(),
                    "NO_ENDPOINT"
                        | "NO_SECRET"
                        | "UNSUPPORTED_PROVIDER"
                        | "UNKNOWN_PROVIDER"
                        | "NO_KEY"
                        | "UNKNOWN"
                ),
                "suspect" => {
                    row.candidate_class == "CONTEXT_SUSPECT"
                        && !matches!(
                            row.validation_status.as_str(),
                            "VALID" | "VALID_LIMITED" | "INVALID" | "FORBIDDEN" | "RATE_LIMITED"
                        )
                }
                "checking" => matches!(status.as_str(), "" | "CHECKING") && active,
                "pending" => status.is_empty() && !active,
                _ => true,
            };
            if !matches {
                return false;
            }
        }
    }
    if let Some(wanted) = &filter.status {
        if &row.status != wanted {
            return false;
        }
    } else if !filter.include_fake && filter.outcome.as_deref() != Some("fake") && fake {
        return false;
    }
    if let Some(state) = &filter.state
        && &row.state != state
    {
        return false;
    }
    if let Some(candidate_class) = &filter.candidate_class
        && &row.candidate_class != candidate_class
    {
        return false;
    }
    if let Some(scope) = &filter.scope
        && &row.scope != scope
    {
        return false;
    }
    if let Some(path) = &filter.path
        && !contains_ci(&row.path, path)
    {
        return false;
    }
    if let Some(quota_status) = &filter.quota_status
        && &row.quota_status != quota_status
    {
        return false;
    }
    if let Some(q) = &filter.q
        && !(contains_ci(&row.repo, q)
            || contains_ci(&row.masked_key, q)
            || contains_ci(&row.fingerprint, q)
            || contains_ci(&row.path, q))
    {
        return false;
    }
    true
}

fn validation_matches(filter: &ValidationFilter, row: &ValidationRow) -> bool {
    if let Some(run_id) = &filter.run_id
        && &row.run_id != run_id
    {
        return false;
    }
    if let Some(finding_id) = filter.finding_id
        && row.finding_id != Some(finding_id)
    {
        return false;
    }
    if let Some(provider) = &filter.provider
        && &row.provider != provider
    {
        return false;
    }
    if let Some(status) = &filter.status
        && &row.status != status
    {
        return false;
    }
    if let Some(display_status) = &filter.display_status
        && crate::findings::validation_display_status(row) != display_status
    {
        return false;
    }
    if let Some(method) = &filter.method
        && &row.method != method
    {
        return false;
    }
    if let Some(quota_status) = &filter.quota_status
        && &row.quota_status != quota_status
    {
        return false;
    }
    if let Some(q) = &filter.q
        && !(contains_ci(&row.endpoint, q)
            || contains_ci(&row.error, q)
            || contains_ci(&row.provider, q))
    {
        return false;
    }
    true
}

impl MemoryStore {
    fn finding_rows_with_validation(&self, rows: &[FindingRow]) -> Vec<FindingRow> {
        let state = self.lock();
        rows.iter()
            .map(|row| {
                let mut row = row.clone();
                row.validation = state
                    .validations
                    .iter()
                    .filter(|validation| validation.finding_id == Some(row.id))
                    .max_by_key(|validation| validation.id)
                    .cloned();
                row.run_status = state
                    .runs
                    .iter()
                    .find(|run| run.id == row.run_id)
                    .map_or_else(String::new, |run| run.status.clone());
                row
            })
            .collect()
    }
}

#[async_trait]
impl PanelStore for MemoryStore {
    async fn load_settings(&self) -> StoreResult<Vec<SettingRow>> {
        let mut settings = self.lock().settings.clone();
        settings.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(settings)
    }

    async fn save_setting(&self, setting: &SettingRow) -> StoreResult<()> {
        self.set_setting(&setting.key, &setting.value, setting.encrypted);
        Ok(())
    }

    async fn list_findings(&self, filter: &FindingFilter) -> StoreResult<FindingPage> {
        let seeded = {
            let state = self.lock();
            state.findings.clone()
        };
        let rows = self.finding_rows_with_validation(&seeded);
        let filtered: Vec<FindingRow> = rows
            .into_iter()
            .filter(|row| finding_matches(filter, row))
            .collect();
        let mut occurrences: HashMap<(String, String), i64> = HashMap::new();
        for row in &filtered {
            *occurrences
                .entry((row.provider.clone(), row.fingerprint.clone()))
                .or_insert(0) += 1;
        }

        let mut ordered: Vec<(FindingCursor, FindingRow)> = filtered
            .into_iter()
            .map(|row| (finding_cursor(&row, filter.sort), row))
            .collect();
        ordered.sort_by(|(left, _), (right, _)| cursor_cmp(left, right));

        let mut observed_total = i64::try_from(ordered.len()).unwrap_or(i64::MAX);
        if filter.dedupe == FindingDedupe::Key {
            let mut seen: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            ordered.retain(|(_, row)| seen.insert((row.provider.clone(), row.fingerprint.clone())));
            observed_total = i64::try_from(ordered.len()).unwrap_or(i64::MAX);
        }
        if let Some(cursor) = &filter.cursor {
            ordered.retain(|(position, _)| cursor_cmp(position, cursor).is_gt());
        }

        let page_size = usize::try_from(filter.page_size).unwrap_or(usize::MAX);
        let offset = if filter.cursor.is_some() {
            0
        } else {
            usize::try_from(filter.offset()).unwrap_or(usize::MAX)
        };
        let mut items: Vec<FindingRow> = ordered
            .into_iter()
            .skip(offset)
            .take(page_size)
            .map(|(_, mut row)| {
                row.occurrence_count = occurrences
                    .get(&(row.provider.clone(), row.fingerprint.clone()))
                    .copied()
                    .unwrap_or(1);
                row
            })
            .collect();
        let next_cursor = items.last().map(|row| finding_cursor(row, filter.sort));
        Ok(FindingPage {
            items: std::mem::take(&mut items),
            total: observed_total,
            next_cursor,
        })
    }

    async fn find_finding(&self, id: i64) -> StoreResult<Option<FindingRow>> {
        let row = self
            .lock()
            .findings
            .iter()
            .find(|row| row.id == id)
            .cloned();
        let Some(row) = row else {
            return Ok(None);
        };
        let mut row = self
            .finding_rows_with_validation(std::slice::from_ref(&row))
            .remove(0);
        let state = self.lock();
        row.occurrence_count = i64::try_from(
            state
                .findings
                .iter()
                .filter(|other| {
                    other.provider == row.provider && other.fingerprint == row.fingerprint
                })
                .count(),
        )
        .unwrap_or(1);
        Ok(Some(row))
    }

    async fn credential_key_ciphertext(&self, credential_id: i64) -> StoreResult<Option<String>> {
        Ok(self
            .lock()
            .credential_ciphertexts
            .get(&credential_id)
            .filter(|value| !value.is_empty())
            .cloned())
    }

    async fn findings_by_ids(&self, ids: &[i64]) -> StoreResult<Vec<FindingRow>> {
        let seeded: Vec<FindingRow> = {
            let state = self.lock();
            state
                .findings
                .iter()
                .filter(|row| ids.contains(&row.id))
                .cloned()
                .collect()
        };
        let mut rows = self.finding_rows_with_validation(&seeded);
        rows.sort_by_key(|row| row.id);
        Ok(rows)
    }

    async fn update_finding_states(&self, ids: &[i64], state: &str) -> StoreResult<i64> {
        let mut guard = self.lock();
        let mut updated = 0_i64;
        for row in &mut guard.findings {
            if ids.contains(&row.id) {
                row.state = state.to_owned();
                updated += 1;
            }
        }
        Ok(updated)
    }

    async fn export_findings(&self, filter: &FindingFilter) -> StoreResult<Vec<FindingRow>> {
        let seeded = {
            let state = self.lock();
            state.findings.clone()
        };
        let rows = self.finding_rows_with_validation(&seeded);
        let mut rows: Vec<FindingRow> = rows
            .into_iter()
            .filter(|row| finding_matches(filter, row))
            .collect();
        rows.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(rows)
    }

    async fn apply_validation(&self, write: &ValidationWrite) -> StoreResult<ValidationRow> {
        let mut guard = self.lock();
        let record = ValidationRow {
            id: 0,
            run_id: write.run_id.clone(),
            finding_id: Some(write.finding_id),
            provider: write.provider.clone(),
            credential_id: None,
            route_id: None,
            cache_key: String::new(),
            status: write.status.clone(),
            auth_status: write.auth_status.clone(),
            capability_status: write.capability_status.clone(),
            method: write.method.clone(),
            http_status: write.http_status,
            endpoint: write.endpoint.clone(),
            latency_ms: write.latency_ms,
            quota_limit: write.quota_limit.clone(),
            quota_used: write.quota_used.clone(),
            quota_remaining: write.quota_remaining.clone(),
            quota_status: write.quota_status.clone(),
            quota_kind: write.quota_kind.clone(),
            quota_raw: write.quota_raw.clone(),
            attempts: write.attempts.clone(),
            error: write.error.clone(),
            checked_at: Some(write.checked_at),
            unprobed_routes: i32::try_from(write.unprobed_routes).unwrap_or(i32::MAX),
        };
        let record = match guard.validations.iter_mut().find(|validation| {
            validation.run_id == write.run_id && validation.finding_id == Some(write.finding_id)
        }) {
            Some(existing) => {
                let id = existing.id;
                *existing = ValidationRow { id, ..record };
                existing.clone()
            }
            None => {
                guard.next_validation_id += 1;
                let record = ValidationRow {
                    id: guard.next_validation_id,
                    ..record
                };
                guard.validations.push(record.clone());
                record
            }
        };
        if let Some(finding) = guard
            .findings
            .iter_mut()
            .find(|finding| finding.id == write.finding_id)
        {
            finding.validation_status = write.status.clone();
            finding.validation_method = write.method.clone();
            finding.quota_status.clone_from(&write.quota_status);
            finding.quota_kind.clone_from(&write.quota_kind);
            finding.quota_raw.clone_from(&write.quota_raw);
            if write.status == "VALID" && FAKE_STATUSES.contains(&finding.status.as_str()) {
                finding.status = "UNVERIFIED".to_owned();
            }
        }
        Ok(record)
    }

    async fn list_repositories(&self, filter: &RepositoryFilter) -> StoreResult<RepositoryPage> {
        let guard = self.lock();
        let mut rows: Vec<RepositoryRow> = guard
            .repositories
            .iter()
            .filter(|row| {
                filter
                    .q
                    .as_ref()
                    .is_none_or(|q| contains_ci(&row.full_name, q))
            })
            .filter(|row| {
                filter
                    .source
                    .as_ref()
                    .is_none_or(|source| &row.source == source)
            })
            .cloned()
            .collect();
        let total = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        rows.sort_by(|left, right| {
            right
                .first_seen_at
                .cmp(&left.first_seen_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        let offset = usize::try_from(filter.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(filter.page_size).unwrap_or(usize::MAX));
        let rows = rows
            .into_iter()
            .skip(offset)
            .take(usize::try_from(filter.page_size).unwrap_or(usize::MAX))
            .collect();
        Ok(RepositoryPage { items: rows, total })
    }

    async fn repository_source_counts(&self) -> StoreResult<Vec<NameCount>> {
        let guard = self.lock();
        let mut counts: BTreeMap<String, i64> = BTreeMap::new();
        for row in &guard.repositories {
            let name = if row.source.is_empty() {
                "unknown".to_owned()
            } else {
                row.source.clone()
            };
            *counts.entry(name).or_insert(0) += 1;
        }
        let mut counts: Vec<NameCount> = counts
            .into_iter()
            .map(|(name, count)| NameCount { name, count })
            .collect();
        crate::store::sort_counts(&mut counts);
        Ok(counts)
    }

    async fn repository_total(&self) -> StoreResult<i64> {
        Ok(i64::try_from(self.lock().repositories.len()).unwrap_or(i64::MAX))
    }

    async fn list_keywords(&self, filter: &KeywordFilter) -> StoreResult<KeywordPage> {
        let guard = self.lock();
        let mut rows: Vec<KeywordRow> = guard
            .keywords
            .iter()
            .filter(|row| {
                filter
                    .run_id
                    .as_ref()
                    .is_none_or(|run_id| &row.run_id == run_id)
            })
            .filter(|row| filter.q.as_ref().is_none_or(|q| contains_ci(&row.query, q)))
            .cloned()
            .collect();
        let total = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        rows.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| right.id.cmp(&left.id))
        });
        let offset = usize::try_from(filter.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(filter.page_size).unwrap_or(usize::MAX));
        let rows = rows
            .into_iter()
            .skip(offset)
            .take(usize::try_from(filter.page_size).unwrap_or(usize::MAX))
            .collect();
        Ok(KeywordPage { items: rows, total })
    }

    async fn list_validations(&self, filter: &ValidationFilter) -> StoreResult<ValidationPage> {
        let guard = self.lock();
        let fingerprints: HashMap<i64, String> = guard
            .findings
            .iter()
            .map(|finding| (finding.id, finding.fingerprint.clone()))
            .collect();
        let filtered: Vec<(ValidationRow, String)> = guard
            .validations
            .iter()
            .filter(|row| validation_matches(filter, row))
            .map(|row| {
                let fingerprint = row
                    .finding_id
                    .and_then(|id| fingerprints.get(&id).cloned())
                    .unwrap_or_default();
                (row.clone(), fingerprint)
            })
            .collect();
        let key_of = |row: &ValidationRow, fingerprint: &str| {
            (
                row.provider.clone(),
                if fingerprint.is_empty() {
                    format!(
                        "finding:{}",
                        row.finding_id
                            .map_or_else(|| "None".to_owned(), |id| id.to_string())
                    )
                } else {
                    fingerprint.to_owned()
                },
            )
        };
        let mut occurrences: HashMap<(String, String), i64> = HashMap::new();
        for (row, fingerprint) in &filtered {
            *occurrences.entry(key_of(row, fingerprint)).or_insert(0) += 1;
        }
        let mut ordered: Vec<(ValidationRow, String)> = filtered;
        ordered.sort_by(|(left, _), (right, _)| {
            let left_cursor = validation_cursor(left, filter.sort);
            let right_cursor = validation_cursor(right, filter.sort);
            left_cursor.0.cmp(&right_cursor.0).then_with(|| {
                left_cursor
                    .1
                    .cmp(&right_cursor.1)
                    .then_with(|| left_cursor.2.total_cmp(&right_cursor.2))
                    .then_with(|| right_cursor.3.cmp(&left_cursor.3))
            })
        });
        let mut total = i64::try_from(ordered.len()).unwrap_or(i64::MAX);
        if filter.dedupe == FindingDedupe::Key {
            let mut seen: std::collections::HashSet<(String, String)> =
                std::collections::HashSet::new();
            ordered.retain(|(row, fingerprint)| seen.insert(key_of(row, fingerprint)));
            total = i64::try_from(ordered.len()).unwrap_or(i64::MAX);
        }
        let offset = usize::try_from(filter.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(filter.page_size).unwrap_or(usize::MAX));
        let items = ordered
            .into_iter()
            .skip(offset)
            .take(usize::try_from(filter.page_size).unwrap_or(usize::MAX))
            .map(|(row, fingerprint)| {
                let occurrence_count = occurrences
                    .get(&key_of(&row, &fingerprint))
                    .copied()
                    .unwrap_or(1);
                ValidationListItem {
                    validation: row,
                    fingerprint,
                    occurrence_count,
                }
            })
            .collect();
        Ok(ValidationPage { items, total })
    }

    async fn list_audits(&self, filter: &AuditFilter) -> StoreResult<AuditPage> {
        let guard = self.lock();
        let mut rows: Vec<AuditRow> = guard
            .audits
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                filter
                    .action
                    .as_ref()
                    .is_none_or(|action| &entry.action == action)
            })
            .filter(|(_, entry)| {
                filter
                    .target
                    .as_ref()
                    .is_none_or(|target| contains_ci(&entry.target, target))
            })
            .filter(|(_, entry)| {
                filter.q.as_ref().is_none_or(|q| {
                    contains_ci(&entry.target, q)
                        || contains_ci(&entry.ip, q)
                        || contains_ci(&entry.user_agent, q)
                })
            })
            .map(|(index, entry)| AuditRow {
                id: i64::try_from(index).unwrap_or(0) + 1,
                action: entry.action.clone(),
                target: entry.target.clone(),
                ip: entry.ip.clone(),
                user_agent: entry.user_agent.clone(),
                payload: entry.payload.clone(),
                created_at: entry.created_at,
            })
            .collect();
        let total = i64::try_from(rows.len()).unwrap_or(i64::MAX);
        rows.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        let offset = usize::try_from(filter.page.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .saturating_mul(usize::try_from(filter.page_size).unwrap_or(usize::MAX));
        let rows = rows
            .into_iter()
            .skip(offset)
            .take(usize::try_from(filter.page_size).unwrap_or(usize::MAX))
            .collect();
        Ok(AuditPage { items: rows, total })
    }

    async fn dashboard_summary(&self) -> StoreResult<DashboardSummary> {
        let guard = self.lock();
        let runs_total = i64::try_from(
            guard
                .runs
                .iter()
                .filter(|run| run.status != "deleted")
                .count(),
        )
        .unwrap_or(i64::MAX);
        let active_runs = i64::try_from(
            guard
                .runs
                .iter()
                .filter(|run| ACTIVE_STATUSES.contains(&run.status.as_str()))
                .count(),
        )
        .unwrap_or(i64::MAX);
        let mut by_provider: BTreeMap<String, i64> = BTreeMap::new();
        let mut by_status: BTreeMap<String, i64> = BTreeMap::new();
        for finding in &guard.findings {
            let provider = if finding.provider.is_empty() {
                "unknown".to_owned()
            } else {
                finding.provider.clone()
            };
            let status = if finding.status.is_empty() {
                "unknown".to_owned()
            } else {
                finding.status.clone()
            };
            *by_provider.entry(provider).or_insert(0) += 1;
            *by_status.entry(status).or_insert(0) += 1;
        }
        let mut by_provider: Vec<NameCount> = by_provider
            .into_iter()
            .map(|(name, count)| NameCount { name, count })
            .collect();
        crate::store::sort_counts(&mut by_provider);
        by_provider.truncate(12);
        let mut by_status: Vec<NameCount> = by_status
            .into_iter()
            .map(|(name, count)| NameCount { name, count })
            .collect();
        crate::store::sort_counts(&mut by_status);
        let coverage = guard
            .runs
            .iter()
            .filter(|run| run.status != "deleted")
            .max_by(|left, right| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            })
            .and_then(|run| run.summary.get("coverage").cloned())
            .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
        Ok(DashboardSummary {
            runs_total,
            active_runs,
            findings_total: i64::try_from(guard.findings.len()).unwrap_or(i64::MAX),
            survivors: i64::try_from(
                guard
                    .findings
                    .iter()
                    .filter(|finding| finding.status == "UNVERIFIED")
                    .count(),
            )
            .unwrap_or(i64::MAX),
            valid: i64::try_from(
                guard
                    .validations
                    .iter()
                    .filter(|validation| {
                        matches!(validation.status.as_str(), "VALID" | "VALID_LIMITED")
                    })
                    .count(),
            )
            .unwrap_or(i64::MAX),
            repositories_total: i64::try_from(guard.repositories.len()).unwrap_or(i64::MAX),
            validations_total: i64::try_from(guard.validations.len()).unwrap_or(i64::MAX),
            coverage,
            by_provider,
            by_status,
        })
    }

    async fn finding_timeseries(&self, start: DateTime<Utc>) -> StoreResult<Vec<NameCount>> {
        let guard = self.lock();
        let mut buckets: BTreeMap<String, i64> = BTreeMap::new();
        for finding in &guard.findings {
            if finding.created_at < start {
                continue;
            }
            let date = finding.created_at.date_naive();
            let key = format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day());
            *buckets.entry(key).or_insert(0) += 1;
        }
        Ok(buckets
            .into_iter()
            .map(|(name, count)| NameCount { name, count })
            .collect())
    }

    async fn latest_run(&self, kind: LatestRun) -> StoreResult<Option<RunRecord>> {
        let guard = self.lock();
        let run = match kind {
            LatestRun::Active => guard
                .runs
                .iter()
                .filter(|run| ACTIVE_STATUSES.contains(&run.status.as_str()))
                .max_by(|left, right| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left.id.cmp(&right.id))
                }),
            LatestRun::Completed => guard
                .runs
                .iter()
                .filter(|run| matches!(run.status.as_str(), "completed" | "partial"))
                .max_by(|left, right| {
                    left.finished_at
                        .cmp(&right.finished_at)
                        .then_with(|| left.created_at.cmp(&right.created_at))
                        .then_with(|| left.id.cmp(&right.id))
                }),
            LatestRun::Any => guard
                .runs
                .iter()
                .filter(|run| run.status != "deleted")
                .max_by(|left, right| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left.id.cmp(&right.id))
                }),
        };
        Ok(run.cloned())
    }

    async fn run_events(&self, run_id: &str) -> StoreResult<Vec<(String, Value)>> {
        let guard = self.lock();
        let mut events: Vec<(String, Value)> = guard
            .events
            .get(run_id)
            .map(|events| {
                events
                    .iter()
                    .map(|event| (event.event.clone(), event.payload.clone()))
                    .collect()
            })
            .unwrap_or_default();
        events.sort_by_key(|_| 0);
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn repository_events_are_sorted_before_the_limit_is_applied() {
        let store = MemoryStore::new();
        let at = Utc::now();
        let event = |id, seq, name: &str| RunEventRecord {
            id,
            seq,
            event: name.to_owned(),
            payload: serde_json::json!({"repo": "a/b"}),
            created_at: at,
        };
        {
            let mut state = store.lock();
            state.events.insert(
                "run".to_owned(),
                vec![
                    event(30, 3, "repo_scan_done"),
                    event(10, 1, "repo_discovered"),
                    event(20, 2, "repo_scan_start"),
                ],
            );
        }

        let first = store
            .list_repository_events("run", 0, 2)
            .await
            .expect("first page");
        assert_eq!(
            first.iter().map(|event| event.id).collect::<Vec<_>>(),
            [10, 20]
        );
        let second = store
            .list_repository_events("run", 20, 2)
            .await
            .expect("second page");
        assert_eq!(
            second.iter().map(|event| event.id).collect::<Vec<_>>(),
            [30]
        );
    }
}
