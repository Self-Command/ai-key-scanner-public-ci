//! Route-level verification evidence persistence (Task 4.4).
//!
//! `akc-verify` owns the pure evidence rules: the strength ladder
//! ([`evidence_strength`]), the cache identity ([`evidence_cache_key`]) and the
//! route identity ([`route_key`]).  This module only persists their result:
//!
//! * [`persist_route_evidence`] is the single write path.  It UPSERTs
//!   `verificationevidence`, creates the `credentialroute` row when it is
//!   missing, and (when the caller supplies a [`ValidationScope`]) UPSERTs the
//!   per-finding `validationrecord`;
//! * [`reusable_evidence`] reads that cache back, enforcing the reusable floor
//!   of [`MIN_REUSABLE_STRENGTH`] (= `REJECTED`).
//!
//! # Semantics
//!
//! * One short transaction per cache key.  The original Python baseline held a
//!   process-wide `threading.Lock` around the whole write; the Rust port relies
//!   on the unique `verificationevidence.cache_key` constraint and
//!   `INSERT ... ON CONFLICT (cache_key) DO UPDATE` instead, so concurrent
//!   workers only contend on the same piece of evidence.
//! * The strongest evidence wins.  The `ON CONFLICT` update carries a strength
//!   guard, so a late weaker result (for example a timeout after a successful
//!   model probe) can never downgrade `AUTH_VALID + CAPABILITY_OK`.  The guard
//!   is the SQL mirror of [`stored_evidence_strength`], which itself calls the
//!   `akc-verify` ladder; a PostgreSQL test compares the two.
//! * No raw key ever reaches this module.  A credential is identified by its
//!   `(family, fingerprint)` pair, and the only thing persisted about `options`
//!   is the canonical options fingerprint, never a header value.
//!
//! The migration and the 0.3.0 SQLite import are owned by other tasks; this
//! module assumes the schema from `migrations/0001_init.sql` is present.

use akc_verify::state::public_status_for;
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Postgres, Row, Transaction};
use thiserror::Error;
use tracing::debug;

pub use akc_verify::catalog::{Protocol, RouteOrigin, RouteSpec};
pub use akc_verify::evidence::{
    ADAPTER_VERSION, EVIDENCE_CAPABILITY_PROVEN, EVIDENCE_LADDER, EVIDENCE_NONE, EVIDENCE_REJECTED,
    EVIDENCE_UNREACHED, EVIDENCE_VALID, EVIDENCE_VERSION, EvidenceFacts, MIN_REUSABLE_STRENGTH,
    evidence_cache_key, evidence_strength, is_reusable_strength, options_fingerprint, route_key,
};
pub use akc_verify::state::{
    AuthStatus, CapabilityStatus, ProbeOutcome, PublicStatus, QuotaStatus, RouteEvidence,
};

/// How long one piece of evidence stays reusable.
///
/// The baseline sets `expires_at = now + 24h` on every persisted row.
pub const EVIDENCE_TTL_HOURS: i64 = 24;

/// Columns read back from `verificationevidence`; kept in one place so the
/// UPSERT's `RETURNING` list and the reuse `SELECT` cannot drift apart.
const EVIDENCE_COLUMNS: &str = "id, credential_id, route_id, cache_key, options_fingerprint, \
     adapter_version, evidence_version, method, endpoint, http_status, latency_ms, auth_status, \
     capability_status, quota_status, quota_limit, quota_used, quota_remaining, quota_kind, \
     quota_raw, attempts_json, response_preview_redacted, error_redacted, checked_at, expires_at";

/// SQL mirror of [`stored_evidence_strength`].
///
/// The guard compares the incoming strength parameter against the strength of
/// the row already stored for the cache key.  It must stay byte-for-byte
/// equivalent to the Rust function; `postgres_strength_guard_matches_rust_ladder`
/// checks the ladder on a live database.
const STORED_STRENGTH_SQL: &str = "\
CASE \
    WHEN lower(btrim(ev.auth_status)) = 'auth_valid' \
         AND lower(btrim(ev.capability_status)) = 'capability_ok' THEN 4 \
    WHEN lower(btrim(ev.auth_status)) = 'auth_valid' THEN 3 \
    WHEN lower(btrim(ev.auth_status)) IN ('auth_invalid', 'auth_forbidden') \
         AND ev.http_status > 0 \
         AND lower(btrim(ev.method)) NOT IN ('quota', 'manual_quota', 'account_probe') \
         AND lower(btrim(ev.method)) NOT IN ('', 'none') THEN 2 \
    WHEN lower(btrim(ev.auth_status)) IN ('auth_invalid', 'auth_forbidden') THEN 1 \
    ELSE 0 \
END";

