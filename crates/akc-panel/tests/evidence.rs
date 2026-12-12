//! Evidence persistence contract for `akc-panel::evidence` (Task 4.4).
//!
//! `cargo test` is hermetic: the pure tests (strength, cache keys, result
//! projection) always run.  The PostgreSQL tests run only when
//! `AKC_TEST_DATABASE_URL` points at a disposable PostgreSQL 16 database; they
//! print the reason and return otherwise.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use akc_panel::db::Db;
use akc_panel::evidence::{
    ADAPTER_VERSION, AuthStatus, CapabilityStatus, Credential, EVIDENCE_CAPABILITY_PROVEN,
    EVIDENCE_LADDER, EVIDENCE_NONE, EVIDENCE_REJECTED, EVIDENCE_UNREACHED, EVIDENCE_VALID,
    EVIDENCE_VERSION, MIN_REUSABLE_STRENGTH, ProbeOutcome, Protocol, PublicStatus, QuotaStatus,
    RouteEvidence, RouteEvidenceRecord, RouteOrigin, RouteSpec, StoredEvidence, ValidationScope,
    cache_key_for, evidence_cache_key, evidence_result, evidence_strength, options_fingerprint,
    persist_route_evidence, reusable_evidence, route_key, stored_evidence_strength,
};
use serde_json::json;
use sqlx::PgPool;
use tokio::task::JoinSet;

// ---------------------------------------------------------------------------
// Pure tests (no database required)
// ---------------------------------------------------------------------------

fn openai_route() -> RouteSpec {
    RouteSpec {
        provider_id: "openai".to_owned(),
        family: "openai".to_owned(),
        preset_id: "openai".to_owned(),
        region: String::new(),
        plan: "vendor".to_owned(),
        protocol: Protocol::OpenAiChat,
        base_url: "https://api.openai.com/v1/chat/completions".to_owned(),
        auth_endpoint: String::new(),
        models_endpoint: String::new(),
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    }
}

fn stored_row(
    auth: &str,
    capability: &str,
    quota: &str,
    method: &str,
    http: u16,
) -> StoredEvidence {
    StoredEvidence {
        id: 1,
        credential_id: 1,
        route_id: 1,
        cache_key: "cache-key".to_owned(),
        options_fingerprint: options_fingerprint(None),
        adapter_version: ADAPTER_VERSION.to_owned(),
        evidence_version: EVIDENCE_VERSION.to_owned(),
        method: method.to_owned(),
        endpoint: "https://openai.example.test/v1/models".to_owned(),
        http_status: http,
        latency_ms: 42,
        auth_status: auth.to_owned(),
        capability_status: capability.to_owned(),
        quota_status: quota.to_owned(),
        quota_limit: "1000".to_owned(),
        quota_used: "10".to_owned(),
        quota_remaining: "990".to_owned(),
        quota_kind: "tokens".to_owned(),
        quota_raw: "{\"remaining\": 990}".to_owned(),
        attempts: vec![ProbeOutcome::new(http)],
        response_preview_redacted: "redacted".to_owned(),
        error_redacted: String::new(),
        checked_at: None,
        expires_at: None,
    }
}

