//! 45-endpoint contract test (Task 5.5-5.7 plus the run repository snapshot).
//!
//! Every test runs against `MemoryStore` and never touches PostgreSQL.  The
//! new endpoints (findings, repositories, coverage, dashboard, keywords, meta,
//! settings, audit, schedule, validations, revalidation) are asserted twice:
//! once for the `401 {"detail":"authentication required"}` shape and once for
//! their success shape with seeded rows.

use std::sync::Arc;

use akc_panel::app::{AppState, PanelConfig, StoreSet, build_router};
use akc_panel::auth::PanelSession;
use akc_panel::memory::MemoryStore;
use akc_panel::runs::{LaunchContext, LaunchError, Launched, RunLauncher};
use akc_panel::store::{
    FindingRow, KeywordRow, NewRun, PanelStore, RUN_REPOSITORY_EVENTS, RepositoryRow, RunStore,
    UserRecord, ValidationRow,
};
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, COOKIE, HOST};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct-horse-battery-staple";

/// Deterministic plaintext key used by the seeded finding.
fn raw_key() -> String {
    format!("sk-test-{}", "a".repeat(24))
}

fn low_cost_hash(password: &str) -> String {
    let params = Params::new(1024, 1, 1, None).expect("argon2 params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt = SaltString::generate(&mut OsRng);
    argon2
        .hash_password(password.as_bytes(), &salt)
        .expect("hash password")
        .to_string()
}

struct FakeLauncher;

#[async_trait]
impl RunLauncher for FakeLauncher {
    async fn start(&self, _context: &LaunchContext) -> Result<Launched, LaunchError> {
        Ok(Launched { pid: None })
    }

    async fn stop(&self, _run_id: &str) -> Result<(), LaunchError> {
        Ok(())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    router: Router,
    store: MemoryStore,
    user: UserRecord,
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = PanelConfig::new(
        dir.path().join("runs"),
        dir.path().join("state"),
        "panel-contract-test-secret-value",
    );
    let store = MemoryStore::new();
    let user = store.insert_user("admin", &low_cost_hash(PASSWORD));
    let state = AppState::with_launcher(
        config,
        StoreSet::memory(store.clone()),
        Arc::new(FakeLauncher),
    );
    let router = build_router(state.clone());
    seed(&state, &store).await;
    Fixture {
        _dir: dir,
        state,
        router,
        store,
        user,
    }
}

async fn seed(state: &AppState, store: &MemoryStore) {
    store
        .insert_run(&NewRun {
            id: "run-1".to_owned(),
            status: "completed".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 5, "keyword_only": false}),
            run_dir: "/tmp/runs/run-1".to_owned(),
            out_dir: "/tmp/runs/run-1/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    let raw_key = raw_key();
    let finding_id = store.insert_finding(FindingRow {
        id: 0,
        run_id: "run-1".to_owned(),
        run_status: "completed".to_owned(),
        repo: "acme/demo".to_owned(),
        platform: "gitee".to_owned(),
        scheme: "https".to_owned(),
        host: "gitee.com".to_owned(),
        repo_id: Some(42),
        repo_key: "acme/demo".to_owned(),
        web_url: "https://gitee.com/acme/demo".to_owned(),
        repo_source: "keyword".to_owned(),
        provider: "openai".to_owned(),
        key_type: "openai_key".to_owned(),
        status: "UNVERIFIED".to_owned(),
        is_canary: false,
        candidate_class: "CANDIDATE".to_owned(),
        key_verdict: "FORMAT_VALID".to_owned(),
        context_class: "NONE".to_owned(),
        context_flags: json!([]),
        candidate_reasons: json!([]),
        filter_version: String::new(),
        base_url_hint: String::new(),
        route_hint: String::new(),
        credential_id: None,
        credential_route_id: None,
        reasons: json!(["label"]),
        raw_key_encrypted: state.sealer.seal(&raw_key),
        line_text_encrypted: state.sealer.seal(&format!("TOKEN={raw_key}")),
        masked_key: "sk-liv**********mnop".to_owned(),
        fingerprint: "fp-1".to_owned(),
        blob_oid: String::new(),
        source_ref: String::new(),
        source_ref_kind: String::new(),
        source_url: String::new(),
        path: "config/settings.env".to_owned(),
        line: 7,
        scope: "head".to_owned(),
        confidence: 0.8,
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
    });
    store.insert_validation(ValidationRow {
        id: 0,
        run_id: "run-1".to_owned(),
        finding_id: Some(finding_id),
        provider: "openai".to_owned(),
        credential_id: None,
        route_id: None,
        cache_key: String::new(),
        status: "VALID".to_owned(),
        auth_status: "AUTH_VALID".to_owned(),
        capability_status: "CAPABILITY_OK".to_owned(),
        method: "manual_models".to_owned(),
        http_status: 200,
        endpoint: "https://api.openai.com/v1/models".to_owned(),
        latency_ms: 42,
        quota_limit: "100".to_owned(),
        quota_used: "10".to_owned(),
        quota_remaining: "90".to_owned(),
        quota_status: "QUOTA_OK".to_owned(),
        quota_kind: "credits".to_owned(),
        quota_raw: json!({"balance_infos": [{"total_balance": "90", "currency": "USD"}]})
            .to_string(),
        attempts: json!([]),
        error: String::new(),
        checked_at: Some(Utc::now()),
        unprobed_routes: 0,
    });
    store.insert_repository(RepositoryRow {
        id: 0,
        repo_id: Some(42),
        full_name: "acme/demo".to_owned(),
        created_at: "2024-01-01T00:00:00Z".to_owned(),
        first_seen_at: Utc::now(),
        stars: 3,
        forks: 1,
        fork: false,
        source: "keyword".to_owned(),
        last_seen_run_id: "run-1".to_owned(),
        metadata: json!({"stars": 3}),
    });
    store.insert_keyword(KeywordRow {
        id: 0,
        run_id: "run-1".to_owned(),
        query: "openai api key".to_owned(),
        score: 1.5,
        runs: 2,
        hits: 4,
        scans: 1,
        survivors: 1,
        validated: 1,
        valid: 1,
        invalid: 0,
        unverifiable: 0,
        validation_done: 1,
        failure_timeouts: 0,
        family_key: String::new(),
        high_value: 0,
        cooldown: 0,
        last_hit: "2026-12-06T00:00:00Z".to_owned(),
        recent: json!([1]),
    });
    store.set_setting(
        "keyword_config",
        &json!({"batch_size": 8, "quality": {"base": 0.2}}).to_string(),
        false,
    );
    let _ = store.append_event(
        "run-1",
        "repo_discovered",
        json!({"event": "repo_discovered", "repo": "acme/demo", "source": "keyword"}),
        Utc::now(),
    );
}

async fn call(router: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec();
    (status, headers, body)
}

fn body_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

fn request(method: Method, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(HOST, "testserver")
}

async fn csrf(fixture: &Fixture) -> (String, String) {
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
    let cookie = headers
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .collect::<Vec<&str>>()
        .join("; ");
    (cookie, token)
}

fn session_cookie(fixture: &Fixture) -> String {
    let session: PanelSession = fixture.state.sessions.user_session(&fixture.user);
    format!("panel_session={}", fixture.state.sessions.encode(&session))
}

struct Auth {
    cookie: String,
    token: String,
}

async fn auth(fixture: &Fixture) -> Auth {
    let (csrf_cookie, token) = csrf(fixture).await;
    let session = session_cookie(fixture);
    let cookie = csrf_cookie
        .split("; ")
        .filter(|part| !part.starts_with("panel_session="))
        .map(str::to_owned)
        .chain(std::iter::once(session))
        .collect::<Vec<String>>()
        .join("; ");
    Auth { cookie, token }
}

fn get(uri: &str, auth: &Auth) -> Request<Body> {
    request(Method::GET, uri)
        .header(COOKIE, &auth.cookie)
        .header("x-csrf-token", &auth.token)
        .body(Body::empty())
        .expect("request")
}

fn write(method: Method, uri: &str, auth: &Auth, payload: Value) -> Request<Body> {
    request(method, uri)
        .header(COOKIE, &auth.cookie)
        .header("x-csrf-token", &auth.token)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .expect("request")
}

async fn expect_ok(fixture: &Fixture, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let (status, headers, body) = call(&fixture.router, request).await;
    (status, headers, body_json(&body))
}

/// The 28 endpoints added by Tasks 5.2/5.4-5.7, plus the 16 existing ones.
fn endpoint_matrix() -> Vec<(Method, &'static str, bool)> {
    vec![
        // health/auth/events/runs (16, existing contract)
        (Method::GET, "/api/health", false),
        (Method::GET, "/api/auth/csrf", false),
        (Method::GET, "/api/auth/me", true),
        (Method::POST, "/api/auth/login", false),
        (Method::POST, "/api/auth/logout", false),
        (Method::POST, "/api/auth/password", true),
        (Method::GET, "/api/events/stream", true),
        (Method::GET, "/api/runs", true),
        (Method::POST, "/api/runs", true),
        (Method::GET, "/api/runs/run-1", true),
        (Method::DELETE, "/api/runs/run-1", true),
        (Method::POST, "/api/runs/run-1/stop", true),
        (Method::POST, "/api/runs/run-1/retry", true),
        (Method::GET, "/api/runs/run-1/events", true),
        (Method::GET, "/api/runs/run-1/events/stream", true),
        (Method::GET, "/api/runs/run-1/repositories", true),
        (Method::GET, "/api/runs/run-1/download/report.json", true),
        // dashboard (2)
        (Method::GET, "/api/dashboard/summary", true),
        (Method::GET, "/api/dashboard/timeseries", true),
        // schedule (3)
        (Method::GET, "/api/schedule", true),
        (Method::PUT, "/api/schedule", true),
        (Method::POST, "/api/schedule/run-now", true),
        // findings (7)
        (Method::GET, "/api/findings", true),
        (Method::GET, "/api/findings/1", true),
        (Method::POST, "/api/findings/bulk", true),
        (Method::POST, "/api/findings/1/validate", true),
        (Method::POST, "/api/findings/1/reveal", true),
        (Method::PUT, "/api/findings/1/state", true),
        (Method::GET, "/api/findings/export", true),
        // repositories (2)
        (Method::GET, "/api/repositories", true),
        (Method::GET, "/api/coverage", true),
        // keywords (5)
        (Method::GET, "/api/keywords", true),
        (Method::GET, "/api/keywords/catalog", true),
        (Method::GET, "/api/keywords/config", true),
        (Method::PUT, "/api/keywords/config", true),
        (Method::GET, "/api/keywords/live", true),
        // meta (3)
        (Method::GET, "/api/meta/catalog", true),
        (Method::GET, "/api/meta/providers", true),
        (Method::GET, "/api/meta/system", true),
        // validations (1)
        (Method::GET, "/api/validations", true),
        // revalidation (2)
        (Method::GET, "/api/revalidation", true),
        (Method::PUT, "/api/revalidation", true),
        // settings (2)
        (Method::GET, "/api/settings", true),
        (Method::PUT, "/api/settings", true),
        // audit (1)
        (Method::GET, "/api/audit", true),
    ]
}

#[tokio::test]
async fn the_router_registers_all_45_endpoints_and_401s_without_a_session() {
    let fixture = fixture().await;
    let matrix = endpoint_matrix();
    assert_eq!(matrix.len(), 45, "45 method-level endpoints");
    let (csrf_cookie, token) = csrf(&fixture).await;
    for (method, path, requires_auth) in matrix {
        if !requires_auth {
            continue;
        }
        let request = if matches!(method, Method::POST | Method::PUT | Method::DELETE) {
            request(method.clone(), path)
                .header(COOKIE, &csrf_cookie)
                .header("x-csrf-token", &token)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .expect("request")
        } else {
            request(method.clone(), path)
                .header(COOKIE, &csrf_cookie)
                .body(Body::empty())
                .expect("request")
        };
        let (status, _, body) = call(&fixture.router, request).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{method} {path} must require a session, got {} body {}",
            status,
            String::from_utf8_lossy(&body)
        );
        assert_eq!(body_json(&body)["detail"], "authentication required");
    }
}

#[tokio::test]
async fn run_repositories_snapshot_filters_and_paginates() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    fixture
        .store
        .insert_run(&NewRun {
            id: "run-repos".to_owned(),
            status: "running".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 2}),
            run_dir: "/tmp/runs/run-repos".to_owned(),
            out_dir: "/tmp/runs/run-repos/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    for (event, payload) in [
        (
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "a/b",
                "repo_id": 101,
                "created_at": "2020-01-01T00:00:00Z",
                "stars": 12,
                "forks": 3,
                "source": "keyword",
                "discovery_query": "openai api key",
                "html_url": "https://gitee.com/a/b",
            }),
        ),
        (
            "repo_scan_start",
            json!({
                "event": "repo_scan_start",
                "repo": "a/b",
                "branch": "main",
            }),
        ),
        (
            "repo_scan_done",
            json!({
                "event": "repo_scan_done",
                "repo": "a/b",
                "raw": 2,
                "fake": 1,
                "survivors": 1,
                "unique": 1,
                "files_scanned": 5,
                "bytes_scanned": 1234,
                "cleanup_ms": 9,
                "duration_s": 1.5,
                "error": "",
            }),
        ),
        (
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "c/d",
                "repo_id": 202,
                "created_at": "2021-02-02T00:00:00Z",
                "stars": 8,
                "forks": 2,
                "source": "keyword",
                "discovery_query": "claude key",
            }),
        ),
        (
            "repo_scan_start",
            json!({
                "event": "repo_scan_start",
                "repo": "c/d",
                "branch": "develop",
            }),
        ),
        (
            "repo_scan_done",
            json!({
                "event": "repo_scan_done",
                "repo": "c/d",
                "raw": 0,
                "fake": 0,
                "survivors": 0,
                "duration_s": 0.25,
                "error": "clone failed",
            }),
        ),
    ] {
        fixture
            .store
            .append_event("run-repos", event, payload, Utc::now());
    }
    let trailing_finding = fixture.store.append_event(
        "run-repos",
        "finding",
        json!({"event": "finding", "repo": "a/b", "n": 1}),
        Utc::now(),
    );

    let (status, _, body) =
        expect_ok(&fixture, get("/api/runs/run-repos/repositories", &auth)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 2);
    assert_eq!(body["page"], 1);
    assert_eq!(body["page_size"], 50);
    assert_eq!(body["last_seq"], 6);
    let lifecycle = fixture
        .store
        .list_repository_events("run-repos", 0, 2000)
        .await
        .expect("lifecycle events");
    let lifecycle_last_id = lifecycle.last().expect("lifecycle cursor").id;
    assert_eq!(body["last_event_id"], lifecycle_last_id);
    assert!(lifecycle_last_id < trailing_finding.id);
    let items = body["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    let a = items
        .iter()
        .find(|item| item["repo"] == "a/b")
        .expect("a/b row");
    assert_eq!(a["status"], "done");
    assert_eq!(a["branch"], "main");
    assert_eq!(a["raw"], 2);
    assert_eq!(a["fake"], 1);
    assert_eq!(a["survivors"], 1);
    assert_eq!(a["unique"], 1);
    assert_eq!(a["files_scanned"], 5);
    assert_eq!(a["bytes_scanned"], 1234);
    assert_eq!(a["cleanup_ms"], 9);
    assert_eq!(a["web_url"], "https://gitee.com/a/b");
    assert_eq!(a["stars"], 12);
    assert_eq!(a["forks"], 3);
    assert_eq!(a["error"], "");
    assert_eq!(a["cleanup_error"], "");
    assert_eq!(a["retry_count"], 0);
    let c = items
        .iter()
        .find(|item| item["repo"] == "c/d")
        .expect("c/d row");
    assert_eq!(c["status"], "failed");
    assert_eq!(c["branch"], "develop");
    assert_eq!(c["error"], "clone failed");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?state=failed", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo"], "c/d");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?query=A%2FB", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo"], "a/b");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?page=1&page_size=1", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);
    assert_eq!(body["total"], 2);

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?page=2&page_size=1", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().expect("items").len(), 1);
    assert_eq!(body["total"], 2);
    assert_eq!(body["items"][0]["repo"], "a/b");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?after_seq=3", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo"], "c/d");
    assert_eq!(body["last_seq"], 6);

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?after_seq=6", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 0);
    assert_eq!(body["last_seq"], 6);

    let (status, _, body) = expect_ok(&fixture, get("/api/runs/missing/repositories", &auth)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "run not found");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?state=bogus", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["loc"][1], "state");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?page_size=501", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["loc"][1], "page_size");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-repos/repositories?after_seq=-1", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["loc"][1], "after_seq");
}

