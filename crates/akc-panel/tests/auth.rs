//! Auth, CSRF, health and host-guard contract (Task 5.1).
//!
//! Every test runs against the in-memory store and never touches PostgreSQL:
//! the fake user store is a real `MemoryStore` row with a cheap Argon2 hash.

use akc_panel::app::{AppState, PanelConfig, StoreSet, build_router};
use akc_panel::auth::{
    MIN_PASSWORD_LENGTH, PanelSession, hash_password, password_signature, verify_password,
};
use akc_panel::memory::MemoryStore;
use akc_panel::store::UserRecord;
use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::Router;
use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, COOKIE, HOST, SET_COOKIE};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

const PASSWORD: &str = "correct-horse-battery";

/// Argon2 with cheap parameters so the test suite stays fast; verification
/// uses the parameters embedded in the hash, exactly like production.
fn low_cost_hash(password: &str) -> String {
    let params = Params::new(1024, 1, 1, None).expect("argon2 params");
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let salt = SaltString::generate(&mut OsRng);
    argon2
        .hash_password(password.as_bytes(), &salt)
        .expect("hash password")
        .to_string()
}

struct Fixture {
    _dir: tempfile::TempDir,
    state: AppState,
    router: Router,
    store: MemoryStore,
    user: UserRecord,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let config = PanelConfig::new(
        dir.path().join("runs"),
        dir.path().join("state"),
        "test-secret-0123456789abcdef0123456789abcdef",
    );
    let store = MemoryStore::new();
    let user = store.insert_user("admin", &low_cost_hash(PASSWORD));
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

fn json_request(
    method: Method,
    uri: &str,
    cookie: &str,
    csrf: &str,
    payload: Value,
) -> Request<Body> {
    request(method, uri)
        .header(COOKIE, cookie)
        .header("x-csrf-token", csrf)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .expect("request builds")
}

fn cookie_pairs(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .map(str::to_owned)
        .collect()
}

fn session_cookie(state: &AppState, user: &UserRecord) -> String {
    let session = state.sessions.user_session(user);
    format!("panel_session={}", state.sessions.encode(&session))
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
    let cookie = cookie_pairs(&headers);
    assert_eq!(cookie.len(), 2, "csrf issues both cookies");
    (cookie.join("; "), token)
}

#[tokio::test]
async fn health_reports_the_0_3_0_shape() {
    let fixture = fixture();
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/health")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&body);
    assert_eq!(body["version"], "0.1.0");
    assert_eq!(body["status"], "degraded", "no PostgreSQL in this test");
    assert_eq!(body["database_ok"], false);
    assert!(body["disk_free_bytes"].is_u64());
    let checked_at = body["checked_at"].as_str().expect("checked_at");
    assert!(checked_at.ends_with("+00:00"), "0.3.0 health uses +00:00");
    assert!(checked_at.contains('T'));
}

#[tokio::test]
async fn csrf_issues_a_token_and_both_cookies() {
    let fixture = fixture();
    let (status, headers, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/csrf")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let parsed = body_json(&body);
    let token = parsed["csrf_token"].as_str().expect("token");
    assert_eq!(token.len(), 43, "token_urlsafe(32) equivalent");
    let cookies = cookie_pairs(&headers);
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie == &format!("panel_csrf={token}"))
    );
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("panel_session="))
    );
}

#[tokio::test]
async fn me_requires_a_session() {
    let fixture = fixture();
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&body)["detail"], "authentication required");

    let cookie = session_cookie(&fixture.state, &fixture.user);
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, cookie)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&body);
    assert_eq!(body["id"], fixture.user.id);
    assert_eq!(body["username"], "admin");
    assert_eq!(body["last_login_at"], Value::Null);
}

#[tokio::test]
async fn forged_sessions_are_rejected_with_the_0_3_0_details() {
    let fixture = fixture();

    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, "panel_session=forged.token")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&body)["detail"], "authentication required");

    let missing_user = PanelSession {
        user_id: Some(9_999),
        csrf: "csrf".to_owned(),
        auth_sig: Some("sig".to_owned()),
        exp: chrono::Utc::now().timestamp() + 60,
    };
    let token = fixture.state.sessions.encode(&missing_user);
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, format!("panel_session={token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&body)["detail"], "session user no longer exists");

    let stale = PanelSession {
        user_id: Some(fixture.user.id),
        csrf: "csrf".to_owned(),
        auth_sig: Some(password_signature("some-other-hash")),
        exp: chrono::Utc::now().timestamp() + 60,
    };
    let token = fixture.state.sessions.encode(&stale);
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, format!("panel_session={token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(&body)["detail"],
        "credentials changed; please sign in again"
    );
}

#[tokio::test]
async fn login_requires_csrf_and_rejects_bad_credentials() {
    let fixture = fixture();
    let payload = json!({"username": "admin", "password": PASSWORD});

    let (status, _, body) = call(
        &fixture.router,
        request(Method::POST, "/api/auth/login")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(payload.to_string()))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body_json(&body)["detail"], "CSRF token missing or invalid");

    let (cookie, token) = csrf_pair(&fixture).await;
    let bad = json!({"username": "admin", "password": "wrong"});
    let (status, _, body) = call(
        &fixture.router,
        json_request(Method::POST, "/api/auth/login", &cookie, &token, bad),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&body)["detail"], "invalid username or password");
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|entry| entry.action == "login.failed")
    );

    let (status, _, _) = call(
        &fixture.router,
        request(Method::POST, "/api/auth/login")
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(json!({"username": "admin"}).to_string()))
            .expect("request"),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "CSRF is checked before the body"
    );

    let (status, _, body) = call(
        &fixture.router,
        json_request(Method::POST, "/api/auth/login", &cookie, &token, payload),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&body);
    assert_eq!(body["username"], "admin");
    assert!(
        body["csrf_token"]
            .as_str()
            .is_some_and(|token| token.len() == 43)
    );
}