#[test]
fn strength_ladder_is_stable_and_matches_akc_verify() {
    // The ladder itself came from `akc-verify` and must not be renumbered.
    assert_eq!(
        EVIDENCE_LADDER,
        [
            EVIDENCE_NONE,
            EVIDENCE_UNREACHED,
            EVIDENCE_REJECTED,
            EVIDENCE_VALID,
            EVIDENCE_CAPABILITY_PROVEN
        ]
    );
    assert_eq!(MIN_REUSABLE_STRENGTH, EVIDENCE_REJECTED);

    let cases = [
        (
            "AUTH_VALID",
            "CAPABILITY_OK",
            "models",
            200,
            EVIDENCE_CAPABILITY_PROVEN,
        ),
        (
            "AUTH_VALID",
            "CAPABILITY_RESTRICTED",
            "models",
            200,
            EVIDENCE_VALID,
        ),
        ("AUTH_VALID", "", "none", 0, EVIDENCE_VALID),
        (
            "AUTH_INVALID",
            "CAPABILITY_UNPROVEN",
            "models",
            401,
            EVIDENCE_REJECTED,
        ),
        (
            "AUTH_FORBIDDEN",
            "CAPABILITY_UNPROVEN",
            "manual_models",
            403,
            EVIDENCE_REJECTED,
        ),
        (
            "AUTH_INVALID",
            "CAPABILITY_UNPROVEN",
            "models",
            0,
            EVIDENCE_UNREACHED,
        ),
        (
            "AUTH_INVALID",
            "CAPABILITY_UNPROVEN",
            "quota",
            200,
            EVIDENCE_UNREACHED,
        ),
        (
            "AUTH_INVALID",
            "CAPABILITY_UNPROVEN",
            "none",
            401,
            EVIDENCE_UNREACHED,
        ),
        (
            "AUTH_UNCHECKED",
            "CAPABILITY_UNPROVEN",
            "",
            0,
            EVIDENCE_NONE,
        ),
    ];
    for (auth, capability, method, http, expected) in cases {
        assert_eq!(
            stored_evidence_strength(auth, capability, method, http),
            expected,
            "{auth}/{capability}/{method}/{http}"
        );
    }

    // Same answer as the pure `akc-verify` ladder on the derived facts.
    assert_eq!(
        stored_evidence_strength("AUTH_INVALID", "CAPABILITY_UNPROVEN", "models", 401),
        evidence_strength(&akc_panel::evidence::EvidenceFacts::new(
            "INVALID",
            "AUTH_INVALID",
            "CAPABILITY_UNPROVEN",
            "models",
            401
        ))
    );
}

#[test]
fn route_key_and_cache_key_are_stable_versioned_hashes() {
    let credential = Credential::new(7, "openai", "fp123");
    let route = openai_route();

    // Golden from `akc-verify`'s `credential_service._route_key` port.
    let key = route_key("openai", "fp123", &route);
    assert_eq!(key, "72407de06fc0a0d7b05220ca04b82bffec2ed237");
    assert_eq!(key.len(), 40);
    assert!(key.chars().all(|character| character.is_ascii_hexdigit()));

    assert_eq!(ADAPTER_VERSION, "v2");
    assert_eq!(EVIDENCE_VERSION, "1");

    let cache_key = cache_key_for(&credential, &route, None);
    assert_eq!(
        cache_key,
        evidence_cache_key("openai", "fp123", &key, None),
        "cache_key_for must compose route_key and evidence_cache_key"
    );
    assert_eq!(cache_key.len(), 64);
    assert_eq!(cache_key_for(&credential, &route, None), cache_key);

    // An empty options object is identical to no options.
    assert_eq!(
        cache_key_for(&credential, &route, Some(&json!({}))),
        cache_key
    );

    // Options, family, fingerprint and route all change the identity.
    let quota_options = json!({"mode": "quota", "headers": {"X-Test": "a b"}});
    assert_ne!(
        cache_key_for(&credential, &route, Some(&quota_options)),
        cache_key
    );
    let other_credential = Credential::new(8, "openai", "fp456");
    assert_ne!(cache_key_for(&other_credential, &route, None), cache_key);
    let mut other_route = route.clone();
    other_route.base_url = "https://relay.example.test/v1/chat/completions".to_owned();
    assert_ne!(cache_key_for(&credential, &other_route, None), cache_key);

    // The evidence/adaptor versions are part of the hashed payload; the Python
    // goldens for the empty and non-empty options objects are stable.
    assert_eq!(
        options_fingerprint(None),
        "44136fa355b3678a1146ad16f7e8649e"
    );
    assert_eq!(
        evidence_cache_key("openai", "fp123", "rk456", None),
        "fd4914bccf0eec6b5b3a98b063622d36469b1bb9791c9532c810c483f6988ff5"
    );
    let golden_options = json!({
        "mode": "quota",
        "headers": {"X-Test": "a b"},
        "endpoint": "https://example.test/v1/models",
    });
    assert_eq!(
        evidence_cache_key("openai", "fp123", "rk456", Some(&golden_options)),
        "5b7a6b412c4e584ce04673a2d414c04637efb1b435ca7356ccadf7fdae8b4472"
    );
}

