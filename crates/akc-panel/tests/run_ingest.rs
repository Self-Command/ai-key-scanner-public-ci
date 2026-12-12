//! Watcher -> ingest -> `partial` end-to-end (Task 5.4).
//!
//! The fake launcher below plays the scanner: it writes the run's
//! `events.jsonl`, `candidates.csv` and `report.json`, spawns a trivial child
//! process and starts the **production** [`RunWatcher`]/[`watch_child`]
//! pipeline.  No real scan, network or credential is involved.
//!
//! The assertions cover the acceptance criteria of the task: `runevent`,
//! `repository` and `finding` rows land in the store (the in-memory store by
//! default), the terminal status is derived from progress/shortfall instead of
//! the exit code alone, and the SSE frames are published only after the
//! transaction committed.
//!
//! The PostgreSQL path runs only when `AKC_TEST_DATABASE_URL` points at a
//! disposable database; a plain `cargo test` skips it with an explicit message.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akc_panel::app::{AppState, PanelConfig, StoreSet, build_router};
use akc_panel::crypto::{Sealer, key_fingerprint, mask_key};
use akc_panel::ingest::parse_candidates_csv;
use akc_panel::memory::MemoryStore;
use akc_panel::runs::{
    LaunchContext, LaunchError, Launched, RunLauncher, RunOutcome, RunWatcher, ScanRequest,
    watch_child,
};
use akc_panel::sse::{Message, Realtime};
use akc_panel::store::{FindingRow, NewRun, RunRecord, RunStore, UserRecord};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, COOKIE, HOST};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};
use tokio::task::JoinHandle;
use tower::ServiceExt;

const SECRET: &str = "run-ingest-test-secret-value-1234567890";

/// A syntactically valid Argon2 PHC hash; login is never exercised here.
const PASSWORD_HASH: &str =
    "$argon2id$v=19$m=1024,t=1,p=1$c29tZXNhbHRzb21lc2FsdA$aGFzaGhhc2hoYXNoaGFzaGhhc2hoYXNoaGE";

fn raw_key() -> String {
    format!(
        "sk-live-{}",
        [
            "Ab3", "dEf", "9hJ", "k2m", "Np5", "rSt", "8vW", "x1y", "Zc4", "eGh", "7jQ"
        ]
        .concat()
    )
}

fn candidate_key() -> String {
    format!(
        "sk-live-{}",
        [
            "Q7", "hGe", "4cZ", "y1x", "Wv8", "tSr", "5pN", "m2k", "Jh9", "fEd", "3bA"
        ]
        .concat()
    )
}

/// `events.jsonl` of a scan that completed `completed` of `max_repos`.
fn events_jsonl(max_repos: i64, completed: i64, with_finding: bool) -> String {
    let key = raw_key();
    let mut records = vec![
        json!({"event": "pipeline_start", "max_repos": max_repos,
               "discovery_mode": "auto", "scan_mode": "head",
               "ts": "2026-12-06T10:00:00+00:00"}),
        json!({"event": "repo_discovered", "repo": "acme/demo", "n": 1,
               "stars": 7, "forks": 2, "source": "keyword", "fork": false,
               "repo_id": 42, "created_at": "2020-01-01",
               "ts": "2026-12-06T10:00:01+00:00"}),
        json!({"event": "repo_scan_start", "repo": "acme/demo",
               "ts": "2026-12-06T10:00:02+00:00"}),
    ];
    if with_finding {
        records.push(json!({
            "event": "finding", "repo": "acme/demo", "provider": "openai",
            "key_type": "openai_key", "raw_key": key, "fingerprint": "fp-event",
            "path": "app.py", "line": 12, "line_text": format!("OPENAI_API_KEY={key}"),
            "scope": "head", "confidence": 0.95, "status": "UNVERIFIED",
            "discovery_query": "openai api key", "new_fingerprint": true,
            "ts": "2026-12-06T10:00:03+00:00"
        }));
    }
    records.push(json!({"event": "repo_scan_done", "repo": "acme/demo",
                        "progressed": completed, "raw": 1, "fake": 0,
                        "duration_s": 1.5, "ts": "2026-12-06T10:00:04+00:00"}));
    records.push(
        json!({"event": "pipeline_done", "repos": completed, "raw": 1,
                        "fake": 0, "unique": 1, "shortfall": max_repos - completed,
                        "completion_reason": "query_pool_exhausted",
                        "target_repos": max_repos, "duration_s": 2.0,
                        "ts": "2026-12-06T10:00:05+00:00"}),
    );
    records
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<String>>()
        .join("\n")
        + "\n"
}

/// Two repositories, one successful and one failed, for the snapshot API.
fn repository_snapshot_events_jsonl() -> String {
    let records = [
        json!({"event": "pipeline_start", "max_repos": 2,
               "discovery_mode": "keyword", "scan_mode": "head",
               "ts": "2026-12-07T08:00:00+00:00"}),
        json!({"event": "repo_discovered", "repo": "a/b", "n": 1,
               "repo_id": 101, "created_at": "2020-01-01T00:00:00Z",
               "stars": 12, "forks": 3, "source": "keyword",
               "discovery_query": "openai api key",
               "html_url": "https://gitee.com/a/b",
               "ts": "2026-12-07T08:00:01+00:00"}),
        json!({"event": "repo_scan_start", "repo": "a/b", "branch": "main",
               "ts": "2026-12-07T08:00:02+00:00"}),
        json!({"event": "repo_scan_done", "repo": "a/b", "progressed": 1,
               "raw": 2, "fake": 1, "survivors": 1, "unique": 1,
               "files_scanned": 8, "bytes_scanned": 9000,
               "duration_s": 1.5, "error": "",
               "ts": "2026-12-07T08:00:03+00:00"}),
        json!({"event": "repo_cleanup_done", "repo": "a/b",
               "residual": false, "duration_ms": 12,
               "ts": "2026-12-07T08:00:03.500+00:00"}),
        json!({"event": "repo_discovered", "repo": "c/d", "n": 2,
               "repo_id": 202, "created_at": "2021-02-02T00:00:00Z",
               "stars": 8, "forks": 2, "source": "keyword",
               "discovery_query": "claude api key",
               "ts": "2026-12-07T08:00:04+00:00"}),
        json!({"event": "repo_scan_start", "repo": "c/d", "branch": "develop",
               "ts": "2026-12-07T08:00:05+00:00"}),
        json!({"event": "repo_scan_done", "repo": "c/d", "progressed": 2,
               "raw": 0, "fake": 0, "survivors": 0,
               "duration_s": 0.25, "error": "clone failed",
               "ts": "2026-12-07T08:00:06+00:00"}),
        json!({"event": "pipeline_done", "repos": 2, "raw": 2,
               "fake": 1, "unique": 1, "duration_s": 7.0,
               "ts": "2026-12-07T08:00:07+00:00"}),
    ];
    records
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<String>>()
        .join("\n")
        + "\n"
}

/// The fixed 22-column `candidates.csv` (0.3.0 header, UTF-8 BOM, CRLF).
fn candidates_csv() -> String {
    let header = "repo,repo_source,provider,key_type,status,reasons,raw_key,fingerprint,\
                  path,line,line_text,scope,blob_oid,confidence,match_reason,is_canary,\
                  validation_status,validation_method,quota_status,quota_kind,quota_raw,\
                  discovery_query";
    let key = candidate_key();
    let row = format!(
        "acme/other,keyword,deepseek,deepseek_key,UNVERIFIED,label;entropy,{key},fp-candidate,\
         config.py,3,KEY={key},head,,0.88,assignment,False,,,,,,deepseek api key"
    );
    format!("\u{feff}{header}\r\n{row}\r\n")
}

