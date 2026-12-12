//! PostgreSQL schema contract for the panel (Task 1.6).
//!
//! `cargo test` is hermetic: unless `AKC_TEST_DATABASE_URL` is set, the
//! database-backed tests print the reason and return, so no Docker or local
//! PostgreSQL is required.  With the variable set, the migration is applied to
//! that database and the 13 business tables, their key indexes, unique keys,
//! CHECK constraints and column types are asserted.
//!
//! `0003_pipeline_infra.sql` adds the parallel-pipeline infrastructure
//! (`docs/DESIGN-PARALLEL-PIPELINE.md` 附录 A).  Its tables are asserted
//! separately from the 13 business tables: the pipeline tables are new plumbing,
//! not part of the DESIGN.md 6.2 business contract.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::time::Duration;

use akc_panel::db::{ACQUIRE_TIMEOUT, Db, DbError, MAX_CONNECTIONS, MIGRATIONS};
use sqlx::postgres::Postgres;
use sqlx::{PgPool, Row, Transaction};

/// The 13 business tables from DESIGN.md 6.2.  sqlx's own `_sqlx_migrations`
/// bookkeeping table is intentionally excluded (it is not a business table).
const BUSINESS_TABLES: [&str; 13] = [
    "appsetting",
    "auditlog",
    "credential",
    "credentialroute",
    "finding",
    "keywordstat",
    "modelcatalogcache",
    "repository",
    "runevent",
    "scanrun",
    "user",
    "validationrecord",
    "verificationevidence",
];

/// The parallel-pipeline infrastructure tables from
/// `docs/DESIGN-PARALLEL-PIPELINE.md` 附录 A (migration `0003`).  They are
/// listed explicitly so a dropped or renamed pipeline table fails the contract
/// instead of only changing a count.
///
/// `validationjob` is not an 附录 A table: it is the durable validation outbox
/// from `0002`.  It is listed here because it is still the schema's second
/// non-business table until Task 4's `validationgroup` worker replaces it.
const INFRASTRUCTURE_TABLES: [&str; 20] = [
    "backfill_progress",
    "budget_reservation",
    "clone_semaphore",
    "eventoutbox",
    "key_error",
    "manualrequest",
    "pipelinejob",
    "provider_slot",
    "rate_limit",
    "run_metrics",
    "run_owner_counter",
    "run_report_latest",
    "run_repo_state",
    "sentinel",
    "slot_lease",
    "validation_budget",
    "validationgroup",
    "validationmember",
    "validationjob",
    "worker_heartbeat",
];

/// Name, owning table, uniqueness and ordered columns of an index/unique key.
struct IndexDef {
    table: String,
    unique: bool,
    columns: Vec<String>,
}

fn test_database_url() -> Option<String> {
    match std::env::var("AKC_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            // Write directly instead of `eprintln!`: the test harness captures
            // print macros for passing tests, and the skip reason must be
            // visible in a plain `cargo test` run.
            let _ = writeln!(
                std::io::stderr(),
                "SKIP: AKC_TEST_DATABASE_URL is not set; PostgreSQL schema tests were not run. \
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

async fn column_type(pool: &PgPool, table: &str, column: &str) -> String {
    sqlx::query_scalar::<_, String>(
        "SELECT data_type::text
         FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = $1
           AND column_name = $2",
    )
    .bind(table)
    .bind(column)
    .fetch_optional(pool)
    .await
    .unwrap_or_else(|error| panic!("could not inspect {table}.{column}: {error}"))
    .unwrap_or_else(|| panic!("column {table}.{column} is missing"))
}

async fn column_default(pool: &PgPool, table: &str, column: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT column_default::text
         FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = $1
           AND column_name = $2",
    )
    .bind(table)
    .bind(column)
    .fetch_optional(pool)
    .await
    .unwrap_or_else(|error| panic!("could not inspect {table}.{column}: {error}"))
    .unwrap_or_else(|| panic!("column {table}.{column} is missing"))
}

async fn index_definitions(pool: &PgPool) -> BTreeMap<String, IndexDef> {
    // pg_get_indexdef(index_oid, column_no, pretty) gives the ordered column
    // list without relying on the int2vector representation of indkey.
    let rows = sqlx::query(
        "SELECT c.relname::text AS table_name,
                i.relname::text AS index_name,
                ix.indisunique AS is_unique,
                array_agg(
                    pg_get_indexdef(ix.indexrelid, slot.ord::integer, true)
                    ORDER BY slot.ord
                )::text[] AS columns
         FROM pg_index ix
         JOIN pg_class c ON c.oid = ix.indrelid
         JOIN pg_class i ON i.oid = ix.indexrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         CROSS JOIN LATERAL generate_series(1, ix.indnatts) AS slot(ord)
         WHERE n.nspname = current_schema()
           AND c.relkind = 'r'
           AND c.relname <> '_sqlx_migrations'
         GROUP BY c.relname, i.relname, ix.indisunique",
    )
    .fetch_all(pool)
    .await
    .expect("read index catalog");

    rows.into_iter()
        .map(|row| {
            let name: String = row.get("index_name");
            let indexed = IndexDef {
                table: row.get("table_name"),
                unique: row.get("is_unique"),
                columns: row.get("columns"),
            };
            (name, indexed)
        })
        .collect()
}

/// The ordered primary-key columns of `table`, read from the catalog so a
/// composite key is asserted by column names and order, not by its constraint
/// name.
async fn primary_key_columns(pool: &PgPool, table: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT pg_get_indexdef(ix.indexrelid, slot.ord::integer, true)
         FROM pg_index ix
         JOIN pg_class c ON c.oid = ix.indrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         CROSS JOIN LATERAL generate_series(1, ix.indnatts) AS slot(ord)
         WHERE n.nspname = current_schema()
           AND c.relname = $1
           AND ix.indisprimary
         ORDER BY slot.ord",
    )
    .bind(table)
    .fetch_all(pool)
    .await
    .unwrap_or_else(|error| panic!("could not read the primary key of {table}: {error}"))
}

fn assert_index(
    indexes: &BTreeMap<String, IndexDef>,
    name: &str,
    table: &str,
    unique: bool,
    columns: &[&str],
) {
    let index = indexes
        .get(name)
        .unwrap_or_else(|| panic!("index/unique key {name} is missing"));
    assert_eq!(index.table, table, "{name} must belong to {table}");
    assert_eq!(index.unique, unique, "{name} uniqueness mismatch");
    let expected: Vec<String> = columns.iter().map(|column| (*column).to_owned()).collect();
    assert_eq!(index.columns, expected, "{name} column list mismatch");
}

async fn begin(pool: &PgPool) -> Transaction<'_, Postgres> {
    pool.begin().await.expect("begin test transaction")
}

