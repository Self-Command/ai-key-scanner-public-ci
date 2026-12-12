//! The three-axis verification state machine, ported line-by-line from
//! `src/gitee_key_scan/verification/state.py` (`bab5024`).
//!
//! A probe never produces a user-facing status directly. It produces one
//! [`ProbeOutcome`]; [`classify_http_status`] maps that outcome to an
//! `(AuthStatus, CapabilityStatus)` pair, and only aggregation over all route
//! evidence projects a [`PublicStatus`]. Quota is tracked independently.
//!
//! The safety contract from DESIGN §5.4 lives in these functions:
//!
//! * a network failure (`status_code == 0`), `429`, `5xx`, `402` and an
//!   ambiguous `403` are `AUTH_UNCHECKED`, never `AUTH_INVALID`;
//! * `models` 200 is not authentication evidence (see
//!   [`crate::probes::classify_models_listing`] for the account-only exception);
//! * a quota/account success may prove authentication, but a quota failure can
//!   never convict;
//! * unprobed routes stay out of aggregation and are counted explicitly.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Authentication axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AuthStatus {
    /// The provider accepted the credential.
    #[serde(rename = "AUTH_VALID")]
    Valid,
    /// The provider rejected the credential (HTTP 401 or provider semantics).
    #[serde(rename = "AUTH_INVALID")]
    Invalid,
    /// The provider refused access without proving the key dead.
    #[serde(rename = "AUTH_FORBIDDEN")]
    Forbidden,
    /// Nothing proved anything about the credential.
    #[serde(rename = "AUTH_UNCHECKED")]
    Unchecked,
}

impl AuthStatus {
    /// The database / API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            AuthStatus::Valid => "AUTH_VALID",
            AuthStatus::Invalid => "AUTH_INVALID",
            AuthStatus::Forbidden => "AUTH_FORBIDDEN",
            AuthStatus::Unchecked => "AUTH_UNCHECKED",
        }
    }
}

impl fmt::Display for AuthStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for AuthStatus {
    type Err = UnknownStatus;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "AUTH_VALID" => Ok(AuthStatus::Valid),
            "AUTH_INVALID" => Ok(AuthStatus::Invalid),
            "AUTH_FORBIDDEN" => Ok(AuthStatus::Forbidden),
            "AUTH_UNCHECKED" | "AUTH_UNKNOWN" => Ok(AuthStatus::Unchecked),
            other => Err(UnknownStatus(other.to_owned())),
        }
    }
}

/// Capability axis: did the credential prove it can do model work?
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CapabilityStatus {
    /// A model request succeeded.
    #[serde(rename = "CAPABILITY_OK")]
    Ok,
    /// The credential authenticated, but the model/protocol is restricted.
    #[serde(rename = "CAPABILITY_RESTRICTED")]
    Restricted,
    /// Capability does not apply (account-only credentials, quota-only probes).
    #[serde(rename = "CAPABILITY_NOT_APPLICABLE")]
    NotApplicable,
    /// No successful model request was observed.
    #[serde(rename = "CAPABILITY_UNPROVEN")]
    Unproven,
}

impl CapabilityStatus {
    /// The database / API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            CapabilityStatus::Ok => "CAPABILITY_OK",
            CapabilityStatus::Restricted => "CAPABILITY_RESTRICTED",
            CapabilityStatus::NotApplicable => "CAPABILITY_NOT_APPLICABLE",
            CapabilityStatus::Unproven => "CAPABILITY_UNPROVEN",
        }
    }
}

impl fmt::Display for CapabilityStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for CapabilityStatus {
    type Err = UnknownStatus;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "CAPABILITY_OK" => Ok(CapabilityStatus::Ok),
            "CAPABILITY_RESTRICTED" => Ok(CapabilityStatus::Restricted),
            "CAPABILITY_NOT_APPLICABLE" => Ok(CapabilityStatus::NotApplicable),
            "CAPABILITY_UNPROVEN" | "CAPABILITY_UNKNOWN" => Ok(CapabilityStatus::Unproven),
            other => Err(UnknownStatus(other.to_owned())),
        }
    }
}

