//! Safety invariants for the v5 candidate policy.

use akc_classify::{
    classify_candidate, verdict_to_legacy, CandidateClass, FakeFilterConfig, KeyVerdict,
};

fn valid_key() -> String {
    "X9y0Z1a2B3c4D5e6".repeat(2)
}

#[test]
fn confirmed_fake_is_the_only_class_that_drops_the_legacy_status() {
    let config = FakeFilterConfig::default();
    for (key, provider) in [
        ("short".to_owned(), ""),
        (["sk-", "your-openai-key-here"].concat(), ""),
        (["sk-", "aaaaaaaaaaaaaaaaaaaa"].concat(), "openai"),
    ] {
        let policy = classify_candidate(&key, "src/app.py", "", "", provider, &config);
        assert_eq!(policy.candidate_class, CandidateClass::ConfirmedFake);
        assert!(verdict_to_legacy(&policy, "src/app.py").is_dropped);
    }
}

#[test]
fn context_and_provider_uncertainty_never_become_confirmed_fake() {
    let config = FakeFilterConfig::default();
    let cases = [
        (
            valid_key(),
            "tests/client.py",
            "",
            KeyVerdict::FormatValid,
            CandidateClass::ContextSuspect,
        ),
        (
            format!("hf_{}", "a1b2c3d4e5f60718".repeat(2)),
            "src/app.py",
            "openai",
            KeyVerdict::FormatInvalid,
            CandidateClass::Candidate,
        ),
        (
            ["harbor-", "abcdefghijklmno"].concat(),
            "src/app.py",
            "",
            KeyVerdict::FormatInvalid,
            CandidateClass::Candidate,
        ),
    ];
    for (key, path, provider, verdict, class) in cases {
        let policy = classify_candidate(&key, path, "", "", provider, &config);
        assert_eq!(policy.key_verdict, verdict);
        assert_eq!(policy.candidate_class, class);
        assert!(!policy.is_confirmed_fake());
        assert!(!verdict_to_legacy(&policy, path).is_dropped);
    }
}

#[test]
fn every_verdict_carries_the_v5_version() {
    let config = FakeFilterConfig::default();
    let policy = classify_candidate(&valid_key(), "src/app.py", "", "", "", &config);
    assert_eq!(
        policy.filter_version,
        akc_classify::FILTER_VERSION,
        "the database must be able to distinguish v5 from legacy rows"
    );
}