#[test]
fn evidence_result_projects_public_status_and_attempts() {
    let valid = evidence_result(&stored_row(
        "AUTH_VALID",
        "CAPABILITY_OK",
        "QUOTA_NOT_APPLICABLE",
        "models",
        200,
    ));
    assert_eq!(valid.status, PublicStatus::Valid);
    assert_eq!(valid.strength, EVIDENCE_CAPABILITY_PROVEN);
    assert_eq!(valid.attempts, vec![ProbeOutcome::new(200)]);
    assert_eq!(valid.cache_key, "cache-key");
    assert_eq!(valid.method, "models");
    assert_eq!(valid.quota_status, QuotaStatus::NotApplicable);
    assert_eq!(valid.quota_remaining, "990");

    let no_quota = evidence_result(&stored_row(
        "AUTH_VALID",
        "CAPABILITY_UNPROVEN",
        "QUOTA_EXHAUSTED",
        "quota",
        200,
    ));
    assert_eq!(no_quota.status, PublicStatus::ValidNoQuota);
    assert_eq!(no_quota.strength, EVIDENCE_VALID);

    let invalid = evidence_result(&stored_row(
        "AUTH_INVALID",
        "CAPABILITY_UNPROVEN",
        "QUOTA_NOT_APPLICABLE",
        "models",
        401,
    ));
    assert_eq!(invalid.status, PublicStatus::Invalid);
    assert_eq!(invalid.strength, EVIDENCE_REJECTED);

    let pending = evidence_result(&stored_row(
        "AUTH_UNCHECKED",
        "CAPABILITY_UNPROVEN",
        "QUOTA_NOT_APPLICABLE",
        "none",
        0,
    ));
    assert_eq!(pending.status, PublicStatus::Pending);
    assert_eq!(pending.strength, EVIDENCE_NONE);
}

// ---------------------------------------------------------------------------
// PostgreSQL integration tests (opt-in through AKC_TEST_DATABASE_URL)
// ---------------------------------------------------------------------------

fn test_database_url() -> Option<String> {
    match std::env::var("AKC_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            // Print directly instead of using `eprintln!`: the test harness
            // captures print macros for passing tests, and the skip reason must
            // stay visible in a plain `cargo test` run.
            let _ = writeln!(
                std::io::stderr(),
                "SKIP: AKC_TEST_DATABASE_URL is not set; PostgreSQL evidence tests were not run. \
                 Set it to a disposable PostgreSQL 16 database URL to run them."
            );
            None
        }
    }
}

async fn connect_migrated() -> Option<Db> {
    let url = test_database_url()?;
    let db = Db::connect(&url)
        .await
        .expect("connect to AKC_TEST_DATABASE_URL");
    db.migrate().await.expect("apply panel migrations");
    Some(db)
}

fn unique(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock is after the Unix epoch")
        .as_nanos();
    format!("{prefix}-{nanos}-{counter}")
}

fn route_spec(provider: &str) -> RouteSpec {
    RouteSpec {
        provider_id: provider.to_owned(),
        family: provider.to_owned(),
        preset_id: provider.to_owned(),
        region: String::new(),
        plan: "vendor".to_owned(),
        protocol: Protocol::OpenAiChat,
        base_url: format!("https://{provider}.example.test/v1/chat/completions"),
        auth_endpoint: format!("https://{provider}.example.test/v1/models"),
        models_endpoint: String::new(),
        models_unauthenticated: false,
        supported: true,
        route_origin: RouteOrigin::Official,
        adapter_version: "v2".to_owned(),
    }
}

async fn insert_credential(pool: &PgPool, provider: &str) -> Credential {
    let family = unique("family");
    let fingerprint = unique("fingerprint");
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO credential (family, fingerprint, detected_provider)
         VALUES ($1, $2, $3)
         RETURNING id",
    )
    .bind(&family)
    .bind(&fingerprint)
    .bind(provider)
    .fetch_one(pool)
    .await
    .expect("insert credential");
    Credential::new(id, family, fingerprint)
}

