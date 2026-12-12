//! Official API tests: detail, search fallback, tree and blob endpoints.

mod common;

use akc_gitee::{GiteeClient, GiteeError, RepoSearch, RepoSort, SortOrder, TreeEntryKind};
use common::{MockReply, MockServer};
use serde_json::{Value, json};

fn repo_payload() -> Value {
    json!({
        "id": 42,
        "full_name": "acme/key-leak",
        "html_url": "https://gitee.com/acme/key-leak",
        "clone_url": "https://gitee.com/acme/key-leak",
        "description": "demo repository",
        "default_branch": "main",
        "created_at": "2026-11-01T10:00:00+08:00",
        "updated_at": "2026-11-02T10:00:00+08:00",
        "pushed_at": "2026-11-03T10:00:00+08:00",
        "stargazers_count": 3,
        "forks_count": 1,
        "watches_count": 5,
        "fork": false,
        "size": 128,
        "language": "Rust",
        "topics": ["ai", "secrets"],
    })
}

fn tree_payload() -> Value {
    json!({
        "sha": "tree-sha",
        "truncated": true,
        "tree": [
            {"path": "src/main.rs", "sha": "blob-a", "type": "blob", "size": 120, "mode": "100644"},
            {"path": "src", "sha": "tree-b", "type": "tree"},
            {"path": "sub", "sha": "commit-c", "type": "commit"},
        ],
    })
}

#[tokio::test]
async fn repo_detail_parses_metadata_and_sends_token_only_in_header() {
    let server = MockServer::start(|_index, _request| MockReply::json(200, repo_payload())).await;
    let client = server.client_with_token("secret-token");
    let meta = client
        .repo_detail("acme/key-leak")
        .await
        .expect("repo detail succeeds");
    assert_eq!(meta.repo_id, Some(42));
    assert_eq!(meta.full_name, "acme/key-leak");
    assert_eq!(meta.owner(), "acme");
    assert_eq!(meta.name(), "key-leak");
    assert_eq!(meta.html_url, "https://gitee.com/acme/key-leak");
    assert_eq!(meta.clone_url, "https://gitee.com/acme/key-leak.git");
    assert_eq!(meta.description, "demo repository");
    assert_eq!(meta.default_branch, "main");
    assert_eq!(meta.created_at, "2026-11-01T10:00:00+08:00");
    assert_eq!(meta.stars, 3);
    assert_eq!(meta.forks, 1);
    assert_eq!(meta.watches, 5);
    assert!(!meta.fork);
    assert_eq!(meta.size_kb, 128);
    assert_eq!(meta.language.as_deref(), Some("Rust"));
    assert_eq!(meta.topics, ["ai", "secrets"]);
    assert_eq!(meta.raw.get("full_name"), Some(&json!("acme/key-leak")));

    let info = meta.to_repo_info("gitee_search");
    assert_eq!(info.repo_key(), "gitee.com/acme/key-leak");
    assert_eq!(info.repo_id, Some(42));
    assert_eq!(info.stars, 3);
    assert_eq!(info.forks, 1);
    assert_eq!(info.source, "gitee_search");
    assert_eq!(info.created_at, "2026-11-01T10:00:00+08:00");
    assert_eq!(info.metadata_str("default_branch"), Some("main"));
    assert_eq!(info.metadata_str("description"), Some("demo repository"));
    assert_eq!(info.metadata_str("language"), Some("Rust"));
    assert_eq!(info.metadata.get("topics"), Some(&json!(["ai", "secrets"])));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/api/v5/repos/acme/key-leak");
    assert_eq!(request.query, "");
    assert_eq!(request.header("authorization"), Some("token secret-token"));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert!(!request.path.contains("secret-token"));
    assert!(!request.query.contains("secret-token"));
}

