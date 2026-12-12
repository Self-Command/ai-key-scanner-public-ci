//! Authentication, sessions and CSRF for the panel API (Task 5.1).
//!
//! 0.3.0 keeps a signed cookie session (`panel_session`) and a double-submit
//! CSRF token (`panel_csrf`); passwords are Argon2 PHC hashes in
//! `"user".password_hash`.  The session carries an `auth_sig` — the SHA-256 of
//! the stored hash — so a password change invalidates every issued cookie
//! (`DESIGN.md` 10, D14).
//!
//! This module owns the cookie codec ([`SessionManager`]), the per-IP login
//! throttle ([`LoginRateLimiter`]) and the five `/api/auth/*` handlers.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::header::COOKIE;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::app::{ApiError, ApiJson, ApiResult, AppState, ClientContext, iso_utc, json_response};
use crate::store::UserRecord;

/// Smallest accepted `new_password` (`PasswordChangeRequest`, 0.3.0 `min_length=12`).
pub const MIN_PASSWORD_LENGTH: usize = 12;

type HmacSha256 = Hmac<Sha256>;

/// Argon2 PHC hash of `password`.
///
/// # Errors
///
/// Returns the `password_hash` error when hashing fails (invalid salt source).
pub fn hash_password(password: &str) -> Result<String, argon2::password_hash::Error> {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
}

