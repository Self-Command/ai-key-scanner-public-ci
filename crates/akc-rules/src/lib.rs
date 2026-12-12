//! Detection-rule engine for ai-key-scanner.
//!
//! This crate owns the frozen 0.3.0 rule set (`data/rules.json`) and the
//! matching semantics of Python's `Scanner.scan_text`:
//!
//! * [`RuleSet::load_default`] parses the embedded 72 rules, compiles the 18
//!   distinct patterns once and validates the frozen counts (72 rules / 71
//!   providers / 18 patterns / 55 generic `sk-` rules).
//! * Patterns keep Python's negative lookbehind/lookahead in the JSON. The
//!   engine strips the leading `(?<![CLASS])` and trailing `(?![CLASS])` and
//!   applies the equivalent adjacent-character checks after matching. Any other
//!   lookaround is a load error, never silently ignored.
//! * [`RuleSet::scan_text`] returns raw [`RuleMatch`] values in 0.3.0 order.
//!   Fake-key filtering, candidate policy, deduplication, line numbers and
//!   redaction are deliberately left to the scan/classify layers.
//!
//! # Byte offsets
//!
//! `start`/`end` are UTF-8 byte offsets, not Python character offsets, because
//! SPEC §4 makes the scan byte-oriented. All frozen patterns are ASCII-only, so
//! a match's byte length equals its Python `len()`. Fixed ASCII test corpora
//! therefore produce byte-for-byte identical `raw_key` values on both sides.
//!
//! # Example
//!
//! ```
//! use akc_rules::RuleSet;
//!
//! let rules = RuleSet::load_default().expect("frozen rules compile");
//! let key = format!("sk-{}", "A".repeat(24));
//! let text = format!("DEEPSEEK_API_KEY = {key}");
//! let matches = rules.scan_text(&text, "");
//! assert_eq!(matches.len(), 1);
//! assert_eq!(matches[0].provider, "deepseek");
//! assert_eq!(matches[0].raw_key, key);
//! ```

#![forbid(unsafe_code)]

mod boundary;
mod engine;
mod loader;

pub use engine::{CONTEXT_WINDOW, MAX_RAW_KEY_BYTES, RuleMatch};
pub use loader::{GENERIC_SK_PATTERN, Rule, RuleError, RuleSet, RuleSource};
