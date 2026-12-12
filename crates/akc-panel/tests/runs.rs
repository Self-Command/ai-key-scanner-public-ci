//! Runs API contract (Task 5.3) over the in-memory store and a fake launcher.
//!
//! No test starts a scanner: every run is launched through the fake
//! [`RunLauncher`], which records the launch context and returns a canned
//! process id.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use akc_panel::app::{AppState, PanelConfig, StoreSet, build_router};
use akc_panel::memory::MemoryStore;
use akc_panel::runs::{LaunchContext, LaunchError, Launched, RunLauncher, build_scan_command};
use akc_panel::store::{NewRun, RunRecord, RunStore, UserRecord};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE, COOKIE, HOST};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD_HASH: &str = "$argon2id$v=19$m=1024,t=1,p=1$c2FsdA$aGFzaA";

#[derive(Default)]
struct FakeLauncher {
    starts: Mutex<Vec<LaunchContext>>,
    outcomes: Mutex<VecDeque<Result<Launched, LaunchError>>>,
    tracked: Mutex<Vec<String>>,
}

impl FakeLauncher {
    fn succeeding() -> Arc<Self> {
        let launcher = Self::default();
        launcher
            .outcomes
            .lock()
            .expect("launcher lock")
            .push_back(Ok(Launched { pid: Some(4242) }));
        Arc::new(launcher)
    }

    fn with_outcome(outcome: Result<Launched, LaunchError>) -> Arc<Self> {
        let launcher = Self::default();
        launcher
            .outcomes
            .lock()
            .expect("launcher lock")
            .push_back(outcome);
        Arc::new(launcher)
    }

    fn track(&self, run_id: &str) {
        self.tracked
            .lock()
            .expect("launcher lock")
            .push(run_id.to_owned());
    }

    fn starts(&self) -> Vec<LaunchContext> {
        self.starts.lock().expect("launcher lock").clone()
    }
}

#[async_trait]
impl RunLauncher for FakeLauncher {
    async fn start(&self, context: &LaunchContext) -> Result<Launched, LaunchError> {
        self.starts
            .lock()
            .expect("launcher lock")
            .push(context.clone());
        self.outcomes
            .lock()
            .expect("launcher lock")
            .pop_front()
            .unwrap_or(Ok(Launched { pid: Some(4242) }))
    }

