//! Matching semantics ported from 0.3.0 `Scanner.scan_text`.
//!
//! The engine only produces raw rule matches. Fake-key filtering, candidate
//! policy, deduplication, line numbers and redaction belong to later layers;
//! keeping them out here lets the rule layer be differential-tested against the
//! Python scanner's raw rule loop.

use regex::Regex;

use crate::loader::{PatternProgram, RuleSet};

/// Context window in bytes on each side of a match, as in 0.3.0 (`±240`).
pub const CONTEXT_WINDOW: usize = 240;

/// Matches longer than this many bytes are skipped, as in 0.3.0.
///
/// The Python implementation measures characters; every frozen pattern is
/// ASCII-only, so a matched key is ASCII and bytes == characters.
pub const MAX_RAW_KEY_BYTES: usize = 300;

/// Bytes of look-behind checked for the 0.3.0 key-label regex.
const KEY_LABEL_LOOKBEHIND: usize = 180;
/// Bytes of look-ahead checked for the 0.3.0 key-label regex.
const KEY_LABEL_LOOKAHEAD: usize = 80;

/// One raw rule match, before classification and deduplication.
///
/// `start` and `end` are UTF-8 byte offsets into the scanned text, so
/// `text[start..end] == raw_key` (0.3.0 used character offsets; see the crate
/// docs for the byte-oriented contract).
#[derive(Debug, Clone, PartialEq)]
pub struct RuleMatch {
    /// Zero-based index in [`RuleSet::rules`].
    pub rule_index: usize,
    /// Rule provider.
    pub provider: String,
    /// Rule key type.
    pub key_type: String,
    /// Exact matched text (`match.group(0)` in Python).
    pub raw_key: String,
    /// Byte offset where the match starts.
    pub start: usize,
    /// Byte offset just past the match.
    pub end: usize,
    /// Rule confidence before classification penalties.
    pub confidence: f64,
    /// Rule reason code.
    pub match_reason: String,
}

/// A match of one shared pattern, before per-rule fan-out.
struct Hit {
    start: usize,
    end: usize,
    /// `path + "\n" + text[±240]`, computed once per hit when any rule sharing
    /// the pattern needs context.
    context: Option<String>,
    /// 0.3.0 key-label result, computed once per hit when any rule needs it.
    label_ok: Option<bool>,
}

impl RuleSet {
    /// Find every raw rule match in `text`.
    ///
    /// `path` is prepended to the context window exactly like 0.3.0: the
    /// context is `path + "\n" + text[..]` when `path` is non-empty. Results
    /// are ordered like 0.3.0: by rule index, then by match position. No
    /// deduplication or fake-key filtering happens here.
    pub fn scan_text(&self, text: &str, path: &str) -> Vec<RuleMatch> {
        let hits: Vec<Vec<Hit>> = self
            .programs
            .iter()
            .map(|program| program.scan(text, path, &self.key_label))
            .collect();

        let mut matches = Vec::new();
        for (rule_index, rule) in self.rules.iter().enumerate() {
            let program_index = self.rule_programs[rule_index];
            let matcher = &self.matchers[rule_index];
            for hit in &hits[program_index] {
                if matcher.require_context {
                    let (Some(context), Some(set)) =
                        (hit.context.as_deref(), matcher.context.as_ref())
                    else {
                        continue;
                    };
                    if !set.is_match(context) {
                        continue;
                    }
                }
                if matcher.require_key_label && !hit.label_ok.unwrap_or(false) {
                    continue;
                }
                matches.push(RuleMatch {
                    rule_index,
                    provider: rule.provider.clone(),
                    key_type: rule.key_type.clone(),
                    raw_key: text[hit.start..hit.end].to_owned(),
                    start: hit.start,
                    end: hit.end,
                    confidence: rule.confidence,
                    match_reason: rule.match_reason.clone(),
                });
            }
        }
        matches
    }
}

