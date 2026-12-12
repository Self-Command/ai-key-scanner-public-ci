//! Fenced PostgreSQL queue primitives for the parallel pipeline.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::Transaction;
use sqlx::postgres::types::PgInterval;
use sqlx::postgres::{PgPool, Postgres};
use uuid::Uuid;

use crate::store::{StoreError, StoreResult};

const MAX_STORED_ERROR_CHARS: usize = 4_096;

/// A stage in the durable parallel pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueStage {
    /// Clone and scan one repository.
    Scan,
    /// Classify one candidate finding.
    Filter,
    /// Generate reports for one run.
    Report,
}

impl QueueStage {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Scan => "scan",
            Self::Filter => "filter",
            Self::Report => "report",
        }
    }
}

/// One job claimed under a fenced lease.
#[derive(Debug, Clone, PartialEq)]
pub struct ClaimedJob {
    /// Queue row id.
    pub id: i64,
    /// Token shared by the jobs in one claim call.
    pub claim_token: Uuid,
    /// Monotonic fencing generation for this row.
    pub lease_epoch: i64,
    /// Stage-specific JSON payload.
    pub payload: Value,
}

fn lease_interval(lease: Duration) -> StoreResult<PgInterval> {
    let microseconds = i64::try_from(lease.as_micros())
        .map_err(|_| StoreError::Invalid("queue lease is too large".to_owned()))?;
    Ok(PgInterval {
        months: 0,
        days: 0,
        microseconds,
    })
}

fn stored_error(error: &str) -> String {
    error.chars().take(MAX_STORED_ERROR_CHARS).collect()
}

/// Claim up to `batch` ready jobs for `stage` under one new fencing token.
///
/// The claim filters on queue mode, cancellations, deleted or inactive runs and
/// exhausted delivery counts. Every claimed row increments both its lease epoch
/// and delivery count.
pub async fn claim(
    pool: &PgPool,
    stage: QueueStage,
    worker: &str,
    batch: i64,
    lease: Duration,
) -> StoreResult<Vec<ClaimedJob>> {
    if batch <= 0 {
        return Ok(Vec::new());
    }

    let token = Uuid::new_v4();
    let lease = lease_interval(lease)?;
    let rows = sqlx::query_as::<_, (i64, Uuid, i64, Value)>(
        r#"
        WITH picked AS (
            SELECT j.id
            FROM pipelinejob j
            WHERE j.stage = $1
              AND j.pipeline_mode = 'queue'
              AND j.cancel_requested_at IS NULL
              AND j.delivery_attempts < j.max_deliveries
              AND NOT EXISTS (
                  SELECT 1
                  FROM scanrun r
                  WHERE r.id = j.run_id
                    AND (r.deleted_at IS NOT NULL OR r.status = 'deleted')
              )
              AND (
                  j.stage = 'report'
                  OR EXISTS (
                      SELECT 1
                      FROM scanrun r
                      WHERE r.id = j.run_id
                        AND r.status IN ('queued', 'running', 'stopping')
                  )
              )
              AND (
                  (j.state = 'queued' AND j.available_at <= now())
                  OR (j.state = 'claimed' AND j.lease_until < now())
              )
            ORDER BY j.priority, j.id
            LIMIT $4
            FOR UPDATE SKIP LOCKED
        )
        UPDATE pipelinejob j
        SET state = 'claimed',
            claimed_by = $2,
            claim_token = $3,
            lease_epoch = j.lease_epoch + 1,
            lease_until = now() + $5::interval,
            delivery_attempts = j.delivery_attempts + 1,
            updated_at = now()
        FROM picked
        WHERE j.id = picked.id
        RETURNING j.id, j.claim_token, j.lease_epoch, j.payload
        "#,
    )
    .bind(stage.as_str())
    .bind(worker)
    .bind(token)
    .bind(batch)
    .bind(lease)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|(id, claim_token, lease_epoch, payload)| ClaimedJob {
            id,
            claim_token,
            lease_epoch,
            payload,
        })
        .collect())
}

