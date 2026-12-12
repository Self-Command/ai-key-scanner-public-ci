//! Parity tests for the key-variant rules and `matched_variant`.
//!
//! Expected values are copied from the 0.3.0 baseline
//! `src/gitee_key_scan/key_rules.py`.

use akc_keyrules::{
    GENERIC_VARIANTS, KEY_VARIANTS, KeyVariantRule, key_variants_for, matched_variant,
};

/// Python `KEY_VARIANTS` keys, in source order.
const EXPECTED_FAMILY_ORDER: &[&str] = &[
    "openai",
    "anthropic",
    "openrouter",
    "google",
    "minimax",
    "zhipu",
    "groq",
    "xai",
    "huggingface",
    "replicate",
    "fireworks",
    "perplexity",
    "nvidia",
    "aws_bedrock",
    "volcengine",
    "deepseek",
    "qwen",
];

/// Rule count per family, in `EXPECTED_FAMILY_ORDER`.
const EXPECTED_RULE_COUNTS: &[usize] = &[4, 3, 1, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];

/// Exact copy of the flattened Python `KEY_VARIANTS` rules, in source order.
const EXPECTED_KEY_VARIANTS: &[(&str, &str, &str, usize, usize)] = &[
    (
        "openai",
        "project",
        r"sk-proj-(?P<body>[A-Za-z0-9_-]{70,})",
        80,
        260,
    ),
    (
        "openai",
        "service_account",
        r"sk-svcacct-(?P<body>[A-Za-z0-9_-]{70,})",
        80,
        260,
    ),
    (
        "openai",
        "admin",
        r"sk-admin-(?P<body>[A-Za-z0-9_-]{70,})",
        80,
        260,
    ),
    (
        "openai",
        "legacy",
        r"sk-(?P<body>[A-Za-z0-9_-]{32,})",
        35,
        260,
    ),
    (
        "anthropic",
        "api03",
        r"sk-ant-api03-(?P<body>[A-Za-z0-9_-]{80,})",
        95,
        220,
    ),
    (
        "anthropic",
        "oat01",
        r"sk-ant-oat01-(?P<body>[A-Za-z0-9_-]{60,})",
        75,
        220,
    ),
    (
        "anthropic",
        "admin01",
        r"sk-ant-admin01-(?P<body>[A-Za-z0-9_-]{40,})",
        55,
        220,
    ),
    (
        "openrouter",
        "v1",
        r"sk-or-v1-(?P<body>[A-Za-z0-9_-]{32,})",
        42,
        180,
    ),
    ("google", "aiza", r"(?P<body>AIza[A-Za-z0-9_-]{35})", 39, 39),
    (
        "google",
        "aq_ab",
        r"(?P<body>AQ\.Ab[A-Za-z0-9_-]{30,})",
        36,
        220,
    ),
    (
        "minimax",
        "jwt",
        r"(?P<body>eyJ[A-Za-z0-9_.-]{80,})",
        83,
        300,
    ),
    ("minimax", "sk", r"sk-(?P<body>[A-Za-z0-9_-]{24,})", 27, 180),
    (
        "zhipu",
        "id_secret",
        r"(?P<body>[A-Fa-f0-9]{24,32}\.[A-Za-z0-9]{16,64})",
        41,
        100,
    ),
    ("groq", "gsk", r"(?P<body>gsk_[A-Za-z0-9]{40,80})", 44, 90),
    ("xai", "xai", r"(?P<body>xai-[A-Za-z0-9]{20,90})", 24, 120),
    (
        "huggingface",
        "hf",
        r"(?P<body>hf_[A-Za-z0-9]{30,50})",
        33,
        60,
    ),
    (
        "replicate",
        "r8",
        r"(?P<body>r8_[A-Za-z0-9]{30,60})",
        33,
        70,
    ),
    (
        "fireworks",
        "fw",
        r"(?P<body>fw_[A-Za-z0-9]{30,60})",
        33,
        70,
    ),
    (
        "perplexity",
        "pplx",
        r"(?P<body>pplx-[A-Za-z0-9]{30,80})",
        35,
        90,
    ),
    (
        "nvidia",
        "nvapi",
        r"(?P<body>nvapi-[A-Za-z0-9_-]{30,120})",
        36,
        130,
    ),
    (
        "aws_bedrock",
        "access_key",
        r"(?P<body>(?:AKIA|ASIA)[0-9A-Z]{16})",
        20,
        20,
    ),
    (
        "volcengine",
        "ark",
        r"(?P<body>ark-[0-9a-fA-F-]{36}-[A-Za-z0-9_-]{8,})",
        48,
        120,
    ),
    (
        "deepseek",
        "sk_hex",
        r"sk-(?P<body>[0-9a-fA-F]{32,64})",
        35,
        67,
    ),
    (
        "qwen",
        "sk",
        r"sk-(?:ws-)?(?P<body>[A-Za-z0-9_-]{24,})",
        27,
        180,
    ),
];

