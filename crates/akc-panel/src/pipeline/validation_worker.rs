//! Durable, fenced validation-group worker.
//!
//! Group results are committed in one transaction: credential/route upsert,
//! `verificationevidence`, `validationrecord`, finding projection, member and
//! group state, and the report revision. Calling `PanelStore::apply_validation`
//! after commit is deliberately forbidden because it would rewrite the
//! validation/finding projection outside that transaction.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde_json::json;
use sqlx::Transaction;
use sqlx::postgres::types::PgInterval;
use sqlx::postgres::{PgPool, Postgres};
use sqlx::types::Json;
use uuid::Uuid;

use crate::app::AppState;
use crate::evidence::{
    AuthStatus, CapabilityStatus, ProbeOutcome, QuotaStatus, RouteEvidence, RouteEvidenceRecord,
    persist_route_evidence_in_tx, upsert_credential,
};
use crate::ingest::{merge_validation_counts, validation_counts_with};
use crate::pipeline::validation::{manual_validation_eligible, validation_eligible};
use crate::pipeline::{manual, report};
use crate::store::{FAKE_STATUSES, FindingRow, StoreError, StoreResult, ValidationWrite};
use crate::validations::{
    ManualMode, ManualReport, ManualRequest, manual_validate, validation_write,
};

const CLAIM_BATCH: i64 = 16;
const CLAIM_CONCURRENCY: usize = 8;
const LEASE: Duration = Duration::from_secs(120);
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const MANUAL_CLEANUP_INTERVAL: Duration = Duration::from_secs(60);
const MAX_STORED_ERROR_CHARS: usize = 4_096;

/// One validation group claimed under a fenced lease.
#[derive(Debug, Clone)]
pub struct ClaimedGroup {
    /// Group primary key.
    pub id: i64,
    /// Fencing token shared by one claim batch.
    pub claim_token: Uuid,
    /// Monotonic fencing generation of the group row.
    pub lease_epoch: i64,
    /// Validation generation fanned out to members.
    pub generation: i64,
    /// Lease duration used by this claim.
    pub lease: Duration,
}

/// Result of processing one claimed validation group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupOutcome {
    /// Records were committed for live members.
    Completed {
        /// Number of accepted validation records.
        written: usize,
        /// Number of deleted/cancelled members skipped.
        cancelled: usize,
    },
    /// Every queued member was deleted or cancelled.
    Cancelled,
    /// The claim was superseded or expired before commit.
    Stale,
    /// The group exhausted its retry budget or hit a non-retryable error.
    Dead,
    /// The probe failed retryably and the group was returned to the queue.
    Retryable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeDisposition {
    Commit,
    Retry {
        error_class: &'static str,
        error: &'static str,
    },
    Dead {
        error_class: &'static str,
        error: &'static str,
    },
}

fn classify_probe(report: &ManualReport) -> ProbeDisposition {
    classify_probe_status(&report.status, &report.error)
}

fn classify_probe_status(status: &str, error: &str) -> ProbeDisposition {
    match status {
        "VALID" | "VALID_LIMITED" | "VALID_NO_QUOTA" | "INVALID" | "FORBIDDEN" => {
            ProbeDisposition::Commit
        }
        "RATE_LIMITED" => ProbeDisposition::Retry {
            error_class: "rate_limited",
            error: "probe was rate limited",
        },
        "UNKNOWN" if !error.trim().is_empty() => ProbeDisposition::Retry {
            error_class: "probe_unknown",
            error: "probe returned UNKNOWN",
        },
        "NO_ENDPOINT" => ProbeDisposition::Dead {
            error_class: "no_endpoint",
            error: "provider has no probeable endpoint",
        },
        "NO_SECRET" => ProbeDisposition::Dead {
            error_class: "no_secret",
            error: "credential needs additional fields",
        },
        "NO_KEY" => ProbeDisposition::Dead {
            error_class: "no_key",
            error: "credential has no usable key",
        },
        "UNKNOWN_PROVIDER" => ProbeDisposition::Dead {
            error_class: "unknown_provider",
            error: "provider is not recognized",
        },
        _ => ProbeDisposition::Dead {
            error_class: "unknown_status",
            error: "probe returned an unrecognized status",
        },
    }
}

fn auto_finding_eligible(finding: &FindingRow) -> bool {
    let reasons: Vec<String> = finding
        .reasons
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    validation_eligible(
        &finding.status,
        &finding.candidate_class,
        &finding.key_verdict,
        finding.confidence,
        0.0,
        finding.is_canary,
        &reasons,
    )
}

fn manual_finding_eligible(finding: &FindingRow) -> bool {
    manual_validation_eligible(
        &finding.status,
        &finding.candidate_class,
        &finding.key_verdict,
        finding.is_canary,
    )
}

/// Run the validation worker forever.
pub async fn run(state: AppState) {
    let Some(db) = state.db.clone() else {
        return;
    };
    let pool = db.pool().clone();
    let worker = format!(
        "panel-validation-{}-{}",
        std::process::id(),
        Uuid::new_v4().simple()
    );
    let heartbeat_pool = pool.clone();
    let heartbeat_worker = worker.clone();
    let _heartbeat = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            ticker.tick().await;
            if let Err(error) = heartbeat(&heartbeat_pool, &heartbeat_worker).await {
                tracing::warn!(%error, "validation worker heartbeat failed");
            }
        }
    });
    let cleanup_pool = pool.clone();
    let _manual_cleanup = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(MANUAL_CLEANUP_INTERVAL);
        loop {
            ticker.tick().await;
            match manual::cleanup_expired(&cleanup_pool).await {
                Ok(report)
                    if report.expired_requests > 0
                        || report.cancelled_groups > 0
                        || report.cancelled_members > 0 =>
                {
                    tracing::debug!(
                        expired_requests = report.expired_requests,
                        cancelled_groups = report.cancelled_groups,
                        cancelled_members = report.cancelled_members,
                        "expired manual requests cleaned"
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(%error, "manual request cleanup failed");
                }
            }
        }
    });

    loop {
        let claimed = match claim_groups(&pool, &worker, CLAIM_BATCH, LEASE).await {
            Ok(claimed) => claimed,
            Err(error) => {
                tracing::warn!(%error, "validation group claim failed");
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            }
        };
        if claimed.is_empty() {
            tokio::time::sleep(POLL_INTERVAL).await;
            continue;
        }

        futures::stream::iter(claimed)
            .map(|claimed| {
                let state = state.clone();
                async move { process_claimed_group(&state, claimed).await }
            })
            .buffer_unordered(CLAIM_CONCURRENCY)
            .for_each(|result| async move {
                if let Err(error) = result {
                    tracing::warn!(%error, "validation group processing failed");
                }
            })
            .await;
    }
}

fn lease_interval(lease: Duration) -> StoreResult<PgInterval> {
    let microseconds = i64::try_from(lease.as_micros())
        .map_err(|_| StoreError::Invalid("validation lease is too large".to_owned()))?;
    Ok(PgInterval {
        months: 0,
        days: 0,
        microseconds,
    })
}

fn stored_error(error: &str) -> String {
    error.chars().take(MAX_STORED_ERROR_CHARS).collect()
}

async fn heartbeat(pool: &PgPool, worker: &str) -> StoreResult<()> {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let pid = i32::try_from(std::process::id()).unwrap_or(i32::MAX);
    sqlx::query(
        "INSERT INTO worker_heartbeat (worker_id, stage, host, pid, last_seen)
         VALUES ($1, 'validation', $2, $3, now())
         ON CONFLICT (worker_id) DO UPDATE SET
             stage = EXCLUDED.stage,
             host = EXCLUDED.host,
             pid = EXCLUDED.pid,
             last_seen = now()",
    )
    .bind(worker)
    .bind(host)
    .bind(pid)
    .execute(pool)
    .await?;
    Ok(())
}

/// Claim up to `batch` validation groups under one fresh fencing token.
pub async fn claim_groups(
    pool: &PgPool,
    worker: &str,
    batch: i64,
    lease: Duration,
) -> StoreResult<Vec<ClaimedGroup>> {
    if batch <= 0 {
        return Ok(Vec::new());
    }
    let token = Uuid::new_v4();
    let lease_interval = lease_interval(lease)?;
    let rows = sqlx::query_as::<_, (i64, Uuid, i64, i64)>(
        r#"
        WITH picked AS (
            SELECT g.id
            FROM validationgroup g
            WHERE g.pipeline_mode = 'queue'
              AND g.cancel_requested_at IS NULL
              AND g.delivery_attempts < g.max_deliveries
              AND (
                  (g.state = 'queued' AND g.available_at <= now())
                  OR (g.state = 'claimed' AND g.lease_until < now())
              )
            ORDER BY g.priority, g.id
            LIMIT $3
            FOR UPDATE SKIP LOCKED
        )
        UPDATE validationgroup g
        SET state = 'claimed',
            claimed_by = $1,
            claim_token = $2,
            lease_epoch = g.lease_epoch + 1,
            lease_until = now() + $4::interval,
            delivery_attempts = g.delivery_attempts + 1,
            updated_at = now()
        FROM picked
        WHERE g.id = picked.id
        RETURNING g.id, g.claim_token, g.lease_epoch, g.generation
        "#,
    )
    .bind(worker)
    .bind(token)
    .bind(batch)
    .bind(lease_interval)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(id, claim_token, lease_epoch, generation)| ClaimedGroup {
            id,
            claim_token,
            lease_epoch,
            generation,
            lease,
        })
        .collect())
}

/// Probe one claimed group once and fan the result out transactionally.
pub async fn process_claimed_group(
    state: &AppState,
    claimed: ClaimedGroup,
) -> StoreResult<GroupOutcome> {
    let Some(db) = state.db.clone() else {
        return Ok(GroupOutcome::Stale);
    };
    let pool = db.pool().clone();
    let renewal = tokio::spawn(renew_until_lost(pool.clone(), claimed.clone()));
    let result = process_group_once(state, &pool, &claimed).await;
    renewal.abort();
    result
}

async fn renew_until_lost(pool: PgPool, claimed: ClaimedGroup) {
    let every = (claimed.lease / 3).max(Duration::from_millis(1));
    let mut ticker = tokio::time::interval(every);
    loop {
        ticker.tick().await;
        match renew_group(&pool, &claimed).await {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                tracing::warn!(%error, group_id = claimed.id, "validation lease renewal failed");
                return;
            }
        }
    }
}