#[tokio::test]
async fn repo_detail_404_is_a_status_error() {
    let server = MockServer::start(|_index, _request| MockReply::text(404, "not found")).await;
    let client = server.client();
    let error = client
        .repo_detail("acme/missing")
        .await
        .expect_err("404 must surface");
    match error {
        GiteeError::Status { status, body } => {
            assert_eq!(status, 404);
            assert_eq!(body, "not found");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn official_search_sends_03_parameters_and_parses_results() {
    let server =
        MockServer::start(|_index, _request| MockReply::json(200, json!([repo_payload()]))).await;
    let client = server.client();
    let search = RepoSearch::new("api key")
        .page(2)
        .per_page(500)
        .sort(RepoSort::Stars)
        .order(SortOrder::Asc)
        .owner("acme")
        .fork(false)
        .language("Rust");
    let repos = client
        .search_repositories(&search)
        .await
        .expect("official search succeeds");
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0].full_name, "acme/key-leak");
    assert_eq!(repos[0].stars, 3);

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/api/v5/search/repositories");
    assert_eq!(request.query_value("q").as_deref(), Some("api key"));
    assert_eq!(request.query_value("sort").as_deref(), Some("stars_count"));
    assert_eq!(request.query_value("order").as_deref(), Some("asc"));
    assert_eq!(
        request.query_value("per_page").as_deref(),
        Some("100"),
        "Gitee caps per_page at 100"
    );
    assert_eq!(request.query_value("page").as_deref(), Some("2"));
    assert_eq!(request.query_value("owner").as_deref(), Some("acme"));
    assert_eq!(request.query_value("fork").as_deref(), Some("false"));
    assert_eq!(request.query_value("language").as_deref(), Some("Rust"));
    assert_eq!(
        request.header("authorization"),
        None,
        "API calls are anonymous when no token is configured"
    );
}

#[tokio::test]
async fn widget_405_automatically_falls_back_to_official_search_and_latches() {
    let server = MockServer::start(|_index, request| {
        if request.path.starts_with("/v1/search/widget/") {
            MockReply::text(405, "security captcha")
        } else if request.path == "/api/v5/search/repositories" {
            MockReply::json(200, json!([repo_payload()]))
        } else {
            MockReply::text(404, "unexpected path")
        }
    })
    .await;
    let client = GiteeClient::new(server.config_with_attempts(1).with_token("secret-token"))
        .expect("client builds");
    let hits = client
        .search_widget(&akc_gitee::WidgetQuery::new("ai"))
        .await
        .expect("405 falls back to the official API");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].full_name, "acme/key-leak");
    assert_eq!(hits[0].repo_id, Some(42));
    assert_eq!(hits[0].stars, 3);

    let second = client
        .search_widget(&akc_gitee::WidgetQuery::new("anthropic"))
        .await
        .expect("the fallback is latched");
    assert_eq!(second.len(), 1);

    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].path, "/v1/search/widget/wong1slagnlmzwvsu5ya");
    assert_eq!(
        requests[0].header("authorization"),
        None,
        "the widget request must never carry the API token"
    );
    assert_eq!(requests[1].path, "/api/v5/search/repositories");
    assert_eq!(
        requests[1].header("authorization"),
        Some("token secret-token")
    );
    assert_eq!(
        requests[2].path, "/api/v5/search/repositories",
        "later calls skip the known-broken widget"
    );
}

#[tokio::test]
async fn official_search_rejects_a_non_array_body() {
    let server =
        MockServer::start(|_index, _request| MockReply::json(200, json!({"message": "no"}))).await;
    let client = server.client();
    let error = client
        .search_repositories(&RepoSearch::new("ai"))
        .await
        .expect_err("wrong shape must surface");
    assert!(matches!(error, GiteeError::Parse(_)));
}

