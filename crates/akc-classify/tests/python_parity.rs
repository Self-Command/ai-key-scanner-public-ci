//! Differential vectors generated from the Python `candidate-policy-v5`
//! implementation (`candidate_policy.py` + `filter_ports`).

use akc_classify::{
    classify_candidate, verdict_to_legacy, CandidateClass, ContextClass, FakeFilterConfig,
    KeyVerdict, LegacyStatus, FILTER_VERSION,
};

fn valid_key() -> String {
    "X9y0Z1a2B3c4D5e6".repeat(2)
}

#[derive(Debug)]
struct Expected<'a> {
    class: CandidateClass,
    verdict: KeyVerdict,
    context: ContextClass,
    reasons: &'a [&'a str],
    penalty: f64,
    status: LegacyStatus,
}

fn assert_case<'a>(
    id: &str,
    key: &str,
    path: &str,
    provider: &str,
    config: &FakeFilterConfig,
    expected: Expected<'a>,
) {
    let policy = classify_candidate(key, path, "", "", provider, config);
    let legacy = verdict_to_legacy(&policy, path);
    assert_eq!(policy.candidate_class, expected.class, "{id}: class");
    assert_eq!(policy.key_verdict, expected.verdict, "{id}: verdict");
    assert_eq!(policy.context_class, expected.context, "{id}: context");
    assert_eq!(
        policy.reasons,
        expected
            .reasons
            .iter()
            .map(|reason| (*reason).to_owned())
            .collect::<Vec<_>>(),
        "{id}: reasons"
    );
    assert!(
        (policy.confidence_penalty - expected.penalty).abs() < f64::EPSILON,
        "{id}: penalty"
    );
    assert_eq!(policy.status, expected.status, "{id}: status");
    assert_eq!(legacy.status, expected.status, "{id}: legacy status");
    assert_eq!(policy.filter_version, FILTER_VERSION, "{id}: version");
}

#[test]
fn matches_python_v5_key_verdicts_and_filters() {
    let default = FakeFilterConfig::default();
    let cases: &[(&str, String, &str, Expected<'_>)] = &[
        (
            "too_short",
            "short".to_owned(),
            "",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::FormatInvalid,
                context: ContextClass::None,
                reasons: &["too_short"],
                penalty: 0.0,
                status: LegacyStatus::InvalidFormat,
            },
        ),
        (
            "non_ai_secret",
            ["harbor-", "abcdefghijklmno"].concat(),
            "",
            Expected {
                class: CandidateClass::Candidate,
                verdict: KeyVerdict::FormatInvalid,
                context: ContextClass::None,
                reasons: &["non_ai_secret"],
                penalty: 0.0,
                status: LegacyStatus::Unverified,
            },
        ),
        (
            "prowl_placeholder",
            ["sk-", "your-openai-api-key-here"].concat(),
            "",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::Placeholder,
                context: ContextClass::None,
                reasons: &["prowl_placeholder"],
                penalty: 0.0,
                status: LegacyStatus::Placeholder,
            },
        ),
        (
            "darkforest_bad_key",
            ["sk-", "aaaaaaaaaaaaaaaaaaaa"].concat(),
            "openai",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::HeuristicFake,
                context: ContextClass::None,
                reasons: &["darkforest_bad_key"],
                penalty: 0.0,
                status: LegacyStatus::LikelyFake,
            },
        ),
        (
            "coff0xc_test_key",
            ["sk-", "Qm4t", "test", "7Lx9R2vN5pK8wC3"].concat(),
            "openai",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::Placeholder,
                context: ContextClass::None,
                reasons: &["coff0xc_test_key"],
                penalty: 0.0,
                status: LegacyStatus::Placeholder,
            },
        ),
        (
            "coff0xc_sequential",
            ["sk-", "987654", "Qm7Lx9R2vN5pK8wC3aZ"].concat(),
            "openai",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::HeuristicFake,
                context: ContextClass::None,
                reasons: &["coff0xc_sequential"],
                penalty: 0.0,
                status: LegacyStatus::LikelyFake,
            },
        ),
        (
            "apir_human",
            "Aaaa-Bbbb-Cccc-Dddd-Eeee1".to_owned(),
            "groq",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::HeuristicFake,
                context: ContextClass::None,
                reasons: &["apir_human_readable"],
                penalty: 0.0,
                status: LegacyStatus::LikelyFake,
            },
        ),
        (
            "apir_phrase",
            ["sk-", "catdogfishbird42"].concat(),
            "",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::HeuristicFake,
                context: ContextClass::None,
                reasons: &["apir_placeholder"],
                penalty: 0.0,
                status: LegacyStatus::LikelyFake,
            },
        ),
        (
            "betterleaks_filter",
            ["AIza", "abcdabcdabcdabcdabcdabcdabcdabcd", "xyz"].concat(),
            "google",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::HeuristicFake,
                context: ContextClass::None,
                reasons: &["betterleaks_filter:google"],
                penalty: 0.0,
                status: LegacyStatus::LikelyFake,
            },
        ),
        (
            "coff0xc_should_drop",
            "abcdabcdabcdabcdabcdabcdabcdabcd".to_owned(),
            "",
            Expected {
                class: CandidateClass::ConfirmedFake,
                verdict: KeyVerdict::HeuristicFake,
                context: ContextClass::None,
                reasons: &["coff0xc_should_drop"],
                penalty: 0.0,
                status: LegacyStatus::LikelyFake,
            },
        ),
        (
            "provider_variant_mismatch",
            format!("hf_{}", "a1b2c3d4e5f60718".repeat(2)),
            "openai",
            Expected {
                class: CandidateClass::Candidate,
                verdict: KeyVerdict::FormatInvalid,
                context: ContextClass::None,
                reasons: &["provider_variant_mismatch"],
                penalty: 0.0,
                status: LegacyStatus::Unverified,
            },
        ),
        (
            "valid",
            valid_key(),
            "",
            Expected {
                class: CandidateClass::Candidate,
                verdict: KeyVerdict::FormatValid,
                context: ContextClass::None,
                reasons: &[],
                penalty: 0.0,
                status: LegacyStatus::Unverified,
            },
        ),
    ];

    for (id, key, provider, expected) in cases {
        assert_case(
            id,
            key,
            "src/app.py",
            provider,
            &default,
            Expected {
                class: expected.class,
                verdict: expected.verdict,
                context: expected.context,
                reasons: expected.reasons,
                penalty: expected.penalty,
                status: expected.status,
            },
        );
    }
}

