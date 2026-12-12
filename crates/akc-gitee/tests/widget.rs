//! Widget-search tests: request shape, parsing, pagination and error paths.

mod common;

use akc_gitee::{GiteeClient, GiteeConfig, GiteeError, WidgetQuery, WidgetTransport};
use common::{MockReply, MockServer};
use serde_json::{Value, json};

fn widget_payload() -> Value {
    json!({
        "hits": {
            "total": 2,
            "hits": [
                {
                    "_id": "1001",
                    "fields": {
                        "url": ["https://gitee.com/acme/key-leak"],
                        "count.star": [3],
                        "count.fork": [1],
                        "fork": [0],
                        "description": ["demo repository"],
                        "language": ["Rust"],
                        "last_push_at": ["2026-12-01 10:00:00"],
                    }
                },
                {
                    "_id": 1002,
                    "fields": {
                        "url": "https://gitee.com/acme/other",
                        "count.star": 7,
                        "count.fork": 2,
                        "fork": 1,
                        "description": "second repository",
                        "language": "Go",
                        "last_push_at": "2026-11-30 10:00:00",
                    }
                }
            ]
        }
    })
}

#[tokio::test]
async fn widget_curl_transport_sends_the_same_request() {
    let server = MockServer::start(|_index, _request| MockReply::json(200, widget_payload())).await;
    let client = GiteeClient::new(
        server
            .config()
            .with_widget_transport(WidgetTransport::Curl)
            .with_widget_impersonate_bin(""),
    )
    .expect("curl widget client builds");

    let hits = client
        .search_widget(&WidgetQuery::new("api key"))
        .await
        .expect("curl widget search succeeds");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].full_name, "acme/key-leak");

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.path, "/v1/search/widget/wong1slagnlmzwvsu5ya");
    assert_eq!(request.query_value("q").as_deref(), Some("api key"));
    assert_eq!(request.query_value("from").as_deref(), Some("0"));
    assert_eq!(request.query_value("size").as_deref(), Some("20"));
    assert_eq!(request.header("referer"), Some("https://so.gitee.com/"));
    assert_eq!(request.header("authorization"), None);
}

#[tokio::test]
async fn widget_search_parses_hits_and_sends_03_request() {
    let server = MockServer::start(|_index, _request| MockReply::json(200, widget_payload())).await;
    let client = server.client_with_token("secret-token");
    let hits = client
        .search_widget(&WidgetQuery::new("api key"))
        .await
        .expect("widget search succeeds");
    assert_eq!(hits.len(), 2);

    let first = &hits[0];
    assert_eq!(first.repo_id, Some(1001));
    assert_eq!(first.full_name, "acme/key-leak");
    assert_eq!(first.owner, "acme");
    assert_eq!(first.name(), "key-leak");
    assert_eq!(first.url, "https://gitee.com/acme/key-leak");
    assert_eq!(first.description, "demo repository");
    assert_eq!(first.stars, 3);
    assert_eq!(first.forks, 1);
    assert!(!first.is_fork);
    assert_eq!(first.language.as_deref(), Some("Rust"));
    assert_eq!(first.last_push_at, "2026-12-01 10:00:00");

    let second = &hits[1];
    assert_eq!(second.repo_id, Some(1002));
    assert_eq!(second.full_name, "acme/other");
    assert_eq!(second.stars, 7);
    assert_eq!(second.forks, 2);
    assert!(second.is_fork);
    assert_eq!(second.language.as_deref(), Some("Go"));

    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, axum::http::Method::GET);
    assert_eq!(request.path, "/v1/search/widget/wong1slagnlmzwvsu5ya");
    assert_eq!(request.query_value("query").as_deref(), Some("1048"));
    assert_eq!(request.query_value("q").as_deref(), Some("api key"));
    assert_eq!(request.query_value("from").as_deref(), Some("0"));
    assert_eq!(request.query_value("size").as_deref(), Some("20"));
    assert_eq!(request.query_value("sort_by_f").as_deref(), Some(""));
    assert_eq!(request.header("referer"), Some("https://so.gitee.com/"));
    assert_eq!(request.header("userid"), Some("gitee-key-scan"));
    assert_eq!(request.header("user-agent"), Some("Mozilla/5.0"));
    assert_eq!(request.header("accept"), Some("application/json"));
    assert_eq!(
        request.header("authorization"),
        None,
        "widget requests must never send the API token"
    );
}

