//! Project-scoped code-signal prefilter copied from Python `code_prefilter.py`.
//!
//! The transport is injected because the current Rust tree has no GitLab
//! client. The engine itself is complete: query ordering/capping, bounded
//! concurrency, repository-level deadline, error classification, early hit
//! exit and the cross-run fingerprint all match the Python contract.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use akc_core::models::RepoInfo;
use async_trait::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Default GitLab code-search queries.
pub const DEFAULT_CODE_SEARCH_QUERIES: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "DEEPSEEK_API_KEY",
    "MOONSHOT_API_KEY",
    "SILICONFLOW_API_KEY",
    "ZHIPUAI_API_KEY",
    "OPENROUTER_API_KEY",
    "MINIMAX_API_KEY",
    "sk-proj-",
    "sk-ant-",
    "AIza",
    "api.openai.com",
    "api.anthropic.com",
    "api.deepseek.com",
    "api.moonshot.cn",
];

/// Prefilter execution mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeSignalMode {
    /// No code-search request is made.
    Off,
    /// A code miss rejects the repository.
    Code,
    /// A code miss may fall back to metadata after the producer is exhausted.
    #[default]
    Hybrid,
}

impl CodeSignalMode {
    /// Stable lowercase name used by the CLI and fingerprint.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Code => "code",
            Self::Hybrid => "hybrid",
        }
    }
}

/// Stable code-search result category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodeSignalStatus {
    /// At least `min_hits` paths were found.
    Hit,
    /// Every attempted query completed without a path.
    Miss,
    /// The transport failed.
    Error,
    /// The project does not expose code search for this branch.
    Unsupported,
}

impl CodeSignalStatus {
    /// Stable lowercase status string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Error => "error",
            Self::Unsupported => "unsupported",
        }
    }
}

/// Error classes Python `classify_code_search_error` produces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeSearchErrorKind {
    /// Project/branch code search not available.
    Unsupported,
    /// Provider rate limit.
    RateLimited,
    /// Any other transport/API failure.
    Error,
}

/// Transport error with a preclassified kind.
#[derive(Debug, Clone, Error)]
#[error("{message}")]
pub struct CodeSearchError {
    /// Classification used by the prefilter.
    pub kind: CodeSearchErrorKind,
    /// Human-readable diagnostic (truncated by callers if needed).
    pub message: String,
}

impl CodeSearchError {
    /// Construct from an explicit kind.
    pub fn new(kind: CodeSearchErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    /// Classify an HTTP response exactly like the Python helper.
    pub fn from_response(status: u16, code: &str, message: impl Into<String>) -> Self {
        let upper = code.to_ascii_uppercase();
        let kind = if matches!(status, 400 | 403 | 404) {
            CodeSearchErrorKind::Unsupported
        } else if status == 429 || matches!(upper.as_str(), "RATE_LIMITED" | "RETRY_EXHAUSTED") {
            CodeSearchErrorKind::RateLimited
        } else {
            CodeSearchErrorKind::Error
        };
        Self::new(kind, message)
    }
}

/// One code-search result item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeSearchItem {
    /// Repository-relative path.
    pub path: String,
}

/// One project-scoped code-search page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeSearchPage {
    /// Matching blobs.
    pub items: Vec<CodeSearchItem>,
}

/// Arguments for one project code-search request.
#[derive(Debug, Clone, PartialEq)]
pub struct CodeSearchRequest {
    /// Project path or numeric id.
    pub repo_ref: String,
    /// Search query.
    pub query: String,
    /// Branch/ref to search.
    pub ref_name: String,
    /// One-based page.
    pub page: u32,
    /// Page size.
    pub per_page: u32,
    /// Per-request transport timeout.
    pub timeout_s: f64,
    /// Transport attempt count.
    pub max_attempts: u32,
}

/// Provider-neutral code search transport.
#[async_trait]
pub trait CodeSearchTransport: Send + Sync {
    /// Search code in one project.
    async fn search_page(
        &self,
        request: CodeSearchRequest,
    ) -> Result<CodeSearchPage, CodeSearchError>;
}