fn rejected_record(provider: &str) -> RouteEvidenceRecord {
    let mut route = RouteEvidence::new(provider);
    route.checked = true;
    route.auth_status = AuthStatus::Invalid;
    route.capability_status = CapabilityStatus::Unproven;
    route.attempts = vec![ProbeOutcome::new(401)];
    let mut record = RouteEvidenceRecord::new("models", route);
    record.endpoint = format!("https://{provider}.example.test/v1/chat/completions");
    record.http_status = 401;
    record.latency_ms = 11;
    record
}

fn valid_record(provider: &str) -> RouteEvidenceRecord {
    let mut route = RouteEvidence::new(provider);
    route.checked = true;
    route.auth_status = AuthStatus::Valid;
    route.capability_status = CapabilityStatus::Ok;
    route.attempts = vec![ProbeOutcome::new(200), ProbeOutcome::new(200)];
    let mut record = RouteEvidenceRecord::new("models", route);
    record.endpoint = format!("https://{provider}.example.test/v1/chat/completions");
    record.http_status = 200;
    record.latency_ms = 37;
    record.quota_limit = "1000".to_owned();
    record.quota_used = "10".to_owned();
    record.quota_remaining = "990".to_owned();
    record
}

fn unprobed_record(provider: &str) -> RouteEvidenceRecord {
    let route = RouteEvidence::new(provider);
    RouteEvidenceRecord::new("none", route)
}

/// Build a record whose [`stored_evidence_strength`] is exactly `strength`.
///
/// Used to compare the SQL UPSERT guard with the Rust ladder for every pair of
/// strengths.
fn record_for_strength(provider: &str, strength: u8, marker: &str) -> RouteEvidenceRecord {
    let (auth_status, capability_status, method, http_status) = match strength {
        EVIDENCE_CAPABILITY_PROVEN => (AuthStatus::Valid, CapabilityStatus::Ok, "models", 200),
        EVIDENCE_VALID => (
            AuthStatus::Valid,
            CapabilityStatus::Restricted,
            "models",
            200,
        ),
        EVIDENCE_REJECTED => (
            AuthStatus::Invalid,
            CapabilityStatus::Unproven,
            "models",
            401,
        ),
        EVIDENCE_UNREACHED => (
            AuthStatus::Invalid,
            CapabilityStatus::Unproven,
            "quota",
            200,
        ),
        _ => (AuthStatus::Unchecked, CapabilityStatus::Unproven, "none", 0),
    };
    let mut route = RouteEvidence::new(provider);
    route.checked = true;
    route.auth_status = auth_status;
    route.capability_status = capability_status;
    route.attempts = vec![ProbeOutcome::new(http_status)];
    let mut record = RouteEvidenceRecord::new(method, route);
    record.endpoint = marker.to_owned();
    record.http_status = http_status;
    record
}