/// Whether `password` matches the Argon2 PHC string `password_hash`.
///
/// Invalid hashes verify as `false`, like 0.3.0's `verify_password`.
#[must_use]
pub fn verify_password(password: &str, password_hash: &str) -> bool {
    PasswordHash::new(password_hash).is_ok_and(|parsed| {
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
}

/// `auth_sig` of a password hash: SHA-256 hex of the stored PHC string.
///
/// The session stores this value, never the hash itself; any password change
/// produces a different signature and invalidates outstanding sessions.
#[must_use]
pub fn password_signature(password_hash: &str) -> String {
    use std::fmt::Write as _;

    let digest = Sha256::digest(password_hash.as_bytes());
    let mut signature = String::with_capacity(64);
    for byte in digest {
        let _ = write!(signature, "{byte:02x}");
    }
    signature
}

/// A fresh CSRF token: 32 random bytes, base64url without padding
/// (Python's `secrets.token_urlsafe(32)`).
#[must_use]
pub fn new_csrf_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// `byte_count` random bytes as lowercase hex.
///
/// Used for run identifiers: a uuid4 rendered as 32 hex characters.
#[must_use]
pub fn random_hex(byte_count: usize) -> String {
    use std::fmt::Write as _;

    let mut bytes = vec![0u8; byte_count];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(byte_count * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Read one cookie value from the request headers.
#[must_use]
pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    for header in headers.get_all(COOKIE) {
        let Ok(raw) = header.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            let pair = pair.trim();
            if let Some((key, value)) = pair.split_once('=')
                && key.trim() == name
            {
                return Some(value.trim().to_owned());
            }
        }
    }
    None
}

/// Constant-time byte comparison for secrets (`secrets.compare_digest`).
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

/// The signed payload of `panel_session`.
///
/// `user_id = None` is the anonymous session that `/api/auth/csrf` creates;
/// `auth_sig` is [`password_signature`] for authenticated sessions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PanelSession {
    /// Authenticated user id.
    pub user_id: Option<i64>,
    /// CSRF token mirrored in the `panel_csrf` cookie.
    pub csrf: String,
    /// SHA-256 of `"user".password_hash` when authenticated.
    pub auth_sig: Option<String>,
    /// Unix expiry in seconds.
    pub exp: i64,
}

/// Signs, verifies and renders the two panel cookies.
#[derive(Clone)]
pub struct SessionManager {
    key: Vec<u8>,
    session_cookie: String,
    csrf_cookie: String,
    secure: bool,
    ttl: Duration,
}

impl SessionManager {
    /// Create a codec from the deployment configuration.
    #[must_use]
    pub fn new(
        secret: &str,
        session_cookie: impl Into<String>,
        csrf_cookie: impl Into<String>,
        secure: bool,
        ttl: Duration,
    ) -> Self {
        Self {
            key: secret.as_bytes().to_vec(),
            session_cookie: session_cookie.into(),
            csrf_cookie: csrf_cookie.into(),
            secure,
            ttl,
        }
    }

    /// Name of the session cookie.
    #[must_use]
    pub fn session_cookie_name(&self) -> &str {
        &self.session_cookie
    }

    /// Name of the CSRF cookie.
    #[must_use]
    pub fn csrf_cookie_name(&self) -> &str {
        &self.csrf_cookie
    }

    fn expiry(&self) -> i64 {
        let ttl = i64::try_from(self.ttl.as_secs()).unwrap_or(i64::MAX);
        Utc::now().timestamp().saturating_add(ttl)
    }

    /// A fresh anonymous session with a new CSRF token.
    #[must_use]
    pub fn anonymous(&self) -> PanelSession {
        PanelSession {
            user_id: None,
            csrf: new_csrf_token(),
            auth_sig: None,
            exp: self.expiry(),
        }
    }

    /// A fresh authenticated session for `user` with a new CSRF token.
    #[must_use]
    pub fn user_session(&self, user: &UserRecord) -> PanelSession {
        PanelSession {
            user_id: Some(user.id),
            csrf: new_csrf_token(),
            auth_sig: Some(password_signature(&user.password_hash)),
            exp: self.expiry(),
        }
    }

    /// Encode and sign `session` as `base64url(payload).base64url(HMAC)`.
    #[must_use]
    pub fn encode(&self, session: &PanelSession) -> String {
        let payload = serde_json::to_vec(session).expect("panel session serializes");
        let payload = URL_SAFE_NO_PAD.encode(payload);
        let signature = self.sign(payload.as_bytes());
        format!("{payload}.{}", URL_SAFE_NO_PAD.encode(signature))
    }

    /// Verify and decode a session cookie; expired or forged tokens are `None`.
    #[must_use]
    pub fn decode(&self, token: &str) -> Option<PanelSession> {
        let (payload, signature) = token.split_once('.')?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        let mut mac = HmacSha256::new_from_slice(&self.key).ok()?;
        mac.update(payload.as_bytes());
        mac.verify_slice(&signature).ok()?;
        let payload = URL_SAFE_NO_PAD.decode(payload).ok()?;
        let session: PanelSession = serde_json::from_slice(&payload).ok()?;
        if session.exp <= Utc::now().timestamp() {
            return None;
        }
        Some(session)
    }

    fn sign(&self, payload: &[u8]) -> Vec<u8> {
        let mut mac =
            HmacSha256::new_from_slice(&self.key).expect("HMAC accepts keys of any length");
        mac.update(payload);
        mac.finalize().into_bytes().to_vec()
    }

    fn max_age(&self) -> u64 {
        self.ttl.as_secs()
    }

    /// `Set-Cookie` value for the session cookie.
    #[must_use]
    pub fn session_cookie_header(&self, token: &str) -> String {
        cookie_header(
            &self.session_cookie,
            token,
            self.max_age(),
            true,
            self.secure,
        )
    }

    /// `Set-Cookie` value for the CSRF cookie (readable by JavaScript).
    #[must_use]
    pub fn csrf_cookie_header(&self, token: &str) -> String {
        cookie_header(&self.csrf_cookie, token, self.max_age(), false, self.secure)
    }

    /// `Set-Cookie` value that expires the session cookie.
    #[must_use]
    pub fn clear_session_cookie(&self) -> String {
        cookie_header(&self.session_cookie, "", 0, true, self.secure)
    }

    /// `Set-Cookie` value that expires the CSRF cookie.
    #[must_use]
    pub fn clear_csrf_cookie(&self) -> String {
        cookie_header(&self.csrf_cookie, "", 0, false, self.secure)
    }
}

fn cookie_header(name: &str, value: &str, max_age: u64, http_only: bool, secure: bool) -> String {
    let mut header = format!("{name}={value}; Path=/; Max-Age={max_age}; SameSite=Lax");
    if http_only {
        header.push_str("; HttpOnly");
    }
    if secure {
        header.push_str("; Secure");
    }
    header
}

/// Per-key login throttle: at most `limit` failures inside `window`.
#[derive(Debug)]
pub struct LoginRateLimiter {
    limit: usize,
    window: Duration,
    attempts: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl LoginRateLimiter {
    /// Create a limiter; `limit` is clamped to at least one attempt.
    #[must_use]
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit: limit.max(1),
            window,
            attempts: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, VecDeque<Instant>>> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn prune(entry: &mut VecDeque<Instant>, window: Duration, now: Instant) {
        while entry
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= window)
        {
            entry.pop_front();
        }
    }

    /// Whether `key` may attempt a login now.
    #[must_use]
    pub fn check(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut attempts = self.lock();
        let entry = attempts.entry(key.to_owned()).or_default();
        Self::prune(entry, self.window, now);
        entry.len() < self.limit
    }

    /// Record one failed attempt for `key`.
    pub fn fail(&self, key: &str) {
        let now = Instant::now();
        let mut attempts = self.lock();
        let entry = attempts.entry(key.to_owned()).or_default();
        Self::prune(entry, self.window, now);
        entry.push_back(now);
    }

    /// Forget every attempt for `key` (called after a successful login).
    pub fn clear(&self, key: &str) {
        self.lock().remove(key);
    }
}

/// The authenticated caller of a protected endpoint.
#[derive(Debug, Clone)]
pub struct CurrentUser {
    /// The `"user"` row the session points at.
    pub user: UserRecord,
    /// CSRF token carried by the session, exposed for later write checks.
    pub csrf_token: String,
}

impl FromRequestParts<AppState> for CurrentUser {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let token = cookie_value(&parts.headers, state.sessions.session_cookie_name())
            .ok_or_else(|| ApiError::unauthorized("authentication required"))?;
        let session = state
            .sessions
            .decode(&token)
            .ok_or_else(|| ApiError::unauthorized("authentication required"))?;
        let user_id = session
            .user_id
            .ok_or_else(|| ApiError::unauthorized("authentication required"))?;
        let user = state
            .auth_store
            .user_by_id(user_id)
            .await
            .map_err(|error| ApiError::from_store(&error, "auth.user_by_id"))?
            .ok_or_else(|| ApiError::unauthorized("session user no longer exists"))?;
        let expected = session.auth_sig.unwrap_or_default();
        if expected.is_empty()
            || !constant_time_eq(
                expected.as_bytes(),
                password_signature(&user.password_hash).as_bytes(),
            )
        {
            return Err(ApiError::unauthorized(
                "credentials changed; please sign in again",
            ));
        }
        Ok(Self {
            user,
            csrf_token: session.csrf,
        })
    }
}