/// The identity of a stored credential.
///
/// Only `family` and `fingerprint` participate in the cache key; `id` is the
/// `credential.id` foreign key.  The raw key is deliberately absent.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Credential {
    /// `credential.id`.
    pub id: i64,
    /// Canonical provider family (`credential.family`).
    pub family: String,
    /// Stable key fingerprint (`credential.fingerprint`).
    pub fingerprint: String,
}

impl Credential {
    /// Build a credential reference from its database identity.
    #[must_use]
    pub fn new(id: i64, family: impl Into<String>, fingerprint: impl Into<String>) -> Self {
        Self {
            id,
            family: family.into(),
            fingerprint: fingerprint.into(),
        }
    }
}

/// Upsert the credential identity and return its database id.
pub(crate) async fn upsert_credential(
    connection: &mut PgConnection,
    family: &str,
    fingerprint: &str,
    key_type: &str,
    provider: &str,
    raw_key_encrypted: Option<&str>,
) -> Result<Credential, sqlx::Error> {
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO credential (family, fingerprint, key_type, detected_provider, raw_key_encrypted)
         VALUES ($1, $2, $3, $4, COALESCE($5, ''))
         ON CONFLICT (family, fingerprint) DO UPDATE
             SET last_seen_at = now(),
                 detected_provider = EXCLUDED.detected_provider,
                 raw_key_encrypted = CASE
                     WHEN credential.raw_key_encrypted = ''
                          AND EXCLUDED.raw_key_encrypted <> ''
                     THEN EXCLUDED.raw_key_encrypted
                     ELSE credential.raw_key_encrypted
                 END
         RETURNING id",
    )
    .bind(family)
    .bind(fingerprint)
    .bind(key_type)
    .bind(provider)
    .bind(raw_key_encrypted)
    .fetch_one(&mut *connection)
    .await?;
    Ok(Credential::new(id, family, fingerprint))
}

/// Finding/run context for the per-finding `validationrecord` row.
///
/// The record's unique key is `(run_id, finding_id)`, so `finding_id` is
/// required; evidence whose caller has no finding can still be persisted by
/// leaving [`RouteEvidenceRecord::validation`] as `None`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ValidationScope {
    /// `scanrun.id` owning the finding.
    pub run_id: String,
    /// `finding.id` that was validated.
    pub finding_id: i64,
    /// Provider string shown to the panel (`finding.provider`).
    pub provider: String,
}

impl ValidationScope {
    /// Build a validation scope.
    #[must_use]
    pub fn new(run_id: impl Into<String>, finding_id: i64, provider: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            finding_id,
            provider: provider.into(),
        }
    }
}

/// One route probe result, ready for persistence.
///
/// This is [`RouteEvidence`] (the three axes, attempts and the unprobed-route
/// count) plus the fields kept only on `verificationevidence`: the probe method
/// that decides whether a rejection is reusable, the endpoint, the latency and
/// the quota display strings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RouteEvidenceRecord {
    /// The pure three-axis evidence produced by `akc-verify`.
    pub route: RouteEvidence,
    /// Probe method (`models`, `manual_models`, `minimal_request`, `quota`, ...).
    ///
    /// A rejection is reusable only when a model probe produced it
    /// (`http_status > 0` and a method outside the quota/no-probe sets), so
    /// callers must not leave this empty for a real HTTP probe.
    pub method: String,
    /// Endpoint that produced the evidence (already redacted by the caller).
    pub endpoint: String,
    /// HTTP status of the decisive attempt; `0` means no response arrived.
    pub http_status: u16,
    /// Probe latency in milliseconds.
    pub latency_ms: i32,
    /// Quota limit, as a display string.
    pub quota_limit: String,
    /// Quota used, as a display string.
    pub quota_used: String,
    /// Quota remaining, as a display string.
    pub quota_remaining: String,
    /// Quota kind (`tokens`, `requests`, ...).
    pub quota_kind: String,
    /// Provider quota payload, already redacted by the caller.
    pub quota_raw: String,
    /// Redacted response preview.
    pub response_preview: String,
    /// Redacted error text.
    pub error: String,
    /// When the probe ran; defaults to "now" on persist.
    pub checked_at: Option<DateTime<Utc>>,
    /// Optional per-finding validation context.
    pub validation: Option<ValidationScope>,
}

