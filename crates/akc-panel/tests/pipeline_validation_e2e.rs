//! PostgreSQL end-to-end coverage for the Phase 0/1 validation worker.
//!
//! Run against a disposable database with one test thread:
//!
//! ```text
//! cargo test -p akc-panel --test pipeline_validation_e2e -- --test-threads=1
//! ```

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use akc_panel::app::{AppState, PanelConfig};
use akc_panel::db::Db;
use akc_panel::pipeline::validation::{ValidationInput, enqueue_member};
use akc_panel::pipeline::validation_worker::{
    ClaimedGroup, GroupOutcome, claim_groups, process_claimed_group,
};
use akc_verify::probes::{Headers, HttpRequest, HttpResponse, Transport, TransportError};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

const SECRET: &str = "task8-pipeline-e2e-session-secret";
const RAW_KEY: &str = "sk-task8-synthetic-not-a-live-key";
const PROVIDER: &str = "openai";
const ROUTE_OPTIONS_HASH: &str = "task8-route-options";
const ROUTE_CONTEXT_HASH: &str = "task8-route-context";
const TEST_NAMESPACE: &str = "task8-%";
const LEASE: Duration = Duration::from_secs(60);
const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);

static TEST_LOCK: Mutex<()> = Mutex::const_new(());

struct CountingTransport {
    calls: AtomicUsize,
}

impl CountingTransport {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Transport for CountingTransport {
    fn execute(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(HttpResponse {
            status: 200,
            headers: Headers::new(),
            body: br#"{"data":[{"id":"gpt-4o-mini"}]}"#.to_vec(),
        })
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    pool: PgPool,
    transport: Arc<CountingTransport>,
}

fn test_database_url() -> Option<String> {
    match std::env::var("AKC_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                b"SKIP: AKC_TEST_DATABASE_URL is not set; validation E2E was not run.\n",
            );
            None
        }
    }
}

async fn fixture() -> Option<Fixture> {
    let url = test_database_url()?;
    let db = Db::connect(&url)
        .await
        .expect("connect to AKC_TEST_DATABASE_URL");
    db.migrate().await.expect("apply panel migrations");
    reset_task8_rows(db.pool()).await;
    let directory = tempfile::tempdir().expect("tempdir");
    let config = PanelConfig::new(
        directory.path().join("runs"),
        directory.path().join("state"),
        SECRET,
    );
    let transport = Arc::new(CountingTransport::new());
    let state = AppState::postgres(config, db.clone()).with_transport(transport.clone());
    Some(Fixture {
        _dir: directory,
        state,
        pool: db.pool().clone(),
        transport,
    })
}

fn unique(label: &str) -> String {
    format!("task8-{label}-{}", Uuid::new_v4().simple())
}

async fn seed_run(pool: &PgPool, run_id: &str) {
    sqlx::query(
        "INSERT INTO scanrun (id, status, pipeline_mode)
         VALUES ($1, 'running', 'queue')",
    )
    .bind(run_id)
    .execute(pool)
    .await
    .expect("insert scanrun");
}

async fn insert_finding_and_enqueue(
    fixture: &Fixture,
    run_id: &str,
    fingerprint: &str,
    ordinal: i32,
) -> (i64, i64) {
    let encrypted_key = fixture.state.sealer.seal(RAW_KEY);
    let encrypted_context = fixture.state.sealer.seal("task8 synthetic source context");
    let mut transaction = fixture.pool.begin().await.expect("begin find+enqueue");
    let finding_id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO finding
             (run_id, repo, path, line, scope, fingerprint, provider, status,
              candidate_class, key_verdict, confidence, raw_key_encrypted,
              line_text_encrypted, reasons_json, is_canary)
         VALUES ($1, 'task8/repo', $2, $3, 'head', $4, $5, 'UNVERIFIED',
                 'CANDIDATE', 'FORMAT_VALID', 0.9, $6, $7, '[]'::jsonb, false)
         RETURNING id",
    )
    .bind(run_id)
    .bind(format!("src/task8-{ordinal}.rs"))
    .bind(ordinal)
    .bind(fingerprint)
    .bind(PROVIDER)
    .bind(encrypted_key)
    .bind(encrypted_context)
    .fetch_one(&mut *transaction)
    .await
    .expect("insert finding");
    let input = ValidationInput {
        run_id: run_id.to_owned(),
        finding_id,
        provider: PROVIDER.to_owned(),
        fingerprint: fingerprint.to_owned(),
        route_options_hash: ROUTE_OPTIONS_HASH.to_owned(),
        route_context_hash: ROUTE_CONTEXT_HASH.to_owned(),
        confidence: 0.9,
        reasons: Vec::new(),
        is_canary: false,
        status: "UNVERIFIED".to_owned(),
        candidate_class: "CANDIDATE".to_owned(),
        key_verdict: "FORMAT_VALID".to_owned(),
    };
    let group_id = enqueue_member(&mut transaction, &input, 0.5)
        .await
        .expect("enqueue finding")
        .expect("eligible finding joins a group");
    transaction.commit().await.expect("commit find+enqueue");
    (finding_id, group_id)
}

