use std::collections::BTreeSet;

use akc_discover::{
    COMPAT_PROJECTS, COMPATIBILITY_QUERIES, CONTEXT_STOPWORDS, ContextRepo, CoverageMode,
    CoverageStatus, EngineState, FeedbackFailureKind, GENERIC_TERMS, HARD_PROVIDERS, KeywordEngine,
    KeywordEngineConfig, KeywordPrefilterMode, QUERY_SUFFIXES, QualityWeights, QueryFeedback,
    QueryPacks, QueryStat, QueryStatus, builtin_seed_queries, compat_project_queries,
    context_candidates, describe_query_cluster, env_queries, manifest_host_model_queries,
};
use akc_discover::{ClusterState, QueryMeta, SchedulerV3State, VariantState};

fn engine_config(seed: &[&str]) -> KeywordEngineConfig {
    KeywordEngineConfig {
        packs: QueryPacks {
            include_builtin: false,
            seed: seed.iter().map(|query| (*query).to_owned()).collect(),
            replace_suffixes: false,
            ..QueryPacks::default()
        },
        auto_replenish: false,
        ..KeywordEngineConfig::default()
    }
}

#[test]
fn real_query_packs_keep_the_030_counts() {
    assert_eq!(HARD_PROVIDERS.len(), 40);
    assert_eq!(GENERIC_TERMS.len(), 19);
    assert_eq!(QUERY_SUFFIXES.len(), 26);
    assert_eq!(COMPATIBILITY_QUERIES.len(), 14);
    assert_eq!(COMPAT_PROJECTS.len(), 17);

    let builtin = builtin_seed_queries();
    assert_eq!(builtin.len(), 1_073);
    assert_eq!(builtin.iter().collect::<BTreeSet<_>>().len(), 1_073);
    assert_eq!(builtin[0], "openai");
    assert!(builtin.contains(&"openai api key".to_owned()));
    assert!(builtin.contains(&"MOONSHOT_API_KEY".to_owned()));

    let compat = compat_project_queries();
    assert_eq!(compat.len(), 34);
    assert_eq!(compat[0], "one-api");
    assert_eq!(compat[1], "one-api api key");

    let env = env_queries();
    assert_eq!(env.len(), 68);
    assert!(env.contains(&"OPENAI_API_KEY".to_owned()));
    assert!(env.contains(&"OPENAI_BASE_URL".to_owned()));
    assert!(!env.iter().any(|name| name.contains("通义")));
}

#[test]
fn production_default_keeps_shadow_age_prefilter() {
    assert_eq!(
        KeywordEngineConfig::default().prefilter_mode,
        KeywordPrefilterMode::Shadow
    );
}

#[test]
fn packs_merge_and_custom_queries_are_prioritized() {
    let config = KeywordEngineConfig {
        packs: QueryPacks {
            include_builtin: false,
            custom: vec!["custom-query".to_owned()],
            seed: vec!["seed-query".to_owned()],
            suffixes: vec![" custom".to_owned()],
            replace_suffixes: false,
        },
        auto_replenish: false,
        ..KeywordEngineConfig::default()
    };
    let mut engine = KeywordEngine::new(config);
    assert_eq!(
        engine.queries(),
        &["custom-query".to_owned(), "seed-query".to_owned()]
    );
    let batch = engine.next_batch_of(4);
    assert_eq!(batch.first().map(String::as_str), Some("custom-query"));
    assert!(batch.contains(&"seed-query".to_owned()));
}

#[test]
fn explore_ratio_splits_known_and_unseen_queries() {
    let seed: Vec<String> = (0..10).map(|index| format!("query{index}")).collect();
    let seed_refs: Vec<&str> = seed.iter().map(String::as_str).collect();
    let mut config = engine_config(&seed_refs);
    config.batch_size = 4;
    config.explore_ratio = 0.5;
    config.barren_rounds = 10;
    config.bootstrap_coverage = false;
    let mut engine = KeywordEngine::new(config);
    engine.record_run("query0", 1);
    engine.record_run("query1", 2);

    let batch = engine.next_batch();
    assert_eq!(batch.len(), 4);
    assert!(batch.contains(&"query0".to_owned()), "{batch:?}");
    assert!(batch.contains(&"query1".to_owned()), "{batch:?}");
    assert!(batch.contains(&"query2".to_owned()), "{batch:?}");
    assert!(batch.contains(&"query3".to_owned()), "{batch:?}");
    assert_eq!(
        batch
            .iter()
            .filter(|query| *query == "query0" || *query == "query1")
            .count(),
        2
    );
}