/// Candidate row with the same identity as the `events_jsonl` finding.
fn event_candidates_csv() -> String {
    let header = "repo,repo_source,provider,key_type,status,reasons,raw_key,fingerprint,\
                  path,line,line_text,scope,blob_oid,confidence,match_reason,is_canary,\
                  validation_status,validation_method,quota_status,quota_kind,quota_raw,\
                  discovery_query";
    let key = raw_key();
    let row = format!(
        "acme/demo,keyword,openai,openai_key,UNVERIFIED,,{key},fp-event,\
         app.py,12,OPENAI_API_KEY={key},head,,0.95,assignment,False,,,,,,openai api key"
    );
    format!("\u{feff}{header}\r\n{row}\r\n")
}

fn report_json(repos_scanned: i64) -> Value {
    json!({
        "generated_at": "2026-12-06T10:00:05+00:00",
        "tool": "gitee-key-scan",
        "version": "0.1.0",
        "summary": {
            "repos_scanned": repos_scanned,
            "coverage": {"mode": "head_only"},
            "keyword_engine": {"seed_count": 1073}
        }
    })
}

fn write_artifacts(out_dir: &Path, scenario: &Scenario) {
    std::fs::create_dir_all(out_dir).expect("create out dir");
    if let Some(events) = &scenario.events {
        std::fs::write(out_dir.join("events.jsonl"), events).expect("write events");
    }
    if let Some(candidates) = &scenario.candidates {
        std::fs::write(out_dir.join("candidates.csv"), candidates).expect("write candidates");
    }
    if let Some(report) = &scenario.report {
        std::fs::write(
            out_dir.join("report.json"),
            serde_json::to_vec_pretty(report).expect("serialize report"),
        )
        .expect("write report");
    }
}

/// What the fake scanner "produced" and how its process ends.
#[derive(Clone, Default)]
struct Scenario {
    events: Option<String>,
    candidates: Option<String>,
    report: Option<Value>,
    exit_code: i32,
    /// How long the child process lives before exiting.
    lifetime: Duration,
}

/// The fake launcher: artifacts + a real child + the production watcher.
struct FakeScanner {
    store: Arc<dyn RunStore>,
    realtime: Realtime,
    sealer: Sealer,
    stopping: Arc<Mutex<HashSet<String>>>,
    scenario: Scenario,
    outcome: Mutex<Option<JoinHandle<RunOutcome>>>,
    starts: Mutex<Vec<LaunchContext>>,
}

impl FakeScanner {
    fn new(
        store: Arc<dyn RunStore>,
        realtime: Realtime,
        sealer: Sealer,
        scenario: Scenario,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            realtime,
            sealer,
            stopping: Arc::new(Mutex::new(HashSet::new())),
            scenario,
            outcome: Mutex::new(None),
            starts: Mutex::new(Vec::new()),
        })
    }

    /// Wait for the watcher of the run started by `POST /api/runs`.
    async fn join(&self) -> RunOutcome {
        let handle = self
            .outcome
            .lock()
            .expect("outcome lock")
            .take()
            .expect("the watcher was started");
        handle.await.expect("watcher task")
    }

    fn starts(&self) -> Vec<LaunchContext> {
        self.starts.lock().expect("starts lock").clone()
    }
}

#[async_trait]
impl RunLauncher for FakeScanner {
    async fn start(&self, context: &LaunchContext) -> Result<Launched, LaunchError> {
        self.starts
            .lock()
            .expect("starts lock")
            .push(context.clone());
        write_artifacts(&context.out_dir, &self.scenario);
        let child = sleeper(self.scenario.lifetime, self.scenario.exit_code)
            .map_err(|error| LaunchError::Spawn(error.to_string()))?;
        let pid = child.id();
        let child = Arc::new(tokio::sync::Mutex::new(child));
        let watcher = RunWatcher::new(
            Arc::clone(&self.store),
            self.realtime.clone(),
            self.sealer.clone(),
            context.run_id.clone(),
            context.out_dir.clone(),
        );
        let handle = tokio::spawn(watch_child(
            watcher,
            child,
            Arc::clone(&self.stopping),
            None,
        ));
        *self.outcome.lock().expect("outcome lock") = Some(handle);
        Ok(Launched { pid })
    }

    async fn stop(&self, run_id: &str) -> Result<(), LaunchError> {
        self.stopping
            .lock()
            .expect("stopping lock")
            .insert(run_id.to_owned());
        Ok(())
    }
}

/// A child that sleeps roughly `lifetime` and then exits with `code`.
fn sleeper(lifetime: Duration, code: i32) -> std::io::Result<tokio::process::Child> {
    #[cfg(windows)]
    {
        let plan = if lifetime.is_zero() {
            format!("exit {code}")
        } else {
            // `ping -n N` takes about N-1 seconds; N=2 is ~1 s.
            let pings = lifetime.as_secs().max(1) + 1;
            format!("ping -n {pings} 127.0.0.1 >NUL & exit {code}")
        };
        tokio::process::Command::new("cmd")
            .arg("/C")
            .arg(plan)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    }
    #[cfg(unix)]
    {
        let seconds = lifetime.as_secs_f64().max(0.0);
        tokio::process::Command::new("sh")
            .arg("-c")
            .arg(format!("sleep {seconds}; exit {code}"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    router: Router,
    store: MemoryStore,
    user: UserRecord,
    launcher: Arc<FakeScanner>,
}

fn build_fixture(scenario: Scenario) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = PanelConfig::new(dir.path().join("runs"), dir.path().join("state"), SECRET);
    let store = MemoryStore::new();
    let user = store.insert_user("admin", PASSWORD_HASH);
    let mut state = AppState::new(config, StoreSet::memory(store.clone()));
    let launcher = FakeScanner::new(
        state.run_store.clone(),
        state.realtime.clone(),
        Sealer::new(SECRET),
        scenario,
    );
    state.launcher = launcher.clone();
    let router = build_router(state.clone());
    Fixture {
        _dir: dir,
        state,
        router,
        store,
        user,
        launcher,
    }
}

async fn call(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, headers, body)
}

fn body_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).expect("json body")
}

fn session_cookie(fixture: &Fixture) -> String {
    let session = fixture.state.sessions.user_session(&fixture.user);
    format!("panel_session={}", fixture.state.sessions.encode(&session))
}

