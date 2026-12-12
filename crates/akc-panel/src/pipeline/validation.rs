//! Validation groups and members.

use std::cmp::Ordering;

use akc_classify::{CandidateClass, KeyVerdict, LegacyStatus};
use sqlx::Transaction;
use sqlx::postgres::Postgres;
use sqlx::types::Json;

use crate::crypto::sha256_hex;
use crate::store::{StoreError, StoreResult, is_fake_status};

/// One finding's metadata needed to join a validation group.
#[derive(Debug, Clone)]
pub struct ValidationInput {
    /// Run that produced the finding.
    pub run_id: String,
    /// Finding primary key.
    pub finding_id: i64,
    /// Provider identifier.
    pub provider: String,
    /// Stable key fingerprint; never the raw key.
    pub fingerprint: String,
    /// Hash of the probe route options.
    pub route_options_hash: String,
    /// Hash of the probe route context.
    pub route_context_hash: String,
    /// Caller hint; `enqueue_member` uses the persisted confidence instead.
    pub confidence: f64,
    /// Caller hint; `enqueue_member` uses the persisted reasons instead.
    pub reasons: Vec<String>,
    /// Caller hint; `enqueue_member` uses the persisted canary flag instead.
    pub is_canary: bool,
    /// Caller hint; `enqueue_member` uses the persisted status instead.
    pub status: String,
    /// Caller hint; `enqueue_member` uses the persisted class instead.
    pub candidate_class: String,
    /// Caller hint; `enqueue_member` uses the persisted verdict instead.
    pub key_verdict: String,
}

/// The single eligibility gate for automatic validation groups.
///
/// The gate fails closed: only a pure `UNVERIFIED`/`CANDIDATE`/`FORMAT_VALID`
/// result is admitted. Any classifier reason is treated as disqualifying
/// because the current policy only emits reasons for negative evidence.
#[must_use]
pub fn validation_eligible(
    status: &str,
    candidate_class: &str,
    key_verdict: &str,
    confidence: f64,
    min_confidence: f64,
    is_canary: bool,
    reasons: &[String],
) -> bool {
    if !confidence.is_finite() || !min_confidence.is_finite() {
        return false;
    }
    let confidence_ok = matches!(
        confidence.partial_cmp(&min_confidence),
        Some(Ordering::Greater | Ordering::Equal)
    );
    status == LegacyStatus::Unverified.as_str()
        && candidate_class == CandidateClass::Candidate.as_str()
        && key_verdict == KeyVerdict::FormatValid.as_str()
        && !is_canary
        && confidence_ok
        && reasons.is_empty()
}

/// The manual-validation eligibility gate.
///
/// Manual validation is an explicit operator action, so it may re-check a
/// finding that has already been validated (`VALID`, `INVALID`, `FORBIDDEN`,
/// ...). It must still obey the project-wide safety rule: fake findings,
/// context-suspect findings and canaries never enter a validation group.
/// A legacy imported row with an empty class/verdict is accepted, while an
/// explicitly non-format-valid key is rejected.
#[must_use]
pub fn manual_validation_eligible(
    status: &str,
    candidate_class: &str,
    key_verdict: &str,
    is_canary: bool,
) -> bool {
    if is_canary || is_fake_status(status) {
        return false;
    }
    let class = candidate_class.trim().to_ascii_uppercase();
    if matches!(class.as_str(), "CONFIRMED_FAKE" | "CONTEXT_SUSPECT") {
        return false;
    }
    let verdict = key_verdict.trim().to_ascii_uppercase();
    verdict.is_empty() || verdict == KeyVerdict::FormatValid.as_str()
}