async fn renew_group(pool: &PgPool, claimed: &ClaimedGroup) -> StoreResult<bool> {
    let lease = lease_interval(claimed.lease)?;
    let result = sqlx::query(
        "UPDATE validationgroup
         SET lease_until = now() + $4::interval,
             updated_at = now()
         WHERE id = $1
           AND claim_token = $2
           AND lease_epoch = $3
           AND state = 'claimed'
           AND cancel_requested_at IS NULL
           AND lease_until > now()",
    )
    .bind(claimed.id)
    .bind(claimed.claim_token)
    .bind(claimed.lease_epoch)
    .bind(lease)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

async fn process_group_once(
    state: &AppState,
    pool: &PgPool,
    claimed: &ClaimedGroup,
) -> StoreResult<GroupOutcome> {
    let preparation = match prepare_group_probe(state, claimed).await {
        Ok(preparation) => preparation,
        Err(error) => {
            fail_claim(
                pool,
                claimed,
                true,
                "validation_prepare",
                "validation group preparation failed",
            )
            .await?;
            return Err(error);
        }
    };
    let probe = match preparation {
        ProbeDecision::Probe(probe) => probe,
        ProbeDecision::Stale => return Ok(GroupOutcome::Stale),
        ProbeDecision::Cancelled => return Ok(GroupOutcome::Cancelled),
        ProbeDecision::NoKey => {
            return fail_claim(
                pool,
                claimed,
                false,
                "missing_key",
                "representative finding has no decryptable key",
            )
            .await;
        }
    };

    let (api_key, request) = if let Some(options) = probe.manual_options.as_ref() {
        let request = match options.to_request() {
            Ok(request) => request,
            Err(error) => {
                tracing::warn!(
                    %error,
                    group_id = claimed.id,
                    "manual request options are invalid; cancelling group"
                );
                return cancel_claimed_group(pool, claimed).await;
            }
        };
        (options.api_key.clone(), request)
    } else {
        let api_key = state.sealer.open(&probe.representative.raw_key_encrypted);
        if api_key.is_empty() {
            return fail_claim(
                pool,
                claimed,
                false,
                "missing_key",
                "representative finding has no decryptable key",
            )
            .await;
        }
        let request = ManualRequest {
            mode: ManualMode::All,
            endpoint: String::new(),
            headers: BTreeMap::new(),
            routes: Vec::new(),
        };
        (api_key, request)
    };
    match confirm_representative_eligible(state, claimed, probe.representative.id).await {
        Ok(true) => {}
        Ok(false) => return Ok(GroupOutcome::Cancelled),
        Err(error) => {
            tracing::warn!(
                %error,
                group_id = claimed.id,
                "validation representative recheck failed"
            );
            return fail_claim(
                pool,
                claimed,
                true,
                "validation_recheck",
                "validation representative recheck failed",
            )
            .await;
        }
    }
    let probe_state = state.clone();
    let representative = probe.representative.clone();
    let probe_key = api_key.clone();
    let report = tokio::task::spawn_blocking(move || {
        manual_validate(&probe_state, &representative, &probe_key, &request)
    })
    .await
    .map_err(|_| StoreError::Invalid("validation probe task failed".to_owned()));
    let report = match report {
        Ok(report) => report,
        Err(error) => {
            tracing::warn!(%error, group_id = claimed.id, "validation probe task failed");
            return fail_claim(
                pool,
                claimed,
                true,
                "validation_probe",
                "validation probe task failed",
            )
            .await;
        }
    };

    if probe.manual_options.is_none() {
        match classify_probe(&report) {
            ProbeDisposition::Commit => {}
            ProbeDisposition::Retry { error_class, error } => {
                return fail_claim(pool, claimed, true, error_class, error).await;
            }
            ProbeDisposition::Dead { error_class, error } => {
                return fail_claim(pool, claimed, false, error_class, error).await;
            }
        }
    }

    match commit_group_result(state, claimed, &probe, &report, &api_key).await {
        Ok(outcome) => Ok(outcome),
        Err(error) => {
            tracing::warn!(%error, group_id = claimed.id, "validation commit failed");
            fail_claim(
                pool,
                claimed,
                true,
                "validation_commit",
                "validation group commit failed",
            )
            .await
        }
    }
}

async fn fail_claim(
    pool: &PgPool,
    claimed: &ClaimedGroup,
    retryable: bool,
    error_class: &str,
    error: &str,
) -> StoreResult<GroupOutcome> {
    let mut tx = pool.begin().await?;
    let state = sqlx::query_scalar::<_, String>(
        "UPDATE validationgroup
         SET failure_attempts = failure_attempts + 1,
             state = CASE
                 WHEN $4 AND failure_attempts + 1 < max_failures THEN 'queued'
                 ELSE 'dead'
             END,
             available_at = CASE
                 WHEN $4 AND failure_attempts + 1 < max_failures
                 THEN now() + make_interval(
                     secs => LEAST(
                         300::double precision,
                         power(
                             2::double precision,
                             LEAST(failure_attempts + 1, 8)::double precision
                         )
                     ) + floor(random() * 3::double precision)
                 )
                 ELSE now()
             END,
             claim_token = NULL,
             lease_until = NULL,
             claimed_by = '',
             last_error = $6,
             error_class = $5,
             dead_at = CASE
                 WHEN $4 AND failure_attempts + 1 < max_failures THEN NULL
                 ELSE now()
             END,
             updated_at = now()
         WHERE id = $1
           AND claim_token = $2
           AND lease_epoch = $3
           AND state = 'claimed'
           AND cancel_requested_at IS NULL
           AND lease_until > now()
         RETURNING state",
    )
    .bind(claimed.id)
    .bind(claimed.claim_token)
    .bind(claimed.lease_epoch)
    .bind(retryable)
    .bind(error_class)
    .bind(stored_error(error))
    .fetch_optional(&mut *tx)
    .await?;
    if state.as_deref() == Some("dead") {
        manual::expire_manual_request_in_tx(&mut tx, claimed.id).await?;
    }
    tx.commit().await?;
    Ok(match state.as_deref() {
        Some("queued") => GroupOutcome::Retryable,
        Some("dead") => GroupOutcome::Dead,
        _ => GroupOutcome::Stale,
    })
}

#[derive(Debug, sqlx::FromRow)]
struct FinishedGroup {
    generation: i64,
    member_revision: i64,
}

async fn finish_group_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    claimed: &ClaimedGroup,
) -> StoreResult<Option<FinishedGroup>> {
    let finished = sqlx::query_as::<_, FinishedGroup>(
        "UPDATE validationgroup
         SET state = 'done',
             claim_token = NULL,
             lease_until = NULL,
             claimed_by = '',
             updated_at = now()
         WHERE id = $1
           AND claim_token = $2
           AND lease_epoch = $3
           AND state = 'claimed'
           AND cancel_requested_at IS NULL
           AND lease_until > now()
         RETURNING generation, member_revision",
    )
    .bind(claimed.id)
    .bind(claimed.claim_token)
    .bind(claimed.lease_epoch)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(finished)
}

async fn upsert_validation_record(
    tx: &mut Transaction<'_, Postgres>,
    write: &ValidationWrite,
    generation: i64,
    credential_id: i64,
    route_id: i64,
    cache_key: &str,
) -> StoreResult<bool> {
    let unprobed_routes = i32::try_from(write.unprobed_routes).unwrap_or(i32::MAX);
    let inserted = sqlx::query_scalar::<_, i64>(
        "INSERT INTO validationrecord
             (run_id, finding_id, provider, credential_id, route_id, cache_key,
              status, auth_status, capability_status, method, http_status, endpoint,
              latency_ms, quota_limit, quota_used, quota_remaining, quota_status,
              quota_kind, quota_raw, attempts_json, error, checked_at,
              unprobed_routes, applied_generation)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
                 $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24)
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
             unprobed_routes = EXCLUDED.unprobed_routes,
             applied_generation = EXCLUDED.applied_generation
         WHERE validationrecord.applied_generation < EXCLUDED.applied_generation
         RETURNING id",
    )
    .bind(&write.run_id)
    .bind(write.finding_id)
    .bind(&write.provider)
    .bind(credential_id)
    .bind(route_id)
    .bind(cache_key)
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
    .bind(unprobed_routes)
    .bind(generation)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(inserted.is_some())
}

fn evidence_record(write: &ValidationWrite) -> RouteEvidenceRecord {
    let mut route = RouteEvidence::new(&write.provider);
    route.auth_status = write
        .auth_status
        .parse::<AuthStatus>()
        .unwrap_or(AuthStatus::Unchecked);
    route.capability_status = write
        .capability_status
        .parse::<CapabilityStatus>()
        .unwrap_or(CapabilityStatus::Unproven);
    route.quota_status = write
        .quota_status
        .parse::<QuotaStatus>()
        .unwrap_or(QuotaStatus::NotApplicable);
    route.checked = true;
    route.unprobed_routes = usize::try_from(write.unprobed_routes).unwrap_or(usize::MAX);
    route.attempts =
        serde_json::from_value::<Vec<ProbeOutcome>>(write.attempts.clone()).unwrap_or_default();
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
    record
}

struct ProbeData {
    member_revision: i64,
    findings: Vec<FindingRow>,
    representative: FindingRow,
    manual_options: Option<manual::ManualOptions>,
}

impl std::fmt::Debug for ProbeData {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ProbeData")
            .field("member_revision", &self.member_revision)
            .field("findings", &self.findings)
            .field("representative", &self.representative)
            .field("manual", &self.manual_options.is_some())
            .finish()
    }
}

#[derive(Debug)]
enum ProbeDecision {
    Stale,
    Cancelled,
    NoKey,
    Probe(Box<ProbeData>),
}

async fn prepare_group_probe(
    state: &AppState,
    claimed: &ClaimedGroup,
) -> StoreResult<ProbeDecision> {
    let Some(db) = state.db.clone() else {
        return Ok(ProbeDecision::Stale);
    };
    let mut tx = db.pool().begin().await?;
    let group = sqlx::query_as::<_, (i64, i64, Option<DateTime<Utc>>, String, Option<i64>)>(
        "SELECT generation, member_revision, cancel_requested_at, mode, manual_request_id
         FROM validationgroup
         WHERE id = $1
           AND claim_token = $2
           AND lease_epoch = $3
           AND state = 'claimed'
           AND lease_until > now()
         FOR UPDATE",
    )
    .bind(claimed.id)
    .bind(claimed.claim_token)
    .bind(claimed.lease_epoch)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((generation, member_revision, cancel_requested_at, mode, manual_request_id)) = group
    else {
        tx.rollback().await?;
        return Ok(ProbeDecision::Stale);
    };
    let is_manual = mode == "manual" || manual_request_id.is_some();

    let members = load_queued_member_gates(&mut tx, claimed.id).await?;
    let mut cancel_ids = Vec::new();
    let mut live = Vec::new();
    for member in members {
        if cancel_requested_at.is_some()
            || member.member_cancelled
            || member.run_missing
            || member.run_deleted
        {
            cancel_ids.push(member.finding_id);
        } else {
            live.push(member);
        }
    }
    let live_ids: Vec<i64> = live.iter().map(|member| member.finding_id).collect();
    let eligibility = load_persisted_member_eligibility(&mut tx, &live_ids).await?;
    let mut eligible_live = Vec::with_capacity(live.len());
    for member in live {
        let is_eligible = eligibility
            .get(&member.finding_id)
            .is_some_and(MemberEligibilityRow::is_eligible);
        if is_eligible {
            eligible_live.push(member);
        } else {
            cancel_ids.push(member.finding_id);
        }
    }
    let live = eligible_live;
    cancel_members(&mut tx, claimed.id, &cancel_ids).await?;

    if cancel_requested_at.is_some() {
        let cancelled = sqlx::query(
            "UPDATE validationgroup
             SET state = 'cancelled',
                 claim_token = NULL,
                 lease_until = NULL,
                 claimed_by = '',
                 available_at = now(),
                 updated_at = now()
             WHERE id = $1
               AND claim_token = $2
               AND lease_epoch = $3
               AND state = 'claimed'
               AND lease_until > now()",
        )
        .bind(claimed.id)
        .bind(claimed.claim_token)
        .bind(claimed.lease_epoch)
        .execute(&mut *tx)
        .await?;
        if cancelled.rows_affected() != 1 {
            tx.rollback().await?;
            return Ok(ProbeDecision::Stale);
        }
        manual::expire_manual_request_in_tx(&mut tx, claimed.id).await?;
        tx.commit().await?;
        return Ok(ProbeDecision::Cancelled);
    }

    if live.is_empty() {
        if is_manual {
            tx.rollback().await?;
            cancel_claimed_group(db.pool(), claimed).await?;
            return Ok(ProbeDecision::Cancelled);
        }
        if finish_group_in_tx(&mut tx, claimed).await?.is_none() {
            tx.rollback().await?;
            return Ok(ProbeDecision::Stale);
        }
        tx.commit().await?;
        return Ok(ProbeDecision::Cancelled);
    }
    tx.commit().await?;

    if generation != claimed.generation {
        tracing::warn!(
            group_id = claimed.id,
            claimed = claimed.generation,
            stored = generation,
            "validation claim generation differs from stored group generation"
        );
    }
    let manual_options = if is_manual {
        match manual::load_manual_request(db.pool(), &state.sealer, claimed.id).await? {
            Some(request) => Some(request.options),
            None => {
                tracing::info!(
                    group_id = claimed.id,
                    "manual request is missing or expired; cancelling claimed group"
                );
                cancel_claimed_group(db.pool(), claimed).await?;
                return Ok(ProbeDecision::Cancelled);
            }
        }
    } else {
        None
    };
    let ids: Vec<i64> = live.iter().map(|member| member.finding_id).collect();
    let findings = state.panel_store.findings_by_ids(&ids).await?;
    let by_id: HashMap<i64, FindingRow> = findings
        .into_iter()
        .map(|finding| (finding.id, finding))
        .collect();
    let findings: Vec<FindingRow> = live
        .iter()
        .filter_map(|member| by_id.get(&member.finding_id).cloned())
        .collect();
    let representative = if is_manual {
        findings
            .iter()
            .find(|finding| manual_finding_eligible(finding))
            .cloned()
    } else {
        findings
            .iter()
            .find(|finding| !finding.raw_key_encrypted.is_empty() && auto_finding_eligible(finding))
            .cloned()
    };
    let Some(representative) = representative else {
        let has_eligible = findings.iter().any(|finding| {
            if is_manual {
                manual_finding_eligible(finding)
            } else {
                auto_finding_eligible(finding)
            }
        });
        if !has_eligible {
            cancel_claimed_group(db.pool(), claimed).await?;
            return Ok(ProbeDecision::Cancelled);
        }
        return Ok(ProbeDecision::NoKey);
    };

    Ok(ProbeDecision::Probe(Box::new(ProbeData {
        member_revision,
        findings,
        representative,
        manual_options,
    })))
}

