//! Shared HTTP client, token pool, request pacing and endpoint methods.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::Client;
use reqwest::header::{
    ACCEPT, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, REFERER, RETRY_AFTER, USER_AGENT,
};
use serde_json::Value;
use tokio::process::Command;
use url::Url;

use akc_core::config;

use crate::api::{self, RepoMeta, RepoSearch, TreeEntry, TreeListing};
use crate::error::GiteeError;
use crate::ratelimit::{GiteeMetrics, Metrics, RateLimiter};
use crate::tunnel::WidgetTunnel;
use crate::widget::{WidgetHit, WidgetQuery, WidgetResponse};

/// Official Gitee API root used by 0.3.0.
pub const API_ROOT: &str = "https://api.gitee.com/api/v5";

/// `so.gitee.com` widget endpoint used by 0.3.0 keyword discovery.
pub const WIDGET_URL: &str = "https://so.gitee.com/v1/search/widget/wong1slagnlmzwvsu5ya";

/// Default per-host idle connection pool size.
pub const DEFAULT_POOL_MAX_IDLE_PER_HOST: usize = 32;

/// User agent sent to the official API.
pub const DEFAULT_USER_AGENT: &str = concat!("gitee-key-scan/", env!("CARGO_PKG_VERSION"));

const WIDGET_USER_AGENT: &str = "Mozilla/5.0";
const WIDGET_REFERER: &str = "https://so.gitee.com/";
const WIDGET_USER_ID: &str = "gitee-key-scan";
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(60);
const MAX_RETRY_AFTER_SECS: f64 = 3_600.0;
const MAX_ERROR_BODY_CHARS: usize = 500;
const JITTER_SEED: u64 = 0x2545_F491_4F6C_DD1D;

/// How [`GiteeClient::search_widget`] executes the `so.gitee.com` query.
///
/// Gitee's anti-bot challenge rejects the hyper/rustls and hyper/OpenSSL TLS
/// fingerprints in some networks with an HTTP 405 captcha page.  `Curl` runs
/// the same request through the system `curl` binary, whose fingerprint is
/// accepted (verified inside the production container).  Tests use the default
/// `Reqwest` transport against a local mock server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WidgetTransport {
    /// In-process `reqwest` request (unit tests and offline tools).
    #[default]
    Reqwest,
    /// `curl` subprocess, with an optional `curl-impersonate` fallback.
    Curl,
}

/// Configuration for [`GiteeClient`].
///
/// Defaults come from [`akc_core::config`]: a 30 second timeout, four attempts,
/// a 3 second exponential-backoff base, 1.5 seconds of jitter, and a 5 request
/// per second global pacer (the inverse of 0.3.0's 0.2 second API interval).
/// Set `qps` to `0.0` to disable pacing in tests or offline tools.
///
/// `tokens` is a rotating pool. When the pool is empty, `token` is used. When
/// both are set, the pool wins, exactly like 0.3.0.
#[derive(Clone, PartialEq)]
pub struct GiteeConfig {
    /// Single API token. Only used when [`Self::tokens`] is empty.
    pub token: Option<String>,
    /// Rotating token pool; empty means "use [`Self::token`]".
    pub tokens: Vec<String>,
    /// Official API root, including the `/api/v5` path.
    pub api_base: String,
    /// Absolute widget endpoint (without query parameters).
    pub widget_url: String,
    /// Per-attempt request timeout.
    pub timeout: Duration,
    /// Idle connections kept alive per host.
    pub pool_max_idle_per_host: usize,
    /// Global request rate in requests per second; `0.0` disables pacing.
    pub qps: f64,
    /// Maximum attempts per logical request, including the first one.
    pub max_attempts: u32,
    /// Exponential-backoff base.
    pub backoff: Duration,
    /// Maximum jitter added to each backoff.
    pub jitter: Duration,
    /// Absolute cap for any single retry sleep.
    pub max_backoff: Duration,
    /// User agent for official API requests.
    pub user_agent: String,
    /// Widget search transport.
    pub widget_transport: WidgetTransport,
    /// `curl` executable used by [`WidgetTransport::Curl`].
    pub widget_curl_bin: PathBuf,
    /// `curl-impersonate` executable used when `curl` is challenged.
    pub widget_impersonate_bin: PathBuf,
}

impl Default for GiteeConfig {
    fn default() -> Self {
        Self {
            token: None,
            tokens: Vec::new(),
            api_base: API_ROOT.to_owned(),
            widget_url: WIDGET_URL.to_owned(),
            timeout: Duration::from_secs(config::DEFAULT_HTTP_TIMEOUT_SECS),
            pool_max_idle_per_host: DEFAULT_POOL_MAX_IDLE_PER_HOST,
            qps: 1.0 / config::DEFAULT_API_MIN_INTERVAL_SECS,
            max_attempts: config::DEFAULT_HTTP_RETRIES,
            backoff: Duration::from_secs_f64(config::DEFAULT_HTTP_BACKOFF_SECS),
            jitter: Duration::from_secs_f64(config::DEFAULT_HTTP_JITTER_SECS),
            max_backoff: DEFAULT_MAX_BACKOFF,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
            widget_transport: WidgetTransport::Reqwest,
            widget_curl_bin: PathBuf::from("curl"),
            widget_impersonate_bin: PathBuf::from("curl-impersonate-chrome"),
        }
    }
}

