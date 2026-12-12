//! 0.3.0 SQLite import round trip (Task 5.2).
//!
//! `cargo test` is hermetic: unless `AKC_TEST_DATABASE_URL` points at a
//! disposable PostgreSQL 16 database, the integration test prints `SKIP` and
//! does not fail.  The pure mapping helpers are covered by the unit tests in
//! `src/import.rs`.

use std::path::Path;

use akc_panel::crypto::Sealer;
use akc_panel::db::Db;
use akc_panel::import::{ImportOptions, import_legacy};

fn database_url() -> Option<String> {
    std::env::var("AKC_TEST_DATABASE_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn create_legacy_database(path: &Path, old: &Sealer) {
    let connection = rusqlite::Connection::open(path).expect("open sqlite");
    connection
        .execute_batch(
            r#"
            CREATE TABLE "user" (id INTEGER PRIMARY KEY, username TEXT, password_hash TEXT,
                created_at TEXT, last_login_at TEXT);
            CREATE TABLE scanrun (id TEXT PRIMARY KEY, status TEXT, params_json TEXT, run_dir TEXT,
                out_dir TEXT, state_db TEXT, pid INTEGER, event_offset INTEGER, exit_code INTEGER,
                error TEXT, summary_json TEXT, progress_json TEXT, created_at TEXT,
                started_at TEXT, finished_at TEXT, deleted_at TEXT);
            CREATE TABLE runevent (id INTEGER PRIMARY KEY, run_id TEXT, seq INTEGER, event TEXT,
                payload_json TEXT, created_at TEXT);
            CREATE TABLE repository (id INTEGER PRIMARY KEY, repo_id INTEGER, full_name TEXT,
                created_at TEXT, first_seen_at TEXT, stars INTEGER, forks INTEGER, fork INTEGER,
                source TEXT, metadata_json TEXT, last_seen_run_id TEXT);
            CREATE TABLE finding (id INTEGER PRIMARY KEY, run_id TEXT, repo TEXT, repo_source TEXT,
                provider TEXT, key_type TEXT, status TEXT, reasons_json TEXT,
                raw_key_encrypted TEXT, line_text_encrypted TEXT, masked_key TEXT,
                fingerprint TEXT, blob_oid TEXT, path TEXT, line INTEGER, scope TEXT,
                confidence REAL, match_reason TEXT, discovery_query TEXT,
                validation_status TEXT, validation_method TEXT, quota_status TEXT,
                quota_kind TEXT, quota_raw TEXT, state TEXT, created_at TEXT);
            CREATE TABLE validationrecord (id INTEGER PRIMARY KEY, run_id TEXT, finding_id INTEGER,
                provider TEXT, status TEXT, method TEXT, http_status INTEGER, endpoint TEXT,
                latency_ms INTEGER, quota_limit TEXT, quota_used TEXT, quota_remaining TEXT,
                quota_status TEXT, quota_kind TEXT, quota_raw TEXT, attempts_json TEXT, error TEXT,
                checked_at TEXT);
            CREATE TABLE keywordstat (id INTEGER PRIMARY KEY, run_id TEXT, query TEXT, score REAL,
                runs INTEGER, hits INTEGER, scans INTEGER, survivors INTEGER, validated INTEGER,
                valid INTEGER, high_value INTEGER, cooldown INTEGER, last_hit TEXT,
                recent_json TEXT);
            CREATE TABLE auditlog (id INTEGER PRIMARY KEY, action TEXT, target TEXT, ip TEXT,
                user_agent TEXT, payload_json TEXT, created_at TEXT);
            CREATE TABLE appsetting (key TEXT PRIMARY KEY, value_json TEXT, encrypted INTEGER,
                updated_at TEXT);
            "#,
        )
        .expect("schema");
    connection
        .execute(
            r#"INSERT INTO "user" (username, password_hash, created_at)
               VALUES ('admin', '$argon2id$legacy', '2026-12-06 02:22:46.039257')"#,
            [],
        )
        .expect("user");
    connection
        .execute(
            "INSERT INTO scanrun (id, status, params_json, created_at) VALUES
                ('run-1', 'completed', '{\"max_repos\": 5}', '2026-12-06 02:22:46.039257')",
            [],
        )
        .expect("run");
    let raw = old.seal("sk-live-imported-value");
    let line = old.seal("API_KEY=sk-live-imported-value");
    connection
        .execute(
            "INSERT INTO finding (run_id, repo, provider, status, reasons_json,
                raw_key_encrypted, line_text_encrypted, masked_key, fingerprint, path, line, scope,
                state, created_at) VALUES
                ('run-1', 'acme/demo', 'openai', 'UNVERIFIED', '[\"label\"]',
                 ?1, ?2, 'sk-liv********alue', 'fp-1', 'config.env', 3, 'head', 'new',
                 '2026-12-06 02:22:46.039257')",
            rusqlite::params![raw, line],
        )
        .expect("finding");
    let token = old.seal("gitee-token-value");
    connection
        .execute(
            "INSERT INTO appsetting (key, value_json, encrypted, updated_at)
             VALUES ('gitee_token', ?1, 1, '2026-12-06 02:22:46.039257')",
            rusqlite::params![token],
        )
        .expect("setting");
    connection
        .execute(
            "INSERT INTO appsetting (key, value_json, encrypted) VALUES ('schedule_config',
                '{\"enabled\": false}', 0)",
            [],
        )
        .expect("plain setting");
}

