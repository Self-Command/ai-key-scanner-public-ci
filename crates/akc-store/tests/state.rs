//! Integration tests for the 0.3.0-compatible SQLite state store.
//!
//! Schema assertions are intentionally white-box: the column list is a
//! compatibility contract with the Python tool, so it is checked against a
//! literal expectation instead of being derived from the implementation.

use std::path::PathBuf;
use std::sync::Arc;

use akc_core::models::{RepoInfo, ScanMode};
use akc_store::{Counts, RECOVERED_ERROR, ScanOutcome, StateStore};
use rusqlite::{Connection, params};
use tempfile::TempDir;

fn db_path(dir: &TempDir) -> PathBuf {
    dir.path().join("state.db")
}

fn open_store(dir: &TempDir) -> StateStore {
    StateStore::open(db_path(dir)).expect("open state store")
}

fn raw_connection(dir: &TempDir) -> Connection {
    Connection::open(db_path(dir)).expect("open raw sqlite connection")
}

fn discovered_at(dir: &TempDir, full_name: &str) -> String {
    raw_connection(dir)
        .query_row(
            "SELECT discovered_at FROM repos WHERE full_name = ?1",
            params![full_name],
            |row| row.get(0),
        )
        .expect("read discovered_at")
}

#[test]
fn schema_keeps_the_0_3_0_prefix_and_appends_scan_state_columns() {
    let dir = tempfile::tempdir().expect("temp dir");
    let _store = open_store(&dir);
    let conn = raw_connection(&dir);

    let actual: Vec<(String, String, i64, Option<String>, i64)> = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(repos)")
            .expect("table_info");
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .expect("query table_info");
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .expect("collect table_info")
    };

    // (name, declared type, NOT NULL, default, primary-key position)
    let expected = [
        ("full_name", "TEXT", 0, None, 1),
        ("created_at", "TEXT", 1, Some("''"), 0),
        ("stars", "INTEGER", 1, Some("0"), 0),
        ("forks", "INTEGER", 1, Some("0"), 0),
        ("source", "TEXT", 1, Some("''"), 0),
        ("status", "TEXT", 1, Some("'discovered'"), 0),
        ("error", "TEXT", 1, Some("''"), 0),
        ("discovered_at", "TEXT", 1, Some("''"), 0),
        ("started_at", "TEXT", 1, Some("''"), 0),
        ("completed_at", "TEXT", 1, Some("''"), 0),
        ("duration_s", "REAL", 1, Some("0"), 0),
        ("files_total", "INTEGER", 1, Some("0"), 0),
        ("files_scanned", "INTEGER", 1, Some("0"), 0),
        ("detector", "TEXT", 1, Some("''"), 0),
        ("pushed_at", "TEXT", 1, Some("''"), 0),
        ("updated_at", "TEXT", 1, Some("''"), 0),
        ("repo_version", "TEXT", 1, Some("''"), 0),
        ("head_scanned", "INTEGER", 1, Some("0"), 0),
        ("history_scanned", "INTEGER", 1, Some("0"), 0),
        ("head_version", "TEXT", 1, Some("''"), 0),
        ("history_version", "TEXT", 1, Some("''"), 0),
        ("failure_kind", "TEXT", 1, Some("''"), 0),
        ("retryable", "INTEGER", 1, Some("0"), 0),
    ];

    assert_eq!(actual.len(), expected.len(), "column count");
    for (index, (actual, expected)) in actual.iter().zip(expected).enumerate() {
        assert_eq!(actual.0, expected.0, "column {index} name");
        assert_eq!(actual.1, expected.1, "column {} type", expected.0);
        assert_eq!(actual.2, expected.2, "column {} not-null", expected.0);
        assert_eq!(
            actual.3.as_deref(),
            expected.3,
            "column {} default",
            expected.0
        );
        assert_eq!(actual.4, expected.4, "column {} primary key", expected.0);
    }
}

#[test]
fn open_recovers_scanning_rows_to_discovered() {
    let dir = tempfile::tempdir().expect("temp dir");

    let store = open_store(&dir);
    store
        .add_repo(&RepoInfo::new("Owner/Recovered"))
        .expect("add repo");
    store.mark_started("owner/recovered").expect("mark started");
    assert_eq!(store.status("owner/recovered").expect("status"), "scanning");
    store.close().expect("close");

    let store = StateStore::open(db_path(&dir)).expect("reopen store");
    assert_eq!(
        store.status("owner/recovered").expect("status"),
        "discovered"
    );
    let pending = store
        .pending_repos(false, None)
        .expect("pending after recovery");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].full_name, "owner/recovered");
    assert_eq!(pending[0].metadata_str("resume_status"), Some("discovered"));

    let conn = raw_connection(&dir);
    let (status, error): (String, String) = conn
        .query_row(
            "SELECT status, error FROM repos WHERE full_name = 'owner/recovered'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read recovered row");
    assert_eq!(status, "discovered");
    assert_eq!(error, RECOVERED_ERROR);
    assert_eq!(error, "interrupted scan recovered for retry");
}

