mod common;

use akc_core::models::RepoInfo;
use akc_discover::{GateConfig, GateDecision, GateReason, RepoGate};
use chrono::{TimeZone, Utc};
use serde_json::Value;

fn repo() -> RepoInfo {
    let mut repo = RepoInfo::new("acme/leak");
    repo.created_at = "2026-12-01T00:00:00+08:00".to_owned();
    repo.stars = 1;
    repo.size_kb = 10;
    let _ = repo
        .metadata
        .insert("language".to_owned(), Value::String("Rust".to_owned()));
    repo
}

fn make_gate(config: GateConfig) -> RepoGate {
    let now = Utc.with_ymd_and_hms(2026, 12, 6, 0, 0, 0).unwrap();
    RepoGate::with_now(config, now).expect("gate")
}

fn set_topics(repo: &mut RepoInfo) {
    let _ = repo
        .metadata
        .insert("topics".to_owned(), serde_json::json!(["ai"]));
}

#[test]
fn accepts_a_recent_small_repo() {
    let mut gate = make_gate(GateConfig::default());
    assert_eq!(gate.evaluate(&repo()), GateDecision::Accept);
    assert_eq!(gate.owner_count("ACME"), 1);
}

#[test]
fn rejects_every_gate_condition() {
    type GateCase = (GateConfig, fn(&mut RepoInfo), GateReason);
    let cases: Vec<GateCase> = vec![
        (
            GateConfig {
                since_days: 1,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::TooOld,
        ),
        (
            GateConfig {
                created_after: "2026-12-02".to_owned(),
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::CreatedAfter,
        ),
        (
            GateConfig {
                created_before: "2026-12-01".to_owned(),
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::CreatedBefore,
        ),
        (
            GateConfig {
                max_stars: 0,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::TooManyStars,
        ),
        (
            GateConfig {
                min_stars: 2,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::TooFewStars,
        ),
        (
            GateConfig {
                max_forks: 0,
                ..GateConfig::default()
            },
            |repo| repo.forks = 1,
            GateReason::TooManyForks,
        ),
        (
            GateConfig {
                min_forks: 1,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::TooFewForks,
        ),
        (
            GateConfig::default(),
            |repo| repo.fork = true,
            GateReason::Fork,
        ),
        (
            GateConfig {
                only_fork: true,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::NotFork,
        ),
        (
            GateConfig {
                exclude_owners: vec!["AcMe".to_owned()],
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::ExcludedOwner,
        ),
        (
            GateConfig {
                exclude_repos: vec!["ACME/LEAK".to_owned()],
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::ExcludedRepo,
        ),
        (
            GateConfig {
                min_size_kb: 20,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::TooSmall,
        ),
        (
            GateConfig {
                max_size_kb: 5,
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::TooLarge,
        ),
        (
            GateConfig {
                languages: vec!["Python".to_owned()],
                ..GateConfig::default()
            },
            |_repo| {},
            GateReason::Language,
        ),
        (
            GateConfig {
                topics: vec!["secrets".to_owned()],
                ..GateConfig::default()
            },
            set_topics,
            GateReason::Topic,
        ),
        (
            GateConfig::default(),
            |repo| repo.clone_url.clear(),
            GateReason::MissingCloneUrl,
        ),
        (
            GateConfig::default(),
            |repo| repo.created_at.clear(),
            GateReason::UnknownCreatedAt,
        ),
    ];
    for (config, mutate, reason) in cases {
        let mut gate = make_gate(config);
        let mut repo = repo();
        mutate(&mut repo);
        assert_eq!(
            gate.evaluate(&repo),
            GateDecision::Reject(reason),
            "expected {reason}"
        );
        assert_eq!(gate.owner_count("acme"), 0, "{reason} must not count");
    }
}

#[test]
fn owner_cap_is_per_owner_and_case_insensitive() {
    let mut gate = make_gate(GateConfig {
        max_repos_per_owner: 2,
        ..GateConfig::default()
    });
    let mut first = repo();
    first.full_name = "Acme/one".to_owned();
    let mut second = repo();
    second.full_name = "acme/two".to_owned();
    let mut third = repo();
    third.full_name = "ACME/three".to_owned();
    let mut other = repo();
    other.full_name = "other/repo".to_owned();
    assert_eq!(gate.evaluate(&first), GateDecision::Accept);
    assert_eq!(gate.evaluate(&second), GateDecision::Accept);
    assert_eq!(
        gate.evaluate(&third),
        GateDecision::Reject(GateReason::OwnerCap)
    );
    assert_eq!(gate.owner_count("acme"), 2);
    assert_eq!(gate.evaluate(&other), GateDecision::Accept);
}

#[test]
fn zero_size_and_missing_language_or_topics_are_accepted() {
    let mut repo = repo();
    repo.size_kb = 0;
    repo.metadata.remove("language");
    let mut gate = make_gate(GateConfig {
        min_size_kb: 50,
        max_size_kb: 100,
        languages: vec!["Python".to_owned()],
        topics: vec!["secrets".to_owned()],
        ..GateConfig::default()
    });
    assert_eq!(gate.evaluate(&repo), GateDecision::Accept);
}

#[test]
fn creation_window_boundary_is_inclusive() {
    // 2026-11-29T00:00:00Z is exactly seven days before the gate's `now`.
    let mut repo = repo();
    repo.created_at = "2026-11-29T00:00:00+00:00".to_owned();
    let mut gate = make_gate(GateConfig {
        since_days: 7,
        ..GateConfig::default()
    });
    assert_eq!(gate.evaluate(&repo), GateDecision::Accept);

    repo.created_at = "2026-11-28T23:59:59+00:00".to_owned();
    let mut gate = make_gate(GateConfig {
        since_days: 7,
        ..GateConfig::default()
    });
    assert_eq!(
        gate.evaluate(&repo),
        GateDecision::Reject(GateReason::TooOld)
    );
}
