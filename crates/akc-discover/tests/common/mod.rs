#![allow(dead_code)]

//! Shared search mock and repository builders for the `akc-discover` tests.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use akc_discover::{
    DiscoverError, DiscoveryConfig, GateConfig, KeywordEngineConfig, QueryPacks, RepoSearch,
    SearchMetrics, SearchOptions, UserHit,
};
use akc_gitee::{RepoMeta, WidgetHit, WidgetQuery};
use async_trait::async_trait;

/// Handler used for widget search pages.
pub type WidgetHandler =
    Box<dyn Fn(&WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> + Send + Sync>;

/// Handler used for repository detail calls.
pub type DetailHandler = Box<dyn Fn(&str) -> Result<RepoMeta, DiscoverError> + Send + Sync>;
type IdDetailHandler = dyn Fn(i64) -> Result<RepoMeta, DiscoverError> + Send + Sync;
type UserHandler = dyn Fn(&str) -> Result<Vec<UserHit>, DiscoverError> + Send + Sync;
type OwnerHandler = dyn Fn(&str) -> Result<Vec<RepoMeta>, DiscoverError> + Send + Sync;

/// In-memory [`RepoSearch`] implementation.
pub struct MockSearch {
    /// Recorded `query#page` widget calls.
    pub widget_calls: Arc<Mutex<Vec<String>>>,
    /// Recorded detail repository names.
    pub detail_calls: Arc<Mutex<Vec<String>>>,
    /// Recorded numeric repository ids.
    pub detail_id_calls: Arc<Mutex<Vec<i64>>>,
    /// Backend counters.
    pub metrics: Mutex<SearchMetrics>,
    /// Retries the mock backend reports per call.
    pub retries_per_call: u64,
    /// QPS waits the mock backend reports per call.
    pub waits_per_call: u64,
    widget_handler: WidgetHandler,
    detail_handler: DetailHandler,
    id_detail_handler: Option<Box<IdDetailHandler>>,
    user_handler: Option<Box<UserHandler>>,
    owner_handler: Option<Box<OwnerHandler>>,
}

impl MockSearch {
    /// Build a mock from two handlers.
    pub fn new(
        widget: impl Fn(&WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> + Send + Sync + 'static,
        detail: impl Fn(&str) -> Result<RepoMeta, DiscoverError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            widget_calls: Arc::new(Mutex::new(Vec::new())),
            detail_calls: Arc::new(Mutex::new(Vec::new())),
            detail_id_calls: Arc::new(Mutex::new(Vec::new())),
            metrics: Mutex::new(SearchMetrics::default()),
            retries_per_call: 0,
            waits_per_call: 0,
            widget_handler: Box::new(widget),
            detail_handler: Box::new(detail),
            id_detail_handler: None,
            user_handler: None,
            owner_handler: None,
        }
    }

    /// Install a handler used by numeric repository-id probes.
    pub fn set_repo_id_detail(
        &mut self,
        handler: impl Fn(i64) -> Result<RepoMeta, DiscoverError> + Send + Sync + 'static,
    ) {
        self.id_detail_handler = Some(Box::new(handler));
    }

    /// Install handlers for the user-prefix recent channel.
    pub fn set_recent_user_handlers(
        &mut self,
        users: impl Fn(&str) -> Result<Vec<UserHit>, DiscoverError> + Send + Sync + 'static,
        owners: impl Fn(&str) -> Result<Vec<RepoMeta>, DiscoverError> + Send + Sync + 'static,
    ) {
        self.user_handler = Some(Box::new(users));
        self.owner_handler = Some(Box::new(owners));
    }

    /// Number of widget search calls.
    pub fn widget_call_count(&self) -> usize {
        self.widget_calls.lock().expect("widget calls").len()
    }

    /// Recorded detail repository names.
    pub fn detail_call_names(&self) -> Vec<String> {
        self.detail_calls.lock().expect("detail calls").clone()
    }
}

#[async_trait]
impl RepoSearch for MockSearch {
    async fn search_widget(&self, query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        {
            let mut calls = self.widget_calls.lock().expect("widget calls");
            calls.push(format!("{}#{}", query.query, query.page));
        }
        {
            let mut metrics = self.metrics.lock().expect("metrics");
            metrics.requests += 1;
            metrics.retries += self.retries_per_call;
            metrics.waits += self.waits_per_call;
            metrics.wait_seconds += 0.25 * self.waits_per_call as f64;
        }
        (self.widget_handler)(query)
    }

    async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, DiscoverError> {
        self.detail_calls
            .lock()
            .expect("detail calls")
            .push(full_name.to_owned());
        {
            let mut metrics = self.metrics.lock().expect("metrics");
            metrics.requests += 1;
            metrics.retries += self.retries_per_call;
            metrics.waits += self.waits_per_call;
            metrics.wait_seconds += 0.25 * self.waits_per_call as f64;
        }
        (self.detail_handler)(full_name)
    }

    async fn repo_detail_id(&self, repo_id: i64) -> Result<RepoMeta, DiscoverError> {
        self.detail_id_calls
            .lock()
            .expect("detail id calls")
            .push(repo_id);
        {
            let mut metrics = self.metrics.lock().expect("metrics");
            metrics.requests += 1;
            metrics.retries += self.retries_per_call;
            metrics.waits += self.waits_per_call;
            metrics.wait_seconds += 0.25 * self.waits_per_call as f64;
        }
        match &self.id_detail_handler {
            Some(handler) => handler(repo_id),
            None => Err(DiscoverError::api_status(404)),
        }
    }

    async fn search_users(
        &self,
        prefix: &str,
        _page: u32,
        _per_page: u32,
    ) -> Result<Vec<UserHit>, DiscoverError> {
        match &self.user_handler {
            Some(handler) => handler(prefix),
            None => Ok(Vec::new()),
        }
    }

    async fn list_owner_repos(
        &self,
        owner: &str,
        _page: u32,
        _per_page: u32,
    ) -> Result<Vec<RepoMeta>, DiscoverError> {
        match &self.owner_handler {
            Some(handler) => handler(owner),
            None => Ok(Vec::new()),
        }
    }

    fn metrics(&self) -> SearchMetrics {
        *self.metrics.lock().expect("metrics")
    }
}

/// Build a widget hit for `owner/repo`.
pub fn widget_hit(full_name: &str) -> WidgetHit {
    let owner = full_name
        .split_once('/')
        .map_or("acme", |(owner, _)| owner)
        .to_owned();
    WidgetHit {
        repo_id: Some(60_000_000),
        full_name: full_name.to_owned(),
        owner,
        url: format!("https://gitee.com/{full_name}"),
        description: String::new(),
        stars: 0,
        forks: 0,
        is_fork: false,
        language: None,
        last_push_at: String::new(),
        fields: BTreeMap::new(),
    }
}

/// Build a widget hit with an explicit push timestamp.
pub fn widget_hit_with_push(full_name: &str, last_push_at: &str) -> WidgetHit {
    let mut hit = widget_hit(full_name);
    hit.last_push_at = last_push_at.to_owned();
    hit
}

/// Build repository detail metadata accepted by a permissive gate.
pub fn repo_meta(full_name: &str) -> RepoMeta {
    RepoMeta {
        repo_id: Some(1),
        full_name: full_name.to_owned(),
        html_url: format!("https://gitee.com/{full_name}"),
        clone_url: format!("https://gitee.com/{full_name}.git"),
        description: "demo".to_owned(),
        default_branch: "main".to_owned(),
        created_at: "2026-01-01T00:00:00+08:00".to_owned(),
        updated_at: String::new(),
        pushed_at: String::new(),
        stars: 1,
        forks: 0,
        watches: 0,
        fork: false,
        size_kb: 10,
        language: Some("Rust".to_owned()),
        topics: Vec::new(),
        raw: serde_json::Map::new(),
    }
}

/// Build a run configuration with a permissive gate and a tiny seed pack.
pub fn discovery_config(seed: &[&str]) -> DiscoveryConfig {
    DiscoveryConfig {
        max_repos: 10,
        gate: GateConfig {
            since_days: 36_500,
            max_stars: 100_000,
            max_forks: 100_000,
            max_repos_per_owner: 0,
            ..GateConfig::default()
        },
        engine: KeywordEngineConfig {
            packs: QueryPacks {
                include_builtin: false,
                seed: seed.iter().map(|query| (*query).to_owned()).collect(),
                ..QueryPacks::default()
            },
            auto_replenish: false,
            max_stalled_rounds: 1,
            ..KeywordEngineConfig::default()
        },
        search: SearchOptions {
            pages: 1,
            page_size: 20,
            detail_workers: 1,
            ..SearchOptions::default()
        },
        ..DiscoveryConfig::default()
    }
}
