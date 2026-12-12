//! Startup bootstrap and crash reconciler for the parallel pipeline.

use chrono::Utc;
use sqlx::Transaction;
use sqlx::postgres::{PgPool, Postgres};
use tracing::{info, warn};

use crate::app::PanelConfig;
use crate::crypto::Sealer;
use crate::store::{StoreError, StoreResult};

/// Plaintext sealed into the singleton encryption sentinel.
pub const SENTINEL_PLAINTEXT: &str = "akc-panel-sentinel-v1";

/// Seeded provider-independent rate-limit scopes.
pub const RATE_LIMIT_SCOPES: [&str; 4] = ["discovery", "scan", "validation", "manual"];

const SENTINEL_KEY_ID: &str = "default";
const CLONE_MAX_INFLIGHT: i32 = 2;
const PROVIDER_MAX_INFLIGHT: i32 = 1;
const VALIDATION_BUDGET_LIMIT: i32 = 200;
const RATE_LIMIT_TOKENS: f64 = 2.0;
const RATE_LIMIT_REFILL_PER_SEC: f64 = 1.0;
const RATE_LIMIT_BURST: f64 = 2.0;
const RECONCILE_LOCK: i64 = 0x5441_534B_3700_0002;
const RECONCILE_BATCH: i64 = 50;

/// Seed Phase 1 configuration, the sentinel, and the administrator role.
///
/// Every seed uses `ON CONFLICT DO NOTHING`, so operator tuning survives a
/// restart. The encryption sentinel is always read back and decrypted; a
/// missing secret, empty ciphertext, wrong key id, or undecryptable row stops
/// startup instead of allowing the panel to write secrets it cannot reopen.
///
/// # Errors
///
/// Returns [`StoreError::Invalid`] for an unusable sealer/sentinel or a
/// configured administrator that does not exist. PostgreSQL failures are
/// propagated.
pub async fn bootstrap(pool: &PgPool, config: &PanelConfig) -> StoreResult<()> {
    let sealer = Sealer::new(&config.secret_key);
    if !sealer.is_enabled() {
        return Err(StoreError::Invalid(
            "a panel secret is required to initialize the sentinel".to_owned(),
        ));
    }
    let ciphertext = sealer.seal(SENTINEL_PLAINTEXT);
    if ciphertext.is_empty() {
        return Err(StoreError::Invalid(
            "failed to initialize the sentinel ciphertext".to_owned(),
        ));
    }

    let mut transaction = pool.begin().await?;
    sqlx::query(
        "INSERT INTO clone_semaphore (id, max_inflight) VALUES (1, $1)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(CLONE_MAX_INFLIGHT)
    .execute(&mut *transaction)
    .await?;

    let providers: Vec<String> = akc_verify::route_catalog()
        .providers()
        .map(ToOwned::to_owned)
        .collect();
    let day = Utc::now().date_naive();
    for provider in &providers {
        sqlx::query(
            "INSERT INTO provider_slot (provider, max_inflight) VALUES ($1, $2)
             ON CONFLICT (provider) DO NOTHING",
        )
        .bind(provider)
        .bind(PROVIDER_MAX_INFLIGHT)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO validation_budget (day, provider, used, \"limit\")
             VALUES ($1, $2, 0, $3)
             ON CONFLICT (day, provider) DO NOTHING",
        )
        .bind(day)
        .bind(provider)
        .bind(VALIDATION_BUDGET_LIMIT)
        .execute(&mut *transaction)
        .await?;
    }

    for scope in RATE_LIMIT_SCOPES {
        sqlx::query(
            "INSERT INTO rate_limit (scope, tokens, refill_per_sec, burst)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (scope) DO NOTHING",
        )
        .bind(scope)
        .bind(RATE_LIMIT_TOKENS)
        .bind(RATE_LIMIT_REFILL_PER_SEC)
        .bind(RATE_LIMIT_BURST)
        .execute(&mut *transaction)
        .await?;
    }

    sqlx::query(
        "INSERT INTO sentinel (id, ciphertext, key_id) VALUES (1, $1, $2)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(&ciphertext)
    .bind(SENTINEL_KEY_ID)
    .execute(&mut *transaction)
    .await?;
    let stored = sqlx::query_as::<_, (String, String)>(
        "SELECT ciphertext, key_id FROM sentinel WHERE id = 1",
    )
    .fetch_optional(&mut *transaction)
    .await?
    .ok_or_else(|| StoreError::Invalid("encryption sentinel is missing".to_owned()))?;
    if stored.0.is_empty()
        || stored.1 != SENTINEL_KEY_ID
        || sealer.open(&stored.0) != SENTINEL_PLAINTEXT
    {
        return Err(StoreError::Invalid(
            "encryption sentinel cannot be decrypted with the configured key".to_owned(),
        ));
    }

    bootstrap_admin(&mut transaction, config.admin_username.as_deref()).await?;
    transaction.commit().await?;
    info!(
        providers = providers.len(),
        "panel pipeline bootstrap complete"
    );
    Ok(())
}

/// Create or update an administrator login and force its role to `admin`.
///
/// # Errors
///
/// Propagates PostgreSQL errors.
pub async fn upsert_admin(pool: &PgPool, username: &str, password_hash: &str) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO \"user\" (username, password_hash, role)
         VALUES ($1, $2, 'admin')
         ON CONFLICT (username) DO UPDATE
         SET password_hash = EXCLUDED.password_hash, role = 'admin'",
    )
    .bind(username)
    .bind(password_hash)
    .execute(pool)
    .await?;
    Ok(())
}

