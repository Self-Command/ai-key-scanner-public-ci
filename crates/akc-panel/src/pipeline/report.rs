//! Report queue lifecycle and finalizer state for a scan run.

use serde_json::json;
use sqlx::Transaction;
use sqlx::postgres::{PgPool, Postgres};

use crate::store::{StoreError, StoreResult};

const DISCOVERY_DONE_REASON: &str = "discovery_done";
const DISCOVERY_DEAD_REASON: &str = "discovery_dead";

fn report_dedupe_key(run_id: &str) -> String {
    format!("report:{run_id}")
}

/// Create the run's single report job with the run's current revision.
///
/// # Errors
///
/// Returns [`StoreError`] when the database query fails or `run_id` does not
/// identify an existing scan run.
pub async fn ensure_job(
    transaction: &mut Transaction<'_, Postgres>,
    run_id: &str,
) -> StoreResult<()> {
    let inserted = sqlx::query(
        "INSERT INTO pipelinejob
             (run_id, pipeline_mode, stage, dedupe_key, payload)
         SELECT id, 'queue', 'report', 'report:' || id,
                jsonb_build_object('revision', report_revision)
         FROM scanrun
         WHERE id = $1
         ON CONFLICT (stage, dedupe_key) DO NOTHING
         RETURNING id",
    )
    .bind(run_id)
    .fetch_optional(&mut **transaction)
    .await?;

    if inserted.is_none() {
        let run_exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scanrun WHERE id = $1)")
                .bind(run_id)
                .fetch_one(&mut **transaction)
                .await?;
        if !run_exists {
            return Err(StoreError::Invalid(format!(
                "scan run {run_id} does not exist"
            )));
        }
    }

    Ok(())
}

/// Bump the run's report revision and re-arm its report job.
///
/// A terminal job is returned to `queued` with zero delivery attempts. A job
/// that is already `queued` stays queued. A claimed job keeps its claim token,
/// lease epoch and lease deadline so an in-flight worker can finish safely.
///
/// # Errors
///
/// Returns [`StoreError`] when the run is missing or a database query fails.
pub async fn bump_revision(
    transaction: &mut Transaction<'_, Postgres>,
    run_id: &str,
) -> StoreResult<()> {
    let revision = sqlx::query_scalar::<_, i64>(
        "UPDATE scanrun
         SET report_revision = report_revision + 1,
             report_dirty = true
         WHERE id = $1
         RETURNING report_revision",
    )
    .bind(run_id)
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or_else(|| StoreError::Invalid(format!("scan run {run_id} does not exist")))?;
    let payload = json!({"revision": revision});

    sqlx::query(
        "INSERT INTO pipelinejob
             (run_id, pipeline_mode, stage, dedupe_key, payload, state, delivery_attempts)
         VALUES ($1, 'queue', 'report', $2, $3, 'queued', 0)
         ON CONFLICT (stage, dedupe_key) DO UPDATE SET
             payload = EXCLUDED.payload,
             state = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN 'queued'
                 ELSE pipelinejob.state
             END,
             delivery_attempts = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN 0
                 ELSE pipelinejob.delivery_attempts
             END,
             cancel_requested_at = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN NULL
                 ELSE pipelinejob.cancel_requested_at
             END,
             claim_token = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN NULL
                 ELSE pipelinejob.claim_token
             END,
             lease_until = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN NULL
                 ELSE pipelinejob.lease_until
             END,
             claimed_by = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN ''
                 ELSE pipelinejob.claimed_by
             END,
             available_at = CASE
                 WHEN pipelinejob.state IN ('done', 'dead', 'cancelled') THEN now()
                 ELSE pipelinejob.available_at
             END,
             updated_at = now()",
    )
    .bind(run_id)
    .bind(report_dedupe_key(run_id))
    .bind(payload)
    .execute(&mut **transaction)
    .await?;

    Ok(())
}

