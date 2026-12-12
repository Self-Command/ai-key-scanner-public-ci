//! The `so.gitee.com` search widget used by 0.3.0's keyword discovery.
//!
//! The widget is an Elasticsearch proxy: fields are wrapped in one-element
//! arrays and repository identity is carried by `fields.url`, not by a
//! `full_name` field. [`WidgetHit::from_raw`] normalizes that shape.
//!
//! Requests replicate 0.3.0 exactly:
//!
//! * path `https://so.gitee.com/v1/search/widget/wong1slagnlmzwvsu5ya`
//! * query `query=<id>&q=<keywords>&from=<(page-1)*size>&size=<n>&sort_by_f=<s>`
//! * headers `Referer: https://so.gitee.com/`, `userid: gitee-key-scan`,
//!   browser `User-Agent`, and no `Authorization` header.

use std::collections::BTreeMap;

use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::error::GiteeError;
use crate::json;

/// Default page size of a widget search (0.3.0's `search_widget` default).
pub const DEFAULT_WIDGET_PAGE_SIZE: u32 = 20;

/// Widget index id used by 0.3.0 (`query=1048`).
pub const DEFAULT_WIDGET_QUERY_ID: u32 = 1048;

/// The widget rejects pages outside `1..=10`.
const MAX_WIDGET_PAGE: u32 = 10;

/// The widget caps the page size at 100.
const MAX_WIDGET_PAGE_SIZE: u32 = 100;

/// The widget rejects `from + size` above 200 with HTTP 400, so requesting
/// further pages cannot produce results.
const MAX_WIDGET_RESULTS: u32 = 200;

/// Only gitee.com hosts are Gitee repositories; a foreign mirror must never be
/// rewritten into a `gitee.com/owner/repo` identity.
const WIDGET_HOST: &str = "gitee.com";

/// Owners that appear in widget URLs but are site pages, not repositories.
const RESERVED_OWNERS: [&str; 7] = [
    "explore",
    "search",
    "help",
    "login",
    "api",
    "organizations",
    "repos",
];

/// Parameters of one widget search page.
///
/// The defaults match 0.3.0's `GiteeClient.search_widget` signature: page 1,
/// 20 hits, no secondary sort, index 1048.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WidgetQuery {
    /// Keyword expression sent as `q`.
    pub query: String,
    /// One-based page number (`1..=10`).
    pub page: u32,
    /// Requested page size; values outside `1..=100` are clamped.
    pub size: u32,
    /// Widget secondary sort expression (`sort_by_f`), empty by default.
    pub sort_by_f: String,
    /// Widget index id (`query` parameter).
    pub query_id: u32,
}

impl Default for WidgetQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            page: 1,
            size: DEFAULT_WIDGET_PAGE_SIZE,
            sort_by_f: String::new(),
            query_id: DEFAULT_WIDGET_QUERY_ID,
        }
    }
}

impl WidgetQuery {
    /// Start a query for `query` with the 0.3.0 defaults.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }

    /// Set the one-based page number.
    #[must_use]
    pub fn page(mut self, page: u32) -> Self {
        self.page = page;
        self
    }

    /// Set the requested page size (clamped to `1..=100` when sent).
    ///
    /// The widget also rejects `from + size > 200`, so a large page/size
    /// combination is refused locally by [`crate::GiteeClient::search_widget`]
    /// before a request is sent.
    #[must_use]
    pub fn size(mut self, size: u32) -> Self {
        self.size = size;
        self
    }

    /// Set the widget secondary sort expression.
    #[must_use]
    pub fn sort_by_f(mut self, sort_by_f: impl Into<String>) -> Self {
        self.sort_by_f = sort_by_f.into();
        self
    }

    /// Set the widget index id.
    #[must_use]
    pub fn query_id(mut self, query_id: u32) -> Self {
        self.query_id = query_id;
        self
    }

