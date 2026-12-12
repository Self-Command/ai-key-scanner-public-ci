//! Official Gitee REST API types and parsers.
//!
//! Endpoint shapes follow 0.3.0's `GiteeClient` and `RepoInfo.from_gitee`:
//! numeric ids may arrive as numbers or numeric strings, repository sizes are
//! in KiB, timestamps are kept as the API returned them (text, not parsed),
//! and a clone URL without a `.git` suffix gains one.

use base64::Engine as _;
use serde_json::{Map, Value};

use akc_core::models::RepoInfo;

use crate::error::GiteeError;
use crate::json;

/// Repository metadata returned by `/repos/{owner}/{repo}` and
/// `/search/repositories`.
///
/// The raw JSON object is preserved in [`Self::raw`] because discovery filters
/// may need fields that are not promoted to typed accessors.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepoMeta {
    /// Numeric Gitee repository id.
    pub repo_id: Option<i64>,
    /// `owner/repo`.
    pub full_name: String,
    /// Web URL.
    pub html_url: String,
    /// Git clone URL, normalized to end with `.git`.
    pub clone_url: String,
    /// Repository description.
    pub description: String,
    /// Default branch name.
    pub default_branch: String,
    /// Creation timestamp as returned by the API.
    pub created_at: String,
    /// Update timestamp as returned by the API.
    pub updated_at: String,
    /// Push timestamp as returned by the API.
    pub pushed_at: String,
    /// Stargazer count.
    pub stars: u64,
    /// Fork count.
    pub forks: u64,
    /// Watch count.
    pub watches: u64,
    /// Whether the repository is itself a fork.
    pub fork: bool,
    /// Reported repository size in KiB.
    pub size_kb: u64,
    /// Primary language, when reported.
    pub language: Option<String>,
    /// Repository topics.
    pub topics: Vec<String>,
    /// The untouched API object this metadata was parsed from.
    pub raw: Map<String, Value>,
}

/// One user returned by `/api/v5/search/users`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserSummary {
    /// Login name.
    pub login: String,
    /// Last profile update.
    pub updated_at: String,
    /// Number of public repositories.
    pub public_repos: u64,
}

impl UserSummary {
    /// Parse one user object.
    pub fn from_api_value(value: &Value) -> Result<Self, GiteeError> {
        let object = value
            .as_object()
            .ok_or_else(|| GiteeError::Parse("user search item is not a JSON object".to_owned()))?;
        Ok(Self {
            login: json::as_string(object.get("login")),
            updated_at: json::as_string(object.get("updated_at")),
            public_repos: json::as_u64(object.get("public_repos")),
        })
    }
}

impl RepoMeta {
    /// Parse one repository object from the official API.
    pub fn from_api_value(value: &Value) -> Result<Self, GiteeError> {
        let object = value.as_object().ok_or_else(|| {
            GiteeError::Parse("repository metadata is not a JSON object".to_owned())
        })?;
        let html_url = json::as_string(object.get("html_url"));
        let web_url = html_url
            .strip_suffix(".git")
            .unwrap_or(&html_url)
            .to_owned();
        let clone_url = normalize_clone_url(&json::as_string(object.get("clone_url")), &web_url);
        Ok(Self {
            repo_id: json::as_i64(object.get("id")),
            full_name: json::as_string(object.get("full_name")),
            html_url: web_url,
            clone_url,
            description: json::as_string(object.get("description")),
            default_branch: json::as_string(object.get("default_branch")),
            created_at: json::as_string(object.get("created_at")),
            updated_at: json::as_string(object.get("updated_at")),
            pushed_at: json::as_string(object.get("pushed_at")),
            stars: json::as_u64(object.get("stargazers_count")),
            forks: json::as_u64(object.get("forks_count")),
            watches: json::as_u64(object.get("watches_count")),
            fork: json::as_bool(object.get("fork")),
            size_kb: json::as_u64(object.get("size")),
            language: json::as_opt_string(object.get("language")),
            topics: json::as_string_list(object.get("topics")),
            raw: object.clone(),
        })
    }