async fn cleanup(pool: &PgPool, credential: &Credential, route: &RouteSpec) {
    let key = route_key(&credential.family, &credential.fingerprint, route);
    let _ = sqlx::query("DELETE FROM validationrecord WHERE credential_id = $1")
        .bind(credential.id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM verificationevidence WHERE credential_id = $1")
        .bind(credential.id)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM credentialroute WHERE route_key = $1")
        .bind(&key)
        .execute(pool)
        .await;
    let _ = sqlx::query("DELETE FROM credential WHERE id = $1")
        .bind(credential.id)
        .execute(pool)
        .await;
}

#[tokio::test]
async fn postgres_concurrent_upsert_has_one_row_and_no_deadlock() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();
    let provider = unique("concurrent");
    let credential = insert_credential(pool, &provider).await;
    let route = route_spec(&provider);
    let cache_key = cache_key_for(&credential, &route, None);
    let key = route_key(&credential.family, &credential.fingerprint, &route);

    let result = tokio::time::timeout(Duration::from_secs(60), async {
        let mut tasks = JoinSet::new();
        for worker in 0..8 {
            let pool = pool.clone();
            let credential = credential.clone();
            let route = route.clone();
            let provider = provider.clone();
            tasks.spawn(async move {
                // Half the workers race in with a rejection after the other half
                // have already proven the capability; the strongest evidence
                // must win regardless of arrival order.
                let record = if worker % 2 == 0 {
                    rejected_record(&provider)
                } else {
                    valid_record(&provider)
                };
                let result =
                    persist_route_evidence(&pool, &credential, &route, &record, None).await?;
                Ok::<_, akc_panel::evidence::EvidenceError>(result)
            });
        }

        let mut strengths = Vec::new();
        while let Some(joined) = tasks.join_next().await {
            let result = joined.expect("worker task must not panic");
            let result = result.expect("concurrent persist must not fail or deadlock");
            strengths.push(result.strength);
        }
        strengths
    })
    .await;

    let strengths = result.expect("concurrent upserts deadlocked");
    assert_eq!(strengths.len(), 8);
    assert!(
        strengths
            .iter()
            .all(|strength| *strength >= EVIDENCE_REJECTED),
        "every observed result must be at least reusable: {strengths:?}"
    );

    let evidence_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM verificationevidence WHERE cache_key = $1")
            .bind(&cache_key)
            .fetch_one(pool)
            .await
            .expect("count evidence");
    assert_eq!(
        evidence_rows, 1,
        "same cache_key must yield exactly one row"
    );

    let route_rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM credentialroute WHERE route_key = $1")
            .bind(&key)
            .fetch_one(pool)
            .await
            .expect("count routes");
    assert_eq!(route_rows, 1, "same route_key must yield exactly one row");

    let (auth, capability, http_status): (String, String, i32) = sqlx::query_as(
        "SELECT auth_status, capability_status, http_status
         FROM verificationevidence WHERE cache_key = $1",
    )
    .bind(&cache_key)
    .fetch_one(pool)
    .await
    .expect("read winning evidence");
    assert_eq!(auth, "AUTH_VALID");
    assert_eq!(capability, "CAPABILITY_OK");
    assert_eq!(http_status, 200);

    cleanup(pool, &credential, &route).await;
}

#[tokio::test]
async fn postgres_strength_upgrade_overwrites_and_weaker_evidence_cannot_downgrade() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();
    let provider = unique("upgrade");
    let credential = insert_credential(pool, &provider).await;
    let route = route_spec(&provider);
    let cache_key = cache_key_for(&credential, &route, None);

    let rejected =
        persist_route_evidence(pool, &credential, &route, &rejected_record(&provider), None)
            .await
            .expect("persist rejected evidence");
    assert_eq!(rejected.status, PublicStatus::Invalid);
    assert_eq!(rejected.strength, EVIDENCE_REJECTED);
    assert_eq!(rejected.http_status, 401);

    let upgraded =
        persist_route_evidence(pool, &credential, &route, &valid_record(&provider), None)
            .await
            .expect("persist stronger evidence");
    assert_eq!(upgraded.status, PublicStatus::Valid);
    assert_eq!(upgraded.strength, EVIDENCE_CAPABILITY_PROVEN);
    assert_eq!(upgraded.attempts.len(), 2);

    // A later, weaker result (a timeout or an ambiguous 403 after the model
    // answered) must not replace the proven capability.
    let after_downgrade_attempt =
        persist_route_evidence(pool, &credential, &route, &rejected_record(&provider), None)
            .await
            .expect("persist weaker evidence again");
    assert_eq!(after_downgrade_attempt.status, PublicStatus::Valid);
    assert_eq!(after_downgrade_attempt.strength, EVIDENCE_CAPABILITY_PROVEN);
    assert_eq!(after_downgrade_attempt.attempts.len(), 2);

    let (auth, capability, http, attempts): (String, String, i32, String) = sqlx::query_as(
        "SELECT auth_status, capability_status, http_status, attempts_json::text
         FROM verificationevidence WHERE cache_key = $1",
    )
    .bind(&cache_key)
    .fetch_one(pool)
    .await
    .expect("read stored evidence");
    assert_eq!(auth, "AUTH_VALID");
    assert_eq!(capability, "CAPABILITY_OK");
    assert_eq!(http, 200);
    assert!(
        !attempts.is_empty() && attempts != "[]",
        "the winning row must retain its attempts, got {attempts}"
    );

    // The route row was created once, with the catalog spec fields.
    let key = route_key(&credential.family, &credential.fingerprint, &route);
    let route_row: (i64, String, String, String, String, String) = sqlx::query_as(
        "SELECT credential_id, preset_id, provider_id, protocol, route_origin, adapter_version
         FROM credentialroute WHERE route_key = $1",
    )
    .bind(&key)
    .fetch_one(pool)
    .await
    .expect("read credential route");
    assert_eq!(route_row.0, credential.id);
    assert_eq!(route_row.1, provider.as_str());
    assert_eq!(route_row.2, provider.as_str());
    assert_eq!(route_row.3, "openai_chat");
    assert_eq!(route_row.4, "official");
    assert_eq!(route_row.5, "v2");

    cleanup(pool, &credential, &route).await;
}