/// Renew a live claim. A stale token, epoch, expired lease or cancellation
/// returns `false` and must stop local work.
pub async fn renew(
    pool: &PgPool,
    stage: QueueStage,
    id: i64,
    token: Uuid,
    epoch: i64,
    lease: Duration,
) -> StoreResult<bool> {
    let lease = lease_interval(lease)?;
    let result = sqlx::query(
        r#"
        UPDATE pipelinejob
        SET lease_until = now() + $5::interval,
            updated_at = now()
        WHERE stage = $1
          AND id = $2
          AND claim_token = $3
          AND lease_epoch = $4
          AND state = 'claimed'
          AND cancel_requested_at IS NULL
          AND lease_until > now()
        "#,
    )
    .bind(stage.as_str())
    .bind(id)
    .bind(token)
    .bind(epoch)
    .bind(lease)
    .execute(pool)
    .await?;

    Ok(result.rows_affected() == 1)
}

/// Finish a live claim.
///
/// The guarded UPDATE must run before downstream writes. If it returns `false`,
/// the caller must roll back and discard its local result.
pub async fn finish_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    stage: QueueStage,
    id: i64,
    token: Uuid,
    epoch: i64,
) -> StoreResult<bool> {
    let result = sqlx::query(
        r#"
        UPDATE pipelinejob
        SET state = 'done',
            claim_token = NULL,
            lease_until = NULL,
            claimed_by = '',
            updated_at = now()
        WHERE stage = $1
          AND id = $2
          AND claim_token = $3
          AND lease_epoch = $4
          AND state = 'claimed'
          AND cancel_requested_at IS NULL
          AND lease_until > now()
        "#,
    )
    .bind(stage.as_str())
    .bind(id)
    .bind(token)
    .bind(epoch)
    .execute(&mut **tx)
    .await?;

    Ok(result.rows_affected() == 1)
}

/// Defer a live claim without consuming a failure or a delivery attempt.
pub async fn defer_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    stage: QueueStage,
    id: i64,
    token: Uuid,
    epoch: i64,
    until: DateTime<Utc>,
) -> StoreResult<bool> {
    let result = sqlx::query(
        r#"
        UPDATE pipelinejob
        SET state = 'queued',
            claim_token = NULL,
            lease_until = NULL,
            claimed_by = '',
            delivery_attempts = GREATEST(delivery_attempts - 1, 0),
            available_at = $5,
            updated_at = now()
        WHERE stage = $1
          AND id = $2
          AND claim_token = $3
          AND lease_epoch = $4
          AND state = 'claimed'
          AND cancel_requested_at IS NULL
          AND lease_until > now()
        "#,
    )
    .bind(stage.as_str())
    .bind(id)
    .bind(token)
    .bind(epoch)
    .bind(until)
    .execute(&mut **tx)
    .await?;

    Ok(result.rows_affected() == 1)
}