    /// Parse the public repository page's Markdown representation.
    ///
    /// Gitee serves this representation to non-browser clients. It provides
    /// the metadata discovery needs without consuming a REST detail request.
    pub fn from_web_markdown(full_name: &str, markdown: &str) -> Result<Self, GiteeError> {
        let mut parts = full_name.split('/');
        let owner = parts.next().unwrap_or_default().trim();
        let name = parts.next().unwrap_or_default().trim();
        if owner.is_empty() || name.is_empty() || parts.next().is_some() {
            return Err(GiteeError::InvalidArgument(format!(
                "repository must be owner/repo, got `{full_name}`"
            )));
        }

        let stars = markdown_count(markdown, "Stars")?;
        let forks = markdown_count(markdown, "Forks")?;
        let created = markdown_field(markdown, "Created")
            .ok_or_else(|| GiteeError::Parse("repository page has no Created field".to_owned()))?;
        let updated = markdown_field(markdown, "Last Updated").unwrap_or_default();
        let description = markdown_field(markdown, "Description").unwrap_or_default();
        let default_branch = markdown_field(markdown, "Default Branch").unwrap_or_default();
        let language = markdown_field(markdown, "Primary Language");
        let homepage = markdown_field(markdown, "Homepage").unwrap_or_default();
        let html_url = format!("https://gitee.com/{full_name}");
        let clone_url = format!("{html_url}.git");
        let created_at = normalize_web_timestamp(&created);
        let updated_at = normalize_web_timestamp(&updated);

        let mut raw = Map::new();
        raw.insert("full_name".to_owned(), Value::String(full_name.to_owned()));
        raw.insert("html_url".to_owned(), Value::String(html_url.clone()));
        raw.insert("clone_url".to_owned(), Value::String(clone_url.clone()));
        raw.insert("description".to_owned(), Value::String(description.clone()));
        raw.insert(
            "default_branch".to_owned(),
            Value::String(default_branch.clone()),
        );
        raw.insert("created_at".to_owned(), Value::String(created_at.clone()));
        raw.insert("updated_at".to_owned(), Value::String(updated_at.clone()));
        raw.insert("pushed_at".to_owned(), Value::String(updated_at.clone()));
        raw.insert("stargazers_count".to_owned(), Value::from(stars));
        raw.insert("forks_count".to_owned(), Value::from(forks));
        raw.insert("fork".to_owned(), Value::Bool(false));
        raw.insert("homepage".to_owned(), Value::String(homepage));
        raw.insert(
            "source".to_owned(),
            Value::String("web_markdown".to_owned()),
        );
        if let Some(language) = &language {
            raw.insert("language".to_owned(), Value::String(language.clone()));
        }

        Ok(Self {
            repo_id: None,
            full_name: full_name.to_owned(),
            html_url,
            clone_url,
            description,
            default_branch,
            created_at,
            updated_at: updated_at.clone(),
            pushed_at: updated_at,
            stars,
            forks,
            watches: 0,
            fork: false,
            size_kb: 0,
            language,
            topics: Vec::new(),
            raw,
        })
    }

    /// Owner portion of [`Self::full_name`].
    pub fn owner(&self) -> &str {
        self.full_name
            .split_once('/')
            .map_or("", |(owner, _)| owner)
    }

    /// Short repository name portion of [`Self::full_name`].
    pub fn name(&self) -> &str {
        self.full_name.split_once('/').map_or("", |(_, name)| name)
    }

    /// Convert to the shared domain model.
    ///
    /// `source` is written to [`RepoInfo::source`] (`"gitee"` when empty) and
    /// the fields discovery filters need (`default_branch`, `description`,
    /// `topics`, `language`) are copied into [`RepoInfo::metadata`]. The
    /// complete API object stays available in [`Self::raw`] and is not copied
    /// into the state database.
    pub fn to_repo_info(&self, source: &str) -> RepoInfo {
        let source = if source.is_empty() { "gitee" } else { source };
        let mut info = RepoInfo::new(self.full_name.clone());
        info.repo_id = self.repo_id;
        info.html_url.clone_from(&self.html_url);
        if !self.clone_url.is_empty() {
            info.clone_url.clone_from(&self.clone_url);
        }
        info.created_at.clone_from(&self.created_at);
        info.updated_at.clone_from(&self.updated_at);
        info.pushed_at.clone_from(&self.pushed_at);
        info.stars = self.stars;
        info.forks = self.forks;
        info.fork = self.fork;
        info.size_kb = self.size_kb;
        info.source = source.to_owned();
        if !self.default_branch.is_empty() {
            info.metadata.insert(
                "default_branch".to_owned(),
                Value::String(self.default_branch.clone()),
            );
        }
        if !self.description.is_empty() {
            info.metadata.insert(
                "description".to_owned(),
                Value::String(self.description.clone()),
            );
        }
        if let Some(language) = &self.language {
            info.metadata
                .insert("language".to_owned(), Value::String(language.clone()));
        }
        if !self.topics.is_empty() {
            info.metadata.insert(
                "topics".to_owned(),
                Value::Array(self.topics.iter().cloned().map(Value::String).collect()),
            );
        }
        info
    }
}

