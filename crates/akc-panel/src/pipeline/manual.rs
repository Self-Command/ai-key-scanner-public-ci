//! Durable manual-validation requests.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use akc_verify::catalog::family_for_provider;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Transaction;
use sqlx::postgres::{PgPool, Postgres};
use sqlx::types::Json;

use crate::app::{ApiError, ApiResult, AppState, iso_utc};
use crate::crypto::{Sealer, sha256_hex};
use crate::pipeline::validation::manual_validation_eligible;
use crate::store::{FindingRow, StoreError, StoreResult};
use crate::validations::{
    ManualMode, ManualReport, ManualRequest, manual_route, manual_validate, validation_write,
};

/// Heartbeats older than this make the validation worker offline for API waits.
pub const VALIDATION_HEARTBEAT_FRESHNESS: Duration = Duration::from_secs(10);

const MANUAL_WAIT_POLL: Duration = Duration::from_millis(100);

/// Everything needed to execute one manual probe.
///
/// The whole value is serialized and Fernet-encrypted before persistence. It
/// deliberately does not implement `Debug`, so accidental tracing cannot print
/// the plaintext API key.
#[derive(Clone, Serialize, Deserialize)]
pub struct ManualOptions {
    /// `all`, `auto`, `quota` or `models`.
    pub mode: String,
    /// Endpoint override; empty selects the provider catalog route.
    #[serde(default)]
    pub endpoint: String,
    /// Header overrides.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Endpoint URLs selected by the user.
    #[serde(default)]
    pub routes: Vec<String>,
    /// API key override or the decrypted stored key.
    pub api_key: String,
}

impl ManualOptions {
    /// Convert the persisted options into the probe engine's request shape.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Invalid`] for an unsupported mode.
    pub fn to_request(&self) -> StoreResult<ManualRequest> {
        let normalized = self.mode.trim().to_ascii_lowercase();
        let mode = match normalized.as_str() {
            "" | "auto" | "all" => ManualMode::All,
            "quota" => ManualMode::Quota,
            "models" => ManualMode::Models,
            _ => {
                return Err(StoreError::Invalid(
                    "manual request mode is invalid".to_owned(),
                ));
            }
        };
        Ok(ManualRequest {
            mode,
            endpoint: self.endpoint.clone(),
            headers: self.headers.clone(),
            routes: self.routes.clone(),
        })
    }
}

/// A decrypted, still-pending manual request.
pub struct LoadedManualRequest {
    /// `manualrequest.id`.
    pub id: i64,
    /// Owning validation group.
    pub group_id: i64,
    /// Decrypted options.
    pub options: ManualOptions,
    /// Request expiry.
    pub expires_at: DateTime<Utc>,
}

/// Counts returned by [`cleanup_expired`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// Requests moved to `expired`; their ciphertext was erased.
    pub expired_requests: i64,
    /// Linked queued/claimed groups moved to `cancelled`.
    pub cancelled_groups: i64,
    /// Queued members moved to `cancelled`.
    pub cancelled_members: i64,
}

#[derive(sqlx::FromRow)]
struct PersistedFinding {
    run_id: String,
    provider: String,
    fingerprint: String,
    status: String,
    candidate_class: String,
    key_verdict: String,
    is_canary: bool,
}

fn manual_enqueue_eligible(finding: &PersistedFinding) -> bool {
    manual_validation_eligible(
        &finding.status,
        &finding.candidate_class,
        &finding.key_verdict,
        finding.is_canary,
    )
}

/// Persist one manual request and its priority-0 validation group atomically.
///
/// Eligibility is derived exclusively from the stored finding. The complete
/// [`ManualOptions`] JSON is encrypted before the first write; an encryption
/// failure leaves no group or request behind.
///
/// Returns `Ok(None)` when the persisted finding is not validation-eligible.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] for a missing finding, unusable encryption,
/// malformed options or an invalid TTL. PostgreSQL errors are propagated.
pub async fn enqueue(
    pool: &PgPool,
    sealer: &Sealer,
    finding_id: i64,
    options: &ManualOptions,
    _min_confidence: f64,
    ttl: Duration,
) -> StoreResult<Option<i64>> {
    enqueue_many(pool, sealer, &[finding_id], options, _min_confidence, ttl).await
}

