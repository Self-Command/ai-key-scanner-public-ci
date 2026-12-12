mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akc_discover::{
    AutoConfig, CodeSearchError, CodeSearchItem, CodeSearchPage, CodeSearchRequest,
    CodeSearchTransport, CodeSignalConfig, CodeSignalMode, DEFAULT_CODE_SEARCH_QUERIES,
    DiscoverError, Discoverer, DiscoveryChannel, DiscoveryConfig, DiscoveryMode,
    RepoRelevanceConfig,
};
use akc_gitee::WidgetQuery;
use async_trait::async_trait;

use common::{MockSearch, discovery_config, repo_meta, widget_hit};

struct CodeTransport {
    paths: Vec<String>,
    calls: AtomicUsize,
}

impl CodeTransport {
    fn with_paths(paths: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl CodeSearchTransport for CodeTransport {
    async fn search_page(
        &self,
        _request: CodeSearchRequest,
    ) -> Result<CodeSearchPage, CodeSearchError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(CodeSearchPage {
            items: self
                .paths
                .iter()
                .cloned()
                .map(|path| CodeSearchItem { path })
                .collect(),
        })
    }
}

fn relevance_config(mut config: DiscoveryConfig) -> DiscoveryConfig {
    config.relevance = RepoRelevanceConfig {
        enabled: true,
        ..RepoRelevanceConfig::default()
    };
    config
}

fn code_config(mut config: DiscoveryConfig, mode: CodeSignalMode) -> DiscoveryConfig {
    config.code_prefilter = CodeSignalConfig {
        mode,
        queries: DEFAULT_CODE_SEARCH_QUERIES
            .iter()
            .map(|query| (*query).to_owned())
            .collect(),
        ..CodeSignalConfig::default()
    };
    config
}

#[tokio::test]
async fn keyword_relevance_rejects_low_signal_repo() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/generic")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let config = relevance_config(discovery_config(&["alpha"]));
    let outcome = Discoverer::new(mock, config).run().await.expect("run");

    assert!(outcome.repos.is_empty());
    assert_eq!(outcome.stats.discovered, 0);
    assert_eq!(outcome.stats.relevance_seen, 1);
    assert_eq!(outcome.stats.relevance_rejected, 1);
    assert_eq!(
        outcome.stats.filtered_by_reason.get("low_relevance"),
        Some(&1)
    );
}

#[test]
fn non_scan_target_reason_is_preserved() {
    use akc_discover::RepoRelevanceGate;

    let gate = RepoRelevanceGate::new(RepoRelevanceConfig::default()).expect("gate");
    let repo = repo_meta("group/e2e-test-project").to_repo_info("keyword");
    let verdict = gate.score(&repo, "");
    assert_eq!(
        verdict.reasons.first().map(String::as_str),
        Some("non_scan_target")
    );
}

#[tokio::test]
async fn code_hit_overrides_low_metadata_relevance() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/generic")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = relevance_config(discovery_config(&["alpha"]));
    config.relevance.min_score = 99;
    config = code_config(config, CodeSignalMode::Hybrid);
    let transport = CodeTransport::with_paths(&["app.py"]);
    let outcome = Discoverer::new(mock, config)
        .with_code_search_transport(transport.clone())
        .run()
        .await
        .expect("run");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.stats.discovered, 1);
    assert_eq!(outcome.stats.relevance_rejected, 1);
    assert_eq!(outcome.stats.code_hit, 1);
    assert!(transport.calls.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn code_miss_rejects_in_code_mode() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/openai-agent")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let config = code_config(discovery_config(&["alpha"]), CodeSignalMode::Code);
    let transport = CodeTransport::with_paths(&[]);
    let outcome = Discoverer::new(mock, config)
        .with_code_search_transport(transport)
        .run()
        .await
        .expect("run");

    assert!(outcome.repos.is_empty());
    assert_eq!(outcome.stats.code_checked, 1);
    assert_eq!(outcome.stats.code_miss, 1);
    assert_eq!(
        outcome.stats.filtered_by_reason.get("code_prefilter_miss"),
        Some(&1)
    );
}