/// Code-signal prefilter settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CodeSignalConfig {
    /// Execution mode.
    pub mode: CodeSignalMode,
    /// Queries in execution order.
    pub queries: Vec<String>,
    /// Per-repository query cap; 0 disables.
    pub max_queries_per_repo: usize,
    /// Maximum parallel requests in one chunk.
    pub concurrency: usize,
    /// Per-request timeout.
    pub timeout_s: f64,
    /// Per-request transport attempts.
    pub retries: u32,
    /// Path threshold for a hit.
    pub min_hits: usize,
    /// Whether hybrid mode may defer metadata-approved repositories.
    pub metadata_fallback: bool,
    /// Maximum repositories checked per discovery run; 0 disables.
    pub max_candidates: u64,
}

impl Default for CodeSignalConfig {
    fn default() -> Self {
        Self {
            mode: CodeSignalMode::Hybrid,
            queries: DEFAULT_CODE_SEARCH_QUERIES
                .iter()
                .map(|query| (*query).to_owned())
                .collect(),
            max_queries_per_repo: 0,
            concurrency: 6,
            timeout_s: 8.0,
            retries: 2,
            min_hits: 1,
            metadata_fallback: true,
            max_candidates: 0,
        }
    }
}

/// Result of one prefilter check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeSignalVerdict {
    /// Result category.
    pub status: CodeSignalStatus,
    /// Number of unique paths found.
    pub hit_count: usize,
    /// Queries attempted, including a partially completed chunk.
    pub queries: Vec<String>,
    /// Unique paths in completion order.
    pub paths: Vec<String>,
    /// First transport error, if any.
    pub error: String,
}

impl CodeSignalVerdict {
    fn new(
        status: CodeSignalStatus,
        queries: Vec<String>,
        paths: Vec<String>,
        error: impl Into<String>,
    ) -> Self {
        let path_count = paths.len();
        Self {
            status,
            hit_count: path_count,
            queries,
            paths,
            error: error.into(),
        }
    }
}

/// Deduplicate result paths, preserving their input order.
pub fn extract_search_paths(items: &[CodeSearchItem]) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .iter()
        .map(|item| item.path.trim())
        .filter(|path| !path.is_empty())
        .filter(|path| seen.insert((*path).to_owned()))
        .map(ToOwned::to_owned)
        .collect()
}

/// SHA-256 fingerprint of the fields that invalidate persisted prefilter state.
pub fn prefilter_fingerprint(config: &CodeSignalConfig) -> String {
    let mut queries = config.queries.clone();
    queries.sort();
    let encoded_queries = queries
        .iter()
        .map(|query| serde_json::to_string(query).expect("serializing a string cannot fail"))
        .collect::<Vec<_>>()
        .join(", ");
    let payload = format!(
        "{{\"min_hits\": {}, \"mode\": {}, \"queries\": [{}]}}",
        config.min_hits.max(1),
        serde_json::to_string(config.mode.as_str()).expect("serializing a string cannot fail"),
        encoded_queries
    );
    format!("{:x}", Sha256::digest(payload.as_bytes()))
}

/// Bounded code-signal prefilter.
pub struct CodeSignalPrefilter {
    transport: Arc<dyn CodeSearchTransport>,
    config: CodeSignalConfig,
}

impl CodeSignalPrefilter {
    /// Build a prefilter around one project-scoped transport.
    pub fn new(transport: Arc<dyn CodeSearchTransport>, config: CodeSignalConfig) -> Self {
        Self { transport, config }
    }

    /// The effective configuration.
    pub fn config(&self) -> &CodeSignalConfig {
        &self.config
    }