async fn clean(pool: &sqlx::PgPool) {
    for table in [
        "verificationevidence",
        "credentialroute",
        "credential",
        "validationrecord",
        "runevent",
        "keywordstat",
        "auditlog",
        "finding",
        "repository",
        "scanrun",
        "appsetting",
        "\"user\"",
    ] {
        let sql = format!("DELETE FROM {table}");
        sqlx::query(&sql).execute(pool).await.expect("clean");
    }
}

#[tokio::test]
async fn legacy_import_is_idempotent_and_reencrypts_secrets() {
    let Some(url) = database_url() else {
        println!("SKIP: AKC_TEST_DATABASE_URL is not set; the PostgreSQL import test was not run.");
        return;
    };
    let db = Db::connect(&url).await.expect("connect");
    db.migrate().await.expect("migrate");
    clean(db.pool()).await;

    let directory = tempfile::tempdir().expect("tempdir");
    let source = directory.path().join("panel.db");
    let old_secret = "old-panel-secret-value-0123456789";
    let new_secret = "new-panel-secret-value-0123456789";
    create_legacy_database(&source, &Sealer::new(old_secret));

    let options = ImportOptions {
        source: source.clone(),
        old_secret: old_secret.to_owned(),
        new_secret: new_secret.to_owned(),
    };
    let report = import_legacy(&options, db.pool()).await.expect("import");
    assert!(report.imported() >= 4, "report: {report:?}");
    assert_eq!(report.errors(), 0, "report: {report:?}");

    let second = import_legacy(&options, db.pool()).await.expect("re-import");
    assert_eq!(second.errors(), 0, "re-import must be idempotent");

    let findings: i64 = sqlx::query_scalar("SELECT count(*) FROM finding")
        .fetch_one(db.pool())
        .await
        .expect("count findings");
    assert_eq!(findings, 1, "the finding upsert must not duplicate rows");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM scanrun")
        .fetch_one(db.pool())
        .await
        .expect("count runs");
    assert_eq!(runs, 1);

    let stored: String = sqlx::query_scalar("SELECT raw_key_encrypted FROM finding")
        .fetch_one(db.pool())
        .await
        .expect("raw key token");
    let new = Sealer::new(new_secret);
    assert_eq!(new.open(&stored), "sk-live-imported-value");
    let old = Sealer::new(old_secret);
    assert_eq!(old.open(&stored), "", "the ciphertext must be re-encrypted");

    let token: String =
        sqlx::query_scalar("SELECT value_json FROM appsetting WHERE key = 'gitee_token'")
            .fetch_one(db.pool())
            .await
            .expect("gitee token");
    assert_eq!(new.open(&token), "gitee-token-value");
    let encrypted: bool =
        sqlx::query_scalar("SELECT encrypted FROM appsetting WHERE key = 'gitee_token'")
            .fetch_one(db.pool())
            .await
            .expect("flag");
    assert!(encrypted, "the encrypted flag stays a boolean");

    // A wrong old secret must not silently drop key material.
    let wrong = ImportOptions {
        source,
        old_secret: "wrong-secret".to_owned(),
        new_secret: new_secret.to_owned(),
    };
    let third = import_legacy(&wrong, db.pool())
        .await
        .expect("third import");
    assert!(third.errors() >= 2, "report: {third:?}");
}