/// Exact copy of Python `GENERIC_VARIANTS`, in source order.
const EXPECTED_GENERIC_VARIANTS: &[(&str, &str, &str, usize, usize)] = &[
    ("generic", "sk", r"sk-(?P<body>[A-Za-z0-9_-]{20,})", 23, 300),
    (
        "generic",
        "jwt",
        r"(?P<body>eyJ[A-Za-z0-9_.-]{60,})",
        63,
        300,
    ),
    (
        "generic",
        "hex_pair",
        r"(?P<body>[a-fA-F0-9]{24,32}\.[A-Za-z0-9]{16,64})",
        41,
        100,
    ),
    ("generic", "alnum", r"(?P<body>[A-Za-z0-9_-]{24,})", 24, 300),
];

fn all_rules() -> impl Iterator<Item = &'static KeyVariantRule> {
    KEY_VARIANTS
        .iter()
        .flat_map(|(_, rules)| rules.iter())
        .chain(GENERIC_VARIANTS.iter())
}

fn rule_fields(rule: &KeyVariantRule) -> (&'static str, &'static str, &'static str, usize, usize) {
    (
        rule.family,
        rule.variant,
        rule.pattern,
        rule.min_length,
        rule.max_length,
    )
}

#[test]
fn key_variant_counts_match_python_exports() {
    // Python: len(KEY_VARIANTS) == 17, sum(len(rules)) == 24,
    // len(GENERIC_VARIANTS) == 4.
    assert_eq!(KEY_VARIANTS.len(), 17);
    assert_eq!(
        KEY_VARIANTS
            .iter()
            .map(|(_, rules)| rules.len())
            .sum::<usize>(),
        24
    );
    assert_eq!(GENERIC_VARIANTS.len(), 4);
    assert_eq!(all_rules().count(), 24 + 4);
}

#[test]
fn key_variant_family_order_matches_python() {
    let families: Vec<&str> = KEY_VARIANTS.iter().map(|(family, _)| *family).collect();
    assert_eq!(families.as_slice(), EXPECTED_FAMILY_ORDER);
}

#[test]
fn key_variant_rule_counts_per_family_match_python() {
    let counts: Vec<usize> = KEY_VARIANTS.iter().map(|(_, rules)| rules.len()).collect();
    assert_eq!(counts.as_slice(), EXPECTED_RULE_COUNTS);
}

#[test]
fn key_variant_data_matches_python_source() {
    let actual: Vec<_> = KEY_VARIANTS
        .iter()
        .flat_map(|(_, rules)| rules.iter())
        .map(rule_fields)
        .collect();
    assert_eq!(actual.as_slice(), EXPECTED_KEY_VARIANTS);
}

#[test]
fn generic_variant_data_matches_python_source() {
    let actual: Vec<_> = GENERIC_VARIANTS.iter().map(rule_fields).collect();
    assert_eq!(actual.as_slice(), EXPECTED_GENERIC_VARIANTS);
}

