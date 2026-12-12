//! Repository relevance scoring copied from Python `repo_relevance.py`.
//!
//! This gate is deliberately metadata-only. It runs after the range/time/
//! star/fork/owner gate and before a repository can consume scan budget.

use std::collections::HashSet;

use akc_core::models::RepoInfo;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::DiscoverError;

/// Strong AI/provider terms from the Python implementation.
pub const DEFAULT_STRONG_TERMS: &[&str] = &[
    "openai",
    "anthropic",
    "claude",
    "deepseek",
    "kimi",
    "moonshot",
    "qwen",
    "通义千问",
    "zhipu",
    "glm",
    "智谱",
    "gemini",
    "siliconflow",
    "硅基流动",
    "openrouter",
    "groq",
    "xai",
    "grok",
    "mistral",
    "cohere",
    "together",
    "fireworks",
    "huggingface",
    "replicate",
    "perplexity",
    "cerebras",
    "elevenlabs",
    "minimax",
    "voyage",
    "fal",
    "mineru",
    "volcengine",
    "doubao",
    "豆包",
    "hunyuan",
    "混元",
    "llm",
    "gpt",
    "api key",
    "api_key",
];

/// Weak AI-adjacent terms from the Python implementation.
pub const DEFAULT_WEAK_TERMS: &[&str] = &[
    "ai",
    "model",
    "prompt",
    "agent",
    "assistant",
    "inference",
    "rag",
    "mcp",
    "embedding",
    "vector",
    "bot",
    "workflow",
    "gateway",
    "proxy",
    "chat",
];

/// Default name patterns rejected when no strong term is present.
pub const DEFAULT_EXCLUDE_PATTERNS: &[&str] = &[
    r"(^|[/_.-])e2e[-_]?test([/_.-]|$)",
    r"(^|[/_.-])test[-_]?project([/_.-]|$)",
    "deletion_scheduled",
    "ecoscan",
    "placeholder",
];

const QUERY_STOPWORDS: &[&str] = &[
    "ai",
    "api",
    "app",
    "code",
    "config",
    "demo",
    "doc",
    "docs",
    "example",
    "framework",
    "gateway",
    "git",
    "github",
    "gitee",
    "gitlab",
    "key",
    "keys",
    "note",
    "notes",
    "readme",
    "repo",
    "repository",
    "sample",
    "sdk",
    "service",
    "source",
    "test",
    "tests",
    "tool",
    "web",
    "代码",
    "免费",
    "助手",
    "工具",
    "应用",
    "开发",
    "接口",
    "教程",
    "测试",
    "源码",
    "管理",
    "系统",
    "框架",
    "模块",
    "环境变量",
    "网站",
    "自动化",
    "项目",
    "配置",
];

/// Relevance gate settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepoRelevanceConfig {
    /// Whether scoring is enabled.
    pub enabled: bool,
    /// Minimum passing score.
    pub min_score: u32,
    /// Provider/platform terms worth three points each.
    pub strong_terms: Vec<String>,
    /// AI-adjacent terms worth one point each.
    pub weak_terms: Vec<String>,
    /// Name regexes rejected when no strong term is present.
    pub exclude_patterns: Vec<String>,
}

impl Default for RepoRelevanceConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_score: 2,
            strong_terms: default_terms(DEFAULT_STRONG_TERMS),
            weak_terms: default_terms(DEFAULT_WEAK_TERMS),
            exclude_patterns: default_terms(DEFAULT_EXCLUDE_PATTERNS),
        }
    }
}

impl RepoRelevanceConfig {
    /// The Python pipeline substitutes defaults for empty term lists.
    #[must_use]
    pub fn with_pipeline_defaults(mut self) -> Self {
        if self.strong_terms.is_empty() {
            self.strong_terms = default_terms(DEFAULT_STRONG_TERMS);
        }
        if self.weak_terms.is_empty() {
            self.weak_terms = default_terms(DEFAULT_WEAK_TERMS);
        }
        if self.exclude_patterns.is_empty() {
            self.exclude_patterns = default_terms(DEFAULT_EXCLUDE_PATTERNS);
        }
        self
    }
}

/// Result of scoring one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRelevanceVerdict {
    /// Whether the repository may proceed to code-signal prefiltering.
    pub passed: bool,
    /// Weighted relevance score.
    pub score: u32,
    /// Strong terms found in name/path/description/topics.
    pub strong_hits: Vec<String>,
    /// Weak terms found in name/path/description/topics.
    pub weak_hits: Vec<String>,
    /// Stable rejection annotations.
    pub reasons: Vec<String>,
    /// Whether description or topics were absent/null.
    pub metadata_missing: bool,
}

/// Metadata-only repository relevance gate.
#[derive(Debug)]
pub struct RepoRelevanceGate {
    config: RepoRelevanceConfig,
    exclude: Vec<Regex>,
}

