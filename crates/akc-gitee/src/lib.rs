//! Gitee access layer for ai-key-scanner.
//!
//! This crate owns every network interaction with Gitee:
//!
//! * [`GiteeClient::search_widget`] queries the `so.gitee.com` search widget
//!   used by 0.3.0's keyword discovery. It reproduces the widget path, query
//!   parameters and headers (`Referer`, `userid`, browser `User-Agent`) and
//!   never sends the API token.
//! * [`GiteeClient::search_repositories`] is the official API fallback
//!   (`/api/v5/search/repositories`), and [`GiteeClient::repo_detail`] resolves
//!   `owner/repo` through `/api/v5/repos/{owner}/{repo}`.
//! * [`GiteeClient::list_tree`] / [`GiteeClient::get_blob`] implement the
//!   Gitee tree/blob API used by `--head-mode api`. The tree listing keeps the
//!   API's `truncated` flag through
//!   [`GiteeClient::list_tree_page`].
//!
//! # Rate limiting and retries
//!
//! One global token-bucket-free pacer serializes request starts at the
//! configured QPS (5 requests/second by default, matching 0.3.0's 0.2 second
//! API interval). Every attempt, including retries, acquires a slot through
//! [`GiteeClient::acquire`]. HTTP 429 responses, and 403 responses carrying a
//! `Retry-After` header, are classified as rate limits and retried with that
//! delay; 5xx and transport failures use exponential backoff. Counters are
//! available through [`GiteeClient::metrics`].
//!
//! # Token handling
//!
//! The token (or token pool) is only ever written to an
//! `Authorization: token <secret>` request header. It is never appended to a
//! URL, stored in [`GiteeConfig`]'s `Debug` output, or included in an error
//! message. Error bodies that happen to echo a configured token are redacted.
//!
//! # Example
//!
//! ```
//! use akc_gitee::{GiteeClient, GiteeConfig};
//!
//! let client = GiteeClient::new(GiteeConfig::default()).expect("HTTP client builds");
//! assert!(!client.has_token());
//! assert_eq!(client.metrics().requests, 0);
//! ```

#![forbid(unsafe_code)]

mod api;
mod client;
mod error;
mod json;
mod ratelimit;
mod tunnel;
mod widget;

pub use api::{
    RepoMeta, RepoSearch, RepoSort, SortOrder, TreeEntry, TreeEntryKind, TreeListing, UserSummary,
};
pub use client::{
    API_ROOT, DEFAULT_POOL_MAX_IDLE_PER_HOST, DEFAULT_USER_AGENT, GiteeClient, GiteeConfig,
    WIDGET_URL, WidgetTransport, widget_tunnel_search,
};
pub use error::GiteeError;
pub use ratelimit::GiteeMetrics;
pub use widget::{DEFAULT_WIDGET_PAGE_SIZE, DEFAULT_WIDGET_QUERY_ID, WidgetHit, WidgetQuery};