#[test]
fn production_rules_leave_body_pattern_empty() {
    for rule in all_rules() {
        assert_eq!(
            rule.body_pattern, "",
            "rule {}/{} sets body_pattern",
            rule.family, rule.variant
        );
    }
}

#[test]
fn matched_variant_matches_python_results() {
    let cases = [
        // OpenAI: rule order matters; a short `sk-proj-` key falls through to
        // the legacy rule because the project rule's `min_length` is 80.
        (
            format!("sk-proj-{}", "A".repeat(72)),
            "openai",
            Some("project"),
        ),
        (
            format!("sk-proj-{}", "A".repeat(71)),
            "openai",
            Some("legacy"),
        ),
        (
            format!("sk-svcacct-{}", "A".repeat(72)),
            "openai",
            Some("service_account"),
        ),
        (
            format!("sk-admin-{}", "A".repeat(72)),
            "openai",
            Some("admin"),
        ),
        (format!("sk-{}", "A".repeat(32)), "openai", Some("legacy")),
        // Anthropic variants have length windows beyond their patterns.
        (
            format!("sk-ant-api03-{}", "A".repeat(82)),
            "anthropic",
            Some("api03"),
        ),
        (
            format!("sk-ant-api03-{}", "A".repeat(80)),
            "anthropic",
            None,
        ),
        (
            format!("sk-ant-oat01-{}", "A".repeat(62)),
            "anthropic",
            Some("oat01"),
        ),
        (
            format!("sk-ant-oat01-{}", "A".repeat(60)),
            "anthropic",
            None,
        ),
        (
            format!("sk-ant-admin01-{}", "A".repeat(40)),
            "anthropic",
            Some("admin01"),
        ),
        (
            format!("sk-ant-admin01-{}", "A".repeat(39)),
            "anthropic",
            None,
        ),
        // OpenRouter, Google, MiniMax, Zhipu.
        (
            format!("sk-or-v1-{}", "A".repeat(33)),
            "openrouter",
            Some("v1"),
        ),
        (format!("sk-or-v1-{}", "A".repeat(32)), "openrouter", None),
        (format!("AIza{}", "A".repeat(35)), "google", Some("aiza")),
        (format!("AQ.Ab{}", "A".repeat(31)), "google", Some("aq_ab")),
        (format!("AQ.Ab{}", "A".repeat(30)), "google", None),
        (format!("eyJ{}", "a".repeat(80)), "minimax", Some("jwt")),
        (format!("sk-{}", "A".repeat(32)), "minimax", Some("sk")),
        (
            format!("{}.{}", "a".repeat(24), "B".repeat(16)),
            "zhipu",
            Some("id_secret"),
        ),
        (
            format!("{}.{}", "a".repeat(24), "B".repeat(16)),
            "",
            Some("hex_pair"),
        ),
        // Vendors with fixed-width bodies.
        (format!("gsk_{}", "A".repeat(40)), "groq", Some("gsk")),
        (format!("xai-{}", "a".repeat(20)), "xai", Some("xai")),
        (format!("XAI-{}", "A".repeat(20)), "xai", None),
        (format!("hf_{}", "A".repeat(30)), "huggingface", Some("hf")),
        (format!("r8_{}", "A".repeat(30)), "replicate", Some("r8")),
        (format!("fw_{}", "A".repeat(30)), "fireworks", Some("fw")),
        (
            format!("pplx-{}", "A".repeat(30)),
            "perplexity",
            Some("pplx"),
        ),
        (format!("nvapi-{}", "A".repeat(30)), "nvidia", Some("nvapi")),
        (
            format!("AKIA{}", "0".repeat(16)),
            "aws_bedrock",
            Some("access_key"),
        ),
        (format!("akia{}", "0".repeat(16)), "aws_bedrock", None),
        (
            format!("ark-{}-{}", "0".repeat(36), "A".repeat(8)),
            "volcengine",
            Some("ark"),
        ),
        (format!("sk-{}", "a".repeat(32)), "deepseek", Some("sk_hex")),
        (format!("sk-{}", "A".repeat(32)), "qwen", Some("sk")),
        (format!("sk-ws-{}", "A".repeat(24)), "qwen", Some("sk")),
        // Generic rules, including their order and minimum lengths.
        (format!("eyJ{}", "a".repeat(60)), "", Some("jwt")),
        ("A".repeat(24), "", Some("alnum")),
        ("A".repeat(23), "", None),
        (format!("sk-{}", "A".repeat(20)), "", Some("sk")),
        // Unknown families fall back to the generic rules; a known family that
        // simply does not match never does.
        (
            format!("AIza{}", "A".repeat(35)),
            "myprovider",
            Some("alnum"),
        ),
        (format!("AIza{}", "A".repeat(35)), "openai", None),
        (format!("AIza{}", "A".repeat(35)), "moonshot", Some("alnum")),
        (format!("sk-{}", "A".repeat(32)), "myprovider", Some("sk")),
        (format!("sk-{}", "A".repeat(32)), "dashscope", Some("sk")),
    ];
    for (key, family, expected) in cases {
        assert_eq!(
            matched_variant(&key, family).map(|rule| rule.variant),
            expected,
            "key len={} family={family:?}",
            key.len()
        );
    }
}