impl RouteEvidenceRecord {
    /// Build a record around one route evidence value.
    #[must_use]
    pub fn new(method: impl Into<String>, route: RouteEvidence) -> Self {
        Self {
            method: method.into(),
            route,
            ..Self::default()
        }
    }

    /// Set the endpoint.
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Set the decisive HTTP status.
    #[must_use]
    pub fn with_http_status(mut self, http_status: u16) -> Self {
        self.http_status = http_status;
        self
    }

    /// Attach the per-finding validation context.
    #[must_use]
    pub fn with_validation(mut self, validation: ValidationScope) -> Self {
        self.validation = Some(validation);
        self
    }

    /// Set the probe timestamp.
    #[must_use]
    pub fn with_checked_at(mut self, checked_at: DateTime<Utc>) -> Self {
        self.checked_at = Some(checked_at);
        self
    }
}

/// A `verificationevidence` row, read back from PostgreSQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvidence {
    /// `verificationevidence.id`.
    pub id: i64,
    /// Owning credential.
    pub credential_id: i64,
    /// Owning route.
    pub route_id: i64,
    /// Evidence cache key (includes family, fingerprint, route and versions).
    pub cache_key: String,
    /// Fingerprint of the canonical options object.
    pub options_fingerprint: String,
    /// Adapter schema version the evidence was produced with.
    pub adapter_version: String,
    /// Evidence rule version the evidence was produced with.
    pub evidence_version: String,
    /// Probe method.
    pub method: String,
    /// Probe endpoint.
    pub endpoint: String,
    /// Decisive HTTP status.
    pub http_status: u16,
    /// Probe latency.
    pub latency_ms: i32,
    /// `AUTH_*` string.
    pub auth_status: String,
    /// `CAPABILITY_*` string.
    pub capability_status: String,
    /// `QUOTA_*` string.
    pub quota_status: String,
    /// Quota limit display string.
    pub quota_limit: String,
    /// Quota used display string.
    pub quota_used: String,
    /// Quota remaining display string.
    pub quota_remaining: String,
    /// Quota kind.
    pub quota_kind: String,
    /// Redacted provider quota payload.
    pub quota_raw: String,
    /// Probe attempts.
    pub attempts: Vec<ProbeOutcome>,
    /// Redacted response preview.
    pub response_preview_redacted: String,
    /// Redacted error text.
    pub error_redacted: String,
    /// When the probe ran.
    pub checked_at: Option<DateTime<Utc>>,
    /// When the evidence stops being reusable.
    pub expires_at: Option<DateTime<Utc>>,
}

/// The public projection returned by [`persist_route_evidence`] and
/// [`reusable_evidence`].
///
/// It mirrors the baseline `evidence_result()` dictionary: the projected public
/// status, the probe metadata and the attempts.  `strength` and `cache_key` are
/// additive so callers can reason about the cache without parsing SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceResult {
    /// Public status: `VALID`, `VALID_NO_QUOTA`, `INVALID` or `PENDING`.
    pub status: PublicStatus,
    /// Strength of this evidence on the `akc-verify` ladder.
    pub strength: u8,
    /// Evidence cache key.
    pub cache_key: String,
    /// Probe method.
    pub method: String,
    /// Decisive HTTP status.
    pub http_status: u16,
    /// Probe endpoint.
    pub endpoint: String,
    /// Probe latency in milliseconds.
    pub latency_ms: i32,
    /// Canonical quota status.
    pub quota_status: QuotaStatus,
    /// Quota limit display string.
    pub quota_limit: String,
    /// Quota used display string.
    pub quota_used: String,
    /// Quota remaining display string.
    pub quota_remaining: String,
    /// Quota kind.
    pub quota_kind: String,
    /// Redacted provider quota payload.
    pub quota_raw: String,
    /// Probe attempts.
    pub attempts: Vec<ProbeOutcome>,
    /// Redacted error text.
    pub error: String,
    /// When the probe ran.
    pub checked_at: Option<DateTime<Utc>>,
}