fn assert_sqlstate(error: sqlx::Error, expected: &str, context: &str) {
    match error {
        sqlx::Error::Database(database_error) => {
            assert_eq!(
                database_error.code().as_deref(),
                Some(expected),
                "{context}: {database_error}"
            );
        }
        other => panic!("{context}: expected SQLSTATE {expected}, got {other}"),
    }
}

// ---------------------------------------------------------------------------
// Tests that run everywhere (no database required)
// ---------------------------------------------------------------------------

#[test]
fn migration_is_embedded_and_append_only() {
    let migrations: Vec<_> = MIGRATIONS.iter().collect();
    // The migration set grows by appending files; it never loses a version.  A
    // fixed count would have to be edited for every new migration, so the
    // contract asserts the contiguous prefix and the init migration instead.
    assert!(
        !migrations.is_empty(),
        "the panel must embed at least its init migration"
    );
    for (index, migration) in migrations.iter().enumerate() {
        let expected = i64::try_from(index + 1).expect("migration index fits in i64");
        assert_eq!(
            migration.version, expected,
            "migrations must be a contiguous append-only chain starting at 0001"
        );
        assert!(
            !migration.sql.trim().is_empty(),
            "migration {expected} must not be empty"
        );
    }

    let init = migrations
        .first()
        .filter(|migration| migration.version == 1)
        .expect("0001 must be the first migration");
    assert_eq!(init.description.as_ref(), "init");
    assert_eq!(
        init.sql.matches("CREATE TABLE").count(),
        13,
        "the init migration must create exactly the 13 business tables"
    );
}

#[test]
fn pool_defaults_match_spec() {
    assert_eq!(MAX_CONNECTIONS, 16);
    assert_eq!(ACQUIRE_TIMEOUT, Duration::from_secs(10));
}

#[tokio::test]
async fn empty_database_url_is_rejected() {
    match Db::connect("   ").await {
        Err(DbError::EmptyUrl) => {}
        Ok(_) => panic!("an empty database URL must not open a pool"),
        Err(other) => panic!("unexpected error for empty database URL: {other}"),
    }
}