/// Record a failed claim.
///
/// Retryable failures below `max_failures` return to `queued` with exponential
/// backoff. Non-retryable failures and the final retry become `dead`. The
/// caller is responsible for supplying an already-redacted error. A stale,
/// expired, superseded, cancelled or already-transitioned claim returns
/// [`StoreError::Invalid`] with `"stale claim"`.
#[allow(clippy::too_many_arguments)]
pub async fn fail(
    pool: &PgPool,
    stage: QueueStage,
    id: i64,
    token: Uuid,
    epoch: i64,
    retryable: bool,
    error_class: &str,
    error: &str,
) -> StoreResult<()> {
    let result = sqlx::query(
        r#"
        UPDATE pipelinejob
        SET failure_attempts = failure_attempts + 1,
            state = CASE
                WHEN $5 AND failure_attempts + 1 < max_failures THEN 'queued'
                ELSE 'dead'
            END,
            available_at = CASE
                WHEN $5 AND failure_attempts + 1 < max_failures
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
            last_error = $7,
            error_class = $6,
            dead_at = CASE
                WHEN $5 AND failure_attempts + 1 < max_failures THEN NULL
                ELSE now()
            END,
            updated_at = now()
        WHERE stage = $1
          AND id = $2
          AND claim_token = $3
          AND lease_epoch = $4
          AND state = 'claimed'
          AND cancel_requested_at IS NULL
          AND lease_until > now()
        "#,
    )
    .bind(stage.as_str())
    .bind(id)
    .bind(token)
    .bind(epoch)
    .bind(retryable)
    .bind(error_class)
    .bind(stored_error(error))
    .execute(pool)
    .await?;

    if result.rows_affected() == 1 {
        Ok(())
    } else {
        Err(StoreError::Invalid("stale claim".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use chrono::{DateTime, Utc};
    use sqlx::postgres::{PgPool, Postgres};
    use sqlx::{Row, Transaction};
    use uuid::Uuid;

    use super::{
        ClaimedJob, MAX_STORED_ERROR_CHARS, QueueStage, claim, defer_in_tx, fail, finish_in_tx,
        renew,
    };
    use crate::db::Db;
    use crate::store::StoreError;

    const TASK2_ADVISORY_LOCK: i64 = 0x5441_534B_3200_0001;

    async fn test_pool() -> Option<PgPool> {
        let url = std::env::var("AKC_TEST_DATABASE_URL").ok()?;
        if url.trim().is_empty() {
            eprintln!("SKIP: AKC_TEST_DATABASE_URL is empty");
            return None;
        }
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        Some(db.pool().clone())
    }

    async fn serialize(pool: &PgPool) -> Transaction<'_, Postgres> {
        let mut tx = pool.begin().await.expect("begin queue test serialization");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(TASK2_ADVISORY_LOCK)
            .execute(&mut *tx)
            .await
            .expect("lock queue tests");
        tx
    }

    fn unique_run(label: &str) -> String {
        format!("task2-{label}-{}", Uuid::new_v4())
    }

    async fn reset_task2_rows(pool: &PgPool) {
        sqlx::query("DELETE FROM pipelinejob WHERE run_id LIKE 'task2-%'")
            .execute(pool)
            .await
            .expect("delete task2 pipeline jobs");
        sqlx::query("DELETE FROM scanrun WHERE id LIKE 'task2-%'")
            .execute(pool)
            .await
            .expect("delete task2 runs");
    }

    async fn insert_run(pool: &PgPool, run_id: &str, status: &str, deleted: bool) {
        let deleted_at = deleted.then(Utc::now);
        sqlx::query(
            "INSERT INTO scanrun (id, status, pipeline_mode, deleted_at)
             VALUES ($1, $2, 'queue', $3)",
        )
        .bind(run_id)
        .bind(status)
        .bind(deleted_at)
        .execute(pool)
        .await
        .expect("insert task2 run");
    }

    async fn insert_job(
        pool: &PgPool,
        run_id: &str,
        stage: &str,
        dedupe_key: &str,
        priority: i32,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO pipelinejob (run_id, stage, dedupe_key, payload, priority)
             VALUES ($1, $2, $3, '{\"test\":true}'::jsonb, $4)
             RETURNING id",
        )
        .bind(run_id)
        .bind(stage)
        .bind(dedupe_key)
        .bind(priority)
        .fetch_one(pool)
        .await
        .expect("insert task2 pipeline job")
    }

    async fn claim_one(pool: &PgPool, stage: QueueStage, worker: &str) -> ClaimedJob {
        let mut jobs = claim(pool, stage, worker, 1, Duration::from_secs(60))
            .await
            .expect("claim one queue job");
        assert_eq!(jobs.len(), 1, "expected exactly one ready job");
        jobs.pop().expect("claimed job")
    }

    fn ids(jobs: &[ClaimedJob]) -> Vec<i64> {
        jobs.iter().map(|job| job.id).collect()
    }

    fn assert_stale_claim(error: StoreError) {
        match error {
            StoreError::Invalid(message) => assert_eq!(message, "stale claim"),
            other => panic!("expected a stale-claim error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stale_claim_cannot_finish() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;
        let run_id = unique_run("stale-finish");
        insert_run(&pool, &run_id, "running", false).await;
        let job_id = insert_job(&pool, &run_id, "scan", &format!("{run_id}:scan"), 100).await;

        let first = claim(
            &pool,
            QueueStage::Scan,
            "worker-a",
            1,
            Duration::from_secs(60),
        )
        .await
        .expect("first claim");
        assert_eq!(first.len(), 1);
        let first = first.into_iter().next().expect("claimed job");
        assert_eq!(first.id, job_id);
        assert_eq!(first.lease_epoch, 1);

        sqlx::query(
            "UPDATE pipelinejob SET lease_until = now() - interval '1 second' WHERE id = $1",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .expect("expire the first claim");

        let second = claim(
            &pool,
            QueueStage::Scan,
            "worker-b",
            1,
            Duration::from_secs(60),
        )
        .await
        .expect("reclaim the expired job");
        assert_eq!(second.len(), 1);
        let second = second.into_iter().next().expect("reclaimed job");
        assert_eq!(second.id, job_id);
        assert_eq!(second.lease_epoch, 2);
        assert_ne!(first.claim_token, second.claim_token);

        let mut stale_tx = pool.begin().await.expect("begin stale finish transaction");
        let stale_finished = finish_in_tx(
            &mut stale_tx,
            QueueStage::Scan,
            first.id,
            first.claim_token,
            first.lease_epoch,
        )
        .await
        .expect("stale finish must be a normal false result");
        assert!(!stale_finished, "the expired claim must be fenced out");
        stale_tx.commit().await.expect("commit stale attempt");

        let (state, failure_attempts): (String, i32) =
            sqlx::query_as("SELECT state, failure_attempts FROM pipelinejob WHERE id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .expect("read the reclaimed job");
        assert_eq!(state, "claimed");
        assert_eq!(
            failure_attempts, 0,
            "lease expiry must not count as a failure"
        );

        let mut fresh_tx = pool.begin().await.expect("begin fresh finish transaction");
        let fresh_finished = finish_in_tx(
            &mut fresh_tx,
            QueueStage::Scan,
            second.id,
            second.claim_token,
            second.lease_epoch,
        )
        .await
        .expect("fresh finish");
        assert!(fresh_finished);
        fresh_tx.commit().await.expect("commit fresh finish");

        let (state, claim_token): (String, Option<Uuid>) =
            sqlx::query_as("SELECT state, claim_token FROM pipelinejob WHERE id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .expect("read the finished job");
        assert_eq!(state, "done");
        assert_eq!(claim_token, None);

        let error = fail(
            &pool,
            QueueStage::Scan,
            second.id,
            second.claim_token,
            second.lease_epoch,
            true,
            "transient",
            "redacted already-finished failure",
        )
        .await
        .expect_err("failing an already-finished claim must return an error");
        assert_stale_claim(error);

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }

    #[tokio::test]
    async fn stale_or_expired_claim_guards_reject_transitions() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;
        let run_id = unique_run("guards");
        insert_run(&pool, &run_id, "running", false).await;
        let job_id = insert_job(&pool, &run_id, "scan", &format!("{run_id}:scan"), 100).await;

        let first = claim_one(&pool, QueueStage::Scan, "worker-a").await;
        sqlx::query(
            "UPDATE pipelinejob SET lease_until = now() - interval '1 second' WHERE id = $1",
        )
        .bind(job_id)
        .execute(&pool)
        .await
        .expect("expire the first claim");

        assert!(
            !renew(
                &pool,
                QueueStage::Scan,
                first.id,
                first.claim_token,
                first.lease_epoch,
                Duration::from_secs(60),
            )
            .await
            .expect("renew an expired claim"),
            "an expired claim must not be renewable"
        );

        let mut defer_tx = pool.begin().await.expect("begin expired defer");
        assert!(
            !defer_in_tx(
                &mut defer_tx,
                QueueStage::Scan,
                first.id,
                first.claim_token,
                first.lease_epoch,
                Utc::now() + chrono::Duration::seconds(30),
            )
            .await
            .expect("defer an expired claim")
        );
        defer_tx.rollback().await.expect("rollback expired defer");

        let mut finish_tx = pool.begin().await.expect("begin expired finish");
        assert!(
            !finish_in_tx(
                &mut finish_tx,
                QueueStage::Scan,
                first.id,
                first.claim_token,
                first.lease_epoch,
            )
            .await
            .expect("finish an expired claim")
        );
        finish_tx.rollback().await.expect("rollback expired finish");

        let error = fail(
            &pool,
            QueueStage::Scan,
            first.id,
            first.claim_token,
            first.lease_epoch,
            true,
            "transient",
            "redacted expired failure",
        )
        .await
        .expect_err("failing an expired claim must return an error");
        assert_stale_claim(error);

        let (state, failure_attempts): (String, i32) =
            sqlx::query_as("SELECT state, failure_attempts FROM pipelinejob WHERE id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .expect("read the expired job");
        assert_eq!(state, "claimed");
        assert_eq!(failure_attempts, 0);

        let second = claim_one(&pool, QueueStage::Scan, "worker-b").await;
        assert_eq!(second.lease_epoch, 2);

        assert!(
            !renew(
                &pool,
                QueueStage::Scan,
                first.id,
                first.claim_token,
                first.lease_epoch,
                Duration::from_secs(60),
            )
            .await
            .expect("renew a superseded claim")
        );

        let mut stale_defer = pool.begin().await.expect("begin stale defer");
        assert!(
            !defer_in_tx(
                &mut stale_defer,
                QueueStage::Scan,
                first.id,
                first.claim_token,
                first.lease_epoch,
                Utc::now() + chrono::Duration::seconds(30),
            )
            .await
            .expect("defer a superseded claim")
        );
        stale_defer.rollback().await.expect("rollback stale defer");

        let error = fail(
            &pool,
            QueueStage::Scan,
            first.id,
            first.claim_token,
            first.lease_epoch,
            true,
            "transient",
            "redacted stale failure",
        )
        .await
        .expect_err("failing a superseded claim must return an error");
        assert_stale_claim(error);

        let (state, token, epoch, failure_attempts): (String, Option<Uuid>, i64, i32) =
            sqlx::query_as(
                "SELECT state, claim_token, lease_epoch, failure_attempts
                 FROM pipelinejob WHERE id = $1",
            )
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .expect("read the superseding claim");
        assert_eq!(state, "claimed");
        assert_eq!(token, Some(second.claim_token));
        assert_eq!(epoch, 2);
        assert_eq!(failure_attempts, 0);

        assert!(
            renew(
                &pool,
                QueueStage::Scan,
                second.id,
                second.claim_token,
                second.lease_epoch,
                Duration::from_secs(60),
            )
            .await
            .expect("renew the current claim")
        );

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }

    #[tokio::test]
    async fn cancelled_claim_guards_reject_all_transitions_without_mutating_row() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;
        let run_id = unique_run("cancelled-guards");
        insert_run(&pool, &run_id, "running", false).await;
        let job_id = insert_job(&pool, &run_id, "scan", &format!("{run_id}:scan"), 100).await;

        let claimed = claim_one(&pool, QueueStage::Scan, "worker-a").await;
        sqlx::query("UPDATE pipelinejob SET cancel_requested_at = now() WHERE id = $1")
            .bind(job_id)
            .execute(&pool)
            .await
            .expect("cancel the claimed job");
        let before: serde_json::Value =
            sqlx::query_scalar("SELECT to_jsonb(j) FROM pipelinejob j WHERE j.id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .expect("snapshot the cancelled job");

        assert!(
            !renew(
                &pool,
                QueueStage::Scan,
                claimed.id,
                claimed.claim_token,
                claimed.lease_epoch,
                Duration::from_secs(60),
            )
            .await
            .expect("renew a cancelled claim"),
            "renew must fail for a cancelled claim"
        );

        let mut finish_tx = pool.begin().await.expect("begin cancelled finish");
        assert!(
            !finish_in_tx(
                &mut finish_tx,
                QueueStage::Scan,
                claimed.id,
                claimed.claim_token,
                claimed.lease_epoch,
            )
            .await
            .expect("finish a cancelled claim"),
            "finish must return false for a cancelled claim"
        );
        finish_tx
            .commit()
            .await
            .expect("commit cancelled finish guard");

        let mut defer_tx = pool.begin().await.expect("begin cancelled defer");
        assert!(
            !defer_in_tx(
                &mut defer_tx,
                QueueStage::Scan,
                claimed.id,
                claimed.claim_token,
                claimed.lease_epoch,
                Utc::now() + chrono::Duration::seconds(30),
            )
            .await
            .expect("defer a cancelled claim"),
            "defer must return false for a cancelled claim"
        );
        defer_tx
            .commit()
            .await
            .expect("commit cancelled defer guard");

        let error = fail(
            &pool,
            QueueStage::Scan,
            claimed.id,
            claimed.claim_token,
            claimed.lease_epoch,
            true,
            "transient",
            "redacted cancelled failure",
        )
        .await
        .expect_err("failing a cancelled claim must return an error");
        assert_stale_claim(error);

        let after: serde_json::Value =
            sqlx::query_scalar("SELECT to_jsonb(j) FROM pipelinejob j WHERE j.id = $1")
                .bind(job_id)
                .fetch_one(&pool)
                .await
                .expect("snapshot the guarded cancelled job");
        assert_eq!(
            before, after,
            "cancelled-claim guards must not mutate any row field"
        );

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }

    #[tokio::test]
    async fn defer_requeues_and_floors_delivery_attempts() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;
        let run_id = unique_run("defer");
        insert_run(&pool, &run_id, "running", false).await;
        let job_id = insert_job(&pool, &run_id, "scan", &format!("{run_id}:scan"), 100).await;

        let first = claim_one(&pool, QueueStage::Scan, "worker-a").await;
        let until = Utc::now() + chrono::Duration::seconds(30);
        let mut defer_tx = pool.begin().await.expect("begin defer transaction");
        assert!(
            defer_in_tx(
                &mut defer_tx,
                QueueStage::Scan,
                first.id,
                first.claim_token,
                first.lease_epoch,
                until,
            )
            .await
            .expect("defer the claim")
        );
        defer_tx.commit().await.expect("commit defer");

        let row = sqlx::query(
            "SELECT state, claim_token, lease_until, claimed_by,
                    delivery_attempts, failure_attempts, available_at
             FROM pipelinejob WHERE id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("read the deferred job");
        assert_eq!(row.get::<String, _>("state"), "queued");
        assert_eq!(row.get::<Option<Uuid>, _>("claim_token"), None);
        assert_eq!(row.get::<Option<DateTime<Utc>>, _>("lease_until"), None);
        assert_eq!(row.get::<String, _>("claimed_by"), "");
        assert_eq!(row.get::<i32, _>("delivery_attempts"), 0);
        assert_eq!(row.get::<i32, _>("failure_attempts"), 0);
        let available_at: DateTime<Utc> = row.get("available_at");
        assert!(
            available_at > Utc::now() + chrono::Duration::seconds(20),
            "defer must honor the requested retry time"
        );

        sqlx::query("UPDATE pipelinejob SET available_at = now() WHERE id = $1")
            .bind(job_id)
            .execute(&pool)
            .await
            .expect("make the deferred job ready");

        let second = claim_one(&pool, QueueStage::Scan, "worker-b").await;
        sqlx::query("UPDATE pipelinejob SET delivery_attempts = 0 WHERE id = $1")
            .bind(job_id)
            .execute(&pool)
            .await
            .expect("simulate a zero delivery count");

        let mut defer_tx = pool.begin().await.expect("begin zero-floor defer");
        assert!(
            defer_in_tx(
                &mut defer_tx,
                QueueStage::Scan,
                second.id,
                second.claim_token,
                second.lease_epoch,
                Utc::now() + chrono::Duration::seconds(30),
            )
            .await
            .expect("defer the zero-attempt claim")
        );
        defer_tx.commit().await.expect("commit zero-floor defer");

        let (delivery_attempts, failure_attempts): (i32, i32) = sqlx::query_as(
            "SELECT delivery_attempts, failure_attempts FROM pipelinejob WHERE id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("read deferred attempts");
        assert_eq!(delivery_attempts, 0);
        assert_eq!(failure_attempts, 0);

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }

    #[tokio::test]
    async fn claim_orders_ready_jobs_and_filters_stages_runs_and_modes() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;

        let active = unique_run("claim-active");
        let completed = unique_run("claim-completed");
        let deleted = unique_run("claim-deleted");
        let status_deleted = unique_run("claim-status-deleted");
        insert_run(&pool, &active, "running", false).await;
        insert_run(&pool, &completed, "completed", false).await;
        insert_run(&pool, &deleted, "running", true).await;
        insert_run(&pool, &status_deleted, "deleted", false).await;

        let expired = insert_job(&pool, &active, "scan", &format!("{active}:expired"), 5).await;
        sqlx::query(
            "UPDATE pipelinejob
             SET state = 'claimed',
                 claim_token = gen_random_uuid(),
                 lease_epoch = 1,
                 delivery_attempts = 1,
                 claimed_by = 'old-worker',
                 lease_until = now() - interval '5 minutes'
             WHERE id = $1",
        )
        .bind(expired)
        .execute(&pool)
        .await
        .expect("prepare an expired claim");

        let slow = insert_job(&pool, &active, "scan", &format!("{active}:slow"), 10).await;
        let normal = insert_job(&pool, &active, "scan", &format!("{active}:normal"), 20).await;
        let urgent = insert_job(&pool, &active, "scan", &format!("{active}:urgent"), 30).await;

        let cancelled = insert_job(&pool, &active, "scan", &format!("{active}:cancelled"), 1).await;
        sqlx::query("UPDATE pipelinejob SET cancel_requested_at = now() WHERE id = $1")
            .bind(cancelled)
            .execute(&pool)
            .await
            .expect("cancel a scan job");

        let maxed = insert_job(&pool, &active, "scan", &format!("{active}:maxed"), 0).await;
        sqlx::query(
            "UPDATE pipelinejob
             SET delivery_attempts = 1, max_deliveries = 1
             WHERE id = $1",
        )
        .bind(maxed)
        .execute(&pool)
        .await
        .expect("exhaust a job's deliveries");

        let future = insert_job(&pool, &active, "scan", &format!("{active}:future"), 0).await;
        sqlx::query(
            "UPDATE pipelinejob SET available_at = now() + interval '5 minutes' WHERE id = $1",
        )
        .bind(future)
        .execute(&pool)
        .await
        .expect("delay a job's availability");

        let legacy = insert_job(&pool, &active, "scan", &format!("{active}:legacy"), 0).await;
        sqlx::query("UPDATE pipelinejob SET pipeline_mode = 'legacy' WHERE id = $1")
            .bind(legacy)
            .execute(&pool)
            .await
            .expect("mark a legacy job");

        insert_job(&pool, &deleted, "scan", &format!("{deleted}:scan"), 0).await;
        insert_job(
            &pool,
            &status_deleted,
            "scan",
            &format!("{status_deleted}:scan"),
            0,
        )
        .await;
        insert_job(&pool, &completed, "scan", &format!("{completed}:scan"), 0).await;

        let filter_ready =
            insert_job(&pool, &active, "filter", &format!("{active}:filter"), 10).await;
        insert_job(
            &pool,
            &completed,
            "filter",
            &format!("{completed}:filter"),
            0,
        )
        .await;
        let filter_cancelled = insert_job(
            &pool,
            &active,
            "filter",
            &format!("{active}:filter-cancelled"),
            1,
        )
        .await;
        sqlx::query("UPDATE pipelinejob SET cancel_requested_at = now() WHERE id = $1")
            .bind(filter_cancelled)
            .execute(&pool)
            .await
            .expect("cancel a filter job");
        insert_job(&pool, &deleted, "filter", &format!("{deleted}:filter"), 0).await;

        let report_ready = insert_job(
            &pool,
            &completed,
            "report",
            &format!("{completed}:report"),
            10,
        )
        .await;
        let report_cancelled = insert_job(
            &pool,
            &completed,
            "report",
            &format!("{completed}:report-cancelled"),
            1,
        )
        .await;
        sqlx::query("UPDATE pipelinejob SET cancel_requested_at = now() WHERE id = $1")
            .bind(report_cancelled)
            .execute(&pool)
            .await
            .expect("cancel a report job");
        insert_job(&pool, &deleted, "report", &format!("{deleted}:report"), 0).await;
        insert_job(
            &pool,
            &status_deleted,
            "report",
            &format!("{status_deleted}:report"),
            0,
        )
        .await;

        let scan_jobs = claim(
            &pool,
            QueueStage::Scan,
            "scan-worker",
            100,
            Duration::from_secs(60),
        )
        .await
        .expect("claim ready scan jobs");
        assert_eq!(ids(&scan_jobs), vec![expired, slow, normal, urgent]);
        let scan_token = scan_jobs[0].claim_token;
        assert!(
            scan_jobs.iter().all(|job| job.claim_token == scan_token),
            "one claim batch must share one fencing token"
        );
        assert_eq!(scan_jobs[0].lease_epoch, 2);
        assert!(scan_jobs[1..].iter().all(|job| job.lease_epoch == 1));
        let (delivery_attempts, failure_attempts): (i32, i32) = sqlx::query_as(
            "SELECT delivery_attempts, failure_attempts FROM pipelinejob WHERE id = $1",
        )
        .bind(expired)
        .fetch_one(&pool)
        .await
        .expect("read the reclaimed attempts");
        assert_eq!(delivery_attempts, 2);
        assert_eq!(failure_attempts, 0);

        let filter_jobs = claim(
            &pool,
            QueueStage::Filter,
            "filter-worker",
            100,
            Duration::from_secs(60),
        )
        .await
        .expect("claim ready filter jobs");
        assert_eq!(ids(&filter_jobs), vec![filter_ready]);

        let report_jobs = claim(
            &pool,
            QueueStage::Report,
            "report-worker",
            100,
            Duration::from_secs(60),
        )
        .await
        .expect("claim ready report jobs");
        assert_eq!(ids(&report_jobs), vec![report_ready]);

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }

    #[tokio::test]
    async fn retryable_failure_requeues_with_backoff_then_dies_at_threshold() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;
        let run_id = unique_run("retryable");
        insert_run(&pool, &run_id, "running", false).await;
        let job_id = insert_job(&pool, &run_id, "scan", &format!("{run_id}:scan"), 100).await;
        sqlx::query("UPDATE pipelinejob SET max_failures = 2 WHERE id = $1")
            .bind(job_id)
            .execute(&pool)
            .await
            .expect("set the failure threshold");

        let first = claim_one(&pool, QueueStage::Scan, "worker-a").await;
        fail(
            &pool,
            QueueStage::Scan,
            first.id,
            first.claim_token,
            first.lease_epoch,
            true,
            "transient",
            "redacted transient failure",
        )
        .await
        .expect("record a retryable failure");

        let row = sqlx::query(
            "SELECT state, failure_attempts, dead_at, claim_token,
                    error_class, last_error, available_at
             FROM pipelinejob WHERE id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("read the retryable failure");
        assert_eq!(row.get::<String, _>("state"), "queued");
        assert_eq!(row.get::<i32, _>("failure_attempts"), 1);
        assert_eq!(row.get::<Option<DateTime<Utc>>, _>("dead_at"), None);
        assert_eq!(row.get::<Option<Uuid>, _>("claim_token"), None);
        assert_eq!(row.get::<String, _>("error_class"), "transient");
        assert_eq!(
            row.get::<String, _>("last_error"),
            "redacted transient failure"
        );
        let available_at: DateTime<Utc> = row.get("available_at");
        assert!(
            available_at > Utc::now() + chrono::Duration::seconds(1),
            "retryable failures must back off"
        );

        sqlx::query("UPDATE pipelinejob SET available_at = now() WHERE id = $1")
            .bind(job_id)
            .execute(&pool)
            .await
            .expect("make the retry ready");
        let second = claim_one(&pool, QueueStage::Scan, "worker-b").await;
        assert_eq!(second.lease_epoch, 2);

        fail(
            &pool,
            QueueStage::Scan,
            second.id,
            second.claim_token,
            second.lease_epoch,
            true,
            "transient",
            "redacted final failure",
        )
        .await
        .expect("record the final retryable failure");

        let (state, failure_attempts, dead_at): (String, i32, Option<DateTime<Utc>>) =
            sqlx::query_as(
                "SELECT state, failure_attempts, dead_at FROM pipelinejob WHERE id = $1",
            )
            .bind(job_id)
            .fetch_one(&pool)
            .await
            .expect("read the dead job");
        assert_eq!(state, "dead");
        assert_eq!(failure_attempts, 2);
        assert!(dead_at.is_some());
        assert!(
            claim(
                &pool,
                QueueStage::Scan,
                "worker-c",
                1,
                Duration::from_secs(60)
            )
            .await
            .expect("claim after death")
            .is_empty(),
            "dead jobs must never be claimed"
        );

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }

    #[tokio::test]
    async fn non_retryable_failure_dies_immediately_and_truncates_error() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        reset_task2_rows(&pool).await;
        let run_id = unique_run("non-retryable");
        insert_run(&pool, &run_id, "running", false).await;
        let job_id = insert_job(&pool, &run_id, "scan", &format!("{run_id}:scan"), 100).await;
        let claimed = claim_one(&pool, QueueStage::Scan, "worker-a").await;
        let long_error = "x".repeat(MAX_STORED_ERROR_CHARS + 100);

        fail(
            &pool,
            QueueStage::Scan,
            claimed.id,
            claimed.claim_token,
            claimed.lease_epoch,
            false,
            "invalid_payload",
            &long_error,
        )
        .await
        .expect("record a non-retryable failure");

        let (state, failure_attempts, error_class, last_error, dead_at): (
            String,
            i32,
            String,
            String,
            Option<DateTime<Utc>>,
        ) = sqlx::query_as(
            "SELECT state, failure_attempts, error_class, last_error, dead_at
             FROM pipelinejob WHERE id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("read the non-retryable dead job");
        assert_eq!(state, "dead");
        assert_eq!(failure_attempts, 1);
        assert_eq!(error_class, "invalid_payload");
        assert_eq!(last_error.chars().count(), MAX_STORED_ERROR_CHARS);
        assert!(dead_at.is_some());

        reset_task2_rows(&pool).await;
        guard.commit().await.expect("commit queue test lock");
    }
}