impl GiteeConfig {
    /// Set the single token.
    #[must_use]
    pub fn with_token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Replace the rotating token pool.
    #[must_use]
    pub fn with_tokens<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tokens = tokens.into_iter().map(Into::into).collect();
        self
    }

    /// Set the official API root.
    #[must_use]
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    /// Set the widget endpoint.
    #[must_use]
    pub fn with_widget_url(mut self, widget_url: impl Into<String>) -> Self {
        self.widget_url = widget_url.into();
        self
    }

    /// Set the global request rate in requests per second.
    #[must_use]
    pub fn with_qps(mut self, qps: f64) -> Self {
        self.qps = qps;
        self
    }

    /// Set the per-attempt timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Select the widget transport.
    #[must_use]
    pub fn with_widget_transport(mut self, transport: WidgetTransport) -> Self {
        self.widget_transport = transport;
        self
    }

    /// Set the `curl` executable used by [`WidgetTransport::Curl`].
    #[must_use]
    pub fn with_widget_curl_bin(mut self, bin: impl Into<PathBuf>) -> Self {
        self.widget_curl_bin = bin.into();
        self
    }

    /// Set the `curl-impersonate` executable used as the fallback.
    #[must_use]
    pub fn with_widget_impersonate_bin(mut self, bin: impl Into<PathBuf>) -> Self {
        self.widget_impersonate_bin = bin.into();
        self
    }
}

impl fmt::Debug for GiteeConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GiteeConfig")
            .field("has_token", &!effective_tokens(self).is_empty())
            .field("token_count", &effective_tokens(self).len())
            .field("api_base", &self.api_base)
            .field("widget_url", &self.widget_url)
            .field("timeout", &self.timeout)
            .field("pool_max_idle_per_host", &self.pool_max_idle_per_host)
            .field("qps", &self.qps)
            .field("max_attempts", &self.max_attempts)
            .field("backoff", &self.backoff)
            .field("jitter", &self.jitter)
            .field("max_backoff", &self.max_backoff)
            .field("user_agent", &self.user_agent)
            .field("widget_transport", &self.widget_transport)
            .field("widget_curl_bin", &self.widget_curl_bin)
            .field("widget_impersonate_bin", &self.widget_impersonate_bin)
            .finish()
    }
}

/// A Gitee HTTP client.
///
/// The inner [`reqwest::Client`] is shared by every clone, so connection
/// pooling and keep-alive survive across workers. Construction validates the
/// URLs, the QPS and the token header values; no request is made.
#[derive(Clone)]
pub struct GiteeClient {
    http: Client,
    api_base: Url,
    widget_url: Url,
    tokens: Arc<TokenPool>,
    limiter: Arc<RateLimiter>,
    metrics: Arc<Metrics>,
    retry: RetryPolicy,
    user_agent: HeaderValue,
    jitter_seed: Arc<AtomicU64>,
    timeout: Duration,
    widget_transport: WidgetTransport,
    widget_curl_bin: PathBuf,
    widget_impersonate_bin: PathBuf,
    widget_tunnel: Option<WidgetTunnel>,
    widget_api_fallback: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy)]
struct RetryPolicy {
    max_attempts: u32,
    backoff: Duration,
    jitter: Duration,
    max_backoff: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    Never,
    Optional,
}

impl GiteeClient {
    /// Build a client. A missing token is allowed; widget search and public API
    /// calls then run anonymously.
    pub fn new(config: GiteeConfig) -> Result<Self, GiteeError> {
        Self::build(config)
    }

    /// Build a client that is guaranteed to carry a token.
    ///
    /// Returns [`GiteeError::TokenMissing`] when the config has no usable
    /// token.
    pub fn new_authenticated(config: GiteeConfig) -> Result<Self, GiteeError> {
        let client = Self::build(config)?;
        client.require_token()?;
        Ok(client)
    }