#[test]
fn add_repo_lowercases_and_is_an_idempotent_upsert() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    let mut repo = RepoInfo::new("Owner/Repo");
    repo.created_at = "2024-01-01T00:00:00+00:00".to_owned();
    repo.stars = 1;
    repo.forks = 2;
    repo.source = "gitee".to_owned();
    store.add_repo(&repo).expect("first add");
    let first_discovered_at = discovered_at(&dir, "owner/repo");

    assert_eq!(store.status("OWNER/REPO").expect("status"), "discovered");
    assert_eq!(store.counts().expect("counts").total, 1);

    // Re-adding a repository that is mid-scan must not reset its status, and
    // the original discovery timestamp must survive.
    store.mark_started("owner/repo").expect("mark started");
    repo.created_at = "2025-02-02T00:00:00+00:00".to_owned();
    repo.stars = 11;
    repo.forks = 22;
    repo.source = "manual".to_owned();
    store.add_repo(&repo).expect("second add");

    let conn = raw_connection(&dir);
    let (created_at, stars, forks, source, status, stored_discovered_at) = conn
        .query_row(
            "SELECT created_at, stars, forks, source, status, discovered_at \
             FROM repos WHERE full_name = 'owner/repo'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .expect("read upserted row");
    assert_eq!(created_at, "2025-02-02T00:00:00+00:00");
    assert_eq!(stars, 11);
    assert_eq!(forks, 22);
    assert_eq!(source, "manual");
    assert_eq!(status, "scanning");
    assert_eq!(stored_discovered_at, first_discovered_at);
    assert_eq!(store.counts().expect("counts").total, 1);
}

#[test]
fn has_attempted_matches_the_0_3_0_status_rules() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    assert_eq!(store.status("ghost/repo").expect("status"), "");
    assert!(!store.has_attempted("ghost/repo", false).expect("attempted"));
    assert!(!store.has_attempted("ghost/repo", true).expect("attempted"));

    store
        .add_repo(&RepoInfo::new("owner/fresh"))
        .expect("add fresh");
    assert!(
        !store
            .has_attempted("owner/fresh", false)
            .expect("attempted")
    );

    store
        .add_repo(&RepoInfo::new("owner/running"))
        .expect("add running");
    store.mark_started("owner/running").expect("mark started");
    assert!(
        !store
            .has_attempted("owner/running", false)
            .expect("attempted")
    );

    store
        .add_repo(&RepoInfo::new("owner/done"))
        .expect("add done");
    store.mark_started("owner/done").expect("mark started");
    store
        .mark_done("owner/done", &ScanOutcome::default())
        .expect("mark done");
    assert!(store.has_attempted("owner/done", false).expect("attempted"));
    assert!(store.has_attempted("owner/done", true).expect("attempted"));

    store
        .add_repo(&RepoInfo::new("owner/failed"))
        .expect("add failed");
    store.mark_started("owner/failed").expect("mark started");
    store
        .mark_done(
            "owner/failed",
            &ScanOutcome {
                error: Some("clone failed".to_owned()),
                ..ScanOutcome::default()
            },
        )
        .expect("mark failed");
    assert!(
        store
            .has_attempted("owner/failed", false)
            .expect("attempted")
    );
    assert!(
        !store
            .has_attempted("owner/failed", true)
            .expect("attempted")
    );

    // 0.3.0's `mark_started` upserts, so it also creates a row that was never
    // announced by discovery.
    store
        .mark_started("owner/started-without-discovery")
        .expect("mark started without discovery");
    assert_eq!(
        store
            .status("owner/started-without-discovery")
            .expect("status"),
        "scanning"
    );
}