/// Persist one manual request with several sibling findings in one group.
///
/// Bulk validation uses this entry point so one credential is probed once and
/// every sibling occurrence is written by the worker's single group commit.
/// Every member must share the representative's provider/fingerprint and pass
/// the manual eligibility gate; otherwise no partial group is created.
pub async fn enqueue_many(
    pool: &PgPool,
    sealer: &Sealer,
    finding_ids: &[i64],
    options: &ManualOptions,
    _min_confidence: f64,
    ttl: Duration,
) -> StoreResult<Option<i64>> {
    let mut finding_ids = finding_ids.to_vec();
    finding_ids.sort_unstable();
    finding_ids.dedup();
    if finding_ids.is_empty() {
        return Ok(None);
    }

    let mut transaction = pool.begin().await?;
    let mut findings = Vec::with_capacity(finding_ids.len());
    for finding_id in &finding_ids {
        findings.push(load_persisted_finding(&mut transaction, *finding_id).await?);
    }
    let Some(finding) = findings.first() else {
        return Ok(None);
    };
    for candidate in &findings {
        if !manual_enqueue_eligible(candidate) {
            return Ok(None);
        }
        if candidate.provider != finding.provider || candidate.fingerprint != finding.fingerprint {
            return Err(StoreError::Invalid(
                "manual group members must share provider and fingerprint".to_owned(),
            ));
        }
    }

    let clear = serde_json::to_string(options)
        .map_err(|_| StoreError::Invalid("manual options are not serializable".to_owned()))?;
    let options_encrypted = sealer.seal(&clear);
    if options_encrypted.is_empty() {
        return Err(StoreError::Invalid(
            "manual options could not be encrypted".to_owned(),
        ));
    }
    let options_fingerprint = sha256_hex(&clear);
    let expires_at = Utc::now()
        .checked_add_signed(
            chrono::Duration::from_std(ttl)
                .map_err(|_| StoreError::Invalid("manual request TTL is invalid".to_owned()))?,
        )
        .ok_or_else(|| StoreError::Invalid("manual request TTL overflows".to_owned()))?;

    let generation: i64 = sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
        .fetch_one(&mut *transaction)
        .await?;
    let route_options_hash = "";
    let route_context_hash = "";
    let base_key = manual_base_key(
        &finding.provider,
        &finding.fingerprint,
        route_options_hash,
        route_context_hash,
        generation,
    );
    let probe_group = format!("{base_key}:{generation}");
    let group_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO validationgroup
             (base_key, generation, probe_group, pipeline_mode, provider,
              fingerprint, route_options_hash, route_context_hash, mode, priority)
         VALUES ($1, $2, $3, 'queue', $4, $5, $6, $7, 'manual', 0)
         RETURNING id",
    )
    .bind(&base_key)
    .bind(generation)
    .bind(&probe_group)
    .bind(&finding.provider)
    .bind(&finding.fingerprint)
    .bind(route_options_hash)
    .bind(route_context_hash)
    .fetch_one(&mut *transaction)
    .await?;

    let request_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO manualrequest
             (group_id, options_encrypted, options_fingerprint, expires_at)
         VALUES ($1, $2, $3, $4)
         RETURNING id",
    )
    .bind(group_id)
    .bind(&options_encrypted)
    .bind(&options_fingerprint)
    .bind(expires_at)
    .fetch_one(&mut *transaction)
    .await?;

    sqlx::query(
        "UPDATE validationgroup
         SET manual_request_id = $2, member_revision = $3, updated_at = now()
         WHERE id = $1",
    )
    .bind(group_id)
    .bind(request_id)
    .bind(i64::try_from(findings.len()).unwrap_or(i64::MAX))
    .execute(&mut *transaction)
    .await?;

    for (finding, finding_id) in findings.iter().zip(finding_ids.iter()) {
        sqlx::query(
            "INSERT INTO validationmember (group_id, finding_id, run_id)
             VALUES ($1, $2, $3)",
        )
        .bind(group_id)
        .bind(*finding_id)
        .bind(&finding.run_id)
        .execute(&mut *transaction)
        .await?;
    }

    transaction.commit().await?;
    Ok(Some(group_id))
}

/// Load and decrypt a pending, unexpired manual request for a worker.
///
/// Returns `Ok(None)` when the request was already consumed, expired or
/// cleaned up. The caller must not probe without a loaded request.
///
/// # Errors
///
/// Decryption or JSON parsing failures fail closed with [`StoreError::Invalid`].
pub async fn load_manual_request(
    pool: &PgPool,
    sealer: &Sealer,
    group_id: i64,
) -> StoreResult<Option<LoadedManualRequest>> {
    let row = sqlx::query_as::<_, (i64, i64, String, DateTime<Utc>)>(
        "SELECT id, group_id, options_encrypted, expires_at
         FROM manualrequest
         WHERE group_id = $1 AND state = 'pending' AND expires_at > now()",
    )
    .bind(group_id)
    .fetch_optional(pool)
    .await?;
    let Some((id, group_id, ciphertext, expires_at)) = row else {
        return Ok(None);
    };
    let clear = sealer.open(&ciphertext);
    if clear.is_empty() {
        return Err(StoreError::Invalid(
            "manual request options could not be decrypted".to_owned(),
        ));
    }
    let options = serde_json::from_str(&clear)
        .map_err(|_| StoreError::Invalid("manual request options are malformed".to_owned()))?;
    Ok(Some(LoadedManualRequest {
        id,
        group_id,
        options,
        expires_at,
    }))
}

/// Mark a manual request consumed and erase its ciphertext in the caller's
/// successful completion transaction.
///
/// Returns `false` when the request is no longer pending or has expired.
pub async fn consume_manual_request_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    group_id: i64,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "UPDATE manualrequest
         SET state = 'done',
             consumed_at = now(),
             options_encrypted = '',
             updated_at = now()
         WHERE group_id = $1 AND state = 'pending' AND expires_at > now()",
    )
    .bind(group_id)
    .execute(&mut **transaction)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Expire a manual request and erase its options for a terminal worker outcome.
///
/// Dead, cancelled, or generation-rejected manual groups must not leave a
/// reusable request behind. The caller controls the surrounding transaction.
pub async fn expire_manual_request_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    group_id: i64,
) -> StoreResult<bool> {
    let result = sqlx::query(
        "UPDATE manualrequest
         SET state = 'expired',
             options_encrypted = '',
             updated_at = now()
         WHERE group_id = $1",
    )
    .bind(group_id)
    .execute(&mut **transaction)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Whether a validation worker has heartbeated within the freshness window.
///
/// Freshness is evaluated by PostgreSQL (`now()`) and is ten seconds.
pub async fn worker_online(pool: &PgPool) -> StoreResult<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1
             FROM worker_heartbeat
             WHERE stage = 'validation'
               AND last_seen >= now() - make_interval(secs => $1)
         )",
    )
    .bind(VALIDATION_HEARTBEAT_FRESHNESS.as_secs_f64())
    .fetch_one(pool)
    .await
    .map_err(StoreError::from)
}

/// Expire TTL-lapsed manual requests and cancel their durable work.
///
/// Expired pending/consumed ciphertext is erased, linked queued/claimed groups
/// are cancelled and queued members are cancelled. This helper is intentionally
/// independent of the HTTP layer so the panel or worker can run it periodically.
pub async fn cleanup_expired(pool: &PgPool) -> StoreResult<CleanupReport> {
    let (expired_requests, cancelled_groups, cancelled_members): (i64, i64, i64) = sqlx::query_as(
        r#"
            WITH expired AS (
                UPDATE manualrequest
                SET state = 'expired',
                    options_encrypted = '',
                    updated_at = now()
                WHERE state IN ('pending', 'consumed') AND expires_at <= now()
                RETURNING group_id
            ),
            cancelled_groups AS (
                UPDATE validationgroup g
                SET state = 'cancelled',
                    cancel_requested_at = now(),
                    claim_token = NULL,
                    lease_until = NULL,
                    claimed_by = '',
                    updated_at = now()
                WHERE g.id IN (SELECT group_id FROM expired)
                  AND g.state IN ('queued', 'claimed')
                RETURNING g.id
            ),
            cancelled_members AS (
                UPDATE validationmember m
                SET state = 'cancelled',
                    cancel_requested_at = now()
                WHERE m.group_id IN (SELECT group_id FROM expired)
                  AND m.state = 'queued'
                RETURNING m.group_id
            )
            SELECT
                (SELECT count(*) FROM expired),
                (SELECT count(*) FROM cancelled_groups),
                (SELECT count(*) FROM cancelled_members)
            "#,
    )
    .fetch_one(pool)
    .await?;
    Ok(CleanupReport {
        expired_requests,
        cancelled_groups,
        cancelled_members,
    })
}