/// Quota axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum QuotaStatus {
    /// Quota/balance is available.
    #[serde(rename = "QUOTA_HAS")]
    Has,
    /// Quota was read and is zero.
    #[serde(rename = "QUOTA_ZERO")]
    Zero,
    /// The provider reported exhaustion (HTTP 402 or an exhaustion business error).
    #[serde(rename = "QUOTA_EXHAUSTED")]
    Exhausted,
    /// This credential has no quota surface.
    #[serde(rename = "QUOTA_NOT_APPLICABLE")]
    NotApplicable,
    /// A quota surface exists but returned no schema this build understands.
    #[serde(rename = "QUOTA_NOT_RETURNED")]
    NotReturned,
    /// The quota query failed; this never changes the authentication verdict.
    #[serde(rename = "QUOTA_QUERY_FAILED")]
    QueryFailed,
}

impl QuotaStatus {
    /// The database / API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            QuotaStatus::Has => "QUOTA_HAS",
            QuotaStatus::Zero => "QUOTA_ZERO",
            QuotaStatus::Exhausted => "QUOTA_EXHAUSTED",
            QuotaStatus::NotApplicable => "QUOTA_NOT_APPLICABLE",
            QuotaStatus::NotReturned => "QUOTA_NOT_RETURNED",
            QuotaStatus::QueryFailed => "QUOTA_QUERY_FAILED",
        }
    }
}

impl fmt::Display for QuotaStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for QuotaStatus {
    type Err = UnknownStatus;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "QUOTA_HAS" | "QUOTA_OK" => Ok(QuotaStatus::Has),
            "QUOTA_ZERO" => Ok(QuotaStatus::Zero),
            "QUOTA_EXHAUSTED" => Ok(QuotaStatus::Exhausted),
            "QUOTA_NOT_APPLICABLE" | "QUOTA_UNSUPPORTED" | "NO_QUOTA_ENDPOINT" => {
                Ok(QuotaStatus::NotApplicable)
            }
            "QUOTA_NOT_RETURNED" => Ok(QuotaStatus::NotReturned),
            "QUOTA_QUERY_FAILED" | "QUOTA_ERROR" => Ok(QuotaStatus::QueryFailed),
            other => Err(UnknownStatus(other.to_owned())),
        }
    }
}

/// Error returned when a status string is not part of the public vocabulary.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("unknown verification status: {0}")]
pub struct UnknownStatus(pub String);

/// User-facing verification status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum PublicStatus {
    /// The candidate was classified as a definite fake; it is never validated.
    #[serde(rename = "FAKE")]
    Fake,
    /// Authentication valid and quota available (or not applicable).
    #[serde(rename = "VALID")]
    Valid,
    /// Authentication valid but quota is zero/exhausted.
    #[serde(rename = "VALID_NO_QUOTA")]
    ValidNoQuota,
    /// A real provider rejection proved the credential dead.
    #[serde(rename = "INVALID")]
    Invalid,
    /// No usable evidence; includes network failures, 429/5xx, ambiguity.
    #[serde(rename = "PENDING")]
    Pending,
    /// A probe is currently running.
    #[serde(rename = "CHECKING")]
    Checking,
}

impl PublicStatus {
    /// Every public status, in SPEC order.
    pub const ALL: [PublicStatus; 6] = [
        PublicStatus::Fake,
        PublicStatus::Valid,
        PublicStatus::ValidNoQuota,
        PublicStatus::Invalid,
        PublicStatus::Pending,
        PublicStatus::Checking,
    ];

    /// The API string.
    pub const fn as_str(self) -> &'static str {
        match self {
            PublicStatus::Fake => "FAKE",
            PublicStatus::Valid => "VALID",
            PublicStatus::ValidNoQuota => "VALID_NO_QUOTA",
            PublicStatus::Invalid => "INVALID",
            PublicStatus::Pending => "PENDING",
            PublicStatus::Checking => "CHECKING",
        }
    }
}