#[test]
fn barren_queries_cool_down_and_revive() {
    let mut config = engine_config(&["alpha"]);
    config.barren_rounds = 2;
    config.cooldown_rounds = 2;
    let mut engine = KeywordEngine::new(config);
    engine.record_run("alpha", 0);
    assert_eq!(engine.status("alpha"), QueryStatus::Active);
    engine.record_run("alpha", 0);
    assert!(engine.is_barren("alpha"));
    assert_eq!(engine.status("alpha"), QueryStatus::Cooldown);
    assert_eq!(engine.stat("alpha").expect("stat").cooldown, 2);

    assert!(engine.next_batch().is_empty());
    assert_eq!(engine.stat("alpha").expect("stat").cooldown, 1);
    assert_eq!(engine.next_batch(), vec!["alpha".to_owned()]);
    assert_eq!(engine.status("alpha"), QueryStatus::Active);
    assert!(!engine.is_barren("alpha"));
}

#[test]
fn initial_pool_respects_max_queries() {
    let config = KeywordEngineConfig {
        packs: QueryPacks {
            include_builtin: false,
            custom: vec![
                "custom-one".to_owned(),
                "custom-two".to_owned(),
                "custom-three".to_owned(),
            ],
            ..QueryPacks::default()
        },
        max_queries: 1,
        ..KeywordEngineConfig::default()
    };
    let engine = KeywordEngine::new(config);
    assert_eq!(engine.queries(), &["custom-one".to_owned()]);
}

#[test]
fn auto_replenish_adds_queries_and_advances_generation() {
    let mut config = engine_config(&["alpha"]);
    config.replenish_batch = 3;
    config.max_queries = 10;
    config.auto_replenish = true;
    let mut engine = KeywordEngine::new(config);

    let result = engine.replenish("stalled");
    assert_eq!(result.count, 3);
    assert_eq!(result.added[0], "market");
    assert_eq!(result.packs, vec!["yield".to_owned()]);
    assert_eq!(result.generation, 1);
    assert_eq!(result.round, 1);
    assert_eq!(engine.queries().len(), 4);
    assert_eq!(engine.generation(), 1);
    assert_eq!(engine.replenish_rounds_used(), 1);
    assert_eq!(engine.state().replenish_history.len(), 1);
    assert_eq!(engine.stat("one-api").map(|stat| stat.runs), None);
}

#[test]
fn auto_replenish_respects_max_queries() {
    let mut config = engine_config(&["alpha"]);
    config.max_queries = 1;
    config.auto_replenish = true;
    let mut engine = KeywordEngine::new(config);
    let result = engine.replenish("query_pool_empty");
    assert_eq!(result.count, 0);
    assert_eq!(result.reason, "query_space_exhausted");
    assert_eq!(engine.terminal_reason(), "query_space_exhausted");
}

#[test]
fn auto_replenish_respects_the_round_budget() {
    let mut config = engine_config(&["alpha"]);
    config.replenish_rounds = 1;
    config.replenish_batch = 2;
    config.max_queries = 100;
    config.auto_replenish = true;
    let mut engine = KeywordEngine::new(config);
    assert_eq!(engine.replenish("stalled").count, 2);
    let second = engine.replenish("stalled");
    assert_eq!(second.count, 0);
    assert_eq!(second.reason, "replenish_budget_exhausted");
    assert_eq!(engine.terminal_reason(), "replenish_budget_exhausted");
}

#[test]
fn page_cursor_restarts_at_one_after_the_last_available_page() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha"]));
    engine.advance_page_cursor("alpha", 3, false, 2);
    assert_eq!(
        engine.page_cursor("alpha", 2),
        1,
        "a cursor beyond the page budget means the sweep is exhausted"
    );
}