    /// Validate the page/query id and resolve the effective `from`/`size`.
    ///
    /// Both the 0.3.0 `page <= 10` guard and the measured
    /// `from + size <= 200` ceiling are enforced before any request is made.
    pub(crate) fn resolve(&self) -> Result<(u32, u32), GiteeError> {
        if !(1..=MAX_WIDGET_PAGE).contains(&self.page) {
            return Err(GiteeError::InvalidArgument(format!(
                "widget page must be between 1 and {MAX_WIDGET_PAGE}, got {}",
                self.page
            )));
        }
        if self.query_id == 0 {
            return Err(GiteeError::InvalidArgument(
                "widget query id must be >= 1".to_owned(),
            ));
        }
        let size = self.size.clamp(1, MAX_WIDGET_PAGE_SIZE);
        let from = (self.page - 1) * size;
        if from + size > MAX_WIDGET_RESULTS {
            return Err(GiteeError::InvalidArgument(format!(
                "widget from + size must not exceed {MAX_WIDGET_RESULTS}, got {from} + {size}"
            )));
        }
        Ok((from, size))
    }
}

/// One parsed widget search hit.
///
/// Hits that do not expose a repository URL are still returned, with empty
/// `full_name`/`owner` strings, so that the caller can count them; 0.3.0
/// filtered them in the discovery loop.
#[derive(Debug, Clone, PartialEq)]
pub struct WidgetHit {
    /// Numeric repository id (`_id`), when the hit carries one.
    pub repo_id: Option<i64>,
    /// `owner/repo`, derived from the hit URL; empty when the URL is not a
    /// repository.
    pub full_name: String,
    /// Owner portion of [`Self::full_name`].
    pub owner: String,
    /// Repository URL as reported by the widget.
    pub url: String,
    /// Repository description, when present.
    pub description: String,
    /// Star count (`count.star`), zero when absent.
    pub stars: u64,
    /// Fork count (`count.fork`), zero when absent.
    pub forks: u64,
    /// Whether the hit is itself a fork (`fork`).
    pub is_fork: bool,
    /// Primary language, when present.
    pub language: Option<String>,
    /// Last push timestamp as returned by the widget.
    pub last_push_at: String,
    /// Raw widget `fields`, retained for future filters.
    pub fields: BTreeMap<String, Value>,
}

impl WidgetHit {
    /// Build a hit from the widget's raw Elasticsearch document.
    pub(crate) fn from_raw(raw: WidgetRawHit) -> Self {
        let fields = raw.fields.unwrap_or_default();
        let url = json::as_string(json::field(&fields, "url"));
        let (full_name, owner) = repository_from_url(&url).unwrap_or_default();
        Self {
            repo_id: json::as_i64(raw.id.as_ref()),
            full_name,
            owner,
            url,
            description: json::as_string(json::field(&fields, "description")),
            stars: json::as_u64(json::field(&fields, "count.star")),
            forks: json::as_u64(json::field(&fields, "count.fork")),
            is_fork: json::as_bool(json::field(&fields, "fork")),
            language: json::as_opt_string(json::field(&fields, "language")),
            last_push_at: json::as_string(json::field(&fields, "last_push_at")),
            fields,
        }
    }

    /// Short repository name portion of [`Self::full_name`].
    pub fn name(&self) -> &str {
        self.full_name.split_once('/').map_or("", |(_, name)| name)
    }
}

/// Widget response: `{"hits": {"hits": [...]}}`.
#[derive(Debug, Deserialize)]
pub(crate) struct WidgetResponse {
    #[serde(default)]
    pub(crate) hits: Option<WidgetHits>,
}

/// Inner `hits` object.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct WidgetHits {
    #[serde(default)]
    pub(crate) hits: Option<Vec<WidgetRawHit>>,
}

/// One raw widget document.
#[derive(Debug, Deserialize)]
pub(crate) struct WidgetRawHit {
    #[serde(rename = "_id", default)]
    pub(crate) id: Option<Value>,
    #[serde(default)]
    pub(crate) fields: Option<BTreeMap<String, Value>>,
}

