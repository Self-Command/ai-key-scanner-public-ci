//! Report rendering for the scanner: 0.3.0-compatible CSV, JSON and Markdown.
//!
//! A scan writes three report artifacts: the fixed 22-column `candidates.csv`,
//! the machine-readable `report.json` and the human-readable `report.md`. This
//! crate is responsible for all three and deliberately keeps no opinion about
//! where the bytes go: every writer accepts any [`std::io::Write`] sink.
//!
//! # 0.3.0 compatibility
//!
//! The CSV column list ([`CSV_FIELDS`]), its order, the summary counters and the
//! Markdown section titles mirror `gitee_key_scan.report` from 0.3.0. Reports
//! are cleartext by default (design D11); the caller must ask for `masked = true`
//! for the explicit `--masked` mode. Masking replaces `raw_key` with
//! [`akc_core::mask_key`] and rewrites every occurrence of every candidate key
//! in `line_text`, longest key first, exactly like 0.3.0's masked report pass.
//!
//! # Streaming
//!
//! CSV serialization is written row by row and never builds the table in
//! memory. Masked CSV, JSON and Markdown need the complete raw-key set (for
//! longest-key-first masking) and the aggregate counters before the first row
//! is emitted. Because the input iterator is single-pass, those modes retain
//! references to the caller's candidates (never copies of them) while the
//! serialized output itself is still written incrementally.
//!
//! # Example
//!
//! ```
//! use akc_core::models::Candidate;
//! use akc_report::write_csv;
//!
//! let candidates = vec![Candidate::default()];
//! let mut buffer = Vec::new();
//! write_csv(&mut buffer, &candidates, false).unwrap();
//! ```

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::BTreeSet;

use akc_core::mask_key;
use akc_core::models::Candidate;

pub mod csv;
pub mod json;
pub mod markdown;

pub use csv::{CSV_FIELDS, write_csv};
pub use json::write_json;
pub use markdown::write_markdown;

/// Round a confidence to three decimals like 0.3.0's `round(value, 3)`.
///
/// Rust's fixed-precision float formatting is correctly rounded with ties to
/// even, which matches CPython. Non-finite values are passed through unchanged.
pub(crate) fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}

/// Format a float the way Python's `str(float)` renders a rounded value.
///
/// JSON output keeps floats numeric, but the CSV and Markdown text artifacts
/// must render `1.0` as `"1.0"` (Rust's [`f64::to_string`] would produce `"1"`).
pub(crate) fn format_number(value: f64) -> String {
    let mut rendered = value.to_string();
    if value.is_finite()
        && !rendered.contains('.')
        && !rendered.contains('e')
        && !rendered.contains('E')
    {
        rendered.push_str(".0");
    }
    rendered
}

/// Format a candidate confidence exactly as 0.3.0's CSV/Markdown rows did.
pub(crate) fn format_confidence(value: f64) -> String {
    format_number(round3(value))
}

/// Replacements used to mask `line_text` across a complete candidate set.
///
/// 0.3.0 collects every non-empty raw key, sorts by length descending and then
/// applies `str.replace` for each key in turn. Keeping that order matters when
/// one key is a prefix/substring of another: replacing the short key first
/// would leave a partially masked long key that no longer matches.
#[derive(Debug, Default)]
pub(crate) struct MaskPlan {
    replacements: Vec<(String, String)>,
}

impl MaskPlan {
    /// Build a masking plan from every candidate row in the report.
    pub(crate) fn new(rows: &[&Candidate]) -> Self {
        let mut keys: Vec<&str> = rows
            .iter()
            .map(|candidate| candidate.raw_key.as_str())
            .filter(|key| !key.is_empty())
            .collect();
        keys.sort_unstable_by(|left, right| {
            right
                .chars()
                .count()
                .cmp(&left.chars().count())
                .then_with(|| left.cmp(right))
        });
        keys.dedup();
        Self {
            replacements: keys
                .into_iter()
                .map(|key| (key.to_owned(), mask_key(key)))
                .collect(),
        }
    }

    /// Mask every appearance of every planned key in `line`.
    ///
    /// Returns a borrowed [`Cow`] when no key occurs, so unmasked-ish lines and
    /// empty plans do not allocate.
    pub(crate) fn mask_line<'a>(&self, line: &'a str) -> Cow<'a, str> {
        let mut masked: Cow<'a, str> = Cow::Borrowed(line);
        for (raw, replacement) in &self.replacements {
            if masked.contains(raw.as_str()) {
                masked = Cow::Owned(masked.replace(raw.as_str(), replacement.as_str()));
            }
        }
        masked
    }
}

/// Number of distinct repositories represented in the candidate rows.
///
/// A standalone report only receives findings, not the full scan state, so this
/// is the closest possible value to 0.3.0's `repos_scanned` for `report.json`.
pub(crate) fn distinct_repos(rows: &[&Candidate]) -> u64 {
    rows.iter()
        .map(|candidate| candidate.repo.as_str())
        .collect::<BTreeSet<_>>()
        .len() as u64
}
