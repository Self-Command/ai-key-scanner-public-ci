//! The 0.3.0 `FakeVerdict` projection.
//!
//! Reports, the state database and the compatibility tests speak the 0.3.0
//! status strings. They are a projection of [`CandidatePolicy`]; the richer
//! classification never replaces them.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::CandidatePolicy;

/// Legacy candidate status, exactly the 0.3.0 status vocabulary.
///
/// [`Self::LowConfidence`] is applied by the scan layer after the rule
/// confidence is adjusted by [`CandidatePolicy::confidence_penalty`]; the
/// other variants are produced directly by classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LegacyStatus {
    /// The candidate survived the fake filter.
    Unverified,
    /// A placeholder marker was found in the key or its context.
    Placeholder,
    /// The key is structurally invalid (too short).
    InvalidFormat,
    /// The key looks synthetic but is not a provable placeholder.
    LikelyFake,
    /// The candidate survived the fake filter but fell below the configured
    /// minimum confidence.
    LowConfidence,
    /// The richer policy's class for a key-level fake.
    ///
    /// 0.3.0 maps every such verdict to one of the four statuses above, so the
    /// current policy never emits this variant; it is kept so the vocabulary
    /// in the design/API contract is complete and can round-trip through the
    /// database and report layers.
    ConfirmedFake,
}

impl LegacyStatus {
    /// Stable string stored in reports and the state database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "UNVERIFIED",
            Self::Placeholder => "PLACEHOLDER",
            Self::InvalidFormat => "INVALID_FORMAT",
            Self::LikelyFake => "LIKELY_FAKE",
            Self::LowConfidence => "LOW_CONFIDENCE",
            Self::ConfirmedFake => "CONFIRMED_FAKE",
        }
    }

    /// Whether the status is dropped from the survivor set.
    ///
    /// The four 0.3.0 dropped statuses come from
    /// [`akc_core::is_dropped_status`] so the scanner, report and panel layers
    /// cannot drift. `CONFIRMED_FAKE` is also non-surviving by definition.
    pub fn is_dropped(self) -> bool {
        match self {
            Self::ConfirmedFake => true,
            status => akc_core::is_dropped_status(status.as_str()),
        }
    }
}

impl fmt::Display for LegacyStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The 0.3.0 `FakeVerdict` plus nothing else.
///
/// Field names match the Python dataclass:
/// `status`, `is_dropped`, `reasons`, `confidence_penalty`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LegacyVerdict {
    /// 0.3.0 status. `LOW_CONFIDENCE` is present when the scan layer applied
    /// the minimum-confidence downgrade to the policy.
    pub status: LegacyStatus,
    /// Whether the status is in the 0.3.0 dropped set.
    pub is_dropped: bool,
    /// 0.3.0 reason codes, in decision order.
    pub reasons: Vec<String>,
    /// 0.3.0 confidence penalty (subtracted from the rule confidence).
    pub confidence_penalty: f64,
}

impl LegacyVerdict {
    /// Apply the 0.3.0 confidence formula for a rule with `base_confidence`.
    ///
    /// Python (`scanner.py`) computes
    /// `max(0.0, round(rule.confidence - penalty, 3))`. This helper mirrors it
    /// so every caller rounds the same way (three decimals, ties to even).
    pub fn adjusted_confidence(&self, base_confidence: f64) -> f64 {
        let adjusted = (base_confidence - self.confidence_penalty).max(0.0);
        round3(adjusted)
    }
}

/// Project a classified candidate onto the 0.3.0 `FakeVerdict` shape.
///
/// `path` is accepted for signature parity with the baseline
/// (`candidate_policy.verdict_to_legacy(verdict, config, path)`, which also
/// ignores its extra arguments); the policy already carries the path-derived
/// verdict.
pub fn verdict_to_legacy(policy: &CandidatePolicy, path: &str) -> LegacyVerdict {
    let _ = path;
    LegacyVerdict {
        status: policy.status,
        is_dropped: policy.status.is_dropped(),
        reasons: policy.reasons.clone(),
        confidence_penalty: policy.confidence_penalty,
    }
}

/// Round to three decimals like Python's `round(value, 3)`.
///
/// Rust's fixed-precision formatting is correctly rounded with ties to even,
/// which matches CPython; `(value * 1000.0).round() / 1000.0` would round ties
/// away from zero and diverge.
fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}