/// `LoginRequest` body of `POST /api/auth/login`.
#[derive(Debug, Clone, Deserialize)]
pub struct LoginRequest {
    /// Login name.
    pub username: String,
    /// Cleartext password, verified against the Argon2 PHC hash.
    pub password: String,
}

/// `PasswordChangeRequest` body of `POST /api/auth/password`.
#[derive(Debug, Clone, Deserialize)]
pub struct PasswordChangeRequest {
    /// Current password, re-verified before the change.
    pub current_password: String,
    /// New password, at least [`MIN_PASSWORD_LENGTH`] characters.
    pub new_password: String,
}

/// `GET /api/auth/csrf`: issue the CSRF token and both cookies.
pub async fn csrf(State(state): State<AppState>, headers: HeaderMap) -> Response {
    // 0.3.0 keeps the existing session when issuing a CSRF token; only an
    // unauthenticated request gets a fresh anonymous session. Replacing the
    // session unconditionally would silently log the user out after login.
    let mut session = cookie_value(&headers, state.sessions.session_cookie_name())
        .and_then(|token| state.sessions.decode(&token))
        .unwrap_or_else(|| state.sessions.anonymous());
    if session.csrf.is_empty() {
        session.csrf = new_csrf_token();
    }
    let token = state.sessions.encode(&session);
    json_response(
        StatusCode::OK,
        vec![
            state.sessions.session_cookie_header(&token),
            state.sessions.csrf_cookie_header(&session.csrf),
        ],
        json!({"csrf_token": session.csrf}),
    )
}

