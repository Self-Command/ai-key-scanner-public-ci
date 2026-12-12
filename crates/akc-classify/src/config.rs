//! Configuration copied from the 0.3.0 `fake_filter.FakeFilterConfig`.
//!
//! The default values and the placeholder word list are frozen baseline
//! inputs: changing either changes the candidate set, so the tests pin both.

use serde::{Deserialize, Serialize};

/// Words that mark a key as an obvious placeholder, in Python source order.
///
/// The order matters: 0.3.0 returns the first word contained in the lowercased
/// key, so `placeholder_word:{word}` is deterministic.
pub static PLACEHOLDER_WORDS: &[&str] = &[
    "your",
    "example",
    "dummy",
    "placeholder",
    "changeme",
    "replace",
    "redacted",
    "insert",
    "paste",
    "here",
    "fake",
    "sample",
    "xxxx",
    "todo",
];

/// 0.3.0 `FakeFilterConfig.min_length` default.
pub const DEFAULT_MIN_LENGTH: usize = 16;
/// 0.3.0 `FakeFilterConfig.entropy_threshold` default.
pub const DEFAULT_ENTROPY_THRESHOLD: f64 = 2.5;
/// 0.3.0 `FakeFilterConfig.diversity_threshold` default.
pub const DEFAULT_DIVERSITY_THRESHOLD: f64 = 0.32;
/// 0.3.0 `FakeFilterConfig.repeated_threshold` default.
pub const DEFAULT_REPEATED_THRESHOLD: usize = 7;

/// Tunables for fake-key detection.
///
/// Field-for-field equivalent to the 0.3.0 Python dataclass. The path
/// patterns are not fields in 0.3.0 (they are module constants), so they stay
/// private to this crate; only caller-supplied [`Self::extra_path_patterns`]
/// is configurable, exactly like `FakeFilterConfig.extra_path_patterns`.
///
/// `extra_path_patterns` entries are Python-style regular expressions applied
/// with `re.search(pattern, path, re.IGNORECASE)` semantics. An entry that
/// fails to compile is ignored (it never matches); in 0.3.0 the same invalid
/// configuration raised `re.error`, but a scanner must not abort a run because
/// of a bad optional pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FakeFilterConfig {
    /// Minimum accepted Unicode scalar count, inclusive. Below this the key is
    /// `FORMAT_INVALID` (`too_short`).
    pub min_length: usize,
    /// Shannon entropy (base 2) below which the key is `LIKELY_FAKE`.
    pub entropy_threshold: f64,
    /// Distinct-character ratio (`unique / length`) below which a non-hex key
    /// is `LIKELY_FAKE`.
    pub diversity_threshold: f64,
    /// A single character repeated this many times *plus one* is a
    /// placeholder (`repeated_characters`). The default 7 therefore rejects a
    /// run of 8 identical characters.
    pub repeated_threshold: usize,
    /// When true, the 0.3.0 test/example/generated-document/suspicious path
    /// checks are skipped. Configured extra path patterns still apply.
    pub include_test_candidates: bool,
    /// Optional caller-supplied path deny-list (0.3.0 `custom_path`).
    pub extra_path_patterns: Vec<String>,
}

impl Default for FakeFilterConfig {
    fn default() -> Self {
        Self {
            min_length: DEFAULT_MIN_LENGTH,
            entropy_threshold: DEFAULT_ENTROPY_THRESHOLD,
            diversity_threshold: DEFAULT_DIVERSITY_THRESHOLD,
            repeated_threshold: DEFAULT_REPEATED_THRESHOLD,
            include_test_candidates: false,
            extra_path_patterns: Vec::new(),
        }
    }
}