#[test]
fn pending_repos_filters_sorts_and_limits() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    for name in ["zeta/one", "beta/two", "alpha/three", "gamma/four"] {
        store
            .add_repo(&RepoInfo::new(name))
            .unwrap_or_else(|error| panic!("add {name}: {error}"));
    }
    // Finished repositories are never pending, even with `retry_failed`. Its
    // early timestamp would put it first if the status filter regressed.
    store
        .add_repo(&RepoInfo::new("delta/five"))
        .expect("add done repo");
    store.mark_started("delta/five").expect("start delta");
    store
        .mark_done("delta/five", &ScanOutcome::default())
        .expect("done delta");
    {
        let conn = raw_connection(&dir);
        for (name, timestamp) in [
            ("zeta/one", "2024-01-01T00:00:00+00:00"),
            ("beta/two", "2024-01-02T00:00:00+00:00"),
            ("alpha/three", "2024-01-02T00:00:00+00:00"),
            ("gamma/four", "2024-01-03T00:00:00+00:00"),
            ("delta/five", "2023-12-31T00:00:00+00:00"),
        ] {
            conn.execute(
                "UPDATE repos SET discovered_at = ?1 WHERE full_name = ?2",
                params![timestamp, name],
            )
            .expect("set discovered_at");
        }
    }
    store
        .mark_done(
            "gamma/four",
            &ScanOutcome {
                error: Some("boom".to_owned()),
                ..ScanOutcome::default()
            },
        )
        .expect("mark gamma failed");

    let pending = store.pending_repos(false, None).expect("pending");
    let names: Vec<&str> = pending.iter().map(|repo| repo.full_name.as_str()).collect();
    assert_eq!(names, ["zeta/one", "alpha/three", "beta/two"]);

    let limited = store
        .pending_repos(false, Some(2))
        .expect("limited pending");
    let names: Vec<&str> = limited.iter().map(|repo| repo.full_name.as_str()).collect();
    assert_eq!(names, ["zeta/one", "alpha/three"]);
    assert!(
        store
            .pending_repos(false, Some(0))
            .expect("zero limit")
            .is_empty()
    );

    let retried = store.pending_repos(true, None).expect("retry pending");
    let names: Vec<&str> = retried.iter().map(|repo| repo.full_name.as_str()).collect();
    assert_eq!(names, ["zeta/one", "alpha/three", "beta/two", "gamma/four"]);

    let first = &pending[0];
    assert_eq!(first.clone_url, "https://gitee.com/zeta/one.git");
    assert_eq!(first.source, "resume");
    assert_eq!(first.metadata_str("resume_status"), Some("discovered"));
    let failed = &retried[3];
    assert_eq!(failed.metadata_str("resume_status"), Some("failed"));
}

#[test]
fn counts_report_lifecycle_totals_and_unexpected_statuses() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    for name in ["a/one", "b/two", "c/three", "d/four", "e/five"] {
        store
            .add_repo(&RepoInfo::new(name))
            .unwrap_or_else(|error| panic!("add {name}: {error}"));
    }
    store.mark_started("a/one").expect("start a");
    store
        .mark_done("a/one", &ScanOutcome::default())
        .expect("done a");
    store.mark_started("b/two").expect("start b");
    store
        .mark_done(
            "b/two",
            &ScanOutcome {
                error: Some("failed".to_owned()),
                ..ScanOutcome::default()
            },
        )
        .expect("fail b");
    store.mark_started("c/three").expect("start c");

    assert_eq!(
        store.counts().expect("counts"),
        Counts {
            discovered: 2,
            scanning: 1,
            done: 1,
            failed: 1,
            other: 0,
            total: 5,
            finished: 2,
        }
    );

    raw_connection(&dir)
        .execute(
            "INSERT INTO repos (full_name, status) VALUES ('x/six', 'mystery')",
            [],
        )
        .expect("insert unexpected status");
    let counts = store.counts().expect("counts with unexpected status");
    assert_eq!(counts.other, 1);
    assert_eq!(counts.total, 6);
    assert_eq!(counts.finished, 2);
}

#[test]
fn mark_done_writes_success_columns() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    store
        .add_repo(&RepoInfo::new("owner/success"))
        .expect("add repo");
    store.mark_started("owner/success").expect("mark started");
    store
        .mark_done(
            "owner/success",
            &ScanOutcome {
                error: None,
                duration_s: 12.5,
                files_total: 321,
                files_scanned: 123,
                detector: "builtin".to_owned(),
                ..ScanOutcome::default()
            },
        )
        .expect("mark done");

    assert_eq!(store.status("owner/success").expect("status"), "done");
    assert!(
        store
            .has_attempted("owner/success", false)
            .expect("attempted")
    );

    let conn = raw_connection(&dir);
    let (status, error, started_at, completed_at, duration_s, files_total, files_scanned, detector) =
        conn.query_row(
            "SELECT status, error, started_at, completed_at, duration_s, \
                    files_total, files_scanned, detector \
             FROM repos WHERE full_name = 'owner/success'",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, f64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .expect("read done row");
    assert_eq!(status, "done");
    assert_eq!(error, "");
    assert!(!started_at.is_empty(), "started_at must be stamped");
    assert!(completed_at.ends_with("+00:00"), "got {completed_at}");
    assert_eq!(duration_s, 12.5);
    assert_eq!(files_total, 321);
    assert_eq!(files_scanned, 123);
    assert_eq!(detector, "builtin");
}