/// `GET /api/auth/me`: the signed-in user.
pub async fn me(user: CurrentUser) -> Json<Value> {
    Json(json!({
        "id": user.user.id,
        "username": user.user.username,
        "last_login_at": user.user.last_login_at.map(iso_utc),
    }))
}

/// `POST /api/auth/login`.
///
/// # Errors
///
/// Returns `401` for bad credentials, `429` after five failures inside the
/// window, and `500` when the store fails.
pub async fn login(
    State(state): State<AppState>,
    context: ClientContext,
    ApiJson(payload): ApiJson<LoginRequest>,
) -> ApiResult<Response> {
    let rate_key = if context.ip.is_empty() {
        "unknown".to_owned()
    } else {
        context.ip.clone()
    };
    if !state.limiter.check(&rate_key) {
        return Err(ApiError::too_many("too many login attempts"));
    }

    let user = state
        .auth_store
        .user_by_username(&payload.username)
        .await
        .map_err(|error| ApiError::from_store(&error, "auth.user_by_username"))?;
    let verified = user
        .as_ref()
        .is_some_and(|user| verify_password(&payload.password, &user.password_hash));
    let Some(user) = user.filter(|_| verified) else {
        state.limiter.fail(&rate_key);
        state
            .audit("login.failed", &payload.username, &context, json!({}))
            .await;
        return Err(ApiError::unauthorized("invalid username or password"));
    };

    state.limiter.clear(&rate_key);
    state
        .auth_store
        .touch_login(user.id, Utc::now())
        .await
        .map_err(|error| ApiError::from_store(&error, "auth.touch_login"))?;
    state
        .audit("login", &user.username, &context, json!({}))
        .await;

    let session = state.sessions.user_session(&user);
    let token = state.sessions.encode(&session);
    let body = json!({
        "id": user.id,
        "username": user.username,
        "csrf_token": session.csrf,
    });
    Ok(json_response(
        StatusCode::OK,
        vec![
            state.sessions.session_cookie_header(&token),
            state.sessions.csrf_cookie_header(&session.csrf),
        ],
        body,
    ))
}

/// `POST /api/auth/logout`: clear both cookies; anonymous callers also get 200.
pub async fn logout(
    State(state): State<AppState>,
    context: ClientContext,
    headers: HeaderMap,
) -> Response {
    let user_id = cookie_value(&headers, state.sessions.session_cookie_name())
        .and_then(|token| state.sessions.decode(&token))
        .and_then(|session| session.user_id);
    if let Some(user_id) = user_id
        && let Ok(Some(user)) = state.auth_store.user_by_id(user_id).await
    {
        state
            .audit("logout", &user.username, &context, json!({}))
            .await;
    }
    json_response(
        StatusCode::OK,
        vec![
            state.sessions.clear_session_cookie(),
            state.sessions.clear_csrf_cookie(),
        ],
        json!({"ok": true}),
    )
}

