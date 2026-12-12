//! Candidate classification, a direct port of `candidate-policy-v5`.

use serde::{Deserialize, Serialize};

use crate::config::FakeFilterConfig;
use crate::filter_ports::{key_evidence, Verdict};
use crate::legacy::LegacyStatus;
use crate::patterns::classify_context;
use crate::{CandidateClass, ContextClass, KeyVerdict};

/// Version string written on every classified candidate.
pub const FILTER_VERSION: &str = "candidate-policy-v5";

/// Result of classifying one candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidatePolicy {
    /// Trust class: `CANDIDATE`, `CONTEXT_SUSPECT` or `CONFIRMED_FAKE`.
    pub candidate_class: CandidateClass,
    /// Verdict on the key value alone.
    pub key_verdict: KeyVerdict,
    /// Path context label.
    pub context_class: ContextClass,
    /// Stable context flags.
    pub context_flags: Vec<String>,
    /// All v5 evidence, including context flags.
    pub reasons: Vec<String>,
    /// Confidence penalty from the path class.
    pub confidence_penalty: f64,
    /// Legacy status used by reports and the database.
    pub status: LegacyStatus,
    /// Filter revision stored on the finding.
    pub filter_version: String,
}

impl CandidatePolicy {
    /// Apply the scanner's minimum-confidence downgrade.
    pub fn apply_min_confidence(&mut self, confidence: f64, min_confidence: f64) -> bool {
        if self.status != LegacyStatus::Unverified
            || confidence.partial_cmp(&min_confidence) != Some(std::cmp::Ordering::Less)
        {
            return false;
        }
        self.status = LegacyStatus::LowConfidence;
        self.reasons.push("below_min_confidence".to_owned());
        true
    }

    /// Whether the v5 verdict is a confirmed fake.
    pub fn is_confirmed_fake(&self) -> bool {
        self.candidate_class == CandidateClass::ConfirmedFake
    }
}

fn key_verdict(verdict: Verdict) -> KeyVerdict {
    match verdict {
        Verdict::FormatValid => KeyVerdict::FormatValid,
        Verdict::FormatInvalid => KeyVerdict::FormatInvalid,
        Verdict::Placeholder => KeyVerdict::Placeholder,
        Verdict::HeuristicFake => KeyVerdict::HeuristicFake,
    }
}

fn legacy_status(class: CandidateClass, verdict: KeyVerdict) -> LegacyStatus {
    if class != CandidateClass::ConfirmedFake {
        return LegacyStatus::Unverified;
    }
    match verdict {
        KeyVerdict::FormatInvalid => LegacyStatus::InvalidFormat,
        KeyVerdict::Placeholder => LegacyStatus::Placeholder,
        KeyVerdict::HeuristicFake => LegacyStatus::LikelyFake,
        KeyVerdict::FormatValid => LegacyStatus::Unverified,
    }
}

/// Classify one raw key exactly like `candidate_policy.classify_candidate`.
///
/// `line_text` and `context` are retained for call-site compatibility. v5 uses
/// key value, provider hint and path only.
pub fn classify_candidate(
    raw_key: &str,
    path: &str,
    line_text: &str,
    context: &str,
    provider_hint: &str,
    config: &FakeFilterConfig,
) -> CandidatePolicy {
    let _ = (line_text, context);
    let evidence = key_evidence(raw_key, provider_hint, config.min_length);
    let verdict = key_verdict(evidence.verdict);
    if verdict != KeyVerdict::FormatValid {
        let contextual = evidence.reasons.iter().any(|reason| {
            matches!(
                reason.as_str(),
                "non_ai_secret" | "provider_variant_mismatch" | "provider_filter_unavailable"
            )
        });
        if contextual {
            let (context_class, context_flags, penalty) = classify_context(path, config);
            let class = if context_class == ContextClass::None {
                CandidateClass::Candidate
            } else {
                CandidateClass::ContextSuspect
            };
            let mut reasons: Vec<String> = evidence.reasons.clone();
            reasons.extend(context_flags.iter().cloned());
            return CandidatePolicy {
                candidate_class: class,
                key_verdict: verdict,
                context_class,
                context_flags,
                reasons,
                confidence_penalty: penalty,
                status: LegacyStatus::Unverified,
                filter_version: FILTER_VERSION.to_owned(),
            };
        }
        let reasons = evidence.reasons;
        return CandidatePolicy {
            candidate_class: CandidateClass::ConfirmedFake,
            key_verdict: verdict,
            context_class: ContextClass::None,
            context_flags: Vec::new(),
            reasons,
            confidence_penalty: 0.0,
            status: legacy_status(CandidateClass::ConfirmedFake, verdict),
            filter_version: FILTER_VERSION.to_owned(),
        };
    }

    let (context_class, context_flags, confidence_penalty) = classify_context(path, config);
    let candidate_class = if context_class == ContextClass::None {
        CandidateClass::Candidate
    } else {
        CandidateClass::ContextSuspect
    };
    CandidatePolicy {
        candidate_class,
        key_verdict: KeyVerdict::FormatValid,
        context_class,
        context_flags: context_flags.clone(),
        reasons: context_flags,
        confidence_penalty,
        status: LegacyStatus::Unverified,
        filter_version: FILTER_VERSION.to_owned(),
    }
}