#[tokio::test]
async fn after_seq_returns_scanning_to_done_even_with_stale_filters() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    fixture
        .store
        .insert_run(&NewRun {
            id: "run-transition".to_owned(),
            status: "running".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 1}),
            run_dir: "/tmp/runs/run-transition".to_owned(),
            out_dir: "/tmp/runs/run-transition/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    for (event, payload) in [
        (
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "transition/repo",
                "source": "keyword",
            }),
        ),
        (
            "repo_scan_start",
            json!({
                "event": "repo_scan_start",
                "repo": "transition/repo",
                "branch": "main",
            }),
        ),
        (
            "repo_scan_done",
            json!({
                "event": "repo_scan_done",
                "repo": "transition/repo",
                "scan_status": "done",
                "raw": 2,
                "fake": 1,
                "survivors": 1,
                "error": "",
            }),
        ),
    ] {
        fixture
            .store
            .append_event("run-transition", event, payload, Utc::now());
    }

    let (status, _, body) = expect_ok(
        &fixture,
        get(
            "/api/runs/run-transition/repositories?after_seq=2&state=scanning&query=no-match",
            &auth,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo"], "transition/repo");
    assert_eq!(body["items"][0]["status"], "done");
    assert_eq!(body["items"][0]["last_event_seq"], 3);
}

#[tokio::test]
async fn run_repositories_expose_queued_skipped_and_retried_rows() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    fixture
        .store
        .insert_run(&NewRun {
            id: "run-states".to_owned(),
            status: "running".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 4}),
            run_dir: "/tmp/runs/run-states".to_owned(),
            out_dir: "/tmp/runs/run-states/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    for (event, payload) in [
        (
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "queued/repo",
                "source": "keyword",
            }),
        ),
        (
            "repo_skipped",
            json!({
                "event": "repo_skipped",
                "repo": "skipped/repo",
                "skip_reason": "forked repository",
                "source": "manual",
                "query": "claude api key",
            }),
        ),
        (
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "retry/repo",
                "source": "keyword",
            }),
        ),
        (
            "repo_scan_start",
            json!({"event": "repo_scan_start", "repo": "retry/repo", "branch": "main"}),
        ),
        (
            "repo_scan_done",
            json!({
                "event": "repo_scan_done",
                "repo": "retry/repo",
                "duration_s": 0.2,
                "raw": 0,
                "fake": 0,
                "survivors": 0,
                "error": "clone failed",
            }),
        ),
        (
            "repo_retry",
            json!({
                "event": "repo_retry",
                "repo": "retry/repo",
                "attempt": 1,
                "max_attempts": 3,
                "error": "clone failed",
                "wait_s": 0,
            }),
        ),
        (
            "repo_scan_start",
            json!({"event": "repo_scan_start", "repo": "retry/repo", "branch": "main"}),
        ),
        (
            "repo_scan_done",
            json!({
                "event": "repo_scan_done",
                "repo": "retry/repo",
                "duration_s": 0.4,
                "raw": 3,
                "fake": 1,
                "survivors": 2,
                "unique": 2,
                "error": "",
            }),
        ),
        (
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "partial/repo",
                "source": "keyword",
            }),
        ),
        (
            "repo_scan_done",
            json!({
                "event": "repo_scan_done",
                "repo": "partial/repo",
                "scan_status": "partial",
                "partial_reasons": ["total_bytes", "max_files"],
                "skip_reason": "file budget",
                "raw": 1,
                "fake": 0,
                "survivors": 1,
                "error": "",
            }),
        ),
    ] {
        fixture
            .store
            .append_event("run-states", event, payload, Utc::now());
    }

    let (status, _, body) =
        expect_ok(&fixture, get("/api/runs/run-states/repositories", &auth)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 4);
    let items = body["items"].as_array().expect("items");
    let queued = items
        .iter()
        .find(|item| item["repo"] == "queued/repo")
        .expect("queued row");
    assert_eq!(queued["status"], "queued");
    let skipped = items
        .iter()
        .find(|item| item["repo"] == "skipped/repo")
        .expect("skipped row");
    assert_eq!(skipped["status"], "skipped");
    assert_eq!(skipped["skip_reason"], "forked repository");
    assert_eq!(skipped["source"], "manual");
    assert_eq!(skipped["discovery_query"], "claude api key");
    let retried = items
        .iter()
        .find(|item| item["repo"] == "retry/repo")
        .expect("retry row");
    assert_eq!(retried["status"], "done");
    assert_eq!(retried["error"], "");
    assert_eq!(retried["retry_count"], 1);
    assert_eq!(retried["unique"], 2);
    let partial = items
        .iter()
        .find(|item| item["repo"] == "partial/repo")
        .expect("partial row");
    assert_eq!(partial["status"], "done");
    assert_eq!(partial["scan_status"], "partial");
    assert_eq!(
        partial["partial_reasons"],
        json!(["total_bytes", "max_files"])
    );

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-states/repositories?state=queued", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo"], "queued/repo");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-states/repositories?state=skipped", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo"], "skipped/repo");
}