#[tokio::test]
async fn widget_pagination_uses_from_offset() {
    let server =
        MockServer::start(|_index, _request| MockReply::json(200, json!({"hits": {"hits": []}})))
            .await;
    let client = server.client();
    let hits = client
        .search_widget(&WidgetQuery::new("ai").page(3).size(40))
        .await
        .expect("widget search succeeds");
    assert!(hits.is_empty());
    let request = &server.requests()[0];
    assert_eq!(request.query_value("from").as_deref(), Some("80"));
    assert_eq!(request.query_value("size").as_deref(), Some("40"));
}

#[tokio::test]
async fn widget_rejects_out_of_range_pages_without_a_request() {
    let server = MockServer::start(|_index, _request| MockReply::empty(500)).await;
    let client = server.client();
    let rejected = [
        WidgetQuery::new("ai").page(0),
        WidgetQuery::new("ai").page(11),
        WidgetQuery::new("ai").page(3).size(100),
    ];
    for query in rejected {
        let error = client
            .search_widget(&query)
            .await
            .expect_err("page must be rejected");
        assert!(matches!(error, GiteeError::InvalidArgument(_)));
    }
    assert_eq!(server.request_count(), 0);
}

#[tokio::test]
async fn widget_retries_429_with_retry_after() {
    let server = MockServer::start(|index, _request| {
        if index < 2 {
            MockReply::empty(429).header("retry-after", "0")
        } else {
            MockReply::json(200, json!({"hits": {"hits": []}}))
        }
    })
    .await;
    let client = GiteeClient::new(server.config_with_attempts(4)).expect("client builds");
    let hits = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect("retry recovers");
    assert!(hits.is_empty());
    assert_eq!(server.request_count(), 3);
    let metrics = client.metrics();
    assert_eq!(metrics.requests, 3);
    assert_eq!(metrics.retries, 2);
    assert_eq!(metrics.rate_limit_waits, 2);
}