/// Errors returned by the evidence write/read path.
#[derive(Debug, Error)]
pub enum EvidenceError {
    /// PostgreSQL rejected a statement or the connection failed.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

/// Strength of a stored `verificationevidence` row.
///
/// `verificationevidence` has no `status` column, so the status the ladder sees
/// is derived from the authentication axis (`AUTH_VALID` -> `VALID`,
/// `AUTH_INVALID`/`AUTH_FORBIDDEN` -> `INVALID`).  This yields exactly:
///
/// | stored row | strength |
/// |---|---|
/// | `AUTH_VALID` + `CAPABILITY_OK` | [`EVIDENCE_CAPABILITY_PROVEN`] |
/// | `AUTH_VALID` | [`EVIDENCE_VALID`] |
/// | `AUTH_INVALID`/`AUTH_FORBIDDEN`, real model-probe HTTP status | [`EVIDENCE_REJECTED`] |
/// | `AUTH_INVALID`/`AUTH_FORBIDDEN`, network/quota/no-probe | [`EVIDENCE_UNREACHED`] |
/// | anything else | [`EVIDENCE_NONE`] |
///
/// The last check delegates to [`evidence_strength`], the single ordering
/// authority shared with `akc-verify`.
#[must_use]
pub fn stored_evidence_strength(
    auth_status: &str,
    capability_status: &str,
    method: &str,
    http_status: u16,
) -> u8 {
    let auth = auth_status.trim();
    let status = if auth.eq_ignore_ascii_case(AuthStatus::Valid.as_str()) {
        PublicStatus::Valid.as_str()
    } else if auth.eq_ignore_ascii_case(AuthStatus::Invalid.as_str())
        || auth.eq_ignore_ascii_case(AuthStatus::Forbidden.as_str())
    {
        PublicStatus::Invalid.as_str()
    } else {
        ""
    };
    evidence_strength(&EvidenceFacts::new(
        status,
        auth_status,
        capability_status,
        method,
        http_status,
    ))
}

/// Cache key for a credential/route/options triple.
///
/// Equivalent to calling [`route_key`] and then [`evidence_cache_key`]; it
/// exists so callers cannot accidentally omit one of the two derivations.
#[must_use]
pub fn cache_key_for(
    credential: &Credential,
    route: &RouteSpec,
    options: Option<&Value>,
) -> String {
    let route_key = route_key(&credential.family, &credential.fingerprint, route);
    evidence_cache_key(
        &credential.family,
        &credential.fingerprint,
        &route_key,
        options,
    )
}

/// Persist one route probe result and return its public projection.
///
/// The write is a single short transaction per cache key:
///
/// 1. ensure the `credentialroute` row exists (no update, no global lock);
/// 2. UPSERT `verificationevidence` on `cache_key`, keeping the strongest
///    evidence (a weaker late result never downgrades a stronger stored one);
/// 3. when `evidence.validation` is set, UPSERT `validationrecord` on
///    `(run_id, finding_id)`, recording the attempt that was just made.
///
/// The returned projection describes the winning cache row, which can be
/// stronger than the attempt just written to `validationrecord`.
///
/// No raw key is accepted or logged: credentials are identified by
/// `(family, fingerprint)`, and `options` is stored only as its canonical
/// fingerprint.
///
/// # Errors
///
/// Returns [`EvidenceError::Database`] if any statement or the transaction
/// fails; the transaction is rolled back in that case.
pub async fn persist_route_evidence(
    pool: &PgPool,
    credential: &Credential,
    route: &RouteSpec,
    evidence: &RouteEvidenceRecord,
    options: Option<&Value>,
) -> Result<EvidenceResult, EvidenceError> {
    let mut transaction = pool.begin().await?;
    let persisted =
        persist_route_evidence_connection(&mut transaction, credential, route, evidence, options)
            .await?;
    if let Some(scope) = &evidence.validation {
        upsert_validation_record(
            &mut transaction,
            scope,
            credential.id,
            persisted.route_id,
            &persisted.cache_key,
            evidence,
            &persisted.method,
            persisted.checked_at,
        )
        .await?;
    }
    transaction.commit().await?;

    debug!(
        cache_key = %persisted.cache_key,
        strength = stored_evidence_strength(
            &persisted.stored.auth_status,
            &persisted.stored.capability_status,
            &persisted.stored.method,
            persisted.stored.http_status,
        ),
        "persisted route evidence"
    );

    Ok(evidence_result(&persisted.stored))
}

/// Persist evidence into an existing transaction.
///
/// This is the group-worker variant of [`persist_route_evidence`]: it writes
/// the credential route and `verificationevidence` row, but deliberately does
/// not write `validationrecord` because the caller owns the generation-fenced
/// group result transaction.
pub(crate) async fn persist_route_evidence_in_tx(
    transaction: &mut Transaction<'_, Postgres>,
    credential: &Credential,
    route: &RouteSpec,
    evidence: &RouteEvidenceRecord,
    options: Option<&Value>,
) -> Result<(i64, String, EvidenceResult), EvidenceError> {
    let persisted =
        persist_route_evidence_connection(&mut *transaction, credential, route, evidence, options)
            .await?;
    Ok((
        persisted.route_id,
        persisted.cache_key,
        evidence_result(&persisted.stored),
    ))
}

struct PersistedEvidenceParts {
    route_id: i64,
    cache_key: String,
    method: String,
    checked_at: DateTime<Utc>,
    stored: StoredEvidence,
}

async fn persist_route_evidence_connection(
    connection: &mut PgConnection,
    credential: &Credential,
    route: &RouteSpec,
    evidence: &RouteEvidenceRecord,
    options: Option<&Value>,
) -> Result<PersistedEvidenceParts, EvidenceError> {
    let route_key = route_key(&credential.family, &credential.fingerprint, route);
    let cache_key = evidence_cache_key(
        &credential.family,
        &credential.fingerprint,
        &route_key,
        options,
    );
    let method = if evidence.method.trim().is_empty() {
        "none"
    } else {
        evidence.method.trim()
    };
    let checked_at = evidence.checked_at.unwrap_or_else(Utc::now);
    let expires_at = Utc::now() + chrono::Duration::hours(EVIDENCE_TTL_HOURS);
    let strength = stored_evidence_strength(
        evidence.route.auth_status.as_str(),
        evidence.route.capability_status.as_str(),
        method,
        evidence.http_status,
    );
    let route_id = ensure_credential_route(connection, credential, route, &route_key).await?;
    let stored = upsert_evidence(
        connection, credential, route_id, &cache_key, options, evidence, method, checked_at,
        expires_at, strength,
    )
    .await?;
    Ok(PersistedEvidenceParts {
        route_id,
        cache_key,
        method: method.to_owned(),
        checked_at,
        stored,
    })
}

/// Look up reusable evidence for a credential/route/options triple.
///
/// The stored row is only returned when all of the following hold:
///
/// * it exists for the derived cache key;
/// * its strength is at least `min_strength`, and never below
///   [`MIN_REUSABLE_STRENGTH`] (`REJECTED`) even if the caller passes a lower
///   floor;
/// * it has not expired.
///
/// Otherwise `Ok(None)` is returned.
///
/// # Errors
///
/// Returns [`EvidenceError::Database`] if the lookup fails.
pub async fn reusable_evidence(
    pool: &PgPool,
    credential: &Credential,
    route: &RouteSpec,
    options: Option<&Value>,
    min_strength: u8,
) -> Result<Option<EvidenceResult>, EvidenceError> {
    let route_key = route_key(&credential.family, &credential.fingerprint, route);
    let cache_key = evidence_cache_key(
        &credential.family,
        &credential.fingerprint,
        &route_key,
        options,
    );
    let sql = format!("SELECT {EVIDENCE_COLUMNS} FROM verificationevidence WHERE cache_key = $1");
    let Some(row) = sqlx::query(&sql)
        .bind(&cache_key)
        .fetch_optional(pool)
        .await?
    else {
        return Ok(None);
    };
    let stored = stored_evidence(&row);
    let required = min_strength.max(MIN_REUSABLE_STRENGTH);
    let strength = stored_evidence_strength(
        &stored.auth_status,
        &stored.capability_status,
        &stored.method,
        stored.http_status,
    );
    if strength < required {
        return Ok(None);
    }
    if stored
        .expires_at
        .is_some_and(|expires_at| expires_at <= Utc::now())
    {
        return Ok(None);
    }
    Ok(Some(evidence_result(&stored)))
}

/// Project a stored evidence row onto the public result shape.
#[must_use]
pub fn evidence_result(stored: &StoredEvidence) -> EvidenceResult {
    let auth_status = stored
        .auth_status
        .parse::<AuthStatus>()
        .unwrap_or(AuthStatus::Unchecked);
    let capability_status = stored
        .capability_status
        .parse::<CapabilityStatus>()
        .unwrap_or(CapabilityStatus::Unproven);
    let quota_status = stored
        .quota_status
        .parse::<QuotaStatus>()
        .unwrap_or(QuotaStatus::NotReturned);
    EvidenceResult {
        status: public_status_for(auth_status, capability_status, quota_status),
        strength: stored_evidence_strength(
            &stored.auth_status,
            &stored.capability_status,
            &stored.method,
            stored.http_status,
        ),
        cache_key: stored.cache_key.clone(),
        method: stored.method.clone(),
        http_status: stored.http_status,
        endpoint: stored.endpoint.clone(),
        latency_ms: stored.latency_ms,
        quota_status,
        quota_limit: stored.quota_limit.clone(),
        quota_used: stored.quota_used.clone(),
        quota_remaining: stored.quota_remaining.clone(),
        quota_kind: stored.quota_kind.clone(),
        quota_raw: stored.quota_raw.clone(),
        attempts: stored.attempts.clone(),
        error: stored.error_redacted.clone(),
        checked_at: stored.checked_at,
    }
}

/// Fetch the `credentialroute.id`, inserting the route only when it is missing.
///
/// The common path is a single indexed `SELECT`, so concurrent credentials that
/// share a route do not serialise on a row update.  The insert is
/// `ON CONFLICT (route_key) DO NOTHING`; if a concurrent transaction wins the
/// race, the follow-up `SELECT` (in a new statement snapshot) reads its row.
async fn ensure_credential_route(
    connection: &mut PgConnection,
    credential: &Credential,
    route: &RouteSpec,
    route_key: &str,
) -> Result<i64, sqlx::Error> {
    if let Some(id) =
        sqlx::query_scalar::<_, i64>("SELECT id FROM credentialroute WHERE route_key = $1")
            .bind(route_key)
            .fetch_optional(&mut *connection)
            .await?
    {
        return Ok(id);
    }

    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "INSERT INTO credentialroute (
             credential_id, preset_id, provider_id, region, plan, protocol, base_url,
             route_origin, auth_endpoint, models_endpoint, models_unauthenticated,
             supported, adapter_version, route_key
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14
         )
         ON CONFLICT (route_key) DO NOTHING
         RETURNING id",
    )
    .bind(credential.id)
    .bind(&route.preset_id)
    .bind(&route.provider_id)
    .bind(&route.region)
    .bind(&route.plan)
    .bind(route.protocol.as_str())
    .bind(&route.base_url)
    .bind(route.route_origin.as_str())
    .bind(&route.auth_endpoint)
    .bind(&route.models_endpoint)
    .bind(route.models_unauthenticated)
    .bind(route.supported)
    .bind(&route.adapter_version)
    .bind(route_key)
    .fetch_optional(&mut *connection)
    .await?
    {
        return Ok(id);
    }

    sqlx::query_scalar::<_, i64>("SELECT id FROM credentialroute WHERE route_key = $1")
        .bind(route_key)
        .fetch_one(&mut *connection)
        .await
}

