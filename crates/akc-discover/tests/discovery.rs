mod common;

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akc_discover::{
    AutoConfig, CoverageMode, DiscoverError, Discoverer, DiscoveryChannel, DiscoveryEvent,
    DiscoveryMode, EngineState, GiteeSearch, KeywordEngine, KeywordPrefilterMode, QueryFeedback,
    QueryStat, RepoSearch, UserHit,
};
use akc_gitee::{GiteeClient, GiteeConfig, WidgetHit, WidgetQuery};
use async_trait::async_trait;
use chrono::Utc;

use common::{MockSearch, discovery_config, repo_meta, widget_hit, widget_hit_with_push};

#[tokio::test]
async fn keyword_discovery_honors_the_wall_clock_deadline() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            std::thread::sleep(Duration::from_millis(1_200));
            Ok(vec![widget_hit("acme/a")])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha", "beta"]);
    config.max_repos = 10;
    config.max_run_s = 1;
    config.engine.batch_size = 2;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery deadline");

    assert_eq!(outcome.stats.terminal_reason, "run_deadline_reached");
    assert_eq!(outcome.stats.widget_requests, 1);
    assert_eq!(outcome.stats.detail_requests, 0);
}

#[tokio::test]
async fn keyword_query_workers_prefetch_a_batch_without_duplicate_admission() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| {
            let name = format!("acme/{}", query.query);
            Ok(vec![widget_hit(&name)])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha", "beta", "gamma", "delta"]);
    config.max_repos = 4;
    config.engine.batch_size = 4;
    config.search.pages = 1;
    config.search.query_workers = 4;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("parallel discovery run");

    assert_eq!(outcome.repos.len(), 4);
    assert_eq!(outcome.stats.discovered, 4);
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
}

struct OutOfOrderSearch {
    calls: Arc<Mutex<Vec<String>>>,
}

struct SlowSearch {
    slow_detail: bool,
    slow_widget: bool,
}

#[async_trait]
impl RepoSearch for OutOfOrderSearch {
    async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        self.calls
            .lock()
            .expect("widget calls")
            .push(format!("{}#{}", query.query, query.page));
        if query.page == 1 {
            tokio::time::sleep(Duration::from_millis(30)).await;
            Ok(vec![widget_hit("acme/delayed")])
        } else {
            Ok(Vec::new())
        }
    }

    async fn repo_detail(&self, full_name: &str) -> Result<akc_gitee::RepoMeta, DiscoverError> {
        Ok(repo_meta(full_name))
    }
}

#[async_trait]
impl RepoSearch for SlowSearch {
    async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        if self.slow_widget {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        if query.page == 1 {
            Ok(vec![widget_hit("acme/slow")])
        } else {
            Ok(Vec::new())
        }
    }

    async fn repo_detail(&self, full_name: &str) -> Result<akc_gitee::RepoMeta, DiscoverError> {
        if self.slow_detail {
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        Ok(repo_meta(full_name))
    }
}

#[tokio::test]
async fn an_empty_page_that_finishes_first_does_not_discard_a_later_hit() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.search.pages = 2;
    config.search.query_workers = 4;
    let outcome = Discoverer::new(
        OutOfOrderSearch {
            calls: Arc::clone(&calls),
        },
        config,
    )
    .run()
    .await
    .expect("out-of-order pages");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.full_name, "acme/delayed");
    let calls = calls.lock().expect("widget calls");
    assert!(calls.iter().any(|call| call == "alpha#1"), "{calls:?}");
    assert!(calls.iter().any(|call| call == "alpha#2"), "{calls:?}");
}

#[tokio::test]
async fn a_slow_detail_request_is_cut_off_and_skipped() {
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.search.pages = 1;
    config.search.detail_timeout_s = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    let started = std::time::Instant::now();
    let outcome = Discoverer::new(
        SlowSearch {
            slow_detail: true,
            slow_widget: false,
        },
        config,
    )
    .run()
    .await
    .expect("slow detail run");

    assert!(started.elapsed() < Duration::from_millis(1_800));
    assert_eq!(outcome.repos.len(), 0);
    assert!(outcome.stats.detail_errors >= 1);
}

#[tokio::test]
async fn a_slow_widget_page_is_cut_off_and_skipped() {
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.search.pages = 1;
    config.search.page_timeout_s = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    let started = std::time::Instant::now();
    let outcome = Discoverer::new(
        SlowSearch {
            slow_detail: false,
            slow_widget: true,
        },
        config,
    )
    .run()
    .await
    .expect("slow widget run");

    assert!(started.elapsed() < Duration::from_millis(1_800));
    assert_eq!(outcome.repos.len(), 0);
    assert!(outcome.stats.widget_errors >= 1);
}

#[tokio::test]
async fn a_page_abort_advances_to_the_unvisited_page() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| match query.page {
            1 => Ok((0..6)
                .map(|index| widget_hit(&format!("acme/old{index}")))
                .collect()),
            2 => Ok(vec![widget_hit("acme/good")]),
            _ => Ok(Vec::new()),
        },
        |name: &str| {
            let mut meta = repo_meta(name);
            if name.starts_with("acme/old") {
                meta.stars = 10;
            }
            Ok(meta)
        },
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.gate.max_stars = 1;
    config.engine.batch_size = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    config.engine.barren_rounds = 100;
    config.search.pages = 2;
    config.search.page_size = 6;
    config.search.detail_workers = 6;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("page cursor discovery");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.stats.discovered, 1);
    println!(
        "widget_calls={:?}",
        widget_calls.lock().expect("widget calls")
    );
    assert!(
        widget_calls
            .lock()
            .expect("widget calls")
            .iter()
            .any(|call| call == "alpha#2"),
        "page 2 was never requested after page 1 abort"
    );
}

