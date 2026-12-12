//! Vendor families and key-shape variants, ported from the 0.3.0 baseline
//! (`src/gitee_key_scan/key_rules.py`, 298 lines).
//!
//! The crate is deliberately IO-free: everything is static data plus
//! process-wide, lazily compiled regular expressions. It never touches the
//! network, a database or the filesystem.
//!
//! # Parity with the Python baseline
//!
//! * [`PROVIDER_FAMILIES`], [`KEY_VARIANTS`] and [`GENERIC_VARIANTS`] keep the
//!   same entries in the same order as the Python module.
//! * [`KeyVariantRule`] mirrors the frozen Python dataclass field for field, and
//!   [`KeyVariantRule::matches`] applies the same length, `re.fullmatch` and
//!   body checks.
//! * [`matched_variant`] and [`infer_provider_from_key`] mirror the functions of
//!   the same name, including rule order.
//!
//! One signature is deliberately different: [`canonical_family`] returns
//! `Option<&'static str>` and reports `None` for providers outside the
//! catalogue, whereas Python returns the lowercased input. Use
//! [`canonical_family_or_self`] when the Python fallback is required.
//!
//! Length limits are compared against the UTF-8 byte length. Every pattern is
//! ASCII-only, so this cannot change whether a key matches.

use std::sync::LazyLock;

use regex::Regex;

/// Provider aliases mapped to canonical families.
///
/// The exact counterpart of Python `PROVIDER_FAMILIES`: 22 aliases in source
/// order, resolving to 12 distinct families.
pub static PROVIDER_FAMILIES: &[(&str, &str)] = &[
    ("dashscope", "qwen"),
    ("google_ai", "google"),
    ("gemini", "google"),
    ("zai", "zhipu"),
    ("volcengine_ark", "volcengine"),
    ("volcengine-decision", "volcengine"),
    ("moonshot-cn", "moonshot"),
    ("kimi-code-cn", "kimi-code"),
    ("minimax-cn", "minimax"),
    ("stepfun-cn", "stepfun"),
    ("qwen-cn", "qwen"),
    ("qwen-token-plan", "qwen"),
    ("bailian-token-plan", "qwen"),
    ("alibaba-token-plan", "qwen"),
    ("qwencloud-token-plan", "qwen"),
    ("qwencloud", "qwen"),
    ("bailian-decision", "qwen"),
    ("qwen-decision", "qwen"),
    ("bedrock-mantle", "bedrock"),
    ("fireworks-nexus", "fireworks"),
    ("vercel-jev", "vercel"),
    ("cloudflare-jev", "cloudflare"),
];

/// Every canonical family known to this crate, sorted.
///
/// This is the union of the [`PROVIDER_FAMILIES`] targets, the families that
/// only appear in [`KEY_VARIANTS`], and the `generic` pseudo-family used by
/// [`GENERIC_VARIANTS`]. It exists so callers can tell a mapped family from an
/// arbitrary provider string; Python has no equivalent because
/// `canonical_family` never fails.
pub static FAMILIES: &[&str] = &[
    "anthropic",
    "aws_bedrock",
    "bedrock",
    "cloudflare",
    "deepseek",
    "fireworks",
    "generic",
    "google",
    "groq",
    "huggingface",
    "kimi-code",
    "minimax",
    "moonshot",
    "nvidia",
    "openai",
    "openrouter",
    "perplexity",
    "qwen",
    "replicate",
    "stepfun",
    "vercel",
    "volcengine",
    "xai",
    "zhipu",
];

/// One accepted key shape for a family.
///
/// Field-for-field port of the frozen Python dataclass. `pattern` is a regular
/// expression that must match the whole key; the optional `body_pattern` must
/// then match the pattern's `body` capture (Python leaves it empty for every
/// rule that ships today).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyVariantRule {
    /// Canonical family this variant belongs to.
    pub family: &'static str,
    /// Short, stable variant name within the family.
    pub variant: &'static str,
    /// Regular expression matched with `re.fullmatch` semantics.
    pub pattern: &'static str,
    /// Minimum accepted key length, inclusive.
    pub min_length: usize,
    /// Maximum accepted key length, inclusive.
    pub max_length: usize,
    /// Optional regular expression matched against the `body` capture; `""`
    /// means no additional constraint.
    pub body_pattern: &'static str,
}