/// Wait for the group's persisted validation record and rebuild the 0.3.0
/// manual report.
///
/// Each poll checks the group's own completion first, then worker liveness. A
/// missing or stale heartbeat returns `503`; timeout returns `504` with a
/// detail object containing `group_id`.
///
/// # Errors
///
/// Returns `500` when the state has no PostgreSQL handle or a store query
/// fails, `503` when the worker is offline and `504` on timeout.
pub async fn wait_for_group(
    state: &AppState,
    group_id: i64,
    timeout: Duration,
) -> ApiResult<ManualReport> {
    let Some(db) = state.db.as_ref() else {
        return Err(ApiError::internal());
    };
    let started = Instant::now();
    loop {
        if let Some(report) = completed_manual_report(db.pool(), group_id)
            .await
            .map_err(|error| ApiError::from_store(&error, "manual.wait"))?
        {
            return Ok(report);
        }
        if !worker_online(db.pool())
            .await
            .map_err(|error| ApiError::from_store(&error, "manual.worker_online"))?
        {
            return Err(ApiError::new(
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                "validation worker is offline",
            ));
        }
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            return Err(ApiError {
                status: axum::http::StatusCode::GATEWAY_TIMEOUT,
                detail: json!({
                    "group_id": group_id,
                    "message": "manual validation timed out",
                }),
            });
        }
        tokio::time::sleep((timeout - elapsed).min(MANUAL_WAIT_POLL)).await;
    }
}

/// Run the in-memory API-contract fallback.
///
/// Production always takes the durable PostgreSQL path. The in-memory router
/// has no queue tables, so it keeps the previous synchronous engine and store
/// behavior behind this clearly separated helper.
///
/// # Errors
///
/// Returns `500` when the blocking task or in-memory persistence fails.
pub async fn validate_in_memory(
    state: &AppState,
    finding: &FindingRow,
    api_key: String,
    request: ManualRequest,
) -> ApiResult<ManualReport> {
    let blocking_state = state.clone();
    let blocking_finding = finding.clone();
    let write_key = api_key.clone();
    let report = tokio::task::spawn_blocking(move || {
        manual_validate(&blocking_state, &blocking_finding, &api_key, &request)
    })
    .await
    .map_err(|error| {
        tracing::error!(%error, "manual validation task panicked");
        ApiError::internal()
    })?;
    let write = validation_write(finding, &report, &write_key);
    state
        .panel_store
        .apply_validation(&write)
        .await
        .map_err(|error| ApiError::from_store(&error, "findings.validate"))?;
    Ok(report)
}

#[derive(sqlx::FromRow)]
struct CompletedManual {
    provider: String,
    status: String,
    method: String,
    error: String,
    http_status: i32,
    endpoint: String,
    latency_ms: i32,
    quota_status: String,
    quota_kind: String,
    quota_raw: String,
    quota_limit: String,
    quota_used: String,
    quota_remaining: String,
    attempts: Json<Value>,
    checked_at: Option<DateTime<Utc>>,
    auth_status: String,
    capability_status: String,
    unprobed_routes: i32,
}

async fn completed_manual_report(
    pool: &PgPool,
    group_id: i64,
) -> StoreResult<Option<ManualReport>> {
    let completed = sqlx::query_as::<_, CompletedManual>(
        "SELECT f.provider, v.status, v.method, v.error, v.http_status,
                v.endpoint, v.latency_ms, v.quota_status, v.quota_kind,
                v.quota_raw, v.quota_limit, v.quota_used, v.quota_remaining,
                v.attempts_json AS attempts, v.checked_at, v.auth_status,
                v.capability_status, v.unprobed_routes
         FROM validationgroup g
         JOIN validationmember m ON m.group_id = g.id AND m.state = 'done'
         JOIN validationrecord v ON v.finding_id = m.finding_id
         JOIN finding f ON f.id = m.finding_id
         WHERE g.id = $1
           AND m.applied_generation >= g.generation
           AND v.applied_generation = m.applied_generation
         ORDER BY m.finding_id
         LIMIT 1",
    )
    .bind(group_id)
    .fetch_optional(pool)
    .await?;
    let Some(completed) = completed else {
        return Ok(None);
    };

    let requested_route = manual_route(&completed.provider, &completed.endpoint);
    let (models, selected_model, failed_models) = model_details(&completed.attempts.0);
    Ok(Some(ManualReport {
        status: completed.status,
        method: completed.method,
        error: completed.error,
        http_status: completed.http_status,
        endpoint: completed.endpoint,
        latency_ms: completed.latency_ms,
        quota_status: completed.quota_status,
        quota_kind: completed.quota_kind,
        quota_raw: completed.quota_raw,
        quota_limit: completed.quota_limit,
        quota_used: completed.quota_used,
        quota_remaining: completed.quota_remaining,
        models,
        selected_model,
        failed_models,
        attempts: completed.attempts.0,
        checked_at: iso_utc(completed.checked_at.unwrap_or_else(Utc::now)),
        auth_status: completed.auth_status,
        capability_status: completed.capability_status,
        unprobed_routes: u32::try_from(completed.unprobed_routes).unwrap_or(0),
        family: family_for_provider(&completed.provider),
        route: requested_route,
        options: Value::Object(serde_json::Map::new()),
        extra: Value::Object(serde_json::Map::new()),
    }))
}