#[tokio::test]
async fn target_success_stops_immediately() {
    let done = Arc::new(AtomicU64::new(0));
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/a"), widget_hit("acme/b")]),
        {
            let done = Arc::clone(&done);
            move |name: &str| {
                done.fetch_add(1, Ordering::SeqCst);
                Ok(repo_meta(name))
            }
        },
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.target_success = 1;
    let completed = Arc::clone(&done);
    let outcome = Discoverer::new(mock, config)
        .with_completed_count(move || completed.load(Ordering::SeqCst))
        .run()
        .await
        .expect("discovery run");
    assert_eq!(outcome.stats.terminal_reason, "target_reached");
    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.stats.discovered, 1);
    assert_eq!(done.load(Ordering::SeqCst), 1);
    assert_eq!(
        *detail_calls.lock().expect("detail calls"),
        vec!["acme/a".to_owned()],
        "no further detail request may be sent after the target is reached"
    );
}

#[tokio::test]
async fn target_first_stops_without_a_coverage_audit() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| match query.query.as_str() {
            "alpha" => Ok(vec![widget_hit("acme/a")]),
            _ => Ok(Vec::new()),
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha", "beta", "gamma"]);
    config.max_repos = 1;
    config.engine.batch_size = 3;
    config.engine.coverage_mode = CoverageMode::TargetFirst;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
    assert_eq!(
        widget_calls.lock().expect("widget calls").as_slice(),
        ["alpha#1"]
    );
    assert_eq!(detail_calls.lock().expect("detail calls").len(), 1);
    assert_eq!(outcome.engine.context_unseen, 2);
}

#[tokio::test]
async fn coverage_first_runs_search_only_after_the_target() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| match query.query.as_str() {
            "alpha" => Ok(vec![widget_hit("acme/a")]),
            _ => Ok(Vec::new()),
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha", "beta", "gamma"]);
    config.max_repos = 1;
    config.engine.batch_size = 3;
    config.engine.coverage_mode = CoverageMode::CoverageFirst;
    config.engine.coverage_budget_queries = 10;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
    let calls = widget_calls.lock().expect("widget calls").clone();
    assert_eq!(calls, ["alpha#1", "beta#1", "gamma#1"]);
    assert_eq!(
        detail_calls.lock().expect("detail calls").len(),
        1,
        "post-target coverage must not request repository details"
    );
    assert_eq!(outcome.stats.coverage_queries, 2);
    assert_eq!(outcome.stats.coverage_pending, 0);
    assert!(outcome.stats.coverage_complete);
    assert_eq!(outcome.stats.coverage_terminal_reason, "coverage_complete");
}

#[tokio::test]
async fn coverage_waits_for_query_level_low_quality_cooldown() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |name: &str| Ok(repo_meta(name)),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let mut config = discovery_config(&["alpha", "beta"]);
    config.max_repos = 1;
    config.engine.auto_replenish = false;
    config.engine.batch_size = 2;
    config.engine.coverage_mode = CoverageMode::CoverageFirst;
    config.engine.coverage_budget_queries = 10;
    let mut state = EngineState::default();
    state.queries = vec!["alpha".to_owned(), "beta".to_owned()];
    state.stats.insert(
        "alpha".to_owned(),
        QueryStat {
            runs: 8,
            validated: 8,
            cooldown: 10,
            ..QueryStat::default()
        },
    );
    let engine = KeywordEngine::from_state(config.engine.clone(), state);

    let outcome = Discoverer::with_engine(mock, config, engine)
        .run()
        .await
        .expect("discovery run");

    let calls = widget_calls.lock().expect("widget calls").clone();
    assert!(
        calls.iter().any(|call| call.starts_with("alpha#")),
        "a query-level cooldown must be waited out, not treated as exhausted: {calls:?}"
    );
    assert_eq!(outcome.stats.coverage_pending, 0);
    assert_eq!(outcome.stats.coverage_terminal_reason, "coverage_complete");
}

#[tokio::test]
async fn low_yield_replenishes_before_the_pool_is_empty() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha", "beta", "gamma", "delta"]);
    config.max_repos = 10;
    config.max_rounds = 6;
    config.engine.batch_size = 2;
    config.engine.auto_replenish = true;
    config.engine.replenish_rounds = 1;
    config.engine.replenish_batch = 1;
    config.engine.max_stalled_rounds = 100;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert!(
        outcome.stats.replenish_rounds > 0,
        "low yield must replenish while the pool is non-empty: {:?}",
        outcome.stats
    );
}

#[tokio::test]
async fn target_already_reached_sends_no_requests() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |_name: &str| Ok(repo_meta("acme/unused")),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let mut config = discovery_config(&["alpha"]);
    config.target_success = 1;
    let outcome = Discoverer::new(mock, config)
        .with_completed_count(|| 1)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.terminal_reason, "target_reached");
    assert_eq!(outcome.stats.rounds, 0);
    assert!(outcome.repos.is_empty());
    assert!(widget_calls.lock().expect("widget calls").is_empty());
}

