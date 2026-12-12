//! Rule-set loading: parse `rules.json`, translate lookaround, compile each
//! distinct pattern once, and pre-compile context/key-label checks.

use std::fmt;

use regex::{Regex, RegexBuilder, RegexSet, RegexSetBuilder};
use serde::Deserialize;

use crate::boundary::{self, BoundaryError, CharClass};

/// The generic `sk-` pattern shared by 6 base rules and all 49 Magpie rules.
///
/// The frozen JSON keeps the Python lookbehind; the engine strips it at load
/// time. The constant is exposed so tests and downstream crates can identify
/// the 55 rules that share one compiled matcher.
pub const GENERIC_SK_PATTERN: &str = r"(?<![A-Za-z0-9_-])sk-[A-Za-z0-9_-]{20,}";

/// Python `scanner.KEY_LABEL`, verbatim except for Rust's raw-string quoting.
const KEY_LABEL_PATTERN: &str = r#"(?:^|[^A-Za-z0-9_])(?:api[_-]?key|apikey|secret(?:[_-]?key)?|token|access[_-]?key|auth[_-]?key|credential|private[_-]?key|key)\s*["']?\s*[:=]"#;

const DEFAULT_RULES_JSON: &str = include_str!("../data/rules.json");

/// Frozen 0.3.0 counts, checked when [`RuleSet::load_default`] runs.
const FROZEN_RULE_COUNT: usize = 72;
const FROZEN_PROVIDER_COUNT: usize = 71;
const FROZEN_PATTERN_COUNT: usize = 18;
const FROZEN_GENERIC_SK_COUNT: usize = 55;

/// One detection rule from `rules.json`, in 0.3.0 runtime order.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    /// Provider id (`openai`, `deepseek`, ...).
    pub provider: String,
    /// Rule key type (`api_key`, `project_key`, ...).
    pub key_type: String,
    /// Python `re` pattern, including its leading/trailing lookaround.
    pub pattern: String,
    /// Rule confidence before classification penalties.
    pub confidence: f64,
    /// Whether `context_patterns` must match the scanning context.
    pub require_context: bool,
    /// Whether the 0.3.0 key-label regex must match around the match.
    pub require_key_label: bool,
    /// Python `re` patterns searched case-insensitively in the context.
    pub context_patterns: Vec<String>,
    /// Reason code copied to candidates.
    pub match_reason: String,
    /// Frozen provenance: `base` (23) or `magpie` (49).
    pub source: RuleSource,
}

/// Provenance of a rule in the frozen 0.3.0 rule set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleSource {
    /// One of the 23 hand-written rules from `providers.py`.
    Base,
    /// One of the 49 rules derived from `magpie_presets.json`.
    Magpie,
}

impl RuleSource {
    /// The lowercase string used by `rules.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            RuleSource::Base => "base",
            RuleSource::Magpie => "magpie",
        }
    }
}

impl fmt::Display for RuleSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors raised while loading a rule set.
///
/// A malformed pattern is a hard error, never a silently disabled rule: the
/// scanner must not change its candidate set because the engine cannot express
/// part of a rule.
#[derive(Debug, thiserror::Error)]
pub enum RuleError {
    /// The JSON document does not match the frozen rule schema.
    #[error("rules JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),