/// Attach an eligible finding to the active auto group, or create a new
/// generation when no group is active.
///
/// The caller's transaction also owns the finding insert. Eligibility and
/// identity are loaded from that persisted finding; the classification fields
/// in `input` are not trusted. Route hashes come from `input` because they are
/// not stored on `finding`. The returned group id is the group containing
/// `input.finding_id`.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] when the finding is missing or its persisted
/// run/provider/fingerprint does not match the input. PostgreSQL errors are
/// propagated.
pub async fn enqueue_member(
    transaction: &mut Transaction<'_, Postgres>,
    input: &ValidationInput,
    min_confidence: f64,
) -> StoreResult<Option<i64>> {
    let finding = load_persisted_finding(transaction, input).await?;
    if !validation_eligible(
        &finding.status,
        &finding.candidate_class,
        &finding.key_verdict,
        finding.confidence,
        min_confidence,
        finding.is_canary,
        &finding.reasons.0,
    ) {
        return Ok(None);
    }

    let base_key = base_key(
        &finding.provider,
        &finding.fingerprint,
        &input.route_options_hash,
        &input.route_context_hash,
    );
    let active_group = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM validationgroup
         WHERE base_key = $1 AND state IN ('queued', 'claimed')
         FOR UPDATE",
    )
    .bind(&base_key)
    .fetch_optional(&mut **transaction)
    .await?;
    let group_id = match active_group {
        Some(group_id) => group_id,
        None => create_or_attach_group(transaction, &finding, input, &base_key).await?,
    };

    let inserted = sqlx::query(
        "INSERT INTO validationmember (group_id, finding_id, run_id)
         VALUES ($1, $2, $3)
         ON CONFLICT (group_id, finding_id) DO NOTHING",
    )
    .bind(group_id)
    .bind(input.finding_id)
    .bind(&finding.run_id)
    .execute(&mut **transaction)
    .await?;

    if inserted.rows_affected() == 1 {
        let updated = sqlx::query(
            "UPDATE validationgroup
             SET member_revision = member_revision + 1, updated_at = now()
             WHERE id = $1 AND state IN ('queued', 'claimed')",
        )
        .bind(group_id)
        .execute(&mut **transaction)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Invalid(
                "validation group is no longer active".to_owned(),
            ));
        }
    }

    Ok(Some(group_id))
}

#[derive(sqlx::FromRow)]
struct PersistedFinding {
    run_id: String,
    provider: String,
    fingerprint: String,
    status: String,
    candidate_class: String,
    key_verdict: String,
    confidence: f64,
    is_canary: bool,
    reasons: Json<Vec<String>>,
}

async fn load_persisted_finding(
    transaction: &mut Transaction<'_, Postgres>,
    input: &ValidationInput,
) -> StoreResult<PersistedFinding> {
    let finding = sqlx::query_as::<_, PersistedFinding>(
        "SELECT run_id, provider, fingerprint, status, candidate_class,
                key_verdict, confidence, is_canary, reasons_json AS reasons
         FROM finding
         WHERE id = $1
         FOR SHARE",
    )
    .bind(input.finding_id)
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or_else(|| StoreError::Invalid(format!("finding {} does not exist", input.finding_id)))?;

    if finding.run_id != input.run_id
        || finding.provider != input.provider
        || finding.fingerprint != input.fingerprint
    {
        return Err(StoreError::Invalid(format!(
            "validation input identity does not match finding {}",
            input.finding_id
        )));
    }

    Ok(finding)
}

fn base_key(
    provider: &str,
    fingerprint: &str,
    route_options_hash: &str,
    route_context_hash: &str,
) -> String {
    let material = format!(
        "{}|{}|{}|{}|auto",
        provider, fingerprint, route_options_hash, route_context_hash
    );
    sha256_hex(&material)
}