impl KeyVariantRule {
    /// Builds a rule without a body constraint.
    pub const fn new(
        family: &'static str,
        variant: &'static str,
        pattern: &'static str,
        min_length: usize,
        max_length: usize,
    ) -> Self {
        Self {
            family,
            variant,
            pattern,
            min_length,
            max_length,
            body_pattern: "",
        }
    }

    /// Sets [`body_pattern`](Self::body_pattern).
    pub const fn with_body_pattern(mut self, body_pattern: &'static str) -> Self {
        self.body_pattern = body_pattern;
        self
    }

    /// Returns whether `key` matches this variant.
    ///
    /// Mirrors Python `KeyVariantRule.matches`: the length window is checked
    /// first, then the whole key must match [`pattern`](Self::pattern); when
    /// [`body_pattern`](Self::body_pattern) is set, the `body` capture must
    /// match it as well.
    ///
    /// The regexes are compiled per call. Use [`matched_variant`] for repeated
    /// lookups, which reuses process-wide compiled rules. A rule whose pattern
    /// is not a valid regular expression never matches.
    ///
    /// ```
    /// use akc_keyrules::KeyVariantRule;
    ///
    /// let rule = KeyVariantRule::new("google", "aiza", r"(?P<body>AIza[A-Za-z0-9_-]{35})", 39, 39);
    /// assert!(rule.matches(&format!("AIza{}", "A".repeat(35))));
    /// assert!(!rule.matches("AIza"));
    /// ```
    pub fn matches(&self, key: &str) -> bool {
        CompiledRule::compile(self).is_ok_and(|rule| rule.matches(key))
    }
}