#[tokio::test]
async fn tree_listing_keeps_truncation_flag_and_entries() {
    let server = MockServer::start(|_index, _request| MockReply::json(200, tree_payload())).await;
    let client = server.client();
    let listing = client
        .list_tree_page("acme/tree-demo", "main")
        .await
        .expect("tree listing succeeds");
    assert!(listing.truncated);
    assert_eq!(listing.sha, "tree-sha");
    assert_eq!(listing.entries.len(), 3);
    let first = &listing.entries[0];
    assert_eq!(first.path, "src/main.rs");
    assert_eq!(first.sha, "blob-a");
    assert_eq!(first.kind, TreeEntryKind::Blob);
    assert!(first.kind.is_blob());
    assert_eq!(first.size, Some(120));
    assert_eq!(first.mode.as_deref(), Some("100644"));
    assert_eq!(listing.entries[1].kind, TreeEntryKind::Tree);
    assert_eq!(listing.entries[1].size, None);
    assert_eq!(listing.entries[2].kind.as_str(), "commit");

    let entries = client
        .list_tree("acme/tree-demo", "main")
        .await
        .expect("plain tree listing succeeds");
    assert_eq!(entries.len(), 3);

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].path,
        "/api/v5/repos/acme/tree-demo/git/trees/main"
    );
    assert_eq!(requests[0].query_value("recursive").as_deref(), Some("1"));
}

#[tokio::test]
async fn tree_ref_with_slash_is_one_percent_encoded_segment() {
    let server =
        MockServer::start(|_index, _request| MockReply::json(200, json!({"sha": "s", "tree": []})))
            .await;
    let client = server.client();
    client
        .list_tree_page("acme/tree-demo", "feature/x")
        .await
        .expect("tree listing succeeds");
    let request = &server.requests()[0];
    assert_eq!(
        request.path,
        "/api/v5/repos/acme/tree-demo/git/trees/feature%2Fx"
    );
}

#[tokio::test]
async fn empty_ref_or_sha_is_rejected_locally() {
    let server = MockServer::start(|_index, _request| MockReply::empty(500)).await;
    let client = server.client();
    assert!(matches!(
        client.list_tree_page("acme/tree-demo", "").await,
        Err(GiteeError::InvalidArgument(_))
    ));
    assert!(matches!(
        client.get_blob("acme/tree-demo", "").await,
        Err(GiteeError::InvalidArgument(_))
    ));
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn malformed_full_name_is_rejected_locally() {
    let server = MockServer::start(|_index, _request| MockReply::empty(500)).await;
    let client = server.client();
    for full_name in ["acme", "acme/repo/extra", "/repo", "acme/"] {
        assert!(matches!(
            client.repo_detail(full_name).await,
            Err(GiteeError::InvalidArgument(_))
        ));
    }
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn blob_decodes_base64_and_sends_token() {
    let server = MockServer::start(|_index, _request| {
        MockReply::json(
            200,
            json!({"content": "aGVsbG8sIGtleSEK\n", "encoding": "base64"}),
        )
    })
    .await;
    let client = server.client_with_token("secret-token");
    let bytes = client
        .get_blob("acme/tree-demo", "blob-a")
        .await
        .expect("blob decodes");
    assert_eq!(bytes, b"hello, key!\n");
    let request = &server.requests()[0];
    assert_eq!(
        request.path,
        "/api/v5/repos/acme/tree-demo/git/blobs/blob-a"
    );
    assert_eq!(request.header("authorization"), Some("token secret-token"));
}

#[tokio::test]
async fn blob_parse_failures_are_clear() {
    let server = MockServer::start(|_index, _request| {
        MockReply::json(200, json!({"content": "!!!", "encoding": "base64"}))
    })
    .await;
    let client = server.client();
    let error = client
        .get_blob("acme/tree-demo", "blob-a")
        .await
        .expect_err("invalid base64 must surface");
    assert!(matches!(error, GiteeError::Parse(_)));

    let unsupported = MockServer::start(|_index, _request| {
        MockReply::json(200, json!({"content": "aGVsbG8=", "encoding": "utf-8"}))
    })
    .await;
    let error = unsupported
        .client()
        .get_blob("acme/tree-demo", "blob-a")
        .await
        .expect_err("unsupported encoding must surface");
    assert!(matches!(error, GiteeError::Parse(_)));
}