#[test]
fn state_round_trips_through_keyword_engine_json() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("keyword-engine.json");
    let config = engine_config(&["alpha", "beta"]);
    let mut engine = KeywordEngine::new(config.clone());
    engine.record_run("alpha", 2);
    engine.record_run("beta", 0);
    engine.set_terminal("target_reached");
    engine.save_to(&path).expect("save state");

    let text = std::fs::read_to_string(&path).expect("state file");
    assert!(text.contains("\"queries\""));
    assert!(text.contains("\"stats\""));
    assert!(text.contains("\"query_meta\""));
    assert!(text.contains("\"target_reached\""));

    let loaded = KeywordEngine::load(config, &path).expect("load state");
    assert_eq!(loaded.queries(), engine.queries());
    assert_eq!(loaded.stat("alpha").expect("alpha").hits, 2);
    assert_eq!(loaded.stat("beta").expect("beta").runs, 1);
    assert_eq!(loaded.terminal_reason(), "target_reached");
}

#[test]
fn context_mining_replenishes_from_accepted_repository_metadata() {
    let mut config = engine_config(&["alpha"]);
    config.auto_replenish = true;
    config.context_mining = true;
    config.max_queries = 80;
    config.replenish_batch = 8;
    let mut engine = KeywordEngine::new(config);
    let context = ContextRepo {
        full_name: "acme/vector-gateway".to_owned(),
        name: "vector-gateway".to_owned(),
        description: "observability gateway for embedding workloads".to_owned(),
        topics: "gateway, embeddings".to_owned(),
    };

    let result =
        engine.replenish_with_context("query_pool_empty", std::slice::from_ref(&context), true);

    assert!(result.count > 0, "{result:?}");
    assert!(
        result.packs.iter().any(|pack| pack == "context"),
        "{result:?}"
    );
    assert!(
        result
            .added
            .iter()
            .any(|query| query.contains("gateway") || query.contains("observability")),
        "{result:?}"
    );
    assert!(CONTEXT_STOPWORDS.contains(&"project"));
}

#[test]
fn target_aware_replenish_extends_the_round_budget_once_target_is_pending() {
    let mut config = engine_config(&["alpha"]);
    config.auto_replenish = true;
    config.replenish_rounds = 1;
    config.replenish_batch = 1;
    config.max_queries = 200;
    config.target_aware_replenish = true;
    config.target_replenish_step = 1;
    config.target_replenish_hard_rounds = 2;
    let mut engine = KeywordEngine::new(config);

    let first = engine.replenish("stalled");
    assert_eq!(first.count, 1);
    assert_eq!(first.round, 1);
    assert!(!first.extended_rounds);

    let second = engine.replenish_with_context("stalled", &[], true);
    assert!(second.extended_rounds, "{second:?}");
    assert_eq!(second.count, 1);
    assert_eq!(second.round, 2);

    let third = engine.replenish_with_context("stalled", &[], true);
    assert_eq!(third.count, 0);
    assert_eq!(third.reason, "hard_cap_reached");
}

#[test]
fn coverage_first_covers_all_builtin_queries_with_zero_supply() {
    let mut config = KeywordEngineConfig {
        auto_replenish: false,
        batch_size: 8,
        coverage_mode: CoverageMode::CoverageFirst,
        max_queries: 2_000,
        ..KeywordEngineConfig::default()
    };
    config.barren_rounds = 100;
    let mut engine = KeywordEngine::new(config);
    let mut batches = 0_u32;

    assert_eq!(engine.coverage_pending_queries(), 1_073);
    while engine.coverage_pending() > 0 {
        let batch = engine.next_coverage_batch(8);
        assert!(!batch.is_empty(), "cold queries must never disappear");
        for query in &batch {
            engine.record_run(query, 0);
        }
        batches += 1;
        assert!(batches <= 140, "coverage did not finish: {batches}");
    }

    let summary = engine.summary();
    assert!(summary.clusters_total > 0);
    assert!(summary.clusters_total < 1_073);
    assert_eq!(engine.coverage_pending_queries(), 0);
    assert!(engine.coverage_complete());
}

#[test]
fn balanced_word_coverage_visits_all_builtin_queries_before_repeating() {
    let mut config = KeywordEngineConfig {
        auto_replenish: false,
        batch_size: 8,
        coverage_mode: CoverageMode::CoverageFirst,
        max_queries: 2_000,
        ..KeywordEngineConfig::default()
    };
    config.barren_rounds = 100;
    let mut engine = KeywordEngine::new(config);
    let mut seen = std::collections::HashSet::new();
    let mut batches = 0_u32;
    while engine.coverage_pending() > 0 {
        let batch = engine.next_batch();
        assert!(!batch.is_empty());
        for query in &batch {
            assert!(
                seen.insert(query.clone()),
                "query repeated before first-pass coverage: {query}; batch={batch:?}; observed={:?}; probe={:?}; rounds={}",
                engine.context_stat(query).map(|stat| stat.observed),
                engine.context_stat(query).map(|stat| stat.probe_due),
                engine.scheduler().round
            );
            engine.record_run(query, 0);
        }
        batches += 1;
        assert!(batches <= 140, "word coverage took {batches} batches");
    }
    assert_eq!(seen.len(), 1_073);
}