    /// A lookaround shape the engine cannot translate to a boundary check.
    #[error(
        "rule {index} ({provider}) pattern {pattern:?} contains an unsupported {kind} at byte \
         {offset}; only a leading `(?<![CLASS])` and a trailing `(?![CLASS])` are translatable"
    )]
    UnsupportedLookaround {
        /// Zero-based rule index.
        index: usize,
        /// Rule provider.
        provider: String,
        /// Original pattern.
        pattern: String,
        /// Lookaround shape.
        kind: &'static str,
        /// Byte offset of the unsupported construct in the translated body.
        offset: usize,
    },

    /// The pattern does not compile with the Rust `regex` crate.
    #[error("rule {index} ({provider}) pattern {pattern:?} does not compile: {source}")]
    Pattern {
        /// Zero-based rule index.
        index: usize,
        /// Rule provider.
        provider: String,
        /// Original pattern.
        pattern: String,
        /// Underlying regex syntax error.
        #[source]
        source: regex::Error,
    },

    /// A translated boundary class itself does not compile.
    #[error(
        "rule {index} ({provider}) boundary class in pattern {pattern:?} does not compile: {source}"
    )]
    BoundaryClass {
        /// Zero-based rule index.
        index: usize,
        /// Rule provider.
        provider: String,
        /// Original pattern.
        pattern: String,
        /// Underlying regex syntax error.
        #[source]
        source: regex::Error,
    },

    /// One `context_patterns` entry does not compile.
    #[error("rule {index} ({provider}) context pattern {pattern:?} does not compile: {source}")]
    ContextPattern {
        /// Zero-based rule index.
        index: usize,
        /// Rule provider.
        provider: String,
        /// Offending context pattern.
        pattern: String,
        /// Underlying regex syntax error.
        #[source]
        source: regex::Error,
    },

    /// The context patterns compile individually but not as a `RegexSet`.
    #[error("rule {index} ({provider}) context patterns do not compile as a set: {source}")]
    ContextSet {
        /// Zero-based rule index.
        index: usize,
        /// Rule provider.
        provider: String,
        /// Underlying regex syntax error.
        #[source]
        source: regex::Error,
    },

    /// The copied 0.3.0 key-label regex does not compile.
    #[error("key label pattern does not compile: {0}")]
    KeyLabel(#[source] regex::Error),

    /// `rules.json` was replaced by a set that violates the frozen contract.
    #[error("frozen rule set invariant violated: expected {expected} {what}, found {found}")]
    Invariant {
        /// What the invariant counts.
        what: &'static str,
        /// Frozen expected value.
        expected: usize,
        /// Value in the loaded document.
        found: usize,
    },
}

/// One compiled matcher shared by every rule with the same pattern.
///
/// `rules.json` has 72 rules but only 18 distinct patterns; compiling per rule
/// would compile the generic `sk-` regex 55 times and scan the text 55 times.
pub(crate) struct PatternProgram {
    pub(crate) pattern: String,
    pub(crate) regex: Regex,
    pub(crate) leading: Option<CharClass>,
    pub(crate) trailing: Option<CharClass>,
    pub(crate) any_require_context: bool,
    pub(crate) any_require_label: bool,
}

/// Per-rule checks evaluated against each hit of the shared pattern.
pub(crate) struct RuleMatcher {
    pub(crate) require_context: bool,
    pub(crate) context: Option<RegexSet>,
    pub(crate) require_key_label: bool,
}

/// A compiled 0.3.0 rule set.
///
/// Loading compiles each distinct pattern once and groups the rules that share
/// it. Scanning then runs one regex pass per distinct pattern and fans the hits
/// out to the rules by context and key label.
pub struct RuleSet {
    pub(crate) rules: Vec<Rule>,
    pub(crate) programs: Vec<PatternProgram>,
    pub(crate) rule_programs: Vec<usize>,
    pub(crate) matchers: Vec<RuleMatcher>,
    pub(crate) key_label: Regex,
}

impl RuleSet {
    /// Load the frozen 0.3.0 rule set embedded in the crate.
    ///
    /// Fails if the JSON no longer holds 72 rules / 71 providers / 18 unique
    /// patterns / 55 generic `sk-` rules, or if any pattern cannot be compiled.
    pub fn load_default() -> Result<Self, RuleError> {
        let set = Self::from_json(DEFAULT_RULES_JSON)?;
        set.check_frozen_invariants()?;
        Ok(set)
    }

    /// Load a rule array from JSON using the frozen schema.
    ///
    /// Unlike [`RuleSet::load_default`], this does not require the frozen
    /// counts; it is meant for tests and for future custom rule files.
    pub fn from_json(json: &str) -> Result<Self, RuleError> {
        let rules: Vec<Rule> = serde_json::from_str(json)?;
        Self::new(rules)
    }