impl fmt::Display for PublicStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for PublicStatus {
    type Err = UnknownStatus;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "FAKE" => Ok(PublicStatus::Fake),
            "VALID" | "VALID_ACTIVE" | "VALID_LIMITED" => Ok(PublicStatus::Valid),
            "VALID_NO_QUOTA" | "QUOTA_EXHAUSTED" => Ok(PublicStatus::ValidNoQuota),
            "INVALID" | "FORBIDDEN" => Ok(PublicStatus::Invalid),
            "PENDING" | "UNKNOWN" | "RATE_LIMITED" => Ok(PublicStatus::Pending),
            "CHECKING" => Ok(PublicStatus::Checking),
            other => Err(UnknownStatus(other.to_owned())),
        }
    }
}

/// Every public status, in SPEC order.
pub const PUBLIC_STATUSES: [PublicStatus; 6] = PublicStatus::ALL;

/// Candidate statuses that mean "definitely fake" and are never validated.
pub const FAKE_STATUSES: [&str; 5] = [
    "PLACEHOLDER",
    "INVALID_FORMAT",
    "LIKELY_FAKE",
    "LOW_CONFIDENCE",
    "CANARY",
];

/// Whether a candidate status marks a definite fake.
pub fn is_fake_status(status: &str) -> bool {
    let upper = status.trim().to_ascii_uppercase();
    FAKE_STATUSES.contains(&upper.as_str())
}

/// Methods that actually ask the provider whether the credential authenticates.
pub const MODEL_PROBE_METHODS: [&str; 3] = ["models", "manual_models", "minimal_request"];
/// Methods that only read quota/account state; they cannot convict a key.
pub const QUOTA_PROBE_METHODS: [&str; 3] = ["quota", "manual_quota", "account_probe"];
/// Methods that never sent a request.
pub const NO_PROBE_METHODS: [&str; 2] = ["", "none"];

/// Provider-specific meaning for an HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProbeSemantic {
    /// The provider means "this credential is not valid".
    Invalid,
    /// The provider accepted the credential but restricted the capability.
    Restricted,
    /// The provider explicitly treats the status as success.
    Valid,
}

/// Per-provider HTTP status semantics, keyed by status code.
///
/// The Python baseline accepts this map but ships it empty; provider-specific
/// adapters may populate it without changing the classifier.
pub type ProviderSemantics = BTreeMap<u16, ProbeSemantic>;

/// One HTTP observation from a probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeOutcome {
    /// HTTP status; `0` means no response ever arrived.
    #[serde(rename = "http_status", alias = "status_code", default)]
    pub status_code: u16,
    /// Probe stage (`quota`, `models`, `model_probe`, ...).
    #[serde(default)]
    pub stage: String,
    /// HTTP method used by the probe.
    #[serde(default)]
    pub method: String,
    /// Probe URL, already redacted by the producer when it carries key material.
    #[serde(default)]
    pub url: String,
    /// Authentication mode used by the probe (`bearer`, `both`, `x-api-key`, ...).
    #[serde(default)]
    pub auth: String,
    /// Provider id.
    #[serde(default)]
    pub provider: String,
    /// Model id used for the probe, when applicable.
    #[serde(default)]
    pub model: String,
    /// One-based model-list page, or `0` when the probe is not paged.
    #[serde(default)]
    pub page: u32,
    /// HTTP reason phrase, when known.
    #[serde(default)]
    pub status_text: String,
    /// Attempt-level verdict (`VALID`, `INVALID`, `UNKNOWN`, ...).
    #[serde(default)]
    pub status: String,
    /// Transport or response error text.
    #[serde(default)]
    pub error: String,
    /// Attempt latency in milliseconds.
    #[serde(default)]
    pub latency_ms: i32,
    /// Redacted response body or response summary.
    #[serde(default)]
    pub response: String,
    /// True only for a 2xx response without an error envelope.
    #[serde(default)]
    pub response_ok: bool,
    /// The probe targeted a quota/account endpoint.
    #[serde(default)]
    pub quota_endpoint: bool,
    /// The quota response matched a known schema.
    #[serde(default)]
    pub quota_schema_ok: bool,
    /// The probe targeted the model-list endpoint.
    #[serde(default)]
    pub models_endpoint: bool,
    /// The model-list endpoint is public (no credential required).
    #[serde(default)]
    pub models_unauthenticated: bool,
    /// The endpoint requires authentication. Defaults to true like the baseline.
    #[serde(default = "default_true")]
    pub auth_protected: bool,
    /// The credential is account-only (no model inference).
    #[serde(default)]
    pub account_only: bool,
    /// The response itself is evidence that authentication succeeded.
    #[serde(default)]
    pub auth_evidence: bool,
    /// A quota probe proved the credential authenticates.
    #[serde(default)]
    pub quota_proven: bool,
}