#[test]
fn validation_feedback_replaces_the_latest_finding_bucket() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha"]));
    engine.set_context_signature("validation-context");
    assert!(engine.apply_feedback(QueryFeedback {
        event_id: "validation:run:1:10".to_owned(),
        finding_key: "run:1".to_owned(),
        generation: 10,
        query: "alpha".to_owned(),
        valid: 1,
        validation_done: 1,
        ..QueryFeedback::default()
    }));
    assert!(engine.apply_feedback(QueryFeedback {
        event_id: "validation:run:1:11".to_owned(),
        finding_key: "run:1".to_owned(),
        generation: 11,
        query: "alpha".to_owned(),
        invalid: 1,
        validation_done: 1,
        ..QueryFeedback::default()
    }));
    let context = engine.context_stat("alpha").expect("context stat");
    assert_eq!(context.validation_done, 1);
    assert_eq!(context.valid, 0);
    assert_eq!(context.invalid, 1);
}

#[test]
fn family_circuit_opens_after_repeated_clone_timeouts() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha"]));
    engine.set_context_signature("family-context");
    assert!(!engine.record_scan_failure("alpha", FeedbackFailureKind::CloneTimeout));
    assert!(engine.record_scan_failure("alpha", FeedbackFailureKind::CloneTimeout));
    assert!(engine.family_blocked("alpha"));
    let family = engine
        .scheduler_v4()
        .families
        .values()
        .find(|family| family.failure_window.len() >= 2)
        .expect("family failure history");
    assert!(family.blocked_until_round > 0);
}

#[test]
fn target_first_bootstrap_covers_clusters_without_claiming_word_coverage() {
    let mut config = KeywordEngineConfig {
        auto_replenish: false,
        batch_size: 8,
        coverage_mode: CoverageMode::TargetFirst,
        word_coverage: false,
        max_queries: 2_000,
        ..KeywordEngineConfig::default()
    };
    config.barren_rounds = 100;
    let mut engine = KeywordEngine::new(config);
    let mut batches = 0_u32;

    while engine.coverage_pending_clusters() > 0 {
        let batch = engine.next_batch();
        assert!(!batch.is_empty());
        for query in &batch {
            engine.record_run(query, 0);
        }
        batches += 1;
        assert!(batches <= 60, "cluster bootstrap took {batches} batches");
    }

    let summary = engine.summary();
    assert_eq!(summary.clusters_cold_remaining, 0);
    assert_eq!(summary.clusters_attempted, summary.clusters_total);
    assert!(
        engine.coverage_pending_queries() > 0,
        "a cluster pass must not be reported as complete word coverage"
    );
}

#[test]
fn target_first_keeps_cold_and_high_yield_traffic_in_the_same_run() {
    let seed: Vec<String> = (0..100).map(|index| format!("q{index:03}")).collect();
    let seed_refs: Vec<&str> = seed.iter().map(String::as_str).collect();
    let mut config = engine_config(&seed_refs);
    config.batch_size = 8;
    config.cold_ratio = 0.5;
    config.fair_ratio = 0.5;
    config.repeat_gap_rounds = 2;
    config.barren_rounds = 100;
    let mut engine = KeywordEngine::new(config);

    while engine.coverage_pending() > 0 {
        let batch = engine.next_batch();
        assert!(!batch.is_empty());
        for query in &batch {
            if query == "q000" {
                engine.record_run(query, 1);
            } else {
                engine.record_run(query, 0);
            }
        }
    }

    for _ in 0..60 {
        let batch = engine.next_batch();
        for query in &batch {
            if query == "q000" {
                engine.record_run(query, 1);
            } else {
                engine.record_run(query, 0);
            }
        }
    }

    let high_runs = engine.stat("q000").expect("high-yield stat").runs;
    let low_runs: u64 = seed
        .iter()
        .filter(|query| query.as_str() != "q000")
        .map(|query| u64::from(engine.stat(query).expect("low-yield stat").runs))
        .sum();
    let low_average = low_runs as f64 / 99.0;

    assert!(
        f64::from(high_runs) > low_average * 3.0,
        "high={high_runs}, low_avg={low_average}"
    );
    let total_runs = engine.summary().total_runs;
    assert!(
        f64::from(high_runs) / (total_runs as f64) < 0.15,
        "high-yield query took too large a share: {high_runs}/{total_runs}"
    );
    for query in &seed {
        assert!(
            engine
                .context_stat(query)
                .is_some_and(|stat| stat.coverage == CoverageStatus::Seen),
            "{query} was never observed"
        );
    }
}