fn model_details(attempts: &Value) -> (Vec<String>, String, Vec<String>) {
    let mut models = Vec::new();
    let mut selected_model = String::new();
    let mut failed_models = Vec::new();
    let Some(attempts) = attempts.as_array() else {
        return (models, selected_model, failed_models);
    };
    for attempt in attempts {
        let Some(model) = attempt
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.is_empty())
        else {
            continue;
        };
        if !models.iter().any(|seen| seen == model) {
            models.push(model.to_owned());
        }
        let response_ok = attempt
            .get("response_ok")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if response_ok && selected_model.is_empty() {
            selected_model = model.to_owned();
        } else if !response_ok && !failed_models.iter().any(|seen| seen == model) {
            failed_models.push(model.to_owned());
        }
    }
    (models, selected_model, failed_models)
}

async fn load_persisted_finding(
    transaction: &mut Transaction<'_, Postgres>,
    finding_id: i64,
) -> StoreResult<PersistedFinding> {
    sqlx::query_as::<_, PersistedFinding>(
        "SELECT run_id, provider, fingerprint, status, candidate_class,
                key_verdict, is_canary
         FROM finding
         WHERE id = $1
         FOR SHARE",
    )
    .bind(finding_id)
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or_else(|| StoreError::Invalid(format!("finding {finding_id} does not exist")))
}