const fn default_true() -> bool {
    true
}

impl Default for ProbeOutcome {
    fn default() -> Self {
        Self {
            status_code: 0,
            stage: String::new(),
            method: String::new(),
            url: String::new(),
            auth: String::new(),
            provider: String::new(),
            model: String::new(),
            page: 0,
            status_text: String::new(),
            status: String::new(),
            error: String::new(),
            latency_ms: 0,
            response: String::new(),
            response_ok: false,
            quota_endpoint: false,
            quota_schema_ok: false,
            models_endpoint: false,
            models_unauthenticated: false,
            auth_protected: true,
            account_only: false,
            auth_evidence: false,
            quota_proven: false,
        }
    }
}

impl ProbeOutcome {
    /// Build an outcome for one HTTP status, with the baseline defaults.
    #[must_use]
    pub fn new(status_code: u16) -> Self {
        Self {
            status_code,
            ..Self::default()
        }
    }

    /// Set the provider id.
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = provider.into();
        self
    }

    /// Set the model id.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Set the error text.
    #[must_use]
    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = error.into();
        self
    }
}

/// Evidence collected for one route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteEvidence {
    /// Provider id.
    pub provider: String,
    /// Authentication axis.
    pub auth_status: AuthStatus,
    /// Capability axis.
    pub capability_status: CapabilityStatus,
    /// Quota axis.
    pub quota_status: QuotaStatus,
    /// Whether the route is supported by this adapter.
    pub route_supported: bool,
    /// Whether any probe was attempted.
    pub checked: bool,
    /// At least one probe was rate-limited.
    pub rate_limited: bool,
    /// At least one probe reported quota exhaustion.
    pub quota_exhausted: bool,
    /// The credential is account-only.
    pub account_only: bool,
    /// The route requires authentication.
    pub auth_protected: bool,
    /// Deduplicated probe errors.
    pub errors: Vec<String>,
    /// Raw probe outcomes, kept for the evidence payload.
    pub attempts: Vec<ProbeOutcome>,
    /// Selected routes that were not probed. Never participates in aggregation.
    #[serde(default)]
    pub unprobed_routes: usize,
}

impl Default for RouteEvidence {
    fn default() -> Self {
        Self {
            provider: String::new(),
            auth_status: AuthStatus::Unchecked,
            capability_status: CapabilityStatus::Unproven,
            quota_status: QuotaStatus::NotApplicable,
            route_supported: true,
            checked: false,
            rate_limited: false,
            quota_exhausted: false,
            account_only: false,
            auth_protected: true,
            errors: Vec::new(),
            attempts: Vec::new(),
            unprobed_routes: 0,
        }
    }
}