/// UPSERT `verificationevidence`, keeping the strongest evidence for the key.
///
/// `ON CONFLICT ... DO UPDATE ... WHERE incoming_strength >= stored_strength`
/// makes the statement the concurrency primitive: PostgreSQL locks the
/// conflicting row and evaluates the guard against it.  When the guard rejects
/// the incoming row the statement returns no row, and the existing (stronger)
/// row is read back instead.
#[allow(clippy::too_many_arguments)]
async fn upsert_evidence(
    connection: &mut PgConnection,
    credential: &Credential,
    route_id: i64,
    cache_key: &str,
    options: Option<&Value>,
    evidence: &RouteEvidenceRecord,
    method: &str,
    checked_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    strength: u8,
) -> Result<StoredEvidence, sqlx::Error> {
    let attempts =
        serde_json::to_value(&evidence.route.attempts).unwrap_or_else(|_| Value::Array(vec![]));
    let sql = format!(
        "INSERT INTO verificationevidence AS ev (
             credential_id, route_id, cache_key, options_fingerprint,
             adapter_version, evidence_version, method, endpoint, http_status, latency_ms,
             auth_status, capability_status, quota_status,
             quota_limit, quota_used, quota_remaining, quota_kind, quota_raw,
             attempts_json, response_preview_redacted, error_redacted, checked_at, expires_at
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
             $14, $15, $16, $17, $18, $19, $20, $21, $22, $23
         )
         ON CONFLICT (cache_key) DO UPDATE SET
             credential_id = EXCLUDED.credential_id,
             route_id = EXCLUDED.route_id,
             options_fingerprint = EXCLUDED.options_fingerprint,
             adapter_version = EXCLUDED.adapter_version,
             evidence_version = EXCLUDED.evidence_version,
             method = EXCLUDED.method,
             endpoint = EXCLUDED.endpoint,
             http_status = EXCLUDED.http_status,
             latency_ms = EXCLUDED.latency_ms,
             auth_status = EXCLUDED.auth_status,
             capability_status = EXCLUDED.capability_status,
             quota_status = EXCLUDED.quota_status,
             quota_limit = EXCLUDED.quota_limit,
             quota_used = EXCLUDED.quota_used,
             quota_remaining = EXCLUDED.quota_remaining,
             quota_kind = EXCLUDED.quota_kind,
             quota_raw = EXCLUDED.quota_raw,
             attempts_json = EXCLUDED.attempts_json,
             response_preview_redacted = EXCLUDED.response_preview_redacted,
             error_redacted = EXCLUDED.error_redacted,
             checked_at = EXCLUDED.checked_at,
             expires_at = EXCLUDED.expires_at
         WHERE $24 >= {STORED_STRENGTH_SQL}
         RETURNING {EVIDENCE_COLUMNS}"
    );

    let updated = sqlx::query(&sql)
        .bind(credential.id)
        .bind(route_id)
        .bind(cache_key)
        .bind(options_fingerprint(options))
        .bind(ADAPTER_VERSION)
        .bind(EVIDENCE_VERSION)
        .bind(method)
        .bind(&evidence.endpoint)
        .bind(i32::from(evidence.http_status))
        .bind(evidence.latency_ms)
        .bind(evidence.route.auth_status.as_str())
        .bind(evidence.route.capability_status.as_str())
        .bind(evidence.route.quota_status.as_str())
        .bind(&evidence.quota_limit)
        .bind(&evidence.quota_used)
        .bind(&evidence.quota_remaining)
        .bind(&evidence.quota_kind)
        .bind(&evidence.quota_raw)
        .bind(&attempts)
        .bind(&evidence.response_preview)
        .bind(&evidence.error)
        .bind(checked_at)
        .bind(expires_at)
        .bind(i32::from(strength))
        .fetch_optional(&mut *connection)
        .await?;

    if let Some(row) = updated {
        return Ok(stored_evidence(&row));
    }

    let sql = format!("SELECT {EVIDENCE_COLUMNS} FROM verificationevidence WHERE cache_key = $1");
    let row = sqlx::query(&sql)
        .bind(cache_key)
        .fetch_optional(&mut *connection)
        .await?
        .ok_or_else(|| sqlx::Error::RowNotFound)?;
    Ok(stored_evidence(&row))
}