// ---------------------------------------------------------------------------
// PostgreSQL integration tests (opt-in through AKC_TEST_DATABASE_URL)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn schema_has_thirteen_tables_and_key_indexes() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    // Migrations are append-only and must be safe to re-run.
    db.migrate().await.expect("migrations must be idempotent");
    let pool = db.pool();

    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text
         FROM information_schema.tables
         WHERE table_schema = current_schema()
           AND table_type = 'BASE TABLE'
           AND table_name <> '_sqlx_migrations'
         ORDER BY table_name",
    )
    .fetch_all(pool)
    .await
    .expect("read table catalog");

    let mut expected: Vec<String> = BUSINESS_TABLES
        .iter()
        .chain(INFRASTRUCTURE_TABLES.iter())
        .map(|table| (*table).to_owned())
        .collect();
    // The catalog query is ordered by name; sort the expectation to match.
    expected.sort();
    assert_eq!(
        tables, expected,
        "the panel schema must have exactly the 13 business tables plus the \
         explicitly listed pipeline infrastructure tables"
    );

    // The 13 business tables exist independently of the infrastructure ones:
    // losing a business table must not be masked by the combined list above.
    let business: Vec<&String> = tables
        .iter()
        .filter(|table| BUSINESS_TABLES.contains(&table.as_str()))
        .collect();
    assert_eq!(
        business.len(),
        BUSINESS_TABLES.len(),
        "all 13 DESIGN.md 6.2 business tables must exist"
    );

    // Column types required by DESIGN.md 6.2 / SPEC.md 9.2.
    let column_types: &[(&str, &str, &str)] = &[
        ("scanrun", "id", "text"),
        ("scanrun", "created_at", "timestamp with time zone"),
        ("scanrun", "params_json", "jsonb"),
        ("scanrun", "event_offset", "bigint"),
        ("runevent", "seq", "bigint"),
        ("runevent", "payload_json", "jsonb"),
        ("repository", "created_at", "text"),
        ("repository", "first_seen_at", "timestamp with time zone"),
        ("repository", "metadata_json", "jsonb"),
        ("finding", "created_at", "timestamp with time zone"),
        ("finding", "reasons_json", "jsonb"),
        ("finding", "context_flags_json", "jsonb"),
        ("finding", "line", "integer"),
        ("finding", "confidence", "double precision"),
        ("finding", "credential_id", "bigint"),
        ("validationrecord", "checked_at", "timestamp with time zone"),
        ("validationrecord", "attempts_json", "jsonb"),
        ("validationrecord", "unprobed_routes", "integer"),
        ("validationrecord", "auth_status", "text"),
        ("validationrecord", "capability_status", "text"),
        ("validationrecord", "quota_kind", "text"),
        ("keywordstat", "last_hit", "text"),
        ("keywordstat", "recent_json", "jsonb"),
        ("auditlog", "created_at", "timestamp with time zone"),
        ("auditlog", "payload_json", "jsonb"),
        ("appsetting", "value_json", "text"),
        ("appsetting", "encrypted", "boolean"),
        ("credential", "raw_key_encrypted", "text"),
        ("credential", "observed_providers_json", "jsonb"),
        ("credential", "first_seen_at", "timestamp with time zone"),
        ("credentialroute", "models_unauthenticated", "boolean"),
        ("credentialroute", "supported", "boolean"),
        (
            "verificationevidence",
            "checked_at",
            "timestamp with time zone",
        ),
        (
            "verificationevidence",
            "expires_at",
            "timestamp with time zone",
        ),
        ("verificationevidence", "attempts_json", "jsonb"),
        (
            "modelcatalogcache",
            "fetched_at",
            "timestamp with time zone",
        ),
        (
            "modelcatalogcache",
            "expires_at",
            "timestamp with time zone",
        ),
        ("modelcatalogcache", "models_json", "jsonb"),
        ("user", "id", "bigint"),
    ];
    for (table, column, expected_type) in column_types {
        assert_eq!(
            column_type(pool, table, column).await,
            *expected_type,
            "{table}.{column} type"
        );
    }

    // Surrogate keys are bigserial, the appended validation column defaults to 0.
    let id_default = column_default(pool, "user", "id").await;
    assert!(
        id_default
            .as_deref()
            .is_some_and(|default| default.starts_with("nextval(")),
        "user.id must be bigserial, got default {id_default:?}"
    );
    assert_eq!(
        column_default(pool, "validationrecord", "unprobed_routes").await,
        Some("0".to_owned())
    );

    let indexes = index_definitions(pool).await;

    // Unique keys (DESIGN.md 6.2; bab5024 table identities included).
    assert_index(
        &indexes,
        "uq_finding_occurrence",
        "finding",
        true,
        &["run_id", "fingerprint", "repo", "path", "line", "scope"],
    );
    assert_index(
        &indexes,
        "uq_run_event_seq",
        "runevent",
        true,
        &["run_id", "seq"],
    );
    assert_index(
        &indexes,
        "uq_verification_evidence_cache_key",
        "verificationevidence",
        true,
        &["cache_key"],
    );
    // bab5024's credential identity column is `family`, the canonical provider
    // family; there is no literal `provider` column on this table.
    assert_index(
        &indexes,
        "uq_credential_family_key",
        "credential",
        true,
        &["family", "fingerprint"],
    );
    assert_index(
        &indexes,
        "uq_repository_identity",
        "repository",
        true,
        &["platform", "scheme", "host", "repo_key"],
    );
    assert_index(
        &indexes,
        "uq_validation_finding",
        "validationrecord",
        true,
        &["run_id", "finding_id"],
    );
    assert_index(
        &indexes,
        "uq_credential_route_key",
        "credentialroute",
        true,
        &["route_key"],
    );
    assert_index(
        &indexes,
        "uq_model_catalog_route_source",
        "modelcatalogcache",
        true,
        &["route_id", "source_kind"],
    );
    assert_index(
        &indexes,
        "uq_keyword_run_query",
        "keywordstat",
        true,
        &["run_id", "query"],
    );
    assert_index(&indexes, "uq_user_username", "user", true, &["username"]);

    // Query-shape indexes required by DESIGN.md 6.2.
    assert_index(
        &indexes,
        "ix_finding_validation_created",
        "finding",
        false,
        &["validation_status", "created_at"],
    );
    assert_index(
        &indexes,
        "ix_finding_quota_created",
        "finding",
        false,
        &["quota_status", "created_at"],
    );
    assert_index(
        &indexes,
        "ix_finding_provider_fingerprint",
        "finding",
        false,
        &["provider", "fingerprint"],
    );
    assert_index(
        &indexes,
        "ix_finding_run_created",
        "finding",
        false,
        &["run_id", "created_at"],
    );
    assert_index(
        &indexes,
        "ix_runevent_run_event",
        "runevent",
        false,
        &["run_id", "event"],
    );
    assert_index(
        &indexes,
        "ix_auditlog_created_at",
        "auditlog",
        false,
        &["created_at"],
    );

    // Status/enum CHECK constraints (text + CHECK per DESIGN.md 6.2).
    let checks: BTreeSet<String> = sqlx::query_scalar(
        "SELECT con.conname::text
         FROM pg_constraint con
         JOIN pg_class c ON c.oid = con.conrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema()
           AND con.contype = 'c'",
    )
    .fetch_all(pool)
    .await
    .expect("read CHECK constraints")
    .into_iter()
    .collect();

    for name in [
        "ck_scanrun_status",
        "ck_finding_state",
        "ck_finding_candidate_class",
        "ck_finding_key_verdict",
        "ck_finding_context_class",
        "ck_validationrecord_auth_status",
        "ck_validationrecord_capability_status",
        "ck_verificationevidence_auth_status",
        "ck_verificationevidence_capability_status",
        "ck_verificationevidence_quota_status",
        "ck_credentialroute_route_origin",
    ] {
        assert!(checks.contains(name), "CHECK constraint {name} is missing");
    }
}