/// Family-specific variant rules, keyed by canonical family.
///
/// The exact counterpart of Python `KEY_VARIANTS`: 17 families and 24 rules in
/// source order. Rule order is significant; [`matched_variant`] returns the
/// first match.
pub static KEY_VARIANTS: &[(&str, &[KeyVariantRule])] = &[
    (
        "openai",
        &[
            KeyVariantRule::new(
                "openai",
                "project",
                r"sk-proj-(?P<body>[A-Za-z0-9_-]{70,})",
                80,
                260,
            ),
            KeyVariantRule::new(
                "openai",
                "service_account",
                r"sk-svcacct-(?P<body>[A-Za-z0-9_-]{70,})",
                80,
                260,
            ),
            KeyVariantRule::new(
                "openai",
                "admin",
                r"sk-admin-(?P<body>[A-Za-z0-9_-]{70,})",
                80,
                260,
            ),
            KeyVariantRule::new(
                "openai",
                "legacy",
                r"sk-(?P<body>[A-Za-z0-9_-]{32,})",
                35,
                260,
            ),
        ],
    ),
    (
        "anthropic",
        &[
            KeyVariantRule::new(
                "anthropic",
                "api03",
                r"sk-ant-api03-(?P<body>[A-Za-z0-9_-]{80,})",
                95,
                220,
            ),
            KeyVariantRule::new(
                "anthropic",
                "oat01",
                r"sk-ant-oat01-(?P<body>[A-Za-z0-9_-]{60,})",
                75,
                220,
            ),
            KeyVariantRule::new(
                "anthropic",
                "admin01",
                r"sk-ant-admin01-(?P<body>[A-Za-z0-9_-]{40,})",
                55,
                220,
            ),
        ],
    ),
    (
        "openrouter",
        &[KeyVariantRule::new(
            "openrouter",
            "v1",
            r"sk-or-v1-(?P<body>[A-Za-z0-9_-]{32,})",
            42,
            180,
        )],
    ),
    (
        "google",
        &[
            KeyVariantRule::new("google", "aiza", r"(?P<body>AIza[A-Za-z0-9_-]{35})", 39, 39),
            KeyVariantRule::new(
                "google",
                "aq_ab",
                r"(?P<body>AQ\.Ab[A-Za-z0-9_-]{30,})",
                36,
                220,
            ),
        ],
    ),
    (
        "minimax",
        &[
            KeyVariantRule::new(
                "minimax",
                "jwt",
                r"(?P<body>eyJ[A-Za-z0-9_.-]{80,})",
                83,
                300,
            ),
            KeyVariantRule::new("minimax", "sk", r"sk-(?P<body>[A-Za-z0-9_-]{24,})", 27, 180),
        ],
    ),
    (
        "zhipu",
        &[KeyVariantRule::new(
            "zhipu",
            "id_secret",
            r"(?P<body>[A-Fa-f0-9]{24,32}\.[A-Za-z0-9]{16,64})",
            41,
            100,
        )],
    ),
    (
        "groq",
        &[KeyVariantRule::new(
            "groq",
            "gsk",
            r"(?P<body>gsk_[A-Za-z0-9]{40,80})",
            44,
            90,
        )],
    ),
    (
        "xai",
        &[KeyVariantRule::new(
            "xai",
            "xai",
            r"(?P<body>xai-[A-Za-z0-9]{20,90})",
            24,
            120,
        )],
    ),
    (
        "huggingface",
        &[KeyVariantRule::new(
            "huggingface",
            "hf",
            r"(?P<body>hf_[A-Za-z0-9]{30,50})",
            33,
            60,
        )],
    ),
    (
        "replicate",
        &[KeyVariantRule::new(
            "replicate",
            "r8",
            r"(?P<body>r8_[A-Za-z0-9]{30,60})",
            33,
            70,
        )],
    ),
    (
        "fireworks",
        &[KeyVariantRule::new(
            "fireworks",
            "fw",
            r"(?P<body>fw_[A-Za-z0-9]{30,60})",
            33,
            70,
        )],
    ),
    (
        "perplexity",
        &[KeyVariantRule::new(
            "perplexity",
            "pplx",
            r"(?P<body>pplx-[A-Za-z0-9]{30,80})",
            35,
            90,
        )],
    ),
    (
        "nvidia",
        &[KeyVariantRule::new(
            "nvidia",
            "nvapi",
            r"(?P<body>nvapi-[A-Za-z0-9_-]{30,120})",
            36,
            130,
        )],
    ),
    (
        "aws_bedrock",
        &[KeyVariantRule::new(
            "aws_bedrock",
            "access_key",
            r"(?P<body>(?:AKIA|ASIA)[0-9A-Z]{16})",
            20,
            20,
        )],
    ),
    (
        "volcengine",
        &[KeyVariantRule::new(
            "volcengine",
            "ark",
            r"(?P<body>ark-[0-9a-fA-F-]{36}-[A-Za-z0-9_-]{8,})",
            48,
            120,
        )],
    ),
    (
        "deepseek",
        &[KeyVariantRule::new(
            "deepseek",
            "sk_hex",
            r"sk-(?P<body>[0-9a-fA-F]{32,64})",
            35,
            67,
        )],
    ),
    (
        "qwen",
        &[KeyVariantRule::new(
            "qwen",
            "sk",
            r"sk-(?:ws-)?(?P<body>[A-Za-z0-9_-]{24,})",
            27,
            180,
        )],
    ),
];

/// Variant rules used when a family has no entry in [`KEY_VARIANTS`].
///
/// The exact counterpart of Python `GENERIC_VARIANTS`, in source order.
pub static GENERIC_VARIANTS: &[KeyVariantRule] = &[
    KeyVariantRule::new("generic", "sk", r"sk-(?P<body>[A-Za-z0-9_-]{20,})", 23, 300),
    KeyVariantRule::new(
        "generic",
        "jwt",
        r"(?P<body>eyJ[A-Za-z0-9_.-]{60,})",
        63,
        300,
    ),
    KeyVariantRule::new(
        "generic",
        "hex_pair",
        r"(?P<body>[a-fA-F0-9]{24,32}\.[A-Za-z0-9]{16,64})",
        41,
        100,
    ),
    KeyVariantRule::new("generic", "alnum", r"(?P<body>[A-Za-z0-9_-]{24,})", 24, 300),
];