impl RouteEvidence {
    /// Build evidence for a provider with baseline defaults.
    #[must_use]
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            ..Self::default()
        }
    }

    /// Authentication succeeded.
    pub fn auth_ok(&self) -> bool {
        self.auth_status == AuthStatus::Valid
    }

    /// A model/protocol request succeeded.
    pub fn capability_ok(&self) -> bool {
        self.capability_status == CapabilityStatus::Ok
    }

    /// The capability is authenticated but restricted.
    pub fn restricted(&self) -> bool {
        self.capability_status == CapabilityStatus::Restricted
    }

    /// The capability axis says something definite.
    pub fn capability_applicable(&self) -> bool {
        matches!(
            self.capability_status,
            CapabilityStatus::Ok | CapabilityStatus::Restricted | CapabilityStatus::NotApplicable
        )
    }

    /// Authentication was rejected.
    pub fn invalid(&self) -> bool {
        self.auth_status == AuthStatus::Invalid
    }

    /// The provider refused without proving the key dead.
    pub fn forbidden(&self) -> bool {
        self.auth_status == AuthStatus::Forbidden
    }
}

/// Map a probe outcome to the auth and capability axes.
///
/// This is the line-for-line port of `classify_http_status`; it never returns a
/// user-facing status.
pub fn classify_http_status(
    outcome: &ProbeOutcome,
    semantics: &ProviderSemantics,
) -> (AuthStatus, CapabilityStatus) {
    let code = outcome.status_code;
    if outcome.response_ok {
        if outcome.models_endpoint && outcome.models_unauthenticated {
            return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
        }
        if outcome.auth_protected {
            return (AuthStatus::Valid, CapabilityStatus::Ok);
        }
        return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
    }
    if outcome.quota_endpoint && outcome.quota_schema_ok {
        if !outcome.auth_protected {
            return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
        }
        let capability = if outcome.account_only {
            CapabilityStatus::NotApplicable
        } else {
            CapabilityStatus::Ok
        };
        return (AuthStatus::Valid, capability);
    }
    if code == 401 {
        return (AuthStatus::Invalid, CapabilityStatus::Unproven);
    }
    if code == 402 || code == 429 {
        return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
    }
    if code == 403 {
        return match semantics.get(&403) {
            Some(ProbeSemantic::Invalid) => (AuthStatus::Forbidden, CapabilityStatus::Unproven),
            Some(ProbeSemantic::Restricted) => (AuthStatus::Valid, CapabilityStatus::Restricted),
            _ => (AuthStatus::Unchecked, CapabilityStatus::Unproven),
        };
    }
    if matches!(code, 400 | 404 | 405 | 422) {
        if outcome.auth_evidence {
            return (AuthStatus::Valid, CapabilityStatus::Restricted);
        }
        return match semantics.get(&code) {
            Some(ProbeSemantic::Invalid) => (AuthStatus::Invalid, CapabilityStatus::Unproven),
            Some(ProbeSemantic::Restricted) => (AuthStatus::Valid, CapabilityStatus::Restricted),
            _ => (AuthStatus::Unchecked, CapabilityStatus::Unproven),
        };
    }
    if code >= 500 || code == 0 {
        return (AuthStatus::Unchecked, CapabilityStatus::Unproven);
    }
    match semantics.get(&code) {
        Some(ProbeSemantic::Invalid) => (AuthStatus::Invalid, CapabilityStatus::Unproven),
        Some(ProbeSemantic::Restricted) => (AuthStatus::Valid, CapabilityStatus::Restricted),
        Some(ProbeSemantic::Valid) => (AuthStatus::Valid, CapabilityStatus::Ok),
        None => (AuthStatus::Unchecked, CapabilityStatus::Unproven),
    }
}

/// Convenience wrapper for the common case of no provider semantics.
pub fn classify_http_status_default(outcome: &ProbeOutcome) -> (AuthStatus, CapabilityStatus) {
    classify_http_status(outcome, &ProviderSemantics::new())
}