/// Finalize a run whose discovery phase is terminal and has no scan/filter
/// work pending.
///
/// Repeated calls after finalization are idempotent: they return `true` without
/// bumping the revision again.
///
/// # Errors
///
/// Returns [`StoreError`] when the run is missing or a database query fails.
pub async fn finalize(
    transaction: &mut Transaction<'_, Postgres>,
    run_id: &str,
    discovery_state: &str,
    scan_filter_pending: i64,
) -> StoreResult<bool> {
    if scan_filter_pending < 0 {
        return Err(StoreError::Invalid(format!(
            "scan_filter_pending must be non-negative, got {scan_filter_pending}"
        )));
    }
    if scan_filter_pending > 0 {
        return Ok(false);
    }
    let finalized_reason = match discovery_state {
        "done" => DISCOVERY_DONE_REASON,
        "dead" => DISCOVERY_DEAD_REASON,
        _ => return Ok(false),
    };

    let run_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM scanrun WHERE id = $1)")
            .bind(run_id)
            .fetch_one(&mut **transaction)
            .await?;
    if !run_exists {
        return Err(StoreError::Invalid(format!(
            "scan run {run_id} does not exist"
        )));
    }

    // Lock order: run_metrics first, then scanrun. Stage writes update metrics
    // before calling bump_revision (which locks scanrun); matching that order
    // here avoids a deadlock inversion.
    sqlx::query(
        "INSERT INTO run_metrics (run_id)
         VALUES ($1)
         ON CONFLICT (run_id) DO NOTHING",
    )
    .bind(run_id)
    .execute(&mut **transaction)
    .await?;
    let already_finalized: bool =
        sqlx::query_scalar("SELECT finalized FROM run_metrics WHERE run_id = $1 FOR UPDATE")
            .bind(run_id)
            .fetch_one(&mut **transaction)
            .await?;

    if sqlx::query_scalar::<_, i64>("SELECT report_revision FROM scanrun WHERE id = $1 FOR UPDATE")
        .bind(run_id)
        .fetch_optional(&mut **transaction)
        .await?
        .is_none()
    {
        return Err(StoreError::Invalid(format!(
            "scan run {run_id} does not exist"
        )));
    }

    if already_finalized {
        ensure_job(transaction, run_id).await?;
        return Ok(true);
    }

    sqlx::query(
        "UPDATE run_metrics
         SET finalized = true,
             finalized_reason = $2,
             updated_at = now()
         WHERE run_id = $1",
    )
    .bind(run_id)
    .bind(finalized_reason)
    .execute(&mut **transaction)
    .await?;
    bump_revision(transaction, run_id).await?;

    Ok(true)
}