/// Recover stale claims and terminal-group members left by a crashed process.
///
/// The work is serialized with a transaction-scoped advisory lock and every
/// scan is batched to at most [`RECONCILE_BATCH`] rows. A second reconciler
/// returns immediately without waiting.
///
/// # Errors
///
/// Propagates PostgreSQL errors.
pub async fn reconcile(pool: &PgPool) -> StoreResult<()> {
    let mut transaction = pool.begin().await?;
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(RECONCILE_LOCK)
        .fetch_one(&mut *transaction)
        .await?;
    if !acquired {
        transaction.rollback().await?;
        info!("panel pipeline reconciliation skipped; another reconciler holds the advisory lock");
        return Ok(());
    }

    requeue_expired_pipeline_jobs(&mut transaction).await?;
    requeue_expired_validation_groups(&mut transaction).await?;
    recover_terminal_group_members(&mut transaction).await?;
    clear_orphaned_checking(&mut transaction).await?;

    transaction.commit().await?;
    info!("panel pipeline reconciliation complete");
    Ok(())
}

async fn bootstrap_admin(
    transaction: &mut Transaction<'_, Postgres>,
    configured: Option<&str>,
) -> StoreResult<()> {
    if let Some(username) = configured {
        let role = sqlx::query_scalar::<_, String>(
            "SELECT role FROM \"user\" WHERE username = $1 FOR UPDATE",
        )
        .bind(username)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or_else(|| {
            StoreError::Invalid(format!(
                "configured panel administrator '{username}' does not exist"
            ))
        })?;
        if role != "admin" {
            sqlx::query("UPDATE \"user\" SET role = 'admin' WHERE username = $1")
                .bind(username)
                .execute(&mut **transaction)
                .await?;
        }
        return Ok(());
    }

    let admins: i64 = sqlx::query_scalar("SELECT count(*) FROM \"user\" WHERE role = 'admin'")
        .fetch_one(&mut **transaction)
        .await?;
    if admins > 0 {
        return Ok(());
    }

    let usernames =
        sqlx::query_scalar::<_, String>("SELECT username FROM \"user\" ORDER BY id LIMIT 2")
            .fetch_all(&mut **transaction)
            .await?;
    match usernames.as_slice() {
        [] => Ok(()),
        [username] => {
            sqlx::query("UPDATE \"user\" SET role = 'admin' WHERE username = $1")
                .bind(username)
                .execute(&mut **transaction)
                .await?;
            info!(username = %username, "promoted the sole panel user to administrator");
            Ok(())
        }
        _ => {
            warn!(
                users = usernames.len(),
                "no panel administrator is configured and multiple users exist; roles are unchanged"
            );
            Ok(())
        }
    }
}

async fn requeue_expired_pipeline_jobs(
    transaction: &mut Transaction<'_, Postgres>,
) -> StoreResult<()> {
    loop {
        let updated = sqlx::query(
            r#"
            WITH expired AS (
                SELECT id
                FROM pipelinejob
                WHERE state = 'claimed' AND lease_until < now()
                ORDER BY id
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            )
            UPDATE pipelinejob job
            SET state = 'queued',
                available_at = now(),
                claim_token = NULL,
                lease_until = NULL,
                claimed_by = '',
                updated_at = now()
            FROM expired
            WHERE job.id = expired.id
            "#,
        )
        .bind(RECONCILE_BATCH)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        if updated == 0 {
            return Ok(());
        }
    }
}

async fn requeue_expired_validation_groups(
    transaction: &mut Transaction<'_, Postgres>,
) -> StoreResult<()> {
    loop {
        let updated = sqlx::query(
            r#"
            WITH expired AS (
                SELECT id
                FROM validationgroup
                WHERE state = 'claimed' AND lease_until < now()
                ORDER BY id
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            )
            UPDATE validationgroup target
            SET state = 'queued',
                available_at = now(),
                claim_token = NULL,
                lease_until = NULL,
                claimed_by = '',
                updated_at = now()
            FROM expired
            WHERE target.id = expired.id
            "#,
        )
        .bind(RECONCILE_BATCH)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        if updated == 0 {
            return Ok(());
        }
    }
}

#[derive(Debug, sqlx::FromRow)]
struct TerminalGroup {
    id: i64,
    base_key: String,
    pipeline_mode: String,
    provider: String,
    fingerprint: String,
    route_options_hash: String,
    route_context_hash: String,
    mode: String,
    priority: i32,
}

async fn recover_terminal_group_members(
    transaction: &mut Transaction<'_, Postgres>,
) -> StoreResult<()> {
    loop {
        let groups = sqlx::query_as::<_, TerminalGroup>(
            r#"
            SELECT g.id, g.base_key, g.pipeline_mode, g.provider, g.fingerprint,
                   g.route_options_hash, g.route_context_hash, g.mode, g.priority
            FROM validationgroup g
            WHERE g.state IN ('done', 'dead', 'cancelled')
              AND EXISTS (
                  SELECT 1
                  FROM validationmember member
                  WHERE member.group_id = g.id AND member.state = 'queued'
              )
            ORDER BY g.id
            LIMIT $1
            FOR UPDATE SKIP LOCKED
            "#,
        )
        .bind(RECONCILE_BATCH)
        .fetch_all(&mut **transaction)
        .await?;
        if groups.is_empty() {
            return Ok(());
        }

        for group in groups {
            if group.mode == "manual" {
                loop {
                    let cancelled = cancel_manual_member_batch(transaction, group.id).await?;
                    if cancelled == 0 {
                        break;
                    }
                }
                continue;
            }

            let target = active_or_create_recovery_group(transaction, &group).await?;
            loop {
                let (moved, inserted) =
                    migrate_auto_member_batch(transaction, group.id, target).await?;
                if moved == 0 {
                    break;
                }
                if inserted > 0 {
                    sqlx::query(
                        "UPDATE validationgroup
                         SET member_revision = member_revision + $2, updated_at = now()
                         WHERE id = $1 AND state IN ('queued', 'claimed')",
                    )
                    .bind(target)
                    .bind(inserted)
                    .execute(&mut **transaction)
                    .await?;
                }
            }
        }
    }
}