/// Aggregate a set of failed probe outcomes into route evidence.
///
/// Port of `classify_all_probe_failures`. The ordering of the checks is
/// significant: a quota success first, then uniform 401/403, then 429/402,
/// then transport failures, then `auth_evidence`.
pub fn classify_all_probe_failures(
    outcomes: &[ProbeOutcome],
    models_unauthenticated: bool,
) -> RouteEvidence {
    let mut evidence = RouteEvidence::new(
        outcomes
            .first()
            .map(|outcome| outcome.provider.clone())
            .unwrap_or_default(),
    );
    evidence.checked = true;
    evidence.attempts = outcomes.to_vec();
    evidence.errors = outcomes
        .iter()
        .filter(|outcome| !outcome.error.is_empty())
        .map(|outcome| outcome.error.clone())
        .collect();
    let codes: Vec<u16> = outcomes.iter().map(|outcome| outcome.status_code).collect();

    if let Some(success) = outcomes
        .iter()
        .find(|outcome| outcome.quota_endpoint && outcome.quota_schema_ok && outcome.auth_protected)
    {
        evidence.auth_status = AuthStatus::Valid;
        evidence.capability_status = if success.account_only {
            CapabilityStatus::NotApplicable
        } else {
            CapabilityStatus::Ok
        };
        evidence.quota_status = QuotaStatus::Has;
        evidence.account_only = success.account_only;
        return evidence;
    }
    if outcomes.is_empty() {
        return evidence;
    }
    if codes.iter().all(|code| *code == 401) {
        evidence.auth_status = AuthStatus::Invalid;
        return evidence;
    }
    if codes.iter().all(|code| *code == 403) {
        evidence.auth_status = AuthStatus::Forbidden;
        return evidence;
    }
    if codes.contains(&429) {
        evidence.rate_limited = true;
        return evidence;
    }
    if codes.contains(&402) {
        evidence.quota_exhausted = true;
        evidence.quota_status = QuotaStatus::Exhausted;
        return evidence;
    }
    if codes.iter().any(|code| *code >= 500 || *code == 0) {
        return evidence;
    }
    if models_unauthenticated {
        return evidence;
    }
    if outcomes.iter().any(|outcome| outcome.auth_evidence) {
        evidence.auth_status = AuthStatus::Valid;
        evidence.capability_status = CapabilityStatus::Restricted;
        return evidence;
    }
    evidence
}

/// Aggregate route evidence into the public verdict vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RouteAggregate {
    /// No supported route exists; the credential needs extra fields.
    #[serde(rename = "MULTI_FIELD_REQUIRED")]
    MultiFieldRequired,
    /// Nothing usable was proven.
    #[serde(rename = "PENDING")]
    Pending,
    /// Authentication valid with a usable capability/quota.
    #[serde(rename = "VALID")]
    Valid,
    /// Authentication valid with zero/exhausted quota.
    #[serde(rename = "VALID_NO_QUOTA")]
    ValidNoQuota,
    /// Every supported route was checked and rejected.
    #[serde(rename = "INVALID")]
    Invalid,
}

impl RouteAggregate {
    /// The internal string returned by the Python baseline.
    pub const fn as_str(self) -> &'static str {
        match self {
            RouteAggregate::MultiFieldRequired => "MULTI_FIELD_REQUIRED",
            RouteAggregate::Pending => "PENDING",
            RouteAggregate::Valid => "VALID",
            RouteAggregate::ValidNoQuota => "VALID_NO_QUOTA",
            RouteAggregate::Invalid => "INVALID",
        }
    }

    /// Project onto the public status vocabulary, if possible.
    pub const fn public_status(self) -> Option<PublicStatus> {
        match self {
            RouteAggregate::MultiFieldRequired => None,
            RouteAggregate::Pending => Some(PublicStatus::Pending),
            RouteAggregate::Valid => Some(PublicStatus::Valid),
            RouteAggregate::ValidNoQuota => Some(PublicStatus::ValidNoQuota),
            RouteAggregate::Invalid => Some(PublicStatus::Invalid),
        }
    }
}