#[tokio::test]
async fn max_repos_is_the_total_budget() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            Ok(vec![
                widget_hit("acme/a"),
                widget_hit("acme/b"),
                widget_hit("acme/c"),
            ])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 2;
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
    assert_eq!(outcome.repos.len(), 2);
    assert_eq!(outcome.stats.discovered, 2);
    assert_eq!(detail_calls.lock().expect("detail calls").len(), 2);
}

#[tokio::test]
async fn accepted_count_controls_the_scan_budget() {
    let accepted = Arc::new(AtomicU64::new(0));
    let sink_accepted = Arc::clone(&accepted);
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            Ok(vec![
                widget_hit("acme/a"),
                widget_hit("acme/b"),
                widget_hit("acme/c"),
            ])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha", "beta"]);
    config.max_repos = 2;
    let outcome = Discoverer::new(mock, config)
        .with_accepted_count(Arc::clone(&accepted))
        .run_with_sink(move |_| {
            sink_accepted.fetch_add(1, Ordering::SeqCst);
            true
        })
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
    assert_eq!(outcome.repos.len(), 2);
    assert_eq!(accepted.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn gate_accepts_are_not_counted_as_successfully_admitted_repositories() {
    let accepted = Arc::new(AtomicU64::new(0));
    let sink_accepted = Arc::clone(&accepted);
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            Ok(vec![
                widget_hit("acme/a"),
                widget_hit("acme/b"),
                widget_hit("acme/c"),
            ])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha", "beta"]);
    config.max_repos = 2;
    let outcome = Discoverer::new(mock, config)
        .with_accepted_count(Arc::clone(&accepted))
        .run_with_sink(move |repo| {
            if repo.repo.full_name == "acme/a" {
                sink_accepted.fetch_add(1, Ordering::SeqCst);
            }
            true
        })
        .await
        .expect("discovery run");

    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    assert!(
        outcome.stats.discovered >= 2,
        "the gate accepted more repositories than the caller admitted: {:?}",
        outcome.stats
    );
    assert_ne!(
        outcome.stats.terminal_reason, "max_repos_reached",
        "only an actual admission may satisfy max_repos"
    );
}

#[tokio::test]
async fn a_zero_yield_round_does_not_hide_unstarted_eligible_queries() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| match query.query.as_str() {
            "dupe" => Ok(vec![widget_hit("acme/dupe"), widget_hit("acme/dupe")]),
            "fresh" => Ok(vec![widget_hit("acme/fresh")]),
            _ => Ok(Vec::new()),
        },
        |name: &str| {
            if name == "acme/dupe" {
                Err(DiscoverError::api_status(404))
            } else {
                Ok(repo_meta(name))
            }
        },
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let mut config = discovery_config(&[]);
    config.max_repos = 1;
    config.engine.packs.custom = vec!["dupe".to_owned(), "fresh".to_owned()];
    config.engine.batch_size = 1;
    config.engine.explore_ratio = 1.0;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.full_name, "acme/fresh");
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
    let calls = widget_calls.lock().expect("widget calls");
    assert!(
        calls.iter().any(|call| call == "fresh#1"),
        "the unstarted fresh query must still be consumed: {calls:?}"
    );
}

#[tokio::test]
async fn duplicate_rounds_extend_the_query_budget_and_replenish_new_words() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| {
            if query.query == "dup" {
                Ok(vec![widget_hit("acme/dup"), widget_hit("acme/dup")])
            } else {
                Ok(vec![widget_hit("acme/fresh")])
            }
        },
        |name: &str| {
            if name == "acme/dup" {
                Err(DiscoverError::api_status(404))
            } else {
                Ok(repo_meta(name))
            }
        },
    );
    let mut config = discovery_config(&[]);
    config.max_repos = 1;
    config.engine.packs.custom = vec!["dup".to_owned()];
    config.engine.batch_size = 1;
    config.engine.max_queries = 1;
    config.engine.auto_replenish = true;
    config.engine.replenish_rounds = 0;
    config.engine.target_aware_replenish = true;
    config.engine.target_replenish_step = 1;
    config.engine.target_replenish_hard_rounds = 1;
    config.engine.max_stalled_rounds = 1;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.full_name, "acme/fresh");
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
    assert!(
        outcome.stats.generation >= 1,
        "the duplicate-only round must trigger replenishment: {:?}",
        outcome.stats
    );
    assert_eq!(outcome.stats.replenish_rounds, 1);
}