    fn new(rules: Vec<Rule>) -> Result<Self, RuleError> {
        let key_label = RegexBuilder::new(KEY_LABEL_PATTERN)
            .case_insensitive(true)
            .build()
            .map_err(RuleError::KeyLabel)?;

        let mut programs: Vec<PatternProgram> = Vec::new();
        let mut rule_programs = Vec::with_capacity(rules.len());
        let mut matchers = Vec::with_capacity(rules.len());

        for (index, rule) in rules.iter().enumerate() {
            let program_index = match programs
                .iter()
                .position(|program| program.pattern == rule.pattern)
            {
                Some(position) => position,
                None => {
                    let parts =
                        boundary::translate(&rule.pattern).map_err(|error| match error {
                            BoundaryError::Lookaround(issue) => RuleError::UnsupportedLookaround {
                                index,
                                provider: rule.provider.clone(),
                                pattern: rule.pattern.clone(),
                                kind: issue.kind,
                                offset: issue.offset,
                            },
                            BoundaryError::Class { source } => RuleError::BoundaryClass {
                                index,
                                provider: rule.provider.clone(),
                                pattern: rule.pattern.clone(),
                                source,
                            },
                        })?;
                    let regex = Regex::new(&parts.body).map_err(|source| RuleError::Pattern {
                        index,
                        provider: rule.provider.clone(),
                        pattern: rule.pattern.clone(),
                        source,
                    })?;
                    programs.push(PatternProgram {
                        pattern: rule.pattern.clone(),
                        regex,
                        leading: parts.leading,
                        trailing: parts.trailing,
                        any_require_context: false,
                        any_require_label: false,
                    });
                    programs.len() - 1
                }
            };

            let context = if rule.require_context {
                Some(compile_context_set(rule, index)?)
            } else {
                None
            };
            let program = &mut programs[program_index];
            program.any_require_context |= rule.require_context;
            program.any_require_label |= rule.require_key_label;
            matchers.push(RuleMatcher {
                require_context: rule.require_context,
                context,
                require_key_label: rule.require_key_label,
            });
            rule_programs.push(program_index);
        }

        Ok(Self {
            rules,
            programs,
            rule_programs,
            matchers,
            key_label,
        })
    }

    /// The rules in 0.3.0 runtime order.
    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Number of rules (72 for the frozen set).
    pub fn len(&self) -> usize {
        self.rules.len()
    }

    /// Whether the set contains no rules.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Number of distinct compiled patterns (18 for the frozen set).
    pub fn compiled_pattern_count(&self) -> usize {
        self.programs.len()
    }

    /// Index of the shared compiled pattern used by `rule_index`.
    ///
    /// Rules that share a pattern return the same index; e.g. all 55 generic
    /// `sk-` rules map to one program and therefore one regex pass per text.
    pub fn compiled_pattern_index(&self, rule_index: usize) -> Option<usize> {
        self.rule_programs.get(rule_index).copied()
    }

    fn check_frozen_invariants(&self) -> Result<(), RuleError> {
        expect_count("rules", FROZEN_RULE_COUNT, self.rules.len())?;

        let providers: std::collections::BTreeSet<&str> = self
            .rules
            .iter()
            .map(|rule| rule.provider.as_str())
            .collect();
        expect_count("providers", FROZEN_PROVIDER_COUNT, providers.len())?;
        expect_count("unique patterns", FROZEN_PATTERN_COUNT, self.programs.len())?;

        let generic = self
            .rules
            .iter()
            .filter(|rule| rule.pattern == GENERIC_SK_PATTERN)
            .count();
        expect_count("generic sk- rules", FROZEN_GENERIC_SK_COUNT, generic)?;
        Ok(())
    }
}

fn expect_count(what: &'static str, expected: usize, found: usize) -> Result<(), RuleError> {
    if expected == found {
        Ok(())
    } else {
        Err(RuleError::Invariant {
            what,
            expected,
            found,
        })
    }
}

fn compile_context_set(rule: &Rule, index: usize) -> Result<RegexSet, RuleError> {
    // Validate one by one so the error names the offending pattern; a RegexSet
    // build error only reports the combined program.
    for pattern in &rule.context_patterns {
        RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .map_err(|source| RuleError::ContextPattern {
                index,
                provider: rule.provider.clone(),
                pattern: pattern.clone(),
                source,
            })?;
    }
    RegexSetBuilder::new(rule.context_patterns.iter())
        .case_insensitive(true)
        .build()
        .map_err(|source| RuleError::ContextSet {
            index,
            provider: rule.provider.clone(),
            source,
        })
}