#[test]
fn target_first_word_coverage_does_not_repeat_a_full_cold_batch() {
    let seed: Vec<String> = (0..100).map(|index| format!("q{index:03}")).collect();
    let seed_refs: Vec<&str> = seed.iter().map(String::as_str).collect();
    let mut config = engine_config(&seed_refs);
    config.batch_size = 8;
    config.cold_ratio = 0.35;
    config.fair_ratio = 0.35;
    config.word_coverage = true;
    config.bootstrap_coverage = true;
    config.coverage_mode = CoverageMode::TargetFirst;
    config.repeat_gap_rounds = 2;
    config.barren_rounds = 100;
    let mut engine = KeywordEngine::new(config);

    let first = engine.next_batch();
    assert_eq!(first.len(), 8);
    for query in &first {
        engine.record_run(query, u64::from(query == "q000") * 5);
    }

    let second = engine.next_batch();
    assert_eq!(second.len(), 8);
    assert!(second.contains(&"q000".to_owned()), "{second:?}");
    let cold_in_second = second
        .iter()
        .filter(|query| {
            engine
                .context_stat(query)
                .is_none_or(|stat| stat.observed == 0)
        })
        .count();
    assert!(
        cold_in_second <= 3,
        "target_first let cold queries take {cold_in_second}/8 slots: {second:?}"
    );
}

#[test]
fn fairness_window_forces_old_low_yield_clusters_ahead_of_exploit() {
    let seed: Vec<String> = (0..60).map(|index| format!("f{index:03}")).collect();
    let seed_refs: Vec<&str> = seed.iter().map(String::as_str).collect();
    let mut config = engine_config(&seed_refs);
    config.batch_size = 8;
    config.cold_ratio = 0.5;
    config.fair_ratio = 0.5;
    config.fair_window_rounds = 12;
    config.barren_rounds = 100;
    config.cooldown_rounds = 100;
    let mut engine = KeywordEngine::new(config);

    for _ in 0..50 {
        let batch = engine.next_batch();
        assert!(!batch.is_empty());
        for query in batch {
            engine.record_run(&query, u64::from(query == "f000"));
        }
    }

    let summary = engine.summary();
    assert!(
        summary.cluster_fairness_max_gap <= summary.fair_window_rounds,
        "max_gap={} window={}",
        summary.cluster_fairness_max_gap,
        summary.fair_window_rounds
    );
    let low_runs: u64 = seed
        .iter()
        .filter(|query| query.as_str() != "f000")
        .map(|query| u64::from(engine.stat(query).expect("low stat").runs))
        .sum();
    assert!(
        low_runs >= 59,
        "low-yield clusters were starved: {low_runs}"
    );
}

#[test]
fn replenished_variant_probe_is_selected_from_an_existing_cluster() {
    let mut config = engine_config(&["alpha", "alpha api key"]);
    config.batch_size = 4;
    let mut state = EngineState::default();
    state.queries = vec![
        "alpha".to_owned(),
        "alpha api key".to_owned(),
        "alpha api_key".to_owned(),
    ];
    for query in &state.queries {
        state.query_meta.insert(
            query.clone(),
            QueryMeta {
                source: "seed".to_owned(),
                pack: "seed".to_owned(),
                generation: 0,
            },
        );
    }
    state.scheduler_v3 = SchedulerV3State {
        clusters: [(
            "t:alpha|i:credential".to_owned(),
            ClusterState {
                cluster_key: "t:alpha|i:credential".to_owned(),
                provider: "alpha".to_owned(),
                intent: "credential".to_owned(),
                representative: "alpha api key".to_owned(),
                variants: vec!["alpha api key".to_owned(), "alpha api_key".to_owned()],
                active_variants: vec!["alpha api key".to_owned()],
                cold_attempted: true,
                ..ClusterState::default()
            },
        )]
        .into_iter()
        .collect(),
        variants: [
            (
                "alpha api key".to_owned(),
                VariantState {
                    query: "alpha api key".to_owned(),
                    cluster_key: "t:alpha|i:credential".to_owned(),
                    ..VariantState::default()
                },
            ),
            (
                "alpha api_key".to_owned(),
                VariantState {
                    query: "alpha api_key".to_owned(),
                    cluster_key: "t:alpha|i:credential".to_owned(),
                    probe_due: true,
                    ..VariantState::default()
                },
            ),
        ]
        .into_iter()
        .collect(),
        ..SchedulerV3State::default()
    };
    let mut engine = KeywordEngine::from_state(config, state);
    assert!(
        engine.has_unrun_eligible_queries(),
        "a pending probe must keep discovery alive"
    );
    let batch = engine.next_batch_of(4);
    assert!(
        batch.contains(&"alpha api_key".to_owned()),
        "probe was not selected: {batch:?}"
    );
}

