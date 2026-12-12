//! Token handling and configuration-safety tests.

mod common;

use akc_gitee::{GiteeClient, GiteeConfig, GiteeError, WidgetQuery};
use common::{MockReply, MockServer};
use serde_json::json;

fn repo_payload() -> serde_json::Value {
    json!({"id": 1, "full_name": "acme/repo", "html_url": "https://gitee.com/acme/repo"})
}

#[tokio::test]
async fn token_is_only_sent_in_the_authorization_header() {
    let token = "super-secret-token";
    let server = MockServer::start(|_index, request| {
        if request.path.starts_with("/v1/search/widget/") {
            MockReply::json(200, json!({"hits": {"hits": []}}))
        } else {
            MockReply::json(200, repo_payload())
        }
    })
    .await;
    let client = server.client_with_token(token);
    client
        .repo_detail("acme/repo")
        .await
        .expect("detail succeeds");
    client
        .search_widget(&WidgetQuery::new("ai"))
        .await
        .expect("widget succeeds");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(!request.path.contains(token));
        assert!(!request.query.contains(token));
        assert!(
            !String::from_utf8_lossy(&request.body).contains(token),
            "the token must never be part of a request body"
        );
    }
    let expected = format!("token {token}");
    assert_eq!(requests[0].header("authorization"), Some(expected.as_str()));
    assert_eq!(
        requests[1].header("authorization"),
        None,
        "widget requests never carry the API token"
    );
}

#[tokio::test]
async fn token_pool_rotates_per_request() {
    let server = MockServer::start(|_index, _request| MockReply::json(200, repo_payload())).await;
    let config = server.config().with_tokens(["token-a", "token-b"]);
    let client = GiteeClient::new(config).expect("client builds");
    assert_eq!(client.token_count(), 2);
    client
        .repo_detail("acme/one")
        .await
        .expect("first detail succeeds");
    client
        .repo_detail("acme/two")
        .await
        .expect("second detail succeeds");

    let headers: Vec<String> = server
        .requests()
        .iter()
        .filter_map(|request| request.header("authorization").map(ToOwned::to_owned))
        .collect();
    assert_eq!(headers, ["token token-a", "token token-b"]);
}

#[tokio::test]
async fn token_pool_rotates_after_an_auth_rejection() {
    let server = MockServer::start(|index, _request| {
        if index == 0 {
            MockReply::text(401, "invalid token")
        } else {
            MockReply::json(200, repo_payload())
        }
    })
    .await;
    let client = GiteeClient::new(server.config().with_tokens(["token-a", "token-b"]))
        .expect("client builds");
    client
        .repo_detail("acme/repo")
        .await
        .expect("the second token must be tried after a 401");

    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].header("authorization"), Some("token token-a"));
    assert_eq!(requests[1].header("authorization"), Some("token token-b"));
}

#[test]
fn authenticated_client_requires_a_token() {
    let error =
        GiteeClient::new_authenticated(GiteeConfig::default()).expect_err("no token must fail");
    assert!(matches!(error, GiteeError::TokenMissing));

    let anonymous = GiteeClient::new(GiteeConfig::default()).expect("anonymous client builds");
    assert!(!anonymous.has_token());
    assert_eq!(anonymous.token_count(), 0);
    assert!(matches!(
        anonymous.require_token(),
        Err(GiteeError::TokenMissing)
    ));

    let authenticated =
        GiteeClient::new_authenticated(GiteeConfig::default().with_token("token")).expect("token");
    assert!(authenticated.has_token());
    assert!(authenticated.require_token().is_ok());
}

#[test]
fn debug_output_redacts_tokens() {
    let token = "super-secret-token";
    let config = GiteeConfig::default()
        .with_token(token)
        .with_tokens(["pool-secret"]);
    let rendered = format!("{config:?}");
    assert!(!rendered.contains(token));
    assert!(!rendered.contains("pool-secret"));
    assert!(rendered.contains("token_count"));

    let client = GiteeClient::new(config).expect("client builds");
    let rendered = format!("{client:?}");
    assert!(!rendered.contains(token));
    assert!(!rendered.contains("pool-secret"));
    assert!(rendered.contains("token_count"));
}

#[tokio::test]
async fn error_bodies_are_redacted() {
    let token = "super-secret-token";
    let server = MockServer::start(move |_index, _request| {
        MockReply::text(500, format!("upstream echoed {token}"))
    })
    .await;
    let config = GiteeConfig {
        max_attempts: 1,
        ..server.config_with_token(token)
    };
    let client = GiteeClient::new(config).expect("client builds");
    let error = client
        .repo_detail("acme/repo")
        .await
        .expect_err("500 must surface");
    let rendered = error.to_string();
    assert!(
        !rendered.contains(token),
        "token leaked in error: {rendered}"
    );
    assert!(rendered.contains("<redacted>"));
    assert_eq!(server.request_count(), 1);
}

#[test]
fn invalid_configuration_is_rejected_without_panicking() {
    let relative = GiteeClient::new(GiteeConfig::default().with_api_base("not a url"));
    assert!(matches!(relative, Err(GiteeError::InvalidArgument(_))));

    let negative = GiteeClient::new(GiteeConfig::default().with_qps(-1.0));
    assert!(matches!(negative, Err(GiteeError::InvalidArgument(_))));

    let newline = GiteeClient::new(GiteeConfig::default().with_token("bad\ntoken"));
    assert!(matches!(newline, Err(GiteeError::InvalidArgument(_))));

    let blank = GiteeClient::new(GiteeConfig::default().with_token("   "));
    let blank = blank.expect("blank tokens are ignored, not fatal");
    assert!(!blank.has_token());
}
