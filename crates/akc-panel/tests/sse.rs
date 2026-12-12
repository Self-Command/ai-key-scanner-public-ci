//! SSE byte contract (Task 5.8) for both streams.
//!
//! The panel stream must start with `event: ready` and then only send
//! data-only frames; the run stream must send `id`/`event`/`data` frames,
//! replay from `?after_id=`, and close for a terminal run.  Heartbeats are
//! exercised with a short configured interval instead of waiting 15 seconds.

use std::pin::Pin;
use std::time::Duration;

use akc_panel::app::{AppState, PanelConfig, StoreSet, build_router};
use akc_panel::memory::MemoryStore;
use akc_panel::store::{NewRun, RunStore, UserRecord};
use axum::Router;
use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, COOKIE, HOST};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::Utc;
use futures::{Stream, StreamExt};
use serde_json::{Value, json};
use tower::ServiceExt;

const HEARTBEAT: Duration = Duration::from_millis(30);
const PASSWORD_HASH: &str = "$argon2id$v=19$m=1024,t=1,p=1$c2FsdA$aGFzaA";

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    router: Router,
    store: MemoryStore,
    user: UserRecord,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = PanelConfig::new(
        dir.path().join("runs"),
        dir.path().join("state"),
        "test-secret-0123456789abcdef0123456789abcdef",
    );
    config.heartbeat = HEARTBEAT;
    let store = MemoryStore::new();
    let user = store.insert_user("admin", PASSWORD_HASH);
    let state = AppState::new(config, StoreSet::memory(store.clone()));
    let router = build_router(state.clone());
    Fixture {
        _dir: dir,
        state,
        router,
        store,
        user,
    }
}

fn session_cookie(fixture: &Fixture) -> String {
    let session = fixture.state.sessions.user_session(&fixture.user);
    format!("panel_session={}", fixture.state.sessions.encode(&session))
}

fn request(method: Method, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(HOST, "testserver")
}

async fn open(
    fixture: &Fixture,
    uri: &str,
) -> (
    StatusCode,
    HeaderMap,
    Pin<Box<dyn Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
) {
    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, uri)
                .header(COOKIE, session_cookie(fixture))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let stream = Box::pin(response.into_body().into_data_stream());
    (status, headers, stream)
}

async fn next_chunk(
    stream: &mut Pin<Box<dyn Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
) -> Option<String> {
    let item = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("a frame arrives");
    item.map(|item| {
        String::from_utf8(item.expect("frame is ok").to_vec()).expect("frames are UTF-8")
    })
}

async fn seed_run(fixture: &Fixture, id: &str, status: &str) {
    let dir = fixture._dir.path().join("runs").join(id);
    std::fs::create_dir_all(dir.join("out")).expect("create out dir");
    fixture
        .store
        .insert_run(&NewRun {
            id: id.to_owned(),
            status: status.to_owned(),
            params: json!({"scan_mode": "head"}),
            run_dir: dir.display().to_string(),
            out_dir: dir.join("out").display().to_string(),
            state_db: dir.join("state.db").display().to_string(),
            created_at: Utc::now(),
        })
        .await
        .expect("insert run");
}

#[tokio::test]
async fn panel_stream_starts_with_the_ready_frame() {
    let fixture = fixture();
    let (status, headers, mut stream) = open(&fixture, "/api/events/stream").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream; charset=utf-8")
    );
    assert_eq!(
        headers
            .get(CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        headers
            .get("x-accel-buffering")
            .and_then(|value| value.to_str().ok()),
        Some("no")
    );
    assert_eq!(
        next_chunk(&mut stream).await.as_deref(),
        Some("event: ready\ndata: {\"status\":\"connected\"}\n\n")
    );
}

#[tokio::test]
async fn panel_stream_sends_only_data_frames_after_ready() {
    let fixture = fixture();
    let (_, _, mut stream) = open(&fixture, "/api/events/stream").await;
    assert!(next_chunk(&mut stream).await.is_some(), "ready frame");

    fixture.state.realtime.publish(
        "run.status",
        json!({"run_id": "run-1", "status": "running"}),
    );
    let frame = next_chunk(&mut stream).await.expect("message frame");
    assert!(frame.starts_with("data: {"), "frame: {frame:?}");
    assert!(!frame.contains("\nevent:"), "no event field: {frame:?}");
    assert!(!frame.contains("\nid:"), "no id field: {frame:?}");
    let payload = frame.trim_start_matches("data: ").trim_end_matches("\n\n");
    let payload: Value = serde_json::from_str(payload).expect("frame is JSON");
    assert_eq!(payload["topic"], "run.status");
    assert_eq!(payload["data"]["status"], "running");
    assert!(payload["ts"].is_number());
}