#[tokio::test]
async fn run_repositories_pages_lifecycle_events_past_two_thousand_mixed_rows() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    fixture
        .store
        .insert_run(&NewRun {
            id: "run-large".to_owned(),
            status: "completed".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 1}),
            run_dir: "/tmp/runs/run-large".to_owned(),
            out_dir: "/tmp/runs/run-large/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    for index in 0..300 {
        fixture.store.append_event(
            "run-large",
            "finding",
            json!({"event": "finding", "repo": "noise/repo", "n": index}),
            Utc::now(),
        );
    }
    for index in 0..2001 {
        fixture.store.append_event(
            "run-large",
            "repo_discovered",
            json!({
                "event": "repo_discovered",
                "repo": "large/repo",
                "source": "keyword",
                "n": index,
            }),
            Utc::now(),
        );
    }
    fixture.store.append_event(
        "run-large",
        "repo_scan_done",
        json!({
            "event": "repo_scan_done",
            "repo": "large/repo",
            "raw": 7,
            "fake": 2,
            "survivors": 5,
            "duration_s": 1.0,
            "error": "",
        }),
        Utc::now(),
    );

    let first = fixture
        .store
        .list_repository_events("run-large", 0, 2000)
        .await
        .expect("first lifecycle page");
    assert_eq!(first.len(), 2000);
    let second = fixture
        .store
        .list_repository_events(
            "run-large",
            first.last().expect("first page cursor").id,
            2000,
        )
        .await
        .expect("second lifecycle page");
    assert_eq!(second.len(), 2);
    assert!(
        first
            .iter()
            .chain(second.iter())
            .all(|event| RUN_REPOSITORY_EVENTS.contains(&event.event.as_str()))
    );

    let (status, _, body) =
        expect_ok(&fixture, get("/api/runs/run-large/repositories", &auth)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 1);
    assert_eq!(body["last_seq"], 2302);
    let lifecycle = fixture
        .store
        .list_repository_events("run-large", 0, 3000)
        .await
        .expect("first lifecycle page");
    let lifecycle_last_id = lifecycle.last().expect("lifecycle cursor").id;
    assert_eq!(body["last_event_id"], lifecycle_last_id);
    assert_eq!(body["items"][0]["status"], "done");
    assert_eq!(body["items"][0]["raw"], 7);

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-large/repositories?after_seq=2301", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["last_seq"], 2302);

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-large/repositories?after_seq=2302", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 0);
    assert_eq!(body["last_seq"], 2302);
}