async fn claim_target(pool: &PgPool, group_id: i64, worker: &str, lease: Duration) -> ClaimedGroup {
    let mut claimed = claim_groups(pool, worker, 1, lease)
        .await
        .expect("claim validation group");
    assert_eq!(claimed.len(), 1, "expected exactly one runnable group");
    let claimed = claimed.pop().expect("claimed group");
    assert_eq!(
        claimed.id, group_id,
        "the dedicated test database contained another runnable group"
    );
    claimed
}

async fn reset_task8_rows(pool: &PgPool) {
    let mut transaction = pool.begin().await.expect("begin task8 fixture reset");
    let group_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT group_id
         FROM validationmember
         WHERE run_id LIKE $1
         ORDER BY group_id",
    )
    .bind(TEST_NAMESPACE)
    .fetch_all(&mut *transaction)
    .await
    .expect("find task8 groups to reset");
    for statement in [
        "DELETE FROM eventoutbox WHERE run_id LIKE $1",
        "DELETE FROM pipelinejob WHERE run_id LIKE $1",
        "DELETE FROM validationrecord WHERE run_id LIKE $1",
    ] {
        sqlx::query(statement)
            .bind(TEST_NAMESPACE)
            .execute(&mut *transaction)
            .await
            .expect("reset task8 child rows");
    }
    if !group_ids.is_empty() {
        sqlx::query("DELETE FROM manualrequest WHERE group_id = ANY($1)")
            .bind(&group_ids)
            .execute(&mut *transaction)
            .await
            .expect("reset task8 manual requests");
        sqlx::query("DELETE FROM validationmember WHERE group_id = ANY($1)")
            .bind(&group_ids)
            .execute(&mut *transaction)
            .await
            .expect("reset task8 validation members");
        sqlx::query("DELETE FROM validationgroup WHERE id = ANY($1)")
            .bind(&group_ids)
            .execute(&mut *transaction)
            .await
            .expect("reset task8 validation groups");
    }
    for statement in [
        "DELETE FROM finding WHERE run_id LIKE $1",
        "DELETE FROM scanrun WHERE id LIKE $1",
    ] {
        sqlx::query(statement)
            .bind(TEST_NAMESPACE)
            .execute(&mut *transaction)
            .await
            .expect("reset task8 run rows");
    }
    transaction
        .commit()
        .await
        .expect("commit task8 fixture reset");
}