async fn cancel_manual_member_batch(
    transaction: &mut Transaction<'_, Postgres>,
    group_id: i64,
) -> StoreResult<u64> {
    Ok(sqlx::query(
        r#"
        WITH batch AS (
            SELECT finding_id
            FROM validationmember
            WHERE group_id = $1 AND state = 'queued'
            ORDER BY finding_id
            LIMIT $2
            FOR UPDATE
        )
        UPDATE validationmember member
        SET state = 'cancelled',
            cancel_requested_at = COALESCE(member.cancel_requested_at, now())
        FROM batch
        WHERE member.group_id = $1
          AND member.finding_id = batch.finding_id
        "#,
    )
    .bind(group_id)
    .bind(RECONCILE_BATCH)
    .execute(&mut **transaction)
    .await?
    .rows_affected())
}

async fn migrate_auto_member_batch(
    transaction: &mut Transaction<'_, Postgres>,
    group_id: i64,
    target: i64,
) -> StoreResult<(i64, i64)> {
    Ok(sqlx::query_as(
        r#"
        WITH batch AS (
            SELECT finding_id
            FROM validationmember
            WHERE group_id = $1 AND state = 'queued'
            ORDER BY finding_id
            LIMIT $2
            FOR UPDATE
        ),
        cancelled AS (
            UPDATE validationmember member
            SET state = 'cancelled',
                cancel_requested_at = COALESCE(member.cancel_requested_at, now())
            FROM batch
            WHERE member.group_id = $1
              AND member.finding_id = batch.finding_id
            RETURNING member.finding_id, member.run_id
        ),
        inserted AS (
            INSERT INTO validationmember (group_id, finding_id, run_id, state)
            SELECT $3, finding_id, run_id, 'queued'
            FROM cancelled
            ON CONFLICT (group_id, finding_id) DO NOTHING
            RETURNING finding_id
        )
        SELECT (SELECT count(*) FROM cancelled)::bigint,
               (SELECT count(*) FROM inserted)::bigint
        "#,
    )
    .bind(group_id)
    .bind(RECONCILE_BATCH)
    .bind(target)
    .fetch_one(&mut **transaction)
    .await?)
}

async fn active_or_create_recovery_group(
    transaction: &mut Transaction<'_, Postgres>,
    source: &TerminalGroup,
) -> StoreResult<i64> {
    loop {
        if let Some(group_id) = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM validationgroup
             WHERE base_key = $1 AND state IN ('queued', 'claimed')
             FOR UPDATE",
        )
        .bind(&source.base_key)
        .fetch_optional(&mut **transaction)
        .await?
        {
            return Ok(group_id);
        }

        let generation: i64 = sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
            .fetch_one(&mut **transaction)
            .await?;
        let probe_group = format!("{}:{generation}", source.base_key);
        let inserted = sqlx::query_scalar::<_, i64>(
            r#"
            INSERT INTO validationgroup
                (base_key, generation, probe_group, pipeline_mode, provider,
                 fingerprint, route_options_hash, route_context_hash, mode,
                 priority, state)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'auto', $9, 'queued')
            ON CONFLICT (base_key) WHERE state IN ('queued', 'claimed')
            DO NOTHING
            RETURNING id
            "#,
        )
        .bind(&source.base_key)
        .bind(generation)
        .bind(&probe_group)
        .bind(&source.pipeline_mode)
        .bind(&source.provider)
        .bind(&source.fingerprint)
        .bind(&source.route_options_hash)
        .bind(&source.route_context_hash)
        .bind(source.priority)
        .fetch_optional(&mut **transaction)
        .await?;
        if let Some(group_id) = inserted {
            return Ok(group_id);
        }
    }
}