async fn cancel_claimed_group(pool: &PgPool, claimed: &ClaimedGroup) -> StoreResult<GroupOutcome> {
    let mut tx = pool.begin().await?;
    let cancelled = sqlx::query(
        "UPDATE validationgroup
         SET state = 'cancelled',
             cancel_requested_at = COALESCE(cancel_requested_at, now()),
             claim_token = NULL,
             lease_until = NULL,
             claimed_by = '',
             available_at = now(),
             updated_at = now()
         WHERE id = $1
           AND claim_token = $2
           AND lease_epoch = $3
           AND state = 'claimed'
           AND lease_until > now()
         RETURNING id",
    )
    .bind(claimed.id)
    .bind(claimed.claim_token)
    .bind(claimed.lease_epoch)
    .fetch_optional(&mut *tx)
    .await?;
    if cancelled.is_none() {
        tx.rollback().await?;
        return Ok(GroupOutcome::Stale);
    }
    sqlx::query(
        "UPDATE validationmember
         SET state = 'cancelled',
             cancel_requested_at = COALESCE(cancel_requested_at, now())
         WHERE group_id = $1
           AND state = 'queued'",
    )
    .bind(claimed.id)
    .execute(&mut *tx)
    .await?;
    manual::expire_manual_request_in_tx(&mut tx, claimed.id).await?;
    tx.commit().await?;
    Ok(GroupOutcome::Cancelled)
}

async fn commit_group_result(
    state: &AppState,
    claimed: &ClaimedGroup,
    probe: &ProbeData,
    report: &ManualReport,
    api_key: &str,
) -> StoreResult<GroupOutcome> {
    let Some(db) = state.db.clone() else {
        return Ok(GroupOutcome::Stale);
    };
    let mut tx = db.pool().begin().await?;
    // Match ingest's total lock order: scanrun(s), finding(s), group, member.
    let queued_members = load_queued_member_runs(&mut tx, claimed.id).await?;
    let mut run_ids: Vec<String> = queued_members
        .iter()
        .map(|(_, run_id)| run_id.clone())
        .collect();
    run_ids.sort();
    run_ids.dedup();
    let live_runs = lock_member_runs(&mut tx, &run_ids).await?;

    let mut finding_ids: Vec<i64> = queued_members
        .iter()
        .map(|(finding_id, _)| *finding_id)
        .collect();
    finding_ids.sort_unstable();
    finding_ids.dedup();
    let eligibility = lock_persisted_member_eligibility(&mut tx, &finding_ids).await?;
    if !eligibility
        .get(&probe.representative.id)
        .is_some_and(MemberEligibilityRow::is_eligible)
    {
        tx.rollback().await?;
        return cancel_claimed_group(db.pool(), claimed).await;
    }
    let Some(finished) = finish_group_in_tx(&mut tx, claimed).await? else {
        tx.rollback().await?;
        return Ok(GroupOutcome::Stale);
    };

    let current_members = load_queued_member_gates(&mut tx, claimed.id).await?;
    if current_members
        .iter()
        .any(|member| !eligibility.contains_key(&member.finding_id))
    {
        tx.rollback().await?;
        return Err(StoreError::Invalid(
            "validation membership changed during commit".to_owned(),
        ));
    }

    let mut cancel_ids = Vec::new();
    let mut live_members = Vec::new();
    for member in current_members {
        let run_live = live_runs.get(&member.run_id).copied().unwrap_or(false);
        let finding_eligible = eligibility
            .get(&member.finding_id)
            .is_some_and(MemberEligibilityRow::is_eligible);
        if member.member_cancelled
            || member.run_missing
            || member.run_deleted
            || !run_live
            || !finding_eligible
        {
            cancel_ids.push(member.finding_id);
        } else {
            live_members.push(member);
        }
    }
    cancel_members(&mut tx, claimed.id, &cancel_ids).await?;
    if live_members.is_empty() {
        if probe.manual_options.is_some() {
            tx.rollback().await?;
            return cancel_claimed_group(db.pool(), claimed).await;
        }
        tx.commit().await?;
        return Ok(GroupOutcome::Cancelled);
    }

    let mut findings: HashMap<i64, FindingRow> = probe
        .findings
        .iter()
        .cloned()
        .map(|finding| (finding.id, finding))
        .collect();
    let missing: Vec<i64> = live_members
        .iter()
        .filter_map(|member| {
            (!findings.contains_key(&member.finding_id)).then_some(member.finding_id)
        })
        .collect();
    if !missing.is_empty() {
        for finding in state.panel_store.findings_by_ids(&missing).await? {
            findings.insert(finding.id, finding);
        }
    }

    let is_manual = probe.manual_options.is_some();
    let mut eligibility_cancelled = Vec::new();
    let mut eligible_members = Vec::new();
    for member in live_members {
        let eligible = findings.get(&member.finding_id).is_some_and(|finding| {
            finding.run_id == member.run_id
                && if is_manual {
                    manual_finding_eligible(finding)
                } else {
                    auto_finding_eligible(finding)
                }
        });
        if eligible {
            eligible_members.push(member);
        } else {
            eligibility_cancelled.push(member.finding_id);
        }
    }
    if !eligibility_cancelled.is_empty() {
        cancel_members(&mut tx, claimed.id, &eligibility_cancelled).await?;
        cancel_ids.extend(eligibility_cancelled);
    }
    let live_members = eligible_members;
    if live_members.is_empty() {
        if is_manual {
            tx.rollback().await?;
            return cancel_claimed_group(db.pool(), claimed).await;
        }
        tx.commit().await?;
        return Ok(GroupOutcome::Cancelled);
    }

    let seed = live_members
        .iter()
        .find_map(|member| findings.get(&member.finding_id))
        .unwrap_or(&probe.representative);
    let seed_write = validation_write(seed, report, api_key);
    let credential = upsert_credential(
        &mut tx,
        &seed_write.family,
        &seed_write.fingerprint,
        &seed_write.provider,
        &seed_write.provider,
        Some(&seed.raw_key_encrypted),
    )
    .await?;
    let evidence = evidence_record(&seed_write);
    let (route_id, cache_key, _) = persist_route_evidence_in_tx(
        &mut tx,
        &credential,
        &seed_write.route,
        &evidence,
        Some(&seed_write.options),
    )
    .await?;

    let mut affected_runs = BTreeSet::new();
    let mut accepted_members = Vec::new();
    let mut cancelled = cancel_ids.len();
    let mut invalid_members = Vec::new();
    let mut generation_rejected = Vec::new();
    let mut published = Vec::new();
    let mut written = 0_usize;
    for member in &live_members {
        let Some(finding) = findings.get(&member.finding_id) else {
            invalid_members.push(member.finding_id);
            continue;
        };
        if finding.run_id != member.run_id {
            invalid_members.push(member.finding_id);
            continue;
        }
        let write = validation_write(finding, report, api_key);
        if upsert_validation_record(
            &mut tx,
            &write,
            finished.generation,
            credential.id,
            route_id,
            &cache_key,
        )
        .await?
        {
            promote_finding(
                &mut tx,
                &write,
                credential.id,
                route_id,
                finished.generation,
            )
            .await?;
            insert_validation_event(&mut tx, &write, finished.generation).await?;
            affected_runs.insert(write.run_id.clone());
            accepted_members.push(finding.id);
            published.push((finding.id, write.clone()));
            written += 1;
        } else {
            generation_rejected.push(finding.id);
        }
    }
    if probe.manual_options.is_some() && written == 0 {
        tx.rollback().await?;
        return cancel_claimed_group(db.pool(), claimed).await;
    }
    cancel_members(&mut tx, claimed.id, &invalid_members).await?;
    cancel_members(&mut tx, claimed.id, &generation_rejected).await?;
    cancelled += invalid_members.len() + generation_rejected.len();

    mark_members_done(&mut tx, claimed.id, &accepted_members, finished.generation).await?;

    for run_id in &affected_runs {
        report::bump_revision(&mut tx, run_id).await?;
    }

    if probe.manual_options.is_some()
        && !manual::consume_manual_request_in_tx(&mut tx, claimed.id).await?
    {
        tx.rollback().await?;
        return cancel_claimed_group(db.pool(), claimed).await;
    }

    if finished.member_revision != probe.member_revision {
        tracing::debug!(
            group_id = claimed.id,
            "validation group gained members while it was probed"
        );
    }

    tx.commit().await?;

    for (finding_id, write) in published {
        state
            .realtime
            .publish("finding.updated", json!({"finding_id": finding_id}));
        state.realtime.publish(
            "validation.updated",
            json!({
                "finding_id": finding_id,
                "run_id": write.run_id,
                "status": write.status,
                "quota_status": write.quota_status,
                "validation_id": serde_json::Value::Null,
            }),
        );
        state.realtime.publish(
            "quota.updated",
            json!({
                "finding_id": finding_id,
                "run_id": write.run_id,
                "quota_status": write.quota_status,
                "quota_remaining": write.quota_remaining,
            }),
        );
    }
    for run_id in affected_runs {
        match refresh_run_progress(db.pool(), &run_id).await {
            Ok(Some(progress)) => {
                state.realtime.publish(
                    "run.progress",
                    json!({"run_id": run_id, "progress": progress}),
                );
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, %run_id, "failed to refresh validation progress");
            }
        }
    }

    Ok(GroupOutcome::Completed { written, cancelled })
}

async fn refresh_run_progress(
    pool: &PgPool,
    run_id: &str,
) -> StoreResult<Option<serde_json::Value>> {
    let mut tx = pool.begin().await?;
    let stored = sqlx::query_scalar::<_, serde_json::Value>(
        "SELECT progress_json FROM scanrun WHERE id = $1 FOR UPDATE",
    )
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(stored) = stored else {
        tx.rollback().await?;
        return Ok(None);
    };
    let mut progress = stored.as_object().cloned().unwrap_or_default();
    let counts = validation_counts_with(&mut *tx, run_id).await?;
    merge_validation_counts(&mut progress, &counts);
    let progress = serde_json::Value::Object(progress);
    sqlx::query("UPDATE scanrun SET progress_json = $2 WHERE id = $1")
        .bind(run_id)
        .bind(&progress)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Some(progress))
}

async fn promote_finding(
    tx: &mut Transaction<'_, Postgres>,
    write: &ValidationWrite,
    credential_id: i64,
    route_id: i64,
    generation: i64,
) -> StoreResult<()> {
    let mut promote = String::from(
        "UPDATE finding SET validation_status = $2, \
         validation_method = $3, quota_status = $4, quota_kind = $5, quota_raw = $6, \
         credential_id = $7, credential_route_id = $8",
    );
    if write.status == "VALID" {
        promote.push_str(", status = CASE WHEN status IN ('");
        promote.push_str(&FAKE_STATUSES.join("', '"));
        promote.push_str("') THEN 'UNVERIFIED' ELSE status END");
    }
    promote.push_str(" WHERE id = $1");
    sqlx::query(&promote)
        .bind(write.finding_id)
        .bind(&write.status)
        .bind(&write.method)
        .bind(&write.quota_status)
        .bind(&write.quota_kind)
        .bind(&write.quota_raw)
        .bind(credential_id)
        .bind(route_id)
        .execute(&mut **tx)
        .await?;
    let discovery_query =
        sqlx::query_scalar::<_, String>("SELECT discovery_query FROM finding WHERE id = $1")
            .bind(write.finding_id)
            .fetch_optional(&mut **tx)
            .await?
            .unwrap_or_default();
    if !discovery_query.trim().is_empty()
        && let Some(bucket) = keyword_validation_bucket(&write.status)
    {
        sqlx::query(
            "INSERT INTO keywordfeedback
                 (event_key, run_id, finding_id, discovery_query, family_key,
                  status, bucket, generation)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8)
             ON CONFLICT (event_key) DO NOTHING",
        )
        .bind(format!(
            "validation:{}:{}:{}",
            write.run_id, write.finding_id, generation
        ))
        .bind(&write.run_id)
        .bind(write.finding_id)
        .bind(&discovery_query)
        .bind(discovery_query.trim().to_lowercase())
        .bind(&write.status)
        .bind(bucket)
        .bind(generation)
        .execute(&mut **tx)
        .await?;
        refresh_keywordstat_validation(tx, &write.run_id, &discovery_query, generation).await?;
    }
    Ok(())
}

async fn refresh_keywordstat_validation(
    tx: &mut Transaction<'_, Postgres>,
    run_id: &str,
    discovery_query: &str,
    generation: i64,
) -> StoreResult<()> {
    sqlx::query(
        "WITH agg AS (
             SELECT
               count(*) FILTER (WHERE upper(trim(validation_status)) IN
                   ('VALID','VALID_ACTIVE','VALID_LIMITED','VALID_NO_QUOTA','VALID_ZERO','QUOTA_EXHAUSTED'))::int
                   AS valid_count,
               count(*) FILTER (WHERE upper(trim(validation_status)) IN
                   ('INVALID','FORBIDDEN'))::int AS invalid_count,
               count(*) FILTER (WHERE upper(trim(validation_status)) IN
                   ('RATE_LIMITED','NO_ENDPOINT','NO_QUOTA_ENDPOINT','NO_SECRET','NO_KEY',
                    'UNSUPPORTED_PROVIDER','UNKNOWN_PROVIDER','UNKNOWN','PENDING',
                    'AUTH_UNKNOWN','CAPABILITY_UNKNOWN','QUOTA_UNKNOWN','CHECKING'))::int
                   AS unverifiable_count
             FROM finding
             WHERE run_id = $1 AND discovery_query = $2
         )
         UPDATE keywordstat AS k
            SET valid = agg.valid_count,
                invalid = agg.invalid_count,
                unverifiable = agg.unverifiable_count,
                validation_done = agg.valid_count + agg.invalid_count + agg.unverifiable_count,
                validated = agg.valid_count + agg.invalid_count + agg.unverifiable_count,
                validation_revision = GREATEST(k.validation_revision, $3),
                legacy_validation = false
           FROM agg
          WHERE k.run_id = $1
            AND k.query = $2
            AND k.validation_revision < $3",
    )
    .bind(run_id)
    .bind(discovery_query)
    .bind(generation)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