#[tokio::test]
async fn postgres_strength_guard_matches_rust_ladder() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();
    let provider = unique("guard");
    let credential = insert_credential(pool, &provider).await;
    let route = route_spec(&provider);

    // Every pair of ladder strengths: the UPSERT must retain the stronger row
    // and overwrite on an equal (refresh) outcome.  This is the drift check for
    // the SQL mirror of `stored_evidence_strength`.
    for existing in EVIDENCE_LADDER {
        for incoming in EVIDENCE_LADDER {
            let options = json!({"existing": existing, "incoming": incoming});
            let existing_marker = format!("existing-{existing}");
            let incoming_marker = format!("incoming-{incoming}");
            let existing_record = record_for_strength(&provider, existing, &existing_marker);
            let incoming_record = record_for_strength(&provider, incoming, &incoming_marker);
            assert_eq!(
                stored_evidence_strength(
                    existing_record.route.auth_status.as_str(),
                    existing_record.route.capability_status.as_str(),
                    &existing_record.method,
                    existing_record.http_status,
                ),
                existing,
            );

            persist_route_evidence(pool, &credential, &route, &existing_record, Some(&options))
                .await
                .expect("persist existing evidence");
            let result =
                persist_route_evidence(pool, &credential, &route, &incoming_record, Some(&options))
                    .await
                    .expect("persist incoming evidence");
            assert_eq!(
                result.strength,
                existing.max(incoming),
                "incoming strength {incoming} against stored {existing}"
            );

            let cache_key = cache_key_for(&credential, &route, Some(&options));
            let endpoint: String = sqlx::query_scalar(
                "SELECT endpoint FROM verificationevidence WHERE cache_key = $1",
            )
            .bind(&cache_key)
            .fetch_one(pool)
            .await
            .expect("read guard result");
            let expected = if incoming >= existing {
                &incoming_marker
            } else {
                &existing_marker
            };
            assert_eq!(
                &endpoint, expected,
                "incoming {incoming} against stored {existing}: wrong row kept"
            );
        }
    }

    cleanup(pool, &credential, &route).await;
}