/// Maps a provider alias to its canonical family.
///
/// Matching is case-insensitive after trimming surrounding whitespace, exactly
/// like Python's `strip().lower()`. Unknown providers return `None` (Python
/// instead returns the lowercased input; see [`canonical_family_or_self`]).
///
/// ```
/// use akc_keyrules::canonical_family;
///
/// assert_eq!(canonical_family(" DashScope "), Some("qwen"));
/// assert_eq!(canonical_family("Gemini"), Some("google"));
/// assert_eq!(canonical_family("myprovider"), None);
/// ```
pub fn canonical_family(provider: &str) -> Option<&'static str> {
    let value = provider.trim();
    if value.is_empty() {
        return None;
    }
    if let Some((_, family)) = PROVIDER_FAMILIES
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(value))
    {
        return Some(*family);
    }
    FAMILIES
        .iter()
        .copied()
        .find(|family| family.eq_ignore_ascii_case(value))
}

/// Python-compatible variant of [`canonical_family`].
///
/// Returns the canonical family when one is known, and the trimmed, lowercased
/// provider otherwise — the string Python's `canonical_family` would return.
/// Empty input yields an empty string.
///
/// ```
/// use akc_keyrules::canonical_family_or_self;
///
/// assert_eq!(canonical_family_or_self("DashScope"), "qwen");
/// assert_eq!(canonical_family_or_self("MyProvider"), "myprovider");
/// assert_eq!(canonical_family_or_self("  "), "");
/// ```
pub fn canonical_family_or_self(provider: &str) -> String {
    if let Some(family) = canonical_family(provider) {
        return family.to_owned();
    }
    provider.trim().to_lowercase()
}

/// Returns the variant rules registered for `family`, if any.
///
/// Accepts aliases as well as canonical families (`"dashscope"` resolves to the
/// `qwen` rules). Families without family-specific variants — including
/// `generic` — return `None`, which tells [`matched_variant`] to fall back to
/// [`GENERIC_VARIANTS`].
///
/// ```
/// use akc_keyrules::key_variants_for;
///
/// let qwen = key_variants_for("dashscope").expect("dashscope maps to qwen");
/// assert!(qwen.iter().all(|rule| rule.family == "qwen"));
/// assert!(key_variants_for("moonshot").is_none());
/// ```
pub fn key_variants_for(family: &str) -> Option<&'static [KeyVariantRule]> {
    let canonical = canonical_family(family)?;
    KEY_VARIANTS
        .iter()
        .find(|(name, _)| *name == canonical)
        .map(|(_, rules)| *rules)
}

/// A [`KeyVariantRule`] with its regexes compiled.
struct CompiledRule<'a> {
    rule: &'a KeyVariantRule,
    pattern: Regex,
    body_pattern: Option<Regex>,
}

impl<'a> CompiledRule<'a> {
    fn compile(rule: &'a KeyVariantRule) -> Result<Self, regex::Error> {
        Ok(Self {
            rule,
            pattern: Regex::new(&anchored(rule.pattern))?,
            body_pattern: if rule.body_pattern.is_empty() {
                None
            } else {
                Some(Regex::new(&anchored(rule.body_pattern))?)
            },
        })
    }

    fn matches(&self, key: &str) -> bool {
        if key.len() < self.rule.min_length || key.len() > self.rule.max_length {
            return false;
        }
        match &self.body_pattern {
            None => self.pattern.is_match(key),
            Some(body_pattern) => self.pattern.captures(key).is_some_and(|captures| {
                captures
                    .name("body")
                    .is_some_and(|body| body_pattern.is_match(body.as_str()))
            }),
        }
    }
}