impl PatternProgram {
    /// Run one regex pass and return every non-overlapping match that satisfies
    /// the translated boundary checks, in match order.
    fn scan(&self, text: &str, path: &str, key_label: &Regex) -> Vec<Hit> {
        let mut hits = Vec::new();
        let mut at = 0;
        while at <= text.len() {
            let Some(found) = self.regex.find_at(text, at) else {
                break;
            };
            let (start, end) = (found.start(), found.end());
            if start == end {
                // No frozen pattern can match empty text, but never spin if one
                // is added later.
                at = next_char_boundary(text, start);
                continue;
            }
            if !self.leading_ok(text, start) {
                // Python's lookaround makes this start position not a match and
                // then tries the next character. Every start whose preceding
                // character is in the class fails the same way, so jump over
                // the whole run of class characters instead of restarting the
                // regex once per byte (a 50 KB run would otherwise cost 50 000
                // searches per pattern).
                at = self.skip_leading_reject(text, start);
                continue;
            }
            if !self.trailing_ok(text, end) {
                // Resume one character after `start` rather than after `end`:
                // the rejected span may contain a start the lookaround accepts.
                at = next_char_boundary(text, start);
                continue;
            }
            if end - start <= MAX_RAW_KEY_BYTES {
                hits.push(Hit {
                    start,
                    end,
                    context: self
                        .any_require_context
                        .then(|| context_window(text, path, start, end)),
                    label_ok: self
                        .any_require_label
                        .then(|| key_label_window_matches(text, start, end, key_label)),
                });
            }
            at = end;
        }
        hits
    }

    /// Apply the stripped leading `(?<![CLASS])` check.
    fn leading_ok(&self, text: &str, start: usize) -> bool {
        match &self.leading {
            Some(class) => !text[..start]
                .chars()
                .next_back()
                .is_some_and(|previous| class.matches(previous)),
            None => true,
        }
    }

    /// Apply the stripped trailing `(?![CLASS])` check.
    fn trailing_ok(&self, text: &str, end: usize) -> bool {
        match &self.trailing {
            Some(class) => !text[end..]
                .chars()
                .next()
                .is_some_and(|next| class.matches(next)),
            None => true,
        }
    }

    /// The next start position Python would try after a rejected look-behind.
    ///
    /// The match at `start` was rejected because the character before it is in
    /// the leading class. Every later start inside the same run of class
    /// characters is rejected for the same reason, so resume at the end of the
    /// first character outside the class. When the match body itself begins
    /// with a character outside the class (impossible for the frozen rules but
    /// allowed for a custom set), the next start may be valid and only the
    /// single-character step is safe.
    fn skip_leading_reject(&self, text: &str, start: usize) -> usize {
        let Some(class) = &self.leading else {
            return next_char_boundary(text, start);
        };
        let Some(first) = text[start..].chars().next() else {
            return next_char_boundary(text, start);
        };
        if !class.matches(first) || !class.can_skip() {
            return next_char_boundary(text, start);
        }
        // The first character outside the class is at or after `start`; every
        // start up to and including it is rejected. Resume at the character
        // after it.
        match class.next_outside(text, start) {
            // A character outside the class was found; resume after it. The
            // guard keeps a complement/class disagreement from looping.
            Some(end) if end > start => end,
            Some(_) => next_char_boundary(text, start),
            // No character outside the class follows, so no later start can
            // pass the look-behind.
            None => text.len(),
        }
    }
}

/// Reproduce 0.3.0's `path + "\n" + text[start-240 : end+240]` context.
///
/// Windows are byte-based per SPEC §4; the bounds are clamped inward to char
/// boundaries so the slice is always valid UTF-8.
fn context_window(text: &str, path: &str, start: usize, end: usize) -> String {
    let window_start = floor_char_boundary(text, start.saturating_sub(CONTEXT_WINDOW));
    let window_end = floor_char_boundary(text, end.saturating_add(CONTEXT_WINDOW).min(text.len()));
    let mut context = String::with_capacity(path.len() + 1 + (window_end - window_start));
    if !path.is_empty() {
        context.push_str(path);
        context.push('\n');
    }
    context.push_str(&text[window_start..window_end]);
    context
}

/// Reproduce 0.3.0's key-label window `text[start-180 : end+80]`.
fn key_label_window_matches(text: &str, start: usize, end: usize, key_label: &Regex) -> bool {
    let window_start = floor_char_boundary(text, start.saturating_sub(KEY_LABEL_LOOKBEHIND));
    let window_end = floor_char_boundary(
        text,
        end.saturating_add(KEY_LABEL_LOOKAHEAD).min(text.len()),
    );
    key_label.is_match(&text[window_start..window_end])
}

/// Largest char boundary at or before `index`.
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Smallest char boundary strictly after `from` (or `len + 1` at the end).
fn next_char_boundary(text: &str, from: usize) -> usize {
    let mut next = from + 1;
    while next < text.len() && !text.is_char_boundary(next) {
        next += 1;
    }
    next
}