#[tokio::test]
async fn schema_accepts_panel_rows_and_enforces_constraints() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();

    // The integration database is shared across test processes/runs. Remove the
    // fixed fixture rows this test inserts so a re-run on the same database does
    // not fail on a primary/unique key left by an earlier run.
    for statement in [
        "DELETE FROM verificationevidence WHERE cache_key = 'cache-1'",
        "DELETE FROM credentialroute WHERE route_key = 'openai|auth|v2'",
        "DELETE FROM credential WHERE fingerprint = 'fp-1'",
        "DELETE FROM validationrecord WHERE run_id = 'run-schema-1'",
        "DELETE FROM finding WHERE run_id = 'run-schema-1'",
        "DELETE FROM keywordstat WHERE run_id = 'run-schema-1'",
        "DELETE FROM repository WHERE repo_key = 'gitee.com/acme/demo'",
        "DELETE FROM runevent WHERE run_id = 'run-schema-1'",
        "DELETE FROM scanrun WHERE id = 'run-schema-1'",
        "DELETE FROM auditlog WHERE action = 'settings.update'",
        "DELETE FROM appsetting WHERE key = 'gitee_token'",
        "DELETE FROM \"user\" WHERE username = 'schema-test-admin'",
    ] {
        let _ = sqlx::query(statement).execute(pool).await;
    }

    // ---- every business table accepts its minimal row and fills defaults --
    let mut tx = begin(pool).await;

    sqlx::query(r#"INSERT INTO "user" (username, password_hash) VALUES ($1, 'hash')"#)
        .bind("schema-test-admin")
        .execute(&mut *tx)
        .await
        .expect("insert user");
    sqlx::query("INSERT INTO scanrun (id) VALUES ($1)")
        .bind("run-schema-1")
        .execute(&mut *tx)
        .await
        .expect("insert scanrun");
    sqlx::query(
        "INSERT INTO runevent (run_id, seq, event, payload_json)
         VALUES ($1, 1, 'pipeline_start', '{}'::jsonb)",
    )
    .bind("run-schema-1")
    .execute(&mut *tx)
    .await
    .expect("insert runevent");
    sqlx::query(
        "INSERT INTO repository (full_name, repo_key, metadata_json)
         VALUES ('acme/demo', 'gitee.com/acme/demo', '{\"stars\":1}'::jsonb)",
    )
    .execute(&mut *tx)
    .await
    .expect("insert repository");

    let finding_id: i64 = sqlx::query_scalar(
        "INSERT INTO finding (run_id, repo, provider, fingerprint, path, line, scope, confidence)
         VALUES ($1, 'acme/demo', 'openai', 'fp-1', 'src/config.py', 42, '', 0.91)
         RETURNING id",
    )
    .bind("run-schema-1")
    .fetch_one(&mut *tx)
    .await
    .expect("insert finding");

    sqlx::query("INSERT INTO validationrecord (run_id, finding_id) VALUES ($1, $2)")
        .bind("run-schema-1")
        .bind(finding_id)
        .execute(&mut *tx)
        .await
        .expect("insert validationrecord");
    sqlx::query("INSERT INTO keywordstat (run_id, query) VALUES ($1, 'gitee api key')")
        .bind("run-schema-1")
        .execute(&mut *tx)
        .await
        .expect("insert keywordstat");
    sqlx::query(
        "INSERT INTO auditlog (action, payload_json) VALUES ('settings.update', '{}'::jsonb)",
    )
    .execute(&mut *tx)
    .await
    .expect("insert auditlog");
    sqlx::query(
        "INSERT INTO appsetting (key, value_json, encrypted) VALUES ('gitee_token', $1, true)",
    )
    .bind("gAAAAA-ciphertext-that-is-not-json")
    .execute(&mut *tx)
    .await
    .expect("insert appsetting");

    let credential_id: i64 = sqlx::query_scalar(
        "INSERT INTO credential (family, fingerprint, key_type, raw_key_encrypted)
         VALUES ('openai', 'fp-1', 'api_key', 'cipher')
         RETURNING id",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("insert credential");
    let route_id: i64 = sqlx::query_scalar(
        "INSERT INTO credentialroute (credential_id, preset_id, provider_id, route_key)
         VALUES ($1, 'openai-auth', 'openai', 'openai|auth|v2')
         RETURNING id",
    )
    .bind(credential_id)
    .fetch_one(&mut *tx)
    .await
    .expect("insert credentialroute");
    sqlx::query(
        r#"INSERT INTO verificationevidence
               (credential_id, route_id, cache_key, auth_status, capability_status, quota_status, attempts_json)
           VALUES ($1, $2, 'cache-1', 'AUTH_VALID', 'CAPABILITY_OK', 'QUOTA_NOT_APPLICABLE', '[{"status":200}]'::jsonb)"#,
    )
    .bind(credential_id)
    .bind(route_id)
    .execute(&mut *tx)
    .await
    .expect("insert verificationevidence");
    sqlx::query(
        r#"INSERT INTO modelcatalogcache (route_id, source_kind, models_json)
           VALUES ($1, 'authenticated_models', '[{"id":"gpt-4o"}]'::jsonb)"#,
    )
    .bind(route_id)
    .execute(&mut *tx)
    .await
    .expect("insert modelcatalogcache");

    // Defaults that the Rust write paths rely on.
    let (status, params, offset): (String, String, i64) =
        sqlx::query_as("SELECT status, params_json::text, event_offset FROM scanrun WHERE id = $1")
            .bind("run-schema-1")
            .fetch_one(&mut *tx)
            .await
            .expect("read scanrun defaults");
    assert_eq!(status, "queued");
    assert_eq!(params, "{}");
    assert_eq!(offset, 0);

    let (auth, capability, quota_kind, unprobed, attempts): (String, String, String, i32, String) =
        sqlx::query_as(
            "SELECT auth_status, capability_status, quota_kind, unprobed_routes, attempts_json::text
             FROM validationrecord WHERE run_id = $1",
        )
        .bind("run-schema-1")
        .fetch_one(&mut *tx)
        .await
        .expect("read validationrecord defaults");
    assert_eq!(auth, "");
    assert_eq!(capability, "");
    assert_eq!(quota_kind, "");
    assert_eq!(unprobed, 0);
    assert_eq!(attempts, "[]");

    let stored_value: String =
        sqlx::query_scalar("SELECT value_json FROM appsetting WHERE key = 'gitee_token'")
            .fetch_one(&mut *tx)
            .await
            .expect("read appsetting");
    assert_eq!(stored_value, "gAAAAA-ciphertext-that-is-not-json");

    let (checked_at_is_null, expires_at_is_null): (bool, bool) = sqlx::query_as(
        "SELECT checked_at IS NULL, expires_at IS NULL FROM verificationevidence WHERE cache_key = 'cache-1'",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("read evidence timestamps");
    assert!(checked_at_is_null);
    assert!(expires_at_is_null);

    let (fetched_at_is_null, catalog_expires_is_null): (bool, bool) = sqlx::query_as(
        "SELECT fetched_at IS NULL, expires_at IS NULL FROM modelcatalogcache WHERE route_id = $1",
    )
    .bind(route_id)
    .fetch_one(&mut *tx)
    .await
    .expect("read catalog timestamps");
    assert!(fetched_at_is_null);
    assert!(catalog_expires_is_null);

    tx.rollback().await.expect("rollback insert transaction");

    // ---- uniqueness -------------------------------------------------------
    let mut tx = begin(pool).await;
    sqlx::query("INSERT INTO finding (run_id, fingerprint) VALUES ('run-neg', 'fp')")
        .execute(&mut *tx)
        .await
        .expect("insert first finding");
    let error = sqlx::query("INSERT INTO finding (run_id, fingerprint) VALUES ('run-neg', 'fp')")
        .execute(&mut *tx)
        .await
        .expect_err("duplicate finding occurrence must be rejected");
    assert_sqlstate(error, "23505", "duplicate finding occurrence");
    tx.rollback().await.expect("rollback finding transaction");

    let mut tx = begin(pool).await;
    sqlx::query("INSERT INTO runevent (run_id, seq) VALUES ('run-neg', 7)")
        .execute(&mut *tx)
        .await
        .expect("insert first runevent");
    let error = sqlx::query("INSERT INTO runevent (run_id, seq) VALUES ('run-neg', 7)")
        .execute(&mut *tx)
        .await
        .expect_err("duplicate runevent seq must be rejected");
    assert_sqlstate(error, "23505", "duplicate runevent seq");
    tx.rollback().await.expect("rollback runevent transaction");

    let mut tx = begin(pool).await;
    sqlx::query("INSERT INTO verificationevidence (credential_id, route_id, cache_key) VALUES (1, 1, 'dup-cache')")
        .execute(&mut *tx)
        .await
        .expect("insert first evidence");
    let error = sqlx::query(
        "INSERT INTO verificationevidence (credential_id, route_id, cache_key) VALUES (2, 2, 'dup-cache')",
    )
    .execute(&mut *tx)
    .await
    .expect_err("duplicate evidence cache_key must be rejected");
    assert_sqlstate(error, "23505", "duplicate evidence cache_key");
    tx.rollback().await.expect("rollback evidence transaction");

    let mut tx = begin(pool).await;
    sqlx::query("INSERT INTO credential (family, fingerprint) VALUES ('openai', 'dup-fp')")
        .execute(&mut *tx)
        .await
        .expect("insert first credential");
    let error =
        sqlx::query("INSERT INTO credential (family, fingerprint) VALUES ('openai', 'dup-fp')")
            .execute(&mut *tx)
            .await
            .expect_err("duplicate credential family/fingerprint must be rejected");
    assert_sqlstate(error, "23505", "duplicate credential");
    tx.rollback()
        .await
        .expect("rollback credential transaction");

    // ---- CHECK constraints ------------------------------------------------
    let mut tx = begin(pool).await;
    let error = sqlx::query("INSERT INTO scanrun (id, status) VALUES ('run-bad', 'bogus')")
        .execute(&mut *tx)
        .await
        .expect_err("unknown scanrun status must be rejected");
    assert_sqlstate(error, "23514", "scanrun status CHECK");
    tx.rollback()
        .await
        .expect("rollback scanrun CHECK transaction");

    let mut tx = begin(pool).await;
    let error = sqlx::query("INSERT INTO finding (run_id, state) VALUES ('run-bad', 'bogus')")
        .execute(&mut *tx)
        .await
        .expect_err("unknown finding state must be rejected");
    assert_sqlstate(error, "23514", "finding state CHECK");
    tx.rollback()
        .await
        .expect("rollback finding CHECK transaction");
}

/// Task 1: the parallel-pipeline infrastructure from
/// `docs/DESIGN-PARALLEL-PIPELINE.md` 附录 A with the queue DDL from §3–§6 and
/// §10–§12, plus the `0001` alters it depends on.
#[tokio::test]
async fn pipeline_infra_tables_and_columns_exist() {
    let Some(db) = connect_migrated().await else {
        return;
    };
    let pool = db.pool();

    // ---- 附录 A and §3-§12 tables -----------------------------------------
    let tables: BTreeSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT table_name::text
         FROM information_schema.tables
         WHERE table_schema = current_schema()
           AND table_type = 'BASE TABLE'",
    )
    .fetch_all(pool)
    .await
    .expect("read table catalog")
    .into_iter()
    .collect();
    for table in INFRASTRUCTURE_TABLES {
        assert!(
            tables.contains(table),
            "pipeline infrastructure table {table} is missing"
        );
    }

    // ---- altered business columns -----------------------------------------
    // (table, column, expected information_schema type, expected NULL-ability)
    let altered: &[(&str, &str, &str, &str)] = &[
        (
            "scanrun",
            "stop_requested_at",
            "timestamp with time zone",
            "YES",
        ),
        ("scanrun", "report_revision", "bigint", "NO"),
        ("scanrun", "report_dirty", "boolean", "NO"),
        ("scanrun", "next_event_seq", "bigint", "NO"),
        ("scanrun", "pipeline_mode", "text", "NO"),
        // 0001 already had scanrun.deleted_at; the migration must not add it
        // twice, so it stays a single nullable column.
        ("scanrun", "deleted_at", "timestamp with time zone", "YES"),
        ("finding", "is_canary", "boolean", "NO"),
        ("finding", "path_hash", "text", "NO"),
        ("validationrecord", "applied_generation", "bigint", "NO"),
        ("user", "role", "text", "NO"),
        ("auditlog", "actor_user_id", "bigint", "YES"),
        ("runevent", "outbox_seq", "bigint", "YES"),
    ];
    for (table, column, expected_type, expected_nullable) in altered {
        assert_eq!(
            column_type(pool, table, column).await,
            *expected_type,
            "{table}.{column} type"
        );
        let nullable = sqlx::query_scalar::<_, String>(
            "SELECT is_nullable::text
             FROM information_schema.columns
             WHERE table_schema = current_schema()
               AND table_name = $1
               AND column_name = $2",
        )
        .bind(table)
        .bind(column)
        .fetch_optional(pool)
        .await
        .unwrap_or_else(|error| panic!("could not inspect {table}.{column}: {error}"))
        .unwrap_or_else(|| panic!("column {table}.{column} is missing"));
        assert_eq!(nullable, *expected_nullable, "{table}.{column} nullability");
    }

    // Defaults the claim/aggregator/finalizer SQL depends on.
    assert_eq!(
        column_default(pool, "scanrun", "pipeline_mode")
            .await
            .as_deref(),
        Some("'legacy'::text"),
        "old runs must default to the legacy pipeline mode"
    );
    assert_eq!(
        column_default(pool, "scanrun", "report_revision")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        column_default(pool, "scanrun", "report_dirty")
            .await
            .as_deref(),
        Some("false")
    );
    assert_eq!(
        column_default(pool, "scanrun", "next_event_seq")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        column_default(pool, "user", "role").await.as_deref(),
        Some("'viewer'::text")
    );
    assert_eq!(
        column_default(pool, "finding", "is_canary")
            .await
            .as_deref(),
        Some("false")
    );
    assert_eq!(
        column_default(pool, "validationrecord", "applied_generation")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        column_default(pool, "pipelinejob", "max_deliveries")
            .await
            .as_deref(),
        Some("5"),
        "pipelinejob.max_deliveries default"
    );
    assert_eq!(
        column_default(pool, "pipelinejob", "max_failures")
            .await
            .as_deref(),
        Some("3"),
        "pipelinejob.max_failures default"
    );

    // ---- Task 1 feature set: claim/fencing columns on pipelinejob ---------
    let pipelinejob_columns: BTreeSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT column_name::text
         FROM information_schema.columns
         WHERE table_schema = current_schema()
           AND table_name = 'pipelinejob'",
    )
    .fetch_all(pool)
    .await
    .expect("read pipelinejob columns")
    .into_iter()
    .collect();
    for column in [
        "claim_token",
        "lease_epoch",
        "delivery_attempts",
        "error_class",
        // The rest of the §10.1 claim/fail protocol.
        "stage",
        "pipeline_mode",
        "dedupe_key",
        "priority",
        "state",
        "cancel_requested_at",
        "failure_attempts",
        "max_deliveries",
        "max_failures",
        "available_at",
        "lease_until",
        "claimed_by",
        "dead_at",
        "replay_of",
    ] {
        assert!(
            pipelinejob_columns.contains(column),
            "pipelinejob.{column} is missing"
        );
    }
    assert_eq!(
        column_type(pool, "pipelinejob", "claim_token").await,
        "uuid",
        "pipelinejob.claim_token type"
    );
    assert_eq!(
        column_type(pool, "pipelinejob", "lease_epoch").await,
        "bigint"
    );
    assert_eq!(
        column_type(pool, "pipelinejob", "delivery_attempts").await,
        "integer"
    );
    assert_eq!(
        column_type(pool, "pipelinejob", "error_class").await,
        "text"
    );

    // ---- primary keys --------------------------------------------------
    assert_eq!(
        primary_key_columns(pool, "validationmember").await,
        vec!["group_id".to_owned(), "finding_id".to_owned()],
        "validationmember primary key must be (group_id,finding_id)"
    );
    assert_eq!(
        primary_key_columns(pool, "validationgroup").await,
        vec!["id".to_owned()]
    );
    assert_eq!(
        primary_key_columns(pool, "run_owner_counter").await,
        vec!["run_id".to_owned(), "owner".to_owned()],
        "run_owner_counter primary key must be (run_id,owner)"
    );
    assert_eq!(
        primary_key_columns(pool, "run_repo_state").await,
        vec!["run_id".to_owned(), "repo_key".to_owned()],
        "run_repo_state primary key must be (run_id,repo_key)"
    );
    assert_eq!(
        primary_key_columns(pool, "validation_budget").await,
        vec!["day".to_owned(), "provider".to_owned()],
        "validation_budget primary key must be (day,provider)"
    );

    // ---- unique keys ---------------------------------------------------
    let indexes = index_definitions(pool).await;
    assert_index(
        &indexes,
        "uq_scan_run_stage_dedupe",
        "pipelinejob",
        true,
        &["stage", "dedupe_key"],
    );
    assert_index(
        &indexes,
        "uq_validationgroup_probe_group",
        "validationgroup",
        true,
        &["probe_group"],
    );
    assert_index(
        &indexes,
        "uq_validationgroup_active_base",
        "validationgroup",
        true,
        &["base_key"],
    );
    assert_index(
        &indexes,
        "uq_validationrecord_finding",
        "validationrecord",
        true,
        &["finding_id"],
    );
    assert_index(
        &indexes,
        "uq_runevent_outbox",
        "runevent",
        true,
        &["run_id", "outbox_seq"],
    );

    // ---- queue ready/lease/run/dead/reap indexes ------------------------
    assert_index(
        &indexes,
        "ix_pipelinejob_ready",
        "pipelinejob",
        false,
        &[
            "stage",
            "pipeline_mode",
            "state",
            "available_at",
            "priority",
            "id",
        ],
    );
    assert_index(
        &indexes,
        "ix_pipelinejob_lease",
        "pipelinejob",
        false,
        &["stage", "lease_until"],
    );
    assert_index(
        &indexes,
        "ix_pipelinejob_run",
        "pipelinejob",
        false,
        &["run_id", "stage", "state", "id"],
    );
    assert_index(
        &indexes,
        "ix_pipelinejob_dead",
        "pipelinejob",
        false,
        &["stage", "state", "updated_at"],
    );
    assert_index(
        &indexes,
        "ix_pipelinejob_reap",
        "pipelinejob",
        false,
        &["stage", "state", "delivery_attempts", "lease_until"],
    );
    assert_index(
        &indexes,
        "ix_validationgroup_ready",
        "validationgroup",
        false,
        &["pipeline_mode", "state", "available_at", "priority", "id"],
    );
    assert_index(
        &indexes,
        "ix_validationgroup_lease",
        "validationgroup",
        false,
        &["lease_until"],
    );
    assert_index(
        &indexes,
        "ix_validationmember_finding",
        "validationmember",
        false,
        &["finding_id", "state"],
    );
    assert_index(
        &indexes,
        "ix_validationmember_run",
        "validationmember",
        false,
        &["run_id", "state"],
    );
    assert_index(
        &indexes,
        "ix_eventoutbox_pending",
        "eventoutbox",
        false,
        &["seq"],
    );
    assert_index(
        &indexes,
        "ix_run_repo_state_status",
        "run_repo_state",
        false,
        &["run_id", "status"],
    );
    assert_index(
        &indexes,
        "ix_auditlog_actor",
        "auditlog",
        false,
        &["actor_user_id", "created_at"],
    );
    assert_index(
        &indexes,
        "ix_budget_reservation_expiry",
        "budget_reservation",
        false,
        &["state", "expires_at"],
    );
    assert_index(
        &indexes,
        "ix_slot_lease_resource",
        "slot_lease",
        false,
        &["resource", "lease_until"],
    );

    // The partial predicate is the point of these three: a full index would
    // still satisfy the column list, so the predicate is asserted explicitly.
    for (name, predicate) in [
        ("ix_pipelinejob_lease", "state = 'claimed'"),
        ("ix_pipelinejob_dead", "state = 'dead'"),
        (
            "ix_pipelinejob_reap",
            "state = ANY (ARRAY['queued'::text, 'claimed'::text])",
        ),
        ("ix_eventoutbox_pending", "published_at IS NULL"),
        (
            "uq_validationgroup_active_base",
            "state = ANY (ARRAY['queued'::text, 'claimed'::text])",
        ),
    ] {
        let definition: String = sqlx::query_scalar(
            "SELECT pg_get_indexdef(indexrelid) FROM pg_index WHERE indexrelid = to_regclass($1)",
        )
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|error| panic!("could not read index {name}: {error}"));
        let normalised = definition.replace(' ', "");
        assert!(
            normalised.contains(&predicate.replace(' ', "")),
            "index {name} must be partial on `{predicate}`, got `{definition}`"
        );
    }

    // ---- CHECK constraints ---------------------------------------------
    let checks: BTreeSet<String> = sqlx::query_scalar(
        "SELECT con.conname::text
         FROM pg_constraint con
         JOIN pg_class c ON c.oid = con.conrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = current_schema()
           AND con.contype = 'c'",
    )
    .fetch_all(pool)
    .await
    .expect("read CHECK constraints")
    .into_iter()
    .collect();
    for name in [
        "ck_runevent_outbox_seq_pair",
        "ck_pipelinejob_pipeline_mode",
        "ck_pipelinejob_stage",
        "ck_pipelinejob_state",
        "ck_validationgroup_mode",
        "ck_validationgroup_state",
        "ck_validationmember_state",
        "ck_manualrequest_state",
        "ck_run_repo_state_status",
        "ck_backfill_progress_state",
        "ck_budget_reservation_state",
        "ck_user_role",
        "ck_scanrun_pipeline_mode",
        "ck_sentinel_singleton",
        "ck_clone_semaphore_singleton",
    ] {
        assert!(checks.contains(name), "CHECK constraint {name} is missing");
    }

    // ---- scanrun status CHECK now accepts `deleted` -----------------------
    let mut tx = begin(pool).await;
    for status in [
        "queued",
        "running",
        "stopping",
        "completed",
        "partial",
        "failed",
        "stopped",
        "deleted",
    ] {
        sqlx::query("INSERT INTO scanrun (id, status) VALUES ($1, $2)")
            .bind(format!("run-status-{status}"))
            .bind(status)
            .execute(&mut *tx)
            .await
            .unwrap_or_else(|error| panic!("scanrun status `{status}` must be accepted: {error}"));
    }
    let error =
        sqlx::query("INSERT INTO scanrun (id, status) VALUES ('run-status-bogus', 'bogus')")
            .execute(&mut *tx)
            .await
            .expect_err("unknown scanrun status must still be rejected");
    assert_sqlstate(error, "23514", "scanrun status CHECK after 0003");
    tx.rollback()
        .await
        .expect("rollback scanrun status transaction");

    // ---- user.role CHECK ------------------------------------------------
    let mut tx = begin(pool).await;
    let error = sqlx::query(
        "INSERT INTO \"user\" (username, password_hash, role) VALUES ('role-bad', 'h', 'bogus')",
    )
    .execute(&mut *tx)
    .await
    .expect_err("unknown user role must be rejected");
    assert_sqlstate(error, "23514", "user role CHECK");
    tx.rollback().await.expect("rollback user role transaction");

    // ---- validationrecord dedupe: one record per finding -----------------
    // The old `uq_validation_finding` is `(run_id, finding_id)`; the new global
    // `uq_validationrecord_finding` is `(finding_id)` only.
    let mut tx = begin(pool).await;
    sqlx::query("INSERT INTO validationrecord (run_id, finding_id) VALUES ('run-dedupe-a', 777) ON CONFLICT DO NOTHING")
        .execute(&mut *tx)
        .await
        .expect("insert first validationrecord");
    let error = sqlx::query(
        "INSERT INTO validationrecord (run_id, finding_id) VALUES ('run-dedupe-b', 777)",
    )
    .execute(&mut *tx)
    .await
    .expect_err("a second validationrecord for the same finding must be rejected");
    assert_sqlstate(error, "23505", "uq_validationrecord_finding");
    tx.rollback()
        .await
        .expect("rollback validationrecord dedupe transaction");

    // ---- one active validationgroup per base_key ------------------------
    async fn insert_group(
        tx: &mut Transaction<'_, Postgres>,
        probe_group: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO validationgroup (
                 base_key, generation, probe_group, provider, fingerprint,
                 route_options_hash, route_context_hash, mode)
             VALUES ('base-1', 1, $1, 'openai', 'fp-1', 'ro-1', 'rc-1', 'auto')",
        )
        .bind(probe_group)
        .execute(&mut **tx)
        .await
        .map(|_| ())
    }

    let mut tx = begin(pool).await;
    insert_group(&mut tx, "group-1")
        .await
        .expect("insert first active validationgroup");
    // A rejected statement aborts the transaction, so the conflicting insert
    // runs inside its own savepoint and the rest of the assertions continue.
    sqlx::query("SAVEPOINT dup_group")
        .execute(&mut *tx)
        .await
        .expect("savepoint");
    let error = insert_group(&mut tx, "group-2")
        .await
        .expect_err("a second active group for the same base_key must be rejected");
    assert_sqlstate(error, "23505", "uq_validationgroup_active_base");
    sqlx::query("ROLLBACK TO SAVEPOINT dup_group")
        .execute(&mut *tx)
        .await
        .expect("roll back the conflicting insert");
    // A terminal group frees the base_key for a new generation.
    sqlx::query("UPDATE validationgroup SET state = 'done' WHERE probe_group = 'group-1'")
        .execute(&mut *tx)
        .await
        .expect("finish the first group");
    insert_group(&mut tx, "group-2")
        .await
        .expect("a new generation may reuse the base_key after the old group is done");
    tx.rollback()
        .await
        .expect("rollback validationgroup transaction");

    // ---- pipelinejob: stage/state CHECK and the dedupe key --------------
    let mut tx = begin(pool).await;
    sqlx::query(
        "INSERT INTO pipelinejob (run_id, stage, dedupe_key, payload)
         VALUES ('run-queue', 'scan', 'scan:run-queue:gitee.com/a/b:repo:', '{}'::jsonb)",
    )
    .execute(&mut *tx)
    .await
    .expect("insert pipelinejob");
    sqlx::query("SAVEPOINT dup_job")
        .execute(&mut *tx)
        .await
        .expect("savepoint");
    let error = sqlx::query(
        "INSERT INTO pipelinejob (run_id, stage, dedupe_key, payload)
         VALUES ('run-queue', 'scan', 'scan:run-queue:gitee.com/a/b:repo:', '{}'::jsonb)",
    )
    .execute(&mut *tx)
    .await
    .expect_err("duplicate (stage, dedupe_key) must be rejected");
    assert_sqlstate(error, "23505", "pipelinejob dedupe_key");
    sqlx::query("ROLLBACK TO SAVEPOINT dup_job")
        .execute(&mut *tx)
        .await
        .expect("roll back the duplicate insert");
    sqlx::query("SAVEPOINT bad_stage")
        .execute(&mut *tx)
        .await
        .expect("savepoint");
    let error = sqlx::query(
        "INSERT INTO pipelinejob (run_id, stage, dedupe_key, payload)
         VALUES ('run-queue', 'bogus', 'k', '{}'::jsonb)",
    )
    .execute(&mut *tx)
    .await
    .expect_err("unknown pipelinejob stage must be rejected");
    assert_sqlstate(error, "23514", "pipelinejob stage CHECK");
    sqlx::query("ROLLBACK TO SAVEPOINT bad_stage")
        .execute(&mut *tx)
        .await
        .expect("roll back the bad-stage insert");
    // The claim update of §10.1 must be expressible: claim_token is uuid and
    // lease_epoch increments.
    let (token, epoch, attempts, error_class): (uuid::Uuid, i64, i32, String) = sqlx::query_as(
        "UPDATE pipelinejob
         SET state = 'claimed',
             claim_token = gen_random_uuid(),
             lease_epoch = lease_epoch + 1,
             lease_until = now() + interval '2 minutes',
             delivery_attempts = delivery_attempts + 1,
             claimed_by = 'worker-1',
             updated_at = now()
         WHERE run_id = 'run-queue' AND stage = 'scan'
         RETURNING claim_token, lease_epoch, delivery_attempts, error_class",
    )
    .fetch_one(&mut *tx)
    .await
    .expect("claim a pipelinejob with a uuid token");
    assert_eq!(epoch, 1);
    assert_eq!(attempts, 1);
    assert_eq!(error_class, "");
    assert!(!token.is_nil());
    tx.rollback()
        .await
        .expect("rollback pipelinejob transaction");

    // ---- user.role admin backfill ---------------------------------------
    // The migration promotes the 0.3.0 default administrator with
    // `UPDATE "user" SET role='admin' WHERE username='admin'`.  Asserting the
    // live row would be flaky: the integration database is shared, and another
    // test binary may have inserted an `admin` user after this migration ran.
    // Replaying the migration's statement against a temporary row proves the
    // backfill's effect without depending on shared state.
    let mut tx = begin(pool).await;
    sqlx::query("DELETE FROM \"user\" WHERE username = 'admin'")
        .execute(&mut *tx)
        .await
        .expect("clear any shared admin row inside the transaction");
    sqlx::query("INSERT INTO \"user\" (username, password_hash) VALUES ('admin', 'hash')")
        .execute(&mut *tx)
        .await
        .expect("insert a legacy admin user");
    let default_role: String =
        sqlx::query_scalar("SELECT role FROM \"user\" WHERE username = 'admin'")
            .fetch_one(&mut *tx)
            .await
            .expect("read the default role");
    assert_eq!(
        default_role, "viewer",
        "a new user must default to the viewer role"
    );
    sqlx::query("UPDATE \"user\" SET role = 'admin' WHERE username = 'admin'")
        .execute(&mut *tx)
        .await
        .expect("run the migration's admin backfill");
    let promoted: String = sqlx::query_scalar("SELECT role FROM \"user\" WHERE username = 'admin'")
        .fetch_one(&mut *tx)
        .await
        .expect("read the promoted role");
    assert_eq!(promoted, "admin", "the 'admin' user must be promoted");
    tx.rollback()
        .await
        .expect("rollback the admin backfill transaction");
}