/// Repository sort field accepted by `/search/repositories` (0.3.0 set).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepoSort {
    /// Sort by last push time (0.3.0's default).
    #[default]
    LastPushAt,
    /// Sort by stargazers.
    Stars,
    /// Sort by forks.
    Forks,
    /// Sort by watches.
    Watches,
}

impl RepoSort {
    /// The API query value.
    pub const fn as_str(self) -> &'static str {
        match self {
            RepoSort::LastPushAt => "last_push_at",
            RepoSort::Stars => "stars_count",
            RepoSort::Forks => "forks_count",
            RepoSort::Watches => "watches_count",
        }
    }
}

/// Sort direction accepted by `/search/repositories`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    /// Ascending.
    Asc,
    /// Descending (0.3.0's default).
    #[default]
    Desc,
}

impl SortOrder {
    /// The API query value.
    pub const fn as_str(self) -> &'static str {
        match self {
            SortOrder::Asc => "asc",
            SortOrder::Desc => "desc",
        }
    }
}

/// Parameters of one official repository-search page.
///
/// `per_page` is clamped to `1..=100` and `page` to at least 1 when the request
/// is built, matching Gitee's paging limits. A `fork` value is only sent when
/// the caller set one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoSearch {
    /// Keyword expression sent as `q`.
    pub query: String,
    /// Sort field.
    pub sort: RepoSort,
    /// Sort direction.
    pub order: SortOrder,
    /// Requested page size (clamped to `1..=100`).
    pub per_page: u32,
    /// One-based page number.
    pub page: u32,
    /// Owner filter, when set.
    pub owner: Option<String>,
    /// Fork filter, when set.
    pub fork: Option<bool>,
    /// Language filter, when set.
    pub language: Option<String>,
}

impl Default for RepoSearch {
    fn default() -> Self {
        Self {
            query: String::new(),
            sort: RepoSort::default(),
            order: SortOrder::default(),
            per_page: 100,
            page: 1,
            owner: None,
            fork: None,
            language: None,
        }
    }
}

impl RepoSearch {
    /// Start a search for `query` with 0.3.0's defaults.
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }

    /// Set the sort field.
    #[must_use]
    pub fn sort(mut self, sort: RepoSort) -> Self {
        self.sort = sort;
        self
    }

    /// Set the sort direction.
    #[must_use]
    pub fn order(mut self, order: SortOrder) -> Self {
        self.order = order;
        self
    }

    /// Set the requested page size.
    #[must_use]
    pub fn per_page(mut self, per_page: u32) -> Self {
        self.per_page = per_page;
        self
    }

    /// Set the one-based page number.
    #[must_use]
    pub fn page(mut self, page: u32) -> Self {
        self.page = page;
        self
    }

    /// Restrict the search to one owner.
    #[must_use]
    pub fn owner(mut self, owner: impl Into<String>) -> Self {
        self.owner = Some(owner.into());
        self
    }

    /// Filter by fork status.
    #[must_use]
    pub fn fork(mut self, fork: bool) -> Self {
        self.fork = Some(fork);
        self
    }

    /// Filter by primary language.
    #[must_use]
    pub fn language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Effective page size after Gitee's page limits.
    pub(crate) fn resolved_per_page(&self) -> u32 {
        self.per_page.clamp(1, 100)
    }

    /// Effective page number after Gitee's page limits.
    pub(crate) fn resolved_page(&self) -> u32 {
        self.page.max(1)
    }
}