/// Wraps a Python pattern in `re.fullmatch` semantics.
fn anchored(pattern: &str) -> String {
    format!(r"\A(?:{pattern})\z")
}

/// Compiles a rule from the crate's own static tables.
///
/// An invalid pattern is a programming error, not a runtime condition: the unit
/// tests assert that every shipped rule compiles.
fn compile_static(rule: &'static KeyVariantRule) -> CompiledRule<'static> {
    CompiledRule::compile(rule).unwrap_or_else(|error| {
        panic!(
            "invalid key variant rule {}/{}: {error}",
            rule.family, rule.variant
        )
    })
}

struct CompiledFamily {
    family: &'static str,
    rules: Vec<CompiledRule<'static>>,
}

static COMPILED_KEY_VARIANTS: LazyLock<Vec<CompiledFamily>> = LazyLock::new(|| {
    KEY_VARIANTS
        .iter()
        .map(|&(family, rules)| CompiledFamily {
            family,
            rules: rules.iter().map(compile_static).collect(),
        })
        .collect()
});

static COMPILED_GENERIC_VARIANTS: LazyLock<Vec<CompiledRule<'static>>> =
    LazyLock::new(|| GENERIC_VARIANTS.iter().map(compile_static).collect());

/// Returns the first variant rule that accepts `key` for `family`.
///
/// Mirrors Python `matched_variant`:
///
/// * the family is canonicalized first (aliases and case are accepted);
/// * a family registered in [`KEY_VARIANTS`] is tried in order, and a miss
///   returns `None` — generic variants are *not* consulted;
/// * only when the family has no registered variants (including the empty
///   string and unknown providers) are [`GENERIC_VARIANTS`] tried in order.
///
/// ```
/// use akc_keyrules::matched_variant;
///
/// let key = format!("AIza{}", "A".repeat(35));
/// assert_eq!(matched_variant(&key, "gemini").map(|rule| rule.variant), Some("aiza"));
/// assert_eq!(matched_variant(&key, "openai"), None);
/// assert_eq!(matched_variant(&key, "").map(|rule| rule.variant), Some("alnum"));
/// ```
pub fn matched_variant(key: &str, family: &str) -> Option<&'static KeyVariantRule> {
    let Some(canonical) = canonical_family(family) else {
        return generic_variant(key);
    };
    let Some(compiled) = COMPILED_KEY_VARIANTS
        .iter()
        .find(|compiled| compiled.family == canonical)
    else {
        return generic_variant(key);
    };
    debug_assert!(!compiled.rules.is_empty(), "family entries are never empty");
    // Python only falls back to generic variants when the family has no entry
    // in KEY_VARIANTS; a family entry that matches nothing yields `None`.
    compiled
        .rules
        .iter()
        .find(|rule| rule.matches(key))
        .map(|rule| rule.rule)
}

/// Matches `key` against [`GENERIC_VARIANTS`] in order.
fn generic_variant(key: &str) -> Option<&'static KeyVariantRule> {
    COMPILED_GENERIC_VARIANTS
        .iter()
        .find(|rule| rule.matches(key))
        .map(|rule| rule.rule)
}

/// Vendor-specific key prefixes used to infer a provider.
///
/// The counterpart of Python `_PROVIDER_PREFIXES`. `(?i)` marks the entries
/// Python compiled with `re.IGNORECASE`; the AWS entry is a full-match pattern.
/// Patterns are compared against the trimmed key, in this order.
static PROVIDER_PREFIXES: &[(&str, &str)] = &[
    (r"\Ask-proj-", "openai"),
    (r"\Ask-svcacct-", "openai"),
    (r"\Ask-admin-", "openai"),
    (r"(?i)\Ask-ant-", "anthropic"),
    (r"(?i)\Ask-or-v1-", "openrouter"),
    (r"\Agsk_", "groq"),
    (r"\Ahf_", "huggingface"),
    (r"\Ar8_", "replicate"),
    (r"\Afw_", "fireworks"),
    (r"(?i)\Applx-", "perplexity"),
    (r"(?i)\Axai-", "xai"),
    (r"\AAIza", "google_ai"),
    (r"\AAQ\.Ab", "google_ai"),
    (r"(?i)\Anvapi-", "nvidia"),
    (r"(?i)\Aark-", "volcengine_ark"),
    (r"\A(?:AKIA|ASIA)[0-9A-Z]{16}\z", "aws_bedrock"),
];