#[test]
fn matched_variant_accepts_aliases_and_case() {
    let google_key = format!("AIza{}", "A".repeat(35));
    assert_eq!(
        matched_variant(&google_key, "gemini").map(|rule| rule.variant),
        Some("aiza")
    );
    assert_eq!(
        matched_variant(&google_key, "google_ai").map(|rule| rule.variant),
        Some("aiza")
    );
    assert_eq!(
        matched_variant(&google_key, "GEMINI").map(|rule| rule.variant),
        Some("aiza")
    );

    let qwen_key = format!("sk-ws-{}", "A".repeat(24));
    assert_eq!(
        matched_variant(&qwen_key, "qwen-cn").map(|rule| rule.variant),
        Some("sk")
    );
}

#[test]
fn matched_variant_returns_full_rule_data() {
    let key = format!("AIza{}", "A".repeat(35));
    let rule = matched_variant(&key, "google").expect("google key matches aiza");

    assert_eq!(rule.family, "google");
    assert_eq!(rule.variant, "aiza");
    assert_eq!(rule.pattern, r"(?P<body>AIza[A-Za-z0-9_-]{35})");
    assert_eq!(rule.min_length, 39);
    assert_eq!(rule.max_length, 39);
    assert_eq!(rule.body_pattern, "");
    assert!(rule.matches(&key));
}

#[test]
fn key_variant_rule_matches_applies_length_and_fullmatch() {
    let google = key_variants_for("google").expect("google has variants");
    let aiza = google
        .iter()
        .find(|rule| rule.variant == "aiza")
        .expect("google/aiza exists");

    assert!(aiza.matches(&format!("AIza{}", "A".repeat(35))));
    // Python checks the length window before the regex.
    assert!(!aiza.matches(&format!("AIza{}", "A".repeat(34))));
    assert!(!aiza.matches(&format!("AIza{}", "A".repeat(36))));
    // `re.fullmatch`: prefixes and suffixes are not tolerated.
    assert!(!aiza.matches(&format!("xAIza{}", "A".repeat(35))));
    assert!(!aiza.matches(&format!("AIza{}-", "A".repeat(35))));
}

#[test]
fn short_proj_key_still_resolves_through_legacy_rule() {
    // Guards the Python rule order: `project` requires 80 characters, so a
    // 79-character `sk-proj-` key is classified as OpenAI `legacy`.
    let key = format!("sk-proj-{}", "A".repeat(71));
    assert_eq!(key.len(), 79);
    assert_eq!(
        matched_variant(&key, "openai").map(|rule| rule.variant),
        Some("legacy")
    );
}