#[tokio::test]
async fn postgres_reusable_evidence_enforces_floor_and_expiry() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();
    let provider = unique("reuse");
    let credential = insert_credential(pool, &provider).await;
    let route = route_spec(&provider);

    // Nothing useful was proven: never reusable, even with a zero floor.
    let pending =
        persist_route_evidence(pool, &credential, &route, &unprobed_record(&provider), None)
            .await
            .expect("persist pending evidence");
    assert_eq!(pending.status, PublicStatus::Pending);
    assert_eq!(
        reusable_evidence(pool, &credential, &route, None, EVIDENCE_NONE)
            .await
            .expect("look up pending evidence"),
        None
    );

    // A real model-probe rejection is the floor.
    let options = json!({"mode": "models"});
    let rejected = persist_route_evidence(
        pool,
        &credential,
        &route,
        &rejected_record(&provider),
        Some(&options),
    )
    .await
    .expect("persist rejected evidence");
    assert_eq!(rejected.strength, EVIDENCE_REJECTED);

    let reused = reusable_evidence(pool, &credential, &route, Some(&options), EVIDENCE_NONE)
        .await
        .expect("look up rejected evidence")
        .expect("a model-probe rejection is reusable");
    assert_eq!(reused.status, PublicStatus::Invalid);
    assert_eq!(reused.strength, EVIDENCE_REJECTED);
    assert_eq!(reused.attempts, vec![ProbeOutcome::new(401)]);

    // The caller may raise the floor but not lower it below REJECTED.
    assert!(
        reusable_evidence(pool, &credential, &route, Some(&options), EVIDENCE_VALID)
            .await
            .expect("look up with a higher floor")
            .is_none()
    );

    // Expired evidence is not reusable.
    let cache_key = cache_key_for(&credential, &route, Some(&options));
    sqlx::query(
        "UPDATE verificationevidence
         SET expires_at = now() - interval '1 hour'
         WHERE cache_key = $1",
    )
    .bind(&cache_key)
    .execute(pool)
    .await
    .expect("expire evidence");
    assert!(
        reusable_evidence(
            pool,
            &credential,
            &route,
            Some(&options),
            MIN_REUSABLE_STRENGTH
        )
        .await
        .expect("look up expired evidence")
        .is_none()
    );

    // Refresh, upgrade to proven capability, then the top floor passes.
    let upgraded = persist_route_evidence(
        pool,
        &credential,
        &route,
        &valid_record(&provider),
        Some(&options),
    )
    .await
    .expect("persist valid evidence");
    assert_eq!(upgraded.strength, EVIDENCE_CAPABILITY_PROVEN);
    let reused = reusable_evidence(
        pool,
        &credential,
        &route,
        Some(&options),
        EVIDENCE_CAPABILITY_PROVEN,
    )
    .await
    .expect("look up upgraded evidence")
    .expect("proven capability meets the highest floor");
    assert_eq!(reused.status, PublicStatus::Valid);
    assert!(
        reusable_evidence(
            pool,
            &credential,
            &route,
            Some(&options),
            EVIDENCE_CAPABILITY_PROVEN + 1
        )
        .await
        .expect("look up above the ladder")
        .is_none()
    );

    cleanup(pool, &credential, &route).await;
}

#[tokio::test]
async fn postgres_unprobed_routes_are_written_to_validation_record() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();
    let provider = unique("unprobed");
    let credential = insert_credential(pool, &provider).await;
    let route = route_spec(&provider);
    let run_id = unique("run");
    let finding_id = 4242;
    let scope = ValidationScope::new(run_id.clone(), finding_id, provider.clone());

    let mut record = rejected_record(&provider);
    record.route.unprobed_routes = 3;
    record.validation = Some(scope.clone());
    let result = persist_route_evidence(pool, &credential, &route, &record, None)
        .await
        .expect("persist with a validation scope");
    assert_eq!(result.status, PublicStatus::Invalid);

    let (unprobed, status, attempts): (i32, String, String) = sqlx::query_as(
        "SELECT unprobed_routes, status, attempts_json::text
         FROM validationrecord WHERE run_id = $1 AND finding_id = $2",
    )
    .bind(&run_id)
    .bind(finding_id)
    .fetch_one(pool)
    .await
    .expect("read validation record");
    assert_eq!(unprobed, 3);
    assert_eq!(status, "INVALID");
    assert_ne!(attempts, "[]");

    // Re-validating the same finding updates the one row, including the
    // unprobed-route count (ADR G7: never aggregate unprobed routes as INVALID).
    record.route.unprobed_routes = 5;
    record.route.auth_status = AuthStatus::Valid;
    record.route.capability_status = CapabilityStatus::Restricted;
    record.http_status = 200;
    record.route.attempts = vec![ProbeOutcome::new(200)];
    let result = persist_route_evidence(pool, &credential, &route, &record, None)
        .await
        .expect("persist re-validation");
    assert_eq!(result.status, PublicStatus::Valid);

    let rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM validationrecord WHERE run_id = $1 AND finding_id = $2",
    )
    .bind(&run_id)
    .bind(finding_id)
    .fetch_one(pool)
    .await
    .expect("count validation records");
    assert_eq!(rows, 1, "one finding must have one validation record");

    let (unprobed, status): (i32, String) = sqlx::query_as(
        "SELECT unprobed_routes, status
         FROM validationrecord WHERE run_id = $1 AND finding_id = $2",
    )
    .bind(&run_id)
    .bind(finding_id)
    .fetch_one(pool)
    .await
    .expect("read updated validation record");
    assert_eq!(unprobed, 5);
    assert_eq!(status, "VALID");

    cleanup(pool, &credential, &route).await;
}