#[tokio::test]
async fn a_500_target_continues_after_215_already_scanned_candidates() {
    let skipped: Vec<WidgetHit> = (0..215)
        .map(|index| widget_hit(&format!("skip/repo-{index:03}")))
        .collect();
    let fresh: Vec<WidgetHit> = (0..500)
        .map(|index| widget_hit(&format!("fresh/repo-{index:03}")))
        .collect();
    let mock = MockSearch::new(
        move |query: &WidgetQuery| match query.query.as_str() {
            "skip" => Ok(skipped.clone()),
            "fresh" => Ok(fresh.clone()),
            _ => Ok(Vec::new()),
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let accepted = Arc::new(AtomicU64::new(0));
    let sink_accepted = Arc::clone(&accepted);
    let mut config = discovery_config(&[]);
    config.max_repos = 500;
    config.engine.packs.custom = vec!["skip".to_owned(), "fresh".to_owned()];
    config.engine.batch_size = 2;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;

    let outcome = Discoverer::new(mock, config)
        .with_accepted_count(Arc::clone(&accepted))
        .run_with_sink(move |repo| {
            if repo.repo.full_name.starts_with("fresh/") {
                sink_accepted.fetch_add(1, Ordering::SeqCst);
            }
            true
        })
        .await
        .expect("discovery run");

    assert_eq!(accepted.load(Ordering::SeqCst), 500);
    assert_eq!(outcome.stats.admitted, 500);
    assert!(
        outcome.stats.discovered >= 500 && outcome.stats.discovered <= 530,
        "the fresh query should fill the target after the barren query aborts: {}",
        outcome.stats.discovered
    );
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
}

#[tokio::test]
async fn a_new_context_starts_at_page_one_even_with_a_legacy_cursor() {
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.search.pages = 3;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    let mut state = EngineState {
        queries: vec!["alpha".to_owned()],
        ..EngineState::default()
    };
    state.stats.insert(
        "alpha".to_owned(),
        QueryStat {
            runs: 1,
            recent: vec![1],
            page_cursor: 2,
            ..QueryStat::default()
        },
    );
    let engine = KeywordEngine::from_state(config.engine.clone(), state);
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |name: &str| Ok(repo_meta(name)),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);

    let outcome = Discoverer::with_engine(mock, config, engine)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.queries_run, 1);
    let calls = widget_calls.lock().expect("widget calls");
    assert!(
        calls.iter().any(|call| call == "alpha#1"),
        "a new coverage context must start at page 1: {calls:?}"
    );
}

#[tokio::test]
async fn duplicate_repositories_are_searched_once() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            Ok(vec![
                widget_hit("acme/a"),
                widget_hit("acme/a"),
                widget_hit("acme/b"),
            ])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 2;
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.duplicates, 1);
    assert_eq!(outcome.stats.discovered, 2);
    assert_eq!(
        *detail_calls.lock().expect("detail calls"),
        vec!["acme/a".to_owned(), "acme/b".to_owned()]
    );
}

#[tokio::test]
async fn empty_results_end_after_the_stall_budget() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |_name: &str| Ok(repo_meta("acme/unused")),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let outcome = Discoverer::new(mock, discovery_config(&["alpha"]))
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.discovered, 0);
    assert_eq!(outcome.stats.blank_rounds, 1);
    assert_eq!(outcome.stats.rounds, 1);
    assert_eq!(outcome.stats.terminal_reason, "auto_replenish_disabled");
    assert_eq!(widget_calls.lock().expect("widget calls").len(), 1);
}

#[tokio::test]
async fn not_found_and_rate_limit_are_counted_separately() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| match query.query.as_str() {
            "alpha" => Ok(vec![widget_hit("acme/missing")]),
            _ => Err(DiscoverError::rate_limited()),
        },
        |_name: &str| Err(DiscoverError::api_status(404)),
    );
    let outcome = Discoverer::new(mock, discovery_config(&["alpha", "beta"]))
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.errors, 2);
    assert_eq!(outcome.stats.detail_errors, 1);
    assert_eq!(outcome.stats.widget_errors, 1);
    assert_eq!(outcome.stats.not_found, 1);
    assert_eq!(outcome.stats.rate_limited, 1);
    assert_eq!(outcome.stats.discovered, 0);
    assert_eq!(outcome.stats.requests, 3);
}

#[tokio::test]
async fn gate_rejections_are_counted_by_reason() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/hot"), widget_hit("acme/cool")]),
        |name: &str| {
            let mut meta = repo_meta(name);
            if name == "acme/hot" {
                meta.stars = 100;
            }
            Ok(meta)
        },
    );
    let mut config = discovery_config(&["alpha"]);
    config.gate.max_stars = 5;
    config.max_repos = 1;
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.discovered, 1);
    assert_eq!(outcome.stats.gated, 1);
    assert_eq!(
        outcome.stats.gated_by_reason.get("too_many_stars"),
        Some(&1)
    );
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
}

#[tokio::test]
async fn owner_cap_is_enforced_inside_discovery() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/one"), widget_hit("acme/two")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha"]);
    config.gate.max_repos_per_owner = 1;
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.discovered, 1);
    assert_eq!(outcome.stats.owner_capped, 1);
    assert_eq!(outcome.stats.gated_by_reason.get("owner_cap"), Some(&1));
}

#[tokio::test]
async fn discovery_writes_keyword_engine_json() {
    let directory = tempfile::tempdir().expect("temp dir");
    let state_path = directory.path().join("keyword-engine.json");
    let mut config = discovery_config(&["alpha"]);
    config.state_path = Some(state_path.clone());
    config.max_repos = 1;
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/a")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");
    assert_eq!(outcome.repos.len(), 1);

    let text = std::fs::read_to_string(&state_path).expect("state file");
    assert!(text.contains("\"queries\""));
    assert!(text.contains("\"alpha\""));
    assert!(text.contains("\"max_repos_reached\""));
}

#[tokio::test]
async fn shared_keyword_state_is_written_and_reloadable() {
    let directory = tempfile::tempdir().expect("temp dir");
    let snapshot = directory.path().join("out").join("keyword-engine.json");
    let shared = directory
        .path()
        .join("state")
        .join("keyword-head-engine.json");
    let mut config = discovery_config(&["alpha"]);
    config.state_path = Some(snapshot.clone());
    config.shared_state_path = Some(shared.clone());
    config.max_repos = 1;
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/a")]),
        |name: &str| Ok(repo_meta(name)),
    );

    let outcome = Discoverer::new(mock, config.clone())
        .run()
        .await
        .expect("discovery run");
    assert_eq!(outcome.repos.len(), 1);
    assert!(
        snapshot.exists(),
        "run-local snapshot must still be written"
    );
    assert!(shared.exists(), "shared state must be written");

    let engine = KeywordEngine::load(config.engine.clone(), &shared).expect("reload shared state");
    assert_eq!(
        engine.stat("alpha").expect("alpha stat").runs,
        1,
        "the next process must recover query feedback from the shared file"
    );
    assert!(
        !engine.context_signature().is_empty(),
        "context signature must round-trip"
    );
}