/// Derive `owner/repo` from a widget URL.
///
/// This is the Rust counterpart of 0.3.0's `_widget_full_name`: percent-decode
/// the path, require exactly `owner/repo`, strip a trailing `.git`, and reject
/// foreign hosts and site pages such as `gitee.com/explore/...`. A mirror URL
/// must never be rewritten into a `gitee.com` repository identity.
fn repository_from_url(raw_url: &str) -> Option<(String, String)> {
    let raw_url = raw_url.trim();
    if raw_url.is_empty() {
        return None;
    }
    let url = if let Some(rest) = raw_url.strip_prefix("//") {
        Url::parse(&format!("https://{rest}")).ok()?
    } else if raw_url.contains("://") {
        Url::parse(raw_url).ok()?
    } else if let Some(rest) = raw_url.strip_prefix("gitee.com/") {
        Url::parse(&format!("https://gitee.com/{rest}")).ok()?
    } else {
        Url::parse(&format!(
            "https://gitee.com/{}",
            raw_url.trim_start_matches('/')
        ))
        .ok()?
    };
    if url.host_str() != Some(WIDGET_HOST) {
        return None;
    }
    let decoded = percent_decode_str(url.path()).decode_utf8_lossy();
    let path = decoded.trim_matches('/');
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let owner = parts.next()?;
    let repository = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let repository = repository.strip_suffix(".git").unwrap_or(repository);
    if owner.is_empty() || repository.is_empty() {
        return None;
    }
    if RESERVED_OWNERS
        .iter()
        .any(|reserved| owner.eq_ignore_ascii_case(reserved))
    {
        return None;
    }
    Some((format!("{owner}/{repository}"), owner.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_widget_pages() {
        let query = WidgetQuery::new("ai").page(3).size(40);
        assert_eq!(query.resolve().unwrap(), (80, 40));
        let oversized = WidgetQuery::new("ai").size(500);
        assert_eq!(oversized.resolve().unwrap(), (0, 100));
        let zero_sized = WidgetQuery::new("ai").size(0);
        assert_eq!(zero_sized.resolve().unwrap(), (0, 1));
        assert_eq!(
            WidgetQuery::new("ai").page(2).size(100).resolve().unwrap(),
            (100, 100)
        );
        assert!(WidgetQuery::new("ai").page(3).size(100).resolve().is_err());
        assert!(WidgetQuery::new("ai").page(0).resolve().is_err());
        assert!(WidgetQuery::new("ai").page(11).resolve().is_err());
        assert!(WidgetQuery::new("ai").query_id(0).resolve().is_err());
    }

    #[test]
    fn parses_repository_urls() {
        assert_eq!(
            repository_from_url("https://gitee.com/owner/repo"),
            Some(("owner/repo".to_owned(), "owner".to_owned()))
        );
        assert_eq!(
            repository_from_url("https://gitee.com/owner/repo.git/"),
            Some(("owner/repo".to_owned(), "owner".to_owned()))
        );
        assert_eq!(
            repository_from_url("gitee.com/%E4%B8%AD%E6%96%87/repo"),
            Some(("中文/repo".to_owned(), "中文".to_owned()))
        );
        assert_eq!(repository_from_url("https://gitee.com/explore/all"), None);
        assert_eq!(
            repository_from_url("https://gitee.com/owner/repo/issues"),
            None
        );
        assert_eq!(
            repository_from_url("https://gitlab.com/owner/repo"),
            None,
            "foreign hosts must not be rewritten into gitee.com identities"
        );
        assert_eq!(
            repository_from_url("https://gitee.com/organizations/acme"),
            None
        );
        assert_eq!(repository_from_url("https://gitee.com/repos/acme"), None);
        assert_eq!(repository_from_url(""), None);
    }

    #[test]
    fn normalizes_widget_fields() {
        let raw = WidgetRawHit {
            id: Some(serde_json::json!("42")),
            fields: Some(BTreeMap::from([
                (
                    "url".to_owned(),
                    serde_json::json!(["https://gitee.com/acme/leak"]),
                ),
                ("count.star".to_owned(), serde_json::json!([3])),
                ("count.fork".to_owned(), serde_json::json!("1")),
                ("fork".to_owned(), serde_json::json!([0])),
                ("description".to_owned(), serde_json::json!(["demo"])),
                ("language".to_owned(), serde_json::json!(["Rust"])),
                (
                    "last_push_at".to_owned(),
                    serde_json::json!(["2026-12-01 10:00:00"]),
                ),
            ])),
        };
        let hit = WidgetHit::from_raw(raw);
        assert_eq!(hit.repo_id, Some(42));
        assert_eq!(hit.full_name, "acme/leak");
        assert_eq!(hit.owner, "acme");
        assert_eq!(hit.name(), "leak");
        assert_eq!(hit.description, "demo");
        assert_eq!(hit.stars, 3);
        assert_eq!(hit.forks, 1);
        assert!(!hit.is_fork);
        assert_eq!(hit.language.as_deref(), Some("Rust"));
        assert_eq!(hit.last_push_at, "2026-12-01 10:00:00");
    }
}
