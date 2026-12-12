use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akc_core::models::RepoInfo;
use akc_discover::{
    CodeSearchError, CodeSearchErrorKind, CodeSearchItem, CodeSearchPage, CodeSearchRequest,
    CodeSearchTransport, CodeSignalConfig, CodeSignalMode, CodeSignalPrefilter, CodeSignalStatus,
    DEFAULT_CODE_SEARCH_QUERIES, extract_search_paths, prefilter_fingerprint,
};
use async_trait::async_trait;
use serde_json::json;

#[derive(Clone)]
enum Reply {
    Paths(Vec<String>),
    Error {
        kind: CodeSearchErrorKind,
        message: String,
    },
}

#[derive(Clone)]
struct MockTransport {
    replies: Arc<HashMap<String, Reply>>,
    calls: Arc<Mutex<Vec<CodeSearchRequest>>>,
    active: Arc<AtomicUsize>,
    max_active: Arc<AtomicUsize>,
    delay: Duration,
}

impl MockTransport {
    fn new(replies: impl IntoIterator<Item = (&'static str, Reply)>, delay: Duration) -> Self {
        Self {
            replies: Arc::new(
                replies
                    .into_iter()
                    .map(|(query, reply)| (query.to_owned(), reply))
                    .collect(),
            ),
            calls: Arc::new(Mutex::new(Vec::new())),
            active: Arc::new(AtomicUsize::new(0)),
            max_active: Arc::new(AtomicUsize::new(0)),
            delay,
        }
    }

    fn calls(&self) -> Vec<CodeSearchRequest> {
        self.calls.lock().expect("calls").clone()
    }
}

#[async_trait]
impl CodeSearchTransport for MockTransport {
    async fn search_page(
        &self,
        request: CodeSearchRequest,
    ) -> Result<CodeSearchPage, CodeSearchError> {
        self.calls.lock().expect("calls").push(request.clone());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        self.active.fetch_sub(1, Ordering::SeqCst);
        match self.replies.get(&request.query).cloned() {
            Some(Reply::Paths(paths)) => Ok(CodeSearchPage {
                items: paths
                    .into_iter()
                    .map(|path| CodeSearchItem { path })
                    .collect(),
            }),
            Some(Reply::Error { kind, message }) => Err(CodeSearchError::new(kind, message)),
            None => Ok(CodeSearchPage::default()),
        }
    }
}

fn repo(branch: &str) -> RepoInfo {
    RepoInfo {
        full_name: "owner/repo".to_owned(),
        repo_id: Some(42),
        metadata: BTreeMap::from([("default_branch".to_owned(), json!(branch))]),
        ..RepoInfo::default()
    }
}

#[tokio::test]
async fn hit_stops_after_first_matching_query() {
    let transport = Arc::new(MockTransport::new(
        [
            ("OPENAI_API_KEY", Reply::Paths(vec!["app.py".to_owned()])),
            ("sk-proj-", Reply::Paths(vec!["other.py".to_owned()])),
        ],
        Duration::ZERO,
    ));
    let prefilter = CodeSignalPrefilter::new(
        transport.clone(),
        CodeSignalConfig {
            queries: vec!["OPENAI_API_KEY".to_owned(), "sk-proj-".to_owned()],
            concurrency: 1,
            min_hits: 1,
            ..CodeSignalConfig::default()
        },
    );
    let verdict = prefilter.check(&repo("main")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Hit);
    assert_eq!(verdict.paths, vec!["app.py"]);
    assert_eq!(
        transport
            .calls()
            .iter()
            .map(|call| call.query.clone())
            .collect::<Vec<_>>(),
        vec!["OPENAI_API_KEY"]
    );
}

#[tokio::test]
async fn miss_and_missing_branch_are_distinct() {
    let transport = Arc::new(MockTransport::new([], Duration::ZERO));
    let prefilter = CodeSignalPrefilter::new(
        transport,
        CodeSignalConfig {
            queries: vec!["OPENAI_API_KEY".to_owned()],
            ..CodeSignalConfig::default()
        },
    );
    assert_eq!(
        prefilter.check(&repo("main")).await.status,
        CodeSignalStatus::Miss
    );
    let verdict = prefilter.check(&repo("")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Unsupported);
    assert_eq!(verdict.error, "missing_default_branch");
}

#[tokio::test]
async fn unsupported_errors_are_classified_separately_from_transport_errors() {
    let transport = Arc::new(MockTransport::new(
        [(
            "OPENAI_API_KEY",
            Reply::Error {
                kind: CodeSearchErrorKind::Unsupported,
                message: "code search unavailable".to_owned(),
            },
        )],
        Duration::ZERO,
    ));
    let prefilter = CodeSignalPrefilter::new(
        transport,
        CodeSignalConfig {
            queries: vec!["OPENAI_API_KEY".to_owned()],
            ..CodeSignalConfig::default()
        },
    );
    let verdict = prefilter.check(&repo("main")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Unsupported);
    assert_eq!(verdict.error, "code search unavailable");
}

#[tokio::test]
async fn max_queries_per_repo_is_applied_in_order() {
    let transport = Arc::new(MockTransport::new([], Duration::ZERO));
    let config = CodeSignalConfig {
        queries: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        max_queries_per_repo: 2,
        concurrency: 1,
        ..CodeSignalConfig::default()
    };
    let prefilter = CodeSignalPrefilter::new(transport.clone(), config);
    assert_eq!(
        prefilter.check(&repo("main")).await.status,
        CodeSignalStatus::Miss
    );
    assert_eq!(
        transport
            .calls()
            .iter()
            .map(|call| call.query.clone())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
}

#[tokio::test]
async fn default_query_set_is_unlimited_and_keeps_provider_domains() {
    assert_eq!(DEFAULT_CODE_SEARCH_QUERIES.len(), 15);
    assert_eq!(
        &DEFAULT_CODE_SEARCH_QUERIES[12..],
        &["api.anthropic.com", "api.deepseek.com", "api.moonshot.cn"]
    );
    let transport = Arc::new(MockTransport::new([], Duration::ZERO));
    let prefilter = CodeSignalPrefilter::new(
        transport.clone(),
        CodeSignalConfig {
            concurrency: 6,
            ..CodeSignalConfig::default()
        },
    );
    let verdict = prefilter.check(&repo("main")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Miss);
    assert_eq!(transport.calls().len(), 15);
}

#[tokio::test]
async fn concurrency_is_bounded_and_hits_can_short_circuit() {
    let transport = Arc::new(MockTransport::new(
        [
            ("a", Reply::Paths(vec!["a.py".to_owned()])),
            ("b", Reply::Paths(vec!["b.py".to_owned()])),
            ("c", Reply::Paths(vec!["c.py".to_owned()])),
        ],
        Duration::from_millis(50),
    ));
    let prefilter = CodeSignalPrefilter::new(
        transport.clone(),
        CodeSignalConfig {
            queries: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            concurrency: 2,
            min_hits: 1,
            ..CodeSignalConfig::default()
        },
    );
    let verdict = prefilter.check(&repo("main")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Hit);
    assert!(transport.max_active.load(Ordering::SeqCst) <= 2);
}

#[tokio::test]
async fn hung_transport_is_bounded_by_the_chunk_budget() {
    let transport = Arc::new(MockTransport::new([], Duration::from_secs(30)));
    let prefilter = CodeSignalPrefilter::new(
        transport,
        CodeSignalConfig {
            queries: vec!["OPENAI_API_KEY".to_owned()],
            concurrency: 1,
            timeout_s: 1.0,
            retries: 1,
            ..CodeSignalConfig::default()
        },
    );
    let verdict = prefilter.check(&repo("main")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Error);
    assert_eq!(verdict.error, "code_prefilter_chunk_timeout");
}

#[tokio::test]
async fn off_mode_is_a_hit_without_transport_calls() {
    let transport = Arc::new(MockTransport::new([], Duration::ZERO));
    let prefilter = CodeSignalPrefilter::new(
        transport.clone(),
        CodeSignalConfig {
            mode: CodeSignalMode::Off,
            ..CodeSignalConfig::default()
        },
    );
    let verdict = prefilter.check(&repo("main")).await;
    assert_eq!(verdict.status, CodeSignalStatus::Hit);
    assert_eq!(verdict.error, "prefilter_disabled");
    assert!(transport.calls().is_empty());
}

#[test]
fn fingerprint_matches_python_and_ignores_cap() {
    let config = CodeSignalConfig {
        queries: vec!["c".to_owned(), "b".to_owned(), "a".to_owned()],
        max_queries_per_repo: 1,
        ..CodeSignalConfig::default()
    };
    assert_eq!(
        prefilter_fingerprint(&config),
        "57997530e9aedf7f918208bd749f80efca4c970337f133b6117f9d60b61fed93"
    );
    let reordered = CodeSignalConfig {
        queries: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        max_queries_per_repo: 99,
        ..config
    };
    assert_eq!(
        prefilter_fingerprint(&reordered),
        "57997530e9aedf7f918208bd749f80efca4c970337f133b6117f9d60b61fed93"
    );
    let code_mode = CodeSignalConfig {
        mode: CodeSignalMode::Code,
        queries: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        min_hits: 2,
        ..CodeSignalConfig::default()
    };
    assert_eq!(
        prefilter_fingerprint(&code_mode),
        "d4ef738c0a84d8ecab06d839a919b5aa8fb9cd6e48aa9f3a90b4a28647dd547d"
    );
}

#[test]
fn response_error_classification_matches_python() {
    assert_eq!(
        CodeSearchError::from_response(404, "", "missing").kind,
        CodeSearchErrorKind::Unsupported
    );
    assert_eq!(
        CodeSearchError::from_response(403, "", "forbidden").kind,
        CodeSearchErrorKind::Unsupported
    );
    assert_eq!(
        CodeSearchError::from_response(429, "", "limited").kind,
        CodeSearchErrorKind::RateLimited
    );
    assert_eq!(
        CodeSearchError::from_response(500, "RETRY_EXHAUSTED", "retry").kind,
        CodeSearchErrorKind::RateLimited
    );
    assert_eq!(
        CodeSearchError::from_response(500, "", "server").kind,
        CodeSearchErrorKind::Error
    );
}

#[test]
fn extract_search_paths_deduplicates() {
    let items = vec![
        CodeSearchItem {
            path: "a.py".to_owned(),
        },
        CodeSearchItem {
            path: "a.py".to_owned(),
        },
        CodeSearchItem {
            path: "b/.env".to_owned(),
        },
        CodeSearchItem {
            path: "  ".to_owned(),
        },
    ];
    assert_eq!(extract_search_paths(&items), vec!["a.py", "b/.env"]);
}