#[tokio::test]
async fn terminal_runs_interrupt_unfinished_repository_rows() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    fixture
        .store
        .insert_run(&NewRun {
            id: "run-stopped".to_owned(),
            status: "stopped".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 4}),
            run_dir: "/tmp/runs/run-stopped".to_owned(),
            out_dir: "/tmp/runs/run-stopped/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
    for (event, payload) in [
        (
            "repo_discovered",
            json!({"event": "repo_discovered", "repo": "discovered/repo"}),
        ),
        (
            "repo_queued",
            json!({"event": "repo_queued", "repo": "queued/repo"}),
        ),
        (
            "repo_scan_start",
            json!({"event": "repo_scan_start", "repo": "scanning/repo", "branch": "main"}),
        ),
        (
            "repo_scan_done",
            json!({"event": "repo_scan_done", "repo": "done/repo", "error": ""}),
        ),
    ] {
        fixture
            .store
            .append_event("run-stopped", event, payload, Utc::now());
    }

    let (status, _, body) =
        expect_ok(&fixture, get("/api/runs/run-stopped/repositories", &auth)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 4);
    let items = body["items"].as_array().expect("items");
    for repo in ["discovered/repo", "queued/repo", "scanning/repo"] {
        let row = items
            .iter()
            .find(|item| item["repo"] == repo)
            .expect("unfinished row");
        assert_eq!(row["status"], "failed", "{repo}");
        assert_eq!(row["stage"], "interrupted", "{repo}");
        assert!(
            row["error"].as_str().is_some_and(|error| !error.is_empty()),
            "{repo}"
        );
    }
    let done = items
        .iter()
        .find(|item| item["repo"] == "done/repo")
        .expect("done row");
    assert_eq!(done["status"], "done");

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-stopped/repositories?state=failed", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);

    let (status, _, body) = expect_ok(
        &fixture,
        get("/api/runs/run-stopped/repositories?after_seq=4", &auth),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 3, "interrupted rows must survive after_seq");
    assert_eq!(body["last_seq"], 5);
    for row in body["items"].as_array().expect("items") {
        assert_eq!(row["stage"], "interrupted");
    }
}