/// Port of `aggregate_route_evidence`.
///
/// Unsupported routes are ignored. Routes that were selected but never checked
/// remain in the slice with `checked == false`; if any supported route was not
/// checked, `INVALID` is impossible.
pub fn aggregate_route_evidence(routes: &[RouteEvidence]) -> RouteAggregate {
    let items: Vec<&RouteEvidence> = routes
        .iter()
        .filter(|route| route.route_supported)
        .collect();
    if items.is_empty() {
        return RouteAggregate::MultiFieldRequired;
    }
    let checked: Vec<&RouteEvidence> = items
        .iter()
        .copied()
        .filter(|route| route.checked)
        .collect();
    if checked.is_empty() {
        return RouteAggregate::Pending;
    }
    let successful: Vec<&RouteEvidence> = checked
        .iter()
        .copied()
        .filter(|route| route.auth_ok())
        .collect();
    if !successful.is_empty() {
        if successful.iter().any(|route| {
            matches!(
                route.quota_status,
                QuotaStatus::Zero | QuotaStatus::Exhausted
            )
        }) {
            return RouteAggregate::ValidNoQuota;
        }
        if successful
            .iter()
            .any(|route| route.capability_applicable() || route.quota_status == QuotaStatus::Has)
        {
            return RouteAggregate::Valid;
        }
    }
    if checked.len() == items.len()
        && checked
            .iter()
            .all(|route| route.invalid() || route.forbidden())
    {
        return RouteAggregate::Invalid;
    }
    RouteAggregate::Pending
}

/// Project the three axes onto a public status.
///
/// Port of `public_status_for`. `FAKE` and `CHECKING` are added by
/// [`project`] because they belong to the candidate/worker layer, not to this
/// function.
pub fn public_status_for(
    auth_status: AuthStatus,
    capability_status: CapabilityStatus,
    quota_status: QuotaStatus,
) -> PublicStatus {
    if matches!(auth_status, AuthStatus::Invalid | AuthStatus::Forbidden) {
        return PublicStatus::Invalid;
    }
    if auth_status != AuthStatus::Valid {
        return PublicStatus::Pending;
    }
    if matches!(quota_status, QuotaStatus::Zero | QuotaStatus::Exhausted) {
        return PublicStatus::ValidNoQuota;
    }
    if matches!(
        capability_status,
        CapabilityStatus::Ok | CapabilityStatus::Restricted | CapabilityStatus::NotApplicable
    ) {
        return PublicStatus::Valid;
    }
    if matches!(
        quota_status,
        QuotaStatus::Has | QuotaStatus::NotReturned | QuotaStatus::QueryFailed
    ) {
        return PublicStatus::Valid;
    }
    PublicStatus::Pending
}

/// Full public projection: definite fakes and in-flight probes take precedence.
pub fn project(
    candidate_status: &str,
    checking: bool,
    auth_status: AuthStatus,
    capability_status: CapabilityStatus,
    quota_status: QuotaStatus,
) -> PublicStatus {
    if is_fake_status(candidate_status) {
        return PublicStatus::Fake;
    }
    if checking {
        return PublicStatus::Checking;
    }
    public_status_for(auth_status, capability_status, quota_status)
}

/// Name the interface that produced a verdict.
///
/// Port of `verdict_channel_label`; unknown methods are returned trimmed and
/// unchanged.
pub fn verdict_channel_label(method: &str) -> String {
    let value = method.trim();
    let key = value.to_ascii_lowercase();
    if MODEL_PROBE_METHODS.contains(&key.as_str()) {
        return "模型接口".to_owned();
    }
    if QUOTA_PROBE_METHODS.contains(&key.as_str()) {
        return "额度接口".to_owned();
    }
    if NO_PROBE_METHODS.contains(&key.as_str()) {
        return "未探测".to_owned();
    }
    value.to_owned()
}