#[tokio::test]
async fn widget_exhausted_429_is_rate_limited() {
    let server =
        MockServer::start(|_index, _request| MockReply::empty(429).header("retry-after", "0"))
            .await;
    let client = GiteeClient::new(server.config_with_attempts(2)).expect("client builds");
    let error = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect_err("rate limit must surface");
    match error {
        GiteeError::RateLimited {
            status, attempts, ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(attempts, 2);
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(server.request_count(), 2);
    assert_eq!(client.metrics().retries, 1);
}

#[tokio::test]
async fn widget_403_without_retry_after_is_an_auth_error() {
    let server = MockServer::start(|_index, _request| MockReply::text(403, "forbidden")).await;
    let client = GiteeClient::new(server.config_with_attempts(4)).expect("client builds");
    let error = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect_err("403 must surface");
    match error {
        GiteeError::Auth { status, body } => {
            assert_eq!(status, 403);
            assert_eq!(body, "forbidden");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(server.request_count(), 1, "auth errors are not retried");
    assert_eq!(client.metrics().retries, 0);
}

#[tokio::test]
async fn widget_403_with_retry_after_is_retried() {
    let server = MockServer::start(|index, _request| {
        if index == 0 {
            MockReply::text(403, "slow down").header("retry-after", "0")
        } else {
            MockReply::json(200, json!({"hits": {"hits": []}}))
        }
    })
    .await;
    let client = GiteeClient::new(server.config_with_attempts(2)).expect("client builds");
    client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect("403 with Retry-After is retried");
    assert_eq!(server.request_count(), 2);
    assert_eq!(client.metrics().rate_limit_waits, 1);
}

#[tokio::test]
async fn widget_401_is_an_auth_error() {
    let server = MockServer::start(|_index, _request| MockReply::text(401, "unauthorized")).await;
    let client = server.client_with_token("bad-token");
    let error = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect_err("401 must surface");
    assert!(matches!(error, GiteeError::Auth { status: 401, .. }));
    assert_eq!(server.request_count(), 1);
}

#[tokio::test]
async fn widget_5xx_uses_exponential_backoff_retry() {
    let server = MockServer::start(|index, _request| {
        if index == 0 {
            MockReply::text(500, "temporary failure")
        } else {
            MockReply::json(200, json!({"hits": {"hits": []}}))
        }
    })
    .await;
    let client = GiteeClient::new(server.config_with_attempts(2)).expect("client builds");
    client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect("5xx retried with backoff");
    assert_eq!(server.request_count(), 2);
    let metrics = client.metrics();
    assert_eq!(metrics.retries, 1);
    assert_eq!(metrics.rate_limit_waits, 0);
}

#[tokio::test]
async fn widget_retry_after_http_date_is_accepted() {
    let server = MockServer::start(|index, _request| {
        if index == 0 {
            MockReply::empty(429).header("retry-after", "Sun, 06 Nov 1994 08:49:37 GMT")
        } else {
            MockReply::json(200, json!({"hits": {"hits": []}}))
        }
    })
    .await;
    let client = GiteeClient::new(server.config_with_attempts(2)).expect("client builds");
    client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect("a past HTTP date retries immediately");
    assert_eq!(server.request_count(), 2);
}

#[tokio::test]
async fn widget_invalid_json_is_a_parse_error() {
    let server =
        MockServer::start(|_index, _request| MockReply::text(200, "<html>not the widget</html>"))
            .await;
    let client = server.client();
    let error = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect_err("invalid JSON must surface");
    assert!(matches!(error, GiteeError::Parse(_)));
    assert_eq!(server.request_count(), 1, "parse errors are not retried");
}

#[tokio::test]
async fn widget_wrong_hits_shape_is_a_parse_error() {
    let server = MockServer::start(|_index, _request| {
        MockReply::json(200, json!({"hits": {"hits": "not an array"}}))
    })
    .await;
    let client = server.client();
    let error = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect_err("wrong shape must surface");
    assert!(matches!(error, GiteeError::Parse(_)));
}

#[tokio::test]
async fn widget_null_hits_is_an_empty_page() {
    let server = MockServer::start(|_index, _request| {
        MockReply::json(200, json!({"hits": {"total": 0, "hits": null}}))
    })
    .await;
    let client = server.client();
    let hits = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect("null hits mean no results");
    assert!(hits.is_empty());
}

#[tokio::test]
async fn widget_404_is_a_status_error() {
    let server = MockServer::start(|_index, _request| MockReply::text(404, "missing")).await;
    let client = server.client();
    let error = client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect_err("404 must surface");
    match error {
        GiteeError::Status { status, body } => {
            assert_eq!(status, 404);
            assert_eq!(body, "missing");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn widget_query_defaults_match_03() {
    let query = WidgetQuery::default();
    assert_eq!(query.page, 1);
    assert_eq!(query.size, 20);
    assert_eq!(query.query_id, 1048);
    assert!(query.sort_by_f.is_empty());
    let custom = WidgetQuery::new("ai").query_id(7).sort_by_f("stars");
    assert_eq!(custom.query_id, 7);
    assert_eq!(custom.sort_by_f, "stars");

    let defaults = GiteeConfig::default();
    assert!((defaults.qps - 5.0).abs() < 1e-9);
    assert_eq!(defaults.api_base, "https://api.gitee.com/api/v5");
    assert_eq!(
        defaults.widget_url,
        "https://so.gitee.com/v1/search/widget/wong1slagnlmzwvsu5ya"
    );
}