/// One recursive tree listing (`/repos/{owner}/{repo}/git/trees/{ref}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeListing {
    /// Tree object id.
    pub sha: String,
    /// Whether the API truncated the listing; a truncated listing must be
    /// reported as partial coverage, never as a complete HEAD scan.
    pub truncated: bool,
    /// Entries in API order.
    pub entries: Vec<TreeEntry>,
}

impl TreeListing {
    /// Parse the tree API object.
    pub fn from_api_value(value: &Value) -> Result<Self, GiteeError> {
        let object = value
            .as_object()
            .ok_or_else(|| GiteeError::Parse("tree response is not a JSON object".to_owned()))?;
        let entries = object
            .get("tree")
            .and_then(Value::as_array)
            .ok_or_else(|| GiteeError::Parse("tree response has no tree array".to_owned()))?;
        let entries = entries
            .iter()
            .map(TreeEntry::from_api_value)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            sha: json::as_string(object.get("sha")),
            truncated: json::as_bool(object.get("truncated")),
            entries,
        })
    }
}

/// One entry of a recursive Gitee tree listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path.
    pub path: String,
    /// Blob or tree object id.
    pub sha: String,
    /// Entry type.
    pub kind: TreeEntryKind,
    /// Blob size in bytes when the API reported one.
    pub size: Option<u64>,
    /// Git file mode when the API reported one.
    pub mode: Option<String>,
}

impl TreeEntry {
    fn from_api_value(value: &Value) -> Result<Self, GiteeError> {
        let object = value
            .as_object()
            .ok_or_else(|| GiteeError::Parse("tree entry is not a JSON object".to_owned()))?;
        Ok(Self {
            path: json::as_string(object.get("path")),
            sha: json::as_string(object.get("sha")),
            kind: TreeEntryKind::parse(&json::as_string(object.get("type"))),
            size: object.get("size").map(|value| json::as_u64(Some(value))),
            mode: json::as_opt_string(object.get("mode")),
        })
    }
}

/// Type of one tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeEntryKind {
    /// A file.
    Blob,
    /// A directory.
    Tree,
    /// A submodule commit.
    Commit,
    /// A future type this client does not know.
    Other(String),
}

impl TreeEntryKind {
    fn parse(kind: &str) -> Self {
        match kind {
            "blob" => Self::Blob,
            "tree" => Self::Tree,
            "commit" => Self::Commit,
            other => Self::Other(other.to_owned()),
        }
    }

    /// The API type string.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Other(other) => other,
        }
    }

    /// Whether this entry is a file.
    pub fn is_blob(&self) -> bool {
        matches!(self, Self::Blob)
    }
}

/// Decode the official blob API object into raw bytes.
///
/// Gitee returns base64 content, often with embedded newlines; whitespace is
/// ignored before decoding, exactly like 0.3.0's `base64_decode`.
pub(crate) fn decode_blob(value: &Value) -> Result<Vec<u8>, GiteeError> {
    let object = value
        .as_object()
        .ok_or_else(|| GiteeError::Parse("blob response is not a JSON object".to_owned()))?;
    let encoding = json::as_string(object.get("encoding"));
    if !encoding.is_empty() && encoding != "base64" {
        return Err(GiteeError::Parse(format!(
            "unsupported blob encoding: {encoding}"
        )));
    }
    let content = object
        .get("content")
        .and_then(Value::as_str)
        .ok_or_else(|| GiteeError::Parse("blob response has no content".to_owned()))?;
    let compact: String = content
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect();
    base64::engine::general_purpose::STANDARD
        .decode(compact.as_bytes())
        .map_err(|error| GiteeError::Parse(format!("invalid blob base64 content: {error}")))
}

fn normalize_clone_url(clone_url: &str, html_url: &str) -> String {
    let base = if clone_url.is_empty() {
        html_url
    } else {
        clone_url
    };
    if base.is_empty() {
        return String::new();
    }
    if base.ends_with(".git") {
        base.to_owned()
    } else {
        format!("{base}.git")
    }
}

fn markdown_count(markdown: &str, name: &str) -> Result<u64, GiteeError> {
    let value = markdown_field(markdown, name)
        .ok_or_else(|| GiteeError::Parse(format!("repository page has no {name} field")))?;
    value
        .replace(',', "")
        .parse::<u64>()
        .map_err(|_| GiteeError::Parse(format!("repository page has invalid {name} value")))
}