#[test]
fn matches_python_v5_context_classes_and_penalties() {
    let key = valid_key();
    let default = FakeFilterConfig::default();
    let cases = [
        (
            "tests/test_client.py",
            ContextClass::TestFixture,
            "test_fixture_path",
            0.30,
        ),
        (
            ".env.example",
            ContextClass::Example,
            "example_file_path",
            0.30,
        ),
        ("build/app.js", ContextClass::Build, "build_path", 0.20),
        ("README.md", ContextClass::Doc, "doc_path", 0.20),
        (
            "examples/server.rs",
            ContextClass::Suspicious,
            "suspicious_path",
            0.25,
        ),
    ];
    for (path, context, reason, penalty) in cases {
        assert_case(
            path,
            &key,
            path,
            "",
            &default,
            Expected {
                class: CandidateClass::ContextSuspect,
                verdict: KeyVerdict::FormatValid,
                context,
                reasons: &[reason],
                penalty,
                status: LegacyStatus::Unverified,
            },
        );
    }

    let custom = FakeFilterConfig {
        extra_path_patterns: vec![r"(^|/)generated/".to_owned()],
        ..FakeFilterConfig::default()
    };
    assert_case(
        "custom_path",
        &key,
        "generated/app.rs",
        "",
        &custom,
        Expected {
            class: CandidateClass::ContextSuspect,
            verdict: KeyVerdict::FormatValid,
            context: ContextClass::Suspicious,
            reasons: &["custom_path"],
            penalty: 0.30,
            status: LegacyStatus::Unverified,
        },
    );
}

#[test]
fn non_ai_and_variant_mismatch_keep_path_as_context_evidence() {
    let default = FakeFilterConfig::default();
    assert_case(
        "non_ai_test",
        &["harbor-", "abcdefghijklmno"].concat(),
        "tests/client.py",
        "",
        &default,
        Expected {
            class: CandidateClass::ContextSuspect,
            verdict: KeyVerdict::FormatInvalid,
            context: ContextClass::TestFixture,
            reasons: &["non_ai_secret", "test_fixture_path"],
            penalty: 0.30,
            status: LegacyStatus::Unverified,
        },
    );
    assert_case(
        "mismatch_test",
        &format!("hf_{}", "a1b2c3d4e5f60718".repeat(2)),
        "tests/client.py",
        "openai",
        &default,
        Expected {
            class: CandidateClass::ContextSuspect,
            verdict: KeyVerdict::FormatInvalid,
            context: ContextClass::TestFixture,
            reasons: &["provider_variant_mismatch", "test_fixture_path"],
            penalty: 0.30,
            status: LegacyStatus::Unverified,
        },
    );
}

#[test]
fn include_test_candidates_only_suppresses_non_custom_context() {
    let included = FakeFilterConfig {
        include_test_candidates: true,
        ..FakeFilterConfig::default()
    };
    let policy = classify_candidate(&valid_key(), "tests/client.py", "", "", "", &included);
    assert_eq!(policy.candidate_class, CandidateClass::Candidate);
    assert_eq!(policy.context_class, ContextClass::None);
    assert!(policy.reasons.is_empty());
}