/// Whether the recorded method and status can prove key validity.
pub fn verdict_proven(method: &str, http_status: u16) -> bool {
    http_status > 0 && MODEL_PROBE_METHODS.contains(&method.trim().to_ascii_lowercase().as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(code: u16) -> ProbeOutcome {
        ProbeOutcome::new(code)
    }

    #[test]
    fn network_and_rate_limits_are_never_invalid() {
        for code in [0, 402, 429, 500, 503] {
            let (auth, capability) = classify_http_status_default(&outcome(code));
            assert_eq!(auth, AuthStatus::Unchecked, "HTTP {code}");
            assert_eq!(capability, CapabilityStatus::Unproven);
            assert_eq!(
                public_status_for(auth, capability, QuotaStatus::NotApplicable),
                PublicStatus::Pending
            );
        }
    }

    #[test]
    fn ambiguous_403_is_unchecked_but_semantics_can_convict_or_clear() {
        let (auth, capability) = classify_http_status_default(&outcome(403));
        assert_eq!(
            (auth, capability),
            (AuthStatus::Unchecked, CapabilityStatus::Unproven)
        );

        let mut semantics = ProviderSemantics::new();
        semantics.insert(403, ProbeSemantic::Invalid);
        assert_eq!(
            classify_http_status(&outcome(403), &semantics),
            (AuthStatus::Forbidden, CapabilityStatus::Unproven)
        );

        semantics.insert(403, ProbeSemantic::Restricted);
        assert_eq!(
            classify_http_status(&outcome(403), &semantics),
            (AuthStatus::Valid, CapabilityStatus::Restricted)
        );
    }

    #[test]
    fn auth_evidence_turns_400_family_into_restricted_valid() {
        let probe = ProbeOutcome {
            auth_evidence: true,
            ..ProbeOutcome::new(404)
        };
        assert_eq!(
            classify_http_status_default(&probe),
            (AuthStatus::Valid, CapabilityStatus::Restricted)
        );
    }

    #[test]
    fn quota_route_auth_protection_controls_authentication_evidence() {
        // A quota success on a public (unauthenticated) surface proves nothing.
        let public_success = ProbeOutcome {
            quota_endpoint: true,
            quota_schema_ok: true,
            response_ok: true,
            auth_protected: false,
            ..ProbeOutcome::new(200)
        };
        assert_eq!(
            classify_http_status_default(&public_success),
            (AuthStatus::Unchecked, CapabilityStatus::Unproven)
        );

        let protected_success = ProbeOutcome {
            auth_protected: true,
            ..public_success
        };
        assert_eq!(
            classify_http_status_default(&protected_success),
            (AuthStatus::Valid, CapabilityStatus::Ok)
        );
    }

    #[test]
    fn aggregate_distinguishes_unprobed_from_invalid() {
        let mut checked_invalid = RouteEvidence::new("p");
        checked_invalid.checked = true;
        checked_invalid.auth_status = AuthStatus::Invalid;
        let mut unprobed = RouteEvidence::new("p");
        unprobed.checked = false;
        assert_eq!(
            aggregate_route_evidence(&[checked_invalid.clone(), unprobed]),
            RouteAggregate::Pending
        );
        assert_eq!(
            aggregate_route_evidence(&[checked_invalid]),
            RouteAggregate::Invalid
        );
    }

    #[test]
    fn valid_quota_zero_is_valid_no_quota() {
        let mut evidence = RouteEvidence::new("p");
        evidence.checked = true;
        evidence.auth_status = AuthStatus::Valid;
        evidence.capability_status = CapabilityStatus::Ok;
        evidence.quota_status = QuotaStatus::Zero;
        assert_eq!(
            aggregate_route_evidence(&[evidence]),
            RouteAggregate::ValidNoQuota
        );
    }

    #[test]
    fn fake_wins_over_probe_axes() {
        assert_eq!(
            project(
                "LIKELY_FAKE",
                false,
                AuthStatus::Valid,
                CapabilityStatus::Ok,
                QuotaStatus::Has
            ),
            PublicStatus::Fake
        );
        assert_eq!(
            project(
                "CANDIDATE",
                true,
                AuthStatus::Unchecked,
                CapabilityStatus::Unproven,
                QuotaStatus::NotApplicable
            ),
            PublicStatus::Checking
        );
    }
}