#[test]
fn context_change_resets_evidence_but_keeps_lifetime_stats() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha", "beta"]));
    assert!(engine.set_context_signature("ctx-a"));
    engine.record_run("alpha", 2);
    assert_eq!(
        engine.context_stat("alpha").expect("context stat").success,
        1
    );
    assert_eq!(engine.stat("alpha").expect("lifetime stat").hits, 2);

    assert!(engine.set_context_signature("ctx-b"));
    assert!(engine.context_stat("alpha").is_none());
    assert_eq!(engine.stat("alpha").expect("lifetime stat").hits, 2);
    assert_eq!(engine.summary().context_unseen, 2);
    let batch = engine.next_batch_of(2);
    assert!(batch.contains(&"alpha".to_owned()));
    assert!(batch.contains(&"beta".to_owned()));
}

#[test]
fn same_context_resume_keeps_the_page_cursor() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha"]));
    assert!(engine.set_context_signature("resume-context"));
    engine.advance_page_cursor("alpha", 2, false, 3);
    assert_eq!(engine.page_cursor("alpha", 3), 2);

    assert!(
        !engine.set_context_signature("resume-context"),
        "an unchanged context is a resume, not a reset"
    );
    assert_eq!(
        engine.page_cursor("alpha", 3),
        2,
        "a same-context resume must not restart at page 1"
    );
}

#[test]
fn scan_evidence_outranks_repository_volume() {
    let mut broad = QueryStat {
        runs: 10,
        hits: 100,
        ..QueryStat::default()
    };
    broad.scans = 1;
    broad.survivors = 0;

    let mut productive = QueryStat {
        runs: 10,
        hits: 2,
        accepted: 1,
        scans: 1,
        survivors: 1,
        validated: 1,
        valid: 1,
        high_value: 1,
        ..QueryStat::default()
    };
    productive.recent = vec![1; 5];

    let weights = QualityWeights::default();
    assert!(
        productive.quality_score(&weights) > broad.quality_score(&weights),
        "broad-hit query={}, productive query={}",
        broad.quality_score(&weights),
        productive.quality_score(&weights)
    );
}

#[test]
fn manifest_host_queries_are_available() {
    let queries: Vec<String> = manifest_host_model_queries()
        .into_iter()
        .map(|candidate| candidate.text)
        .collect();
    assert!(
        queries
            .iter()
            .any(|query| query == "api.openai.com api key")
    );
    assert!(
        queries
            .iter()
            .any(|query| query == "api.anthropic.com api key")
    );
}

#[test]
fn measured_top_yield_queries_lead_cold_clusters() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha", "market"]));
    assert_eq!(engine.next_batch_of(1), vec!["market".to_owned()]);
}

#[test]
fn downstream_feedback_changes_cluster_scheduling() {
    let mut config = engine_config(&["alpha", "beta"]);
    config.batch_size = 1;
    config.word_coverage = false;
    config.bootstrap_coverage = false;
    config.cold_ratio = 0.0;
    config.fair_ratio = 0.0;
    config.repeat_gap_rounds = 0;
    config.fair_window_rounds = 1_000;
    let mut engine = KeywordEngine::new(config);

    let cold = engine.next_batch_of(2);
    assert!(cold.contains(&"alpha".to_owned()));
    assert!(cold.contains(&"beta".to_owned()));
    for query in cold {
        engine.record_run(&query, 0);
    }
    engine.record_scan("alpha", 1);
    engine.record_validation("alpha", true, true);
    engine.record_run("beta", 100);

    assert_eq!(engine.next_batch_of(1), vec!["alpha".to_owned()]);
}