    async fn stop(&self, run_id: &str) -> Result<(), LaunchError> {
        let mut tracked = self.tracked.lock().expect("launcher lock");
        if let Some(index) = tracked.iter().position(|id| id == run_id) {
            tracked.remove(index);
            return Ok(());
        }
        Err(LaunchError::NotActive)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    router: Router,
    store: MemoryStore,
    user: UserRecord,
    launcher: Arc<FakeLauncher>,
}

fn fixture_with(launcher: Arc<FakeLauncher>) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = PanelConfig::new(
        dir.path().join("runs"),
        dir.path().join("state"),
        "test-secret-0123456789abcdef0123456789abcdef",
    );
    let store = MemoryStore::new();
    let user = store.insert_user("admin", PASSWORD_HASH);
    let state = AppState::with_launcher(config, StoreSet::memory(store.clone()), launcher.clone());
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

fn fixture() -> Fixture {
    fixture_with(FakeLauncher::succeeding())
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

fn request(method: Method, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(HOST, "testserver")
}

fn session_cookie(fixture: &Fixture) -> String {
    let session = fixture.state.sessions.user_session(&fixture.user);
    format!("panel_session={}", fixture.state.sessions.encode(&session))
}

fn authed(method: Method, uri: &str, fixture: &Fixture) -> axum::http::request::Builder {
    request(method, uri).header(COOKIE, session_cookie(fixture))
}

async fn csrf_pair(fixture: &Fixture) -> (String, String) {
    let (status, headers, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/csrf")
            .body(Body::empty())
            .expect("request"),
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
    // Authenticated session cookie plus the CSRF pair; the anonymous session
    // cookie of `/api/auth/csrf` is replaced on purpose.
    let cookie = format!("{}; {csrf_cookie}", session_cookie(fixture));
    (cookie, token)
}

async fn seed_run(
    fixture: &Fixture,
    id: &str,
    status: &str,
    params: Value,
    created_at: DateTime<Utc>,
) -> String {
    let out_dir = fixture._dir.path().join("runs").join(id).join("out");
    std::fs::create_dir_all(&out_dir).expect("create out dir");
    fixture
        .store
        .insert_run(&NewRun {
            id: id.to_owned(),
            status: status.to_owned(),
            params,
            run_dir: out_dir
                .parent()
                .expect("out dir has a parent")
                .display()
                .to_string(),
            out_dir: out_dir.display().to_string(),
            state_db: fixture
                ._dir
                .path()
                .join("state/state-head.db")
                .display()
                .to_string(),
            created_at,
        })
        .await
        .expect("insert run");
    out_dir.display().to_string()
}

fn record(fixture: &Fixture, run_id: &str) -> RunRecord {
    fixture
        .store
        .runs()
        .into_iter()
        .find(|run| run.id == run_id)
        .expect("run exists")
}

fn context_containing(fixture: &Fixture, run_id: &str) -> LaunchContext {
    fixture
        .launcher
        .starts()
        .into_iter()
        .find(|context| context.run_id == run_id)
        .expect("launcher saw the run")
}

#[tokio::test]
async fn create_run_queues_starts_and_returns_the_run() {
    let fixture = fixture();
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(json!({}).to_string()))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let run = body_json(&body);
    assert_eq!(run["status"], "running");
    assert_eq!(run["pid"], 4242);
    assert_eq!(run["params"]["max_repos"], 100);
    assert_eq!(run["params"]["scan_mode"], "head");
    assert_eq!(run["files"], json!([]));
    let run_id = run["id"].as_str().expect("run id");
    assert_eq!(run_id.len(), 32);

    let started = context_containing(&fixture, run_id);
    assert_eq!(started.request.scan_mode, "head");
    assert!(started.state_db.ends_with("state-head.db"));
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|entry| entry.action == "run.start" && entry.target == run_id)
    );
}

#[tokio::test]
async fn create_run_rejects_invalid_parameters() {
    let fixture = fixture();
    let (cookie, token) = csrf_pair(&fixture).await;
    for payload in [
        json!({"scan_mode": "bogus"}),
        json!({"range_id_batch": 0}),
        json!({"head_mode": "nope"}),
    ] {
        let (status, _, body) = call(
            &fixture.router,
            request(Method::POST, "/api/runs")
                .header(COOKIE, &cookie)
                .header("x-csrf-token", &token)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{payload}");
        assert_eq!(body_json(&body)["detail"][0]["type"], "value_error");
    }
}

#[tokio::test]
async fn create_run_enforces_the_total_cap() {
    let fixture = fixture();
    for index in 0..4 {
        seed_run(
            &fixture,
            &format!("run-{index}"),
            "running",
            json!({"scan_mode": "head"}),
            Utc::now(),
        )
        .await;
    }
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body_json(&body)["detail"], "too many active scans (max 4)");
    assert!(fixture.launcher.starts().is_empty());
}