#[tokio::test]
async fn a_new_run_gets_a_fresh_first_pass_coverage_context() {
    let directory = tempfile::tempdir().expect("temp dir");
    let snapshot = directory.path().join("out").join("keyword-engine.json");
    let shared = directory
        .path()
        .join("state")
        .join("keyword-head-engine.json");
    let mut config = discovery_config(&["alpha", "beta"]);
    config.state_path = Some(snapshot);
    config.shared_state_path = Some(shared.clone());
    config.max_repos = 2;
    config.engine.batch_size = 2;
    config.run_id = "run-a".to_owned();

    let first = Discoverer::new(
        MockSearch::new(
            |query: &WidgetQuery| Ok(vec![widget_hit(&format!("acme/{}", query.query))]),
            |name: &str| Ok(repo_meta(name)),
        ),
        config.clone(),
    )
    .run()
    .await
    .expect("first discovery run");
    assert_eq!(first.repos.len(), 2);

    let first_state = KeywordEngine::load(config.engine.clone(), &shared).expect("first state");
    assert_eq!(
        first_state.coverage_pending_queries(),
        0,
        "the first run must cover both cold words"
    );
    let first_epoch = first_state.scheduler().context_epoch;

    let mut second_config = config;
    second_config.max_repos = 1;
    second_config.run_id = "run-b".to_owned();
    let second_engine =
        KeywordEngine::load(second_config.engine.clone(), &shared).expect("second state");
    let second = Discoverer::with_engine(
        MockSearch::new(
            |query: &WidgetQuery| Ok(vec![widget_hit(&format!("acme/{}", query.query))]),
            |name: &str| Ok(repo_meta(name)),
        ),
        second_config.clone(),
        second_engine,
    )
    .run()
    .await
    .expect("second discovery run");
    assert_eq!(second.repos.len(), 1);

    let second_state =
        KeywordEngine::load(second_config.engine.clone(), &shared).expect("second state");
    assert_eq!(
        second_state.scheduler().context_epoch,
        first_epoch + 1,
        "a new run id must start a new coverage context"
    );
    assert_eq!(
        second_state.coverage_pending_queries(),
        1,
        "the second run stopped after one word, so the other word must remain cold"
    );
}

#[tokio::test]
async fn a_new_run_searches_every_cold_word_despite_old_cooldowns() {
    let directory = tempfile::tempdir().expect("temp dir");
    let shared = directory
        .path()
        .join("state")
        .join("keyword-head-engine.json");
    let mut config = discovery_config(&["alpha", "beta", "gamma", "delta"]);
    config.state_path = Some(directory.path().join("out").join("keyword-engine.json"));
    config.shared_state_path = Some(shared.clone());
    config.max_repos = 4;
    config.engine.batch_size = 2;

    let mut old = KeywordEngine::new(config.engine.clone());
    old.set_context_signature("previous-run-context");
    for query in ["alpha", "beta", "gamma", "delta"] {
        for _ in 0..3 {
            old.record_run(query, 0);
        }
        assert!(
            old.stat(query).is_some_and(|stat| stat.cooldown > 0),
            "fixture must start with a legacy cooldown for {query}"
        );
    }
    old.save_to(&shared).expect("seed shared state");

    config.run_id = "fresh-run".to_owned();
    let resumed =
        KeywordEngine::load(config.engine.clone(), &shared).expect("load seeded shared state");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&calls);
    let outcome = Discoverer::with_engine(
        MockSearch::new(
            move |query: &WidgetQuery| {
                captured
                    .lock()
                    .expect("query capture")
                    .push(query.query.clone());
                Ok(vec![widget_hit(&format!("acme/{}", query.query))])
            },
            |name: &str| Ok(repo_meta(name)),
        ),
        config,
        resumed,
    )
    .run()
    .await
    .expect("fresh discovery run");

    assert_eq!(outcome.repos.len(), 4);
    let mut searched = calls.lock().expect("query capture").clone();
    searched.sort();
    searched.dedup();
    assert_eq!(
        searched,
        vec!["alpha", "beta", "delta", "gamma"],
        "every cold word must be searched before this run can finish"
    );
}

#[tokio::test]
async fn backend_retry_and_wait_metrics_are_reported() {
    let mut mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/a")]),
        |name: &str| Ok(repo_meta(name)),
    );
    mock.retries_per_call = 1;
    mock.waits_per_call = 1;
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(outcome.stats.http_requests, 2);
    assert_eq!(outcome.stats.retries, 2);
    assert_eq!(outcome.stats.waits, 2);
    assert!((outcome.stats.wait_seconds - 0.5).abs() < f64::EPSILON);
}

