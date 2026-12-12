//! Data-contract tests for the frozen 0.3.0 rule set in `data/`.
//!
//! These tests treat the JSON files as immutable facts. They intentionally do
//! not depend on `akc-rules`' future matcher implementation: the Python
//! patterns (including fixed-width negative lookbehind) are compiled directly
//! with `fancy-regex`, which understands the original syntax.

use std::collections::BTreeSet;

use serde::Deserialize;

const RULES_JSON: &str = include_str!("../data/rules.json");
const PRESETS_JSON: &str = include_str!("../data/magpie_presets.json");

/// The generic `sk-` pattern shared by 6 base rules and all 49 Magpie rules.
const GENERIC_SK_PATTERN: &str = r"(?<![A-Za-z0-9_-])sk-[A-Za-z0-9_-]{20,}";

/// Synthetic fixture: `sk-` plus exactly 20 characters. It is assembled with
/// `concat!` so this source file never contains a key-shaped literal.
const SAMPLE_GENERIC_KEY: &str = concat!("sk-", "0123456789abcdefghij");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    provider: String,
    key_type: String,
    pattern: String,
    confidence: f64,
    require_context: bool,
    require_key_label: bool,
    context_patterns: Vec<String>,
    match_reason: String,
    source: String,
}

#[derive(Debug, Deserialize)]
struct Preset {
    id: String,
    #[serde(default)]
    kind: String,
}

fn rules() -> Vec<Rule> {
    serde_json::from_str(RULES_JSON).expect("rules.json must be a UTF-8 JSON array of rule objects")
}

fn presets() -> Vec<Preset> {
    serde_json::from_str(PRESETS_JSON)
        .expect("magpie_presets.json must be a UTF-8 JSON array of preset objects")
}

#[test]
fn counts_match_frozen_0_3_0_rule_set() {
    assert!(
        !RULES_JSON.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]),
        "rules.json must be UTF-8 without a BOM"
    );

    let rules = rules();
    assert_eq!(rules.len(), 72, "0.3.0 has 72 runtime rules");

    let base: Vec<&Rule> = rules.iter().filter(|rule| rule.source == "base").collect();
    let magpie: Vec<&Rule> = rules
        .iter()
        .filter(|rule| rule.source == "magpie")
        .collect();
    assert_eq!(base.len(), 23, "0.3.0 has 23 base rules");
    assert_eq!(magpie.len(), 49, "0.3.0 has 49 Magpie-derived rules");
    assert!(
        rules[..23].iter().all(|rule| rule.source == "base"),
        "the first 23 rules must be the base group"
    );
    assert!(
        rules[23..].iter().all(|rule| rule.source == "magpie"),
        "the last 49 rules must be the Magpie group"
    );

    let providers: BTreeSet<&str> = rules.iter().map(|rule| rule.provider.as_str()).collect();
    let patterns: BTreeSet<&str> = rules.iter().map(|rule| rule.pattern.as_str()).collect();
    assert_eq!(providers.len(), 71, "0.3.0 covers 71 providers");
    assert_eq!(patterns.len(), 18, "0.3.0 has 18 unique patterns");

    let base_providers: BTreeSet<&str> = base.iter().map(|rule| rule.provider.as_str()).collect();
    let magpie_providers: BTreeSet<&str> =
        magpie.iter().map(|rule| rule.provider.as_str()).collect();
    assert_eq!(base_providers.len(), 22, "base group has 22 providers");
    assert_eq!(
        magpie_providers.len(),
        49,
        "each Magpie-derived rule has a distinct provider"
    );
    assert!(
        base_providers.is_disjoint(&magpie_providers),
        "base and Magpie providers must not overlap"
    );

    let generic_count = rules
        .iter()
        .filter(|rule| rule.pattern == GENERIC_SK_PATTERN)
        .count();
    assert_eq!(generic_count, 55, "55 rules share the generic sk- pattern");
    assert_eq!(
        base.iter()
            .filter(|rule| rule.pattern == GENERIC_SK_PATTERN)
            .count(),
        6,
        "6 base rules share the generic sk- pattern"
    );
    assert_eq!(
        magpie
            .iter()
            .filter(|rule| rule.pattern == GENERIC_SK_PATTERN)
            .count(),
        49,
        "all 49 Magpie rules use the generic sk- pattern"
    );

    assert_eq!(
        base.iter().filter(|rule| rule.require_context).count(),
        14,
        "14 base rules require context"
    );
    assert_eq!(
        base.iter().filter(|rule| rule.require_key_label).count(),
        4,
        "4 base rules require a key label"
    );

    let identities: BTreeSet<(&str, &str, &str)> = rules
        .iter()
        .map(|rule| {
            (
                rule.provider.as_str(),
                rule.key_type.as_str(),
                rule.pattern.as_str(),
            )
        })
        .collect();
    assert_eq!(
        identities.len(),
        72,
        "the frozen rules must not contain duplicate (provider, key_type, pattern) tuples"
    );

    for (index, rule) in rules.iter().enumerate() {
        assert!(rule.source == "base" || rule.source == "magpie");
        assert!(
            !rule.provider.trim().is_empty(),
            "rule {index} has no provider"
        );
        assert!(
            !rule.key_type.trim().is_empty(),
            "rule {} has no key_type",
            rule.provider
        );
        assert!(
            !rule.pattern.trim().is_empty(),
            "rule {} has no pattern",
            rule.provider
        );
        assert!(
            !rule.match_reason.trim().is_empty(),
            "rule {} has no match_reason",
            rule.provider
        );
        assert!(
            rule.confidence.is_finite() && (0.0..=1.0).contains(&rule.confidence),
            "rule {} has invalid confidence {}",
            rule.provider,
            rule.confidence
        );
        if rule.require_context {
            assert!(
                !rule.context_patterns.is_empty(),
                "rule {} requires context but has no context_patterns",
                rule.provider
            );
        }
    }
}