/// `POST /api/auth/password`.
///
/// # Errors
///
/// `422` for a short `new_password`, `400` for a wrong current password, `401`
/// without a session, `500` when the store fails.
pub async fn change_password(
    State(state): State<AppState>,
    context: ClientContext,
    user: CurrentUser,
    ApiJson(payload): ApiJson<PasswordChangeRequest>,
) -> ApiResult<Response> {
    if payload.new_password.chars().count() < MIN_PASSWORD_LENGTH {
        return Err(ApiError::validation_field(
            "new_password",
            "String should have at least 12 characters",
        ));
    }
    if !verify_password(&payload.current_password, &user.user.password_hash) {
        return Err(ApiError::bad_request("current password is incorrect"));
    }
    let password_hash = hash_password(&payload.new_password).map_err(|error| {
        tracing::error!(%error, "failed to hash the new password");
        ApiError::internal()
    })?;
    state
        .auth_store
        .set_password_hash(user.user.id, &password_hash)
        .await
        .map_err(|error| ApiError::from_store(&error, "auth.set_password_hash"))?;
    state
        .audit("password.change", &user.user.username, &context, json!({}))
        .await;
    Ok(json_response(
        StatusCode::OK,
        vec![state.sessions.clear_session_cookie()],
        json!({"ok": true, "reauth_required": true}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use serde_json::json;

    fn manager() -> SessionManager {
        SessionManager::new(
            "0123456789abcdef0123456789abcdef",
            "panel_session",
            "panel_csrf",
            false,
            Duration::from_secs(60),
        )
    }

    #[test]
    fn session_round_trip_and_tamper_detection() {
        let manager = manager();
        let user = UserRecord {
            id: 7,
            username: "admin".to_owned(),
            password_hash: "$argon2id$v=19$m=1,t=1,p=1$c2FsdA$aGFzaA".to_owned(),
            last_login_at: None,
        };
        let session = manager.user_session(&user);
        let token = manager.encode(&session);
        assert_eq!(manager.decode(&token), Some(session.clone()));
        assert!(manager.decode("not-a-token").is_none());
        assert!(manager.decode(&format!("{token}tampered")).is_none());

        let mut forged = session.clone();
        forged.user_id = Some(1);
        let forged_payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&forged).expect("session serializes"));
        let signature = token.split_once('.').expect("token has a signature").1;
        assert!(
            manager
                .decode(&format!("{forged_payload}.{signature}"))
                .is_none(),
            "a re-signed payload must not verify"
        );
    }

    #[test]
    fn expired_sessions_are_rejected() {
        let manager = manager();
        let mut session = manager.anonymous();
        session.exp = Utc::now().timestamp() - 1;
        let token = manager.encode(&session);
        assert!(manager.decode(&token).is_none());
    }

    #[test]
    fn password_signature_tracks_the_hash() {
        let first = password_signature("$argon2id$hash-a");
        let second = password_signature("$argon2id$hash-b");
        assert_eq!(first.len(), 64);
        assert_ne!(first, second);
        assert_eq!(first, password_signature("$argon2id$hash-a"));
    }

    #[test]
    fn cookie_headers_match_the_0_3_0_attributes() {
        let manager = manager();
        let session = manager.session_cookie_header("token");
        assert_eq!(
            session,
            "panel_session=token; Path=/; Max-Age=60; SameSite=Lax; HttpOnly"
        );
        assert_eq!(
            manager.csrf_cookie_header("csrf"),
            "panel_csrf=csrf; Path=/; Max-Age=60; SameSite=Lax"
        );
        assert_eq!(
            manager.clear_session_cookie(),
            "panel_session=; Path=/; Max-Age=0; SameSite=Lax; HttpOnly"
        );
    }

    #[test]
    fn cookies_are_parsed_from_all_headers() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, HeaderValue::from_static("a=1; panel_csrf=abc"));
        headers.append(COOKIE, HeaderValue::from_static("panel_session=xyz"));
        assert_eq!(cookie_value(&headers, "panel_csrf").as_deref(), Some("abc"));
        assert_eq!(
            cookie_value(&headers, "panel_session").as_deref(),
            Some("xyz")
        );
        assert_eq!(cookie_value(&headers, "missing"), None);
    }

    #[test]
    fn rate_limiter_counts_failures_inside_the_window() {
        let limiter = LoginRateLimiter::new(2, Duration::from_secs(60));
        assert!(limiter.check("ip"));
        limiter.fail("ip");
        limiter.fail("ip");
        assert!(!limiter.check("ip"));
        assert!(limiter.check("other-ip"));
        limiter.clear("ip");
        assert!(limiter.check("ip"));
    }

    #[test]
    fn passwords_hash_and_verify_with_argon2() {
        let hash = hash_password("correct horse battery staple").expect("hash");
        assert!(hash.starts_with("$argon2"));
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("wrong", &hash));
        assert!(!verify_password("anything", "not-a-phc-hash"));
    }

    #[test]
    fn json_bodies_reject_with_the_expected_detail_shape() {
        let error = ApiError::validation_field("scan_mode", "bad");
        let body = json!({"detail": error.detail});
        assert_eq!(body["detail"][0]["loc"][1], "scan_mode");
        assert_eq!(body["detail"][0]["type"], "value_error");
    }
}