#[tokio::test]
async fn cooling_queries_are_waited_out_instead_of_terminating() {
    let calls = Arc::new(AtomicU64::new(0));
    let widget_calls = Arc::clone(&calls);
    let mock = MockSearch::new(
        move |_query: &WidgetQuery| {
            let call = widget_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                Ok(Vec::new())
            } else {
                Ok(vec![widget_hit("acme/a")])
            }
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha"]);
    config.engine.auto_replenish = false;
    config.engine.barren_rounds = 1;
    config.engine.cooldown_rounds = 3;
    config.engine.max_stalled_rounds = 5;
    config.max_repos = 1;
    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("discovery run");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(outcome.stats.discovered, 1);
    assert_eq!(outcome.stats.blank_rounds, 3);
    assert_eq!(outcome.stats.rounds, 4);
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
}

#[test]
fn gitee_adapter_implements_repo_search() {
    let client = GiteeClient::new(GiteeConfig::default()).expect("client");
    let search = GiteeSearch::new(client);
    fn assert_search<T: RepoSearch>(_search: &T) {}
    assert_search(&search);
    assert_eq!(search.metrics().requests, 0);
}

#[tokio::test]
async fn auto_channels_fall_back_from_recent_to_live_widget_and_emit_query_progress() {
    let mock = MockSearch::new(
        |query: &WidgetQuery| {
            if query.query == "live-hit" {
                Ok(vec![widget_hit("acme/live")])
            } else {
                Ok(Vec::new())
            }
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["unused"]);
    config.mode = DiscoveryMode::Auto;
    config.max_repos = 1;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::Recent, DiscoveryChannel::LiveWidget],
        recent_queries: vec!["recent-empty".to_owned()],
        recent_pages: 1,
        recent_user_expansion: false,
        live_queries: vec!["live-hit".to_owned()],
        live_pages: 1,
        repo_id_floor: 0,
        ..AutoConfig::default()
    };
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&events);
    let outcome = Discoverer::new(mock, config)
        .run_with_observer(move |event| {
            observed.lock().expect("events").push(event);
            true
        })
        .await
        .expect("auto discovery");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.source, "live_widget");
    assert_eq!(outcome.stats.channel_yields.get("recent"), Some(&0));
    assert_eq!(outcome.stats.channel_yields.get("live_widget"), Some(&1));
    let events = events.lock().expect("events");
    let first_progress = events
        .iter()
        .position(|event| matches!(event, DiscoveryEvent::Progress(_)))
        .expect("progress is emitted");
    let first_repo = events
        .iter()
        .position(|event| matches!(event, DiscoveryEvent::Repo(_)))
        .expect("repo is emitted");
    assert!(
        first_progress < first_repo,
        "the panel must see discovery progress before the first repo"
    );
    let DiscoveryEvent::Progress(progress) = &events[first_progress] else {
        unreachable!();
    };
    assert!(progress.queries > 0, "{progress:?}");
}

#[tokio::test]
async fn keyword_window_widening_revives_queries_and_accepts_an_older_repo() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/old")]),
        |name: &str| {
            let mut meta = repo_meta(name);
            meta.created_at = (chrono::Utc::now() - chrono::TimeDelta::days(20))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            Ok(meta)
        },
    );
    let mut config = discovery_config(&["alpha"]);
    config.gate.since_days = 7;
    config.max_repos = 1;
    config.engine.auto_replenish = false;
    config.engine.barren_rounds = 1;
    config.engine.max_stalled_rounds = 1;
    config.engine.window_widening = true;
    config.engine.widen_step_days = 30;
    config.engine.max_since_days = 365;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("window widening run");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.full_name, "acme/old");
    assert_eq!(outcome.stats.window_generation, 1);
    assert!(outcome.stats.since_days >= 37, "{:?}", outcome.stats);
}

#[tokio::test]
async fn auto_keyword_window_widening_refreshes_the_coverage_context() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/old")]),
        |name: &str| {
            let mut meta = repo_meta(name);
            meta.created_at = (chrono::Utc::now() - chrono::TimeDelta::days(20))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            Ok(meta)
        },
    );
    let mut config = discovery_config(&["alpha"]);
    config.mode = DiscoveryMode::Auto;
    config.gate.since_days = 7;
    config.max_repos = 1;
    config.engine.auto_replenish = false;
    config.engine.barren_rounds = 1;
    config.engine.max_stalled_rounds = 1;
    config.engine.window_widening = true;
    config.engine.widen_step_days = 30;
    config.engine.max_since_days = 365;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::Keyword],
        supply: akc_discover::SupplyConfig {
            enabled: false,
            ..akc_discover::SupplyConfig::default()
        },
        ..AutoConfig::default()
    };

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("auto keyword window widening");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.full_name, "acme/old");
    assert_eq!(outcome.stats.window_generation, 1);
    assert!(
        outcome.engine.context_epoch >= 2,
        "widening must refresh the keyword context: {:?}",
        outcome.engine
    );
}

#[tokio::test]
async fn range_channel_probes_repository_ids_inside_its_configured_bounds() {
    let mut mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |name: &str| Ok(repo_meta(name)),
    );
    mock.set_repo_id_detail(|repo_id| Ok(repo_meta(&format!("acme/range-{repo_id}"))));
    let detail_ids = Arc::clone(&mock.detail_id_calls);
    let mut config = discovery_config(&["unused"]);
    config.mode = DiscoveryMode::Auto;
    config.max_repos = 1;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::Range],
        repo_id_start: 1_000,
        repo_id_end: 1_005,
        repo_id_sample: 5,
        repo_id_workers: 1,
        ..AutoConfig::default()
    };

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("range discovery");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.source, "range");
    let ids = detail_ids.lock().expect("detail ids");
    assert!(!ids.is_empty());
    assert!(ids.iter().all(|id| (1_000..1_005).contains(id)), "{ids:?}");
}