#[test]
fn every_rule_pattern_and_context_pattern_compiles() {
    let rules = rules();
    let context_pattern_count: usize = rules.iter().map(|rule| rule.context_patterns.len()).sum();
    assert_eq!(
        context_pattern_count, 206,
        "the frozen rules carry 206 context patterns"
    );

    let mut failures = Vec::new();

    for rule in &rules {
        if let Err(error) = fancy_regex::Regex::new(&rule.pattern) {
            failures.push(format!(
                "{} {} rule pattern {:?}: {error}",
                rule.source, rule.provider, rule.pattern
            ));
        }
        for context_pattern in &rule.context_patterns {
            if let Err(error) = fancy_regex::Regex::new(context_pattern) {
                failures.push(format!(
                    "{} {} context pattern {:?}: {error}",
                    rule.source, rule.provider, context_pattern
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "{} frozen pattern(s) failed to compile:\n{}",
        failures.len(),
        failures.join("\n")
    );

    // The frozen text keeps Python's negative lookbehind; assert that a real
    // engine applies it to the generic sk- rule rather than silently dropping it.
    let generic =
        fancy_regex::Regex::new(GENERIC_SK_PATTERN).expect("generic sk- pattern compiles");
    assert!(generic.is_match(SAMPLE_GENERIC_KEY).unwrap());
    assert!(generic.is_match(&format!(" {SAMPLE_GENERIC_KEY}")).unwrap());
    assert!(!generic.is_match(&format!("x{SAMPLE_GENERIC_KEY}")).unwrap());
    assert!(!generic.is_match(&format!("-{SAMPLE_GENERIC_KEY}")).unwrap());
    assert!(!generic.is_match(&format!("_{SAMPLE_GENERIC_KEY}")).unwrap());
}

#[test]
fn magpie_presets_match_frozen_inventory() {
    assert!(
        !PRESETS_JSON.as_bytes().starts_with(&[0xEF, 0xBB, 0xBF]),
        "magpie_presets.json must be UTF-8 without a BOM"
    );

    let presets = presets();
    assert_eq!(presets.len(), 63, "0.3.0 ships 63 Magpie presets");

    let ids: BTreeSet<&str> = presets.iter().map(|preset| preset.id.as_str()).collect();
    assert_eq!(ids.len(), 63, "preset ids must be unique");

    assert_eq!(
        presets
            .iter()
            .filter(|preset| preset.kind == "vendor")
            .count(),
        39,
        "39 vendor presets"
    );
    assert_eq!(
        presets
            .iter()
            .filter(|preset| preset.kind == "relay")
            .count(),
        22,
        "22 relay presets"
    );
    let local: BTreeSet<&str> = presets
        .iter()
        .filter(|preset| preset.kind == "local")
        .map(|preset| preset.id.as_str())
        .collect();
    assert_eq!(local.len(), 2, "2 local presets");
    assert_eq!(
        local,
        BTreeSet::from(["lmstudio", "ollama"]),
        "local presets are never derived"
    );
}

#[test]
fn magpie_derivation_matches_preset_inventory() {
    let rules = rules();
    let presets = presets();

    let base_providers: BTreeSet<&str> = rules
        .iter()
        .filter(|rule| rule.source == "base")
        .map(|rule| rule.provider.as_str())
        .collect();
    let preset_ids: BTreeSet<&str> = presets.iter().map(|preset| preset.id.as_str()).collect();
    let local_ids: BTreeSet<&str> = presets
        .iter()
        .filter(|preset| preset.kind == "local")
        .map(|preset| preset.id.as_str())
        .collect();
    let derived: Vec<&Rule> = rules
        .iter()
        .filter(|rule| rule.source == "magpie")
        .collect();
    let derived_providers: BTreeSet<&str> =
        derived.iter().map(|rule| rule.provider.as_str()).collect();

    assert_eq!(derived.len(), 49);
    assert_eq!(derived_providers.len(), 49);
    assert!(
        derived_providers.is_subset(&preset_ids),
        "every derived provider must be a preset id"
    );
    assert!(
        derived_providers.is_disjoint(&base_providers),
        "derived providers must not repeat base providers"
    );
    assert!(
        derived_providers.is_disjoint(&local_ids),
        "local presets must not produce derived rules"
    );
    assert_eq!(
        preset_ids.difference(&derived_providers).count(),
        14,
        "63 presets = 49 derived + 12 base providers + 2 local presets"
    );
    assert_eq!(
        base_providers.intersection(&preset_ids).count(),
        12,
        "12 base providers are also preset ids and are not derived again"
    );

    let expected_derived_order: Vec<&str> = presets
        .iter()
        .filter(|preset| preset.kind != "local" && !base_providers.contains(preset.id.as_str()))
        .map(|preset| preset.id.as_str())
        .collect();
    let actual_derived_order: Vec<&str> =
        derived.iter().map(|rule| rule.provider.as_str()).collect();
    assert_eq!(
        actual_derived_order, expected_derived_order,
        "derived rules must follow preset file order"
    );

    for rule in &derived {
        assert_eq!(rule.key_type, "api_key");
        assert_eq!(rule.pattern, GENERIC_SK_PATTERN);
        assert_eq!(rule.confidence, 0.5);
        assert!(rule.require_context);
        assert!(!rule.require_key_label);
        assert_eq!(rule.match_reason, "magpie_preset_context");
        assert!(
            !rule.context_patterns.is_empty(),
            "derived rule {} must have context patterns",
            rule.provider
        );
        let unique_contexts: BTreeSet<&str> =
            rule.context_patterns.iter().map(String::as_str).collect();
        assert_eq!(
            unique_contexts.len(),
            rule.context_patterns.len(),
            "derived rule {} has duplicate context patterns",
            rule.provider
        );
    }
}