async fn clear_orphaned_checking(transaction: &mut Transaction<'_, Postgres>) -> StoreResult<()> {
    loop {
        let updated = sqlx::query(
            r#"
            WITH stale AS (
                SELECT finding.id
                FROM finding
                WHERE finding.validation_status = 'CHECKING'
                  AND NOT EXISTS (
                      SELECT 1
                      FROM validationmember member
                      JOIN validationgroup group_row ON group_row.id = member.group_id
                      WHERE member.finding_id = finding.id
                        AND group_row.state IN ('queued', 'claimed')
                  )
                ORDER BY finding.id
                LIMIT $1
                FOR UPDATE SKIP LOCKED
            )
            UPDATE finding
            SET validation_status = ''
            FROM stale
            WHERE finding.id = stale.id
            "#,
        )
        .bind(RECONCILE_BATCH)
        .execute(&mut **transaction)
        .await?
        .rows_affected();
        if updated == 0 {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;
    use sqlx::postgres::{PgPool, Postgres};
    use sqlx::{Row, Transaction};
    use uuid::Uuid;

    use super::{RATE_LIMIT_SCOPES, SENTINEL_PLAINTEXT, bootstrap, reconcile, upsert_admin};
    use crate::app::PanelConfig;
    use crate::crypto::Sealer;
    use crate::db::Db;
    use crate::store::StoreError;

    const TEST_LOCK: i64 = 0x5441_534B_3700_0001;
    const SECRET: &str = "task7-bootstrap-secret-with-enough-entropy";

    async fn test_pool() -> Option<PgPool> {
        let url = std::env::var("AKC_TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty())?;
        let db = Db::connect(&url)
            .await
            .expect("connect to AKC_TEST_DATABASE_URL");
        db.migrate().await.expect("apply panel migrations");
        Some(db.pool().clone())
    }

    async fn serialize(pool: &PgPool) -> Transaction<'_, Postgres> {
        let mut transaction = pool.begin().await.expect("begin task7 test lock");
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(TEST_LOCK)
            .execute(&mut *transaction)
            .await
            .expect("lock task7 tests");
        transaction
    }

    fn unique(label: &str) -> String {
        format!("task7-{label}-{}", Uuid::new_v4())
    }

    fn config(admin_username: Option<&str>) -> PanelConfig {
        PanelConfig {
            secret_key: SECRET.to_owned(),
            admin_username: admin_username.map(ToOwned::to_owned),
            ..PanelConfig::default()
        }
    }

    async fn clear_users(pool: &PgPool) {
        sqlx::query("DELETE FROM \"user\"")
            .execute(pool)
            .await
            .expect("clear test users");
    }

    async fn insert_user(pool: &PgPool, username: &str, role: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO \"user\" (username, password_hash, role)
             VALUES ($1, 'test-hash', $2)
             RETURNING id",
        )
        .bind(username)
        .bind(role)
        .fetch_one(pool)
        .await
        .expect("insert test user")
    }

    #[tokio::test]
    async fn bootstrap_is_idempotent_and_preserves_existing_tuning() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        clear_users(&pool).await;
        let username = unique("idempotent-admin");
        insert_user(&pool, &username, "viewer").await;
        let config = config(Some(&username));
        let providers: Vec<String> = akc_verify::route_catalog()
            .providers()
            .map(ToOwned::to_owned)
            .collect();
        let provider = providers.first().expect("catalog has providers").clone();
        let day = Utc::now().date_naive();
        sqlx::query("DELETE FROM clone_semaphore WHERE id = 1")
            .execute(&pool)
            .await
            .expect("reset clone semaphore");
        sqlx::query("DELETE FROM provider_slot WHERE provider = $1")
            .bind(&provider)
            .execute(&pool)
            .await
            .expect("reset provider slot");
        sqlx::query("DELETE FROM validation_budget WHERE day = $1 AND provider = $2")
            .bind(day)
            .bind(&provider)
            .execute(&pool)
            .await
            .expect("reset validation budget");
        sqlx::query("DELETE FROM rate_limit WHERE scope = 'validation'")
            .execute(&pool)
            .await
            .expect("reset validation rate limit");

        bootstrap(&pool, &config).await.expect("first bootstrap");

        let clone_limit: i32 =
            sqlx::query_scalar("SELECT max_inflight FROM clone_semaphore WHERE id = 1")
                .fetch_one(&pool)
                .await
                .expect("read clone semaphore");
        assert_eq!(clone_limit, 2);

        let slots: BTreeMap<String, i32> =
            sqlx::query_as("SELECT provider, max_inflight FROM provider_slot")
                .fetch_all(&pool)
                .await
                .expect("read provider slots")
                .into_iter()
                .collect();
        for provider in &providers {
            assert_eq!(
                slots.get(provider),
                Some(&1),
                "provider {provider} must have one slot"
            );
        }

        let budgets: BTreeMap<String, (i32, i32)> = sqlx::query_as(
            "SELECT provider, used, \"limit\" FROM validation_budget WHERE day = $1",
        )
        .bind(day)
        .fetch_all(&pool)
        .await
        .expect("read validation budgets")
        .into_iter()
        .map(|(provider, used, limit)| (provider, (used, limit)))
        .collect();
        for provider in &providers {
            assert_eq!(
                budgets.get(provider),
                Some(&(0, 200)),
                "provider {provider} must have a fresh budget"
            );
        }

        let rate_rows: BTreeMap<String, (f64, f64, f64)> =
            sqlx::query_as("SELECT scope, tokens, refill_per_sec, burst FROM rate_limit")
                .fetch_all(&pool)
                .await
                .expect("read rate limits")
                .into_iter()
                .map(|(scope, tokens, refill, burst)| (scope, (tokens, refill, burst)))
                .collect();
        for scope in RATE_LIMIT_SCOPES {
            assert_eq!(
                rate_rows.get(scope),
                Some(&(2.0, 1.0, 2.0)),
                "scope {scope} must use conservative defaults"
            );
        }

        sqlx::query("UPDATE clone_semaphore SET max_inflight = 9 WHERE id = 1")
            .execute(&pool)
            .await
            .expect("tune clone semaphore");
        sqlx::query("UPDATE provider_slot SET max_inflight = 7 WHERE provider = $1")
            .bind(&provider)
            .execute(&pool)
            .await
            .expect("tune provider slot");
        sqlx::query(
            "UPDATE validation_budget SET used = 3, \"limit\" = 5
             WHERE day = $1 AND provider = $2",
        )
        .bind(day)
        .bind(&provider)
        .execute(&pool)
        .await
        .expect("tune validation budget");
        sqlx::query(
            "UPDATE rate_limit SET tokens = 5, refill_per_sec = 4, burst = 6
             WHERE scope = 'validation'",
        )
        .execute(&pool)
        .await
        .expect("tune rate limit");

        bootstrap(&pool, &config).await.expect("second bootstrap");

        assert_eq!(
            sqlx::query_scalar::<_, i32>("SELECT max_inflight FROM clone_semaphore WHERE id = 1")
                .fetch_one(&pool)
                .await
                .expect("read preserved clone semaphore"),
            9
        );
        assert_eq!(
            sqlx::query_scalar::<_, i32>(
                "SELECT max_inflight FROM provider_slot WHERE provider = $1"
            )
            .bind(&provider)
            .fetch_one(&pool)
            .await
            .expect("read preserved provider slot"),
            7
        );
        assert_eq!(
            sqlx::query_as::<_, (i32, i32)>(
                "SELECT used, \"limit\" FROM validation_budget
                 WHERE day = $1 AND provider = $2"
            )
            .bind(day)
            .bind(&provider)
            .fetch_one(&pool)
            .await
            .expect("read preserved validation budget"),
            (3, 5)
        );
        assert_eq!(
            sqlx::query_as::<_, (f64, f64, f64)>(
                "SELECT tokens, refill_per_sec, burst FROM rate_limit
                 WHERE scope = 'validation'"
            )
            .fetch_one(&pool)
            .await
            .expect("read preserved rate limit"),
            (5.0, 4.0, 6.0)
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sentinel")
                .fetch_one(&pool)
                .await
                .expect("sentinel stays singleton"),
            1
        );

        sqlx::query("UPDATE clone_semaphore SET max_inflight = 2 WHERE id = 1")
            .execute(&pool)
            .await
            .expect("restore clone semaphore");
        sqlx::query("UPDATE provider_slot SET max_inflight = 1 WHERE provider = $1")
            .bind(&provider)
            .execute(&pool)
            .await
            .expect("restore provider slot");
        sqlx::query(
            "UPDATE validation_budget SET used = 0, \"limit\" = 200
             WHERE day = $1 AND provider = $2",
        )
        .bind(day)
        .bind(&provider)
        .execute(&pool)
        .await
        .expect("restore validation budget");
        sqlx::query(
            "UPDATE rate_limit SET tokens = 2, refill_per_sec = 1, burst = 2
             WHERE scope = 'validation'",
        )
        .execute(&pool)
        .await
        .expect("restore validation rate limit");

        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn bootstrap_creates_a_decryptable_sentinel_and_rejects_tampering() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        sqlx::query("DELETE FROM sentinel")
            .execute(&pool)
            .await
            .expect("clear old sentinel");
        clear_users(&pool).await;
        let username = unique("sentinel-admin");
        insert_user(&pool, &username, "viewer").await;
        let config = config(Some(&username));

        bootstrap(&pool, &config).await.expect("bootstrap sentinel");
        let row = sqlx::query("SELECT ciphertext, key_id FROM sentinel WHERE id = 1")
            .fetch_one(&pool)
            .await
            .expect("read sentinel");
        let ciphertext: String = row.try_get("ciphertext").expect("sentinel ciphertext");
        let key_id: String = row.try_get("key_id").expect("sentinel key id");
        assert_eq!(key_id, "default");
        assert_eq!(Sealer::new(SECRET).open(&ciphertext), SENTINEL_PLAINTEXT);

        sqlx::query("UPDATE sentinel SET ciphertext = 'tampered' WHERE id = 1")
            .execute(&pool)
            .await
            .expect("tamper sentinel");
        let error = bootstrap(&pool, &config)
            .await
            .expect_err("tampered sentinel must fail fast");
        match error {
            StoreError::Invalid(message) => {
                assert!(
                    message.to_ascii_lowercase().contains("sentinel"),
                    "unexpected error: {message}"
                );
            }
            other => panic!("expected StoreError::Invalid, got {other:?}"),
        }

        sqlx::query("DELETE FROM sentinel")
            .execute(&pool)
            .await
            .expect("restore sentinel state");
        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn configured_admin_is_promoted_even_when_another_admin_exists() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        clear_users(&pool).await;
        let existing_admin = unique("existing-admin");
        let configured = unique("configured-admin");
        insert_user(&pool, &existing_admin, "admin").await;
        insert_user(&pool, &configured, "operator").await;

        bootstrap(&pool, &config(Some(&configured)))
            .await
            .expect("promote configured admin");

        for username in [&existing_admin, &configured] {
            assert_eq!(
                sqlx::query_scalar::<_, String>("SELECT role FROM \"user\" WHERE username = $1")
                    .bind(username)
                    .fetch_one(&pool)
                    .await
                    .expect("read promoted role"),
                "admin"
            );
        }

        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn configured_missing_admin_is_an_error_without_fallback() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        clear_users(&pool).await;
        let sole_user = unique("not-the-config");
        insert_user(&pool, &sole_user, "viewer").await;
        let missing = unique("missing-admin");

        let error = bootstrap(&pool, &config(Some(&missing)))
            .await
            .expect_err("a configured missing admin must fail");
        match error {
            StoreError::Invalid(message) => assert!(
                message.contains(&missing),
                "error must name the missing user: {message}"
            ),
            other => panic!("expected StoreError::Invalid, got {other:?}"),
        }
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT role FROM \"user\" WHERE username = $1")
                .bind(&sole_user)
                .fetch_one(&pool)
                .await
                .expect("read unaffected role"),
            "viewer"
        );

        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn sole_user_is_promoted_without_configuration() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        clear_users(&pool).await;
        let username = unique("sole-user");
        insert_user(&pool, &username, "viewer").await;

        bootstrap(&pool, &config(None))
            .await
            .expect("promote the sole user");

        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT role FROM \"user\" WHERE username = $1")
                .bind(&username)
                .fetch_one(&pool)
                .await
                .expect("read sole user role"),
            "admin"
        );

        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn existing_admin_suppresses_sole_user_fallback() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        sqlx::query("DELETE FROM sentinel")
            .execute(&pool)
            .await
            .expect("clear old sentinel");
        clear_users(&pool).await;
        let admin = unique("existing-admin");
        let viewer = unique("kept-viewer");
        insert_user(&pool, &admin, "admin").await;
        insert_user(&pool, &viewer, "viewer").await;

        bootstrap(&pool, &config(None))
            .await
            .expect("leave the existing admin in place");

        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT role FROM \"user\" WHERE username = $1")
                .bind(&viewer)
                .fetch_one(&pool)
                .await
                .expect("read viewer role"),
            "viewer"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sentinel")
                .fetch_one(&pool)
                .await
                .expect("existing-admin bootstrap must still seed the sentinel"),
            1
        );

        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn upsert_admin_sets_role_on_insert_and_update() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        clear_users(&pool).await;
        let username = unique("upsert-admin");

        upsert_admin(&pool, &username, "hash-one")
            .await
            .expect("insert admin");
        assert_eq!(
            sqlx::query_as::<_, (String, String)>(
                "SELECT role, password_hash FROM \"user\" WHERE username = $1"
            )
            .bind(&username)
            .fetch_one(&pool)
            .await
            .expect("read inserted admin"),
            ("admin".to_owned(), "hash-one".to_owned())
        );

        sqlx::query("UPDATE \"user\" SET role = 'viewer' WHERE username = $1")
            .bind(&username)
            .execute(&pool)
            .await
            .expect("demote for update test");
        upsert_admin(&pool, &username, "hash-two")
            .await
            .expect("update admin");
        assert_eq!(
            sqlx::query_as::<_, (String, String)>(
                "SELECT role, password_hash FROM \"user\" WHERE username = $1"
            )
            .bind(&username)
            .fetch_one(&pool)
            .await
            .expect("read updated admin"),
            ("admin".to_owned(), "hash-two".to_owned())
        );

        clear_users(&pool).await;
        guard.commit().await.expect("release task7 test lock");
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

    async fn seed_finding(
        pool: &PgPool,
        run_id: &str,
        ordinal: i32,
        validation_status: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO finding
                 (run_id, repo, path, line, scope, fingerprint, provider,
                  validation_status)
             VALUES ($1, 'task7/repo', $2, $3, 'head', $4, 'openai', $5)
             RETURNING id",
        )
        .bind(run_id)
        .bind(format!("src/task7-{ordinal}.rs"))
        .bind(ordinal)
        .bind(format!("{run_id}-fingerprint-{ordinal}"))
        .bind(validation_status)
        .fetch_one(pool)
        .await
        .expect("insert test finding")
    }

    async fn insert_group(
        pool: &PgPool,
        base_key: &str,
        generation: i64,
        mode: &str,
        state: &str,
        provider: &str,
        fingerprint: &str,
    ) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO validationgroup
                 (base_key, generation, probe_group, pipeline_mode, provider,
                  fingerprint, route_options_hash, route_context_hash, mode,
                  state)
             VALUES ($1, $2, $3, 'queue', $4, $5, 'options', 'context', $6, $7)
             RETURNING id",
        )
        .bind(base_key)
        .bind(generation)
        .bind(format!("{base_key}:{generation}"))
        .bind(provider)
        .bind(fingerprint)
        .bind(mode)
        .bind(state)
        .fetch_one(pool)
        .await
        .expect("insert validation group")
    }

    async fn insert_member(pool: &PgPool, group_id: i64, running_id: &str, finding_id: i64) {
        sqlx::query(
            "INSERT INTO validationmember (group_id, finding_id, run_id, state)
             VALUES ($1, $2, $3, 'queued')",
        )
        .bind(group_id)
        .bind(finding_id)
        .bind(running_id)
        .execute(pool)
        .await
        .expect("insert validation member");
    }

    async fn seed_many_findings(pool: &PgPool, run_id: &str, label: &str, count: i32) -> Vec<i64> {
        sqlx::query_scalar(
            "INSERT INTO finding
                 (run_id, repo, path, line, scope, fingerprint, provider,
                  validation_status)
             SELECT $1, 'task7/repo', 'src/task7-' || $2 || '-' || value,
                    value, 'head', $3 || value, 'openai', ''
             FROM generate_series(1, $4) AS value
             RETURNING id",
        )
        .bind(run_id)
        .bind(label)
        .bind(format!("{run_id}-{label}-"))
        .bind(count)
        .fetch_all(pool)
        .await
        .expect("insert many findings")
    }

    async fn queue_findings_as_members(pool: &PgPool, group_id: i64, run_id: &str, label: &str) {
        sqlx::query(
            "INSERT INTO validationmember (group_id, finding_id, run_id, state)
             SELECT $1, id, $2, 'queued'
             FROM finding
             WHERE run_id = $2 AND path LIKE 'src/task7-' || $3 || '-%'",
        )
        .bind(group_id)
        .bind(run_id)
        .bind(label)
        .execute(pool)
        .await
        .expect("queue findings as validation members");
    }

    async fn install_member_batch_guard(pool: &PgPool) {
        sqlx::query("DROP TRIGGER IF EXISTS task7_member_batch_guard ON validationmember")
            .execute(pool)
            .await
            .expect("drop old member batch guard trigger");
        sqlx::query("DROP FUNCTION IF EXISTS task7_member_batch_guard_trigger() CASCADE")
            .execute(pool)
            .await
            .expect("drop old member batch guard function");
        sqlx::query(
            r#"
            CREATE FUNCTION task7_member_batch_guard_trigger()
            RETURNS trigger
            LANGUAGE plpgsql
            AS $$
            BEGIN
                IF (SELECT count(*) FROM batch_rows) > 50 THEN
                    RAISE EXCEPTION 'validationmember batch exceeded 50 rows';
                END IF;
                RETURN NULL;
            END;
            $$;
            "#,
        )
        .execute(pool)
        .await
        .expect("create member batch guard function");
        sqlx::query(
            "CREATE TRIGGER task7_member_batch_guard
             AFTER UPDATE ON validationmember
             REFERENCING NEW TABLE AS batch_rows
             FOR EACH STATEMENT
             EXECUTE FUNCTION task7_member_batch_guard_trigger()",
        )
        .execute(pool)
        .await
        .expect("create member batch guard trigger");
    }

    async fn remove_member_batch_guard(pool: &PgPool) {
        sqlx::query("DROP TRIGGER IF EXISTS task7_member_batch_guard ON validationmember")
            .execute(pool)
            .await
            .expect("drop member batch guard trigger");
        sqlx::query("DROP FUNCTION IF EXISTS task7_member_batch_guard_trigger() CASCADE")
            .execute(pool)
            .await
            .expect("drop member batch guard function");
    }

    #[tokio::test]
    async fn reconcile_requeues_expired_pipeline_and_group_claims() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        let run_id = unique("expired-run");
        let job_token = Uuid::new_v4();
        let group_token = Uuid::new_v4();
        let base_key = format!("{run_id}:base");
        let job_id: i64 = sqlx::query_scalar(
            "INSERT INTO pipelinejob
                 (run_id, stage, dedupe_key, payload, state, claim_token,
                  lease_epoch, delivery_attempts, failure_attempts,
                  lease_until, claimed_by)
             VALUES ($1, 'scan', $2, '{}'::jsonb, 'claimed', $3,
                     7, 3, 2, now() - interval '1 minute', 'dead-worker')
             RETURNING id",
        )
        .bind(&run_id)
        .bind(format!("{run_id}:scan"))
        .bind(job_token)
        .fetch_one(&pool)
        .await
        .expect("insert expired pipeline job");
        let group_id = insert_group(
            &pool,
            &base_key,
            41,
            "auto",
            "claimed",
            "openai",
            &format!("{run_id}:fingerprint"),
        )
        .await;
        sqlx::query(
            "UPDATE validationgroup
             SET claim_token = $2, lease_epoch = 9, delivery_attempts = 4,
                 failure_attempts = 3, lease_until = now() - interval '1 minute',
                 claimed_by = 'dead-worker'
             WHERE id = $1",
        )
        .bind(group_id)
        .bind(group_token)
        .execute(&pool)
        .await
        .expect("expire validation group claim");

        reconcile(&pool).await.expect("reconcile expired claims");

        let job = sqlx::query(
            "SELECT state, claim_token, lease_epoch, delivery_attempts,
                    failure_attempts, lease_until, claimed_by,
                    available_at <= now() AS available
             FROM pipelinejob WHERE id = $1",
        )
        .bind(job_id)
        .fetch_one(&pool)
        .await
        .expect("read requeued pipeline job");
        assert_eq!(job.get::<String, _>("state"), "queued");
        assert_eq!(job.get::<Option<Uuid>, _>("claim_token"), None);
        assert_eq!(job.get::<i64, _>("lease_epoch"), 7);
        assert_eq!(job.get::<i32, _>("delivery_attempts"), 3);
        assert_eq!(job.get::<i32, _>("failure_attempts"), 2);
        assert_eq!(
            job.get::<Option<chrono::DateTime<Utc>>, _>("lease_until"),
            None
        );
        assert_eq!(job.get::<String, _>("claimed_by"), "");
        assert!(job.get::<bool, _>("available"));

        let group = sqlx::query(
            "SELECT state, claim_token, generation, lease_epoch,
                    delivery_attempts, failure_attempts, lease_until, claimed_by
             FROM validationgroup WHERE id = $1",
        )
        .bind(group_id)
        .fetch_one(&pool)
        .await
        .expect("read requeued validation group");
        assert_eq!(group.get::<String, _>("state"), "queued");
        assert_eq!(group.get::<Option<Uuid>, _>("claim_token"), None);
        assert_eq!(group.get::<i64, _>("generation"), 41);
        assert_eq!(group.get::<i64, _>("lease_epoch"), 9);
        assert_eq!(group.get::<i32, _>("delivery_attempts"), 4);
        assert_eq!(group.get::<i32, _>("failure_attempts"), 3);
        assert_eq!(
            group.get::<Option<chrono::DateTime<Utc>>, _>("lease_until"),
            None
        );
        assert_eq!(group.get::<String, _>("claimed_by"), "");

        sqlx::query("DELETE FROM validationgroup WHERE base_key = $1")
            .bind(&base_key)
            .execute(&pool)
            .await
            .expect("clean validation group");
        sqlx::query("DELETE FROM pipelinejob WHERE run_id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean pipeline job");
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn reconcile_migrates_terminal_auto_members_and_cancels_manual_members() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        let run_id = unique("terminal-run");
        seed_run(&pool, &run_id).await;
        let auto_finding = seed_finding(&pool, &run_id, 1, "").await;
        let manual_finding = seed_finding(&pool, &run_id, 2, "").await;
        let auto_base = format!("{run_id}:auto");
        let manual_base = format!("{run_id}:manual");
        let auto_generation: i64 =
            sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
                .fetch_one(&pool)
                .await
                .expect("allocate auto generation");
        let manual_generation: i64 =
            sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
                .fetch_one(&pool)
                .await
                .expect("allocate manual generation");
        let auto_group = insert_group(
            &pool,
            &auto_base,
            auto_generation,
            "auto",
            "done",
            "openai",
            &format!("{run_id}:auto-fingerprint"),
        )
        .await;
        let manual_group = insert_group(
            &pool,
            &manual_base,
            manual_generation,
            "manual",
            "dead",
            "openai",
            &format!("{run_id}:manual-fingerprint"),
        )
        .await;
        insert_member(&pool, auto_group, &run_id, auto_finding).await;
        insert_member(&pool, manual_group, &run_id, manual_finding).await;

        reconcile(&pool).await.expect("reconcile terminal groups");

        let new_auto: (i64, i64, String) = sqlx::query_as(
            "SELECT id, generation, probe_group FROM validationgroup
             WHERE base_key = $1 AND state = 'queued'",
        )
        .bind(&auto_base)
        .fetch_one(&pool)
        .await
        .expect("find migrated auto group");
        assert!(
            new_auto.1 > auto_generation,
            "the recovery group must use a higher generation"
        );
        assert_eq!(new_auto.2, format!("{auto_base}:{}", new_auto.1));
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM validationmember
                 WHERE group_id = $1 AND finding_id = $2"
            )
            .bind(auto_group)
            .bind(auto_finding)
            .fetch_one(&pool)
            .await
            .expect("read old auto member"),
            "cancelled"
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM validationmember
                 WHERE group_id = $1 AND finding_id = $2"
            )
            .bind(new_auto.0)
            .bind(auto_finding)
            .fetch_one(&pool)
            .await
            .expect("read migrated auto member"),
            "queued"
        );

        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM validationmember
                 WHERE group_id = $1 AND finding_id = $2"
            )
            .bind(manual_group)
            .bind(manual_finding)
            .fetch_one(&pool)
            .await
            .expect("read manual member"),
            "cancelled"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM validationgroup WHERE base_key = $1"
            )
            .bind(&manual_base)
            .fetch_one(&pool)
            .await
            .expect("manual groups must not be cloned"),
            1
        );

        sqlx::query("DELETE FROM validationgroup WHERE base_key = $1 OR base_key = $2")
            .bind(&auto_base)
            .bind(&manual_base)
            .execute(&pool)
            .await
            .expect("clean validation groups");
        sqlx::query("DELETE FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean findings");
        sqlx::query("DELETE FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean run");
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn reconcile_batches_terminal_member_recovery_and_reuses_the_active_destination() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        let run_id = unique("terminal-batch-run");
        seed_run(&pool, &run_id).await;
        let auto_base = format!("{run_id}:auto-batch");
        let manual_base = format!("{run_id}:manual-batch");
        let auto_terminal_generation: i64 =
            sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
                .fetch_one(&pool)
                .await
                .expect("allocate terminal auto generation");
        let auto_active_generation: i64 =
            sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
                .fetch_one(&pool)
                .await
                .expect("allocate active auto generation");
        let manual_generation: i64 =
            sqlx::query_scalar("SELECT nextval('validation_generation_seq')")
                .fetch_one(&pool)
                .await
                .expect("allocate manual generation");
        let auto_terminal = insert_group(
            &pool,
            &auto_base,
            auto_terminal_generation,
            "auto",
            "done",
            "openai",
            &format!("{run_id}:auto-batch-fingerprint"),
        )
        .await;
        let auto_active = insert_group(
            &pool,
            &auto_base,
            auto_active_generation,
            "auto",
            "queued",
            "openai",
            &format!("{run_id}:auto-batch-fingerprint"),
        )
        .await;
        let manual_group = insert_group(
            &pool,
            &manual_base,
            manual_generation,
            "manual",
            "dead",
            "openai",
            &format!("{run_id}:manual-batch-fingerprint"),
        )
        .await;

        seed_many_findings(&pool, &run_id, "auto-batch", 100).await;
        seed_many_findings(&pool, &run_id, "manual-batch", 100).await;
        queue_findings_as_members(&pool, auto_terminal, &run_id, "auto-batch").await;
        queue_findings_as_members(&pool, manual_group, &run_id, "manual-batch").await;
        install_member_batch_guard(&pool).await;

        let reconciled = reconcile(&pool).await;
        remove_member_batch_guard(&pool).await;
        reconciled.expect("reconcile terminal member batches");

        let auto_queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'queued'",
        )
        .bind(auto_terminal)
        .fetch_one(&pool)
        .await
        .expect("count terminal auto queued members");
        let auto_cancelled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'cancelled'",
        )
        .bind(auto_terminal)
        .fetch_one(&pool)
        .await
        .expect("count terminal auto cancelled members");
        let auto_copied: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'queued'",
        )
        .bind(auto_active)
        .fetch_one(&pool)
        .await
        .expect("count active destination members");
        let auto_revision: i64 =
            sqlx::query_scalar("SELECT member_revision FROM validationgroup WHERE id = $1")
                .bind(auto_active)
                .fetch_one(&pool)
                .await
                .expect("read active destination revision");
        let auto_groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE base_key = $1")
                .bind(&auto_base)
                .fetch_one(&pool)
                .await
                .expect("count auto groups");
        assert_eq!(auto_queued, 0);
        assert_eq!(auto_cancelled, 100);
        assert_eq!(auto_copied, 100);
        assert_eq!(auto_revision, 100);
        assert_eq!(auto_groups, 2, "recovery must reuse the active destination");

        let manual_queued: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'queued'",
        )
        .bind(manual_group)
        .fetch_one(&pool)
        .await
        .expect("count terminal manual queued members");
        let manual_cancelled: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM validationmember
             WHERE group_id = $1 AND state = 'cancelled'",
        )
        .bind(manual_group)
        .fetch_one(&pool)
        .await
        .expect("count terminal manual cancelled members");
        let manual_groups: i64 =
            sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE base_key = $1")
                .bind(&manual_base)
                .fetch_one(&pool)
                .await
                .expect("count manual groups");
        assert_eq!(manual_queued, 0);
        assert_eq!(manual_cancelled, 100);
        assert_eq!(manual_groups, 1, "manual recovery must not clone");

        sqlx::query("DELETE FROM validationgroup WHERE base_key = $1 OR base_key = $2")
            .bind(&auto_base)
            .bind(&manual_base)
            .execute(&pool)
            .await
            .expect("clean validation groups");
        sqlx::query("DELETE FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean findings");
        sqlx::query("DELETE FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean run");
        guard.commit().await.expect("release task7 test lock");
    }

    #[tokio::test]
    async fn reconcile_clears_only_checking_findings_without_an_active_group() {
        let Some(pool) = test_pool().await else {
            return;
        };
        let guard = serialize(&pool).await;
        let run_id = unique("checking-run");
        seed_run(&pool, &run_id).await;
        let orphan = seed_finding(&pool, &run_id, 1, "CHECKING").await;
        let grouped = seed_finding(&pool, &run_id, 2, "CHECKING").await;
        let base_key = format!("{run_id}:active");
        let group = insert_group(
            &pool,
            &base_key,
            77,
            "auto",
            "queued",
            "openai",
            &format!("{run_id}:active-fingerprint"),
        )
        .await;
        insert_member(&pool, group, &run_id, grouped).await;

        reconcile(&pool).await.expect("clear stale checking rows");

        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT validation_status FROM finding WHERE id = $1")
                .bind(orphan)
                .fetch_one(&pool)
                .await
                .expect("read orphan status"),
            ""
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT validation_status FROM finding WHERE id = $1")
                .bind(grouped)
                .fetch_one(&pool)
                .await
                .expect("read grouped status"),
            "CHECKING"
        );

        sqlx::query("DELETE FROM validationgroup WHERE base_key = $1")
            .bind(&base_key)
            .execute(&pool)
            .await
            .expect("clean validation group");
        sqlx::query("DELETE FROM finding WHERE run_id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean findings");
        sqlx::query("DELETE FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .execute(&pool)
            .await
            .expect("clean run");
        guard.commit().await.expect("release task7 test lock");
    }
}
