//! Pure evidence ranking and cache-key derivation, ported from
//! `panel/backend/app/verification/persistence.py` and
//! `panel/backend/app/services/credential_service.py` (`bab5024`).
//!
//! Nothing here touches a database. `akc-panel::evidence` owns persistence; this
//! module only answers two questions:
//!
//! 1. How strong is one piece of route evidence?
//!    (`NONE < UNREACHED < REJECTED < VALID < CAPABILITY_PROVEN`)
//! 2. What is the stable identity of that evidence?
//!    (`family | fingerprint | route_key | ADAPTER_VERSION | EVIDENCE_VERSION | options`)
//!
//! The version constants are part of the identity: changing a probe payload or
//! an evidence rule must bump one of them, otherwise a stale cached verdict can
//! be reused.

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::catalog::RouteSpec;
use crate::state::{
    AuthStatus, CapabilityStatus, MODEL_PROBE_METHODS, NO_PROBE_METHODS, QUOTA_PROBE_METHODS,
    RouteEvidence,
};

/// Adapter schema version, frozen at `v2` for every catalog route.
pub const ADAPTER_VERSION: &str = "v2";
/// Evidence rule version. Bump when classification/aggregation semantics change.
pub const EVIDENCE_VERSION: &str = "1";

/// Nothing was proven.
pub const EVIDENCE_NONE: u8 = 0;
/// A rejection with no provider response (`http_status == 0`) or from a quota
/// surface; never reusable as a verdict.
pub const EVIDENCE_UNREACHED: u8 = 1;
/// A real provider rejection from a model probe; the minimum reusable strength.
pub const EVIDENCE_REJECTED: u8 = 2;
/// The provider accepted the credential.
pub const EVIDENCE_VALID: u8 = 3;
/// A model/protocol request succeeded (`AUTH_VALID` + `CAPABILITY_OK`).
pub const EVIDENCE_CAPABILITY_PROVEN: u8 = 4;

/// Only evidence at or above this strength may be reused for a sibling finding.
pub const MIN_REUSABLE_STRENGTH: u8 = EVIDENCE_REJECTED;

/// The full ladder, in ascending order.
pub const EVIDENCE_LADDER: [u8; 5] = [
    EVIDENCE_NONE,
    EVIDENCE_UNREACHED,
    EVIDENCE_REJECTED,
    EVIDENCE_VALID,
    EVIDENCE_CAPABILITY_PROVEN,
];

/// The fields `evidence_strength` reads.
///
/// This is deliberately a plain struct rather than a trait: a panel record, a
/// route evidence value and a plain result dict all project to the same fields
/// without coupling this crate to a storage model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EvidenceFacts<'a> {
    /// Public/internal validation status (`VALID`, `INVALID`, ...).
    pub status: &'a str,
    /// Authentication axis string (`AUTH_VALID`, ...).
    pub auth_status: &'a str,
    /// Capability axis string (`CAPABILITY_OK`, ...).
    pub capability_status: &'a str,
    /// Probe method (`models`, `quota`, `none`, ...).
    pub method: &'a str,
    /// Last HTTP status; `0` means no response arrived.
    pub http_status: u16,
}

impl<'a> EvidenceFacts<'a> {
    /// Build facts from raw values.
    #[must_use]
    pub fn new(
        status: &'a str,
        auth_status: &'a str,
        capability_status: &'a str,
        method: &'a str,
        http_status: u16,
    ) -> Self {
        Self {
            status,
            auth_status,
            capability_status,
            method,
            http_status,
        }
    }

    /// Project route evidence onto the strength inputs.
    ///
    /// The route evidence model does not carry a probe method, so this
    /// projection uses an empty method. A rejected route therefore ranks as
    /// `UNREACHED` (conservative, never reusable). Callers that know the method
    /// should build [`EvidenceFacts`] directly from their result record.
    #[must_use]
    pub fn from_route_evidence(route: &'a RouteEvidence) -> Self {
        let status = if route.auth_ok() && route.capability_ok() {
            "VALID"
        } else if route.invalid() || route.forbidden() {
            "INVALID"
        } else {
            ""
        };
        let http_status = route
            .attempts
            .last()
            .map_or(0, |attempt| attempt.status_code);
        Self {
            status,
            auth_status: route.auth_status.as_str(),
            capability_status: route.capability_status.as_str(),
            method: "",
            http_status,
        }
    }
}

fn status_matches(value: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}