#[test]
fn mark_done_failure_stores_status_and_error() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    store
        .add_repo(&RepoInfo::new("owner/failure"))
        .expect("add repo");
    store.mark_started("owner/failure").expect("mark started");
    store
        .mark_done(
            "owner/failure",
            &ScanOutcome {
                error: Some("clone failed: boom".to_owned()),
                duration_s: 1.25,
                files_total: 9,
                files_scanned: 4,
                detector: "api".to_owned(),
                ..ScanOutcome::default()
            },
        )
        .expect("mark failed");

    assert_eq!(store.status("owner/failure").expect("status"), "failed");
    assert!(
        store
            .has_attempted("owner/failure", false)
            .expect("attempted")
    );
    assert!(
        !store
            .has_attempted("owner/failure", true)
            .expect("attempted")
    );

    let conn = raw_connection(&dir);
    let (error, completed_at, detector): (String, String, String) = conn
        .query_row(
            "SELECT error, completed_at, detector FROM repos WHERE full_name = 'owner/failure'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("read failed row");
    assert_eq!(error, "clone failed: boom");
    assert!(completed_at.ends_with("+00:00"), "got {completed_at}");
    assert_eq!(detector, "api");
}

#[test]
fn rate_limit_failures_are_retryable_not_terminal() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);
    let repo = RepoInfo::new("owner/rate-limited");
    store.add_repo(&repo).expect("add repo");
    store.mark_started(&repo.full_name).expect("mark started");
    store
        .mark_done(
            &repo.full_name,
            &ScanOutcome {
                error: Some(
                    "gitee authentication failed with HTTP 403: \
                     403 Forbidden (Rate Limit Exceeded)"
                        .to_owned(),
                ),
                ..ScanOutcome::default()
            },
        )
        .expect("mark rate limited");

    assert_eq!(store.status(&repo.full_name).expect("status"), "failed");
    assert!(
        store
            .should_scan(&repo, ScanMode::Head, false)
            .expect("should retry rate limit"),
        "a 403 rate-limit response is not a permanent repository failure"
    );
    assert!(
        store
            .blocked_failed_names(false)
            .expect("blocked names")
            .is_empty(),
        "rate-limited names must not be skipped before detail"
    );

    let conn = raw_connection(&dir);
    let (kind, retryable): (String, i64) = conn
        .query_row(
            "SELECT failure_kind, retryable FROM repos WHERE full_name = ?1",
            params![repo.full_name.to_lowercase()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read classification");
    assert_eq!(kind, "rate_limited");
    assert_eq!(retryable, 1);
}

#[test]
fn reopening_an_old_database_backfills_failure_classifications() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);
    for (name, error) in [
        (
            "owner/rate",
            "gitee authentication failed with HTTP 403: 403 Forbidden (Rate Limit Exceeded)",
        ),
        (
            "owner/dead",
            "git command timed out after 180s (git clone --depth 1)",
        ),
    ] {
        let repo = RepoInfo::new(name);
        store.add_repo(&repo).expect("add repo");
        store.mark_started(name).expect("mark started");
        store
            .mark_done(
                name,
                &ScanOutcome {
                    error: Some(error.to_owned()),
                    ..ScanOutcome::default()
                },
            )
            .expect("mark failed");
    }
    {
        let conn = raw_connection(&dir);
        conn.execute("UPDATE repos SET failure_kind = '', retryable = 0", [])
            .expect("simulate pre-classification rows");
    }
    drop(store);

    let store = StateStore::open(db_path(&dir)).expect("reopen and backfill");
    assert!(
        store
            .should_scan(&RepoInfo::new("owner/rate"), ScanMode::Head, false)
            .expect("rate-limit eligibility"),
        "historical rate-limit failures must be retried"
    );
    assert!(
        !store
            .should_scan(&RepoInfo::new("owner/dead"), ScanMode::Head, false)
            .expect("terminal eligibility"),
        "a terminal clone timeout remains skipped"
    );
    let blocked = store.blocked_failed_names(false).expect("blocked names");
    assert!(blocked.contains("owner/dead"));
    assert!(!blocked.contains("owner/rate"));
}