/// UPSERT the per-finding `validationrecord`.
///
/// The unique key is `(run_id, finding_id)` (`uq_validation_finding`), so one
/// finding always has exactly one validation row no matter how many times it is
/// re-validated.
#[allow(clippy::too_many_arguments)]
async fn upsert_validation_record(
    connection: &mut PgConnection,
    scope: &ValidationScope,
    credential_id: i64,
    route_id: i64,
    cache_key: &str,
    evidence: &RouteEvidenceRecord,
    method: &str,
    checked_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let attempts =
        serde_json::to_value(&evidence.route.attempts).unwrap_or_else(|_| Value::Array(vec![]));
    let status = public_status_for(
        evidence.route.auth_status,
        evidence.route.capability_status,
        evidence.route.quota_status,
    );
    let unprobed_routes = i32::try_from(evidence.route.unprobed_routes).unwrap_or(i32::MAX);

    sqlx::query(
        "INSERT INTO validationrecord (
             run_id, finding_id, provider, credential_id, route_id, cache_key, status,
             auth_status, capability_status, method, http_status, endpoint, latency_ms,
             quota_limit, quota_used, quota_remaining, quota_status, quota_kind, quota_raw,
             attempts_json, error, checked_at, unprobed_routes
         ) VALUES (
             $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13,
             $14, $15, $16, $17, $18, $19, $20, $21, $22, $23
         )
         ON CONFLICT (run_id, finding_id) DO UPDATE SET
             provider = EXCLUDED.provider,
             credential_id = EXCLUDED.credential_id,
             route_id = EXCLUDED.route_id,
             cache_key = EXCLUDED.cache_key,
             status = EXCLUDED.status,
             auth_status = EXCLUDED.auth_status,
             capability_status = EXCLUDED.capability_status,
             method = EXCLUDED.method,
             http_status = EXCLUDED.http_status,
             endpoint = EXCLUDED.endpoint,
             latency_ms = EXCLUDED.latency_ms,
             quota_limit = EXCLUDED.quota_limit,
             quota_used = EXCLUDED.quota_used,
             quota_remaining = EXCLUDED.quota_remaining,
             quota_status = EXCLUDED.quota_status,
             quota_kind = EXCLUDED.quota_kind,
             quota_raw = EXCLUDED.quota_raw,
             attempts_json = EXCLUDED.attempts_json,
             error = EXCLUDED.error,
             checked_at = EXCLUDED.checked_at,
             unprobed_routes = EXCLUDED.unprobed_routes",
    )
    .bind(&scope.run_id)
    .bind(scope.finding_id)
    .bind(&scope.provider)
    .bind(credential_id)
    .bind(route_id)
    .bind(cache_key)
    .bind(status.as_str())
    .bind(evidence.route.auth_status.as_str())
    .bind(evidence.route.capability_status.as_str())
    .bind(method)
    .bind(i32::from(evidence.http_status))
    .bind(&evidence.endpoint)
    .bind(evidence.latency_ms)
    .bind(&evidence.quota_limit)
    .bind(&evidence.quota_used)
    .bind(&evidence.quota_remaining)
    .bind(evidence.route.quota_status.as_str())
    .bind(&evidence.quota_kind)
    .bind(&evidence.quota_raw)
    .bind(&attempts)
    .bind(&evidence.error)
    .bind(checked_at)
    .bind(unprobed_routes)
    .execute(&mut *connection)
    .await?;

    Ok(())
}