fn keyword_validation_bucket(status: &str) -> Option<&'static str> {
    match status.trim().to_ascii_uppercase().as_str() {
        "VALID" | "VALID_ACTIVE" | "VALID_LIMITED" | "VALID_NO_QUOTA" | "VALID_ZERO" => {
            Some("valid")
        }
        "QUOTA_EXHAUSTED" => Some("valid"),
        "INVALID" | "FORBIDDEN" => Some("invalid"),
        "RATE_LIMITED"
        | "NO_ENDPOINT"
        | "NO_QUOTA_ENDPOINT"
        | "NO_SECRET"
        | "NO_KEY"
        | "UNSUPPORTED_PROVIDER"
        | "UNKNOWN_PROVIDER"
        | "UNKNOWN"
        | "PENDING"
        | "AUTH_UNKNOWN"
        | "CAPABILITY_UNKNOWN"
        | "QUOTA_UNKNOWN"
        | "CHECKING"
        | "" => Some("unverifiable"),
        _ => Some("unverifiable"),
    }
}

async fn insert_validation_event(
    tx: &mut Transaction<'_, Postgres>,
    write: &ValidationWrite,
    generation: i64,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO eventoutbox (run_id, event, payload)
         VALUES ($1, 'validation.updated', $2)",
    )
    .bind(&write.run_id)
    .bind(json!({
        "finding_id": write.finding_id,
        "generation": generation,
        "status": write.status,
    }))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn mark_members_done(
    tx: &mut Transaction<'_, Postgres>,
    group_id: i64,
    finding_ids: &[i64],
    generation: i64,
) -> StoreResult<()> {
    if finding_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE validationmember
         SET state = 'done',
             applied_generation = GREATEST(applied_generation, $3)
         WHERE group_id = $1
           AND finding_id = ANY($2)
           AND state = 'queued'",
    )
    .bind(group_id)
    .bind(finding_ids)
    .bind(generation)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn cancel_members(
    tx: &mut Transaction<'_, Postgres>,
    group_id: i64,
    finding_ids: &[i64],
) -> StoreResult<()> {
    if finding_ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "UPDATE validationmember
         SET state = 'cancelled',
             cancel_requested_at = COALESCE(cancel_requested_at, now())
         WHERE group_id = $1
           AND finding_id = ANY($2)
           AND state = 'queued'",
    )
    .bind(group_id)
    .bind(finding_ids)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[derive(Debug, sqlx::FromRow)]
struct MemberEligibilityRow {
    finding_id: i64,
    status: String,
    candidate_class: String,
    key_verdict: String,
    confidence: f64,
    is_canary: bool,
    reasons: Json<Vec<String>>,
}

impl MemberEligibilityRow {
    fn is_eligible(&self) -> bool {
        validation_eligible(
            &self.status,
            &self.candidate_class,
            &self.key_verdict,
            self.confidence,
            0.0,
            self.is_canary,
            &self.reasons.0,
        )
    }
}

async fn load_persisted_member_eligibility(
    tx: &mut Transaction<'_, Postgres>,
    finding_ids: &[i64],
) -> StoreResult<HashMap<i64, MemberEligibilityRow>> {
    // prepare_group_probe already holds group/member locks; do not add a
    // finding lock in that opposite order.
    if finding_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, MemberEligibilityRow>(
        "SELECT id AS finding_id, status, candidate_class, key_verdict,
                confidence, is_canary, reasons_json AS reasons
         FROM finding
         WHERE id = ANY($1)",
    )
    .bind(finding_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|finding| (finding.finding_id, finding))
        .collect())
}

async fn lock_persisted_member_eligibility(
    tx: &mut Transaction<'_, Postgres>,
    finding_ids: &[i64],
) -> StoreResult<HashMap<i64, MemberEligibilityRow>> {
    if finding_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, MemberEligibilityRow>(
        "SELECT id AS finding_id, status, candidate_class, key_verdict,
                confidence, is_canary, reasons_json AS reasons
         FROM finding
         WHERE id = ANY($1)
         ORDER BY id
         FOR UPDATE",
    )
    .bind(finding_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|finding| (finding.finding_id, finding))
        .collect())
}

async fn load_queued_member_runs(
    tx: &mut Transaction<'_, Postgres>,
    group_id: i64,
) -> StoreResult<Vec<(i64, String)>> {
    Ok(sqlx::query_as(
        "SELECT finding_id, run_id
         FROM validationmember
         WHERE group_id = $1
           AND state = 'queued'
         ORDER BY finding_id",
    )
    .bind(group_id)
    .fetch_all(&mut **tx)
    .await?)
}

async fn lock_member_runs(
    tx: &mut Transaction<'_, Postgres>,
    run_ids: &[String],
) -> StoreResult<HashMap<String, bool>> {
    if run_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query_as::<_, (String, String, Option<DateTime<Utc>>, Option<DateTime<Utc>>)>(
        "SELECT id, status, deleted_at, stop_requested_at
         FROM scanrun
         WHERE id = ANY($1)
         ORDER BY id
         FOR UPDATE",
    )
    .bind(run_ids)
    .fetch_all(&mut **tx)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(run_id, status, deleted_at, stop_requested_at)| {
            let live = deleted_at.is_none()
                && stop_requested_at.is_none()
                && !matches!(status.as_str(), "deleted" | "stopping" | "stopped");
            (run_id, live)
        })
        .collect())
}

async fn confirm_representative_eligible(
    state: &AppState,
    claimed: &ClaimedGroup,
    finding_id: i64,
) -> StoreResult<bool> {
    let Some(db) = state.db.clone() else {
        return Ok(false);
    };
    let finding = sqlx::query_as::<_, MemberEligibilityRow>(
        "SELECT id AS finding_id, status, candidate_class, key_verdict,
                confidence, is_canary, reasons_json AS reasons
         FROM finding
         WHERE id = $1",
    )
    .bind(finding_id)
    .fetch_optional(db.pool())
    .await?;
    if finding.is_some_and(|finding| finding.is_eligible()) {
        return Ok(true);
    }
    cancel_claimed_group(db.pool(), claimed).await?;
    Ok(false)
}

#[derive(Debug, sqlx::FromRow)]
struct MemberGateRow {
    finding_id: i64,
    run_id: String,
    member_cancelled: bool,
    run_missing: bool,
    run_deleted: bool,
}

