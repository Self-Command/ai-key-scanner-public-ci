//! Parity tests for `infer_provider_from_key`
//! (Python `_PROVIDER_PREFIXES` in `key_rules.py`).

use akc_keyrules::{canonical_family, infer_provider_from_key, matched_variant};

#[test]
fn vendor_specific_prefixes_match_python_results() {
    let cases = [
        ("sk-proj-abc", "openai"),
        ("sk-svcacct-abc", "openai"),
        ("sk-admin-abc", "openai"),
        ("sk-ant-api03-abc", "anthropic"),
        ("SK-ANT-api03-abc", "anthropic"),
        ("sk-or-v1-abc", "openrouter"),
        ("SK-OR-V1-abc", "openrouter"),
        ("gsk_abc", "groq"),
        ("hf_abc", "huggingface"),
        ("r8_abc", "replicate"),
        ("fw_abc", "fireworks"),
        ("pplx-abc", "perplexity"),
        ("PPLX-abc", "perplexity"),
        ("xai-abc", "xai"),
        ("XAI-abc", "xai"),
        ("AIzaabc", "google_ai"),
        ("AQ.Ababc", "google_ai"),
        ("nvapi-abc", "nvidia"),
        ("NVAPI-abc", "nvidia"),
        ("ark-abc", "volcengine_ark"),
        ("ARK-abc", "volcengine_ark"),
    ];
    for (key, provider) in cases {
        assert_eq!(infer_provider_from_key(key), Some(provider), "key {key:?}");
    }
}

#[test]
fn aws_access_keys_require_the_full_python_shape() {
    // Python: `^(AKIA|ASIA)[0-9A-Z]{16}$` with `re.search`.
    let akia = format!("AKIA{}", "0".repeat(16));
    let asia = format!("ASIA{}", "9".repeat(16));
    assert_eq!(infer_provider_from_key(&akia), Some("aws_bedrock"));
    assert_eq!(infer_provider_from_key(&asia), Some("aws_bedrock"));

    // Too short, too long and lowercase keys are not inferred.
    assert_eq!(
        infer_provider_from_key(&format!("AKIA{}", "0".repeat(15))),
        None
    );
    assert_eq!(
        infer_provider_from_key(&format!("AKIA{}", "0".repeat(17))),
        None
    );
    assert_eq!(
        infer_provider_from_key(&format!("akia{}", "0".repeat(16))),
        None
    );
}

#[test]
fn generic_sk_keys_stay_unresolved() {
    // DeepSeek, Moonshot, Qwen and relay vendors share the `sk-` prefix, so the
    // scanner's contextual provider hint must win.
    let key = format!("sk-{}", "A".repeat(32));
    assert_eq!(infer_provider_from_key(&key), None);
    assert!(matched_variant(&key, "").is_some());

    for key in ["sk-abc", "", "  ", "opaque-key"] {
        assert_eq!(infer_provider_from_key(key), None, "key {key:?}");
    }
}

#[test]
fn prefixes_stay_case_sensitive_where_python_was_case_sensitive() {
    // Python compiled these without `re.IGNORECASE`.
    for key in [
        "SK-PROJ-abc",
        "SK-SVCACCT-abc",
        "SK-ADMIN-abc",
        "GSK_abc",
        "HF_abc",
        "R8_abc",
        "FW_abc",
        "aizaabc",
        "aq.Ababc",
    ] {
        assert_eq!(infer_provider_from_key(key), None, "key {key:?}");
    }
}

#[test]
fn inference_trims_surrounding_whitespace() {
    assert_eq!(
        infer_provider_from_key("  sk-ant-api03-abc  "),
        Some("anthropic")
    );
    assert_eq!(infer_provider_from_key("\nAIzaabc\n"), Some("google_ai"));
    assert_eq!(
        infer_provider_from_key("\tARK-abc\t"),
        Some("volcengine_ark")
    );
}

#[test]
fn inferred_provider_can_be_canonicalized() {
    // `infer_provider_from_key` returns provider ids, so aliases such as
    // `google_ai` and `volcengine_ark` still need `canonical_family`.
    let google = infer_provider_from_key("AIzaabc").expect("google_ai");
    assert_eq!(canonical_family(google), Some("google"));

    let volcengine = infer_provider_from_key("ark-abc").expect("volcengine_ark");
    assert_eq!(canonical_family(volcengine), Some("volcengine"));

    let anthropic = infer_provider_from_key("sk-ant-abc").expect("anthropic");
    assert_eq!(canonical_family(anthropic), Some("anthropic"));
}