#[tokio::test]
async fn empty_run_returns_zero_cursors_and_no_items() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    fixture
        .store
        .insert_run(&NewRun {
            id: "run-empty".to_owned(),
            status: "completed".to_owned(),
            params: json!({"scan_mode": "head", "max_repos": 1}),
            run_dir: "/tmp/runs/run-empty".to_owned(),
            out_dir: "/tmp/runs/run-empty/out".to_owned(),
            state_db: "/tmp/state/state-head.db".to_owned(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");

    let (status, _, body) =
        expect_ok(&fixture, get("/api/runs/run-empty/repositories", &auth)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 0);
    assert_eq!(body["items"], json!([]));
    assert_eq!(body["last_seq"], 0);
    assert_eq!(body["last_event_id"], 0);
}

#[tokio::test]
async fn dashboard_endpoints_return_the_0_3_0_shape() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let (status, _, body) = expect_ok(&fixture, get("/api/dashboard/summary", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    for key in [
        "runs_total",
        "active_runs",
        "findings_total",
        "survivors",
        "valid",
        "repositories_total",
        "validations_total",
        "coverage",
        "by_provider",
        "by_status",
    ] {
        assert!(body.get(key).is_some(), "summary is missing {key}");
    }
    assert_eq!(body["findings_total"], 1);
    assert_eq!(body["valid"], 1);

    let (status, _, body) =
        expect_ok(&fixture, get("/api/dashboard/timeseries?days=3", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().expect("items").len(), 3);
    assert!(body["items"][2]["date"].as_str().unwrap_or_default().len() == 10);

    let (status, _, body) =
        expect_ok(&fixture, get("/api/dashboard/timeseries?days=500", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().expect("items").len(), 90);
}

#[tokio::test]
async fn findings_endpoints_keep_the_0_3_0_contract() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let (status, _, body) = expect_ok(&fixture, get("/api/findings", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["page_size"], 50);
    let item = &body["items"][0];
    assert_eq!(item["raw_key"], item["masked_key"]);
    assert_eq!(item["occurrence_count"], 1);
    assert_eq!(item["repo_url"], "https://gitee.com/acme/demo");
    assert_eq!(item["outcome"], "valid");

    let (status, _, body) = expect_ok(&fixture, get("/api/findings?page_size=201", &auth)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _, _) = expect_ok(&fixture, get("/api/findings?sort=bogus", &auth)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _, body) = expect_ok(&fixture, get("/api/findings/1", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], 1);
    assert!(body.get("occurrence_count").is_none());
    let (status, _, body) = expect_ok(&fixture, get("/api/findings/not-a-number", &auth)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "finding not found");

    // bulk set_state
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/bulk",
            &auth,
            json!({"ids": [1], "action": "set_state", "state": "handled"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["updated"], 1);
    assert_eq!(body["items"][0]["state"], "handled");

    // bulk revalidate (the transport is unavailable: UNKNOWN, never INVALID)
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/bulk",
            &auth,
            json!({"ids": [1], "action": "revalidate", "mode": "quota"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().expect("items");
    assert!(items.iter().all(|item| item["status"] != json!("INVALID")));

    // bulk validation errors
    let (status, _, _) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/bulk",
            &auth,
            json!({"ids": [], "action": "set_state"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // reveal returns the plaintext and writes an audit row
    let (status, _, body) = expect_ok(
        &fixture,
        write(Method::POST, "/api/findings/1/reveal", &auth, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["raw_key"], json!(raw_key()));
    assert!(
        body["line_text"]
            .as_str()
            .unwrap_or_default()
            .contains("TOKEN=")
    );
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|audit| audit.action == "finding.reveal")
    );

    // state update
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::PUT,
            "/api/findings/1/state",
            &auth,
            json!({"state": "ignored"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["state"], "ignored");

    // export: masked by default, raw only with CSRF
    let (status, headers, raw) = call(&fixture.router, get("/api/findings/export", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/csv; charset=utf-8")
    );
    let csv = String::from_utf8_lossy(&raw);
    assert!(csv.starts_with(
        "repo,platform,scheme,host,repo_id,repo_key,web_url,provider,key_type,\
         candidate_class,key_verdict,context_class,context_flags,candidate_reasons,\
         filter_version,base_url_hint,route_hint,status,reasons,raw_key,"
    ));
    assert!(csv.contains("\r\n"));
    assert!(!csv.contains(&raw_key()));

    let (status, _, _) = call(
        &fixture.router,
        request(Method::GET, "/api/findings/export?masked=false")
            .header(COOKIE, &auth.cookie)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "masked=false without the CSRF header must be rejected"
    );
    let (status, _, raw) = call(
        &fixture.router,
        request(Method::GET, "/api/findings/export?masked=false")
            .header(COOKIE, &auth.cookie)
            .header("x-csrf-token", &auth.token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&raw).contains(&raw_key()));
}

#[tokio::test]
async fn manual_validation_never_marks_a_failed_probe_invalid() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/1/validate",
            &auth,
            json!({"mode": "quota"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["finding"]["id"], 1);
    assert_ne!(body["manual"]["status"], json!("INVALID"));
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|audit| audit.action == "finding.manual_validate")
    );

    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/1/validate",
            &auth,
            json!({"mode": "bogus"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"][1], "mode");

    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/999/validate",
            &auth,
            json!({"mode": "models"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "finding not found");
}

#[tokio::test]
async fn manual_validation_skips_a_confirmed_fake_without_probing() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let mut fake = fixture
        .store
        .find_finding(1)
        .await
        .expect("find fixture finding")
        .expect("fixture finding exists");
    fake.id = 0;
    fake.status = "UNVERIFIED".to_owned();
    fake.candidate_class = "CONFIRMED_FAKE".to_owned();
    fake.fingerprint = "fake-fingerprint".to_owned();
    fake.path = "fixtures/example.env".to_owned();
    let fake_id = fixture.store.insert_finding(fake);

    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            &format!("/api/findings/{fake_id}/validate"),
            &auth,
            json!({"mode": "all"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["skipped"], true);
    assert_eq!(body["reason"], "skipped_fake");
    assert_eq!(body["manual"]["status"], "FAKE");
    assert_eq!(body["manual"]["error"], "skipped_fake");
    assert_eq!(body["manual"]["attempts"], json!([]));
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|entry| entry.action == "finding.manual_validate_skipped_fake")
    );
}

#[tokio::test]
async fn manual_validation_rejects_context_and_canary_before_probing() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let seeded = fixture
        .store
        .find_finding(1)
        .await
        .expect("find fixture finding")
        .expect("fixture finding exists");

    let mut context = seeded.clone();
    context.id = 0;
    context.status = "UNVERIFIED".to_owned();
    context.candidate_class = "CONTEXT_SUSPECT".to_owned();
    context.fingerprint = "context-suspect-fingerprint".to_owned();
    context.path = "tests/context.env.example".to_owned();
    let context_id = fixture.store.insert_finding(context);

    let mut canary = seeded;
    canary.id = 0;
    canary.status = "UNVERIFIED".to_owned();
    canary.candidate_class = "CANDIDATE".to_owned();
    canary.is_canary = true;
    canary.fingerprint = "canary-fingerprint".to_owned();
    canary.path = "tests/canary.env.example".to_owned();
    let canary_id = fixture.store.insert_finding(canary);

    for finding_id in [context_id, canary_id] {
        let (status, _, body) = expect_ok(
            &fixture,
            write(
                Method::POST,
                &format!("/api/findings/{finding_id}/validate"),
                &auth,
                json!({"mode": "all", "routes": []}),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "ineligible finding must be rejected before a probe: {body}"
        );
        assert_eq!(body["detail"][0]["loc"][1], "finding_id");
    }
}

#[tokio::test]
async fn manual_validation_rejects_a_relative_endpoint_before_probing() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::POST,
            "/api/findings/1/validate",
            &auth,
            json!({"mode": "all", "endpoint": "admin", "routes": []}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["detail"][0]["loc"][1], "endpoint");
}

#[tokio::test]
async fn repositories_coverage_and_keywords_shapes() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;
    let (status, _, body) = expect_ok(&fixture, get("/api/repositories", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["repo_url"], "https://gitee.com/acme/demo");
    assert_eq!(body["page_size"], 50);

    let (status, _, body) = expect_ok(&fixture, get("/api/coverage", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["latest_run_id"], "run-1");
    assert_eq!(body["run_status"], "completed");
    assert!(body["params"].is_object());
    assert_eq!(body["repositories_total"], 1);
    assert_eq!(body["by_source"][0]["name"], "keyword");
    assert_eq!(body["run_by_source"][0]["name"], "keyword");
    let (status, _, body) = expect_ok(&fixture, get("/api/coverage?run_id=missing", &auth)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"], "run not found");

    let (status, _, body) = expect_ok(&fixture, get("/api/keywords", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["items"][0]["query"], "openai api key");

    let (status, _, body) = expect_ok(&fixture, get("/api/keywords/catalog", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["catalog"]["seed_count"], 1073);
    assert_eq!(body["config"]["batch_size"], 8);

    let (status, _, body) = expect_ok(&fixture, get("/api/keywords/config", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["quality"]["high_value"], 20.0);

    let mut config = body.clone();
    config["batch_size"] = json!(12);
    config["quality"] = json!({"base": 0.25});
    let (status, _, saved) = expect_ok(
        &fixture,
        write(Method::PUT, "/api/keywords/config", &auth, config),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["batch_size"], 12);
    assert_eq!(saved["quality"]["base"], 0.25);
    assert_eq!(saved["quality"]["high_value"], 20.0);
    assert!(saved.get("apply_to_run_id").is_none());

    let (status, _, body) = expect_ok(&fixture, get("/api/keywords/live", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["run"]["id"], "run-1");
    assert_eq!(body["snapshot"], Value::Null);
    let (status, _, _) = expect_ok(&fixture, get("/api/keywords/live?run_id=missing", &auth)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn meta_settings_schedule_revalidation_audit_and_validations_shapes() {
    let fixture = fixture().await;
    let auth = auth(&fixture).await;

    let (status, _, body) = expect_ok(&fixture, get("/api/meta/catalog", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    for key in [
        "providers",
        "finding_statuses",
        "scopes",
        "states",
        "run_statuses",
        "validation_statuses",
        "quota_statuses",
        "audit_actions",
        "advanced_options",
    ] {
        assert!(body.get(key).is_some(), "catalog is missing {key}");
    }
    assert_eq!(
        body["providers"].as_array().expect("providers array").len(),
        77
    );
    let (status, _, body) = expect_ok(&fixture, get("/api/meta/providers", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    let providers = body["providers"].as_object().expect("providers object");
    assert_eq!(providers.len(), 77);
    let deepseek = providers.get("deepseek").expect("deepseek metadata");
    assert_eq!(
        deepseek["quota_url"],
        json!("https://api.deepseek.com/user/balance")
    );
    assert_eq!(deepseek["quota_fields"], json!(["balance_infos"]));
    assert_eq!(
        deepseek["models_list_url"],
        json!("https://api.deepseek.com/models")
    );
    assert_eq!(
        deepseek["anthropic_url"],
        json!("https://api.deepseek.com/anthropic/v1/messages")
    );
    for field in ["region_name", "no_list", "responses_url", "gemini_url"] {
        assert!(
            deepseek.get(field).is_some(),
            "deepseek metadata is missing {field}"
        );
    }
    assert_eq!(
        providers.get("openrouter").expect("openrouter metadata")["quota_url"],
        json!("https://openrouter.ai/api/v1/credits")
    );
    assert_eq!(
        providers.get("openai").expect("openai metadata")["quota_url"],
        json!("")
    );
    let (status, _, body) = expect_ok(&fixture, get("/api/meta/system", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["version"], "0.1.0");
    assert_eq!(body["max_active_runs"], 4);
    assert!(body["runs_dir"].is_string());

    let (status, _, body) = expect_ok(&fixture, get("/api/settings", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["default_max_repos"], 100);
    assert_eq!(body["gitee_token_set"], false);
    assert_eq!(body["kingfisher_bin_source"], "unset");
    assert!(body.get("gitee_token_updated_at").is_some());
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::PUT,
            "/api/settings",
            &auth,
            json!({"head_workers": 5, "validation_minimal": false}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["head_workers"], 5);
    assert_eq!(body["validation_minimal"], false);
    let (status, _, _) = expect_ok(
        &fixture,
        write(
            Method::PUT,
            "/api/settings",
            &auth,
            json!({"validation_timeout": 0.5}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let (status, _, body) = expect_ok(&fixture, get("/api/schedule", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mode"], "interval");
    assert_eq!(body["next_run_at"], Value::Null);
    assert!(body.get("last_run").is_some());
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::PUT,
            "/api/schedule",
            &auth,
            json!({
                "enabled": true, "mode": "daily", "interval_minutes": 60,
                "daily_time": "3:5", "scan_mode": "head", "max_repos": 10,
                "since_days": 7, "max_stars": 5, "max_forks": 5, "min_stars": 0,
                "min_forks": 0, "keyword_only": true, "head_workers": 8,
                "history_workers": 4, "fetch_workers": 6,
                "scan_params": {
                    "scan_mode": "full-history", "discovery_mode": "keyword",
                    "max_repos": 12, "since_days": 30, "keyword_only": true
                }
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["daily_time"], "03:05");
    assert!(body["next_run_at"].is_string());
    assert_eq!(body["scan_mode"], "full-history");
    assert_eq!(body["max_repos"], 12);
    assert_eq!(body["scan_params"]["discovery_mode"], "keyword");
    let (status, _, body) = expect_ok(
        &fixture,
        write(Method::POST, "/api/schedule/run-now", &auth, json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert!(body["run"]["id"].is_string());
    assert!(body["schedule"].is_object());

    let (status, _, body) = expect_ok(&fixture, get("/api/revalidation", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["interval_hours"], 24);
    assert_eq!(body["scope"], "valid");
    let (status, _, body) = expect_ok(
        &fixture,
        write(
            Method::PUT,
            "/api/revalidation",
            &auth,
            json!({"enabled": true, "interval_hours": 12, "scope": "all",
                   "budget_per_day": 100, "concurrency": 2, "timeout": 5,
                   "zero_interval_hours": 48}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["interval_hours"], 12);
    assert_eq!(body["scope"], "all");
    assert_eq!(body["last_run_at"], Value::Null);
    assert_eq!(body["last_error"], "");

    let (status, _, body) = expect_ok(&fixture, get("/api/validations", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 1);
    assert_eq!(body["page_size"], 50);
    assert_eq!(body["items"][0]["fingerprint"], "fp-1");
    assert_eq!(body["items"][0]["occurrence_count"], 1);
    assert_eq!(body["items"][0]["quota_summary"], "余额 90 USD");

    let (status, _, body) = expect_ok(&fixture, get("/api/audit", &auth)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["page_size"], 100);
    assert!(body["total"].as_i64().unwrap_or_default() >= 0);

    assert!(
        body["total"].as_i64().unwrap_or_default() >= 1,
        "audit rows were written"
    );
    for item in body["items"].as_array().expect("items") {
        for key in [
            "id",
            "action",
            "target",
            "ip",
            "user_agent",
            "payload",
            "created_at",
        ] {
            assert!(item.get(key).is_some(), "audit row is missing {key}");
        }
    }
}

#[test]
fn the_matrix_covers_45_method_level_endpoints() {
    assert_eq!(endpoint_matrix().len(), 45);
    let paths: std::collections::HashSet<&str> =
        endpoint_matrix().iter().map(|(_, path, _)| *path).collect();
    assert_eq!(
        paths.len(),
        45 - 6,
        "39 paths carry 45 method-level endpoints"
    );
}