async fn load_queued_member_gates(
    tx: &mut Transaction<'_, Postgres>,
    group_id: i64,
) -> StoreResult<Vec<MemberGateRow>> {
    Ok(sqlx::query_as::<_, MemberGateRow>(
        "SELECT m.finding_id,
                m.run_id,
                (m.cancel_requested_at IS NOT NULL) AS member_cancelled,
                (r.id IS NULL) AS run_missing,
                COALESCE(r.deleted_at IS NOT NULL OR r.status = 'deleted', false)
                    AS run_deleted
         FROM validationmember m
         LEFT JOIN scanrun r ON r.id = m.run_id
         WHERE m.group_id = $1
           AND m.state = 'queued'
         ORDER BY m.finding_id
         FOR UPDATE OF m",
    )
    .bind(group_id)
    .fetch_all(&mut **tx)
    .await?)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use akc_verify::probes::{Headers, HttpRequest, HttpResponse, Transport, TransportError};
    use chrono::Utc;
    use serde_json::json;
    use sqlx::Row;
    use sqlx::postgres::PgPool;
    use uuid::Uuid;

    use super::{
        ClaimedGroup, GroupOutcome, ProbeDecision, ProbeDisposition, claim_groups,
        classify_probe_status, commit_group_result, finish_group_in_tx, prepare_group_probe,
        process_claimed_group, upsert_validation_record,
    };
    use crate::app::{AppState, PanelConfig};
    use crate::db::Db;
    use crate::pipeline::manual::{self, ManualOptions};
    use crate::store::{
        AuditFilter, AuditPage, DashboardSummary, FindingFilter, FindingPage, FindingRow,
        KeywordFilter, KeywordPage, LatestRun, NameCount, PanelStore, RepositoryFilter,
        RepositoryPage, RunRecord, SettingRow, StoreResult, ValidationFilter, ValidationPage,
        ValidationRow, ValidationWrite,
    };
    use crate::validations::{ManualMode, ManualRequest, manual_route, manual_validate};

    const LEASE: Duration = Duration::from_secs(60);
    static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn probe_status_classification_is_stable() {
        for status in [
            "VALID",
            "VALID_LIMITED",
            "VALID_NO_QUOTA",
            "INVALID",
            "FORBIDDEN",
        ] {
            assert_eq!(
                classify_probe_status(status, ""),
                ProbeDisposition::Commit,
                "{status}"
            );
        }
        assert!(matches!(
            classify_probe_status("RATE_LIMITED", ""),
            ProbeDisposition::Retry {
                error_class: "rate_limited",
                ..
            }
        ));
        assert!(matches!(
            classify_probe_status("UNKNOWN", "no HTTP response"),
            ProbeDisposition::Retry {
                error_class: "probe_unknown",
                ..
            }
        ));
        assert!(matches!(
            classify_probe_status("UNKNOWN", ""),
            ProbeDisposition::Dead {
                error_class: "unknown_status",
                ..
            }
        ));
        for (status, error_class) in [
            ("NO_ENDPOINT", "no_endpoint"),
            ("NO_SECRET", "no_secret"),
            ("NO_KEY", "no_key"),
            ("UNKNOWN_PROVIDER", "unknown_provider"),
        ] {
            assert!(
                matches!(
                    classify_probe_status(status, ""),
                    ProbeDisposition::Dead { error_class: actual, .. } if actual == error_class
                ),
                "{status}"
            );
        }
    }

    #[test]
    fn group_commit_does_not_reapply_validation_after_commit() {
        let production = include_str!("validation_worker.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production worker source");
        assert!(
            !production.contains(".apply_validation("),
            "post-commit apply_validation rewrites finding/record outside the group transaction"
        );
        assert!(
            production.contains("persist_route_evidence_in_tx"),
            "group evidence must be written inside the same transaction"
        );
    }

    #[derive(Debug, Clone, Copy)]
    enum FakeReply {
        ModelsOk,
        ModelsAndQuotaOk,
        RateLimited,
        TransportFailure,
    }

    struct FakeTransport {
        calls: AtomicUsize,
        requests: Mutex<Vec<HttpRequest>>,
        reply: FakeReply,
    }

    impl FakeTransport {
        fn new(reply: FakeReply) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                requests: Mutex::new(Vec::new()),
                reply,
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .expect("capture validation requests")
                .clone()
        }
    }

    impl Transport for FakeTransport {
        fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.requests
                .lock()
                .expect("capture validation request")
                .push(request.clone());
            match self.reply {
                FakeReply::ModelsOk => Ok(HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: br#"{"data":[{"id":"gpt-4o-mini"}]}"#.to_vec(),
                }),
                FakeReply::ModelsAndQuotaOk => Ok(HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: br#"{"data":[{"id":"gpt-4o-mini"}],"totalBalance":100}"#.to_vec(),
                }),
                FakeReply::RateLimited => Ok(HttpResponse {
                    status: 429,
                    headers: Headers::new(),
                    body: Vec::new(),
                }),
                FakeReply::TransportFailure => Err(TransportError::Other(
                    "task4 synthetic transport failure".to_owned(),
                )),
            }
        }
    }

    struct TestContext {
        state: AppState,
        pool: PgPool,
        transport: Arc<FakeTransport>,
    }

    struct MutatingPanelStore {
        inner: Arc<dyn PanelStore>,
        pool: PgPool,
        finding_id: i64,
    }

    #[async_trait::async_trait]
    impl PanelStore for MutatingPanelStore {
        async fn load_settings(&self) -> StoreResult<Vec<SettingRow>> {
            self.inner.load_settings().await
        }

        async fn save_setting(&self, setting: &SettingRow) -> StoreResult<()> {
            self.inner.save_setting(setting).await
        }

        async fn list_findings(&self, filter: &FindingFilter) -> StoreResult<FindingPage> {
            self.inner.list_findings(filter).await
        }

        async fn find_finding(&self, id: i64) -> StoreResult<Option<FindingRow>> {
            self.inner.find_finding(id).await
        }

        async fn findings_by_ids(&self, ids: &[i64]) -> StoreResult<Vec<FindingRow>> {
            let rows = self.inner.findings_by_ids(ids).await?;
            sqlx::query("UPDATE finding SET is_canary = true WHERE id = $1")
                .bind(self.finding_id)
                .execute(&self.pool)
                .await?;
            Ok(rows)
        }

        async fn credential_key_ciphertext(
            &self,
            credential_id: i64,
        ) -> StoreResult<Option<String>> {
            self.inner.credential_key_ciphertext(credential_id).await
        }

        async fn update_finding_states(&self, ids: &[i64], state: &str) -> StoreResult<i64> {
            self.inner.update_finding_states(ids, state).await
        }

        async fn export_findings(&self, filter: &FindingFilter) -> StoreResult<Vec<FindingRow>> {
            self.inner.export_findings(filter).await
        }

        async fn apply_validation(&self, write: &ValidationWrite) -> StoreResult<ValidationRow> {
            self.inner.apply_validation(write).await
        }

        async fn list_repositories(
            &self,
            filter: &RepositoryFilter,
        ) -> StoreResult<RepositoryPage> {
            self.inner.list_repositories(filter).await
        }

        async fn repository_source_counts(&self) -> StoreResult<Vec<NameCount>> {
            self.inner.repository_source_counts().await
        }

        async fn repository_total(&self) -> StoreResult<i64> {
            self.inner.repository_total().await
        }

        async fn list_keywords(&self, filter: &KeywordFilter) -> StoreResult<KeywordPage> {
            self.inner.list_keywords(filter).await
        }

        async fn list_validations(&self, filter: &ValidationFilter) -> StoreResult<ValidationPage> {
            self.inner.list_validations(filter).await
        }

        async fn list_audits(&self, filter: &AuditFilter) -> StoreResult<AuditPage> {
            self.inner.list_audits(filter).await
        }

        async fn dashboard_summary(&self) -> StoreResult<DashboardSummary> {
            self.inner.dashboard_summary().await
        }

        async fn finding_timeseries(
            &self,
            start: chrono::DateTime<Utc>,
        ) -> StoreResult<Vec<NameCount>> {
            self.inner.finding_timeseries(start).await
        }

        async fn latest_run(&self, kind: LatestRun) -> StoreResult<Option<RunRecord>> {
            self.inner.latest_run(kind).await
        }

        async fn run_events(&self, run_id: &str) -> StoreResult<Vec<(String, serde_json::Value)>> {
            self.inner.run_events(run_id).await
        }
    }

    async fn test_context() -> Option<TestContext> {
        test_context_with_reply(FakeReply::ModelsOk).await
    }

    async fn test_context_with_reply(reply: FakeReply) -> Option<TestContext> {
        let url = std::env::var("AKC_TEST_DATABASE_URL").ok()?;
        if url.trim().is_empty() {
            eprintln!("SKIP: AKC_TEST_DATABASE_URL is empty");
            return None;
        }
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        let pool = db.pool().clone();
        reset_task4_rows(&pool).await;
        let config = PanelConfig::new(
            std::env::temp_dir().join("akc-task4-runs"),
            std::env::temp_dir().join("akc-task4-state"),
            "task4-test-panel-secret-phrase-not-deployment",
        );
        let transport = Arc::new(FakeTransport::new(reply));
        let state = AppState::postgres(config, db).with_transport(transport.clone());
        Some(TestContext {
            state,
            pool,
            transport,
        })
    }

    fn unique(label: &str) -> String {
        format!("task4-{label}-{}", Uuid::new_v4())
    }

    async fn insert_run(pool: &PgPool, run_id: &str, status: &str, deleted: bool) {
        sqlx::query(
            "INSERT INTO scanrun (id, status, pipeline_mode, deleted_at)
             VALUES ($1, $2, 'queue', CASE WHEN $3 THEN now() ELSE NULL END)",
        )
        .bind(run_id)
        .bind(status)
        .bind(deleted)
        .execute(pool)
        .await
        .expect("insert task4 run");
    }

    async fn insert_finding(
        state: &AppState,
        pool: &PgPool,
        run_id: &str,
        fingerprint: &str,
        raw_key: &str,
        ordinal: i32,
    ) -> i64 {
        let encrypted_key = state.sealer.seal(raw_key);
        let encrypted_context = state.sealer.seal("task4 test context");
        sqlx::query_scalar(
            "INSERT INTO finding
                 (run_id, repo, path, line, scope, fingerprint, provider, status,
                  candidate_class, key_verdict, confidence, raw_key_encrypted,
                  line_text_encrypted, reasons_json, is_canary)
             VALUES ($1, 'task4/repo', $2, $3, 'head', $4, 'openai', 'UNVERIFIED',
                     'CANDIDATE', 'FORMAT_VALID', 0.9, $5, $6, '[]'::jsonb, false)
             RETURNING id",
        )
        .bind(run_id)
        .bind(format!("src/file-{ordinal}.rs"))
        .bind(ordinal)
        .bind(fingerprint)
        .bind(encrypted_key)
        .bind(encrypted_context)
        .fetch_one(pool)
        .await
        .expect("insert task4 finding")
    }

    async fn insert_group(pool: &PgPool, fingerprint: &str, generation: i64) -> i64 {
        let base_key = format!("task4-base-{fingerprint}");
        sqlx::query_scalar(
            "INSERT INTO validationgroup
                 (base_key, generation, probe_group, pipeline_mode, provider,
                  fingerprint, route_options_hash, route_context_hash, mode, priority)
             VALUES ($1, $2, $3, 'queue', 'openai', $4, 'options', 'context', 'auto', -1000)
             RETURNING id",
        )
        .bind(&base_key)
        .bind(generation)
        .bind(format!("{base_key}:{generation}"))
        .bind(fingerprint)
        .fetch_one(pool)
        .await
        .expect("insert task4 validation group")
    }

    async fn insert_member(pool: &PgPool, group_id: i64, finding_id: i64, run_id: &str) {
        sqlx::query(
            "INSERT INTO validationmember (group_id, finding_id, run_id)
             VALUES ($1, $2, $3)",
        )
        .bind(group_id)
        .bind(finding_id)
        .bind(run_id)
        .execute(pool)
        .await
        .expect("insert task4 validation member");
    }

    async fn cleanup(pool: &PgPool, runs: &[String], fingerprint: &str) {
        sqlx::query("DELETE FROM eventoutbox WHERE run_id = ANY($1)")
            .bind(runs)
            .execute(pool)
            .await
            .expect("delete task4 outbox rows");
        sqlx::query("DELETE FROM pipelinejob WHERE run_id = ANY($1)")
            .bind(runs)
            .execute(pool)
            .await
            .expect("delete task4 pipeline jobs");
        sqlx::query("DELETE FROM validationrecord WHERE run_id = ANY($1)")
            .bind(runs)
            .execute(pool)
            .await
            .expect("delete task4 validation records");
        sqlx::query(
            "DELETE FROM verificationevidence
             WHERE credential_id IN (SELECT id FROM credential WHERE fingerprint = $1)",
        )
        .bind(fingerprint)
        .execute(pool)
        .await
        .expect("delete task4 verification evidence");
        sqlx::query(
            "DELETE FROM credentialroute
             WHERE credential_id IN (SELECT id FROM credential WHERE fingerprint = $1)",
        )
        .bind(fingerprint)
        .execute(pool)
        .await
        .expect("delete task4 credential routes");
        sqlx::query("DELETE FROM credential WHERE fingerprint = $1")
            .bind(fingerprint)
            .execute(pool)
            .await
            .expect("delete task4 credentials");
        sqlx::query("DELETE FROM validationgroup WHERE fingerprint = $1")
            .bind(fingerprint)
            .execute(pool)
            .await
            .expect("delete task4 validation groups");
        sqlx::query("DELETE FROM finding WHERE run_id = ANY($1)")
            .bind(runs)
            .execute(pool)
            .await
            .expect("delete task4 findings");
        sqlx::query("DELETE FROM scanrun WHERE id = ANY($1)")
            .bind(runs)
            .execute(pool)
            .await
            .expect("delete task4 runs");
    }

    async fn reset_task4_rows(pool: &PgPool) {
        sqlx::query("DELETE FROM eventoutbox WHERE run_id LIKE 'task4-%'")
            .execute(pool)
            .await
            .expect("reset task4 outbox rows");
        sqlx::query("DELETE FROM pipelinejob WHERE run_id LIKE 'task4-%'")
            .execute(pool)
            .await
            .expect("reset task4 pipeline jobs");
        sqlx::query("DELETE FROM validationrecord WHERE run_id LIKE 'task4-%'")
            .execute(pool)
            .await
            .expect("reset task4 validation records");
        sqlx::query(
            "DELETE FROM validationgroup
             WHERE base_key LIKE 'task4-base-%' OR fingerprint LIKE 'task4-%'",
        )
        .execute(pool)
        .await
        .expect("reset task4 validation groups");
        sqlx::query("DELETE FROM finding WHERE run_id LIKE 'task4-%'")
            .execute(pool)
            .await
            .expect("reset task4 findings");
        sqlx::query("DELETE FROM scanrun WHERE id LIKE 'task4-%'")
            .execute(pool)
            .await
            .expect("reset task4 runs");
        sqlx::query("DELETE FROM worker_heartbeat WHERE worker_id LIKE 'task4-%'")
            .execute(pool)
            .await
            .expect("reset task4 heartbeats");
    }

    async fn claim_one(pool: &PgPool, worker: &str, lease: Duration) -> ClaimedGroup {
        let mut groups = claim_groups(pool, worker, 1, lease)
            .await
            .expect("claim task4 group");
        assert_eq!(groups.len(), 1, "expected exactly one ready group");
        groups.pop().expect("claimed group")
    }

    fn manual_options(api_key: &str, endpoint: &str) -> ManualOptions {
        let mut headers = BTreeMap::new();
        headers.insert("X-Manual-Header".to_owned(), "persisted".to_owned());
        ManualOptions {
            mode: "quota".to_owned(),
            endpoint: endpoint.to_owned(),
            headers,
            routes: Vec::new(),
            api_key: api_key.to_owned(),
        }
    }

    async fn enqueue_manual_group(
        ctx: &TestContext,
        run_id: &str,
        fingerprint: &str,
        stored_key: &str,
        options: &ManualOptions,
    ) -> (i64, i64) {
        insert_run(&ctx.pool, run_id, "running", false).await;
        let finding_id =
            insert_finding(&ctx.state, &ctx.pool, run_id, fingerprint, stored_key, 1).await;
        let group_id = manual::enqueue(
            &ctx.pool,
            &ctx.state.sealer,
            finding_id,
            options,
            0.0,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue manual request")
        .expect("eligible manual request");
        (group_id, finding_id)
    }

    async fn assert_manual_group_cancelled(
        ctx: &TestContext,
        group_id: i64,
        finding_id: i64,
        run_id: &str,
        expected_probe_calls: usize,
    ) {
        assert_eq!(
            ctx.transport.calls.load(Ordering::SeqCst),
            expected_probe_calls,
            "manual cancellation must preserve the expected probe boundary"
        );
        let group: (String, Option<Uuid>, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
            "SELECT state, claim_token, cancel_requested_at
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read cancelled manual group");
        assert_eq!(group.0, "cancelled");
        assert!(group.1.is_none());
        assert!(group.2.is_some());

        let member: String = sqlx::query_scalar(
            "SELECT state FROM validationmember
             WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read cancelled manual member");
        assert_eq!(member, "cancelled");

        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count cancelled manual records");
        assert_eq!(records, 0);

        let report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read cancelled manual report state");
        assert_eq!(report, (0, false));
    }

    async fn assert_manual_request_expired(ctx: &TestContext, group_id: i64) {
        let request =
            sqlx::query("SELECT state, options_encrypted FROM manualrequest WHERE group_id = $1")
                .bind(group_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read terminal manual request");
        assert_eq!(request.get::<String, _>("state"), "expired");
        assert_eq!(request.get::<String, _>("options_encrypted"), "");
    }

    fn fixture_write(run_id: &str, finding_id: i64) -> ValidationWrite {
        ValidationWrite {
            run_id: run_id.to_owned(),
            finding_id,
            provider: "openai".to_owned(),
            family: "openai".to_owned(),
            fingerprint: "task4-fingerprint".to_owned(),
            status: "VALID".to_owned(),
            method: "manual_models".to_owned(),
            http_status: 200,
            endpoint: "https://api.openai.com/v1/models".to_owned(),
            latency_ms: 1,
            quota_limit: String::new(),
            quota_used: String::new(),
            quota_remaining: String::new(),
            quota_kind: String::new(),
            quota_status: String::new(),
            quota_raw: String::new(),
            error: String::new(),
            attempts: json!([]),
            checked_at: Utc::now(),
            auth_status: "AUTH_VALID".to_owned(),
            capability_status: "CAPABILITY_OK".to_owned(),
            unprobed_routes: 0,
            route: manual_route("openai", ""),
            options: json!({}),
        }
    }

    async fn assert_retryable_probe_failure(
        ctx: TestContext,
        label: &str,
        expected_error_class: &str,
    ) {
        let run_id = unique(&format!("{label}-run"));
        let fingerprint = unique(&format!("{label}-fingerprint"));
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 20).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-retryable-probe",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-retryable", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process retryable probe failure");
        assert_eq!(outcome, GroupOutcome::Retryable);
        assert!(ctx.transport.calls.load(Ordering::SeqCst) >= 1);

        let group: (String, i32, String) = sqlx::query_as(
            "SELECT state, failure_attempts, error_class
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read retryable group state");
        assert_eq!(group.0, "queued");
        assert_eq!(group.1, 1);
        assert_eq!(group.2, expected_error_class);

        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count retryable records");
        let done: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'done'",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("count retryable done members");
        let report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read retryable report state");
        assert_eq!(records, 0);
        assert_eq!(done, 0);
        assert_eq!(report, (0, false));

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn manual_group_uses_persisted_options_and_consumes_request_atomically() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-options-run");
        let fingerprint = unique("manual-options-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        let stored_key = "sk-task4-stored-key-must-not-be-used";
        let manual_key = "sk-task4-persisted-manual-options-key";
        let endpoint = "https://manual.example.test/v1/relay";
        let options = manual_options(manual_key, endpoint);
        let (group_id, finding_id) =
            enqueue_manual_group(&ctx, &run_id, &fingerprint, stored_key, &options).await;

        let before: (String, String) = sqlx::query_as(
            "SELECT state, options_encrypted FROM manualrequest WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read pending manual request");
        assert_eq!(before.0, "pending");
        assert!(!before.1.is_empty());
        assert_ne!(before.1, manual_key);

        let claimed = claim_one(&ctx.pool, "task4-worker-manual-options", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process manual-options group");
        assert_eq!(
            outcome,
            GroupOutcome::Completed {
                written: 1,
                cancelled: 0
            }
        );

        let captured = ctx.transport.requests();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].url, endpoint);
        assert_eq!(
            captured[0].headers.get("Authorization").map(String::as_str),
            Some("Bearer sk-task4-persisted-manual-options-key")
        );
        assert_eq!(
            captured[0]
                .headers
                .get("X-Manual-Header")
                .map(String::as_str),
            Some("persisted")
        );

        let request: (String, String, Option<chrono::DateTime<Utc>>) = sqlx::query_as(
            "SELECT state, options_encrypted, consumed_at
             FROM manualrequest WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read consumed manual request");
        assert_eq!(request.0, "done");
        assert_eq!(request.1, "");
        assert!(request.2.is_some());

        let record: (String, String) =
            sqlx::query_as("SELECT method, endpoint FROM validationrecord WHERE finding_id = $1")
                .bind(finding_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read manual-options validation record");
        assert_eq!(record.0, "manual_quota");
        assert_eq!(record.1, endpoint);

        let credential_ciphertext: String =
            sqlx::query_scalar("SELECT raw_key_encrypted FROM credential WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&ctx.pool)
                .await
                .expect("read credential at-rest key");
        assert!(!credential_ciphertext.is_empty());
        assert_ne!(credential_ciphertext, stored_key);
        assert_ne!(credential_ciphertext, manual_key);

        let member: String = sqlx::query_scalar(
            "SELECT state FROM validationmember
             WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read manual-options member");
        assert_eq!(member, "done");

        let group: String = sqlx::query_scalar("SELECT state FROM validationgroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&ctx.pool)
            .await
            .expect("read manual-options group");
        assert_eq!(group, "done");
        let report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read manual-options report state");
        assert_eq!(report, (1, true));

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn manual_group_reprobes_a_terminal_finding() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-terminal-run");
        let fingerprint = unique("manual-terminal-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-terminal-stored-key",
            1,
        )
        .await;
        sqlx::query(
            "UPDATE finding
             SET status = 'VALID', validation_status = 'VALID'
             WHERE id = $1",
        )
        .bind(finding_id)
        .execute(&ctx.pool)
        .await
        .expect("mark terminal finding");

        let mut options = manual_options("sk-task4-terminal-manual-key", "");
        options.mode = "all".to_owned();
        let group_id = manual::enqueue(
            &ctx.pool,
            &ctx.state.sealer,
            finding_id,
            &options,
            0.0,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue terminal finding")
        .expect("manual terminal revalidation is eligible");
        let claimed = claim_one(&ctx.pool, "task4-worker-manual-terminal", LEASE).await;
        assert_eq!(claimed.id, group_id);
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process terminal manual revalidation");
        assert_eq!(
            outcome,
            GroupOutcome::Completed {
                written: 1,
                cancelled: 0
            }
        );
        let status: String =
            sqlx::query_scalar("SELECT status FROM validationrecord WHERE finding_id = $1")
                .bind(finding_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read terminal manual record");
        assert_eq!(status, "VALID");

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn older_manual_generation_does_not_consume_request_or_mark_member_done() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-generation-run");
        let fingerprint = unique("manual-generation-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-manual-generation-stored-key",
            1,
        )
        .await;
        let older_options = manual_options(
            "sk-task4-manual-generation-older-key",
            "https://manual.example.test/v1/older",
        );
        let older_group = manual::enqueue(
            &ctx.pool,
            &ctx.state.sealer,
            finding_id,
            &older_options,
            0.0,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue older manual request")
        .expect("eligible older manual request");
        let newer_options = manual_options(
            "sk-task4-manual-generation-newer-key",
            "https://manual.example.test/v1/newer",
        );
        let newer_group = manual::enqueue(
            &ctx.pool,
            &ctx.state.sealer,
            finding_id,
            &newer_options,
            0.0,
            Duration::from_secs(60),
        )
        .await
        .expect("enqueue newer manual request")
        .expect("eligible newer manual request");
        let older_generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(older_group)
                .fetch_one(&ctx.pool)
                .await
                .expect("read older manual generation");
        let newer_generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(newer_group)
                .fetch_one(&ctx.pool)
                .await
                .expect("read newer manual generation");
        assert!(older_generation < newer_generation);
        let older_before: (String, String) = sqlx::query_as(
            "SELECT state, options_encrypted FROM manualrequest WHERE group_id = $1",
        )
        .bind(older_group)
        .fetch_one(&ctx.pool)
        .await
        .expect("read pending older manual request");
        assert_eq!(older_before.0, "pending");
        assert!(!older_before.1.is_empty());

        sqlx::query("UPDATE validationgroup SET priority = -10 WHERE id = $1")
            .bind(newer_group)
            .execute(&ctx.pool)
            .await
            .expect("prioritize newer manual group");
        let newer_claim = claim_one(&ctx.pool, "task4-worker-manual-generation-newer", LEASE).await;
        assert_eq!(newer_claim.id, newer_group);
        let newer_outcome = process_claimed_group(&ctx.state, newer_claim)
            .await
            .expect("process newer manual generation");
        assert_eq!(
            newer_outcome,
            GroupOutcome::Completed {
                written: 1,
                cancelled: 0
            }
        );
        let newer_request: (String, String) = sqlx::query_as(
            "SELECT state, options_encrypted FROM manualrequest WHERE group_id = $1",
        )
        .bind(newer_group)
        .fetch_one(&ctx.pool)
        .await
        .expect("read consumed newer manual request");
        assert_eq!(newer_request, ("done".to_owned(), String::new()));

        let older_claim = claim_one(&ctx.pool, "task4-worker-manual-generation-older", LEASE).await;
        assert_eq!(older_claim.id, older_group);
        let older_outcome = process_claimed_group(&ctx.state, older_claim)
            .await
            .expect("process older manual generation");
        assert_eq!(older_outcome, GroupOutcome::Cancelled);

        let older_group_row: (String, Option<Uuid>, Option<chrono::DateTime<Utc>>) =
            sqlx::query_as(
                "SELECT state, claim_token, cancel_requested_at
             FROM validationgroup WHERE id = $1",
            )
            .bind(older_group)
            .fetch_one(&ctx.pool)
            .await
            .expect("read cancelled older manual group");
        assert_eq!(older_group_row.0, "cancelled");
        assert!(older_group_row.1.is_none());
        assert!(older_group_row.2.is_some());
        let older_member: String = sqlx::query_scalar(
            "SELECT state FROM validationmember
             WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(older_group)
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read older manual member");
        assert_eq!(older_member, "cancelled");
        assert_manual_request_expired(&ctx, older_group).await;

        let record: (i64, String) = sqlx::query_as(
            "SELECT applied_generation, endpoint
             FROM validationrecord WHERE finding_id = $1",
        )
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read newer validation record");
        assert_eq!(record.0, newer_generation);
        assert_eq!(record.1, "https://manual.example.test/v1/newer");
        let report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read manual generation report");
        assert_eq!(report, (1, true));

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn invalid_manual_options_cancel_and_erase_request() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-invalid-options-run");
        let fingerprint = unique("manual-invalid-options-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        let mut options = manual_options(
            "sk-task4-invalid-manual-options-key",
            "https://manual.example.test/v1/invalid",
        );
        options.mode = "invalid".to_owned();
        let (group_id, finding_id) = enqueue_manual_group(
            &ctx,
            &run_id,
            &fingerprint,
            "sk-task4-invalid-options-stored-key",
            &options,
        )
        .await;

        let claimed = claim_one(&ctx.pool, "task4-worker-manual-invalid-options", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process invalid manual options");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        assert_manual_group_cancelled(&ctx, group_id, finding_id, &run_id, 0).await;
        assert_manual_request_expired(&ctx, group_id).await;

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn terminal_manual_probe_is_persisted_and_consumes_request() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-dead-probe-run");
        let fingerprint = unique("manual-dead-probe-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        let options = manual_options("sk-task4-dead-probe-manual-key", "");
        let (group_id, finding_id) = enqueue_manual_group(
            &ctx,
            &run_id,
            &fingerprint,
            "sk-task4-dead-probe-stored-key",
            &options,
        )
        .await;
        sqlx::query("UPDATE finding SET provider = 'task4-unknown-provider' WHERE id = $1")
            .bind(finding_id)
            .execute(&ctx.pool)
            .await
            .expect("make manual finding provider unknown");

        let claimed = claim_one(&ctx.pool, "task4-worker-manual-dead-probe", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process dead manual probe");
        assert_eq!(
            outcome,
            GroupOutcome::Completed {
                written: 1,
                cancelled: 0
            }
        );
        let group: String = sqlx::query_scalar("SELECT state FROM validationgroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&ctx.pool)
            .await
            .expect("read dead manual group");
        assert_eq!(group, "done");
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 0);
        let record: (String, String) =
            sqlx::query_as("SELECT status, error FROM validationrecord WHERE finding_id = $1")
                .bind(finding_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read terminal manual record");
        assert_eq!(record.0, "UNKNOWN_PROVIDER");
        assert!(record.1.contains("unknown provider"));
        let request: (String, String) = sqlx::query_as(
            "SELECT state, options_encrypted FROM manualrequest WHERE group_id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read consumed manual request");
        assert_eq!(request.0, "done");
        assert!(request.1.is_empty());

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn missing_manual_request_cancels_group_and_member_without_probe() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-missing-run");
        let fingerprint = unique("manual-missing-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        let options = manual_options(
            "sk-task4-missing-manual-key",
            "https://manual.example.test/v1/missing",
        );
        let (group_id, finding_id) = enqueue_manual_group(
            &ctx,
            &run_id,
            &fingerprint,
            "sk-task4-missing-stored-key",
            &options,
        )
        .await;
        sqlx::query("DELETE FROM manualrequest WHERE group_id = $1")
            .bind(group_id)
            .execute(&ctx.pool)
            .await
            .expect("remove pending manual request");

        let claimed = claim_one(&ctx.pool, "task4-worker-manual-missing", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process missing manual request");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        assert_manual_group_cancelled(&ctx, group_id, finding_id, &run_id, 0).await;

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn expired_manual_request_cancels_group_and_member_without_probe() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-expired-run");
        let fingerprint = unique("manual-expired-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        let options = manual_options(
            "sk-task4-expired-manual-key",
            "https://manual.example.test/v1/expired",
        );
        let (group_id, finding_id) = enqueue_manual_group(
            &ctx,
            &run_id,
            &fingerprint,
            "sk-task4-expired-stored-key",
            &options,
        )
        .await;
        sqlx::query(
            "UPDATE manualrequest
             SET state = 'expired',
                 options_encrypted = '',
                 expires_at = now() - interval '1 second'
             WHERE group_id = $1",
        )
        .bind(group_id)
        .execute(&ctx.pool)
        .await
        .expect("expire manual request");

        let claimed = claim_one(&ctx.pool, "task4-worker-manual-expired", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process expired manual request");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        assert_manual_group_cancelled(&ctx, group_id, finding_id, &run_id, 0).await;

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn consumed_request_race_rolls_back_success_writes_and_cancels() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsAndQuotaOk).await else {
            return;
        };
        let run_id = unique("manual-consume-race-run");
        let fingerprint = unique("manual-consume-race-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        let manual_key = "sk-task4-consume-race-manual-key";
        let options = manual_options(manual_key, "https://manual.example.test/v1/race");
        let (group_id, finding_id) = enqueue_manual_group(
            &ctx,
            &run_id,
            &fingerprint,
            "sk-task4-consume-race-stored-key",
            &options,
        )
        .await;

        let claimed = claim_one(&ctx.pool, "task4-worker-manual-race", LEASE).await;
        let probe = match prepare_group_probe(&ctx.state, &claimed)
            .await
            .expect("prepare manual race probe")
        {
            ProbeDecision::Probe(probe) => probe,
            other => panic!("expected probe, got {other:?}"),
        };
        let request = options.to_request().expect("manual request options");
        let report = manual_validate(&ctx.state, &probe.representative, manual_key, &request);
        assert_eq!(report.status, "VALID");
        sqlx::query(
            "UPDATE manualrequest
             SET state = 'consumed'
             WHERE group_id = $1",
        )
        .bind(group_id)
        .execute(&ctx.pool)
        .await
        .expect("consume request during manual probe");

        let outcome = commit_group_result(&ctx.state, &claimed, &probe, &report, manual_key)
            .await
            .expect("commit consumed manual request");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        assert_manual_group_cancelled(&ctx, group_id, finding_id, &run_id, 1).await;
        assert_manual_request_expired(&ctx, group_id).await;
        assert!(
            ctx.transport.requests().len() == 1,
            "the probe happened before the consume race"
        );
        let evidence: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verificationevidence
             WHERE credential_id IN (SELECT id FROM credential WHERE fingerprint = $1)",
        )
        .bind(&fingerprint)
        .fetch_one(&ctx.pool)
        .await
        .expect("count rolled-back evidence");
        assert_eq!(
            evidence, 0,
            "a failed manual consume must roll evidence back with the projection"
        );
        let credentials: i64 =
            sqlx::query_scalar("SELECT count(*) FROM credential WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&ctx.pool)
                .await
                .expect("count rolled-back credential");
        assert_eq!(
            credentials, 0,
            "the group transaction owns the credential identity too"
        );

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn auto_group_still_uses_finding_key_and_default_models_request() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::ModelsOk).await else {
            return;
        };
        let run_id = unique("auto-compat-run");
        let fingerprint = unique("auto-compat-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 23).await;
        let stored_key = "sk-task4-auto-stored-key";
        let finding_id =
            insert_finding(&ctx.state, &ctx.pool, &run_id, &fingerprint, stored_key, 1).await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-auto-compat", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process auto compatibility group");
        assert_eq!(
            outcome,
            GroupOutcome::Completed {
                written: 1,
                cancelled: 0
            }
        );
        let captured = ctx.transport.requests();
        assert!(!captured.is_empty());
        assert!(
            captured
                .iter()
                .all(|request| request.url.contains("api.openai.com"))
        );
        assert!(captured.iter().all(|request| {
            request.headers.get("Authorization").map(String::as_str)
                == Some("Bearer sk-task4-auto-stored-key")
        }));

        let record: (String, String) =
            sqlx::query_as("SELECT method, endpoint FROM validationrecord WHERE finding_id = $1")
                .bind(finding_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read auto validation record");
        assert_eq!(record.0, "manual_models");
        assert!(record.1.contains("api.openai.com"));
        let manual_requests: i64 =
            sqlx::query_scalar("SELECT count(*) FROM manualrequest WHERE group_id = $1")
                .bind(group_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count auto manual requests");
        assert_eq!(manual_requests, 0);
        let group: String = sqlx::query_scalar("SELECT state FROM validationgroup WHERE id = $1")
            .bind(group_id)
            .fetch_one(&ctx.pool)
            .await
            .expect("read auto compatibility group");
        assert_eq!(group, "done");
        let report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read auto report state");
        assert_eq!(report, (1, true));

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn rate_limited_probe_requeues_without_records() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::RateLimited).await else {
            return;
        };
        assert_retryable_probe_failure(ctx, "rate-limit", "rate_limited").await;
    }

    #[tokio::test]
    async fn unknown_transport_failure_requeues_without_records() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::TransportFailure).await else {
            return;
        };
        assert_retryable_probe_failure(ctx, "transport-failure", "probe_unknown").await;
    }

    #[tokio::test]
    async fn retryable_probe_at_retry_limit_dead_letters() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context_with_reply(FakeReply::RateLimited).await else {
            return;
        };
        let run_id = unique("retry-limit-run");
        let fingerprint = unique("retry-limit-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 21).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-retry-limit",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;
        sqlx::query(
            "UPDATE validationgroup
             SET failure_attempts = max_failures - 1
             WHERE id = $1",
        )
        .bind(group_id)
        .execute(&ctx.pool)
        .await
        .expect("set retry limit");

        let claimed = claim_one(&ctx.pool, "task4-worker-retry-limit", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process retry-limit probe");
        assert_eq!(outcome, GroupOutcome::Dead);
        let group: (String, i32, String) = sqlx::query_as(
            "SELECT state, failure_attempts, error_class
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read retry-limit group");
        assert_eq!(group, ("dead".to_owned(), 3, "rate_limited".to_owned()));
        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count retry-limit records");
        assert_eq!(records, 0);

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn ineligible_after_claim_cancels_member_before_probe() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };

        for (offset, case) in ["canary", "fake", "context", "low-confidence"]
            .into_iter()
            .enumerate()
        {
            let run_id = unique(&format!("ineligible-{case}-run"));
            let fingerprint = unique(&format!("ineligible-{case}-fingerprint"));
            cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
            insert_run(&ctx.pool, &run_id, "running", false).await;
            let group_id = insert_group(
                &ctx.pool,
                &fingerprint,
                40 + i64::try_from(offset).expect("small test index"),
            )
            .await;
            let finding_id = insert_finding(
                &ctx.state,
                &ctx.pool,
                &run_id,
                &fingerprint,
                "sk-task4-ineligible-after-claim",
                1,
            )
            .await;
            insert_member(&ctx.pool, group_id, finding_id, &run_id).await;
            let claimed =
                claim_one(&ctx.pool, &format!("task4-worker-ineligible-{case}"), LEASE).await;

            match case {
                "canary" => {
                    sqlx::query("UPDATE finding SET is_canary = true WHERE id = $1")
                        .bind(finding_id)
                        .execute(&ctx.pool)
                        .await
                        .expect("mark finding canary after claim");
                }
                "fake" => {
                    sqlx::query(
                        "UPDATE finding
                         SET status = 'PLACEHOLDER',
                             candidate_class = 'CONFIRMED_FAKE',
                             key_verdict = 'PLACEHOLDER',
                             reasons_json = '[\"low_entropy\"]'::jsonb
                         WHERE id = $1",
                    )
                    .bind(finding_id)
                    .execute(&ctx.pool)
                    .await
                    .expect("mark finding fake after claim");
                }
                "context" => {
                    sqlx::query(
                        "UPDATE finding
                         SET status = 'LOW_CONFIDENCE',
                             candidate_class = 'CONTEXT_SUSPECT',
                             key_verdict = 'FORMAT_VALID',
                             reasons_json = '[\"suspicious_path\"]'::jsonb
                         WHERE id = $1",
                    )
                    .bind(finding_id)
                    .execute(&ctx.pool)
                    .await
                    .expect("mark finding context-suspect after claim");
                }
                "low-confidence" => {
                    sqlx::query(
                        "UPDATE finding
                         SET status = 'LOW_CONFIDENCE',
                             reasons_json = '[\"below_min_confidence\"]'::jsonb
                         WHERE id = $1",
                    )
                    .bind(finding_id)
                    .execute(&ctx.pool)
                    .await
                    .expect("mark finding low-confidence after claim");
                }
                _ => unreachable!("known ineligible cases"),
            }

            let outcome = process_claimed_group(&ctx.state, claimed)
                .await
                .expect("process ineligible-after-claim group");
            assert_eq!(outcome, GroupOutcome::Cancelled, "{case}");
            assert_eq!(
                ctx.transport.calls.load(Ordering::SeqCst),
                0,
                "{case} must not reach the transport"
            );
            let (state, cancel_requested_at): (String, Option<chrono::DateTime<Utc>>) =
                sqlx::query_as(
                    "SELECT state, cancel_requested_at
                     FROM validationmember WHERE group_id = $1 AND finding_id = $2",
                )
                .bind(group_id)
                .bind(finding_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read cancelled member");
            assert_eq!(state, "cancelled", "{case}");
            assert!(cancel_requested_at.is_some(), "{case}");

            cleanup(&ctx.pool, &[run_id], &fingerprint).await;
        }
    }

    #[tokio::test]
    async fn representative_revalidation_cancels_after_prepare_without_probe() {
        let _serial = TEST_LOCK.lock().await;
        let Some(mut ctx) = test_context().await else {
            return;
        };
        let run_id = unique("representative-recheck-run");
        let fingerprint = unique("representative-recheck-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 52).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-representative-recheck",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let inner = ctx.state.panel_store.clone();
        ctx.state.panel_store = Arc::new(MutatingPanelStore {
            inner,
            pool: ctx.pool.clone(),
            finding_id,
        });
        let claimed = claim_one(&ctx.pool, "task4-worker-representative-recheck", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process representative recheck group");
        let group_state: String =
            sqlx::query_scalar("SELECT state FROM validationgroup WHERE id = $1")
                .bind(group_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read rechecked group state");
        let member_state: String = sqlx::query_scalar(
            "SELECT state FROM validationmember WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read rechecked member state");

        assert_eq!(outcome, GroupOutcome::Cancelled);
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 0);
        assert_eq!(group_state, "cancelled");
        assert_eq!(member_state, "cancelled");
        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn mixed_group_fans_out_only_to_members_eligible_at_commit() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("mixed-commit-run");
        let fingerprint = unique("mixed-commit-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 50).await;
        let live_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-mixed-live-key",
            1,
        )
        .await;
        let ineligible_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-mixed-ineligible-key",
            2,
        )
        .await;
        insert_member(&ctx.pool, group_id, live_id, &run_id).await;
        insert_member(&ctx.pool, group_id, ineligible_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-mixed-commit", LEASE).await;
        let probe = match prepare_group_probe(&ctx.state, &claimed)
            .await
            .expect("prepare mixed group")
        {
            ProbeDecision::Probe(probe) => probe,
            other => panic!("expected probe, got {other:?}"),
        };
        assert_eq!(probe.representative.id, live_id);
        let key = ctx
            .state
            .sealer
            .open(&probe.representative.raw_key_encrypted);
        let request = ManualRequest {
            mode: ManualMode::Models,
            endpoint: String::new(),
            headers: BTreeMap::new(),
            routes: Vec::new(),
        };
        let report = manual_validate(&ctx.state, &probe.representative, &key, &request);
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 1);

        sqlx::query("UPDATE finding SET is_canary = true WHERE id = $1")
            .bind(ineligible_id)
            .execute(&ctx.pool)
            .await
            .expect("make non-representative ineligible after probe");

        let outcome = commit_group_result(&ctx.state, &claimed, &probe, &report, &key)
            .await
            .expect("commit mixed group result");
        assert_eq!(
            outcome,
            GroupOutcome::Completed {
                written: 1,
                cancelled: 1
            }
        );
        let live_records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE finding_id = $1")
                .bind(live_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count live records");
        let ineligible_records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE finding_id = $1")
                .bind(ineligible_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count ineligible records");
        let member_states: Vec<(i64, String)> = sqlx::query_as(
            "SELECT finding_id, state
             FROM validationmember
             WHERE group_id = $1
             ORDER BY finding_id",
        )
        .bind(group_id)
        .fetch_all(&ctx.pool)
        .await
        .expect("read mixed member states");
        let captured = ctx.transport.requests();
        assert_eq!(live_records, 1);
        assert_eq!(ineligible_records, 0);
        assert!(member_states.contains(&(live_id, "done".to_owned())));
        assert!(member_states.contains(&(ineligible_id, "cancelled".to_owned())));
        assert_eq!(captured.len(), 1);
        assert_eq!(
            captured[0].headers.get("Authorization").map(String::as_str),
            Some("Bearer sk-task4-mixed-live-key")
        );

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn commit_rejects_ineligible_representative_without_fanout() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("representative-commit-run");
        let fingerprint = unique("representative-commit-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 51).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-representative-commit",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-representative-commit", LEASE).await;
        let probe = match prepare_group_probe(&ctx.state, &claimed)
            .await
            .expect("prepare representative commit group")
        {
            ProbeDecision::Probe(probe) => probe,
            other => panic!("expected probe, got {other:?}"),
        };
        let key = ctx
            .state
            .sealer
            .open(&probe.representative.raw_key_encrypted);
        let request = ManualRequest {
            mode: ManualMode::Models,
            endpoint: String::new(),
            headers: BTreeMap::new(),
            routes: Vec::new(),
        };
        let report = manual_validate(&ctx.state, &probe.representative, &key, &request);
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 1);

        sqlx::query("UPDATE finding SET is_canary = true WHERE id = $1")
            .bind(finding_id)
            .execute(&ctx.pool)
            .await
            .expect("make representative ineligible after probe");

        let outcome = commit_group_result(&ctx.state, &claimed, &probe, &report, &key)
            .await
            .expect("commit ineligible representative");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE finding_id = $1")
                .bind(finding_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count representative records");
        let group_state: String =
            sqlx::query_scalar("SELECT state FROM validationgroup WHERE id = $1")
                .bind(group_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read representative group state");
        let member_state: String = sqlx::query_scalar(
            "SELECT state FROM validationmember WHERE group_id = $1 AND finding_id = $2",
        )
        .bind(group_id)
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read representative member state");
        assert_eq!(records, 0);
        assert_eq!(group_state, "cancelled");
        assert_eq!(member_state, "cancelled");

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn non_retryable_probe_dead_letters_without_records() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("dead-letter-run");
        let fingerprint = unique("dead-letter-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 22).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-dead-letter",
            1,
        )
        .await;
        sqlx::query("UPDATE finding SET provider = 'task4-unknown-provider' WHERE id = $1")
            .bind(finding_id)
            .execute(&ctx.pool)
            .await
            .expect("make finding provider unknown");
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-dead-letter", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process non-retryable probe");
        assert_eq!(outcome, GroupOutcome::Dead);
        let group: (String, i32, String) = sqlx::query_as(
            "SELECT state, failure_attempts, error_class
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read dead-letter group");
        assert_eq!(group, ("dead".to_owned(), 1, "unknown_provider".to_owned()));
        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count dead-letter records");
        assert_eq!(records, 0);
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 0);

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn expired_claim_is_reclaimed_and_old_finish_is_rejected() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("lease-run");
        let fingerprint = unique("lease-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        insert_group(&ctx.pool, &fingerprint, 10).await;

        let first = claim_one(&ctx.pool, "task4-worker-a", Duration::from_millis(40)).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let second = claim_one(&ctx.pool, "task4-worker-b", LEASE).await;

        assert_ne!(first.claim_token, second.claim_token);
        assert_eq!(second.lease_epoch, first.lease_epoch + 1);

        let mut stale_tx = ctx.pool.begin().await.expect("begin stale finish");
        assert!(
            finish_group_in_tx(&mut stale_tx, &first)
                .await
                .expect("attempt stale finish")
                .is_none(),
            "old token must not finish the group"
        );
        stale_tx.rollback().await.expect("roll back stale finish");

        let mut current_tx = ctx.pool.begin().await.expect("begin current finish");
        assert!(
            finish_group_in_tx(&mut current_tx, &second)
                .await
                .expect("finish current claim")
                .is_some(),
            "new token must finish the group"
        );
        current_tx.commit().await.expect("commit current finish");

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn one_hundred_members_share_one_probe_and_get_one_hundred_records() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("hundred-run");
        let fingerprint = unique("hundred-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 11).await;
        let raw_key = "sk-task4-shared-probe-key";
        for ordinal in 1..=100 {
            let finding_id = insert_finding(
                &ctx.state,
                &ctx.pool,
                &run_id,
                &fingerprint,
                raw_key,
                ordinal,
            )
            .await;
            insert_member(&ctx.pool, group_id, finding_id, &run_id).await;
        }

        let claimed = claim_one(&ctx.pool, "task4-worker-hundred", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process hundred-member group");
        assert!(matches!(outcome, GroupOutcome::Completed { .. }));
        assert_eq!(
            ctx.transport.calls.load(Ordering::SeqCst),
            2,
            "one credential must produce one list and one minimal-request probe"
        );

        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count validation records");
        assert_eq!(records, 100);

        let done: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'done' AND applied_generation = 11",
        )
        .bind(group_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("count done members");
        assert_eq!(done, 100);

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn applied_generation_guard_rejects_older_and_accepts_newer() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("generation-run");
        let fingerprint = unique("generation-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-generation",
            1,
        )
        .await;
        let mut write = fixture_write(&run_id, finding_id);
        write.fingerprint.clone_from(&fingerprint);

        let mut tx = ctx.pool.begin().await.expect("begin generation guard");
        assert!(
            upsert_validation_record(&mut tx, &write, 5, 1, 2, "test-cache")
                .await
                .expect("insert generation five")
        );
        tx.commit().await.expect("commit generation five");

        let mut tx = ctx.pool.begin().await.expect("begin stale generation");
        let mut older = write.clone();
        older.status = "INVALID".to_owned();
        assert!(
            !upsert_validation_record(&mut tx, &older, 4, 1, 2, "test-cache")
                .await
                .expect("reject generation four")
        );
        tx.commit().await.expect("commit rejected generation");

        let row = sqlx::query(
            "SELECT applied_generation, status FROM validationrecord WHERE finding_id = $1",
        )
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read guarded record");
        assert_eq!(row.get::<i64, _>("applied_generation"), 5);
        assert_eq!(row.get::<String, _>("status"), "VALID");

        let mut tx = ctx.pool.begin().await.expect("begin newer generation");
        let mut newer = write.clone();
        newer.status = "VALID_LIMITED".to_owned();
        assert!(
            upsert_validation_record(&mut tx, &newer, 6, 1, 2, "test-cache")
                .await
                .expect("accept generation six")
        );
        tx.commit().await.expect("commit generation six");

        let row = sqlx::query(
            "SELECT applied_generation, status FROM validationrecord WHERE finding_id = $1",
        )
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read accepted record");
        assert_eq!(row.get::<i64, _>("applied_generation"), 6);
        assert_eq!(row.get::<String, _>("status"), "VALID_LIMITED");

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn deleted_runs_are_cancelled_before_probe_and_only_their_members_are_skipped() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let live_run = unique("live-run");
        let deleted_run = unique("deleted-run");
        let fingerprint = unique("deleted-fingerprint");
        cleanup(
            &ctx.pool,
            &[live_run.clone(), deleted_run.clone()],
            &fingerprint,
        )
        .await;
        insert_run(&ctx.pool, &live_run, "running", false).await;
        insert_run(&ctx.pool, &deleted_run, "deleted", true).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 12).await;
        let live_finding = insert_finding(
            &ctx.state,
            &ctx.pool,
            &live_run,
            &fingerprint,
            "sk-task4-live-key",
            1,
        )
        .await;
        let deleted_finding = insert_finding(
            &ctx.state,
            &ctx.pool,
            &deleted_run,
            &fingerprint,
            "sk-task4-deleted-key",
            2,
        )
        .await;
        insert_member(&ctx.pool, group_id, live_finding, &live_run).await;
        insert_member(&ctx.pool, group_id, deleted_finding, &deleted_run).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-deleted", LEASE).await;
        let outcome = process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process multi-run group");
        assert!(matches!(outcome, GroupOutcome::Completed { .. }));
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 2);

        let live_records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&live_run)
                .fetch_one(&ctx.pool)
                .await
                .expect("count live records");
        let deleted_records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&deleted_run)
                .fetch_one(&ctx.pool)
                .await
                .expect("count deleted records");
        assert_eq!(live_records, 1);
        assert_eq!(deleted_records, 0);

        let cancelled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND finding_id = $2 AND state = 'cancelled'",
        )
        .bind(group_id)
        .bind(deleted_finding)
        .fetch_one(&ctx.pool)
        .await
        .expect("count cancelled deleted member");
        assert_eq!(cancelled, 1);

        let live_report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&live_run)
                .fetch_one(&ctx.pool)
                .await
                .expect("read live report revision");
        let deleted_report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&deleted_run)
                .fetch_one(&ctx.pool)
                .await
                .expect("read deleted report revision");
        assert_eq!(live_report, (1, true));
        assert_eq!(deleted_report, (0, false));

        cleanup(&ctx.pool, &[live_run, deleted_run], &fingerprint).await;
    }

    #[tokio::test]
    async fn deletion_between_probe_and_commit_discards_the_result() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("commit-deleted-run");
        let fingerprint = unique("commit-deleted-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 13).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-commit-delete",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-commit-delete", LEASE).await;
        let probe = match prepare_group_probe(&ctx.state, &claimed)
            .await
            .expect("prepare group probe")
        {
            ProbeDecision::Probe(probe) => probe,
            other => panic!("expected probe, got {other:?}"),
        };
        let key = ctx
            .state
            .sealer
            .open(&probe.representative.raw_key_encrypted);
        let request = ManualRequest {
            mode: ManualMode::Models,
            endpoint: String::new(),
            headers: BTreeMap::new(),
            routes: Vec::new(),
        };
        let report = manual_validate(&ctx.state, &probe.representative, &key, &request);
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 2);

        sqlx::query("UPDATE scanrun SET status = 'deleted', deleted_at = now() WHERE id = $1")
            .bind(&run_id)
            .execute(&ctx.pool)
            .await
            .expect("delete run after probe");

        let outcome = commit_group_result(&ctx.state, &claimed, &probe, &report, &key)
            .await
            .expect("commit stale run result");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count commit-deleted records");
        assert_eq!(records, 0);
        let report_state: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read commit-deleted report revision");
        assert_eq!(report_state, (0, false));

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn stop_request_between_probe_and_commit_discards_the_result() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("commit-stopped-run");
        let fingerprint = unique("commit-stopped-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "running", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 53).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-commit-stop",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-commit-stop", LEASE).await;
        let probe = match prepare_group_probe(&ctx.state, &claimed)
            .await
            .expect("prepare stop-request group")
        {
            ProbeDecision::Probe(probe) => probe,
            other => panic!("expected probe, got {other:?}"),
        };
        let key = ctx
            .state
            .sealer
            .open(&probe.representative.raw_key_encrypted);
        let request = ManualRequest {
            mode: ManualMode::Models,
            endpoint: String::new(),
            headers: BTreeMap::new(),
            routes: Vec::new(),
        };
        let report = manual_validate(&ctx.state, &probe.representative, &key, &request);
        assert_eq!(ctx.transport.calls.load(Ordering::SeqCst), 1);

        sqlx::query(
            "UPDATE scanrun
             SET status = 'stopping', stop_requested_at = now()
             WHERE id = $1",
        )
        .bind(&run_id)
        .execute(&ctx.pool)
        .await
        .expect("request stop after probe");

        let outcome = commit_group_result(&ctx.state, &claimed, &probe, &report, &key)
            .await
            .expect("commit stopped run result");
        assert_eq!(outcome, GroupOutcome::Cancelled);
        let records: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("count stopped-run records");
        let report_state: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read stopped-run report revision");
        assert_eq!(records, 0);
        assert_eq!(report_state, (0, false));

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }

    #[tokio::test]
    async fn successful_group_bumps_report_revision_and_dirty() {
        let _serial = TEST_LOCK.lock().await;
        let Some(ctx) = test_context().await else {
            return;
        };
        let run_id = unique("report-run");
        let fingerprint = unique("report-fingerprint");
        cleanup(&ctx.pool, std::slice::from_ref(&run_id), &fingerprint).await;
        insert_run(&ctx.pool, &run_id, "completed", false).await;
        let group_id = insert_group(&ctx.pool, &fingerprint, 14).await;
        let finding_id = insert_finding(
            &ctx.state,
            &ctx.pool,
            &run_id,
            &fingerprint,
            "sk-task4-report-key",
            1,
        )
        .await;
        insert_member(&ctx.pool, group_id, finding_id, &run_id).await;

        let claimed = claim_one(&ctx.pool, "task4-worker-report", LEASE).await;
        process_claimed_group(&ctx.state, claimed)
            .await
            .expect("process report group");
        let report: (i64, bool) =
            sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
                .bind(&run_id)
                .fetch_one(&ctx.pool)
                .await
                .expect("read report revision");
        assert_eq!(report, (1, true));

        let outbox: i64 = sqlx::query_scalar("SELECT count(*) FROM eventoutbox WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&ctx.pool)
            .await
            .expect("count validation outbox rows");
        assert_eq!(outbox, 1);

        let links: (Option<i64>, Option<i64>, Option<i64>, Option<i64>, String) = sqlx::query_as(
            "SELECT f.credential_id, f.credential_route_id,
                        v.credential_id, v.route_id, v.cache_key
                 FROM finding f
                 JOIN validationrecord v ON v.finding_id = f.id
                 WHERE f.id = $1",
        )
        .bind(finding_id)
        .fetch_one(&ctx.pool)
        .await
        .expect("read finding and validation links");
        assert_eq!(links.0, links.2, "finding and record share credential_id");
        assert_eq!(links.1, links.3, "finding and record share route_id");
        assert!(links.0.is_some() && links.1.is_some());
        assert!(!links.4.is_empty(), "record carries the evidence cache key");
        let evidence: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM verificationevidence
             WHERE credential_id = $1 AND route_id = $2 AND cache_key = $3",
        )
        .bind(links.0)
        .bind(links.1)
        .bind(&links.4)
        .fetch_one(&ctx.pool)
        .await
        .expect("count verification evidence");
        assert_eq!(
            evidence, 1,
            "the group transaction must persist reusable evidence"
        );

        cleanup(&ctx.pool, &[run_id], &fingerprint).await;
    }
}