    fn build(config: GiteeConfig) -> Result<Self, GiteeError> {
        if !config.qps.is_finite() || config.qps < 0.0 {
            return Err(GiteeError::InvalidArgument(format!(
                "qps must be a finite non-negative number, got {}",
                config.qps
            )));
        }
        let api_base = parse_base(&config.api_base, "api_base")?;
        let widget_url = parse_base(&config.widget_url, "widget_url")?;
        let user_agent = HeaderValue::from_str(&config.user_agent).map_err(|_| {
            GiteeError::InvalidArgument(
                "user_agent contains characters that are not valid in an HTTP header".to_owned(),
            )
        })?;
        let tokens = Arc::new(TokenPool::new(effective_tokens(&config))?);
        let http = Client::builder()
            .user_agent(config.user_agent.clone())
            .timeout(config.timeout)
            .pool_max_idle_per_host(config.pool_max_idle_per_host)
            .pool_idle_timeout(Some(Duration::from_secs(90)))
            // Gitee's so.gitee.com anti-bot challenge answers the rustls TLS
            // fingerprint with a captcha 405, and its OpenSSL HTTP/2 ALPN with
            // the same challenge. Native TLS + HTTP/1.1 matches the browser/curl
            // fingerprint that reaches the JSON API (verified in the container).
            .use_native_tls()
            .http1_only()
            .build()
            .map_err(GiteeError::Http)?;
        let widget_tunnel = match WidgetTunnel::from_env(config.timeout) {
            Ok(tunnel) => tunnel,
            Err(error) => {
                tracing::warn!(%error, "Gitee widget tunnel configuration is invalid");
                None
            }
        };
        eprintln!(
            "gitee widget tunnel enabled={} spec_len={} secret_len={}",
            widget_tunnel.is_some(),
            std::env::var("GITEE_WIDGET_TUNNEL")
                .map(|value| value.trim().len())
                .unwrap_or(0),
            std::env::var("GITEE_WIDGET_TUNNEL_SECRET")
                .map(|value| value.len())
                .unwrap_or(0)
        );
        Ok(Self {
            http,
            api_base,
            widget_url,
            tokens,
            limiter: Arc::new(RateLimiter::from_qps(config.qps)),
            metrics: Arc::new(Metrics::default()),
            retry: RetryPolicy {
                max_attempts: config.max_attempts.max(1),
                backoff: config.backoff,
                jitter: config.jitter,
                max_backoff: config.max_backoff,
            },
            user_agent,
            jitter_seed: Arc::new(AtomicU64::new(JITTER_SEED)),
            timeout: config.timeout,
            widget_transport: config.widget_transport,
            widget_curl_bin: config.widget_curl_bin,
            widget_impersonate_bin: config.widget_impersonate_bin,
            widget_tunnel,
            widget_api_fallback: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Whether the client has at least one usable token.
    pub fn has_token(&self) -> bool {
        !self.tokens.is_empty()
    }

    /// Number of configured tokens.
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Fail with [`GiteeError::TokenMissing`] when no token is configured.
    pub fn require_token(&self) -> Result<(), GiteeError> {
        if self.tokens.is_empty() {
            Err(GiteeError::TokenMissing)
        } else {
            Ok(())
        }
    }

    /// A snapshot of the request, wait and retry counters.
    pub fn metrics(&self) -> GiteeMetrics {
        self.metrics.snapshot()
    }

    /// Reserve one slot in the global QPS pacer.
    ///
    /// Returns how long this caller had to wait. Every HTTP attempt already
    /// calls this internally; it is public so callers can pace adjacent work
    /// (for example locally generated requests) on the same budget.
    pub async fn acquire(&self) -> Duration {
        let waited = self.limiter.acquire().await;
        self.metrics.record_wait(waited);
        waited
    }

    /// Query the `so.gitee.com` search widget.
    ///
    /// `page` must be within `1..=10`; `size` is clamped to `1..=100`, matching
    /// 0.3.0. The widget request intentionally carries no token.
    ///
    /// If Gitee's anti-bot layer answers with its measured 405/challenge page,
    /// the client switches to `/api/v5/search/repositories` for this and every
    /// later query. An API fallback that also fails is surfaced unchanged; an
    /// empty widget result is still a legitimate zero result and never causes
    /// a fallback request.
    pub async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, GiteeError> {
        let (from, size) = query.resolve()?;
        if self.widget_api_fallback.load(Ordering::Relaxed) {
            return self.search_widget_via_api(query).await;
        }
        // Production selects Curl explicitly because so.gitee.com rejects the
        // reqwest TLS fingerprint. Do not spend the tunnel timeout first on
        // that path; curl-impersonate is the measured working transport.
        if self.widget_transport == WidgetTransport::Curl {
            return self.search_widget_curl(query, from, size).await;
        }
        match self.search_widget_tunnel(query).await {
            Ok(Some(hits)) => return Ok(hits),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, "Gitee widget tunnel failed; falling back to curl");
            }
        }
        let mut url = self.widget_url.clone();
        {
            let mut parameters = url.query_pairs_mut();
            parameters.append_pair("query", &query.query_id.to_string());
            parameters.append_pair("q", &query.query);
            parameters.append_pair("from", &from.to_string());
            parameters.append_pair("size", &size.to_string());
            parameters.append_pair("sort_by_f", &query.sort_by_f);
        }
        let result = self
            .get_json(url, widget_headers(), AuthMode::Never, "widget search")
            .await
            .and_then(parse_widget_value);
        match result {
            Ok(hits) => Ok(hits),
            Err(error) if widget_should_fallback(&error) => {
                self.widget_api_fallback.store(true, Ordering::Relaxed);
                self.search_widget_via_api(query).await
            }
            Err(error) => Err(error),
        }
    }

    /// Use the tunnel instance created with this client, if configured.
    pub async fn search_widget_tunnel(
        &self,
        query: &WidgetQuery,
    ) -> Result<Option<Vec<WidgetHit>>, GiteeError> {
        let Some(tunnel) = &self.widget_tunnel else {
            return Ok(None);
        };
        let body = tunnel
            .fetch(query)
            .await
            .map_err(|error| GiteeError::Transport(format!("widget tunnel: {error}")))?;
        let value: Value = serde_json::from_slice(&body)
            .map_err(|error| GiteeError::Parse(format!("widget tunnel: {error}")))?;
        Ok(Some(parse_widget_value(value)?))
    }

    async fn search_widget_via_api(
        &self,
        query: &WidgetQuery,
    ) -> Result<Vec<WidgetHit>, GiteeError> {
        let search = RepoSearch::new(query.query.clone())
            .page(query.page)
            .per_page(query.size);
        let repositories = self.search_repositories(&search).await?;
        Ok(repositories
            .into_iter()
            .map(widget_hit_from_repository)
            .collect())
    }

    /// Execute one widget page through `curl`, falling back to
    /// `curl-impersonate` when the first fingerprint is challenged.
    async fn search_widget_curl(
        &self,
        query: &WidgetQuery,
        from: u32,
        size: u32,
    ) -> Result<Vec<WidgetHit>, GiteeError> {
        let mut last_error: Option<GiteeError> = None;
        for bin in [&self.widget_curl_bin, &self.widget_impersonate_bin] {
            if bin.as_os_str().is_empty() {
                continue;
            }
            match self.run_widget_curl(bin, query, from, size).await {
                Ok(hits) => return Ok(hits),
                Err(error) => {
                    let try_fallback = should_try_impersonate(&error);
                    last_error = Some(error);
                    if !try_fallback {
                        break;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            GiteeError::Transport("no widget curl executable is configured".to_owned())
        }))
    }

    async fn run_widget_curl(
        &self,
        bin: &Path,
        query: &WidgetQuery,
        from: u32,
        size: u32,
    ) -> Result<Vec<WidgetHit>, GiteeError> {
        self.acquire().await;
        self.metrics.record_request();
        let timeout_secs = self.timeout.as_secs().max(1).to_string();
        let mut command = Command::new(bin);
        command
            .arg("--silent")
            .arg("--show-error")
            .arg("--http1.1")
            .arg("--ipv4")
            .arg("--max-time")
            .arg(&timeout_secs)
            .arg("-H")
            .arg("Accept: application/json")
            .arg("-H")
            .arg(format!("User-Agent: {WIDGET_USER_AGENT}"))
            .arg("-H")
            .arg(format!("Referer: {WIDGET_REFERER}"))
            .arg("-H")
            .arg(format!("userid: {WIDGET_USER_ID}"))
            .arg("-w")
            .arg("\n%{http_code}")
            .arg("--get")
            .arg("--data-urlencode")
            .arg(format!("query={}", query.query_id))
            .arg("--data-urlencode")
            .arg(format!("q={}", query.query))
            .arg("--data-urlencode")
            .arg(format!("from={from}"))
            .arg("--data-urlencode")
            .arg(format!("size={size}"))
            .arg("--data-urlencode")
            .arg(format!("sort_by_f={}", query.sort_by_f))
            .arg(self.widget_url.as_str());
        let output = command.output().await.map_err(|error| {
            GiteeError::Transport(format!("failed to run {}: {error}", bin.display()))
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let (body, status) = split_curl_status(&stdout);
        if !output.status.success() && status == 0 {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(GiteeError::Transport(format!(
                "{} exited with {}: {}",
                bin.display(),
                output.status,
                truncate_chars(stderr.trim(), MAX_ERROR_BODY_CHARS)
            )));
        }
        if status != 200 {
            return Err(GiteeError::Status {
                status,
                body: truncate_chars(body.trim(), MAX_ERROR_BODY_CHARS),
            });
        }
        let value: Value = serde_json::from_str(body).map_err(|error| {
            GiteeError::Parse(format!("widget search: invalid JSON response: {error}"))
        })?;
        parse_widget_value(value)
    }

    /// Official API fallback: `/api/v5/search/repositories`.
    pub async fn search_repositories(
        &self,
        search: &RepoSearch,
    ) -> Result<Vec<RepoMeta>, GiteeError> {
        let mut url = self.api_url(&["search", "repositories"])?;
        let per_page = search.resolved_per_page();
        let page = search.resolved_page();
        {
            let mut parameters = url.query_pairs_mut();
            parameters.append_pair("q", &search.query);
            parameters.append_pair("sort", search.sort.as_str());
            parameters.append_pair("order", search.order.as_str());
            parameters.append_pair("per_page", &per_page.to_string());
            parameters.append_pair("page", &page.to_string());
            if let Some(owner) = &search.owner {
                parameters.append_pair("owner", owner);
            }
            if let Some(fork) = search.fork {
                parameters.append_pair("fork", if fork { "true" } else { "false" });
            }
            if let Some(language) = &search.language {
                parameters.append_pair("language", language);
            }
        }
        let value = self
            .get_json(
                url,
                self.api_headers(),
                AuthMode::Optional,
                "repository search",
            )
            .await?;
        let repositories = value.as_array().ok_or_else(|| {
            GiteeError::Parse("repository search returned a non-array body".to_owned())
        })?;
        repositories.iter().map(RepoMeta::from_api_value).collect()
    }

    /// Resolve one repository through `/api/v5/repos/{owner}/{repo}`.
    pub async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, GiteeError> {
        let url = self.repo_url(full_name, &[])?;
        let value = match self
            .get_json(
                url,
                self.api_headers(),
                AuthMode::Optional,
                "repository detail",
            )
            .await
        {
            Ok(value) => value,
            Err(error) if gitee_status(&error) == Some(403) => {
                match self.repo_detail_from_web(full_name).await {
                    Ok(meta) => return Ok(meta),
                    Err(_) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        RepoMeta::from_api_value(&value)
    }

    async fn repo_detail_from_web(&self, full_name: &str) -> Result<RepoMeta, GiteeError> {
        let mut parts = full_name.split('/');
        let owner = parts.next().unwrap_or_default().trim();
        let name = parts.next().unwrap_or_default().trim();
        if owner.is_empty() || name.is_empty() || parts.next().is_some() {
            return Err(GiteeError::InvalidArgument(format!(
                "repository must be owner/repo, got `{full_name}`"
            )));
        }
        let url = Url::parse(&format!("https://gitee.com/{owner}/{name}"))
            .map_err(|error| GiteeError::InvalidArgument(error.to_string()))?;
        self.acquire().await;
        self.metrics.record_request();
        let response = self
            .http
            .get(url)
            .header(USER_AGENT, self.user_agent.clone())
            .send()
            .await?;
        let status = response.status().as_u16();
        let body = response.bytes().await?;
        if status != 200 {
            return Err(GiteeError::Status {
                status,
                body: self.sanitize_body(&body),
            });
        }
        let markdown = String::from_utf8_lossy(&body);
        RepoMeta::from_web_markdown(full_name, &markdown)
    }

    /// Resolve one repository through `/api/v5/repos/{id}`.
    ///
    /// Gitee accepts the numeric id in the same path position as
    /// `owner/repository`; range and live-id discovery use this endpoint.
    pub async fn repo_detail_by_id(&self, repo_id: i64) -> Result<RepoMeta, GiteeError> {
        if repo_id <= 0 {
            return Err(GiteeError::InvalidArgument(
                "repository id must be positive".to_owned(),
            ));
        }
        let id = repo_id.to_string();
        let url = self.api_url(&["repos", id.as_str()])?;
        let value = self
            .get_json(
                url,
                self.api_headers(),
                AuthMode::Optional,
                "repository detail by id",
            )
            .await?;
        RepoMeta::from_api_value(&value)
    }

    /// Search users by prefix through `/api/v5/search/users`.
    pub async fn search_users(
        &self,
        prefix: &str,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<crate::api::UserSummary>, GiteeError> {
        let mut url = self.api_url(&["search", "users"])?;
        {
            let mut parameters = url.query_pairs_mut();
            parameters.append_pair("q", prefix);
            parameters.append_pair("per_page", &per_page.clamp(1, 100).to_string());
            parameters.append_pair("page", &page.max(1).to_string());
        }
        let value = self
            .get_json(url, self.api_headers(), AuthMode::Optional, "user search")
            .await?;
        let users = value
            .as_array()
            .ok_or_else(|| GiteeError::Parse("user search returned a non-array body".to_owned()))?;
        users
            .iter()
            .map(crate::api::UserSummary::from_api_value)
            .collect()
    }

    /// List one owner's repositories, falling back from user to organization.
    pub async fn list_owner_repos(
        &self,
        owner: &str,
        page: u32,
        per_page: u32,
    ) -> Result<Vec<RepoMeta>, GiteeError> {
        let request = |kind: &str| {
            let mut url = self.api_url(&[kind, owner, "repos"])?;
            {
                let mut parameters = url.query_pairs_mut();
                parameters.append_pair("sort", "created");
                parameters.append_pair("direction", "desc");
                parameters.append_pair("type", "all");
                parameters.append_pair("per_page", &per_page.clamp(1, 100).to_string());
                parameters.append_pair("page", &page.max(1).to_string());
            }
            Ok::<_, GiteeError>(url)
        };
        let users_url = request("users")?;
        let value = match self
            .get_json(
                users_url,
                self.api_headers(),
                AuthMode::Optional,
                "owner repositories",
            )
            .await
        {
            Ok(value) => value,
            Err(GiteeError::Status { status: 404, .. }) => {
                let organizations_url = request("orgs")?;
                self.get_json(
                    organizations_url,
                    self.api_headers(),
                    AuthMode::Optional,
                    "organization repositories",
                )
                .await?
            }
            Err(error) => return Err(error),
        };
        let repositories = value.as_array().ok_or_else(|| {
            GiteeError::Parse("owner repositories returned a non-array body".to_owned())
        })?;
        repositories.iter().map(RepoMeta::from_api_value).collect()
    }

    /// List a repository tree, keeping the API's `truncated` flag.
    ///
    /// `git_ref` may be a branch, tag or commit. Slashes are encoded as `%2F`
    /// inside the single path segment, matching 0.3.0's
    /// `quote(ref, safe="")`.
    pub async fn list_tree_page(
        &self,
        full_name: &str,
        git_ref: &str,
    ) -> Result<TreeListing, GiteeError> {
        if git_ref.is_empty() {
            return Err(GiteeError::InvalidArgument(
                "git ref must not be empty".to_owned(),
            ));
        }
        let mut url = self.repo_url(full_name, &["git", "trees", git_ref])?;
        url.query_pairs_mut().append_pair("recursive", "1");
        let value = self
            .get_json(url, self.api_headers(), AuthMode::Optional, "tree listing")
            .await?;
        TreeListing::from_api_value(&value)
    }

    /// List a repository tree without the truncation flag.
    ///
    /// Use [`Self::list_tree_page`] when `tree.truncated` matters (API-mode
    /// HEAD scanning treats a truncated tree as partial coverage).
    pub async fn list_tree(
        &self,
        full_name: &str,
        git_ref: &str,
    ) -> Result<Vec<TreeEntry>, GiteeError> {
        Ok(self.list_tree_page(full_name, git_ref).await?.entries)
    }

    /// Read one blob through `/api/v5/repos/{owner}/{repo}/git/blobs/{sha}`.
    pub async fn get_blob(&self, full_name: &str, sha: &str) -> Result<Vec<u8>, GiteeError> {
        if sha.is_empty() {
            return Err(GiteeError::InvalidArgument(
                "blob sha must not be empty".to_owned(),
            ));
        }
        let url = self.repo_url(full_name, &["git", "blobs", sha])?;
        let value = self
            .get_json(url, self.api_headers(), AuthMode::Optional, "blob")
            .await?;
        api::decode_blob(&value)
    }

    /// Perform one request with retry, pacing and error classification.
    async fn get_json(
        &self,
        url: Url,
        headers: HeaderMap,
        auth: AuthMode,
        context: &str,
    ) -> Result<Value, GiteeError> {
        if self.widget_transport == WidgetTransport::Curl {
            return self.get_json_curl(&url, &headers, auth, context).await;
        }
        let mut attempt: u32 = 0;
        loop {
            self.acquire().await;
            self.metrics.record_request();
            match self.send_once(&url, &headers, auth, context, attempt).await {
                Ok(value) => return Ok(value),
                Err(failure) => {
                    let retryable = failure.retryable && attempt + 1 < self.retry.max_attempts;
                    if !retryable {
                        return Err(failure.error);
                    }
                    let delay = self.retry_delay(attempt, failure.retry_after);
                    self.metrics.record_retry();
                    if failure.rate_limited {
                        self.metrics.record_rate_limit_wait(delay);
                    }
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
            }
        }
    }

    async fn get_json_curl(
        &self,
        url: &Url,
        headers: &HeaderMap,
        auth: AuthMode,
        context: &str,
    ) -> Result<Value, GiteeError> {
        let bin = if self.widget_impersonate_bin.as_os_str().is_empty() {
            &self.widget_curl_bin
        } else {
            &self.widget_impersonate_bin
        };
        if bin.as_os_str().is_empty() {
            return Err(GiteeError::Transport(
                "no curl transport is configured for API requests".to_owned(),
            ));
        }
        self.acquire().await;
        self.metrics.record_request();
        let mut command = Command::new(bin);
        command
            .arg("--silent")
            .arg("--show-error")
            .arg("--http1.1")
            .arg("--ipv4")
            .arg("--max-time")
            .arg(self.timeout.as_secs().max(1).to_string())
            .arg("-w")
            .arg("\n%{http_code}");
        for (name, value) in headers {
            let Ok(value) = value.to_str() else {
                continue;
            };
            command.arg("-H").arg(format!("{name}: {value}"));
        }
        if auth == AuthMode::Optional
            && let Some(header) = self.tokens.next_header()
            && let Ok(value) = header.to_str()
        {
            command.arg("-H").arg(format!("Authorization: {value}"));
        }
        command.arg(url.as_str());
        let output = command.output().await.map_err(|error| {
            GiteeError::Transport(format!("failed to run {}: {error}", bin.display()))
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let (body, status) = split_curl_status(&stdout);
        if !output.status.success() && status == 0 {
            let stderr = String::from_utf8_lossy(&output.stderr);
            eprintln!(
                "gitee api curl failed: context={context} exit={} stderr={}",
                output.status,
                truncate_chars(stderr.trim(), MAX_ERROR_BODY_CHARS)
            );
            return Err(GiteeError::Transport(format!(
                "{} exited with {}: {}",
                bin.display(),
                output.status,
                truncate_chars(stderr.trim(), MAX_ERROR_BODY_CHARS)
            )));
        }
        if status != 200 {
            let body = self.sanitize_body(body.as_bytes());
            if status != 404 {
                eprintln!(
                    "gitee api curl failed: context={context} status={status} body={}",
                    truncate_chars(&body, MAX_ERROR_BODY_CHARS)
                );
            }
            return match status {
                401 | 403 => Err(GiteeError::Auth { status, body }),
                429 => Err(GiteeError::RateLimited {
                    status,
                    retry_after: None,
                    attempts: 1,
                }),
                _ => Err(GiteeError::Status { status, body }),
            };
        }
        serde_json::from_str(body).map_err(|error| {
            eprintln!(
                "gitee api curl parse failed: context={context} body={}",
                truncate_chars(&body, MAX_ERROR_BODY_CHARS)
            );
            GiteeError::Parse(format!("{context}: invalid JSON response: {error}"))
        })
    }

    async fn send_once(
        &self,
        url: &Url,
        headers: &HeaderMap,
        auth: AuthMode,
        context: &str,
        attempt: u32,
    ) -> Result<Value, AttemptFailure> {
        let mut request = self.http.get(url.clone()).headers(headers.clone());
        if auth == AuthMode::Optional
            && let Some(header) = self.tokens.next_header()
        {
            request = request.header(AUTHORIZATION, header);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => return Err(transport_failure(error)),
        };
        let status = response.status();
        let retry_after = parse_retry_after(response.headers());
        let body = match response.bytes().await {
            Ok(body) => body,
            Err(error) => return Err(transport_failure(error)),
        };
        if status.is_success() {
            return serde_json::from_slice(&body).map_err(|error| AttemptFailure {
                error: GiteeError::Parse(format!("{context}: invalid JSON response: {error}")),
                retryable: false,
                rate_limited: false,
                retry_after: None,
            });
        }
        let code = status.as_u16();
        let body = self.sanitize_body(&body);
        let rate_limited = response_is_rate_limited(code, retry_after, &body);
        // The Python token pool treats 401/403 as token-level failures and
        // immediately leases the next token. Keep that rotation for a pool;
        // with a single token there is nothing to rotate to, so surface it.
        let auth_rotation = (code == 401 || code == 403) && self.tokens.len() > 1;
        let retryable = rate_limited || auth_rotation || (500..=599).contains(&code);
        let error = if rate_limited {
            GiteeError::RateLimited {
                status: code,
                retry_after,
                attempts: attempt + 1,
            }
        } else if code == 401 || code == 403 {
            GiteeError::Auth { status: code, body }
        } else {
            GiteeError::Status { status: code, body }
        };
        Err(AttemptFailure {
            error,
            retryable,
            rate_limited,
            retry_after,
        })
    }

    /// Exponential backoff, jitter, and a server-provided `Retry-After`.
    fn retry_delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        let factor = 1u32 << attempt.min(10);
        let exponential = self.retry.backoff.saturating_mul(factor);
        let delay = exponential.saturating_add(self.jitter_delay());
        let delay = retry_after.map_or(delay, |retry_after| delay.max(retry_after));
        delay.min(self.retry.max_backoff)
    }

    fn jitter_delay(&self) -> Duration {
        if self.retry.jitter.is_zero() {
            return Duration::ZERO;
        }
        let mut state = self
            .jitter_seed
            .fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            .wrapping_add(JITTER_SEED);
        state ^= state >> 30;
        state = state.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        state ^= state >> 27;
        state = state.wrapping_mul(0x94D0_49BB_1331_11EB);
        state ^= state >> 31;
        let fraction = (state >> 11) as f64 / (1u64 << 53) as f64;
        self.retry.jitter.mul_f64(fraction)
    }

    /// Truncate a response body and remove any configured token from it.
    fn sanitize_body(&self, body: &[u8]) -> String {
        let mut text = String::from_utf8_lossy(body).into_owned();
        for secret in self.tokens.secrets() {
            if !secret.is_empty() {
                text = text.replace(secret, "<redacted>");
            }
        }
        text.chars()
            .take(MAX_ERROR_BODY_CHARS)
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect::<String>()
            .trim()
            .to_owned()
    }

    fn api_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::with_capacity(2);
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        headers.insert(USER_AGENT, self.user_agent.clone());
        headers
    }

    fn api_url(&self, segments: &[&str]) -> Result<Url, GiteeError> {
        let mut url = self.api_base.clone();
        append_segments(&mut url, segments)?;
        Ok(url)
    }

    fn repo_url(&self, full_name: &str, suffix: &[&str]) -> Result<Url, GiteeError> {
        let (owner, repository) = split_full_name(full_name)?;
        let mut url = self.api_base.clone();
        append_segments(&mut url, &["repos", owner, repository])?;
        append_segments(&mut url, suffix)?;
        Ok(url)
    }
}

impl fmt::Debug for GiteeClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let interval = self.limiter.interval();
        let qps = if interval.is_zero() {
            0.0
        } else {
            1.0 / interval.as_secs_f64()
        };
        formatter
            .debug_struct("GiteeClient")
            .field("api_base", &self.api_base.as_str())
            .field("widget_url", &self.widget_url.as_str())
            .field("token_count", &self.tokens.len())
            .field("qps", &qps)
            .field("max_attempts", &self.retry.max_attempts)
            .finish_non_exhaustive()
    }
}

struct TokenPool {
    entries: Vec<TokenEntry>,
    next: AtomicUsize,
}

struct TokenEntry {
    secret: String,
    header: HeaderValue,
}

impl TokenPool {
    fn new(secrets: Vec<String>) -> Result<Self, GiteeError> {
        let mut entries = Vec::with_capacity(secrets.len());
        for secret in secrets {
            let secret = secret.trim();
            if secret.is_empty() {
                continue;
            }
            let mut header = HeaderValue::from_str(&format!("token {secret}")).map_err(|_| {
                GiteeError::InvalidArgument(
                    "token contains characters that are not valid in an HTTP header".to_owned(),
                )
            })?;
            header.set_sensitive(true);
            entries.push(TokenEntry {
                secret: secret.to_owned(),
                header,
            });
        }
        Ok(Self {
            entries,
            next: AtomicUsize::new(0),
        })
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn next_header(&self) -> Option<HeaderValue> {
        if self.entries.is_empty() {
            return None;
        }
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.entries.len();
        Some(self.entries[index].header.clone())
    }

    fn secrets(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|entry| entry.secret.as_str())
    }
}

struct AttemptFailure {
    error: GiteeError,
    retryable: bool,
    rate_limited: bool,
    retry_after: Option<Duration>,
}

fn transport_failure(error: reqwest::Error) -> AttemptFailure {
    AttemptFailure {
        retryable: !error.is_builder(),
        error: GiteeError::Http(error),
        rate_limited: false,
        retry_after: None,
    }
}

fn split_curl_status(stdout: &str) -> (&str, u16) {
    match stdout.rsplit_once('\n') {
        Some((body, status)) => (body, status.trim().parse().unwrap_or(0)),
        None => (stdout, 0),
    }
}

fn truncate_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

fn should_try_impersonate(error: &GiteeError) -> bool {
    match error {
        GiteeError::Transport(_) => true,
        GiteeError::Status { status, body } => {
            *status == 403
                || *status == 405
                || body.contains("安全验证码")
                || body.contains("BIOC")
                || body.contains("captcha")
                || body.contains("sec-captcha")
        }
        _ => false,
    }
}

/// Try the configured trojan tunnel for one widget page.
///
/// `Ok(None)` means no tunnel is configured; the caller can use the normal
/// client transport.  A configured tunnel error is returned instead of
/// silently falling back, so discovery can report the real transport failure.
pub async fn widget_tunnel_search(
    query: &WidgetQuery,
    timeout: Duration,
) -> Result<Option<Vec<WidgetHit>>, GiteeError> {
    eprintln!("direct tunnel entered");
    let Some(tunnel) = WidgetTunnel::from_env(timeout)
        .map_err(|error| GiteeError::Transport(format!("widget tunnel configuration: {error}")))?
    else {
        eprintln!("direct tunnel disabled");
        return Ok(None);
    };
    let body = match tunnel.fetch(query).await {
        Ok(body) => body,
        Err(error) => {
            eprintln!("direct tunnel error: {error}");
            return Err(GiteeError::Transport(format!("widget tunnel: {error}")));
        }
    };
    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| GiteeError::Parse(format!("widget tunnel: {error}")))?;
    let hits = parse_widget_value(value)?;
    eprintln!("direct tunnel ok bytes={} hits={}", body.len(), hits.len());
    Ok(Some(hits))
}

fn parse_widget_value(value: Value) -> Result<Vec<WidgetHit>, GiteeError> {
    let response: WidgetResponse = serde_json::from_value(value).map_err(|error| {
        GiteeError::Parse(format!("widget search: unexpected response shape: {error}"))
    })?;
    let hits = response.hits.and_then(|hits| hits.hits).unwrap_or_default();
    Ok(hits.into_iter().map(WidgetHit::from_raw).collect())
}

fn widget_should_fallback(error: &GiteeError) -> bool {
    match error {
        GiteeError::Status { status, body } => {
            let challenge = [
                "captcha",
                "sec-captcha",
                "bioc",
                "安全验证",
                "人机验证",
                "access denied",
                "blocked",
            ]
            .iter()
            .any(|needle| body.to_ascii_lowercase().contains(needle));
            *status == 405
                || *status == 429
                || (500..=599).contains(status)
                || (*status == 403 && challenge)
        }
        _ => false,
    }
}

fn gitee_status(error: &GiteeError) -> Option<u16> {
    match error {
        GiteeError::Status { status, .. }
        | GiteeError::Auth { status, .. }
        | GiteeError::RateLimited { status, .. } => Some(*status),
        _ => None,
    }
}

fn widget_hit_from_repository(repo: RepoMeta) -> WidgetHit {
    let mut fields = BTreeMap::new();
    fields.insert("url".to_owned(), Value::String(repo.html_url.clone()));
    fields.insert(
        "description".to_owned(),
        Value::String(repo.description.clone()),
    );
    fields.insert("count.star".to_owned(), Value::from(repo.stars));
    fields.insert("count.fork".to_owned(), Value::from(repo.forks));
    fields.insert("fork".to_owned(), Value::from(repo.fork));
    fields.insert(
        "last_push_at".to_owned(),
        Value::String(repo.pushed_at.clone()),
    );
    if let Some(language) = &repo.language {
        fields.insert("language".to_owned(), Value::String(language.clone()));
    }
    WidgetHit {
        repo_id: repo.repo_id,
        full_name: repo.full_name.clone(),
        owner: repo.owner().to_owned(),
        url: repo.html_url,
        description: repo.description,
        stars: repo.stars,
        forks: repo.forks,
        is_fork: repo.fork,
        language: repo.language,
        last_push_at: repo.pushed_at,
        fields,
    }
}

fn widget_headers() -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(4);
    headers.insert(USER_AGENT, HeaderValue::from_static(WIDGET_USER_AGENT));
    headers.insert(REFERER, HeaderValue::from_static(WIDGET_REFERER));
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        HeaderName::from_static("userid"),
        HeaderValue::from_static(WIDGET_USER_ID),
    );
    headers
}

fn parse_base(raw: &str, field: &str) -> Result<Url, GiteeError> {
    let url = Url::parse(raw).map_err(|error| {
        GiteeError::InvalidArgument(format!("{field} is not a valid URL: {error}"))
    })?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(GiteeError::InvalidArgument(format!(
            "{field} must be an absolute http(s) URL"
        )));
    }
    Ok(url)
}

fn append_segments(url: &mut Url, segments: &[&str]) -> Result<(), GiteeError> {
    let mut path = url
        .path_segments_mut()
        .map_err(|_| GiteeError::InvalidArgument("api_base cannot be a base URL".to_owned()))?;
    path.pop_if_empty();
    for segment in segments {
        path.push(segment);
    }
    Ok(())
}

fn split_full_name(full_name: &str) -> Result<(&str, &str), GiteeError> {
    let (owner, repository) = full_name.split_once('/').ok_or_else(|| {
        GiteeError::InvalidArgument(format!("repository must be owner/repo, got {full_name:?}"))
    })?;
    if owner.is_empty() || repository.is_empty() || repository.contains('/') {
        return Err(GiteeError::InvalidArgument(format!(
            "repository must be owner/repo, got {full_name:?}"
        )));
    }
    Ok((owner, repository))
}

fn effective_tokens(config: &GiteeConfig) -> Vec<String> {
    let mut pool: Vec<String> = config
        .tokens
        .iter()
        .map(|token| token.trim())
        .filter(|token| !token.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    if pool.is_empty()
        && let Some(token) = config.token.as_deref()
    {
        let token = token.trim();
        if !token.is_empty() {
            pool.push(token.to_owned());
        }
    }
    pool
}

/// Whether a non-success response means "slow down", not "bad credentials".
///
/// Gitee sometimes returns `403 Forbidden (Rate Limit Exceeded)` without a
/// `Retry-After` header. Treating that as an authentication failure is
/// catastrophic for a persistent scan ledger: every repository in the batch
/// is marked permanently failed even though no repository was inspected.
fn response_is_rate_limited(code: u16, retry_after: Option<Duration>, body: &str) -> bool {
    if code == 429 {
        return true;
    }
    if code != 403 {
        return false;
    }
    if retry_after.is_some() {
        return true;
    }
    let body = body.to_ascii_lowercase();
    body.contains("rate limit")
        || body.contains("too many requests")
        || body.contains("访问过于频繁")
        || body.contains("请求过于频繁")
}

/// Parse a `Retry-After` header in either delta-seconds or IMF-fixdate form.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<f64>() {
        if seconds.is_finite() && seconds >= 0.0 {
            return Some(Duration::from_secs_f64(seconds.min(MAX_RETRY_AFTER_SECS)));
        }
        return None;
    }
    let target = chrono::NaiveDateTime::parse_from_str(raw, "%a, %d %b %Y %H:%M:%S GMT")
        .ok()?
        .and_utc();
    let now = chrono::Utc::now();
    let millis = (target - now).num_milliseconds();
    Some(Duration::from_millis(
        u64::try_from(millis.max(0)).unwrap_or(0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_retry_after_seconds_and_http_date() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_static("12"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(12)));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("0"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
        headers.insert(RETRY_AFTER, HeaderValue::from_static("not-a-date"));
        assert_eq!(parse_retry_after(&headers), None);
        headers.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Sun, 06 Nov 1994 08:49:37 GMT"),
        );
        assert_eq!(parse_retry_after(&headers), Some(Duration::ZERO));
    }

    #[test]
    fn a_403_rate_limit_body_is_not_an_auth_failure() {
        assert!(response_is_rate_limited(
            403,
            None,
            "403 Forbidden (Rate Limit Exceeded)"
        ));
        assert!(response_is_rate_limited(
            403,
            None,
            "请求过于频繁，请稍后再试"
        ));
        assert!(response_is_rate_limited(
            403,
            Some(Duration::from_secs(30)),
            "forbidden"
        ));
        assert!(!response_is_rate_limited(403, None, "Bad credentials"));
        assert!(!response_is_rate_limited(401, None, "Bad credentials"));
        assert!(response_is_rate_limited(429, None, ""));
    }

    #[test]
    fn validates_full_names() {
        assert_eq!(split_full_name("acme/repo").unwrap(), ("acme", "repo"));
        assert!(split_full_name("acme").is_err());
        assert!(split_full_name("acme/repo/extra").is_err());
        assert!(split_full_name("/repo").is_err());
    }

    #[test]
    fn config_debug_redacts_tokens() {
        let config = GiteeConfig::default().with_token("super-secret-token");
        let rendered = format!("{config:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("token_count"));
    }

    #[test]
    fn tokens_prefer_pool_over_single_token() {
        let config = GiteeConfig::default()
            .with_token("single")
            .with_tokens(["pool-a", "pool-b"]);
        assert_eq!(effective_tokens(&config), ["pool-a", "pool-b"]);
        let fallback = GiteeConfig::default()
            .with_tokens(["", "  "])
            .with_token("single");
        assert_eq!(effective_tokens(&fallback), ["single"]);
    }
}