#[tokio::test]
async fn supply_ladder_relaxes_star_fork_ceilings_and_replays_deferred_repos() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/hot")]),
        |name: &str| {
            let mut meta = repo_meta(name);
            meta.stars = 50;
            meta.forks = 30;
            Ok(meta)
        },
    );
    let mut config = discovery_config(&["unused"]);
    config.mode = DiscoveryMode::Auto;
    config.max_repos = 1;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::Recent],
        recent_queries: vec!["recent".to_owned()],
        recent_pages: 1,
        recent_user_expansion: false,
        repo_id_floor: 0,
        ..AutoConfig::default()
    };
    config.auto.supply.owner_cap_ladder = vec![10, 30];
    config.auto.supply.popularity_ladder = vec![20, 100];
    config.gate.max_stars = 5;
    config.gate.max_forks = 5;
    config.gate.max_repos_per_owner = 0;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("supply ladder");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.stats.max_stars, 100);
    assert_eq!(outcome.stats.max_forks, 100);
    assert!(outcome.stats.relax_level >= 3, "{:?}", outcome.stats);
}

#[tokio::test]
async fn owner_cap_ladder_replays_owner_capped_repositories() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/one"), widget_hit("acme/two")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["unused"]);
    config.mode = DiscoveryMode::Auto;
    config.max_repos = 2;
    config.gate.max_repos_per_owner = 1;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::Recent],
        recent_queries: vec!["recent".to_owned()],
        recent_pages: 1,
        recent_user_expansion: false,
        repo_id_floor: 0,
        ..AutoConfig::default()
    };
    config.auto.supply.owner_cap_ladder = vec![10];
    config.auto.supply.popularity_ladder = Vec::new();

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("owner ladder");

    assert_eq!(outcome.repos.len(), 2);
    assert!(outcome.stats.owner_cap >= 10);
    assert!(outcome.stats.owner_capped >= 1, "{:?}", outcome.stats);
}

#[tokio::test]
async fn recent_channel_expands_user_prefixes_and_owner_repositories() {
    let mut mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |name: &str| Ok(repo_meta(name)),
    );
    mock.set_recent_user_handlers(
        |prefix| {
            if prefix == "abc" {
                Ok(vec![UserHit {
                    login: "acme".to_owned(),
                    updated_at: chrono::Utc::now().to_rfc3339(),
                    public_repos: 1,
                }])
            } else {
                Ok(Vec::new())
            }
        },
        |owner| {
            if owner == "acme" {
                Ok(vec![repo_meta("acme/recent")])
            } else {
                Ok(Vec::new())
            }
        },
    );
    let mut config = discovery_config(&["unused"]);
    config.mode = DiscoveryMode::Auto;
    config.max_repos = 1;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::Recent],
        recent_queries: vec!["recent-empty".to_owned()],
        recent_pages: 1,
        recent_user_expansion: true,
        recent_prefixes: vec!["abc".to_owned()],
        recent_prefix_batch: 1,
        recent_prefix_batches: 1,
        repo_id_floor: 0,
        ..AutoConfig::default()
    };

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("recent user expansion");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.repos[0].repo.full_name, "acme/recent");
    assert_eq!(outcome.repos[0].source, "recent");
    assert_eq!(outcome.repos[0].query, "abc");
}

#[tokio::test]
async fn age_prefilter_shadow_keeps_candidate_and_records_false_drop() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            let mut hit = widget_hit_with_push("acme/recent", "2020-01-01 00:00:00");
            hit.repo_id = Some(51_530_001);
            Ok(vec![hit])
        },
        |name: &str| {
            let mut meta = repo_meta(name);
            meta.created_at = if name == "acme/stale" {
                "2020-01-01T00:00:00+08:00".to_owned()
            } else {
                Utc::now().to_rfc3339()
            };
            Ok(meta)
        },
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.gate.since_days = 1;
    config.engine.prefilter_mode = KeywordPrefilterMode::Shadow;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("shadow discovery");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(detail_calls.lock().expect("detail calls").len(), 1);
    assert_eq!(outcome.stats.prefilter_mode, "shadow");
    assert_eq!(outcome.stats.shadow_age_would_drop, 1);
    assert_eq!(outcome.stats.shadow_age_false_drop, 1);
}

#[tokio::test]
async fn keyword_repo_id_floor_skips_detail_even_in_shadow_mode() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            let mut hit = widget_hit_with_push("acme/old-id", "2026-12-13 00:00:00");
            hit.repo_id = Some(1);
            Ok(vec![hit])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.gate.since_days = 1;
    config.engine.prefilter_mode = KeywordPrefilterMode::Shadow;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    config.engine.barren_rounds = 100;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("shadow id-floor discovery");

    assert_eq!(outcome.repos.len(), 0);
    assert!(detail_calls.lock().expect("detail calls").is_empty());
    assert!(
        outcome
            .stats
            .prefiltered
            .get("repo_id_floor")
            .copied()
            .unwrap_or(0)
            >= 1,
        "{:?}",
        outcome.stats.prefiltered
    );
}