/// POST `/api/runs` through the real router (auth + CSRF + launcher).
async fn create_run(fixture: &Fixture, params: Value) -> String {
    let (status, headers, body) = call(
        &fixture.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/auth/csrf")
            .header(HOST, "testserver")
            .body(Body::empty())
            .expect("csrf request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let token = body_json(&body)["csrf_token"]
        .as_str()
        .expect("csrf token")
        .to_owned();
    let csrf_cookie = headers
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find(|cookie| cookie.starts_with("panel_csrf="))
        .expect("csrf cookie")
        .to_owned();
    let (status, _, body) = call(
        &fixture.router,
        Request::builder()
            .method(Method::POST)
            .uri("/api/runs")
            .header(HOST, "testserver")
            .header(
                COOKIE,
                format!("{}; {csrf_cookie}", session_cookie(fixture)),
            )
            .header("x-csrf-token", token)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(params.to_string()))
            .expect("create request"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "{}",
        String::from_utf8_lossy(&body)
    );
    body_json(&body)["id"].as_str().expect("run id").to_owned()
}

fn authed_get(fixture: &Fixture, uri: &str) -> Request<Body> {
    Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header(HOST, "testserver")
        .header(COOKIE, session_cookie(fixture))
        .body(Body::empty())
        .expect("request")
}

fn run_record(fixture: &Fixture, run_id: &str) -> RunRecord {
    fixture
        .store
        .runs()
        .into_iter()
        .find(|run| run.id == run_id)
        .expect("run exists")
}

fn drain(receiver: &mut tokio::sync::broadcast::Receiver<Message>) -> Vec<Message> {
    let mut messages = Vec::new();
    while let Ok(message) = receiver.try_recv() {
        messages.push(message);
    }
    messages
}

/// Seed a `running` run and return its `out_dir` plus the guard of the temp
/// directory that keeps the artifacts alive.
async fn insert_running_run(
    store: &MemoryStore,
    run_id: &str,
    params: Value,
) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().expect("tempdir");
    let out_dir = directory.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("out dir");
    store
        .insert_run(&NewRun {
            id: run_id.to_owned(),
            status: "running".to_owned(),
            params,
            run_dir: directory.path().display().to_string(),
            out_dir: out_dir.display().to_string(),
            state_db: directory.path().join("state.db").display().to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    (directory, out_dir)
}

fn run_watcher(store: &MemoryStore, run_id: &str, out_dir: &Path) -> RunWatcher {
    RunWatcher::new(
        Arc::new(store.clone()),
        Realtime::new(),
        Sealer::new(SECRET),
        run_id.to_owned(),
        out_dir.to_path_buf(),
    )
}

// ---------------------------------------------------------------------------
// End-to-end: fake launcher -> HTTP create -> production watcher
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fake_launcher_run_ingests_findings_and_classifies_partial() {
    let scenario = Scenario {
        events: Some(events_jsonl(3, 1, true)),
        candidates: Some(candidates_csv()),
        report: Some(report_json(1)),
        exit_code: 0,
        lifetime: Duration::ZERO,
    };
    let fixture = build_fixture(scenario);
    let mut receiver = fixture.state.realtime.subscribe();
    let run_id = create_run(
        &fixture,
        json!({"scan_mode": "head", "max_repos": 3, "since_days": 7}),
    )
    .await;

    let outcome = fixture.launcher.join().await;
    assert_eq!(outcome.status, "partial");
    assert_eq!(outcome.exit_code, Some(0));
    assert!(
        outcome.error.starts_with("未达到目标仓库数"),
        "{}",
        outcome.error
    );
    assert_eq!(outcome.events, 6, "every non-noise event is stored once");
    assert_eq!(outcome.findings, 2, "event finding + candidates.csv row");
    assert_eq!(fixture.launcher.starts().len(), 1);

    // scanrun row: terminal status, progress and summary.
    let record = run_record(&fixture, &run_id);
    assert_eq!(record.status, "partial");
    assert_eq!(record.progress["completed"], 1);
    assert_eq!(record.progress["max_repos"], 3);
    assert_eq!(record.progress["shortfall"], 2);
    assert_eq!(record.summary["summary"]["repos_scanned"], 1);
    assert_eq!(record.summary["coverage"]["mode"], "head_only");
    assert_eq!(record.summary["keyword_engine"]["seed_count"], 1073);
    assert!(record.error.starts_with("未达到目标仓库数"));
    assert!(record.finished_at.is_some());

    // runevent rows at the API level: the raw key is masked in payloads.
    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, &format!("/api/runs/{run_id}/events")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let events = body_json(&body)["items"].as_array().expect("items").clone();
    assert_eq!(events.len(), 6);
    assert_eq!(events[0]["event"], "pipeline_start");
    assert_eq!(events[5]["event"], "pipeline_done");
    let serialized = String::from_utf8_lossy(&body).into_owned();
    assert!(
        !serialized.contains(&raw_key()),
        "raw keys never reach clients"
    );
    assert!(
        serialized.contains("sk-liv"),
        "the payload keeps the mask prefix"
    );

    // finding rows: one from the event, one from candidates.csv, both sealed.
    let (status, _, body) = call(
        &fixture.router,
        authed_get(
            &fixture,
            &format!("/api/findings?run_id={run_id}&include_fake=true"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let findings = body_json(&body);
    assert_eq!(findings["total"], 2);
    let items = findings["items"].as_array().expect("findings");
    let repos: HashSet<&str> = items
        .iter()
        .filter_map(|item| item["repo"].as_str())
        .collect();
    assert_eq!(repos, HashSet::from(["acme/demo", "acme/other"]));
    for item in items {
        assert_eq!(item["state"], "new");
        assert_eq!(
            item["raw_key"], item["masked_key"],
            "the list endpoint returns the masked key as raw_key"
        );
        assert!(
            !item["raw_key"]
                .as_str()
                .unwrap_or_default()
                .contains(&raw_key()),
            "the plaintext key is never serialized"
        );
    }
    let stored = fixture.store.findings();
    assert_eq!(stored.len(), 2);
    assert!(
        stored
            .iter()
            .all(|row| !row.raw_key_encrypted.is_empty() && !row.masked_key.is_empty())
    );
    assert_eq!(fixture.store.repositories().len(), 1);
    assert_eq!(fixture.store.repositories()[0].full_name, "acme/demo");

    // SSE: live frames after commit, then the terminal fan-out.
    let messages = drain(&mut receiver);
    let topics: Vec<&str> = messages
        .iter()
        .map(|message| message.topic.as_str())
        .collect();
    for topic in [
        "run.event",
        "run.progress",
        "coverage.updated",
        "run.status",
        "finding.updated",
        "repository.updated",
        "keyword.updated",
    ] {
        assert!(
            topics.contains(&topic),
            "missing SSE topic {topic}: {topics:?}"
        );
    }
    let terminal = messages
        .iter()
        .rev()
        .find(|message| message.topic == "run.status" && message.data["run_id"] == json!(run_id))
        .expect("terminal run.status frame");
    assert_eq!(terminal.data["status"], "partial");
    let progress = messages
        .iter()
        .rev()
        .find(|message| message.topic == "run.progress")
        .expect("run.progress frame");
    assert_eq!(progress.data["progress"]["completed"], 1);

    // The downloaded artifact list is derived from the files the fake wrote.
    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, &format!("/api/runs/{run_id}")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let run = body_json(&body);
    assert_eq!(run["status"], "partial");
    let files = run["files"].as_array().expect("files").clone();
    for name in ["report.json", "candidates.csv", "events.jsonl"] {
        assert!(files.contains(&json!(name)), "missing {name} in {files:?}");
    }
    assert_eq!(run["summary"]["summary"]["repos_scanned"], 1);

    // A second candidates pass is idempotent (same unique key).
    let again = fixture
        .state
        .run_store
        .ingest_candidates(
            &run_id,
            &PathBuf::from(&record.out_dir).join("candidates.csv"),
            &fixture.state.sealer,
        )
        .await
        .expect("second candidates pass");
    assert_eq!(again, 1);
    assert_eq!(fixture.store.findings().len(), 2);
}

fn finding_row_with_key(fixture: &Fixture, run_id: &str, key: &str) -> FindingRow {
    FindingRow {
        id: 0,
        run_id: run_id.to_owned(),
        run_status: "completed".to_owned(),
        repo: "acme/db".to_owned(),
        platform: "gitee".to_owned(),
        scheme: "https".to_owned(),
        host: "gitee.com".to_owned(),
        repo_id: Some(1),
        repo_key: "acme/db".to_owned(),
        web_url: "https://gitee.com/acme/db".to_owned(),
        repo_source: "keyword".to_owned(),
        provider: "openai".to_owned(),
        key_type: "openai_key".to_owned(),
        status: "UNVERIFIED".to_owned(),
        candidate_class: "CANDIDATE".to_owned(),
        is_canary: false,
        key_verdict: "FORMAT_VALID".to_owned(),
        context_class: "NONE".to_owned(),
        context_flags: json!([]),
        candidate_reasons: json!([]),
        filter_version: String::new(),
        base_url_hint: String::new(),
        route_hint: String::new(),
        credential_id: None,
        credential_route_id: None,
        reasons: json!([]),
        raw_key_encrypted: fixture.state.sealer.seal(key),
        line_text_encrypted: fixture.state.sealer.seal(&format!("TOKEN={key}")),
        masked_key: mask_key(key),
        fingerprint: key_fingerprint(key),
        blob_oid: String::new(),
        source_ref: String::new(),
        source_ref_kind: String::new(),
        source_url: String::new(),
        path: "db.env".to_owned(),
        line: 1,
        scope: "head".to_owned(),
        confidence: 0.9,
        match_reason: "label:openai".to_owned(),
        discovery_query: "openai api key".to_owned(),
        validation_status: String::new(),
        validation_method: String::new(),
        quota_status: String::new(),
        quota_kind: String::new(),
        quota_raw: String::new(),
        state: "new".to_owned(),
        created_at: Utc::now(),
        validation: None,
        credential_route: None,
        verification_evidence: None,
        occurrence_count: 1,
    }
}

fn seed_run_key(fixture: &Fixture, run_id: &str, key: &str) {
    fixture
        .store
        .insert_finding(finding_row_with_key(fixture, run_id, key));
}

#[tokio::test]
async fn downloads_are_masked_with_the_full_raw_key_set() {
    let fixture = build_fixture(Scenario::default());
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-secret", json!({})).await;
    let primary = format!("sk-live-primary-{}", "Aa1Bb2Cc3Dd4Ee5Ff6".repeat(2));
    let secondary = format!("sk-live-secondary-{}", "Z9y8X7w6V5u4T3s2".repeat(2));

    let events = [
        json!({"event": "pipeline_start", "max_repos": 1, "ts": "2026-12-07T10:00:00+00:00"}),
        json!({
            "event": "finding",
            "repo": "acme/demo",
            "provider": "openai",
            "key_type": "openai_key",
            "raw_key": primary.clone(),
            "fingerprint": "fp-event",
            "path": "app.py",
            "line": 12,
            "line_text": format!("OPENAI_API_KEY={primary}"),
            "scope": "head",
            "confidence": 0.95,
            "status": "UNVERIFIED",
            "discovery_query": "openai api key",
            "new_fingerprint": true,
            "ts": "2026-12-07T10:00:01+00:00"
        }),
        json!({"event": "repo_scan_done", "repo": "acme/demo", "raw": 1, "fake": 0,
               "progressed": 1, "duration_s": 1.5, "ts": "2026-12-07T10:00:02+00:00"}),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect::<Vec<String>>()
    .join("\n")
        + "\n";
    std::fs::write(out_dir.join("events.jsonl"), events).expect("write events");

    let csv_header = [
        "repo",
        "repo_source",
        "provider",
        "key_type",
        "status",
        "reasons",
        "raw_key",
        "fingerprint",
        "path",
        "line",
        "line_text",
        "scope",
        "blob_oid",
        "confidence",
        "match_reason",
        "is_canary",
        "validation_status",
        "validation_method",
        "quota_status",
        "quota_kind",
        "quota_raw",
        "discovery_query",
    ]
    .join(",");
    let csv_row = [
        "acme/demo".to_owned(),
        "keyword".to_owned(),
        "openai".to_owned(),
        "openai_key".to_owned(),
        "UNVERIFIED".to_owned(),
        "label;entropy".to_owned(),
        secondary.clone(),
        "fp-csv".to_owned(),
        "app.py".to_owned(),
        "12".to_owned(),
        format!("KEY={primary} ALT={secondary}"),
        "head".to_owned(),
        String::new(),
        "0.95".to_owned(),
        "assignment".to_owned(),
        "False".to_owned(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        format!("balance for {secondary}"),
        "openai api key".to_owned(),
    ]
    .join(",");
    std::fs::write(
        out_dir.join("candidates.csv"),
        format!("\u{feff}{csv_header}\r\n{csv_row}\r\n"),
    )
    .expect("write candidates");

    let report = json!({
        "generated_at": "2026-12-07T10:00:02+00:00",
        "tool": "gitee-key-scan",
        "version": "0.1.0",
        "scope": {"raw_keys_in_report": true},
        "summary": {"repos_scanned": 1},
        "repos": [{
            "repo": {"full_name": "acme/demo"},
            "findings": [{
                "raw_key": primary.clone(),
                "line_text": format!("KEY={primary} ALT={secondary}"),
                "quota_raw": format!("balance for {secondary}")
            }],
            "stats": {},
            "error": "",
            "duration_seconds": 0.1
        }]
    });
    std::fs::write(
        out_dir.join("report.json"),
        serde_json::to_vec_pretty(&report).expect("serialize report"),
    )
    .expect("write report");
    std::fs::write(
        out_dir.join("report.md"),
        format!("# Report\nprimary={primary}\nsecondary={secondary}\n"),
    )
    .expect("write markdown");
    std::fs::write(
        out_dir.join("validation.json"),
        serde_json::to_vec_pretty(&json!([{
            "repo": "acme/demo",
            "provider": "openai",
            "status": "INVALID",
            "error": format!("upstream rejected {primary} and {secondary}")
        }]))
        .expect("serialize validation"),
    )
    .expect("write validation");
    seed_run_key(&fixture, "run-secret", &primary);
    seed_run_key(&fixture, "run-secret", &secondary);
    fixture.store.set_run_status("run-secret", "completed");

    for name in [
        "report.json",
        "report.md",
        "candidates.csv",
        "validation.json",
        "events.jsonl",
    ] {
        let (status, headers, body) = call(
            &fixture.router,
            authed_get(&fixture, &format!("/api/runs/run-secret/download/{name}")),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{name}: {}",
            String::from_utf8_lossy(&body)
        );
        assert_eq!(
            headers
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(match name {
                "report.json" | "validation.json" => "application/json",
                "report.md" => "text/markdown; charset=utf-8",
                "candidates.csv" => "text/csv; charset=utf-8",
                _ => "text/plain; charset=utf-8",
            }),
            "{name}"
        );
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains(&primary), "{name} leaked the primary key");
        assert!(
            !text.contains(&secondary),
            "{name} leaked the secondary key"
        );
        assert!(text.contains("sk-liv"), "{name} kept no mask prefix");
    }

    let (_, _, csv_body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-secret/download/candidates.csv"),
    )
    .await;
    assert!(csv_body.starts_with(&[0xEF, 0xBB, 0xBF]), "CSV keeps BOM");
    let csv_text = std::str::from_utf8(&csv_body).expect("CSV is UTF-8");
    assert!(csv_text.contains("\r\n"), "CSV keeps CRLF");
    assert_eq!(
        csv_text.trim_start_matches('\u{feff}').split("\r\n").next(),
        Some(csv_header.as_str()),
        "CSV keeps the exact 22-column header"
    );
    let rows = parse_candidates_csv(csv_text);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].len(), 22, "CSV rows keep 22 columns");
    assert!(rows[0]["raw_key"].contains('*'));
    assert!(!rows[0]["line_text"].contains(&primary));
    assert!(!rows[0]["line_text"].contains(&secondary));

    let (_, _, events_body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-secret/download/events.jsonl"),
    )
    .await;
    let events_text = std::str::from_utf8(&events_body).expect("events are UTF-8");
    for line in events_text.lines().filter(|line| !line.trim().is_empty()) {
        serde_json::from_str::<Value>(line).expect("every event line stays valid JSON");
    }

    for name in ["report.json", "validation.json"] {
        let (_, _, body) = call(
            &fixture.router,
            authed_get(&fixture, &format!("/api/runs/run-secret/download/{name}")),
        )
        .await;
        let value: Value = serde_json::from_slice(&body).expect("sanitized JSON stays valid");
        if name == "report.json" {
            assert_eq!(value["scope"]["raw_keys_in_report"], false);
        }
    }

    let disk_csv = std::fs::read_to_string(out_dir.join("candidates.csv")).expect("disk CSV");
    assert!(
        disk_csv.contains(&primary) && disk_csv.contains(&secondary),
        "the API boundary must not rewrite the scanner artifact"
    );
}

#[tokio::test]
async fn artifact_downloads_use_database_keys_without_sibling_files() {
    let fixture = build_fixture(Scenario::default());
    let key = format!("sk-live-db-only-{}", "DbOnly0123456789AbCdEf".repeat(2));
    let header = [
        "repo",
        "repo_source",
        "provider",
        "key_type",
        "status",
        "reasons",
        "raw_key",
        "fingerprint",
        "path",
        "line",
        "line_text",
        "scope",
        "blob_oid",
        "confidence",
        "match_reason",
        "is_canary",
        "validation_status",
        "validation_method",
        "quota_status",
        "quota_kind",
        "quota_raw",
        "discovery_query",
    ]
    .join(",");
    let csv_row = [
        "acme/db".to_owned(),
        "keyword".to_owned(),
        "openai".to_owned(),
        "openai_key".to_owned(),
        "UNVERIFIED".to_owned(),
        "label".to_owned(),
        String::new(),
        "fp-db".to_owned(),
        "db.env".to_owned(),
        "1".to_owned(),
        format!("TOKEN={key}"),
        "head".to_owned(),
        String::new(),
        "0.9".to_owned(),
        "assignment".to_owned(),
        "False".to_owned(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        String::new(),
        "openai api key".to_owned(),
    ]
    .join(",");
    let cases = [
        (
            "events.jsonl",
            format!(
                "{}\n",
                json!({
                    "event": "file_scanned",
                    "repo": "acme/db",
                    "line_text": format!("TOKEN={key}")
                })
            )
            .into_bytes(),
        ),
        (
            "candidates.csv",
            format!("\u{feff}{header}\r\n{csv_row}\r\n").into_bytes(),
        ),
        (
            "report.json",
            serde_json::to_vec(&json!({
                "scope": {"raw_keys_in_report": true},
                "repos": [{"findings": [{"line_text": format!("TOKEN={key}")}]}]
            }))
            .expect("report JSON"),
        ),
        ("report.md", format!("# Report\nTOKEN={key}\n").into_bytes()),
        (
            "validation.json",
            serde_json::to_vec(&json!([{
                "repo": "acme/db",
                "status": "INVALID",
                "error": format!("failed for {key}")
            }]))
            .expect("validation JSON"),
        ),
    ];

    for (name, bytes) in cases {
        let run_id = format!("run-db-{}", name.replace('.', "-"));
        let (_directory, out_dir) = insert_running_run(&fixture.store, &run_id, json!({})).await;
        std::fs::write(out_dir.join(name), bytes).expect("write artifact");
        seed_run_key(&fixture, &run_id, &key);
        fixture.store.set_run_status(&run_id, "completed");

        let (status, _, body) = call(
            &fixture.router,
            authed_get(&fixture, &format!("/api/runs/{run_id}/download/{name}")),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{name}: {}",
            String::from_utf8_lossy(&body)
        );
        let text = String::from_utf8_lossy(&body);
        assert!(!text.contains(&key), "{name} leaked the database-only key");
        match name {
            "events.jsonl" => {
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    serde_json::from_str::<Value>(line).expect("valid JSONL");
                }
            }
            "candidates.csv" => {
                assert!(body.starts_with(&[0xEF, 0xBB, 0xBF]));
                assert!(text.contains("\r\n"));
                let rows = parse_candidates_csv(&text);
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].len(), 22);
            }
            "report.json" => {
                let value: Value = serde_json::from_slice(&body).expect("report JSON");
                assert_eq!(value["scope"]["raw_keys_in_report"], false);
            }
            "validation.json" => {
                serde_json::from_slice::<Value>(&body).expect("validation JSON");
            }
            "report.md" => {}
            _ => panic!("unexpected artifact {name}"),
        }
    }
}

#[tokio::test]
async fn download_rejects_an_oversized_artifact() {
    let fixture = build_fixture(Scenario::default());
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-large", json!({})).await;
    let file = std::fs::File::create(out_dir.join("report.md")).expect("create large file");
    file.set_len(64 * 1024 * 1024 + 1)
        .expect("set sparse file length");
    fixture.store.set_run_status("run-large", "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-large/download/report.md"),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        body_json(&body)["detail"],
        "artifact is too large to sanitize safely"
    );
}

#[tokio::test]
async fn download_handles_empty_and_non_utf8_artifacts() {
    let fixture = build_fixture(Scenario::default());
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-empty", json!({})).await;
    for name in [
        "report.json",
        "report.md",
        "candidates.csv",
        "validation.json",
        "events.jsonl",
    ] {
        std::fs::write(out_dir.join(name), b"").expect("write empty artifact");
    }
    fixture.store.set_run_status("run-empty", "completed");

    for (name, expected) in [
        ("report.md", StatusCode::OK),
        ("events.jsonl", StatusCode::OK),
        ("candidates.csv", StatusCode::INTERNAL_SERVER_ERROR),
        ("report.json", StatusCode::INTERNAL_SERVER_ERROR),
        ("validation.json", StatusCode::INTERNAL_SERVER_ERROR),
    ] {
        let (status, _, body) = call(
            &fixture.router,
            authed_get(&fixture, &format!("/api/runs/run-empty/download/{name}")),
        )
        .await;
        assert_eq!(status, expected, "{name}");
        if expected == StatusCode::OK {
            assert!(body.is_empty(), "{name}");
        }
    }

    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-binary", json!({})).await;
    for name in [
        "report.json",
        "report.md",
        "candidates.csv",
        "validation.json",
        "events.jsonl",
    ] {
        std::fs::write(out_dir.join(name), [0xff, 0xfe, 0x00]).expect("write binary artifact");
    }
    fixture.store.set_run_status("run-binary", "completed");
    for name in [
        "report.json",
        "report.md",
        "candidates.csv",
        "validation.json",
        "events.jsonl",
    ] {
        let (status, _, _) = call(
            &fixture.router,
            authed_get(&fixture, &format!("/api/runs/run-binary/download/{name}")),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{name}");
    }
}

#[tokio::test]
async fn download_fails_closed_when_stored_key_cannot_be_decrypted() {
    let fixture = build_fixture(Scenario::default());
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-badkey", json!({})).await;
    std::fs::write(out_dir.join("report.md"), "safe").expect("write markdown");
    let mut row = finding_row_with_key(
        &fixture,
        "run-badkey",
        &["sk-live-", "unused-0123456789"].concat(),
    );
    row.raw_key_encrypted = "not-a-fernet-token".to_owned();
    fixture.store.insert_finding(row);
    fixture.store.set_run_status("run-badkey", "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-badkey/download/report.md"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body_json(&body)["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("failed to decrypt a stored raw key")
    );
}

#[tokio::test]
async fn download_uses_credential_vault_when_finding_key_is_empty() {
    let fixture = build_fixture(Scenario::default());
    let key = format!("sk-live-vault-{}", "V4u5L6t7R8s9Q0p1".repeat(2));
    let credential_id = 9001;
    let sealed = fixture.state.sealer.seal(&key);
    fixture
        .store
        .insert_credential_key_ciphertext(credential_id, &sealed);
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-vault", json!({})).await;
    let mut row = finding_row_with_key(
        &fixture,
        "run-vault",
        &["sk-live-", "placeholder-0123456789"].concat(),
    );
    row.raw_key_encrypted = String::new();
    row.credential_id = Some(credential_id);
    fixture.store.insert_finding(row);
    std::fs::write(out_dir.join("report.md"), format!("TOKEN={key}\n")).expect("write markdown");
    fixture.store.set_run_status("run-vault", "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-vault/download/report.md"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains(&key), "{text}");
    assert!(text.contains('*'), "{text}");
}

#[tokio::test]
async fn download_fails_closed_when_credential_key_cannot_be_decrypted() {
    let fixture = build_fixture(Scenario::default());
    let credential_id = 9002;
    fixture
        .store
        .insert_credential_key_ciphertext(credential_id, "not-a-fernet-token");
    let (_directory, out_dir) =
        insert_running_run(&fixture.store, "run-vault-bad", json!({})).await;
    let mut row = finding_row_with_key(
        &fixture,
        "run-vault-bad",
        &["sk-live-", "placeholder-0123456789"].concat(),
    );
    row.raw_key_encrypted = String::new();
    row.credential_id = Some(credential_id);
    fixture.store.insert_finding(row);
    std::fs::write(out_dir.join("report.md"), "safe").expect("write markdown");
    fixture.store.set_run_status("run-vault-bad", "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-vault-bad/download/report.md"),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        body_json(&body)["detail"]
            .as_str()
            .unwrap_or_default()
            .contains("failed to decrypt a stored raw key")
    );
}

#[tokio::test]
async fn download_masks_nested_object_keys_and_values() {
    let fixture = build_fixture(Scenario::default());
    let key = format!("sk-live-nested-{}", "N1e2s3t4E5d6K7e8y".repeat(2));
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-nested", json!({})).await;
    seed_run_key(&fixture, "run-nested", &key);
    let report = format!(
        r#"{{"scope":{{"raw_keys_in_report":true}},"repos":[],"outer":{{"{key}":{{"line_text":"TOKEN={key}","items":[{{"quota_raw":"{key}"}}]}}}}}}"#
    );
    std::fs::write(out_dir.join("report.json"), report).expect("write nested report");
    fixture.store.set_run_status("run-nested", "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-nested/download/report.json"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains(&key), "{text}");
    let value: Value = serde_json::from_slice(&body).expect("report JSON");
    assert_eq!(value["scope"]["raw_keys_in_report"], false);
}

#[tokio::test]
async fn download_masks_longest_and_unicode_database_keys() {
    let fixture = build_fixture(Scenario::default());
    let short = "sk-live-short-ABCDEFGH";
    let long = format!("{short}-TAIL-0123456789");
    let unicode = "密钥-live-测试-0123456789";
    let (_directory, out_dir) = insert_running_run(&fixture.store, "run-unicode", json!({})).await;
    seed_run_key(&fixture, "run-unicode", short);
    seed_run_key(&fixture, "run-unicode", &long);
    seed_run_key(&fixture, "run-unicode", unicode);
    std::fs::write(
        out_dir.join("report.md"),
        format!("{short}\n{long}\n{unicode}\n"),
    )
    .expect("write markdown");
    fixture.store.set_run_status("run-unicode", "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, "/api/runs/run-unicode/download/report.md"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains(short));
    assert!(!text.contains(&long));
    assert!(!text.contains("TAIL-0123456789"));
    assert!(!text.contains(unicode));
    assert!(text.contains('*'));
}

#[tokio::test]
async fn run_repository_snapshot_is_folded_from_ingested_events() {
    let fixture = build_fixture(Scenario {
        events: Some(repository_snapshot_events_jsonl()),
        candidates: None,
        report: Some(report_json(2)),
        exit_code: 0,
        lifetime: Duration::ZERO,
    });
    let run_id = create_run(
        &fixture,
        json!({
            "scan_mode": "head",
            "discovery_mode": "keyword",
            "max_repos": 2,
        }),
    )
    .await;
    let outcome = fixture.launcher.join().await;
    assert_eq!(outcome.status, "completed");

    let (status, _, body) = call(
        &fixture.router,
        authed_get(&fixture, &format!("/api/runs/{run_id}/repositories")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let body = body_json(&body);
    assert_eq!(body["total"], 2);
    assert!(body["last_seq"].as_i64().unwrap_or_default() > 0);
    let items = body["items"].as_array().expect("items");
    let a = items
        .iter()
        .find(|item| item["repo"] == "a/b")
        .expect("a/b row");
    assert_eq!(a["status"], "done");
    assert_eq!(a["raw"], 2);
    assert_eq!(a["fake"], 1);
    assert_eq!(a["survivors"], 1);
    assert_eq!(a["files_scanned"], 8);
    assert_eq!(a["bytes_scanned"], 9000);
    assert_eq!(a["branch"], "main");
    assert_eq!(a["cleanup_state"], "done");
    assert_eq!(a["cleanup_error"], "");
    assert_eq!(a["cleanup_ms"], 12);
    let c = items
        .iter()
        .find(|item| item["repo"] == "c/d")
        .expect("c/d row");
    assert_eq!(c["status"], "failed");
    assert_eq!(c["error"], "clone failed");
}

#[tokio::test]
async fn fake_launcher_completed_run_and_failed_exit_code() {
    let completed = Scenario {
        events: Some(events_jsonl(1, 1, true)),
        candidates: None,
        report: Some(report_json(1)),
        exit_code: 0,
        lifetime: Duration::ZERO,
    };
    let fixture = build_fixture(completed);
    let run_id = create_run(&fixture, json!({"max_repos": 1})).await;
    let outcome = fixture.launcher.join().await;
    assert_eq!(outcome.status, "completed");
    assert!(outcome.error.is_empty());
    let record = run_record(&fixture, &run_id);
    assert_eq!(record.status, "completed");
    assert_eq!(record.progress["completed"], 1);

    let failed = Scenario {
        events: Some(events_jsonl(1, 1, true)),
        candidates: None,
        report: None,
        exit_code: 3,
        lifetime: Duration::ZERO,
    };
    let fixture = build_fixture(failed);
    let run_id = create_run(&fixture, json!({"max_repos": 1})).await;
    let outcome = fixture.launcher.join().await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.error, "scanner exited with code 3");
    let record = run_record(&fixture, &run_id);
    assert_eq!(record.status, "failed");
    assert_eq!(record.exit_code, Some(3));
    assert_eq!(record.error, "scanner exited with code 3");
    assert_eq!(record.progress["completed"], 1, "events are still ingested");
    assert_eq!(
        fixture.store.findings().len(),
        1,
        "findings survive a failure"
    );
}

// ---------------------------------------------------------------------------
// Incremental seek(offset) and SSE ordering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn watcher_tails_only_complete_lines_and_publishes_after_the_commit() {
    let store = MemoryStore::new();
    let realtime = Realtime::new();
    let mut receiver = realtime.subscribe();
    let run_id = "run-incremental";
    let (_dir, out_dir) =
        insert_running_run(&store, run_id, json!({"max_repos": 2, "scan_mode": "head"})).await;
    let path = out_dir.join("events.jsonl");
    let mut watcher = RunWatcher::new(
        Arc::new(store.clone()),
        realtime.clone(),
        Sealer::new(SECRET),
        run_id.to_owned(),
        out_dir,
    );

    let start = json!({"event": "pipeline_start", "max_repos": 2, "scan_mode": "head"});
    let finding = json!({
        "event": "finding", "repo": "acme/demo", "raw_key": raw_key(),
        "fingerprint": "fp-1", "path": "a.py", "line": 1, "scope": "head",
        "provider": "openai", "status": "UNVERIFIED"
    });
    let finding_text = finding.to_string();
    let (head, tail) = finding_text.split_at(finding_text.len() / 2);
    std::fs::write(&path, format!("{start}\n{head}")).expect("write partial tail");

    assert!(watcher.poll().await.expect("first poll"));
    let first_offset = store.event_offset(run_id);
    assert!(first_offset > 0);
    assert!(
        store.findings().is_empty(),
        "the partial line is not consumed"
    );
    let published = drain(&mut receiver);
    assert!(published.iter().any(|message| message.topic == "run.event"));
    assert!(
        published
            .iter()
            .any(|message| message.topic == "run.progress")
    );

    // Nothing new: no second publication.
    assert!(!watcher.poll().await.expect("second poll"));
    assert!(drain(&mut receiver).is_empty());

    // Complete the line: the finding lands and the offset moves once.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open events");
    use std::io::Write as _;
    writeln!(file, "{tail}").expect("complete the line");
    assert!(watcher.poll().await.expect("third poll"));
    assert_eq!(store.findings().len(), 1);
    assert!(store.event_offset(run_id) > first_offset);
    assert_eq!(store.runs()[0].progress["finding_events"], 1);

    // 0.3.0 aggregates the noisy file events instead of storing them.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open events");
    for event in ["file_scanned", "file_skipped"] {
        writeln!(file, "{}", json!({"event": event})).expect("noise");
    }
    writeln!(file, "{}", json!({"event": "pipeline_done", "repos": 1})).expect("done");
    assert!(watcher.poll().await.expect("fourth poll"));
    let events = store.list_events(run_id, 0, 100).await.expect("events");
    assert_eq!(events.len(), 3, "start, finding and pipeline_done");
    assert!(events.iter().all(|event| !event.event.starts_with("file_")));

    let outcome = watcher.finish(Some(0), false).await;
    assert_eq!(outcome.status, "partial", "1/2 repositories");
    assert_eq!(store.runs()[0].status, "partial");
}

// ---------------------------------------------------------------------------
// Terminal classification, stop and timeout
// ---------------------------------------------------------------------------

#[tokio::test]
async fn terminal_status_comes_from_progress_not_only_the_exit_code() {
    let store = MemoryStore::new();
    let (_dir, out_dir) = insert_running_run(&store, "run-status", json!({"max_repos": 2})).await;
    std::fs::write(out_dir.join("events.jsonl"), events_jsonl(2, 1, false)).expect("events");
    std::fs::write(out_dir.join("report.json"), report_json(1).to_string()).expect("report");
    let mut watcher = run_watcher(&store, "run-status", &out_dir);

    let outcome = watcher.finish(Some(0), false).await;
    assert_eq!(outcome.status, "partial");
    assert!(outcome.error.starts_with("未达到目标仓库数"));
    let record = &store.runs()[0];
    assert_eq!(record.summary["summary"]["repos_scanned"], 1);
    assert_eq!(record.progress["completed"], 1);

    // stopped wins over a non-zero exit code.
    let (_dir, out_dir) = insert_running_run(&store, "run-stopped", json!({"max_repos": 2})).await;
    let mut watcher = run_watcher(&store, "run-stopped", &out_dir);
    let outcome = watcher.finish(Some(1), true).await;
    assert_eq!(outcome.status, "stopped");
    assert!(outcome.error.is_empty());

    // An explicit failure (timeout / ingest failure) overrides the rule.
    let (_dir, out_dir) = insert_running_run(&store, "run-timeout", json!({"max_repos": 2})).await;
    let mut watcher = run_watcher(&store, "run-timeout", &out_dir);
    let outcome = watcher.fail("scanner timed out after 1s").await;
    assert_eq!(outcome.status, "failed");
    assert_eq!(outcome.error, "scanner timed out after 1s");
    let record = store
        .runs()
        .into_iter()
        .find(|run| run.id == "run-timeout")
        .expect("run");
    assert_eq!(record.error, "scanner timed out after 1s");
    assert!(record.finished_at.is_some());
}

#[tokio::test]
async fn watch_child_stops_and_times_out_a_live_process() {
    // stop: the stopping set is set while the child is still alive.
    let store = MemoryStore::new();
    let (_dir, out_dir) = insert_running_run(&store, "run-stop", json!({"max_repos": 1})).await;
    let child = Arc::new(tokio::sync::Mutex::new(
        sleeper(Duration::from_secs(20), 0).expect("spawn"),
    ));
    let stopping = Arc::new(Mutex::new(HashSet::new()));
    let handle = tokio::spawn(watch_child(
        run_watcher(&store, "run-stop", &out_dir),
        child,
        Arc::clone(&stopping),
        Some(Duration::from_secs(60)),
    ));
    tokio::time::sleep(Duration::from_millis(700)).await;
    stopping
        .lock()
        .expect("stopping")
        .insert("run-stop".to_owned());
    let outcome = handle.await.expect("watch task");
    assert_eq!(outcome.status, "stopped");
    assert_eq!(store.runs()[0].status, "stopped");

    // timeout: no stop request, the whole-run deadline kills the process.
    let store = MemoryStore::new();
    let (_dir, out_dir) = insert_running_run(&store, "run-slow", json!({"max_repos": 1})).await;
    let child = Arc::new(tokio::sync::Mutex::new(
        sleeper(Duration::from_secs(20), 0).expect("spawn"),
    ));
    let outcome = watch_child(
        run_watcher(&store, "run-slow", &out_dir),
        child,
        Arc::new(Mutex::new(HashSet::new())),
        Some(Duration::from_millis(700)),
    )
    .await;
    assert_eq!(outcome.status, "partial");
    assert!(
        outcome.error.contains("run_deadline_exceeded"),
        "{}",
        outcome.error
    );
    assert_eq!(store.runs()[0].status, "partial");
}

#[tokio::test]
async fn run_ingest_keeps_the_manual_run_completion_rule() {
    let store = MemoryStore::new();
    let (_dir, out_dir) = insert_running_run(
        &store,
        "run-manual",
        json!({"max_repos": 5, "manual_only": true, "repos": ["acme/demo"]}),
    )
    .await;
    std::fs::write(out_dir.join("events.jsonl"), events_jsonl(5, 1, true)).expect("events");
    let mut watcher = run_watcher(&store, "run-manual", &out_dir);
    let outcome = watcher.finish(Some(0), false).await;
    assert_eq!(outcome.status, "completed", "manual runs are never partial");
    assert_eq!(store.runs()[0].status, "completed");
}

// ---------------------------------------------------------------------------
// PostgreSQL (opt-in) - the same watcher over the real store
// ---------------------------------------------------------------------------

fn test_database_url() -> Option<String> {
    match std::env::var("AKC_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            let _ = std::io::Write::write_all(
                &mut std::io::stderr(),
                b"SKIP: AKC_TEST_DATABASE_URL is not set; the PostgreSQL run-ingest test was not run.\n",
            );
            None
        }
    }
}

#[tokio::test]
async fn postgres_watcher_persists_events_findings_and_partial_status() {
    let Some(url) = test_database_url() else {
        return;
    };
    let db = akc_panel::db::Db::connect(&url)
        .await
        .expect("connect to AKC_TEST_DATABASE_URL");
    db.migrate().await.expect("apply panel migrations");
    let store: Arc<akc_panel::store::PostgresStore> =
        Arc::new(akc_panel::store::PostgresStore::new(db.clone()));
    let run_id = akc_panel::auth::random_hex(16);
    let directory = tempfile::tempdir().expect("tempdir");
    let out_dir = directory.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("out dir");
    std::fs::write(out_dir.join("events.jsonl"), events_jsonl(3, 1, true)).expect("events");
    std::fs::write(out_dir.join("candidates.csv"), candidates_csv()).expect("candidates");
    std::fs::write(out_dir.join("report.json"), report_json(1).to_string()).expect("report");
    let params = serde_json::to_value(ScanRequest {
        max_repos: 3,
        ..ScanRequest::default()
    })
    .expect("params");
    let store_for_watcher: Arc<dyn RunStore> = store.clone();
    store
        .insert_run(&NewRun {
            id: run_id.clone(),
            status: "running".to_owned(),
            params,
            run_dir: directory.path().display().to_string(),
            out_dir: out_dir.display().to_string(),
            state_db: directory.path().join("state.db").display().to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");

    let mut watcher = RunWatcher::new(
        store_for_watcher,
        Realtime::new(),
        Sealer::new(SECRET),
        run_id.clone(),
        out_dir,
    );
    assert!(watcher.poll().await.expect("poll"));
    let outcome = watcher.finish(Some(0), false).await;
    assert_eq!(outcome.status, "partial");
    assert_eq!(outcome.events, 6);

    let pool = db.pool();
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM runevent WHERE run_id = $1")
        .bind(&run_id)
        .fetch_one(pool)
        .await
        .expect("runevent count");
    assert_eq!(events, 6);
    let findings: i64 = sqlx::query_scalar("SELECT count(*) FROM finding WHERE run_id = $1")
        .bind(&run_id)
        .fetch_one(pool)
        .await
        .expect("finding count");
    assert_eq!(findings, 2);
    let (status, summary, progress): (String, Value, Value) =
        sqlx::query_as("SELECT status, summary_json, progress_json FROM scanrun WHERE id = $1")
            .bind(&run_id)
            .fetch_one(pool)
            .await
            .expect("scanrun row");
    assert_eq!(status, "partial");
    assert_eq!(summary["summary"]["repos_scanned"], 1);
    assert_eq!(progress["completed"], 1);
    let sealed: (String, String) = sqlx::query_as(
        "SELECT raw_key_encrypted, masked_key FROM finding WHERE run_id = $1 LIMIT 1",
    )
    .bind(&run_id)
    .fetch_one(pool)
    .await
    .expect("finding row");
    assert!(
        !sealed.0.is_empty(),
        "the raw key is sealed, never stored in clear"
    );
    assert!(!sealed.0.contains(&raw_key()));
    assert!(sealed.1.starts_with("sk-liv"));

    // Clean up the rows this test created.
    for statement in [
        "DELETE FROM runevent WHERE run_id = $1",
        "DELETE FROM finding WHERE run_id = $1",
        "DELETE FROM scanrun WHERE id = $1",
        "UPDATE repository SET last_seen_run_id = '' WHERE last_seen_run_id = $1",
    ] {
        sqlx::query(statement)
            .bind(&run_id)
            .execute(pool)
            .await
            .expect("clean up");
    }
}

#[tokio::test]
async fn postgres_reingest_preserves_terminal_status_and_one_auto_group() {
    let Some(url) = test_database_url() else {
        return;
    };
    let db = akc_panel::db::Db::connect(&url)
        .await
        .expect("connect to AKC_TEST_DATABASE_URL");
    db.migrate().await.expect("apply panel migrations");
    let store: Arc<akc_panel::store::PostgresStore> =
        Arc::new(akc_panel::store::PostgresStore::new(db.clone()));
    let run_id = akc_panel::auth::random_hex(16);
    let directory = tempfile::tempdir().expect("tempdir");
    let out_dir = directory.path().join("out");
    std::fs::create_dir_all(&out_dir).expect("out dir");
    std::fs::write(out_dir.join("events.jsonl"), events_jsonl(1, 1, true)).expect("events");
    std::fs::write(out_dir.join("candidates.csv"), event_candidates_csv()).expect("candidates");
    std::fs::write(out_dir.join("report.json"), report_json(1).to_string()).expect("report");
    let store_for_watcher: Arc<dyn RunStore> = store.clone();
    store
        .insert_run(&NewRun {
            id: run_id.clone(),
            status: "running".to_owned(),
            params: json!({"max_repos": 1}),
            run_dir: directory.path().display().to_string(),
            out_dir: out_dir.display().to_string(),
            state_db: directory.path().join("state.db").display().to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");

    let mut watcher = RunWatcher::new(
        store_for_watcher,
        Realtime::new(),
        Sealer::new(SECRET),
        run_id.clone(),
        out_dir,
    );
    assert!(watcher.poll().await.expect("poll"));
    sqlx::query(
        "UPDATE finding
         SET status = 'VALID', validation_status = 'VALID'
         WHERE run_id = $1",
    )
    .bind(&run_id)
    .execute(db.pool())
    .await
    .expect("mark finding terminal");
    let _ = watcher.finish(Some(0), false).await;

    let finding: (String, String) = sqlx::query_as(
        "SELECT status, validation_status FROM finding WHERE run_id = $1 AND fingerprint = 'fp-event'",
    )
    .bind(&run_id)
    .fetch_one(db.pool())
    .await
    .expect("read reingested finding");
    assert_eq!(finding, ("VALID".to_owned(), "VALID".to_owned()));
    let groups: i64 =
        sqlx::query_scalar("SELECT count(*) FROM validationgroup WHERE fingerprint = 'fp-event'")
            .fetch_one(db.pool())
            .await
            .expect("count auto groups");
    assert_eq!(groups, 1);

    for statement in [
        "DELETE FROM validationgroup WHERE fingerprint = 'fp-event'",
        "DELETE FROM finding WHERE run_id = $1",
        "DELETE FROM runevent WHERE run_id = $1",
        "DELETE FROM scanrun WHERE id = $1",
        "UPDATE repository SET last_seen_run_id = '' WHERE last_seen_run_id = $1",
    ] {
        sqlx::query(statement)
            .bind(&run_id)
            .execute(db.pool())
            .await
            .expect("clean up");
    }
}

#[tokio::test]
async fn watcher_exposes_its_run_id_and_event_path() {
    let directory = tempfile::tempdir().expect("tempdir");
    let out_dir = directory.path().join("out");
    let store = MemoryStore::new();
    store
        .insert_run(&NewRun {
            id: "run-view".to_owned(),
            status: "running".to_owned(),
            params: json!({}),
            run_dir: directory.path().display().to_string(),
            out_dir: out_dir.display().to_string(),
            state_db: String::new(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    let watcher = run_watcher(&store, "run-view", &out_dir);
    assert_eq!(watcher.run_id(), "run-view");
    assert_eq!(watcher.events_path(), out_dir.join("events.jsonl"));
}