/// Rank one piece of route evidence.
///
/// The single ordering authority. The two rules that prevent false negatives:
///
/// * `http_status == 0` means no request reached the provider, so it can never
///   prove a key is invalid;
/// * a quota endpoint's HTTP status says nothing about the credential, so it
///   cannot prove invalidity either.
#[must_use]
pub fn evidence_strength(facts: &EvidenceFacts<'_>) -> u8 {
    let capability_ok = facts
        .capability_status
        .eq_ignore_ascii_case(CapabilityStatus::Ok.as_str());
    let auth_valid = facts
        .auth_status
        .eq_ignore_ascii_case(AuthStatus::Valid.as_str());
    if capability_ok && auth_valid {
        return EVIDENCE_CAPABILITY_PROVEN;
    }
    if status_matches(
        facts.status,
        &["VALID", "VALID_ACTIVE", "VALID_LIMITED", "VALID_NO_QUOTA"],
    ) {
        return EVIDENCE_VALID;
    }
    if status_matches(facts.status, &["INVALID", "FORBIDDEN"]) {
        let method = facts.method.trim().to_ascii_lowercase();
        let quota_method = QUOTA_PROBE_METHODS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(&method));
        let no_probe = method.is_empty()
            || NO_PROBE_METHODS
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(&method));
        let provider_rejected = facts.http_status > 0 && !quota_method && !no_probe;
        return if provider_rejected {
            EVIDENCE_REJECTED
        } else {
            EVIDENCE_UNREACHED
        };
    }
    EVIDENCE_NONE
}

/// Strength of a route-evidence value (conservative method handling).
#[must_use]
pub fn evidence_strength_for_route(route: &RouteEvidence) -> u8 {
    evidence_strength(&EvidenceFacts::from_route_evidence(route))
}

/// Whether the recorded method/status can prove key validity.
#[must_use]
pub fn verdict_proven(method: &str, http_status: u16) -> bool {
    http_status > 0
        && MODEL_PROBE_METHODS
            .iter()
            .any(|candidate| candidate.eq_ignore_ascii_case(method.trim()))
}

/// Whether evidence at this strength may be reused for a sibling finding.
#[must_use]
pub fn is_reusable_strength(strength: u8) -> bool {
    strength >= MIN_REUSABLE_STRENGTH
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX[(byte >> 4) as usize] as char);
        output.push(HEX[(byte & 0x0f) as usize] as char);
    }
    output
}

fn push_python_string(value: &str, output: &mut String) {
    // `serde_json` escapes exactly what Python's JSON encoder escapes for the
    // characters that matter here, and, like `ensure_ascii=False`, leaves
    // non-ASCII characters as UTF-8.
    output.push_str(&serde_json::to_string(value).unwrap_or_default());
}

/// Serialise JSON the way Python's `json.dumps(..., sort_keys=True,
/// ensure_ascii=False)` does: sorted object keys and `", "` / `": "`
/// separators.
fn push_python_json(value: &Value, output: &mut String) {
    match value {
        Value::Null => output.push_str("null"),
        Value::Bool(true) => output.push_str("true"),
        Value::Bool(false) => output.push_str("false"),
        Value::Number(number) => output.push_str(&number.to_string()),
        Value::String(text) => push_python_string(text, output),
        Value::Array(values) => {
            output.push('[');
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                push_python_json(item, output);
            }
            output.push(']');
        }
        Value::Object(object) => {
            output.push('{');
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    output.push_str(", ");
                }
                push_python_string(key, output);
                output.push_str(": ");
                push_python_json(&object[key], output);
            }
            output.push('}');
        }
    }
}

/// Canonical options JSON used before hashing.
#[must_use]
pub fn canonical_options(options: Option<&Value>) -> String {
    let empty = Value::Object(serde_json::Map::new());
    let value = match options {
        Some(value) if !value.is_null() => value,
        _ => &empty,
    };
    let mut output = String::new();
    push_python_json(value, &mut output);
    output
}

/// First 32 hex characters of `sha256(json.dumps(options or {}, sort_keys=True))`.
#[must_use]
pub fn options_fingerprint(options: Option<&Value>) -> String {
    let canonical = canonical_options(options);
    let digest = Sha256::digest(canonical.as_bytes());
    let full = hex(&digest);
    full.get(..32).unwrap_or(&full).to_owned()
}

/// Evidence cache identity:
/// `sha256(family|fingerprint|route_key|ADAPTER_VERSION|EVIDENCE_VERSION|options)`.
#[must_use]
pub fn evidence_cache_key(
    family: &str,
    fingerprint: &str,
    route_key: &str,
    options: Option<&Value>,
) -> String {
    let payload = format!(
        "{}|{}|{}|{}|{}|{}",
        family,
        fingerprint,
        route_key,
        ADAPTER_VERSION,
        EVIDENCE_VERSION,
        options_fingerprint(options)
    );
    hex(&Sha256::digest(payload.as_bytes()))
}