#[tokio::test]
async fn panel_stream_sends_heartbeats_when_idle() {
    let fixture = fixture();
    let (_, _, mut stream) = open(&fixture, "/api/events/stream").await;
    assert!(next_chunk(&mut stream).await.is_some(), "ready frame");
    assert_eq!(
        next_chunk(&mut stream).await.as_deref(),
        Some(": heartbeat\n\n")
    );
}

#[tokio::test]
async fn panel_stream_requires_a_session() {
    let fixture = fixture();
    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, "/api/events/stream")
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).expect("json")["detail"],
        "authentication required"
    );
}

#[tokio::test]
async fn run_stream_replays_id_event_data_and_closes_when_terminal() {
    let fixture = fixture();
    seed_run(&fixture, "run-1", "completed").await;
    fixture.store.append_event(
        "run-1",
        "pipeline_start",
        json!({"event": "pipeline_start"}),
        Utc::now(),
    );
    fixture.store.append_event(
        "run-1",
        "finding",
        json!({"event": "finding", "provider": "openai"}),
        Utc::now(),
    );

    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, "/api/runs/run-1/events/stream")
                .header(COOKIE, session_cookie(&fixture))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream; charset=utf-8")
    );
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the terminal stream closes");
    let rendered = String::from_utf8(body.to_vec()).expect("frames are UTF-8");
    assert_eq!(
        rendered,
        "id: 1\nevent: pipeline_start\ndata: {\"event\":\"pipeline_start\"}\n\n\
         id: 2\nevent: finding\ndata: {\"event\":\"finding\",\"provider\":\"openai\"}\n\n"
    );
    assert!(!rendered.contains("retry:"));
}

#[tokio::test]
async fn run_stream_replays_after_id() {
    let fixture = fixture();
    seed_run(&fixture, "run-1", "completed").await;
    for event in ["pipeline_start", "repo_discovered", "finding"] {
        fixture
            .store
            .append_event("run-1", event, json!({"event": event}), Utc::now());
    }
    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, "/api/runs/run-1/events/stream?after_id=2")
                .header(COOKIE, session_cookie(&fixture))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let rendered = String::from_utf8(body.to_vec()).expect("UTF-8");
    assert_eq!(
        rendered,
        "id: 3\nevent: finding\ndata: {\"event\":\"finding\"}\n\n"
    );
}

#[tokio::test]
async fn run_stream_heartbeats_while_the_run_is_active() {
    let fixture = fixture();
    seed_run(&fixture, "run-1", "running").await;
    let (status, _, mut stream) = open(&fixture, "/api/runs/run-1/events/stream").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        next_chunk(&mut stream).await.as_deref(),
        Some(": heartbeat\n\n")
    );

    // A live wake-up re-reads the table and sends the new event.
    fixture
        .store
        .append_event("run-1", "finding", json!({"event": "finding"}), Utc::now());
    fixture
        .state
        .realtime
        .publish("run.event", json!({"run_id": "run-1", "event_offset": 1}));
    assert_eq!(
        next_chunk(&mut stream).await.as_deref(),
        Some("id: 1\nevent: finding\ndata: {\"event\":\"finding\"}\n\n")
    );
}

#[tokio::test]
async fn run_stream_rejects_unknown_runs_before_streaming() {
    let fixture = fixture();
    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, "/api/runs/missing/events/stream")
                .header(COOKIE, session_cookie(&fixture))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).expect("json")["detail"],
        "run not found"
    );
}

#[tokio::test]
async fn run_stream_rejects_negative_after_id() {
    let fixture = fixture();
    seed_run(&fixture, "run-1", "completed").await;
    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, "/api/runs/run-1/events/stream?after_id=-1")
                .header(COOKIE, session_cookie(&fixture))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn terminal_run_without_events_closes_immediately() {
    let fixture = fixture();
    seed_run(&fixture, "run-1", "stopped").await;
    let response = fixture
        .router
        .clone()
        .oneshot(
            request(Method::GET, "/api/runs/run-1/events/stream")
                .header(COOKIE, session_cookie(&fixture))
                .body(Body::empty())
                .expect("request"),
        )
        .await
        .expect("router responds");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    assert!(body.is_empty());
}