#[tokio::test]
async fn hybrid_miss_replays_metadata_fallback_after_producer_exhausts() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/openai-agent")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = code_config(
        relevance_config(discovery_config(&["alpha"])),
        CodeSignalMode::Hybrid,
    );
    config.max_repos = 1;
    let transport = CodeTransport::with_paths(&[]);
    let outcome = Discoverer::new(mock, config)
        .with_code_search_transport(transport)
        .run()
        .await
        .expect("run");

    assert_eq!(outcome.repos.len(), 1);
    assert_eq!(outcome.stats.code_miss, 1);
    assert_eq!(outcome.stats.code_fallback, 1);
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");
}

#[tokio::test]
async fn hybrid_fallback_never_overrides_relevance_failure() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/generic")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let config = code_config(
        relevance_config(discovery_config(&["alpha"])),
        CodeSignalMode::Hybrid,
    );
    let transport = CodeTransport::with_paths(&[]);
    let outcome = Discoverer::new(mock, config)
        .with_code_search_transport(transport)
        .run()
        .await
        .expect("run");

    assert!(outcome.repos.is_empty());
    assert_eq!(outcome.stats.code_fallback, 0);
    assert_eq!(outcome.stats.relevance_rejected, 1);
}

#[tokio::test]
async fn candidate_cap_defers_without_losing_metadata_approved_repos() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| {
            Ok(vec![
                widget_hit("acme/openai-one"),
                widget_hit("acme/openai-two"),
            ])
        },
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = code_config(
        relevance_config(discovery_config(&["alpha"])),
        CodeSignalMode::Hybrid,
    );
    config.max_repos = 2;
    config.code_prefilter.max_candidates = 1;
    let transport = CodeTransport::with_paths(&[]);
    let outcome = Discoverer::new(mock, config)
        .with_code_search_transport(transport.clone())
        .run()
        .await
        .expect("run");

    assert_eq!(outcome.repos.len(), 2);
    assert_eq!(outcome.stats.code_checked, 1);
    assert_eq!(outcome.stats.code_fallback, 2);
    assert_eq!(
        transport.calls.load(Ordering::SeqCst),
        DEFAULT_CODE_SEARCH_QUERIES.len()
    );
}

#[tokio::test]
async fn auto_live_channel_uses_the_same_relevance_gate() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/generic")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let mut config = relevance_config(discovery_config(&["alpha"]));
    config.mode = DiscoveryMode::Auto;
    config.auto = AutoConfig {
        channels: vec![DiscoveryChannel::LiveWidget],
        live_queries: vec!["alpha".to_owned()],
        live_pages: 1,
        detail_workers: 1,
        repo_id_floor: 0,
        supply: akc_discover::SupplyConfig {
            enabled: false,
            ..akc_discover::SupplyConfig::default()
        },
        ..AutoConfig::default()
    };
    let outcome = Discoverer::new(mock, config).run().await.expect("run");

    assert!(outcome.repos.is_empty());
    assert_eq!(outcome.stats.relevance_seen, 1);
    assert_eq!(outcome.stats.relevance_rejected, 1);
}

#[tokio::test]
async fn range_and_star_gate_still_runs_before_code_prefilter() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/openai-agent")]),
        |name: &str| {
            let mut meta = repo_meta(name);
            meta.stars = 100;
            Ok(meta)
        },
    );
    let mut config = code_config(discovery_config(&["alpha"]), CodeSignalMode::Code);
    config.gate.max_stars = 5;
    let transport = CodeTransport::with_paths(&["app.py"]);
    let outcome = Discoverer::new(mock, config)
        .with_code_search_transport(transport.clone())
        .run()
        .await
        .expect("run");

    assert!(outcome.repos.is_empty());
    assert_eq!(outcome.stats.code_checked, 0);
    assert_eq!(transport.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        outcome.stats.gated_by_reason.get("too_many_stars"),
        Some(&1)
    );
}

#[tokio::test]
async fn code_mode_without_transport_fails_before_search() {
    let mock = MockSearch::new(
        |_query: &WidgetQuery| Ok(vec![widget_hit("acme/openai-agent")]),
        |name: &str| Ok(repo_meta(name)),
    );
    let widget_calls = Arc::clone(&mock.widget_calls);
    let config = code_config(discovery_config(&["alpha"]), CodeSignalMode::Code);
    let error = Discoverer::new(mock, config)
        .run()
        .await
        .expect_err("missing transport must fail");

    assert!(matches!(error, DiscoverError::InvalidConfig(_)));
    assert!(widget_calls.lock().expect("widget calls").is_empty());
}