#[test]
fn lifetime_low_quality_cannot_block_coverage_in_a_new_context() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha", "beta"]));
    engine.set_context_signature("ctx-a");
    for _ in 0..8 {
        engine.record_validation("alpha", false, false);
    }
    assert!(engine.is_low_quality("alpha"));

    engine.set_context_signature("ctx-b");
    assert!(
        engine.is_low_quality("alpha"),
        "lifetime reporting keeps the old evidence"
    );
    assert_eq!(
        engine.coverage_pending_queries(),
        2,
        "old-context validation quality must not remove alpha from coverage"
    );
    let batch = engine.next_batch_of(2);
    assert!(
        batch.contains(&"alpha".to_owned()),
        "alpha was starved by lifetime low-quality state: {batch:?}"
    );
}

#[test]
fn search_errors_do_not_count_as_zero_hit_runs() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha"]));
    engine.set_context_signature("ctx");
    for _ in 0..3 {
        engine.record_error("alpha");
    }

    assert_eq!(engine.stat("alpha").map(|stat| stat.runs), None);
    let context = engine.context_stat("alpha").expect("context stat");
    assert_eq!(context.observed, 0);
    assert_eq!(context.error_streak, 3);
    assert_eq!(context.coverage, CoverageStatus::Failed);
    assert_eq!(engine.coverage_failed(), 1);
    assert!(!engine.has_unrun_eligible_queries());
}

#[test]
fn scheduler_v2_round_trips_and_legacy_stats_stay_unchanged() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("keyword-engine.json");
    let config = engine_config(&["alpha", "beta"]);
    let mut engine = KeywordEngine::new(config.clone());
    engine.set_context_signature("ctx-v2");
    engine.record_run("alpha", 1);
    engine.save_to(&path).expect("save state");

    let loaded = KeywordEngine::load(config, &path).expect("load state");
    assert_eq!(loaded.context_signature(), "ctx-v2");
    assert_eq!(
        loaded.context_stat("alpha").expect("context stat").observed,
        1
    );
    assert_eq!(loaded.scheduler().schema, 2);
    assert_eq!(loaded.stat("alpha").expect("lifetime stat").runs, 1);

    let legacy =
        EngineState::from_json(r#"{"queries":["alpha"],"stats":{"alpha":{"runs":4,"hits":2}}}"#)
            .expect("legacy state");
    assert_eq!(legacy.scheduler_v2.schema, 2);
    assert_eq!(legacy.stats["alpha"].runs, 4);
    assert_eq!(legacy.stats["alpha"].hits, 2);
}

#[test]
fn existing_low_signal_queries_still_get_a_coverage_turn() {
    let mut engine = KeywordEngine::new(engine_config(&["使用"]));
    let batch = engine.next_batch();
    assert_eq!(batch, vec!["使用".to_owned()]);
}