/// Route identity used by `credentialroute.route_key`.
///
/// Port of `credential_service.py::_route_key`: the first 40 hex characters of
/// `sha256(family|fingerprint|preset_id|region|plan|protocol|base_url|origin)`.
#[must_use]
pub fn route_key(family: &str, fingerprint: &str, route: &RouteSpec) -> String {
    let payload = format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        family,
        fingerprint,
        route.preset_id,
        route.region,
        route.plan,
        route.protocol.as_str(),
        route.base_url,
        route.route_origin.as_str()
    );
    let full = hex(&Sha256::digest(payload.as_bytes()));
    full.get(..40).unwrap_or(&full).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;

    #[test]
    fn ladder_is_single_and_ordered() {
        let cases = [
            (
                EvidenceFacts::new("VALID", "AUTH_VALID", "CAPABILITY_OK", "models", 200),
                EVIDENCE_CAPABILITY_PROVEN,
            ),
            (
                EvidenceFacts::new("VALID", "", "", "quota", 200),
                EVIDENCE_VALID,
            ),
            (
                EvidenceFacts::new("VALID_NO_QUOTA", "", "", "models", 200),
                EVIDENCE_VALID,
            ),
            (
                EvidenceFacts::new("INVALID", "", "", "models", 401),
                EVIDENCE_REJECTED,
            ),
            (
                EvidenceFacts::new("INVALID", "", "", "models", 0),
                EVIDENCE_UNREACHED,
            ),
            (
                EvidenceFacts::new("INVALID", "", "", "quota", 200),
                EVIDENCE_UNREACHED,
            ),
            (
                EvidenceFacts::new("INVALID", "", "", "none", 401),
                EVIDENCE_UNREACHED,
            ),
            (
                EvidenceFacts::new("UNKNOWN", "", "", "none", 0),
                EVIDENCE_NONE,
            ),
        ];
        for (facts, expected) in cases {
            assert_eq!(evidence_strength(&facts), expected, "{facts:?}");
        }
        assert_eq!(MIN_REUSABLE_STRENGTH, EVIDENCE_REJECTED);
        assert!(is_reusable_strength(EVIDENCE_REJECTED));
        assert!(!is_reusable_strength(EVIDENCE_UNREACHED));
    }

    #[test]
    fn route_evidence_projection_is_conservative() {
        let mut route = RouteEvidence::new("p");
        route.checked = true;
        route.auth_status = AuthStatus::Invalid;
        route.attempts = vec![crate::state::ProbeOutcome::new(401)];
        assert_eq!(evidence_strength_for_route(&route), EVIDENCE_UNREACHED);
    }

    #[test]
    fn options_fingerprint_matches_python_golden() {
        let options = json!({
            "mode": "quota",
            "endpoint": "https://example.test/v1/models",
            "headers": {"X-Test": "a b"},
        });
        let canonical = r#"{"endpoint": "https://example.test/v1/models", "headers": {"X-Test": "a b"}, "mode": "quota"}"#;
        assert_eq!(canonical_options(Some(&options)), canonical);
        assert_eq!(
            options_fingerprint(Some(&options)),
            "9ad42c0ff6ce58dec28f8f786d37109a"
        );
        assert_eq!(
            options_fingerprint(None),
            "44136fa355b3678a1146ad16f7e8649e"
        );
        assert_eq!(
            options_fingerprint(Some(&json!({}))),
            options_fingerprint(None)
        );
    }

    #[test]
    fn cache_key_matches_python_golden_and_versions_are_included() {
        let options = json!({
            "mode": "quota",
            "headers": {"X-Test": "a b"},
            "endpoint": "https://example.test/v1/models",
        });
        assert_eq!(
            evidence_cache_key("openai", "fp123", "rk456", Some(&options)),
            "5b7a6b412c4e584ce04673a2d414c04637efb1b435ca7356ccadf7fdae8b4472"
        );
        assert_eq!(
            evidence_cache_key("openai", "fp123", "rk456", None),
            "fd4914bccf0eec6b5b3a98b063622d36469b1bb9791c9532c810c483f6988ff5"
        );
        assert_eq!(ADAPTER_VERSION, "v2");
        assert_eq!(EVIDENCE_VERSION, "1");
    }

    #[test]
    fn route_key_matches_credential_service_golden() {
        let route = crate::catalog::RouteSpec {
            provider_id: "openai".to_owned(),
            family: "openai".to_owned(),
            preset_id: "openai".to_owned(),
            region: String::new(),
            plan: "vendor".to_owned(),
            protocol: crate::catalog::Protocol::OpenAiChat,
            base_url: "https://api.openai.com/v1/chat/completions".to_owned(),
            auth_endpoint: String::new(),
            models_endpoint: String::new(),
            models_unauthenticated: false,
            supported: true,
            route_origin: crate::catalog::RouteOrigin::Official,
            adapter_version: "v2".to_owned(),
        };
        assert_eq!(
            route_key("openai", "fp123", &route),
            "72407de06fc0a0d7b05220ca04b82bffec2ed237"
        );
        let _ = Utc::now();
    }
}