#[test]
fn mark_done_truncates_long_errors_to_1000_characters() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    store
        .add_repo(&RepoInfo::new("owner/long-error"))
        .expect("add repo");
    store
        .mark_done(
            "owner/long-error",
            &ScanOutcome {
                // Multi-byte characters prove the limit is counted in
                // characters, like Python's slicing, not in UTF-8 bytes.
                error: Some("é".repeat(1500)),
                ..ScanOutcome::default()
            },
        )
        .expect("mark failed");

    let conn = raw_connection(&dir);
    let stored: String = conn
        .query_row(
            "SELECT error FROM repos WHERE full_name = 'owner/long-error'",
            [],
            |row| row.get(0),
        )
        .expect("read stored error");
    assert_eq!(stored.chars().count(), 1000);
    assert_eq!(stored, "é".repeat(1000));
}

#[test]
fn mark_done_treats_empty_error_as_success() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);

    store
        .add_repo(&RepoInfo::new("owner/empty-error"))
        .expect("add repo");
    store
        .mark_done(
            "owner/empty-error",
            &ScanOutcome {
                error: Some(String::new()),
                ..ScanOutcome::default()
            },
        )
        .expect("mark done");

    assert_eq!(store.status("owner/empty-error").expect("status"), "done");
    let conn = raw_connection(&dir);
    let error: String = conn
        .query_row(
            "SELECT error FROM repos WHERE full_name = 'owner/empty-error'",
            [],
            |row| row.get(0),
        )
        .expect("read error");
    assert_eq!(error, "");
}

#[test]
fn open_creates_missing_parent_directories_and_close_reports_success() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = dir.path().join("nested").join("deeper").join("state.db");

    let store = StateStore::open(&path).expect("open store with missing parents");
    assert!(path.exists(), "database file must be created");
    assert_eq!(store.path(), path.as_path());
    store.close().expect("close store");
    assert!(path.exists(), "close must not remove the database");
}

#[test]
fn store_is_send_and_sync_across_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<StateStore>();

    let dir = tempfile::tempdir().expect("temp dir");
    let store = Arc::new(open_store(&dir));
    let mut handles = Vec::new();
    for worker in 0..4 {
        let store = Arc::clone(&store);
        handles.push(std::thread::spawn(move || {
            for index in 0..10 {
                store
                    .add_repo(&RepoInfo::new(format!("owner/w{worker}-r{index}")))
                    .expect("concurrent add");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("worker thread");
    }
    assert_eq!(store.counts().expect("counts").total, 40);
}

fn versioned_repo(name: &str, pushed_at: &str, updated_at: &str) -> RepoInfo {
    let mut repo = RepoInfo::new(name);
    repo.pushed_at = pushed_at.to_owned();
    repo.updated_at = updated_at.to_owned();
    repo
}

fn mark_version_done(store: &StateStore, repo: &RepoInfo, mode: ScanMode) {
    store
        .mark_done(
            &repo.full_name,
            &ScanOutcome {
                scan_mode: Some(mode),
                repo_version: akc_store::repo_version(repo),
                detector: mode.as_str().to_owned(),
                ..ScanOutcome::default()
            },
        )
        .expect("mark versioned scan done");
}

#[test]
fn head_then_full_history_is_allowed_but_same_version_is_not_repeated() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = db_path(&dir);
    let repo = versioned_repo(
        "owner/head-first",
        "2026-12-07T10:00:00+08:00",
        "2026-12-07T09:00:00+08:00",
    );
    {
        let store = StateStore::open(&path).expect("open state");
        store.add_repo(&repo).expect("add repo");
        store.mark_started(&repo.full_name).expect("start");
        mark_version_done(&store, &repo, ScanMode::Head);
        assert!(
            !store
                .should_scan(&repo, ScanMode::Head, false)
                .expect("head decision"),
            "the same HEAD version must not be scanned twice"
        );
        assert!(
            store
                .should_scan(&repo, ScanMode::FullHistory, false)
                .expect("history decision"),
            "HEAD coverage must not block the full-history upgrade"
        );
        store.mark_started(&repo.full_name).expect("start history");
        mark_version_done(&store, &repo, ScanMode::FullHistory);
    }

    let store = StateStore::open(&path).expect("reopen state");
    assert!(
        !store
            .should_scan(&repo, ScanMode::FullHistory, false)
            .expect("persisted history decision"),
        "full-history completion must survive a process restart"
    );
    assert!(
        !store
            .should_scan(&repo, ScanMode::Head, false)
            .expect("history blocks head"),
        "a completed full-history scan covers the same HEAD version"
    );
}

#[test]
fn head_rescan_requires_a_repository_update() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);
    let first = versioned_repo(
        "owner/head-update",
        "2026-12-07T10:00:00+08:00",
        "2026-12-07T09:00:00+08:00",
    );
    store.add_repo(&first).expect("add first");
    store.mark_started(&first.full_name).expect("start");
    mark_version_done(&store, &first, ScanMode::Head);
    assert!(
        !store
            .should_scan(&first, ScanMode::Head, false)
            .expect("same HEAD")
    );

    let updated = versioned_repo(
        "owner/head-update",
        "2026-12-07T11:00:00+08:00",
        "2026-12-07T10:30:00+08:00",
    );
    store.add_repo(&updated).expect("refresh");
    assert!(
        store
            .should_scan(&updated, ScanMode::Head, false)
            .expect("updated HEAD"),
        "a repository update must permit a new HEAD scan"
    );
}