impl RepoRelevanceGate {
    /// Compile exclusion patterns and retain the scoring config.
    pub fn new(config: RepoRelevanceConfig) -> Result<Self, DiscoverError> {
        let exclude = config
            .exclude_patterns
            .iter()
            .map(|pattern| {
                Regex::new(&format!("(?i:{pattern})")).map_err(|source| {
                    DiscoverError::InvalidConfig(format!(
                        "invalid repository relevance exclude pattern `{pattern}`: {source}"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { config, exclude })
    }

    /// The effective configuration.
    pub fn config(&self) -> &RepoRelevanceConfig {
        &self.config
    }

    /// Score one repository using the discovery query that produced it.
    pub fn score(&self, repo: &RepoInfo, query: &str) -> RepoRelevanceVerdict {
        if !self.config.enabled {
            return RepoRelevanceVerdict {
                passed: true,
                score: 0,
                strong_hits: Vec::new(),
                weak_hits: Vec::new(),
                reasons: Vec::new(),
                metadata_missing: false,
            };
        }

        let metadata = &repo.metadata;
        let name = repo.full_name.to_lowercase();
        let description = metadata_text(metadata.get("description")).to_lowercase();
        let topics = metadata_text(metadata.get("topics")).to_lowercase();
        let path = metadata_text(metadata.get("path_with_namespace")).to_lowercase();
        let source_query = if query.is_empty() {
            metadata_text(metadata.get("discovery_query"))
        } else {
            query.to_owned()
        }
        .to_lowercase();
        let combined = [&name, &path, &description, &topics]
            .into_iter()
            .filter(|value| !value.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        let query_text = [
            source_query.as_str(),
            metadata_text(metadata.get("query")).as_str(),
        ]
        .into_iter()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
        let query_terms = query_terms(&query_text);

        let strong_hits = self
            .config
            .strong_terms
            .iter()
            .filter(|term| contains(&combined, term))
            .cloned()
            .collect::<Vec<_>>();
        let weak_hits = self
            .config
            .weak_terms
            .iter()
            .filter(|term| contains(&combined, term))
            .cloned()
            .collect::<Vec<_>>();
        let mut score = u32::try_from(strong_hits.len())
            .unwrap_or(u32::MAX)
            .saturating_mul(3)
            .saturating_add(u32::try_from(weak_hits.len()).unwrap_or(u32::MAX));

        let name_matches = query_terms
            .iter()
            .filter(|term| contains(&name, term))
            .count();
        let combined_matches = query_terms
            .iter()
            .filter(|term| contains(&combined, term))
            .count();
        if name_matches > 0 {
            score = score.saturating_add(
                u32::try_from(name_matches)
                    .unwrap_or(u32::MAX)
                    .saturating_add(1)
                    .min(3),
            );
        } else if combined_matches >= 2 {
            score = score.saturating_add(2);
        } else if combined_matches == 1 {
            score = score.saturating_add(1);
        }
        if !query_text.is_empty()
            && self
                .config
                .strong_terms
                .iter()
                .chain(self.config.weak_terms.iter())
                .any(|term| contains(&query_text, term))
        {
            score = score.saturating_add(1);
        }

        let mut reasons = Vec::new();
        let mut hard_reject = false;
        if truthy(metadata.get("empty_repository")) || truthy(metadata.get("emptyRepository")) {
            hard_reject = true;
            reasons.push("empty_repository".to_owned());
        }
        if strong_hits.is_empty() && self.exclude.iter().any(|pattern| pattern.is_match(&name)) {
            hard_reject = true;
            reasons.push("non_scan_target".to_owned());
        }
        let metadata_missing = truthy(metadata.get("metadata_missing"))
            || optional_metadata_missing(metadata.get("description"))
            || optional_metadata_missing(metadata.get("topics"));
        if hard_reject {
            return RepoRelevanceVerdict {
                passed: false,
                score,
                strong_hits,
                weak_hits,
                reasons,
                metadata_missing,
            };
        }

        let passed = score >= self.config.min_score;
        if !passed {
            reasons.push("low_relevance".to_owned());
        }
        if metadata_missing {
            reasons.push("metadata_missing".to_owned());
        }
        RepoRelevanceVerdict {
            passed,
            score,
            strong_hits,
            weak_hits,
            reasons,
            metadata_missing,
        }
    }
}

fn default_terms(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn optional_metadata_missing(value: Option<&Value>) -> bool {
    value.is_none_or(Value::is_null)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(value)) => value.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(value)) => !value.is_empty(),
        Some(Value::Array(value)) => !value.is_empty(),
        Some(Value::Object(value)) => !value.is_empty(),
    }
}

fn metadata_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(value)) => value.clone(),
        Some(Value::Array(values)) => values.iter().map(value_text).collect::<Vec<_>>().join(" "),
        Some(value) => value_text(value),
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(value) => value.clone(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn query_terms(text: &str) -> Vec<String> {
    static QUERY: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let query = QUERY.get_or_init(|| {
        Regex::new(r"[a-z0-9][a-z0-9_.+-]*|[\u{4e00}-\u{9fff}]{2,}")
            .expect("query term regex is static")
    });
    let mut seen = HashSet::new();
    query
        .find_iter(text)
        .map(|item| item.as_str().to_owned())
        .filter(|term| term.len() >= 2 && !QUERY_STOPWORDS.contains(&term.as_str()))
        .filter(|term| seen.insert(term.clone()))
        .collect()
}

fn contains(text: &str, term: &str) -> bool {
    let term = term.trim().to_lowercase();
    if term.is_empty() || !text.contains(&term) {
        return false;
    }
    if !term
        .chars()
        .any(|value| value.is_ascii_lowercase() || value.is_ascii_digit())
    {
        return true;
    }
    let mut from = 0;
    while let Some(offset) = text[from..].find(&term) {
        let index = from + offset;
        let before = text[..index].chars().next_back();
        let after = text[index + term.len()..].chars().next();
        if !before.is_some_and(is_ascii_word) && !after.is_some_and(is_ascii_word) {
            return true;
        }
        let Some(next) = text[index..].chars().next() else {
            break;
        };
        from = index + next.len_utf8();
        if from >= text.len() {
            break;
        }
    }
    false
}

fn is_ascii_word(value: char) -> bool {
    value.is_ascii_lowercase() || value.is_ascii_digit()
}