    /// Check one repository.
    pub async fn check(&self, repo: &RepoInfo) -> CodeSignalVerdict {
        if self.config.mode == CodeSignalMode::Off {
            return CodeSignalVerdict::new(
                CodeSignalStatus::Hit,
                Vec::new(),
                Vec::new(),
                "prefilter_disabled",
            );
        }
        let branch = repo
            .metadata_str("default_branch")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if branch.is_empty() {
            return CodeSignalVerdict::new(
                CodeSignalStatus::Unsupported,
                Vec::new(),
                Vec::new(),
                "missing_default_branch",
            );
        }

        let mut seen_queries = HashSet::new();
        let mut queries = self
            .config
            .queries
            .iter()
            .map(|query| query.trim().to_owned())
            .filter(|query| !query.is_empty())
            .filter(|query| seen_queries.insert(query.clone()))
            .collect::<Vec<_>>();
        if self.config.max_queries_per_repo > 0 {
            queries.truncate(self.config.max_queries_per_repo);
        }

        let mut used = Vec::new();
        let mut paths = Vec::new();
        let mut first_error = String::new();
        let mut first_unsupported = String::new();
        let min_hits = self.config.min_hits.max(1);
        let concurrency = self.config.concurrency.max(1).min(queries.len().max(1));
        let retry_floor = self.config.retries.max(1);
        let full_chunk = self.config.timeout_s.max(1.0) * f64::from(retry_floor) + 5.0;
        let repo_budget = full_chunk.max(1.0);
        let deadline = Instant::now() + Duration::from_secs_f64(repo_budget);

        for chunk in queries.chunks(concurrency) {
            used.extend(chunk.iter().cloned());
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if first_error.is_empty() {
                    first_error = "code_prefilter_repo_timeout".to_owned();
                }
                break;
            }
            let chunk_timeout = full_chunk.min(remaining.as_secs_f64()).max(1.0);
            let request_timeout = self.config.timeout_s.max(1.0);
            let repo_ref = repo
                .repo_id
                .filter(|id| *id > 0)
                .map(|id| id.to_string())
                .unwrap_or_else(|| repo.full_name.clone());
            let futures = chunk.iter().cloned().map(|query| {
                let transport = Arc::clone(&self.transport);
                let request = CodeSearchRequest {
                    repo_ref: repo_ref.clone(),
                    query: query.clone(),
                    ref_name: branch.clone(),
                    page: 1,
                    per_page: 100,
                    timeout_s: request_timeout,
                    max_attempts: retry_floor,
                };
                async move { (query, transport.search_page(request).await) }
            });
            let mut stream = futures::stream::iter(futures).buffer_unordered(concurrency);
            let completed = tokio::time::timeout(Duration::from_secs_f64(chunk_timeout), async {
                while let Some((_query, result)) = stream.next().await {
                    match result {
                        Ok(page) => {
                            for path in extract_search_paths(&page.items) {
                                if !paths.contains(&path) {
                                    paths.push(path);
                                }
                            }
                            if paths.len() >= min_hits {
                                return true;
                            }
                        }
                        Err(error) => match error.kind {
                            CodeSearchErrorKind::Unsupported => {
                                if first_unsupported.is_empty() {
                                    first_unsupported = error.message.chars().take(1000).collect();
                                }
                            }
                            CodeSearchErrorKind::RateLimited | CodeSearchErrorKind::Error => {
                                if first_error.is_empty() {
                                    first_error = error.message.chars().take(1000).collect();
                                }
                            }
                        },
                    }
                }
                false
            })
            .await;
            match completed {
                Ok(true) => {
                    return CodeSignalVerdict::new(CodeSignalStatus::Hit, used, paths, "");
                }
                Ok(false) => {}
                Err(_) => {
                    if first_error.is_empty() {
                        first_error = if remaining.as_secs_f64() < full_chunk - 0.01 {
                            "code_prefilter_repo_timeout".to_owned()
                        } else {
                            "code_prefilter_chunk_timeout".to_owned()
                        };
                    }
                }
            }
            if paths.len() >= min_hits {
                return CodeSignalVerdict::new(CodeSignalStatus::Hit, used, paths, "");
            }
        }

        if !first_error.is_empty() || !first_unsupported.is_empty() {
            let status = if !first_unsupported.is_empty() && first_error.is_empty() {
                CodeSignalStatus::Unsupported
            } else {
                CodeSignalStatus::Error
            };
            let error = if first_error.is_empty() {
                first_unsupported
            } else {
                first_error
            };
            return CodeSignalVerdict::new(status, used, paths, error);
        }
        CodeSignalVerdict::new(CodeSignalStatus::Miss, used, paths, "")
    }
}