async fn create_or_attach_group(
    transaction: &mut Transaction<'_, Postgres>,
    finding: &PersistedFinding,
    input: &ValidationInput,
    base_key: &str,
) -> StoreResult<i64> {
    loop {
        let generation: i64 = sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
            .fetch_one(&mut **transaction)
            .await?;
        let probe_group = format!("{base_key}:{generation}");
        let inserted = sqlx::query_scalar::<_, i64>(
            "INSERT INTO validationgroup
                 (base_key, generation, probe_group, pipeline_mode, provider,
                  fingerprint, route_options_hash, route_context_hash, mode, priority)
             VALUES ($1, $2, $3, 'queue', $4, $5, $6, $7, 'auto', 100)
             ON CONFLICT (base_key) WHERE state IN ('queued', 'claimed')
             DO NOTHING
             RETURNING id",
        )
        .bind(base_key)
        .bind(generation)
        .bind(probe_group)
        .bind(&finding.provider)
        .bind(&finding.fingerprint)
        .bind(&input.route_options_hash)
        .bind(&input.route_context_hash)
        .fetch_optional(&mut **transaction)
        .await?;
        if let Some(group_id) = inserted {
            return Ok(group_id);
        }

        let active = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM validationgroup
             WHERE base_key = $1 AND state IN ('queued', 'claimed')
             FOR UPDATE",
        )
        .bind(base_key)
        .fetch_optional(&mut **transaction)
        .await?;
        if let Some(group_id) = active {
            return Ok(group_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use akc_classify::{CandidateClass, KeyVerdict, LegacyStatus};
    use sqlx::{Acquire, PgPool};

    use super::{ValidationInput, enqueue_member, manual_validation_eligible, validation_eligible};
    use crate::db::Db;
    use crate::store::{StoreError, StoreResult};

    fn unique(prefix: &str) -> String {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock is after the Unix epoch")
            .as_nanos();
        format!("task3-{prefix}-{nanos}-{counter}")
    }

    async fn postgres_pool() -> Option<PgPool> {
        let Some(url) = std::env::var("AKC_TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())
        else {
            let _ = writeln!(
                std::io::stderr(),
                "SKIP: AKC_TEST_DATABASE_URL is not set; PostgreSQL validation tests were not run."
            );
            return None;
        };
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        Some(db.pool().clone())
    }

    fn input(run_id: &str, finding_id: i64, provider: &str, fingerprint: &str) -> ValidationInput {
        ValidationInput {
            run_id: run_id.to_owned(),
            finding_id,
            provider: provider.to_owned(),
            fingerprint: fingerprint.to_owned(),
            route_options_hash: "options".to_owned(),
            route_context_hash: "context".to_owned(),
            confidence: 0.9,
            reasons: Vec::new(),
            is_canary: false,
            status: LegacyStatus::Unverified.as_str().to_owned(),
            candidate_class: CandidateClass::Candidate.as_str().to_owned(),
            key_verdict: KeyVerdict::FormatValid.as_str().to_owned(),
        }
    }

    async fn seed_run(pool: &PgPool, run_id: &str) {
        sqlx::query("INSERT INTO scanrun (id, status) VALUES ($1, 'running')")
            .bind(run_id)
            .execute(pool)
            .await
            .expect("insert test run");
    }

    async fn seed_finding(
        pool: &PgPool,
        run_id: &str,
        provider: &str,
        fingerprint: &str,
        ordinal: i32,
    ) -> i64 {
        seed_finding_with_class(
            pool,
            run_id,
            provider,
            fingerprint,
            ordinal,
            PersistedCase::Eligible,
        )
        .await
    }

    #[derive(Clone, Copy)]
    enum PersistedCase {
        Eligible,
        Fake,
        ContextSuspect,
    }

    async fn seed_finding_with_class(
        pool: &PgPool,
        run_id: &str,
        provider: &str,
        fingerprint: &str,
        ordinal: i32,
        case: PersistedCase,
    ) -> i64 {
        let (status, candidate_class, key_verdict, confidence, reasons) = match case {
            PersistedCase::Eligible => (
                LegacyStatus::Unverified.as_str(),
                CandidateClass::Candidate.as_str(),
                KeyVerdict::FormatValid.as_str(),
                0.9,
                serde_json::json!([]),
            ),
            PersistedCase::Fake => (
                LegacyStatus::Placeholder.as_str(),
                CandidateClass::ConfirmedFake.as_str(),
                KeyVerdict::Placeholder.as_str(),
                0.9,
                serde_json::json!(["low_entropy"]),
            ),
            PersistedCase::ContextSuspect => (
                LegacyStatus::Unverified.as_str(),
                CandidateClass::ContextSuspect.as_str(),
                KeyVerdict::FormatValid.as_str(),
                0.9,
                serde_json::json!(["suspicious_path"]),
            ),
        };
        sqlx::query_scalar(
            "INSERT INTO finding
                 (run_id, repo, path, line, scope, fingerprint, provider, status,
                  candidate_class, key_verdict, confidence, is_canary, reasons_json)
             VALUES ($1, $2, $3, $4, '', $5, $6, $7, $8, $9, $10, $11, $12)
             RETURNING id",
        )
        .bind(run_id)
        .bind("task3/repo")
        .bind(format!("src/file-{ordinal}.rs"))
        .bind(ordinal)
        .bind(fingerprint)
        .bind(provider)
        .bind(status)
        .bind(candidate_class)
        .bind(key_verdict)
        .bind(confidence)
        .bind(false)
        .bind(reasons)
        .fetch_one(pool)
        .await
        .expect("insert test finding")
    }

    async fn enqueue(
        pool: &PgPool,
        input: &ValidationInput,
        min_confidence: f64,
    ) -> StoreResult<Option<i64>> {
        let mut transaction = pool.begin().await?;
        let group_id = enqueue_member(&mut transaction, input, min_confidence).await?;
        transaction.commit().await?;
        Ok(group_id)
    }

    async fn cleanup(pool: &PgPool, run_id: &str, fingerprint: &str) {
        let mut transaction = pool.begin().await.expect("begin cleanup");
        sqlx::query("DELETE FROM validationgroup WHERE fingerprint = $1")
            .bind(fingerprint)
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

    async fn wait_for_lock(pool: &PgPool, application_name: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*)::bigint
                 FROM pg_stat_activity
                 WHERE application_name = $1 AND wait_event_type = 'Lock'",
            )
            .bind(application_name)
            .fetch_one(pool)
            .await
            .expect("inspect PostgreSQL lock waits");
            if waiting > 0 {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn validation_eligible_accepts_pure_unverified_candidate_at_boundary() {
        assert!(validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.5,
            0.5,
            false,
            &[],
        ));
    }

    #[test]
    fn validation_eligible_rejects_fake() {
        let reasons = vec!["low_entropy".to_owned()];
        assert!(!validation_eligible(
            LegacyStatus::Placeholder.as_str(),
            CandidateClass::ConfirmedFake.as_str(),
            KeyVerdict::Placeholder.as_str(),
            0.99,
            0.5,
            false,
            &reasons,
        ));
    }

    #[test]
    fn validation_eligible_rejects_context_suspect() {
        let reasons = vec!["suspicious_path".to_owned()];
        assert!(!validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::ContextSuspect.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.99,
            0.5,
            false,
            &reasons,
        ));
    }

    #[test]
    fn validation_eligible_rejects_canary() {
        assert!(!validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.99,
            0.5,
            true,
            &[],
        ));
    }

    #[test]
    fn validation_eligible_rejects_low_confidence() {
        let reasons = vec!["below_min_confidence".to_owned()];
        assert!(!validation_eligible(
            LegacyStatus::LowConfidence.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.49,
            0.5,
            false,
            &reasons,
        ));
    }

    #[test]
    fn validation_eligible_rejects_low_confidence_without_reason() {
        assert!(!validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.49,
            0.5,
            false,
            &[],
        ));
    }

    #[test]
    fn validation_eligible_requires_unverified_candidate_and_format_valid() {
        assert!(!validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Unclassified.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.99,
            0.5,
            false,
            &[],
        ));
        assert!(!validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatInvalid.as_str(),
            0.99,
            0.5,
            false,
            &[],
        ));
        assert!(!validation_eligible(
            LegacyStatus::Placeholder.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.99,
            0.5,
            false,
            &[],
        ));
    }

    #[test]
    fn validation_eligible_rejects_disqualifying_reasons() {
        let reasons = vec!["below_min_confidence".to_owned()];
        assert!(!validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            0.99,
            0.5,
            false,
            &reasons,
        ));
    }

    #[test]
    fn manual_eligibility_allows_revalidating_terminal_findings() {
        for status in ["VALID", "VALID_NO_QUOTA", "INVALID", "FORBIDDEN", "UNKNOWN"] {
            assert!(
                manual_validation_eligible(
                    status,
                    CandidateClass::Candidate.as_str(),
                    KeyVerdict::FormatValid.as_str(),
                    false,
                ),
                "manual validation must be able to re-check {status}"
            );
        }
    }

    #[test]
    fn manual_eligibility_keeps_fake_context_and_canary_out_of_groups() {
        assert!(!manual_validation_eligible(
            LegacyStatus::Placeholder.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            false,
        ));
        assert!(!manual_validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::ConfirmedFake.as_str(),
            KeyVerdict::FormatValid.as_str(),
            false,
        ));
        assert!(!manual_validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::ContextSuspect.as_str(),
            KeyVerdict::FormatValid.as_str(),
            false,
        ));
        assert!(!manual_validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::FormatValid.as_str(),
            true,
        ));
        assert!(!manual_validation_eligible(
            LegacyStatus::Unverified.as_str(),
            CandidateClass::Candidate.as_str(),
            KeyVerdict::Placeholder.as_str(),
            false,
        ));
    }

    #[tokio::test]
    async fn hundred_findings_share_one_group_and_revision() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("run-100");
        let provider = unique("provider-100");
        let fingerprint = unique("fingerprint-100");
        seed_run(&pool, &run_id).await;

        let mut group_ids = BTreeSet::new();
        for ordinal in 0_i32..100 {
            let finding_id = seed_finding(&pool, &run_id, &provider, &fingerprint, ordinal).await;
            let group_id = enqueue(
                &pool,
                &input(&run_id, finding_id, &provider, &fingerprint),
                0.5,
            )
            .await
            .expect("enqueue finding")
            .expect("eligible finding enters a group");
            group_ids.insert(group_id);
        }

        assert_eq!(group_ids.len(), 1, "all findings must share one group");
        let group_id = *group_ids.iter().next().expect("one group id");
        let (state, revision, mode, priority): (String, i64, String, i32) = sqlx::query_as(
            "SELECT state, member_revision, mode, priority
                 FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(&pool)
        .await
        .expect("read validation group");
        assert_eq!(state, "queued");
        assert_eq!(revision, 100);
        assert_eq!(mode, "auto");
        assert_eq!(priority, 100);

        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE group_id = $1")
                .bind(group_id)
                .fetch_one(&pool)
                .await
                .expect("count members");
        assert_eq!(members, 100);
        let active_groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = $1 AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprint)
        .fetch_one(&pool)
        .await
        .expect("count active groups");
        assert_eq!(active_groups, 1);

        cleanup(&pool, &run_id, &fingerprint).await;
    }

    #[tokio::test]
    async fn persisted_ineligible_findings_return_none_without_group() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("run-persisted-gate");
        let provider = unique("provider-persisted-gate");
        let fingerprint = unique("fingerprint-persisted-gate");
        seed_run(&pool, &run_id).await;

        let fake_id = seed_finding_with_class(
            &pool,
            &run_id,
            &provider,
            &fingerprint,
            0,
            PersistedCase::Fake,
        )
        .await;
        let context_id = seed_finding_with_class(
            &pool,
            &run_id,
            &provider,
            &fingerprint,
            1,
            PersistedCase::ContextSuspect,
        )
        .await;
        let fake_group = enqueue(
            &pool,
            &input(&run_id, fake_id, &provider, &fingerprint),
            0.5,
        )
        .await
        .expect("enqueue persisted fake");
        let context_group = enqueue(
            &pool,
            &input(&run_id, context_id, &provider, &fingerprint),
            0.5,
        )
        .await
        .expect("enqueue persisted context-suspect");

        assert_eq!(fake_group, None);
        assert_eq!(context_group, None);
        let groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&pool)
                .await
                .expect("count groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE run_id = $1")
                .bind(&run_id)
                .fetch_one(&pool)
                .await
                .expect("count members");
        assert_eq!(groups, 0);
        assert_eq!(members, 0);

        cleanup(&pool, &run_id, &fingerprint).await;
    }

    #[tokio::test]
    async fn duplicate_attach_keeps_one_member_and_unchanged_revision() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("run-duplicate");
        let provider = unique("provider-duplicate");
        let fingerprint = unique("fingerprint-duplicate");
        seed_run(&pool, &run_id).await;
        let finding_id = seed_finding(&pool, &run_id, &provider, &fingerprint, 0).await;
        let member = input(&run_id, finding_id, &provider, &fingerprint);

        let first_group = enqueue(&pool, &member, 0.5)
            .await
            .expect("first enqueue")
            .expect("first enqueue is eligible");
        let second_group = enqueue(&pool, &member, 0.5)
            .await
            .expect("duplicate enqueue")
            .expect("duplicate remains eligible");

        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE group_id = $1")
                .bind(first_group)
                .fetch_one(&pool)
                .await
                .expect("count members");
        let revision: i64 =
            sqlx::query_scalar("SELECT member_revision FROM validationgroup WHERE id = $1")
                .bind(first_group)
                .fetch_one(&pool)
                .await
                .expect("read revision");
        assert_eq!(second_group, first_group);
        assert_eq!(members, 1);
        assert_eq!(revision, 1);

        cleanup(&pool, &run_id, &fingerprint).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_enqueue_uses_one_group_without_unique_error() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("run-concurrent");
        let provider = unique("provider-concurrent");
        let fingerprint = unique("fingerprint-concurrent");
        seed_run(&pool, &run_id).await;
        let finding_a = seed_finding(&pool, &run_id, &provider, &fingerprint, 0).await;
        let finding_b = seed_finding(&pool, &run_id, &provider, &fingerprint, 1).await;

        let app_base = unique("task3-lock");
        let app_a = format!("{app_base}-a");
        let app_b = format!("{app_base}-b");
        let mut connection_a = pool.acquire().await.expect("acquire connection A");
        let mut connection_b = pool.acquire().await.expect("acquire connection B");
        let pid_a: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *connection_a)
            .await
            .expect("connection A pid");
        let pid_b: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut *connection_b)
            .await
            .expect("connection B pid");
        assert_ne!(pid_a, pid_b, "concurrency test needs two DB connections");
        sqlx::query("SELECT set_config('application_name', $1, false)")
            .bind(&app_a)
            .execute(&mut *connection_a)
            .await
            .expect("name connection A");
        sqlx::query("SELECT set_config('application_name', $1, false)")
            .bind(&app_b)
            .execute(&mut *connection_b)
            .await
            .expect("name connection B");

        let mut transaction_a = connection_a.begin().await.expect("begin transaction A");
        let input_a = input(&run_id, finding_a, &provider, &fingerprint);
        let group_a = enqueue_member(&mut transaction_a, &input_a, 0.5)
            .await
            .expect("enqueue A")
            .expect("A is eligible");

        let input_b = input(&run_id, finding_b, &provider, &fingerprint);
        let task_b = tokio::spawn(async move {
            let mut transaction_b = connection_b.begin().await?;
            let group_id = enqueue_member(&mut transaction_b, &input_b, 0.5).await?;
            transaction_b.commit().await?;
            Ok::<Option<i64>, StoreError>(group_id)
        });

        let observed_wait = wait_for_lock(&pool, &app_b).await;
        transaction_a.commit().await.expect("commit transaction A");
        let group_b = task_b
            .await
            .expect("join enqueue B")
            .expect("B must not surface the unique-index race")
            .expect("B is eligible");
        assert!(
            observed_wait,
            "the second enqueue must reach the active-index conflict wait"
        );
        assert_eq!(group_a, group_b);

        let active_groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = $1 AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprint)
        .fetch_one(&pool)
        .await
        .expect("count active groups");
        let total_groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&pool)
                .await
                .expect("count groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE group_id = $1")
                .bind(group_a)
                .fetch_one(&pool)
                .await
                .expect("count members");
        let revision: i64 =
            sqlx::query_scalar("SELECT member_revision FROM validationgroup WHERE id = $1")
                .bind(group_a)
                .fetch_one(&pool)
                .await
                .expect("read revision");
        assert_eq!(active_groups, 1);
        assert_eq!(total_groups, 1);
        assert_eq!(members, 2);
        assert_eq!(revision, 2);

        cleanup(&pool, &run_id, &fingerprint).await;
    }

    #[tokio::test]
    async fn terminal_groups_create_new_generations() {
        let Some(pool) = postgres_pool().await else {
            return;
        };
        let run_id = unique("run-terminal");
        let provider = unique("provider-terminal");
        let fingerprint = unique("fingerprint-terminal");
        seed_run(&pool, &run_id).await;
        let first_finding = seed_finding(&pool, &run_id, &provider, &fingerprint, 0).await;
        let mut current_group = enqueue(
            &pool,
            &input(&run_id, first_finding, &provider, &fingerprint),
            0.5,
        )
        .await
        .expect("enqueue first finding")
        .expect("first finding is eligible");
        let mut previous_generation: i64 =
            sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                .bind(current_group)
                .fetch_one(&pool)
                .await
                .expect("read first generation");

        for (offset, terminal) in ["done", "dead", "cancelled"].into_iter().enumerate() {
            sqlx::query("UPDATE validationgroup SET state = $2, updated_at = now() WHERE id = $1")
                .bind(current_group)
                .bind(terminal)
                .execute(&pool)
                .await
                .expect("make group terminal");

            let ordinal = i32::try_from(offset + 1).expect("small test ordinal");
            let finding = seed_finding(&pool, &run_id, &provider, &fingerprint, ordinal).await;
            let next_group = enqueue(
                &pool,
                &input(&run_id, finding, &provider, &fingerprint),
                0.5,
            )
            .await
            .expect("enqueue after terminal group")
            .expect("new finding is eligible");
            assert_ne!(
                next_group, current_group,
                "{terminal} group accepted a late member"
            );

            let generation: i64 =
                sqlx::query_scalar("SELECT generation FROM validationgroup WHERE id = $1")
                    .bind(next_group)
                    .fetch_one(&pool)
                    .await
                    .expect("read new generation");
            assert!(
                generation > previous_generation,
                "{terminal} group must be followed by a higher generation"
            );
            current_group = next_group;
            previous_generation = generation;
        }

        let active_groups: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationgroup
             WHERE fingerprint = $1 AND state IN ('queued', 'claimed')",
        )
        .bind(&fingerprint)
        .fetch_one(&pool)
        .await
        .expect("count active groups");
        let total_groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = $1")
                .bind(&fingerprint)
                .fetch_one(&pool)
                .await
                .expect("count groups");
        let members: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationmember WHERE group_id = $1")
                .bind(current_group)
                .fetch_one(&pool)
                .await
                .expect("count current members");
        assert_eq!(active_groups, 1);
        assert_eq!(total_groups, 4);
        assert_eq!(members, 1);

        cleanup(&pool, &run_id, &fingerprint).await;
    }
}