#[tokio::test]
async fn auto_keyword_channel_applies_repo_id_floor() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            let mut hit = widget_hit("acme/auto-old");
            hit.repo_id = Some(1);
            Ok(vec![hit])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.mode = DiscoveryMode::Auto;
    config.max_repos = 1;
    config.gate.since_days = 1;
    config.auto.channels = vec![DiscoveryChannel::Keyword];
    config.auto.keyword_max_queries = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    config.engine.barren_rounds = 100;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("auto keyword floor discovery");

    assert_eq!(outcome.repos.len(), 0);
    assert!(detail_calls.lock().expect("detail calls").is_empty());
    assert!(
        outcome
            .stats
            .prefiltered
            .get("repo_id_floor")
            .copied()
            .unwrap_or(0)
            >= 1,
        "{:?}",
        outcome.stats.prefiltered
    );
}

#[tokio::test]
async fn missing_repo_id_is_dropped_before_detail() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            let mut hit = widget_hit("acme/no-id");
            hit.repo_id = None;
            Ok(vec![hit])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.gate.since_days = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    config.engine.barren_rounds = 100;

    let _outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("missing id discovery");

    assert!(detail_calls.lock().expect("detail calls").is_empty());
}

#[tokio::test]
async fn keyword_page_candidate_cap_matches_python() {
    let hits: Vec<WidgetHit> = (0..100)
        .map(|index| {
            let mut hit = widget_hit(&format!("acme/page-{index:03}"));
            hit.repo_id = Some(51_530_001);
            hit
        })
        .collect();
    let mock = MockSearch::new(
        move |_query: &WidgetQuery| Ok(hits.clone()),
        |_name: &str| Err(DiscoverError::api_status(404)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 500;
    config.gate.since_days = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    config.engine.barren_rounds = 100;
    config.search.pages = 1;
    config.search.page_size = 100;
    config.search.detail_workers = 8;

    let _outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("candidate cap discovery");

    assert_eq!(
        detail_calls.lock().expect("detail calls").len(),
        80,
        "the keyword path must cap each page at the Python 80-candidate limit"
    );
}

#[tokio::test]
async fn keyword_dynamic_id_floor_uses_observed_max_id() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            let mut fresh = widget_hit("acme/fresh");
            fresh.repo_id = Some(52_000_000);
            let mut stale = widget_hit("acme/stale");
            stale.repo_id = Some(51_900_000);
            Ok(vec![fresh, stale])
        },
        |name: &str| {
            let mut meta = repo_meta(name);
            meta.created_at = Utc::now().to_rfc3339();
            Ok(meta)
        },
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.gate.since_days = 1;
    config.engine.auto_replenish = false;
    config.engine.max_stalled_rounds = 1;
    config.engine.barren_rounds = 100;
    config.search.page_size = 2;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("dynamic id-floor discovery");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(
        detail_calls.lock().expect("detail calls").as_slice(),
        ["acme/fresh"]
    );
    assert!(
        outcome
            .stats
            .prefiltered
            .get("repo_id_floor")
            .copied()
            .unwrap_or(0)
            >= 1,
        "{:?}",
        outcome.stats.prefiltered
    );
}

#[tokio::test]
async fn strict_age_prefilter_skips_detail_for_clearly_old_widget_hit() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            let mut hit = widget_hit_with_push("acme/old", "2020-01-01 00:00:00");
            hit.repo_id = Some(51_530_001);
            Ok(vec![hit])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    config.gate.since_days = 1;
    config.engine.prefilter_mode = KeywordPrefilterMode::StrictAge;
    config.engine.auto_replenish = false;

    let outcome = Discoverer::new(mock, config)
        .run()
        .await
        .expect("strict age discovery");

    assert!(detail_calls.lock().expect("detail calls").is_empty());
    assert_eq!(outcome.stats.prefiltered.get("older_than_window"), Some(&1));
    assert_eq!(outcome.stats.shadow_age_would_drop, 0);
}

#[tokio::test]
async fn terminal_failure_is_skipped_before_detail() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            Ok(vec![
                widget_hit("acme/known-dead"),
                widget_hit("acme/fresh"),
            ])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let detail_calls = Arc::clone(&mock.detail_calls);
    let mut config = discovery_config(&["alpha"]);
    config.max_repos = 1;
    let outcome = Discoverer::new(mock, config)
        .with_pre_admission_skip(HashSet::from(["acme/known-dead".to_owned()]))
        .run()
        .await
        .expect("discovery run");

    assert_eq!(
        *detail_calls.lock().expect("detail calls"),
        vec!["acme/fresh".to_owned()],
        "the known terminal failure must not consume a detail request"
    );
    assert_eq!(outcome.stats.prefiltered.get("terminal_failure"), Some(&1));
}

#[tokio::test]
async fn scan_feedback_reaches_persisted_engine_state() {
    let directory = tempfile::tempdir().expect("temp dir");
    let state_path = directory.path().join("keyword-engine.json");
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(Vec::new()),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = discovery_config(&["alpha"]);
    config.state_path = Some(state_path.clone());
    config.max_repos = 1;
    let (sender, receiver) = mpsc::sync_channel(4);
    sender
        .send(QueryFeedback {
            query: "alpha".to_owned(),
            scan_event: true,
            survivors: 3,
            valid: 1,
            high_value: 0,
            ..QueryFeedback::default()
        })
        .expect("send feedback");

    Discoverer::new(mock, config.clone())
        .with_feedback(receiver)
        .run()
        .await
        .expect("discovery run");

    let loaded = KeywordEngine::load(config.engine, &state_path).expect("load engine state");
    let stat = loaded.stat("alpha").expect("alpha feedback");
    assert_eq!(stat.scans, 1);
    assert_eq!(stat.survivors, 3);
    assert_eq!(stat.validated, 1);
    assert_eq!(stat.valid, 1);
}
