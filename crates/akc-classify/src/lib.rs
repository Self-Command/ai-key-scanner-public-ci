//! Fake-key filtering and candidate policy for ai-key-scanner.
//!
//! This crate ports the decision logic of the 0.3.0 baseline
//! (`src/gitee_key_scan/fake_filter.py`) and labels the result with the
//! candidate vocabulary introduced by `candidate_policy.py` at `bab5024`
//! (`CONFIRMED_FAKE` / `CONTEXT_SUSPECT` / `CANDIDATE`, `key_verdict`,
//! `context_class`, `context_flags` and confidence penalties).
//!
//! # Decision order
//!
//! Classification is a short-circuit, exactly like 0.3.0:
//!
//! 1. Key-level checks, in order: minimum length, repeated characters,
//!    placeholder words, sequential characters, placeholder suffix,
//!    `x`-placeholder shape, template reference in the surrounding context,
//!    entropy, character diversity, and the key-level `test`/`demo` marker.
//! 2. If step 1 rejects the key, the result is [`CandidateClass::ConfirmedFake`]
//!    and the path is never inspected. This mirrors `filter_fake`, where the
//!    path checks are unreachable after a key-level verdict.
//! 3. Otherwise the path is evaluated with the 0.3.0 path rules
//!    (`TEST_FIXTURE`, `EXAMPLE`, generated documentation, configured extra
//!    patterns, `SUSPICIOUS`) **and** labelled with the richer
//!    [`ContextClass`] vocabulary (`TEST_FIXTURE`, `EXAMPLE`, `BUILD`, `DOC`,
//!    `SUSPICIOUS`).
//!
//! # Invariants
//!
//! * A path that merely looks like a test, example, build or documentation
//!   file never drops a candidate and never produces
//!   [`CandidateClass::ConfirmedFake`]; it lowers confidence and labels the
//!   candidate [`CandidateClass::ContextSuspect`].
//! * Provider variants are **not** a fake signal. The 0.3.0 filter has no
//!   provider argument and no variant rule, so a key that does not match a
//!   provider hint (for example `hf_...` under an `openai` hint) remains a
//!   candidate. Only key-level evidence can produce `CONFIRMED_FAKE`.
//! * Reasons and confidence penalties are the 0.3.0 values. The richer
//!   `BUILD`/`DOC` labels are additive metadata: 0.3.0 had no confidence
//!   penalty for a plain `build/` path, so [`CandidatePolicy::confidence_penalty`]
//!   stays `0.0` there and the label lives in
//!   [`CandidatePolicy::context_class`] / [`CandidatePolicy::context_flags`].
//! * Length, entropy and diversity are computed over Unicode scalar values,
//!   matching Python `len()`, `Counter` and `set()`. The scanner's rule
//!   patterns are ASCII-only, so this is also byte-compatible for real
//!   matches.
//!
//! # Example
//!
//! ```
//! use akc_classify::{classify_candidate, verdict_to_legacy, FakeFilterConfig};
//!
//! let key = format!("sk-proj-{}", "A1b2C3d4E5f6G7h8".repeat(2));
//! let policy = classify_candidate(
//!     &key,
//!     "tests/fixtures/sample.ts",
//!     "",
//!     "",
//!     "openai",
//!     &FakeFilterConfig::default(),
//! );
//! assert_eq!(policy.candidate_class.as_str(), "CONTEXT_SUSPECT");
//! assert_eq!(policy.key_verdict.as_str(), "FORMAT_VALID");
//! let legacy = verdict_to_legacy(&policy, "tests/fixtures/sample.ts");
//! assert_eq!(legacy.status.as_str(), "UNVERIFIED");
//! assert!(!legacy.is_dropped);
//! assert!((legacy.confidence_penalty - 0.3).abs() < f64::EPSILON);
//! ```

#![forbid(unsafe_code)]

mod config;
mod filter_ports;
mod key_rules;
mod legacy;
mod patterns;
mod policy;

use std::fmt;

use serde::{Deserialize, Serialize};

pub use config::{
    FakeFilterConfig, DEFAULT_DIVERSITY_THRESHOLD, DEFAULT_ENTROPY_THRESHOLD, DEFAULT_MIN_LENGTH,
    DEFAULT_REPEATED_THRESHOLD, PLACEHOLDER_WORDS,
};
pub use key_rules::infer_provider_from_key;
pub use legacy::{verdict_to_legacy, LegacyStatus, LegacyVerdict};
pub use policy::{classify_candidate, CandidatePolicy, FILTER_VERSION};

/// Candidate-discrimination class, using the `bab5024` vocabulary.
///
/// The class answers "how much does the scanner trust this candidate?",
/// independently of the legacy status string reported in reports and the
/// state database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CandidateClass {
    /// No policy has run yet (the [`akc_core::models::Candidate`] default).
    Unclassified,
    /// Key-level evidence marks the value as non-credential: a deterministic
    /// placeholder marker, or a strongly synthetic shape that 0.3.0 already
    /// dropped (`HEURISTIC_FAKE`).
    ConfirmedFake,
    /// The key is plausibly real, but its file context is suspicious.
    ContextSuspect,
    /// No key-level or context-level doubt.
    Candidate,
}

impl CandidateClass {
    /// Stable string stored in reports and the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unclassified => "UNCLASSIFIED",
            Self::ConfirmedFake => "CONFIRMED_FAKE",
            Self::ContextSuspect => "CONTEXT_SUSPECT",
            Self::Candidate => "CANDIDATE",
        }
    }
}

impl fmt::Display for CandidateClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Verdict on the key value itself, before any path context is considered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum KeyVerdict {
    /// The key passed every 0.3.0 key-level check.
    FormatValid,
    /// The key cannot be a credential for a structural reason (too short).
    FormatInvalid,
    /// A placeholder marker or template reference was found inside the key.
    Placeholder,
    /// The key is synthetic-looking but not provably a placeholder.
    HeuristicFake,
}

impl KeyVerdict {
    /// Stable string stored in reports and the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FormatValid => "FORMAT_VALID",
            Self::FormatInvalid => "FORMAT_INVALID",
            Self::Placeholder => "PLACEHOLDER",
            Self::HeuristicFake => "HEURISTIC_FAKE",
        }
    }
}

impl fmt::Display for KeyVerdict {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Where a candidate lives, using the `bab5024` context vocabulary.
///
/// The class is a label; the 0.3.0 decision (status, reasons, penalty) is
/// carried separately by [`CandidatePolicy`] so that this richer taxonomy
/// cannot change which candidates survive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ContextClass {
    /// No known context, or context classification was disabled.
    #[default]
    None,
    /// Test source, test data, specs or fixtures directory.
    TestFixture,
    /// Example/sample configuration files such as `.env.example`.
    Example,
    /// Generated build output such as `dist/`, `build/` or `target/`.
    Build,
    /// Documentation: READMEs, `docs/`, or Markdown/RST files.
    Doc,
    /// Demo, sample, mock, backup, archive, temporary or other suspicious path.
    Suspicious,
}

impl ContextClass {
    /// Stable string stored in reports and the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "NONE",
            Self::TestFixture => "TEST_FIXTURE",
            Self::Example => "EXAMPLE",
            Self::Build => "BUILD",
            Self::Doc => "DOC",
            Self::Suspicious => "SUSPICIOUS",
        }
    }
}

impl fmt::Display for ContextClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}
