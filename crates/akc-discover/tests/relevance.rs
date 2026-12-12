use std::collections::BTreeMap;

use akc_core::models::RepoInfo;
use akc_discover::{DiscoverError, RepoRelevanceConfig, RepoRelevanceGate};
use serde_json::{Value, json};

fn repo(name: &str, metadata: impl IntoIterator<Item = (&'static str, Value)>) -> RepoInfo {
    let mut values = BTreeMap::from([
        ("description".to_owned(), json!("")),
        ("topics".to_owned(), json!([])),
        ("path_with_namespace".to_owned(), json!(name)),
    ]);
    for (key, value) in metadata {
        values.insert(key.to_owned(), value);
    }
    RepoInfo {
        full_name: name.to_owned(),
        metadata: values,
        ..RepoInfo::default()
    }
}

#[test]
fn ai_repo_passes() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(&repo("owner/openai-agent", []), "openai");
    assert!(verdict.passed);
    assert!(verdict.score >= 2);
    assert!(verdict.strong_hits.iter().any(|hit| hit == "openai"));
}

#[test]
fn description_and_topics_can_supply_relevance() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(
        &repo(
            "owner/tool",
            [
                ("description", json!("OpenAI compatible gateway")),
                ("topics", json!(["llm"])),
            ],
        ),
        "",
    );
    assert!(verdict.passed);
}

#[test]
fn e2e_repo_is_rejected_without_strong_signal() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(&repo("group/e2e-test-project", []), "");
    assert!(!verdict.passed);
    assert!(
        verdict
            .reasons
            .iter()
            .any(|reason| reason == "non_scan_target")
    );
}

#[test]
fn empty_repository_is_hard_rejected() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(
        &repo("owner/openai-agent", [("empty_repository", json!(true))]),
        "",
    );
    assert!(!verdict.passed);
    assert!(
        verdict
            .reasons
            .iter()
            .any(|reason| reason == "empty_repository")
    );
}

#[test]
fn manual_threshold_can_be_configured() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig {
        min_score: 99,
        ..RepoRelevanceConfig::default()
    })
    .expect("gate");
    let verdict = gate.score(
        &repo("owner/tool", [("description", json!("AI agent"))]),
        "",
    );
    assert!(!verdict.passed);
    assert!(
        verdict
            .reasons
            .iter()
            .any(|reason| reason == "low_relevance")
    );
}

#[test]
fn missing_optional_metadata_is_not_a_hard_reject() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let missing = RepoInfo {
        full_name: "owner/openai-agent".to_owned(),
        metadata: BTreeMap::from([(
            "path_with_namespace".to_owned(),
            json!("owner/openai-agent"),
        )]),
        ..RepoInfo::default()
    };
    let verdict = gate.score(&missing, "");
    assert!(verdict.metadata_missing);
    assert!(verdict.passed);
}

#[test]
fn explicit_empty_optional_metadata_is_not_missing() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(&repo("owner/openai-agent", []), "");
    assert!(!verdict.metadata_missing);
    assert!(verdict.passed);
}

#[test]
fn short_ascii_terms_use_token_boundaries() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    assert!(!gate.score(&repo("owner/failsafe-service", []), "").passed);
    assert!(!gate.score(&repo("owner/email-worker", []), "").passed);
}

#[test]
fn discovery_query_alone_is_only_one_point() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(&repo("owner/test-project", []), "openai api key");
    assert_eq!(verdict.score, 1);
    assert!(!verdict.passed);
    assert!(
        verdict
            .reasons
            .iter()
            .any(|reason| reason == "non_scan_target")
    );
}

#[test]
fn chinese_strong_terms_are_supported() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let verdict = gate.score(
        &repo(
            "owner/gateway",
            [("description", json!("通义千问 中转服务"))],
        ),
        "",
    );
    assert!(verdict.strong_hits.iter().any(|term| term == "通义千问"));
    assert!(verdict.passed);
}

#[test]
fn disabled_gate_always_passes_without_metadata() {
    let gate = RepoRelevanceGate::new(RepoRelevanceConfig {
        enabled: false,
        ..RepoRelevanceConfig::default()
    })
    .expect("gate");
    let repo = RepoInfo {
        full_name: "owner/anything".to_owned(),
        ..RepoInfo::default()
    };
    let verdict = gate.score(&repo, "");
    assert!(verdict.passed);
    assert_eq!(verdict.score, 0);
    assert!(verdict.reasons.is_empty());
}

#[test]
fn invalid_exclude_pattern_fails_before_requests() {
    let error = RepoRelevanceGate::new(RepoRelevanceConfig {
        exclude_patterns: vec!["[".to_owned()],
        ..RepoRelevanceConfig::default()
    })
    .expect_err("invalid regex");
    assert!(matches!(error, DiscoverError::InvalidConfig(_)));
}