/// Read one `verificationevidence` row into [`StoredEvidence`].
fn stored_evidence(row: &PgRow) -> StoredEvidence {
    let http_status = u16::try_from(row.get::<i32, _>("http_status")).unwrap_or_default();
    let attempts = row
        .try_get::<Value, _>("attempts_json")
        .ok()
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default();
    StoredEvidence {
        id: row.get("id"),
        credential_id: row.get("credential_id"),
        route_id: row.get("route_id"),
        cache_key: row.get("cache_key"),
        options_fingerprint: row.get("options_fingerprint"),
        adapter_version: row.get("adapter_version"),
        evidence_version: row.get("evidence_version"),
        method: row.get("method"),
        endpoint: row.get("endpoint"),
        http_status,
        latency_ms: row.get("latency_ms"),
        auth_status: row.get("auth_status"),
        capability_status: row.get("capability_status"),
        quota_status: row.get("quota_status"),
        quota_limit: row.get("quota_limit"),
        quota_used: row.get("quota_used"),
        quota_remaining: row.get("quota_remaining"),
        quota_kind: row.get("quota_kind"),
        quota_raw: row.get("quota_raw"),
        attempts,
        response_preview_redacted: row.get("response_preview_redacted"),
        error_redacted: row.get("error_redacted"),
        checked_at: row.get("checked_at"),
        expires_at: row.get("expires_at"),
    }
}