#[test]
fn a_gitee_pushed_at_change_allows_another_full_history_scan() {
    let dir = tempfile::tempdir().expect("temp dir");
    let store = open_store(&dir);
    let first = versioned_repo(
        "owner/updated",
        "2026-12-07T10:00:00+08:00",
        "2026-12-07T09:00:00+08:00",
    );
    store.add_repo(&first).expect("add first version");
    store.mark_started(&first.full_name).expect("start");
    mark_version_done(&store, &first, ScanMode::FullHistory);
    assert!(
        !store
            .should_scan(&first, ScanMode::FullHistory, false)
            .expect("same version")
    );

    let updated = versioned_repo(
        "owner/updated",
        "2026-12-07T11:00:00+08:00",
        "2026-12-07T11:00:00+08:00",
    );
    store
        .add_repo(&updated)
        .expect("refresh discovery metadata");
    assert!(
        store
            .should_scan(&updated, ScanMode::FullHistory, false)
            .expect("new version"),
        "pushed_at/updated_at movement must re-open the repository"
    );

    store
        .mark_started(&updated.full_name)
        .expect("start update");
    mark_version_done(&store, &updated, ScanMode::FullHistory);
    let metadata_only = versioned_repo(
        "owner/updated",
        "2026-12-07T11:00:00+08:00",
        "2026-12-07T12:00:00+08:00",
    );
    store
        .add_repo(&metadata_only)
        .expect("refresh updated_at only");
    assert!(
        store
            .should_scan(&metadata_only, ScanMode::FullHistory, false)
            .expect("updated_at version"),
        "an updated_at-only change is still a Gitee state change"
    );
}

#[test]
fn legacy_030_database_is_migrated_without_losing_rows() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path = db_path(&dir);
    {
        let conn = Connection::open(&path).expect("legacy db");
        conn.execute_batch(
            "CREATE TABLE repos (
                full_name TEXT PRIMARY KEY,
                created_at TEXT NOT NULL DEFAULT '',
                stars INTEGER NOT NULL DEFAULT 0,
                forks INTEGER NOT NULL DEFAULT 0,
                source TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT 'discovered',
                error TEXT NOT NULL DEFAULT '',
                discovered_at TEXT NOT NULL DEFAULT '',
                started_at TEXT NOT NULL DEFAULT '',
                completed_at TEXT NOT NULL DEFAULT '',
                duration_s REAL NOT NULL DEFAULT 0,
                files_total INTEGER NOT NULL DEFAULT 0,
                files_scanned INTEGER NOT NULL DEFAULT 0,
                detector TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO repos(full_name, status, detector)
            VALUES ('owner/legacy', 'done', 'builtin');",
        )
        .expect("seed legacy schema");
    }
    let store = StateStore::open(&path).expect("migrate");
    assert_eq!(store.status("owner/legacy").expect("status"), "done");
    let conn = raw_connection(&dir);
    let columns: i64 = conn
        .query_row(
            "SELECT count(*) FROM pragma_table_info('repos')
             WHERE name IN ('pushed_at','updated_at','repo_version','head_scanned',
                            'history_scanned','head_version','history_version',
                            'failure_kind','retryable')",
            [],
            |row| row.get(0),
        )
        .expect("migrated columns");
    assert_eq!(columns, 9);
}