#[test]
fn replenished_queries_are_appended_instead_of_jumping_the_pool() {
    let mut engine = KeywordEngine::new(engine_config(&["alpha", "beta"]));
    assert_eq!(
        engine.add_queries(&["gamma".to_owned()], "mutation", "mutation"),
        1
    );
    assert_eq!(
        engine.queries(),
        &["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()]
    );
    assert!(
        engine
            .state()
            .scheduler_v3
            .variants
            .get("gamma")
            .is_some_and(|variant| variant.probe_due),
        "newly learned words must enter the probe lane directly"
    );
}

#[test]
fn inactive_low_yield_variants_still_get_fair_turns() {
    let seed = [
        "alpha",
        "alpha api key",
        "alpha api_key",
        "alpha apikey",
        "alpha token",
        "alpha secret key",
        "alpha config",
        "alpha base_url",
    ];
    let mut engine = KeywordEngine::new(engine_config(&seed));
    for _ in 0..80 {
        let batch = engine.next_batch_of(8);
        assert!(!batch.is_empty());
        for query in batch {
            engine.record_run(&query, u64::from(query == "alpha"));
        }
    }
    for query in seed {
        assert!(
            engine.stat(query).is_some_and(|stat| stat.runs > 0),
            "{query} was never scheduled outside the active-variant prefix"
        );
    }
}

#[test]
fn synonym_variants_share_one_provider_intent_cluster() {
    let variants = [
        "openai api key",
        "openai api_key",
        "openai apikey",
        "openai token",
        "openai secret key",
        "OPENAI_API_KEY",
    ];
    let keys: Vec<String> = variants
        .iter()
        .map(|query| describe_query_cluster(query).key)
        .collect();
    assert!(
        keys.iter().all(|key| key == "p:openai|i:credential"),
        "{keys:?}"
    );
    assert_eq!(
        describe_query_cluster("openai env").key,
        "p:openai|i:config"
    );
    assert_eq!(
        describe_query_cluster("openai 中转").key,
        "p:openai|i:relay"
    );
}

#[test]
fn aliases_and_config_intent_share_the_same_cluster() {
    assert_eq!(
        describe_query_cluster("z.ai api key").key,
        "p:zhipu|i:credential"
    );
    assert_eq!(
        describe_query_cluster("zai api_key").key,
        "p:zhipu|i:credential"
    );
    assert_eq!(
        describe_query_cluster("google gemini base_url").key,
        "p:gemini|i:config"
    );
    assert_eq!(describe_query_cluster("grok").key, "p:xai|i:general");
    assert_eq!(
        describe_query_cluster("豆包 api key").key,
        "p:volcengine|i:credential"
    );
    assert_eq!(
        describe_query_cluster("百炼 中转").key,
        "p:dashscope|i:relay"
    );
    assert_eq!(
        describe_query_cluster("混元 配置").key,
        "p:hunyuan|i:config"
    );
}

#[test]
fn active_variants_prefer_exact_env_and_base_url_forms() {
    let config = engine_config(&[
        "anthropic api key",
        "anthropic api_key",
        "anthropic apikey",
        "ANTHROPIC_API_KEY",
        "anthropic env",
        "anthropic .env",
        "anthropic config",
        "anthropic base_url",
    ]);
    let engine = KeywordEngine::new(config);
    let credential = engine
        .state()
        .scheduler_v3
        .clusters
        .get("p:anthropic|i:credential")
        .expect("credential cluster");
    assert!(
        credential
            .active_variants
            .iter()
            .any(|query| query == "ANTHROPIC_API_KEY"),
        "{:?}",
        credential.active_variants
    );
    let config_cluster = engine
        .state()
        .scheduler_v3
        .clusters
        .get("p:anthropic|i:config")
        .expect("config cluster");
    assert!(
        config_cluster
            .active_variants
            .iter()
            .any(|query| query == "anthropic base_url"),
        "{:?}",
        config_cluster.active_variants
    );
}

#[test]
fn context_mining_rejects_description_sentences_and_generic_tokens() {
    let repos = [ContextRepo {
        full_name: "acme/useful-tool".to_owned(),
        name: "useful-tool".to_owned(),
        description: "harness将项目作为工作区打开 support business technical".to_owned(),
        topics: "api, gateway".to_owned(),
    }];
    let candidates = context_candidates(&repos, 32);
    let texts: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.text.as_str())
        .collect();
    assert!(
        texts.contains(&"useful-tool") || texts.contains(&"useful"),
        "{texts:?}"
    );
    assert!(texts.contains(&"gateway"), "{texts:?}");
    assert!(
        texts.iter().all(|text| {
            !text.contains("harness")
                && !text.contains("support")
                && !text.contains("business")
                && !text.contains("technical")
        }),
        "{texts:?}"
    );
}

#[test]
fn cold_batch_round_robins_across_providers() {
    let seed = [
        "openai",
        "openai api",
        "openai api key",
        "openai api_key",
        "openai apikey",
        "openai access key",
        "openai secret key",
        "openai key",
        "openai token",
        "openai env",
        "openai .env",
        "openai config",
        "anthropic api key",
    ];
    let mut config = engine_config(&seed);
    config.batch_size = 4;
    config.cold_ratio = 0.5;
    config.coverage_mode = CoverageMode::CoverageFirst;
    let mut engine = KeywordEngine::new(config);
    let batch = engine.next_batch();
    assert!(
        batch.iter().any(|query| query.starts_with("anthropic")),
        "provider round-robin was not applied: {batch:?}"
    );
    assert!(
        batch
            .iter()
            .filter(|query| query.starts_with("openai"))
            .count()
            < batch.len(),
        "openai monopolised the cold batch: {batch:?}"
    );
}
