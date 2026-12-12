//! A tiny local axum mock server shared by the akc-gitee integration tests.
//!
//! Every request is recorded (method, path, raw query, headers, body) and the
//! responder decides the reply from the zero-based request index. This is
//! enough to assert exact URLs/headers and to script 429/5xx sequences without
//! depending on an external service.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use akc_gitee::{GiteeClient, GiteeConfig};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// One request captured by the mock server.
#[derive(Debug, Clone)]
pub struct RecordedRequest {
    /// HTTP method.
    pub method: Method,
    /// Raw path, still percent-encoded.
    pub path: String,
    /// Raw query string without the leading `?`.
    pub query: String,
    /// Request headers.
    pub headers: HeaderMap,
    /// Request body bytes.
    pub body: Vec<u8>,
}

impl RecordedRequest {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// Decoded query parameters.
    pub fn query_pairs(&self) -> Vec<(String, String)> {
        url::form_urlencoded::parse(self.query.as_bytes())
            .into_owned()
            .collect()
    }

    /// One decoded query parameter.
    pub fn query_value(&self, name: &str) -> Option<String> {
        self.query_pairs()
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }
}

/// A scripted mock response.
pub struct MockReply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl MockReply {
    /// A JSON response.
    pub fn json(status: u16, value: Value) -> Self {
        let body = serde_json::to_vec(&value).expect("mock JSON serializes");
        Self {
            status: status_code(status),
            headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            body,
        }
    }

    /// A plain-text response.
    pub fn text(status: u16, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: status_code(status),
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: body.into(),
        }
    }

    /// An empty response with the given status.
    pub fn empty(status: u16) -> Self {
        Self {
            status: status_code(status),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Add a response header.
    #[must_use]
    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).expect("mock response status is valid")
}

type Responder = dyn Fn(usize, &RecordedRequest) -> MockReply + Send + Sync;

struct MockState {
    requests: Mutex<Vec<RecordedRequest>>,
    responder: Arc<Responder>,
}

/// A running mock server bound to `127.0.0.1` on an ephemeral port.
pub struct MockServer {
    base_url: String,
    state: Arc<MockState>,
    task: Option<JoinHandle<()>>,
}

impl MockServer {
    /// Start a server whose reply is computed from `(request_index, request)`.
    pub async fn start(
        responder: impl Fn(usize, &RecordedRequest) -> MockReply + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock server binds an ephemeral port");
        let address = listener
            .local_addr()
            .expect("mock server reports its local address");
        let state = Arc::new(MockState {
            requests: Mutex::new(Vec::new()),
            responder: Arc::new(responder),
        });
        let app = Router::new()
            .fallback(handle)
            .with_state(Arc::clone(&state));
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            base_url: format!("http://{address}"),
            state,
            task: Some(task),
        }
    }

    /// Base URL, `http://127.0.0.1:<port>`.
    pub fn uri(&self) -> &str {
        &self.base_url
    }

    /// A test config pointed at this server, with pacing and retry waits
    /// reduced to deterministic millisecond values.
    pub fn config(&self) -> GiteeConfig {
        GiteeConfig {
            api_base: format!("{}/api/v5", self.base_url),
            widget_url: format!("{}/v1/search/widget/wong1slagnlmzwvsu5ya", self.base_url),
            timeout: Duration::from_secs(5),
            qps: 0.0,
            max_attempts: 2,
            backoff: Duration::from_millis(1),
            jitter: Duration::ZERO,
            ..GiteeConfig::default()
        }
    }

    /// The same config with a single token.
    pub fn config_with_token(&self, token: &str) -> GiteeConfig {
        self.config().with_token(token)
    }

    /// The same config with an explicit attempt budget.
    pub fn config_with_attempts(&self, max_attempts: u32) -> GiteeConfig {
        GiteeConfig {
            max_attempts,
            ..self.config()
        }
    }

    /// A client bound to this server.
    pub fn client(&self) -> GiteeClient {
        GiteeClient::new(self.config()).expect("mock client builds")
    }

    /// A client with a single token.
    pub fn client_with_token(&self, token: &str) -> GiteeClient {
        GiteeClient::new(self.config_with_token(token)).expect("mock client builds")
    }

    /// All requests seen so far, in order.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state
            .requests
            .lock()
            .expect("mock request log is not poisoned")
            .clone()
    }

    /// Number of requests seen so far.
    pub fn request_count(&self) -> usize {
        self.state
            .requests
            .lock()
            .expect("mock request log is not poisoned")
            .len()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn handle(State(state): State<Arc<MockState>>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1024 * 1024)
        .await
        .unwrap_or_default()
        .to_vec();
    let recorded = RecordedRequest {
        method: parts.method,
        path: parts.uri.path().to_owned(),
        query: parts.uri.query().unwrap_or_default().to_owned(),
        headers: parts.headers,
        body,
    };
    let index = {
        let mut requests = state
            .requests
            .lock()
            .expect("mock request log is not poisoned");
        let index = requests.len();
        requests.push(recorded.clone());
        index
    };
    let reply = (state.responder)(index, &recorded);
    let mut builder = Response::builder().status(reply.status);
    for (name, value) in &reply.headers {
        builder = builder.header(name, value);
    }
    builder.body(Body::from(reply.body)).unwrap_or_else(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "mock response could not be built",
        )
            .into_response()
    })
}