#[tokio::test]
async fn successful_login_rotates_the_session_and_records_last_login() {
    let fixture = fixture();
    let (cookie, token) = csrf_pair(&fixture).await;
    let (status, headers, body) = call(
        &fixture.router,
        json_request(
            Method::POST,
            "/api/auth/login",
            &cookie,
            &token,
            json!({"username": "admin", "password": PASSWORD}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body = body_json(&body);
    let rotated = body["csrf_token"].as_str().expect("rotated csrf");
    assert_ne!(rotated, token);
    let cookies = cookie_pairs(&headers);
    let session = cookies
        .iter()
        .find_map(|cookie| cookie.strip_prefix("panel_session="))
        .expect("session cookie");
    assert_ne!(
        format!("panel_session={session}"),
        cookie.split("; ").next().unwrap()
    );
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie == &format!("panel_csrf={rotated}"))
    );

    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, format!("panel_session={session}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_ne!(body_json(&body)["last_login_at"], Value::Null);
}

#[tokio::test]
async fn login_is_rate_limited_after_five_failures() {
    let fixture = fixture();
    let (cookie, token) = csrf_pair(&fixture).await;
    for _ in 0..5 {
        let (status, _, _) = call(
            &fixture.router,
            json_request(
                Method::POST,
                "/api/auth/login",
                &cookie,
                &token,
                json!({"username": "admin", "password": "wrong"}),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
    let (status, _, body) = call(
        &fixture.router,
        json_request(
            Method::POST,
            "/api/auth/login",
            &cookie,
            &token,
            json!({"username": "admin", "password": PASSWORD}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body_json(&body)["detail"], "too many login attempts");
}

#[tokio::test]
async fn password_change_requires_the_current_password_and_a_long_new_one() {
    let fixture = fixture();
    let cookie = session_cookie(&fixture.state, &fixture.user);
    let (csrf_cookie, token) = csrf_pair(&fixture).await;
    let cookie = format!("{cookie}; {csrf_cookie}");

    let (status, _, body) = call(
        &fixture.router,
        json_request(
            Method::POST,
            "/api/auth/password",
            &cookie,
            &token,
            json!({"current_password": PASSWORD, "new_password": "short"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_json(&body)["detail"][0]["loc"][1], "new_password");

    let (status, _, body) = call(
        &fixture.router,
        json_request(
            Method::POST,
            "/api/auth/password",
            &cookie,
            &token,
            json!({"current_password": "wrong-password", "new_password": "a-perfectly-long-secret"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&body)["detail"], "current password is incorrect");

    let new_password = "a-perfectly-long-secret";
    let (status, headers, body) = call(
        &fixture.router,
        json_request(
            Method::POST,
            "/api/auth/password",
            &cookie,
            &token,
            json!({"current_password": PASSWORD, "new_password": new_password}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body_json(&body),
        json!({"ok": true, "reauth_required": true})
    );
    assert!(
        headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.starts_with("panel_session=;") && value.contains("Max-Age=0"))
    );
    let stored = fixture
        .store
        .user(fixture.user.id)
        .expect("store reads")
        .expect("user exists");
    assert!(verify_password(new_password, &stored.password_hash));
    assert!(
        fixture
            .store
            .audits()
            .iter()
            .any(|entry| entry.action == "password.change")
    );

    // The old session is invalidated by the auth_sig change.
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, session_cookie(&fixture.state, &fixture.user))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_json(&body)["detail"],
        "credentials changed; please sign in again"
    );
}

#[tokio::test]
async fn logout_clears_cookies_for_authenticated_and_anonymous_callers() {
    let fixture = fixture();
    let (csrf_cookie, token) = csrf_pair(&fixture).await;
    let cookie = format!("{csrf_cookie}; panel_session={}", {
        let session = fixture.state.sessions.anonymous();
        fixture.state.sessions.encode(&session)
    });

    let (status, headers, body) = call(
        &fixture.router,
        request(Method::POST, "/api/auth/logout")
            .header(COOKIE, cookie)
            .header("x-csrf-token", &token)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&body), json!({"ok": true}));
    let cleared: Vec<&str> = headers
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    assert!(
        cleared
            .iter()
            .any(|value| value.starts_with("panel_session=;"))
    );
    assert!(
        cleared
            .iter()
            .any(|value| value.starts_with("panel_csrf=;"))
    );
}

#[tokio::test]
async fn host_guard_rejects_unknown_hosts() {
    let fixture = fixture();
    let (status, _, body) = call(
        &fixture.router,
        Request::builder()
            .method(Method::GET)
            .uri("/api/health")
            .header(HOST, "evil.example")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&body)["detail"], "Invalid host header");
}

#[tokio::test]
async fn session_without_a_user_is_anonymous() {
    let fixture = fixture();
    let anonymous = fixture.state.sessions.anonymous();
    let token = fixture.state.sessions.encode(&anonymous);
    let (status, _, body) = call(
        &fixture.router,
        request(Method::GET, "/api/auth/me")
            .header(COOKIE, format!("panel_session={token}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&body)["detail"], "authentication required");
}

#[test]
fn password_length_matches_the_documented_minimum() {
    assert_eq!(MIN_PASSWORD_LENGTH, 12);
    let hash = hash_password("a-perfectly-long-secret").expect("hash");
    assert!(hash.starts_with("$argon2id$"));
}

#[tokio::test]
async fn unknown_route_is_not_masked_as_an_api_error() {
    let fixture = fixture();
    let (status, _, _) = call(
        &fixture.router,
        request(Method::GET, "/api/nope")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