#[tokio::test]
async fn create_run_enforces_one_active_run_per_mode() {
    let fixture = fixture();
    seed_run(
        &fixture,
        "run-head",
        "running",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    let (cookie, token) = csrf_pair(&fixture).await;
    let post = |payload: Value| {
        request(Method::POST, "/api/runs")
            .header(COOKIE, cookie.clone())
            .header("x-csrf-token", token.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .expect("request")
    };
    let (status, _, body) = call(&fixture.router, post(json!({"scan_mode": "head"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body_json(&body)["detail"],
        "another head scan is already active; wait for it to finish to keep repository state deduplicated"
    );
    let (status, _, _) = call(&fixture.router, post(json!({"scan_mode": "full-history"}))).await;
    assert_eq!(status, StatusCode::CREATED);
}

#[tokio::test]
async fn launcher_failures_map_to_400_and_500_and_fail_the_run() {
    for (outcome, expected_status, expected_detail) in [
        (
            Err(LaunchError::Invalid(
                "manual_only requires at least one repo".to_owned(),
            )),
            StatusCode::BAD_REQUEST,
            "manual_only requires at least one repo",
        ),
        (
            Err(LaunchError::Spawn("boom".to_owned())),
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to start scanner: boom",
        ),
    ] {
        let fixture = fixture_with(FakeLauncher::with_outcome(outcome));
        let (cookie, token) = csrf_pair(&fixture).await;
        let (status, _, body) = call(
            &fixture.router,
            request(Method::POST, "/api/runs")
                .header(COOKIE, cookie)
                .header("x-csrf-token", token)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("request"),
        )
        .await;
        assert_eq!(status, expected_status);
        assert_eq!(body_json(&body)["detail"], expected_detail);
        let runs = fixture.store.runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "failed");
        assert_eq!(runs[0].error, expected_detail);
    }
}

#[tokio::test]
async fn list_runs_filters_paginates_and_hides_deleted_runs() {
    let fixture = fixture();
    let now = Utc::now();
    for (index, status) in ["completed", "running", "deleted"].iter().enumerate() {
        seed_run(
            &fixture,
            &format!("run-{index}"),
            status,
            json!({"scan_mode": if index == 1 { "full-history" } else { "head" }}),
            now - chrono::Duration::seconds(i64::try_from(index).unwrap()),
        )
        .await;
    }
    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs?page_size=1", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&body);
    assert_eq!(body["total"], 2, "deleted runs are excluded by default");
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 1);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);

    let (_, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs?status=deleted", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(body_json(&body)["total"], 1);

    let (_, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs?scan_mode=full-history", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let body = body_json(&body);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["id"], "run-1");

    let (_, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs?q=run-2", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(body_json(&body)["total"], 0, "run-2 is deleted");

    let (status, _, _) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs?page_size=0", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _, _) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs?page=0", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn get_run_returns_404_for_unknown_runs() {
    let fixture = fixture();
    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/missing", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&body)["detail"], "run not found");
}

#[tokio::test]
async fn active_run_exposes_advancing_server_elapsed() {
    let fixture = fixture();
    let started_at = Utc::now() - chrono::Duration::seconds(2);
    seed_run(
        &fixture,
        "run-active",
        "running",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    fixture
        .store
        .mark_started("run-active", Some(4242), started_at)
        .await
        .expect("mark started");

    let (status, _, first_body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-active", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let first = body_json(&first_body);
    let first_elapsed = first["elapsed_s"]
        .as_f64()
        .expect("active runs expose elapsed_s");
    assert!(
        first["server_now"].is_string(),
        "runs expose the server clock: {first}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    let (_, _, second_body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-active", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    let second = body_json(&second_body);
    let second_elapsed = second["elapsed_s"].as_f64().expect("elapsed_s");
    assert!(
        second_elapsed >= first_elapsed + 1.0,
        "elapsed_s must advance: {first_elapsed} -> {second_elapsed}"
    );
}

#[tokio::test]
async fn stop_run_marks_stopping_and_requires_a_running_process() {
    let fixture = fixture();
    seed_run(
        &fixture,
        "run-1",
        "running",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    let (cookie, token) = csrf_pair(&fixture).await;
    let stop = || {
        request(Method::POST, "/api/runs/run-1/stop")
            .header(COOKIE, cookie.clone())
            .header("x-csrf-token", token.clone())
            .body(Body::empty())
            .expect("request")
    };

    let (status, _, body) = call(&fixture.router, stop()).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body_json(&body)["detail"], "run is not active");

    fixture.launcher.track("run-1");
    let (status, _, body) = call(&fixture.router, stop()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&body)["status"], "stopping");
    assert_eq!(record(&fixture, "run-1").status, "stopping");
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|entry| entry.action == "run.stop")
    );
}

#[tokio::test]
async fn retry_creates_a_new_run_with_resume_flags() {
    let fixture = fixture();
    seed_run(
        &fixture,
        "run-1",
        "failed",
        serde_json::to_value(akc_panel::runs::ScanRequest::default()).expect("params"),
        Utc::now(),
    )
    .await;
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs/run-1/retry")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let run = body_json(&body);
    assert_ne!(run["id"], "run-1");
    let new_id = run["id"].as_str().expect("run id");
    let started = context_containing(&fixture, new_id);
    assert_eq!(
        started.request.advanced_args,
        vec!["--resume".to_owned(), "--retry-failed".to_owned()]
    );
    assert_eq!(started.request.max_repos, 100);

    // Retrying an active run is a 409.
    seed_run(
        &fixture,
        "run-active",
        "running",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs/run-active/retry")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body_json(&body)["detail"], "run is still active");

    // A deleted run cannot be retried.
    seed_run(
        &fixture,
        "run-deleted",
        "deleted",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs/run-deleted/retry")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body_json(&body)["detail"], "deleted run cannot be retried");
}

#[tokio::test]
async fn retry_rejects_corrupted_parameters() {
    let fixture = fixture();
    seed_run(
        &fixture,
        "run-bad",
        "failed",
        json!({"max_repos": "many", "scan_mode": 7}),
        Utc::now(),
    )
    .await;
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs/run-bad/retry")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&body)["detail"], "run parameters are invalid");
}

#[tokio::test]
async fn delete_run_soft_deletes_and_removes_the_run_directory() {
    let fixture = fixture();
    let out_dir = seed_run(
        &fixture,
        "run-1",
        "completed",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    let run_dir = std::path::Path::new(&out_dir)
        .parent()
        .expect("parent")
        .to_path_buf();
    std::fs::write(run_dir.join("report.json"), b"{}").expect("write file");
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::DELETE, "/api/runs/run-1")
            .header(COOKIE, cookie)
            .header("x-csrf-token", token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&body), json!({"ok": true}));
    let deleted = record(&fixture, "run-1");
    assert_eq!(deleted.status, "deleted");
    assert!(deleted.deleted_at.is_some());
    assert!(deleted.pid.is_none());
    assert!(!run_dir.exists(), "the run directory is removed");
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|entry| entry.action == "run.delete")
    );

    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-1", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "soft-deleted runs stay readable");
    assert_eq!(body_json(&body)["status"], "deleted");
}

#[tokio::test]
async fn download_serves_whitelisted_artifacts_of_finished_runs() {
    let fixture = fixture();
    let out_dir = seed_run(
        &fixture,
        "run-1",
        "completed",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    std::fs::write(
        std::path::Path::new(&out_dir).join("report.json"),
        b"{\"ok\":1}",
    )
    .expect("write report");

    let (status, headers, body) = call(
        &fixture.router,
        authed(
            Method::GET,
            "/api/runs/run-1/download/report.json",
            &fixture,
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let downloaded = body_json(&body);
    assert_eq!(downloaded["ok"], 1);
    assert_eq!(downloaded["scope"]["raw_keys_in_report"], false);
    assert_eq!(
        headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(
        headers
            .get(CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"report.json\"")
    );

    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-1/download/evil.txt", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&body)["detail"], "file not found");

    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-1/download/report.md", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body_json(&body)["detail"], "file not found");

    fixture.store.set_run_status("run-1", "running");
    let (status, _, body) = call(
        &fixture.router,
        authed(
            Method::GET,
            "/api/runs/run-1/download/report.json",
            &fixture,
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body_json(&body)["detail"],
        "run files are available after the run finishes"
    );
}

#[tokio::test]
async fn run_events_support_after_id_and_limits() {
    let fixture = fixture();
    seed_run(
        &fixture,
        "run-1",
        "running",
        json!({"scan_mode": "head"}),
        Utc::now(),
    )
    .await;
    for (index, event) in ["pipeline_start", "repo_discovered", "finding"]
        .iter()
        .enumerate()
    {
        fixture
            .store
            .append_event("run-1", event, json!({"n": index}), Utc::now());
    }
    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-1/events?after_id=1", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&body);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], 2);
    assert_eq!(items[0]["event"], "repo_discovered");
    assert_eq!(items[0]["payload"]["n"], 1);
    assert_eq!(items[1]["event"], "finding");

    let (status, _, body) = call(
        &fixture.router,
        authed(Method::GET, "/api/runs/run-1/events?after_id=-1", &fixture)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_json(&body)["detail"][0]["loc"][1], "after_id");
}

#[tokio::test]
async fn runs_endpoints_require_a_session() {
    let fixture = fixture();
    for uri in [
        "/api/runs",
        "/api/runs/x",
        "/api/runs/x/events",
        "/api/runs/x/download/report.json",
    ] {
        let (status, _, body) = call(
            &fixture.router,
            request(Method::GET, uri)
                .body(Body::empty())
                .expect("request"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
        assert_eq!(body_json(&body)["detail"], "authentication required");
    }
}

#[tokio::test]
async fn saved_keyword_config_and_queries_are_injected_into_the_launched_cli() {
    let fixture = fixture();
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, saved) = call(
        &fixture.router,
        request(Method::PUT, "/api/keywords/config")
            .header(COOKIE, &cookie)
            .header("x-csrf-token", &token)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "custom_queries": ["panel only query"],
                    "custom_suffixes": [" custom"],
                    "disabled_queries": ["noisy"],
                    "batch_size": 13,
                    "explore_ratio": 0.4,
                    "barren_rounds": 3,
                    "low_quality_rate": 0.04,
                    "cooldown_rounds": 9,
                    "auto_replenish": true,
                    "replenish_rounds": 30,
                    "replenish_batch": 12,
                    "max_queries": 6000,
                    "max_stalled_rounds": 4,
                    "context_mining": true,
                    "window_widening": true,
                    "widen_step_days": 45,
                    "max_since_days": 730,
                    "target_aware_replenish": false,
                    "target_replenish_step": 60,
                    "target_replenish_hard_rounds": 900,
                    "target_replenish_query_step": 12000,
                    "target_replenish_hard_queries": 120000,
                    "quality": {
                        "base": 0.2,
                        "survivor": 0.8,
                        "valid": 2.0,
                        "high_value": 20.0,
                        "no_valid_capability": 0.35
                    }
                })
                .to_string(),
            ))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved:?}");
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs")
            .header(COOKIE, &cookie)
            .header("x-csrf-token", &token)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    let run = body_json(&body);
    let run_id = run["id"].as_str().expect("run id");
    let started = context_containing(&fixture, run_id);
    assert_eq!(started.request.queries, vec!["panel only query".to_owned()]);
    let keyword = started
        .request
        .keyword_config
        .as_ref()
        .expect("keyword config is bound to the request");
    assert_eq!(keyword.batch_size, 13);
    assert_eq!(keyword.custom_suffixes, vec![" custom".to_owned()]);
    assert!(keyword.window_widening);

    let config_path = started.run_dir.join("keyword-config.json");
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(&config_path).expect("keyword config file"))
            .expect("keyword config json");
    assert_eq!(stored["extra_seed_queries"], json!(["panel only query"]));
    assert_eq!(stored["extra_suffixes"], json!([" custom"]));
    assert_eq!(stored["context_mining"], true);
    assert_eq!(stored["target_aware_replenish"], false);
    assert_eq!(stored["target_replenish_step"], 60);
    assert_eq!(stored["target_replenish_hard_rounds"], 900);
    assert_eq!(stored["target_replenish_query_step"], 12000);
    assert_eq!(stored["target_replenish_hard_queries"], 120000);

    let command = build_scan_command(&started, &fixture.state.config).expect("command");
    assert!(
        command
            .windows(2)
            .any(|pair| pair == ["--query", "panel only query"])
    );
    assert!(
        command
            .windows(2)
            .any(|pair| pair == ["--discovery-mode", "keyword"])
    );
    assert!(
        command
            .windows(2)
            .any(|pair| pair[0] == "--keyword-config" && pair[1] == config_path.to_string_lossy())
    );
    assert!(command.iter().any(|argument| argument == "--keyword-only"));
}

#[tokio::test]
async fn keyword_only_normalizes_discovery_mode_before_persisting() {
    let fixture = fixture();
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/runs")
            .header(COOKIE, &cookie)
            .header("x-csrf-token", &token)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({
                    "keyword_only": true,
                    "discovery_mode": "auto",
                    "max_repos": 5
                })
                .to_string(),
            ))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body:?}");
    let run = body_json(&body);
    let started = context_containing(&fixture, run["id"].as_str().expect("run id"));
    assert_eq!(started.request.discovery_mode, "keyword");
    let command = build_scan_command(&started, &fixture.state.config).expect("command");
    assert!(
        command
            .windows(2)
            .any(|pair| pair == ["--discovery-mode", "keyword"])
    );
    assert!(command.iter().any(|argument| argument == "--keyword-only"));
}

#[tokio::test]
async fn keywords_live_prefers_the_run_out_snapshot_over_newer_shared_state() {
    let fixture = fixture();
    let run_id = "keyword-live-run";
    let out_dir = seed_run(
        &fixture,
        run_id,
        "completed",
        json!({"scan_mode": "head", "max_repos": 500}),
        Utc::now(),
    )
    .await;
    let out_path = std::path::Path::new(&out_dir).join("keyword-engine.json");
    let run_dir = std::path::Path::new(&out_dir)
        .parent()
        .expect("run dir")
        .to_path_buf();
    std::fs::write(
        &out_path,
        json!({"queries": ["run-out-query"], "stats": {}, "terminal_reason": "max_repos_reached"})
            .to_string(),
    )
    .expect("write run out engine");
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::write(
        run_dir.join("keyword-engine.json"),
        json!({"queries": ["legacy-query"], "stats": {}}).to_string(),
    )
    .expect("write legacy engine");
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::create_dir_all(fixture._dir.path().join("state")).expect("state dir");
    std::fs::write(
        fixture
            ._dir
            .path()
            .join("state")
            .join("keyword-head-engine.json"),
        json!({"queries": ["shared-query"], "stats": {}}).to_string(),
    )
    .expect("write shared engine");

    let (status, _, body) = call(
        &fixture.router,
        authed(
            Method::GET,
            &format!("/api/keywords/live?run_id={run_id}"),
            &fixture,
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body:?}");
    let live = body_json(&body);
    assert_eq!(
        live["snapshot"]["queries"],
        json!(["run-out-query"]),
        "the run's out snapshot is authoritative even when a legacy/shared file is newer"
    );
}

#[tokio::test]
async fn keywords_live_uses_the_run_legacy_file_before_shared_state() {
    let fixture = fixture();
    let run_id = "keyword-legacy-run";
    let out_dir = seed_run(
        &fixture,
        run_id,
        "completed",
        json!({"scan_mode": "head", "max_repos": 5}),
        Utc::now(),
    )
    .await;
    let run_dir = std::path::Path::new(&out_dir)
        .parent()
        .expect("run dir")
        .to_path_buf();
    std::fs::write(
        run_dir.join("keyword-engine.json"),
        json!({"queries": ["legacy-query"], "stats": {}}).to_string(),
    )
    .expect("write legacy engine");
    std::thread::sleep(std::time::Duration::from_millis(20));
    std::fs::create_dir_all(fixture._dir.path().join("state")).expect("state dir");
    std::fs::write(
        fixture
            ._dir
            .path()
            .join("state")
            .join("keyword-head-engine.json"),
        json!({"queries": ["shared-query"], "stats": {}}).to_string(),
    )
    .expect("write shared engine");

    let (status, _, body) = call(
        &fixture.router,
        authed(
            Method::GET,
            &format!("/api/keywords/live?run_id={run_id}"),
            &fixture,
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body:?}");
    let live = body_json(&body);
    assert_eq!(
        live["snapshot"]["queries"],
        json!(["legacy-query"]),
        "the legacy run file is the explicit compatibility fallback"
    );
}