fn markdown_field(markdown: &str, name: &str) -> Option<String> {
    let prefix = format!("- **{name}**: ");
    markdown.lines().find_map(|line| {
        line.strip_prefix(&prefix)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

fn normalize_web_timestamp(value: &str) -> String {
    let value = value.trim();
    let bytes = value.as_bytes();
    let date_only = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit());
    if date_only {
        format!("{value}T00:00:00+08:00")
    } else {
        value.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_repo_metadata() {
        let value = json!({
            "id": "42",
            "full_name": "acme/key-leak",
            "html_url": "https://gitee.com/acme/key-leak",
            "clone_url": "https://gitee.com/acme/key-leak",
            "description": "demo",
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
        });
        let meta = RepoMeta::from_api_value(&value).unwrap();
        assert_eq!(meta.repo_id, Some(42));
        assert_eq!(meta.owner(), "acme");
        assert_eq!(meta.name(), "key-leak");
        assert_eq!(meta.clone_url, "https://gitee.com/acme/key-leak.git");
        assert_eq!(meta.stars, 3);
        assert_eq!(meta.language.as_deref(), Some("Rust"));
        let info = meta.to_repo_info("gitee_search");
        assert_eq!(info.full_name, "acme/key-leak");
        assert_eq!(info.source, "gitee_search");
        assert_eq!(info.metadata_str("default_branch"), Some("main"));
        assert_eq!(info.metadata_str("language"), Some("Rust"));
        assert_eq!(info.metadata.get("topics"), Some(&json!(["ai", "secrets"])));
    }

    #[test]
    fn parses_web_markdown_metadata() {
        let markdown = r#"
# NetCoreKevin

**Repository Path**: netkevin-li/NetCoreKevin

## Basic Information

- **Description**: AI knowledge base
- **Primary Language**: C#
- **Default Branch**: master
- **Homepage**: https://example.com

## Statistics

- **Stars**: 333
- **Forks**: 135
- **Created**: 2023-05-30
- **Last Updated**: 2026-12-03
"#;
        let meta = RepoMeta::from_web_markdown("netkevin-li/NetCoreKevin", markdown).unwrap();
        assert_eq!(meta.full_name, "netkevin-li/NetCoreKevin");
        assert_eq!(meta.stars, 333);
        assert_eq!(meta.forks, 135);
        assert_eq!(meta.created_at, "2023-05-30T00:00:00+08:00");
        assert_eq!(meta.pushed_at, "2026-12-03T00:00:00+08:00");
        assert_eq!(meta.default_branch, "master");
        assert_eq!(meta.language.as_deref(), Some("C#"));
        assert_eq!(
            meta.clone_url,
            "https://gitee.com/netkevin-li/NetCoreKevin.git"
        );
    }

    #[test]
    fn parses_tree_and_truncation() {
        let value = json!({
            "sha": "tree-sha",
            "truncated": true,
            "tree": [
                {"path": "src/main.rs", "sha": "blob-a", "type": "blob", "size": 120, "mode": "100644"},
                {"path": "src", "sha": "tree-b", "type": "tree"},
                {"path": "sub", "sha": "c", "type": "commit"}
            ],
        });
        let listing = TreeListing::from_api_value(&value).unwrap();
        assert!(listing.truncated);
        assert_eq!(listing.sha, "tree-sha");
        assert_eq!(listing.entries.len(), 3);
        assert!(listing.entries[0].kind.is_blob());
        assert_eq!(listing.entries[0].size, Some(120));
        assert_eq!(listing.entries[1].kind, TreeEntryKind::Tree);
        assert_eq!(listing.entries[2].kind.as_str(), "commit");
    }

    #[test]
    fn decodes_blob_content() {
        let value = json!({"content": "aGVsbG8sIGtleSEK\n", "encoding": "base64"});
        assert_eq!(decode_blob(&value).unwrap(), b"hello, key!\n");
        let invalid = json!({"content": "!!!", "encoding": "base64"});
        assert!(matches!(decode_blob(&invalid), Err(GiteeError::Parse(_))));
        let missing = json!({"encoding": "base64"});
        assert!(matches!(decode_blob(&missing), Err(GiteeError::Parse(_))));
    }
}