fn manual_base_key(
    provider: &str,
    fingerprint: &str,
    route_options_hash: &str,
    route_context_hash: &str,
    generation: i64,
) -> String {
    sha256_hex(&format!(
        "{provider}|{fingerprint}|{route_options_hash}|{route_context_hash}|manual|{generation}"
    ))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use akc_classify::{CandidateClass, KeyVerdict, LegacyStatus};
    use axum::http::StatusCode;
    use chrono::{Duration as ChronoDuration, Utc};
    use sqlx::{PgPool, Row};

    use super::{
        ManualOptions, PersistedFinding, cleanup_expired, consume_manual_request_in_tx, enqueue,
        enqueue_many, load_manual_request, manual_enqueue_eligible, wait_for_group, worker_online,
    };
    use crate::app::{ApiError, AppState, PanelConfig};
    use crate::crypto::{Sealer, sha256_hex};
    use crate::db::Db;
    use crate::validations::ManualMode;

    static HEARTBEAT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn manual_enqueue_gate_allows_terminal_revalidation() {
        let terminal = PersistedFinding {
            run_id: "run-manual-gate".to_owned(),
            provider: "openai".to_owned(),
            fingerprint: "fingerprint-manual-gate".to_owned(),
            status: "VALID".to_owned(),
            candidate_class: "CANDIDATE".to_owned(),
            key_verdict: "FORMAT_VALID".to_owned(),
            is_canary: false,
        };
        assert!(
            manual_enqueue_eligible(&terminal),
            "manual revalidation must not reuse the auto-only UNVERIFIED gate"
        );

        let canary = PersistedFinding {
            status: "UNVERIFIED".to_owned(),
            is_canary: true,
            ..terminal
        };
        assert!(!manual_enqueue_eligible(&canary));
    }

    fn unique(prefix: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        format!("task6-{prefix}-{nanos}-{counter}")
    }

    fn secret() -> String {
        "task6-panel-secret-for-encrypted-manual-options".to_owned()
    }

    fn sealer() -> Sealer {
        Sealer::new(&secret())
    }

    async fn test_db() -> Option<Db> {
        let Some(url) = std::env::var("AKC_TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
        else {
            let _ = writeln!(
                std::io::stderr(),
                "SKIP: AKC_TEST_DATABASE_URL is not set; PostgreSQL manual-request tests were not run."
            );
            return None;
        };
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        Some(db)
    }

    async fn test_state(db: &Db) -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temporary panel directory");
        let config = PanelConfig::new(dir.path().join("runs"), dir.path().join("state"), secret());
        (AppState::postgres(config, db.clone()), dir)
    }

    fn options(api_key: &str) -> ManualOptions {
        let mut headers = BTreeMap::new();
        headers.insert("X-Relay-Tenant".to_owned(), "task6".to_owned());
        ManualOptions {
            mode: "quota".to_owned(),
            endpoint: "https://relay.example.com/v1".to_owned(),
            headers,
            routes: Vec::new(),
            api_key: api_key.to_owned(),
        }
    }

    async fn seed_run(pool: &PgPool, run_id: &str) {
        sqlx::query("INSERT INTO scanrun (id, status) VALUES ($1, 'running')")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("insert task6 run");
    }

    async fn seed_finding(
        pool: &PgPool,
        run_id: &str,
        provider: &str,
        fingerprint: &str,
        eligible: bool,
    ) -> i64 {
        seed_finding_with_path(
            pool,
            run_id,
            provider,
            fingerprint,
            eligible,
            "src/task6.rs",
        )
        .await
    }

    async fn seed_finding_with_path(
        pool: &PgPool,
        run_id: &str,
        provider: &str,
        fingerprint: &str,
        eligible: bool,
        path: &str,
    ) -> i64 {
        let (status, candidate_class, key_verdict, confidence, reasons) = if eligible {
            (
                LegacyStatus::Unverified.as_str(),
                CandidateClass::Candidate.as_str(),
                KeyVerdict::FormatValid.as_str(),
                0.9,
                serde_json::json!([]),
            )
        } else {
            (
                LegacyStatus::Placeholder.as_str(),
                CandidateClass::ConfirmedFake.as_str(),
                KeyVerdict::Placeholder.as_str(),
                0.9,
                serde_json::json!(["low_entropy"]),
            )
        };
        sqlx::query_scalar(
            "INSERT INTO finding
                 (run_id, repo, path, line, scope, fingerprint, provider, status,
                  candidate_class, key_verdict, confidence, is_canary, reasons_json)
             VALUES ($1, $2, $3, 7, '', $4, $5, $6, $7, $8, $9, false, $10)
             RETURNING id",
        )
        .bind(run_id)
        .bind("task6/repo")
        .bind(path)
        .bind(fingerprint)
        .bind(provider)
        .bind(status)
        .bind(candidate_class)
        .bind(key_verdict)
        .bind(confidence)
        .bind(reasons)
        .fetch_one(pool)
        .await
        .expect("insert task6 finding")
    }

    async fn seed_auto_group(pool: &PgPool, provider: &str, fingerprint: &str) -> (i64, i64) {
        let base_key = unique("auto-base");
        sqlx::query_as(
            "INSERT INTO validationgroup
                 (base_key, generation, probe_group, pipeline_mode, provider,
                  fingerprint, route_options_hash, route_context_hash, mode, priority)
             VALUES ($1, nextval('validation_generation_seq'), $2, 'queue', $3, $4,
                     '', '', 'auto', 100)
             RETURNING id, generation",
        )
        .bind(&base_key)
        .bind(format!("{base_key}:auto"))
        .bind(provider)
        .bind(fingerprint)
        .fetch_one(pool)
        .await
        .expect("insert auto validation group")
    }

    async fn clear_validation_heartbeats(pool: &PgPool) {
        sqlx::query("DELETE FROM worker_heartbeat WHERE stage = 'validation'")
            .execute(pool)
            .await
            .expect("clear validation heartbeats");
    }

    async fn seed_heartbeat(pool: &PgPool, worker_id: &str, age: ChronoDuration) {
        sqlx::query(
            "INSERT INTO worker_heartbeat (worker_id, stage, host, pid, last_seen)
             VALUES ($1, 'validation', 'task6', 0, now() + make_interval(secs => $2))
             ON CONFLICT (worker_id) DO UPDATE
             SET stage = EXCLUDED.stage, last_seen = EXCLUDED.last_seen",
        )
        .bind(worker_id)
        .bind(age.num_seconds() as f64)
        .execute(pool)
        .await
        .expect("seed validation heartbeat");
    }

    async fn seed_validation_record(
        pool: &PgPool,
        run_id: &str,
        finding_id: i64,
        provider: &str,
        generation: i64,
        status: &str,
        quota_remaining: &str,
    ) {
        sqlx::query(
            "INSERT INTO validationrecord
                 (run_id, finding_id, provider, status, auth_status, capability_status,
                  method, http_status, endpoint, latency_ms, quota_limit, quota_used,
                  quota_remaining, quota_status, quota_kind, quota_raw, attempts_json,
                  error, checked_at, unprobed_routes, applied_generation)
             VALUES ($1, $2, $3, $4, 'AUTH_VALID', 'CAPABILITY_OK',
                     'manual_quota', 200, 'https://relay.example.com/v1/quota', 42,
                     '100', '10', $5, 'QUOTA_OK', 'manual', '{\"remaining\":90}',
                     '[]'::jsonb, '', now(), 0, $6)",
        )
        .bind(run_id)
        .bind(finding_id)
        .bind(provider)
        .bind(status)
        .bind(quota_remaining)
        .bind(generation)
        .execute(pool)
        .await
        .expect("seed validation record");
    }

    async fn complete_group_member(pool: &PgPool, group_id: i64, finding_id: i64, generation: i64) {
        sqlx::query(
            "UPDATE validationmember
             SET state = 'done', applied_generation = $3
             WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .bind(generation)
        .execute(pool)
        .await
        .expect("complete validation member");
    }

    async fn cleanup(pool: &PgPool, run_id: &str, fingerprint: &str, worker_id: &str) {
        sqlx::query("DELETE FROM validationgroup WHERE fingerprint = $1")
            .bind(fingerprint)
            .execute(pool)
            .await
            .expect("delete task6 groups");
        sqlx::query("DELETE FROM validationrecord WHERE run_id = $1")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete task6 validation records");
        sqlx::query("DELETE FROM finding WHERE run_id = $1")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete task6 findings");
        sqlx::query("DELETE FROM scanrun WHERE id = $1")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete task6 run");
        sqlx::query("DELETE FROM worker_heartbeat WHERE worker_id = $1")
            .bind(worker_id)
            .execute(pool)
            .await
            .expect("delete task6 worker heartbeat");
    }

    fn assert_detail_group_id(error: &ApiError, expected_group_id: i64) {
        assert_eq!(error.detail["group_id"], expected_group_id);
    }

    #[tokio::test]
    async fn enqueue_persists_encrypted_options_priority_and_member() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("encrypted-run");
        let provider = unique("encrypted-provider");
        let fingerprint = unique("encrypted-fingerprint");
        let worker_id = unique("encrypted-worker");
        let api_key = ["sk", "-task6-", "encrypted-key-material"].concat();
        let clear = options(&api_key);
        let clear_json = serde_json::to_string(&clear).expect("serialize manual options");

        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &clear,
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue manual request")
        .expect("eligible finding");

        let group = sqlx::query(
            "SELECT mode, priority, generation, manual_request_id, member_revision
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(pool)
        .await
        .expect("load manual group");
        assert_eq!(group.get::<String, _>("mode"), "manual");
        assert_eq!(group.get::<i32, _>("priority"), 0);
        assert!(group.get::<i64, _>("generation") > 0);
        assert_eq!(group.get::<i64, _>("member_revision"), 1);

        let request = sqlx::query(
            "SELECT id, state, options_encrypted, options_fingerprint
             FROM manualrequest WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_one(pool)
        .await
        .expect("load manual request");
        let request_id: i64 = request.get("id");
        let ciphertext: String = request.get("options_encrypted");
        assert_eq!(request.get::<String, _>("state"), "pending");
        assert!(!ciphertext.is_empty());
        assert!(!ciphertext.contains(&api_key));
        assert_eq!(sealer().open(&ciphertext), clear_json);
        assert_eq!(
            request.get::<String, _>("options_fingerprint"),
            sha256_hex(&clear_json)
        );
        assert_eq!(
            group.get::<Option<i64>, _>("manual_request_id"),
            Some(request_id)
        );
        let loaded = load_manual_request(pool, &sealer(), group_id)
            .await
            .expect("load encrypted manual request")
            .expect("pending request");
        assert_eq!(loaded.id, request_id);
        assert_eq!(loaded.group_id, group_id);
        assert_eq!(loaded.options.api_key, api_key);
        assert_eq!(loaded.options.endpoint, clear.endpoint);
        assert_eq!(
            loaded.options.to_request().expect("valid mode").mode,
            ManualMode::Quota
        );

        let member = sqlx::query(
            "SELECT state, run_id FROM validationmember
             WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .fetch_one(pool)
        .await
        .expect("load manual member");
        assert_eq!(member.get::<String, _>("state"), "queued");
        assert_eq!(member.get::<String, _>("run_id"), run_id);

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn manual_enqueue_allows_terminal_revalidation_but_not_context_suspect() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("terminal-run");
        let provider = unique("terminal-provider");
        let fingerprint = unique("terminal-fingerprint");
        let worker_id = unique("terminal-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        sqlx::query(
            "UPDATE finding
             SET status = 'VALID', validation_status = 'VALID'
             WHERE id = $1",
        )
        .bind(finding_id)
        .execute(pool)
        .await
        .expect("mark finding terminal");

        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-terminal-revalidation"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue terminal finding")
        .expect("manual revalidation must be allowed");
        assert!(group_id > 0);

        let context_fingerprint = unique("context-fingerprint");
        let context_id = seed_finding(pool, &run_id, &provider, &context_fingerprint, true).await;
        sqlx::query(
            "UPDATE finding
             SET candidate_class = 'CONTEXT_SUSPECT', status = 'LOW_CONFIDENCE',
                 key_verdict = 'FORMAT_VALID'
             WHERE id = $1",
        )
        .bind(context_id)
        .execute(pool)
        .await
        .expect("mark finding context-suspect");
        let skipped = enqueue(
            pool,
            &sealer(),
            context_id,
            &options("sk-task6-context-revalidation"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("evaluate context-suspect finding");
        assert_eq!(skipped, None);

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
        cleanup(pool, &run_id, &context_fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn manual_enqueue_many_attaches_all_siblings_to_one_probe_group() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("many-run");
        let provider = unique("many-provider");
        let fingerprint = unique("many-fingerprint");
        let worker_id = unique("many-worker");
        seed_run(pool, &run_id).await;
        let first =
            seed_finding_with_path(pool, &run_id, &provider, &fingerprint, true, "src/first.rs")
                .await;
        let second = seed_finding_with_path(
            pool,
            &run_id,
            &provider,
            &fingerprint,
            true,
            "src/second.rs",
        )
        .await;

        let group_id = enqueue_many(
            pool,
            &sealer(),
            &[second, first],
            &options("sk-task6-many-siblings"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue sibling findings")
        .expect("siblings are eligible");
        let group: (i64, i64) = sqlx::query_as(
            "SELECT member_revision,
                    (SELECT count(*) FROM validationmember WHERE group_id = $1)
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(pool)
        .await
        .expect("read sibling group");
        assert_eq!(group, (2, 2));

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn consuming_manual_request_erases_options_and_is_one_time() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("consume-run");
        let provider = unique("consume-provider");
        let fingerprint = unique("consume-fingerprint");
        let worker_id = unique("consume-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-consume"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue consumable request")
        .expect("eligible finding");

        let mut transaction = pool.begin().await.expect("begin request consumption");
        assert!(
            consume_manual_request_in_tx(&mut transaction, group_id)
                .await
                .expect("consume manual request")
        );
        transaction.commit().await.expect("commit consumption");

        let request = sqlx::query(
            "SELECT state, options_encrypted, consumed_at
             FROM manualrequest WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_one(pool)
        .await
        .expect("load consumed request");
        assert_eq!(request.get::<String, _>("state"), "done");
        assert_eq!(request.get::<String, _>("options_encrypted"), "");
        assert!(
            request
                .get::<Option<chrono::DateTime<Utc>>, _>("consumed_at")
                .is_some()
        );

        let mut transaction = pool.begin().await.expect("begin repeat consumption");
        assert!(
            !consume_manual_request_in_tx(&mut transaction, group_id)
                .await
                .expect("reject repeat consumption")
        );
        transaction.rollback().await.expect("rollback repeat");

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn enqueue_returns_none_for_persisted_fake_without_rows() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("fake-run");
        let provider = unique("fake-provider");
        let fingerprint = unique("fake-fingerprint");
        let worker_id = unique("fake-worker");
        let clear = options("sk-task6-fake");
        let clear_json = serde_json::to_string(&clear).expect("serialize manual options");
        let fingerprint_hash = sha256_hex(&clear_json);
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, false).await;

        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &clear,
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("eligibility check succeeds");
        assert_eq!(group_id, None);

        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(pool)
                .await
                .expect("count rejected groups");
        assert_eq!(groups, 0);
        let requests: i64 =
            sqlx::query_scalar("SELECT count(*) FROM manualrequest WHERE options_fingerprint = $1")
                .bind(fingerprint_hash)
                .fetch_one(pool)
                .await
                .expect("count manual requests");
        assert_eq!(requests, 0);

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn enqueue_with_unconfigured_sealer_leaves_no_rows() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("sealer-run");
        let provider = unique("sealer-provider");
        let fingerprint = unique("sealer-fingerprint");
        let worker_id = unique("sealer-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;

        enqueue(
            pool,
            &Sealer::new(""),
            finding_id,
            &options("sk-task6-unsealed"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect_err("an unconfigured sealer must fail closed");

        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(pool)
                .await
                .expect("count sealer-failure groups");
        assert_eq!(groups, 0);
        let requests: i64 = sqlx::query_scalar(
            "SELECT count(*)
             FROM manualrequest r
             JOIN validationgroup g ON g.id = r.group_id
             WHERE g.fingerprint = $1",
        )
        .bind(&fingerprint)
        .fetch_one(pool)
        .await
        .expect("count sealer-failure requests");
        assert_eq!(requests, 0);

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn cleanup_expired_cancels_work_and_erases_options() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("expiry-run");
        let provider = unique("expiry-provider");
        let fingerprint = unique("expiry-fingerprint");
        let worker_id = unique("expiry-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-expired"),
            0.5,
            Duration::from_millis(20),
        )
        .await
        .expect("enqueue expiring request")
        .expect("eligible finding");
        sqlx::query(
            "UPDATE validationgroup
             SET state = 'claimed',
                 claimed_by = 'task6-expiry-claimer',
                 lease_until = now() + interval '5 minutes'
             WHERE id = $1",
        )
        .bind(group_id)
        .execute(pool)
        .await
        .expect("mark expired group claimed");

        tokio::time::sleep(Duration::from_millis(50)).await;
        let report = cleanup_expired(pool)
            .await
            .expect("cleanup expired requests");
        assert!(report.expired_requests >= 1);

        let request =
            sqlx::query("SELECT state, options_encrypted FROM manualrequest WHERE group_id = $1")
                .bind(group_id)
                .fetch_one(pool)
                .await
                .expect("load expired request");
        assert_eq!(request.get::<String, _>("state"), "expired");
        assert_eq!(request.get::<String, _>("options_encrypted"), "");

        let group = sqlx::query(
            "SELECT state, cancel_requested_at, claimed_by
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(pool)
        .await
        .expect("load expired group");
        assert_eq!(group.get::<String, _>("state"), "cancelled");
        assert!(
            group
                .get::<Option<chrono::DateTime<Utc>>, _>("cancel_requested_at")
                .is_some()
        );
        assert_eq!(group.get::<String, _>("claimed_by"), "");

        let member = sqlx::query(
            "SELECT state, cancel_requested_at FROM validationmember
             WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .fetch_one(pool)
        .await
        .expect("load expired member");
        assert_eq!(member.get::<String, _>("state"), "cancelled");
        assert!(
            member
                .get::<Option<chrono::DateTime<Utc>>, _>("cancel_requested_at")
                .is_some()
        );
        assert!(
            load_manual_request(pool, &sealer(), group_id)
                .await
                .expect("load expired options")
                .is_none(),
            "an expired request must not be handed to a worker"
        );

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn wait_reports_504_timeout_with_group_id() {
        let Some(db) = test_db().await else {
            return;
        };
        let _heartbeat_guard = HEARTBEAT_LOCK.lock().await;
        let pool = db.pool();
        let (state, _dir) = test_state(&db).await;
        let run_id = unique("timeout-run");
        let provider = unique("timeout-provider");
        let fingerprint = unique("timeout-fingerprint");
        let worker_id = unique("timeout-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        seed_heartbeat(pool, &worker_id, ChronoDuration::zero()).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-timeout"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue timeout request")
        .expect("eligible finding");

        let error = wait_for_group(&state, group_id, Duration::from_millis(25))
            .await
            .expect_err("wait must time out");
        assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
        assert_detail_group_id(&error, group_id);
        assert_eq!(
            error.detail,
            serde_json::json!({
                "group_id": group_id,
                "message": "manual validation timed out",
            })
        );

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn wait_reports_503_when_heartbeat_is_missing_or_stale() {
        let Some(db) = test_db().await else {
            return;
        };
        let _heartbeat_guard = HEARTBEAT_LOCK.lock().await;
        let pool = db.pool();
        let (state, _dir) = test_state(&db).await;
        let run_id = unique("offline-run");
        let provider = unique("offline-provider");
        let fingerprint = unique("offline-fingerprint");
        let worker_id = unique("offline-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-offline"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue offline request")
        .expect("eligible finding");

        clear_validation_heartbeats(pool).await;
        assert!(!worker_online(pool).await.expect("missing heartbeat"));
        let error = wait_for_group(&state, group_id, Duration::from_secs(1))
            .await
            .expect_err("a missing heartbeat must fail fast");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);

        seed_heartbeat(pool, &worker_id, ChronoDuration::seconds(-11)).await;
        assert!(!worker_online(pool).await.expect("stale heartbeat"));
        let error = wait_for_group(&state, group_id, Duration::from_secs(1))
            .await
            .expect_err("a stale heartbeat must fail fast");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);

        seed_heartbeat(pool, &worker_id, ChronoDuration::zero()).await;
        assert!(worker_online(pool).await.expect("fresh heartbeat"));

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn wait_rechecks_worker_liveness_during_poll() {
        let Some(db) = test_db().await else {
            return;
        };
        let _heartbeat_guard = HEARTBEAT_LOCK.lock().await;
        let pool = db.pool();
        let (state, _dir) = test_state(&db).await;
        let run_id = unique("liveness-run");
        let provider = unique("liveness-provider");
        let fingerprint = unique("liveness-fingerprint");
        let worker_id = unique("liveness-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        seed_heartbeat(pool, &worker_id, ChronoDuration::seconds(-8)).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-liveness"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue liveness request")
        .expect("eligible finding");

        let waiting_state = state.clone();
        let waiter = tokio::spawn(async move {
            wait_for_group(&waiting_state, group_id, Duration::from_millis(600)).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        seed_heartbeat(pool, &worker_id, ChronoDuration::seconds(-11)).await;

        let error = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter finishes")
            .expect("waiter task")
            .expect_err("a stale heartbeat must interrupt polling");
        assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn pending_request_reloads_after_group_claim_expiry() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("reload-run");
        let provider = unique("reload-provider");
        let fingerprint = unique("reload-fingerprint");
        let worker_id = unique("reload-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-reload"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue reload request")
        .expect("eligible finding");

        let first = load_manual_request(pool, &sealer(), group_id)
            .await
            .expect("load pending request")
            .expect("pending request");
        sqlx::query(
            "UPDATE validationgroup
             SET state = 'claimed', claim_token = gen_random_uuid(),
                 lease_epoch = 1, lease_until = now() - interval '1 second',
                 claimed_by = 'task6-worker'
             WHERE id = $1",
        )
        .bind(group_id)
        .execute(pool)
        .await
        .expect("claim manual group");
        sqlx::query(
            "UPDATE validationgroup
             SET state = 'queued', claim_token = NULL, lease_until = NULL,
                 claimed_by = ''
             WHERE id = $1 AND lease_until < now()",
        )
        .bind(group_id)
        .execute(pool)
        .await
        .expect("expire and requeue claim");

        let second = load_manual_request(pool, &sealer(), group_id)
            .await
            .expect("reload pending request")
            .expect("request remains pending");
        assert_eq!(second.id, first.id);
        assert_eq!(second.options.api_key, first.options.api_key);
        let request =
            sqlx::query("SELECT state, consumed_at FROM manualrequest WHERE group_id = $1")
                .bind(group_id)
                .fetch_one(pool)
                .await
                .expect("load request state");
        assert_eq!(request.get::<String, _>("state"), "pending");
        assert!(
            request
                .get::<Option<chrono::DateTime<Utc>>, _>("consumed_at")
                .is_none()
        );

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn wait_reconstructs_success_envelope() {
        let Some(db) = test_db().await else {
            return;
        };
        let _heartbeat_guard = HEARTBEAT_LOCK.lock().await;
        let pool = db.pool();
        let (state, _dir) = test_state(&db).await;
        let run_id = unique("success-run");
        let provider = unique("success-provider");
        let fingerprint = unique("success-fingerprint");
        let worker_id = unique("success-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        seed_heartbeat(pool, &worker_id, ChronoDuration::zero()).await;
        let group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-success"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue success request")
        .expect("eligible finding");
        let generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(group_id)
                .fetch_one(pool)
                .await
                .expect("load group generation");

        seed_validation_record(
            pool, &run_id, finding_id, &provider, generation, "VALID", "90",
        )
        .await;
        complete_group_member(pool, group_id, finding_id, generation).await;

        let report = wait_for_group(&state, group_id, Duration::from_secs(1))
            .await
            .expect("wait for matching validation record");
        let finding = state
            .panel_store
            .find_finding(finding_id)
            .await
            .expect("load finding")
            .expect("finding exists");
        let envelope = crate::findings::manual_success_json(&finding, &report);
        let object = envelope.as_object().expect("response object");
        assert_eq!(object.len(), 2);
        assert!(object.contains_key("finding"));
        assert!(object.contains_key("manual"));
        let manual = envelope["manual"].as_object().expect("manual object");
        for key in [
            "status",
            "method",
            "error",
            "http_status",
            "endpoint",
            "latency_ms",
            "quota_status",
            "quota_kind",
            "quota_raw",
            "quota_limit",
            "quota_used",
            "quota_remaining",
            "models",
            "selected_model",
            "failed_models",
            "attempts",
            "checked_at",
            "raw_payload",
        ] {
            assert!(manual.contains_key(key), "manual.{key} is missing");
        }
        assert_eq!(envelope["finding"]["id"], finding_id);
        assert_eq!(envelope["manual"]["status"], "VALID");
        assert_eq!(envelope["manual"]["method"], "manual_quota");
        assert_eq!(envelope["manual"]["quota_remaining"], "90");

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn wait_requires_the_requested_groups_exact_generation() {
        let Some(db) = test_db().await else {
            return;
        };
        let _heartbeat_guard = HEARTBEAT_LOCK.lock().await;
        let pool = db.pool();
        let (state, _dir) = test_state(&db).await;
        let run_id = unique("exact-run");
        let provider = unique("exact-provider");
        let fingerprint = unique("exact-fingerprint");
        let worker_id = unique("exact-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        seed_heartbeat(pool, &worker_id, ChronoDuration::zero()).await;

        let earlier_group = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-earlier"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue earlier request")
        .expect("eligible finding");
        let later_group = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-later"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue later request")
        .expect("eligible finding");
        let earlier_generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(earlier_group)
                .fetch_one(pool)
                .await
                .expect("load earlier generation");
        let later_generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(later_group)
                .fetch_one(pool)
                .await
                .expect("load later generation");
        assert!(later_generation > earlier_generation);

        seed_validation_record(
            pool,
            &run_id,
            finding_id,
            &provider,
            later_generation,
            "VALID_LIMITED",
            "later",
        )
        .await;
        complete_group_member(pool, later_group, finding_id, later_generation).await;
        let later_report = wait_for_group(&state, later_group, Duration::from_secs(1))
            .await
            .expect("later group completes");
        assert_eq!(later_report.quota_remaining, "later");

        let error = wait_for_group(&state, earlier_group, Duration::from_millis(25))
            .await
            .expect_err("a later generation must not complete the earlier group");
        assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
        assert_detail_group_id(&error, earlier_group);

        sqlx::query(
            "UPDATE validationrecord
             SET status = 'VALID', quota_remaining = 'earlier',
                 applied_generation = $2
             WHERE finding_id = $1",
        )
        .bind(finding_id)
        .bind(earlier_generation)
        .execute(pool)
        .await
        .expect("replace record with earlier group completion");
        complete_group_member(pool, earlier_group, finding_id, earlier_generation).await;
        let earlier_report = wait_for_group(&state, earlier_group, Duration::from_secs(1))
            .await
            .expect("earlier group completes with its own record");
        assert_eq!(earlier_report.status, "VALID");
        assert_eq!(earlier_report.quota_remaining, "earlier");

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }

    #[tokio::test]
    async fn manual_group_uses_higher_generation_and_coexists_with_auto() {
        let Some(db) = test_db().await else {
            return;
        };
        let pool = db.pool();
        let run_id = unique("generation-run");
        let provider = unique("generation-provider");
        let fingerprint = unique("generation-fingerprint");
        let worker_id = unique("generation-worker");
        seed_run(pool, &run_id).await;
        let finding_id = seed_finding(pool, &run_id, &provider, &fingerprint, true).await;
        let (auto_group_id, auto_generation) = seed_auto_group(pool, &provider, &fingerprint).await;

        let manual_group_id = enqueue(
            pool,
            &sealer(),
            finding_id,
            &options("sk-task6-generation"),
            0.5,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue manual request")
        .expect("eligible finding");
        assert_ne!(manual_group_id, auto_group_id);

        let manual_generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(manual_group_id)
                .fetch_one(pool)
                .await
                .expect("load manual generation");
        assert!(manual_generation > auto_generation);

        let groups = sqlx::query_as::<_, (i64, String, i32)>(
            "SELECT generation, state, priority FROM validationgroup
             WHERE id = ANY($1) ORDER BY generation",
        )
        .bind([auto_group_id, manual_group_id])
        .fetch_all(pool)
        .await
        .expect("load coexisting groups");
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].1, "queued");
        assert_eq!(groups[0].2, 100);
        assert_eq!(groups[1].1, "queued");
        assert_eq!(groups[1].2, 0);

        cleanup(pool, &run_id, &fingerprint, &worker_id).await;
    }
}