async fn cleanup_run(pool: &PgPool, run_id: &str, group_id: i64) {
    for statement in [
        "DELETE FROM eventoutbox WHERE run_id = $1",
        "DELETE FROM pipelinejob WHERE run_id = $1",
        "DELETE FROM validationrecord WHERE run_id = $1",
    ] {
        sqlx::query(statement)
            .bind(run_id)
            .execute(pool)
            .await
            .expect("delete validation E2E child rows");
    }
    sqlx::query("DELETE FROM manualrequest WHERE group_id = $1")
        .bind(group_id)
        .execute(pool)
        .await
        .expect("delete validation manual requests");
    sqlx::query("DELETE FROM validationgroup WHERE id = $1")
        .bind(group_id)
        .execute(pool)
        .await
        .expect("delete validation group");
    sqlx::query("DELETE FROM finding WHERE run_id = $1")
        .bind(run_id)
        .execute(pool)
        .await
        .expect("delete validation E2E findings");
    sqlx::query("DELETE FROM scanrun WHERE id = $1")
        .bind(run_id)
        .execute(pool)
        .await
        .expect("delete validation E2E run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_claim_is_fenced_and_reclaimer_writes_one_group_result() {
    let _serial = TEST_LOCK.lock().await;
    let Some(fixture) = fixture().await else {
        return;
    };
    let run_id = unique("reclaim-run");
    let fingerprint = unique("reclaim-fingerprint");
    seed_run(&fixture.pool, &run_id).await;

    let mut group_ids = BTreeSet::new();
    for ordinal in 0_i32..100 {
        let (_, group_id) =
            insert_finding_and_enqueue(&fixture, &run_id, &fingerprint, ordinal).await;
        group_ids.insert(group_id);
    }
    assert_eq!(
        group_ids.len(),
        1,
        "100 findings must share one active group"
    );
    let group_id = *group_ids.iter().next().expect("one group");

    let (state, member_revision, generation): (String, i64, i64) = sqlx::query_as(
        "SELECT state, member_revision, generation
         FROM validationgroup WHERE id = $1",
    )
    .bind(group_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("read validation group");
    assert_eq!(state, "queued");
    assert_eq!(member_revision, 100);
    let active_groups: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM validationgroup
         WHERE fingerprint = $1 AND state IN ('queued', 'claimed')",
    )
    .bind(&fingerprint)
    .fetch_one(&fixture.pool)
    .await
    .expect("count active groups");
    let members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE group_id = $1")
            .bind(group_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("count members");
    assert_eq!(active_groups, 1);
    assert_eq!(members, 100);

    let worker_a = unique("worker-a");
    let first = claim_target(
        &fixture.pool,
        group_id,
        &worker_a,
        Duration::from_millis(100),
    )
    .await;
    let expired = sqlx::query(
        "UPDATE validationgroup
         SET lease_until = now() - interval '1 second'
         WHERE id = $1 AND claim_token = $2 AND lease_epoch = $3",
    )
    .bind(group_id)
    .bind(first.claim_token)
    .bind(first.lease_epoch)
    .execute(&fixture.pool)
    .await
    .expect("force claim expiry");
    assert_eq!(expired.rows_affected(), 1);

    let worker_b = unique("worker-b");
    let second = claim_target(&fixture.pool, group_id, &worker_b, LEASE).await;
    assert_ne!(first.claim_token, second.claim_token);
    assert_eq!(second.lease_epoch, first.lease_epoch + 1);
    assert_eq!(second.generation, generation);
    let reclaimed: (String, i32, String) = sqlx::query_as(
        "SELECT state, delivery_attempts, claimed_by
         FROM validationgroup WHERE id = $1",
    )
    .bind(group_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("read reclaimed group");
    assert_eq!(reclaimed, ("claimed".to_owned(), 2, worker_b.clone()));

    let stale = tokio::time::timeout(
        Duration::from_secs(5),
        process_claimed_group(&fixture.state, first),
    )
    .await
    .expect("stale worker must stop promptly")
    .expect("stale worker result");
    assert_eq!(stale, GroupOutcome::Stale);
    assert_eq!(
        fixture.transport.calls(),
        0,
        "a fenced stale worker must not issue a probe"
    );

    let records_after_stale: i64 =
        sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("count records after stale worker");
    let members_queued: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM validationmember
         WHERE group_id = $1 AND state = 'queued'",
    )
    .bind(group_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("count queued members after stale worker");
    let promoted_after_stale: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM finding
         WHERE run_id = $1 AND validation_status <> ''",
    )
    .bind(&run_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("count finding promotions after stale worker");
    let outbox_after_stale: i64 =
        sqlx::query_scalar("SELECT count(*) FROM eventoutbox WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("count outbox rows after stale worker");
    let report_jobs_after_stale: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pipelinejob WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("count report jobs after stale worker");
    let report_after_stale: (i64, bool) =
        sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("read report state after stale worker");
    assert_eq!(records_after_stale, 0);
    assert_eq!(members_queued, 100);
    assert_eq!(promoted_after_stale, 0);
    assert_eq!(outbox_after_stale, 0);
    assert_eq!(report_jobs_after_stale, 0);
    assert_eq!(report_after_stale, (0, false));
    let still_reclaimed: (String, bool, i32) = sqlx::query_as(
        "SELECT state, claim_token = $2, delivery_attempts
         FROM validationgroup WHERE id = $1",
    )
    .bind(group_id)
    .bind(second.claim_token)
    .fetch_one(&fixture.pool)
    .await
    .expect("re-read group after stale worker");
    assert_eq!(still_reclaimed.0, "claimed");
    assert!(
        still_reclaimed.1,
        "worker A must not clear worker B's token"
    );
    assert_eq!(still_reclaimed.2, 2);

    let outcome = tokio::time::timeout(
        PROCESS_TIMEOUT,
        process_claimed_group(&fixture.state, second),
    )
    .await
    .expect("reclaimer must finish before the test timeout")
    .expect("reclaimer result");
    assert_eq!(
        outcome,
        GroupOutcome::Completed {
            written: 100,
            cancelled: 0
        }
    );
    // Stale A's zero-call assertion above is the deterministic check. Once B
    // has sent a probe, network exactly-once is out of scope; assert only that
    // one logical group result is applied.
    assert!(
        fixture.transport.calls() >= 1,
        "the reclaimer must issue at least one probe"
    );

    let finished: (String, Option<Uuid>, bool, i32) = sqlx::query_as(
        "SELECT state, claim_token, lease_until IS NOT NULL, delivery_attempts
         FROM validationgroup WHERE id = $1",
    )
    .bind(group_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("read finished group");
    assert_eq!(finished.0, "done");
    assert_eq!(finished.1, None);
    assert!(!finished.2, "a finished group must clear its lease");
    assert_eq!(finished.3, 2);

    let done_groups: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT g.id)
         FROM validationgroup g
         JOIN validationmember m ON m.group_id = g.id
         WHERE m.run_id = $1 AND g.state = 'done'",
    )
    .bind(&run_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("count done groups for the run");
    assert_eq!(done_groups, 1, "one group result must be applied once");
    let total_records: i64 =
        sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("count all records for the run");
    assert_eq!(total_records, 100);
    let records_at_generation: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM validationrecord
         WHERE run_id = $1 AND applied_generation = $2",
    )
    .bind(&run_id)
    .bind(generation)
    .fetch_one(&fixture.pool)
    .await
    .expect("count records at the group generation");
    assert_eq!(records_at_generation, 100);
    let done_members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM validationmember
         WHERE group_id = $1
           AND state = 'done'
           AND applied_generation = $2",
    )
    .bind(group_id)
    .bind(generation)
    .fetch_one(&fixture.pool)
    .await
    .expect("count done members");
    assert_eq!(done_members, 100);

    let report: (i64, bool) =
        sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("read finished report state");
    assert_eq!(report, (1, true));
    let report_job: (String, Value, i32) = sqlx::query_as(
        "SELECT state, payload, delivery_attempts
         FROM pipelinejob
         WHERE run_id = $1 AND stage = 'report' AND dedupe_key = $2",
    )
    .bind(&run_id)
    .bind(format!("report:{run_id}"))
    .fetch_one(&fixture.pool)
    .await
    .expect("read queued report job");
    assert_eq!(report_job.0, "queued");
    assert_eq!(report_job.1, json!({"revision": 1}));
    assert_eq!(report_job.2, 0);
    let report_jobs: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pipelinejob WHERE run_id = $1 AND stage = 'report'",
    )
    .bind(&run_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("count report jobs");
    assert_eq!(report_jobs, 1);

    cleanup_run(&fixture.pool, &run_id, group_id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleted_run_cancels_claimed_group_without_records_or_report_bump() {
    let _serial = TEST_LOCK.lock().await;
    let Some(fixture) = fixture().await else {
        return;
    };
    let run_id = unique("deleted-run");
    let fingerprint = unique("deleted-fingerprint");
    seed_run(&fixture.pool, &run_id).await;
    let (finding_id, group_id) =
        insert_finding_and_enqueue(&fixture, &run_id, &fingerprint, 1).await;

    let claimed = claim_target(&fixture.pool, group_id, &unique("deleted-worker"), LEASE).await;
    sqlx::query(
        "UPDATE scanrun
         SET status = 'deleted', deleted_at = now()
         WHERE id = $1",
    )
    .bind(&run_id)
    .execute(&fixture.pool)
    .await
    .expect("soft-delete the claimed run");

    let outcome = tokio::time::timeout(
        PROCESS_TIMEOUT,
        process_claimed_group(&fixture.state, claimed),
    )
    .await
    .expect("deleted group must finish before the test timeout")
    .expect("deleted group result");
    assert_eq!(outcome, GroupOutcome::Cancelled);
    assert_eq!(
        fixture.transport.calls(),
        0,
        "a deleted run must be cancelled before probing"
    );

    let records: i64 =
        sqlx::query_scalar("SELECT count(*) FROM validationrecord WHERE run_id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("count deleted-run records");
    let report: (i64, bool) =
        sqlx::query_as("SELECT report_revision, report_dirty FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .fetch_one(&fixture.pool)
            .await
            .expect("read deleted-run report state");
    let report_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM pipelinejob WHERE run_id = $1")
        .bind(&run_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("count deleted-run report jobs");
    let outbox: i64 = sqlx::query_scalar("SELECT count(*) FROM eventoutbox WHERE run_id = $1")
        .bind(&run_id)
        .fetch_one(&fixture.pool)
        .await
        .expect("count deleted-run outbox rows");
    assert_eq!(records, 0);
    assert_eq!(report, (0, false));
    assert_eq!(report_jobs, 0);
    assert_eq!(outbox, 0);
    let member: (String, bool) = sqlx::query_as(
        "SELECT state, cancel_requested_at IS NOT NULL
         FROM validationmember WHERE group_id = $1 AND finding_id = $2",
    )
    .bind(group_id)
    .bind(finding_id)
    .fetch_one(&fixture.pool)
    .await
    .expect("read cancelled member");
    assert_eq!(member, ("cancelled".to_owned(), true));

    cleanup_run(&fixture.pool, &run_id, group_id).await;
}