/// Whether the Phase 1 report worker may generate a run report.
///
/// This uses the persisted finalizer state plus pending scan/filter jobs. Report
/// jobs do not count, and discovery-state enforcement belongs to [`finalize`].
///
/// # Errors
///
/// Returns [`StoreError`] when the query fails.
pub async fn can_generate(pool: &PgPool, run_id: &str) -> StoreResult<bool> {
    let can_generate = sqlx::query_scalar::<_, bool>(
        "SELECT COALESCE(
                    (SELECT finalized FROM run_metrics WHERE run_id = $1),
                    false
                )
                AND NOT EXISTS (
                    SELECT 1
                    FROM pipelinejob
                    WHERE run_id = $1
                      AND stage IN ('scan', 'filter')
                      AND state IN ('queued', 'claimed')
                )",
    )
    .bind(run_id)
    .fetch_one(pool)
    .await?;
    Ok(can_generate)
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use chrono::{DateTime, Utc};
    use serde_json::{Value, json};
    use sqlx::{PgPool, Row};
    use uuid::Uuid;

    use super::{bump_revision, can_generate, ensure_job, finalize};
    use crate::db::Db;
    use crate::store::StoreError;

    struct ReportJob {
        state: String,
        delivery_attempts: i32,
        payload: Value,
        claim_token: Option<Uuid>,
        lease_epoch: i64,
        lease_until: Option<DateTime<Utc>>,
    }

    async fn test_pool() -> Option<PgPool> {
        let Ok(url) = std::env::var("AKC_TEST_DATABASE_URL") else {
            let _ = writeln!(
                std::io::stderr(),
                "SKIP: AKC_TEST_DATABASE_URL is not set; report pipeline tests were not run."
            );
            return None;
        };
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        Some(db.pool().clone())
    }

    fn unique_run_id() -> String {
        format!("task5-report-{}", Uuid::new_v4())
    }

    async fn create_run(pool: &PgPool, run_id: &str, status: &str) {
        sqlx::query("INSERT INTO scanrun (id, status) VALUES ($1, $2)")
            .bind(run_id)
            .bind(status)
            .execute(pool)
            .await
            .expect("insert scanrun");
    }

    async fn create_run_with_report_job(pool: &PgPool, run_id: &str, status: &str) {
        create_run(pool, run_id, status).await;
        let mut transaction = pool.begin().await.expect("begin ensure_job");
        ensure_job(&mut transaction, run_id)
            .await
            .expect("ensure report job");
        transaction.commit().await.expect("commit ensure_job");
    }

    async fn load_report_job(pool: &PgPool, run_id: &str) -> Option<ReportJob> {
        let row = sqlx::query(
            "SELECT state, delivery_attempts, payload, claim_token, lease_epoch, lease_until
             FROM pipelinejob
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(format!("report:{run_id}"))
        .fetch_optional(pool)
        .await
        .expect("load report job")?;
        Some(ReportJob {
            state: row.try_get("state").expect("report job state"),
            delivery_attempts: row
                .try_get("delivery_attempts")
                .expect("report job delivery_attempts"),
            payload: row.try_get("payload").expect("report job payload"),
            claim_token: row.try_get("claim_token").expect("report job claim_token"),
            lease_epoch: row.try_get("lease_epoch").expect("report job lease_epoch"),
            lease_until: row.try_get("lease_until").expect("report job lease_until"),
        })
    }

    async fn run_revision(pool: &PgPool, run_id: &str) -> (i64, bool) {
        sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
            .bind(run_id)
            .fetch_one(pool)
            .await
            .expect("load scanrun revision")
    }

    async fn metrics(pool: &PgPool, run_id: &str) -> Option<(bool, String)> {
        sqlx::query_as("SELECT finalized, finalized_reason FROM run_metrics WHERE run_id = $1")
            .bind(run_id)
            .fetch_optional(pool)
            .await
            .expect("load run metrics")
    }

    async fn insert_job(pool: &PgPool, run_id: &str, stage: &str, dedupe_key: &str, state: &str) {
        sqlx::query(
            "INSERT INTO pipelinejob
                 (run_id, pipeline_mode, stage, dedupe_key, payload, state)
             VALUES ($1, 'queue', $2, $3, '{\"revision\": 0}'::jsonb, $4)",
        )
        .bind(run_id)
        .bind(stage)
        .bind(dedupe_key)
        .bind(state)
        .execute(pool)
        .await
        .expect("insert pipeline job");
    }

    async fn cleanup(pool: &PgPool, run_id: &str) {
        sqlx::query("DELETE FROM pipelinejob WHERE run_id = $1")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete pipeline jobs");
        sqlx::query("DELETE FROM run_metrics WHERE run_id = $1")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete run metrics");
        sqlx::query("DELETE FROM scanrun WHERE id = $1")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete scanrun");
    }

    #[tokio::test]
    async fn ensure_job_is_single_and_zero_finding_run_can_generate() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run(&pool, &run_id, "completed").await;

        let mut transaction = pool.begin().await.expect("begin ensure_job");
        ensure_job(&mut transaction, &run_id)
            .await
            .expect("create report job");
        ensure_job(&mut transaction, &run_id)
            .await
            .expect("ensure report job is idempotent");
        transaction.commit().await.expect("commit ensure_job");

        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pipelinejob
             WHERE run_id = $1 AND stage = 'report' AND dedupe_key = $2",
        )
        .bind(&run_id)
        .bind(format!("report:{run_id}"))
        .fetch_one(&pool)
        .await
        .expect("count report jobs");
        assert_eq!(count, 1);

        let row = sqlx::query(
            "SELECT stage, pipeline_mode, dedupe_key, state, payload
             FROM pipelinejob WHERE run_id = $1",
        )
        .bind(&run_id)
        .fetch_one(&pool)
        .await
        .expect("load created report job");
        assert_eq!(row.try_get::<String, _>("stage").expect("stage"), "report");
        assert_eq!(
            row.try_get::<String, _>("pipeline_mode")
                .expect("pipeline_mode"),
            "queue"
        );
        assert_eq!(
            row.try_get::<String, _>("dedupe_key").expect("dedupe_key"),
            format!("report:{run_id}")
        );
        assert_eq!(row.try_get::<String, _>("state").expect("state"), "queued");
        assert_eq!(
            row.try_get::<Value, _>("payload").expect("payload"),
            json!({"revision": 0})
        );
        assert!(metrics(&pool, &run_id).await.is_none());

        let mut transaction = pool.begin().await.expect("begin finalize");
        let finalized = finalize(&mut transaction, &run_id, "done", 0)
            .await
            .expect("finalize zero-finding run");
        assert!(finalized);
        transaction.commit().await.expect("commit finalize");

        assert_eq!(
            metrics(&pool, &run_id).await,
            Some((true, "discovery_done".to_owned()))
        );
        assert_eq!(run_revision(&pool, &run_id).await, (1, true));
        assert!(
            can_generate(&pool, &run_id)
                .await
                .expect("report gate for zero-finding run"),
            "the queued report job itself must not block generation"
        );

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn finalize_rejects_queued_and_running_discovery() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "running").await;

        for discovery_state in ["queued", "running"] {
            let mut transaction = pool.begin().await.expect("begin finalize");
            let finalized = finalize(&mut transaction, &run_id, discovery_state, 0)
                .await
                .expect("reject pending discovery");
            assert!(!finalized, "{discovery_state} discovery must stay pending");
            transaction.commit().await.expect("commit finalize");
        }

        assert!(metrics(&pool, &run_id).await.is_none());
        assert_eq!(run_revision(&pool, &run_id).await, (0, false));
        assert_eq!(
            load_report_job(&pool, &run_id)
                .await
                .expect("report job")
                .payload,
            json!({"revision": 0})
        );

        let mut transaction = pool.begin().await.expect("begin finalize");
        assert!(
            finalize(&mut transaction, &run_id, "done", 0)
                .await
                .expect("finalize done discovery")
        );
        transaction.commit().await.expect("commit finalize");
        assert_eq!(
            metrics(&pool, &run_id).await,
            Some((true, "discovery_done".to_owned()))
        );

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn finalize_dead_sets_reason_and_is_idempotent() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "failed").await;

        let mut transaction = pool.begin().await.expect("begin finalize");
        assert!(
            finalize(&mut transaction, &run_id, "dead", 0)
                .await
                .expect("finalize dead discovery")
        );
        transaction.commit().await.expect("commit finalize");
        assert_eq!(
            metrics(&pool, &run_id).await,
            Some((true, "discovery_dead".to_owned()))
        );
        assert_eq!(run_revision(&pool, &run_id).await, (1, true));

        let mut transaction = pool.begin().await.expect("begin repeat finalize");
        assert!(
            finalize(&mut transaction, &run_id, "dead", 0)
                .await
                .expect("repeat dead finalize")
        );
        transaction.commit().await.expect("commit repeat finalize");
        assert_eq!(
            run_revision(&pool, &run_id).await,
            (1, true),
            "repeated finalize must not bump the report revision"
        );
        assert_eq!(
            load_report_job(&pool, &run_id)
                .await
                .expect("report job")
                .payload,
            json!({"revision": 1})
        );

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn bump_revision_rearms_terminal_jobs_and_keeps_queued_jobs_queued() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "completed").await;
        let dedupe_key = format!("report:{run_id}");

        for (index, terminal_state) in ["done", "dead", "cancelled"].into_iter().enumerate() {
            sqlx::query(
                "UPDATE pipelinejob
                 SET state = $2, delivery_attempts = 4, failure_attempts = 2,
                     claim_token = gen_random_uuid(), lease_epoch = 9,
                     lease_until = now() + interval '5 minutes',
                     claimed_by = 'test-worker'
                 WHERE stage = 'report' AND dedupe_key = $1",
            )
            .bind(&dedupe_key)
            .bind(terminal_state)
            .execute(&pool)
            .await
            .expect("mark report job terminal");

            let mut transaction = pool.begin().await.expect("begin bump_revision");
            bump_revision(&mut transaction, &run_id)
                .await
                .expect("bump revision after terminal report");
            transaction.commit().await.expect("commit bump_revision");

            let expected_revision = i64::try_from(index + 1).expect("small revision");
            assert_eq!(
                run_revision(&pool, &run_id).await,
                (expected_revision, true)
            );
            let job = load_report_job(&pool, &run_id)
                .await
                .expect("report job after bump");
            assert_eq!(job.state, "queued", "{terminal_state} must re-arm");
            assert_eq!(job.delivery_attempts, 0);
            assert_eq!(job.payload, json!({"revision": expected_revision}));
            assert!(
                job.claim_token.is_none(),
                "a re-armed terminal report job must release its stale claim"
            );
        }

        sqlx::query(
            "UPDATE pipelinejob
             SET state = 'queued', delivery_attempts = 4, failure_attempts = 0,
                 claim_token = NULL, lease_until = NULL, claimed_by = ''
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .execute(&pool)
        .await
        .expect("mark report job queued");

        let mut transaction = pool.begin().await.expect("begin bump_revision");
        bump_revision(&mut transaction, &run_id)
            .await
            .expect("bump revision after queued report");
        transaction.commit().await.expect("commit bump_revision");

        let job = load_report_job(&pool, &run_id)
            .await
            .expect("queued report job after bump");
        assert_eq!(job.state, "queued");
        assert_eq!(job.delivery_attempts, 4);
        assert_eq!(job.payload, json!({"revision": 4}));

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn bump_revision_is_claim_safe_for_a_claimed_report_job() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "completed").await;
        let dedupe_key = format!("report:{run_id}");
        let claim_token = Uuid::new_v4();

        sqlx::query(
            "UPDATE pipelinejob
             SET state = 'claimed', delivery_attempts = 2, claim_token = $2,
                 lease_epoch = 7, lease_until = now() + interval '30 minutes',
                 claimed_by = 'report-worker'
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .bind(claim_token)
        .execute(&pool)
        .await
        .expect("claim report job");
        let before = load_report_job(&pool, &run_id)
            .await
            .expect("claimed report job");

        let mut transaction = pool.begin().await.expect("begin bump_revision");
        bump_revision(&mut transaction, &run_id)
            .await
            .expect("bump claimed report revision");
        transaction.commit().await.expect("commit bump_revision");

        let after = load_report_job(&pool, &run_id)
            .await
            .expect("claimed report job after bump");
        assert_eq!(run_revision(&pool, &run_id).await, (1, true));
        assert_eq!(after.state, "claimed");
        assert_eq!(after.delivery_attempts, 2);
        assert_eq!(after.payload, json!({"revision": 1}));
        assert_eq!(after.claim_token, Some(claim_token));
        assert_eq!(after.lease_epoch, before.lease_epoch);
        assert_eq!(after.lease_until, before.lease_until);

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn bump_revision_upserts_a_missing_report_job() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run(&pool, &run_id, "running").await;

        let mut transaction = pool.begin().await.expect("begin bump_revision");
        bump_revision(&mut transaction, &run_id)
            .await
            .expect("upsert report job while bumping");
        transaction.commit().await.expect("commit bump_revision");

        assert_eq!(run_revision(&pool, &run_id).await, (1, true));
        let job = load_report_job(&pool, &run_id)
            .await
            .expect("upserted report job");
        assert_eq!(job.state, "queued");
        assert_eq!(job.delivery_attempts, 0);
        assert_eq!(job.payload, json!({"revision": 1}));

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn bump_revision_clears_cancel_requested_at_when_rearming_a_cancelled_job() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "stopped").await;
        let dedupe_key = format!("report:{run_id}");

        sqlx::query(
            "UPDATE pipelinejob
             SET state = 'cancelled', delivery_attempts = 4,
                 cancel_requested_at = now()
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .execute(&pool)
        .await
        .expect("cancel report job");
        let cancelled_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT cancel_requested_at FROM pipelinejob
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .fetch_one(&pool)
        .await
        .expect("load cancellation timestamp");
        assert!(cancelled_at.is_some());

        let mut transaction = pool.begin().await.expect("begin bump_revision");
        bump_revision(&mut transaction, &run_id)
            .await
            .expect("re-arm cancelled report job");
        transaction.commit().await.expect("commit bump_revision");

        let rearmed_at: Option<DateTime<Utc>> = sqlx::query_scalar(
            "SELECT cancel_requested_at FROM pipelinejob
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .fetch_one(&pool)
        .await
        .expect("load re-armed cancellation timestamp");
        assert_eq!(rearmed_at, None);
        let job = load_report_job(&pool, &run_id)
            .await
            .expect("re-armed report job");
        assert_eq!(job.state, "queued");
        assert_eq!(job.delivery_attempts, 0);

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn finalize_rejects_negative_scan_filter_pending() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "completed").await;

        let mut transaction = pool.begin().await.expect("begin finalize");
        let error = finalize(&mut transaction, &run_id, "done", -1)
            .await
            .expect_err("negative pending must be rejected");
        assert!(matches!(error, StoreError::Invalid(_)));
        transaction.rollback().await.expect("rollback finalize");

        assert!(metrics(&pool, &run_id).await.is_none());
        assert_eq!(run_revision(&pool, &run_id).await, (0, false));

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn scan_filter_pending_blocks_generation_but_report_jobs_do_not() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "completed").await;

        let mut transaction = pool.begin().await.expect("begin finalize");
        assert!(
            !finalize(&mut transaction, &run_id, "done", 1)
                .await
                .expect("reject pending scan/filter work")
        );
        transaction.commit().await.expect("commit finalize");
        assert!(metrics(&pool, &run_id).await.is_none());
        assert_eq!(run_revision(&pool, &run_id).await, (0, false));

        insert_job(
            &pool,
            &run_id,
            "scan",
            &format!("scan:{run_id}:pending"),
            "queued",
        )
        .await;
        insert_job(
            &pool,
            &run_id,
            "filter",
            &format!("filter:{run_id}:pending"),
            "claimed",
        )
        .await;

        let mut transaction = pool.begin().await.expect("begin finalize");
        assert!(
            finalize(&mut transaction, &run_id, "done", 0)
                .await
                .expect("finalize after pending count reaches zero")
        );
        transaction.commit().await.expect("commit finalize");
        assert!(
            !can_generate(&pool, &run_id)
                .await
                .expect("scan/filter gate"),
            "queued scan and claimed filter jobs must block generation"
        );

        sqlx::query(
            "UPDATE pipelinejob SET state = 'done'
             WHERE run_id = $1 AND stage = 'scan'",
        )
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("finish scan job");
        assert!(
            !can_generate(&pool, &run_id)
                .await
                .expect("scan/filter gate after scan"),
            "a claimed filter job must continue to block generation"
        );

        sqlx::query(
            "UPDATE pipelinejob SET state = 'done'
             WHERE run_id = $1 AND stage = 'filter'",
        )
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("finish filter job");
        assert!(
            can_generate(&pool, &run_id)
                .await
                .expect("scan/filter gate after filter"),
            "the queued report job must not count as scan/filter pending work"
        );

        cleanup(&pool, &run_id).await;
    }

    #[tokio::test]
    async fn defer_does_not_increase_delivery_attempts() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let run_id = unique_run_id();
        create_run_with_report_job(&pool, &run_id, "completed").await;
        let dedupe_key = format!("report:{run_id}");

        let mut transaction = pool.begin().await.expect("begin finalize");
        assert!(
            finalize(&mut transaction, &run_id, "done", 0)
                .await
                .expect("finalize run before defer test")
        );
        transaction.commit().await.expect("commit finalize");

        insert_job(
            &pool,
            &run_id,
            "scan",
            &format!("scan:{run_id}:defer"),
            "queued",
        )
        .await;
        sqlx::query(
            "UPDATE pipelinejob
             SET state = 'claimed', delivery_attempts = 2,
                 claim_token = gen_random_uuid(), lease_epoch = 1,
                 lease_until = now() + interval '5 minutes',
                 claimed_by = 'report-worker'
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .execute(&pool)
        .await
        .expect("claim report job for defer");
        assert!(
            !can_generate(&pool, &run_id)
                .await
                .expect("report worker gate"),
            "a queued scan job must defer report generation"
        );

        sqlx::query(
            "UPDATE pipelinejob
             SET state = 'queued',
                 delivery_attempts = GREATEST(delivery_attempts - 1, 0),
                 claim_token = NULL, lease_until = NULL, claimed_by = '',
                 available_at = now() + interval '5 seconds',
                 updated_at = now()
             WHERE stage = 'report' AND dedupe_key = $1",
        )
        .bind(&dedupe_key)
        .execute(&pool)
        .await
        .expect("defer report job");

        let deferred = load_report_job(&pool, &run_id)
            .await
            .expect("deferred report job");
        assert_eq!(deferred.state, "queued");
        assert_eq!(deferred.delivery_attempts, 1);
        assert!(
            deferred.delivery_attempts < 2,
            "defer must not increase delivery_attempts"
        );
        assert!(
            !can_generate(&pool, &run_id)
                .await
                .expect("report gate after defer"),
            "defer does not make scan/filter work complete"
        );

        sqlx::query(
            "UPDATE pipelinejob SET state = 'done'
             WHERE run_id = $1 AND stage = 'scan'",
        )
        .bind(&run_id)
        .execute(&pool)
        .await
        .expect("finish scan job");
        assert!(
            can_generate(&pool, &run_id)
                .await
                .expect("report gate after scan completes")
        );

        cleanup(&pool, &run_id).await;
    }
}