static PROVIDER_PREFIX_MATCHERS: LazyLock<Vec<(&'static str, Regex)>> = LazyLock::new(|| {
    PROVIDER_PREFIXES
        .iter()
        .map(|&(pattern, provider)| {
            let regex = Regex::new(pattern).unwrap_or_else(|error| {
                panic!("invalid provider prefix pattern {pattern:?}: {error}")
            });
            (provider, regex)
        })
        .collect()
});

/// Infers a provider from a vendor-specific key prefix.
///
/// Mirrors Python `infer_provider_from_key`, which returns `""` when the prefix
/// is shared by many vendors; this port returns `None` instead. Generic `sk-`
/// keys stay unresolved because DeepSeek, Moonshot, Qwen and many relay vendors
/// share that prefix, so callers must keep the scanner's contextual provider
/// hint.
///
/// The returned value is a provider id, not necessarily a canonical family
/// (`"google_ai"` is returned for Google keys); pass it through
/// [`canonical_family`] when a family is needed.
///
/// ```
/// use akc_keyrules::infer_provider_from_key;
///
/// assert_eq!(infer_provider_from_key("sk-ant-api03-example"), Some("anthropic"));
/// assert_eq!(infer_provider_from_key("sk-generic-example"), None);
/// ```
pub fn infer_provider_from_key(key: &str) -> Option<&'static str> {
    let value = key.trim();
    if value.is_empty() {
        return None;
    }
    PROVIDER_PREFIX_MATCHERS
        .iter()
        .find(|(_, pattern)| pattern.is_match(value))
        .map(|(provider, _)| *provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_prefix_table_matches_python() {
        // Python: len(_PROVIDER_PREFIXES) == 16.
        assert_eq!(PROVIDER_PREFIXES.len(), 16);
        assert_eq!(PROVIDER_PREFIX_MATCHERS.len(), PROVIDER_PREFIXES.len());
    }

    #[test]
    fn every_static_pattern_compiles() {
        let rules = KEY_VARIANTS
            .iter()
            .flat_map(|(_, rules)| rules.iter())
            .chain(GENERIC_VARIANTS.iter());
        for rule in rules {
            CompiledRule::compile(rule).unwrap_or_else(|error| {
                panic!(
                    "invalid key variant rule {}/{}: {error}",
                    rule.family, rule.variant
                )
            });
        }
        for &(pattern, provider) in PROVIDER_PREFIXES {
            Regex::new(pattern)
                .unwrap_or_else(|error| panic!("invalid prefix pattern for {provider}: {error}"));
        }
    }

    #[test]
    fn body_pattern_is_enforced_when_set() {
        static RULE: KeyVariantRule =
            KeyVariantRule::new("test", "upper_body", r"test-(?P<body>[A-Za-z]+)", 5, 32)
                .with_body_pattern("[A-Z]+");
        assert!(RULE.matches("test-ABC"));
        assert!(!RULE.matches("test-abc"));
        assert!(!RULE.matches("test-ABc"));
        assert!(!RULE.matches("test-"));
    }

    #[test]
    fn invalid_pattern_never_matches() {
        static RULE: KeyVariantRule = KeyVariantRule::new("test", "broken", r"(unclosed", 1, 32);
        assert!(!RULE.matches("anything"));
    }

    #[test]
    fn length_bounds_are_inclusive() {
        static RULE: KeyVariantRule = KeyVariantRule::new("test", "digits", r"[0-9]+", 4, 6);
        assert!(!RULE.matches("123"));
        assert!(RULE.matches("1234"));
        assert!(RULE.matches("123456"));
        assert!(!RULE.matches("1234567"));
    }
}
