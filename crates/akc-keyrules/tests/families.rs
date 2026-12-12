//! Parity tests for the provider-family catalogue and canonicalization.
//!
//! Expected values are copied from the 0.3.0 baseline
//! `src/gitee_key_scan/key_rules.py`.

use std::collections::{BTreeMap, BTreeSet};

use akc_keyrules::{
    FAMILIES, GENERIC_VARIANTS, KEY_VARIANTS, PROVIDER_FAMILIES, canonical_family,
    canonical_family_or_self, key_variants_for,
};

/// Exact copy of Python `PROVIDER_FAMILIES`, in source order.
const EXPECTED_PROVIDER_FAMILIES: &[(&str, &str)] = &[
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

#[test]
fn provider_families_match_python_source() {
    assert_eq!(PROVIDER_FAMILIES, EXPECTED_PROVIDER_FAMILIES);
}

#[test]
fn provider_family_counts_match_python_exports() {
    // Python: len(PROVIDER_FAMILIES) == 22
    assert_eq!(PROVIDER_FAMILIES.len(), 22);

    // Python: len(set(PROVIDER_FAMILIES.values())) == 12
    let distinct: BTreeSet<&str> = PROVIDER_FAMILIES
        .iter()
        .map(|(_, family)| *family)
        .collect();
    assert_eq!(distinct.len(), 12);
}

#[test]
fn alias_distribution_matches_python() {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, family) in PROVIDER_FAMILIES {
        *counts.entry(family).or_default() += 1;
    }

    let expected = [
        ("qwen", 9),
        ("google", 2),
        ("volcengine", 2),
        ("zhipu", 1),
        ("moonshot", 1),
        ("kimi-code", 1),
        ("minimax", 1),
        ("stepfun", 1),
        ("bedrock", 1),
        ("fireworks", 1),
        ("vercel", 1),
        ("cloudflare", 1),
    ];
    assert_eq!(counts.len(), expected.len());
    for (family, count) in expected {
        assert_eq!(counts.get(family), Some(&count), "family {family}");
    }
    assert_eq!(counts.values().sum::<usize>(), 22);
}

#[test]
fn canonical_family_catalogue_is_complete_and_sorted() {
    // 12 alias targets + 11 variant-only families + the `generic` pseudo-family.
    assert_eq!(FAMILIES.len(), 24);

    let mut sorted = FAMILIES.to_vec();
    sorted.sort_unstable();
    assert_eq!(sorted.as_slice(), FAMILIES, "FAMILIES must stay sorted");

    let known: BTreeSet<&str> = FAMILIES.iter().copied().collect();
    assert_eq!(known.len(), FAMILIES.len(), "FAMILIES has duplicates");

    for (alias, family) in PROVIDER_FAMILIES {
        assert_eq!(canonical_family(alias), Some(*family));
        assert!(
            known.contains(*family),
            "alias {alias:?} maps to unknown family {family:?}"
        );
    }
    for family in FAMILIES {
        assert_eq!(canonical_family(family), Some(*family));
    }
}

#[test]
fn every_rule_family_is_a_canonical_family() {
    let known: BTreeSet<&str> = FAMILIES.iter().copied().collect();
    for (family, rules) in KEY_VARIANTS {
        assert!(known.contains(*family), "unknown family {family:?}");
        assert!(
            rules.iter().all(|rule| rule.family == *family),
            "rule family mismatch under {family:?}"
        );
    }
    for rule in GENERIC_VARIANTS {
        let family = rule.family;
        assert!(known.contains(family), "unknown family {family:?}");
    }
}

#[test]
fn known_provider_aliases_map_to_expected_families() {
    let cases = [
        ("dashscope", "qwen"),
        ("google_ai", "google"),
        ("gemini", "google"),
        ("zai", "zhipu"),
        ("volcengine-decision", "volcengine"),
        ("qwencloud", "qwen"),
        ("bedrock-mantle", "bedrock"),
        ("vercel-jev", "vercel"),
    ];
    for (provider, family) in cases {
        assert_eq!(
            canonical_family(provider),
            Some(family),
            "provider {provider}"
        );
    }
}

#[test]
fn canonical_family_handles_case_and_whitespace() {
    assert_eq!(canonical_family(" DashScope "), Some("qwen"));
    assert_eq!(canonical_family("GOOGLE_AI"), Some("google"));
    assert_eq!(canonical_family("Gemini"), Some("google"));
    assert_eq!(canonical_family("Qwen-CN"), Some("qwen"));
    assert_eq!(canonical_family("volcengine-decision"), Some("volcengine"));
    assert_eq!(canonical_family("MINIMAX"), Some("minimax"));
    assert_eq!(canonical_family("OpenAI"), Some("openai"));
    assert_eq!(canonical_family("Moonshot"), Some("moonshot"));
    assert_eq!(canonical_family("Generic"), Some("generic"));
}

#[test]
fn unknown_providers_map_to_none() {
    // Python returns the lowercased input for these; the Rust port reports
    // `None` so callers can distinguish "unknown" from "canonical".
    for provider in ["myprovider", "open-ai", "qwen-pro", "ggemini", "", "   "] {
        assert_eq!(canonical_family(provider), None, "provider {provider:?}");
    }
}

#[test]
fn canonical_family_or_self_matches_python_fallback() {
    assert_eq!(canonical_family_or_self(" DashScope "), "qwen");
    assert_eq!(canonical_family_or_self("OPENAI"), "openai");
    assert_eq!(canonical_family_or_self("MyProvider"), "myprovider");
    assert_eq!(canonical_family_or_self(""), "");
    assert_eq!(canonical_family_or_self("   "), "");
}

#[test]
fn key_variants_for_accepts_aliases_and_families() {
    let qwen = key_variants_for("dashscope").expect("dashscope maps to qwen");
    assert!(qwen.iter().all(|rule| rule.family == "qwen"));
    assert_eq!(key_variants_for("qwen"), Some(qwen));
    assert_eq!(key_variants_for("QWEN-CN"), Some(qwen));
    assert_eq!(key_variants_for("gemini"), key_variants_for("google"));

    // Families without family-specific rules return None so that
    // `matched_variant` falls back to the generic rules.
    assert_eq!(key_variants_for("moonshot"), None);
    assert_eq!(key_variants_for("generic"), None);
    assert_eq!(key_variants_for("myprovider"), None);
    assert_eq!(key_variants_for(""), None);
}
