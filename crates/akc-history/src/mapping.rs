//! Normalise Kingfisher findings into the 0.3.0 [`Candidate`] contract.
//!
//! The baseline (`kingfisher_scan.py`) does six things that must survive the
//! port unchanged, because the panel and the compatibility fixtures depend on
//! them:
//!
//! 1. **AI-rule filter.** Kingfisher also reports database URLs and cloud
//!    credentials; only rules mentioning a known AI provider are mapped.
//! 2. **Secret extraction.** The raw secret is the last quoted token of
//!    `validate_command`, falling back to a whitespace-free snippet of at least
//!    16 characters.
//! 3. **Provider/context.** The path context map wins over the rule map, and a
//!    nearby YAML section header overrides both (checkout scans only).
//! 4. **Path selection.** The Rust side re-applies include/exclude globs,
//!    vendor/node_modules rejection and extension filters, so coverage matches
//!    the 0.3.0 statistics even when Kingfisher's own filtering differs.
//! 5. **Candidate policy.** `akc-classify` produces the same legacy status,
//!    penalty and reason codes as the built-in scanner.
//! 6. **Deduplication and masking.** `(raw_key, path, line, commit)` keeps the
//!    highest-confidence occurrence, and the redacted line masks every key
//!    longest-first.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use akc_classify::{classify_candidate, FakeFilterConfig};
use akc_core::mask_key;
use akc_core::models::Candidate;
use regex::Regex;
use serde_json::{Map, Value};

use crate::{HistoryError, HistoryStats};

/// Maximum number of per-finding errors retained on a result.
///
/// A broken Kingfisher rule can emit the same "missing secret" finding for
/// every blob; the counter in [`HistoryStats`] keeps the exact total while the
/// error list stays bounded.
const MAX_FINDING_ERRORS: usize = 64;

/// Everything the mapper needs from the caller.
#[derive(Debug, Clone)]
pub struct MappingConfig {
    /// Repository name (`owner/repo`).
    pub repo: String,
    /// Discovery source copied onto every candidate.
    pub repo_source: String,
    /// Discovery query copied onto every candidate.
    pub discovery_query: String,
    /// `history` or `head`.
    pub scope: String,
    /// Root used to relativise absolute paths and read YAML context. `None`
    /// leaves paths as Kingfisher reported them.
    pub repo_dir: Option<PathBuf>,
    /// Include globs (0.3.0 `include_paths`).
    pub include_paths: Vec<String>,
    /// Skip globs (0.3.0 `skip_paths`).
    pub skip_paths: Vec<String>,
    /// Include extensions without the leading dot required.
    pub include_extensions: Vec<String>,
    /// Skip extensions without the leading dot required.
    pub skip_extensions: Vec<String>,
    /// Whether `vendor/` and `node_modules/` are eligible.
    pub include_vendor: bool,
    /// Minimum confidence for the `LOW_CONFIDENCE` downgrade.
    pub min_confidence: f64,
    /// Synthetic canary keys.
    pub canary_keys: Vec<String>,
    /// HMAC pepper; `None` uses the 0.3.0 development pepper.
    pub pepper: Option<String>,
    /// Inclusive upper date bound (`YYYY-MM-DD...`); empty disables it.
    pub history_until: String,
}

impl Default for MappingConfig {
    fn default() -> Self {
        Self {
            repo: String::new(),
            repo_source: String::new(),
            discovery_query: String::new(),
            scope: "history".to_owned(),
            repo_dir: None,
            include_paths: Vec::new(),
            skip_paths: Vec::new(),
            include_extensions: Vec::new(),
            skip_extensions: Vec::new(),
            include_vendor: false,
            min_confidence: 0.0,
            canary_keys: Vec::new(),
            pepper: None,
            history_until: String::new(),
        }
    }
}

/// Result of mapping a document stream.
#[derive(Debug, Clone, Default)]
pub struct MappingOutcome {
    /// Deduplicated candidates sorted by `(path, line, -confidence)`.
    pub candidates: Vec<Candidate>,
    /// Raw/AI/skipped counters.
    pub stats: HistoryStats,
    /// Per-finding issues that did not fail the whole scan.
    pub errors: Vec<HistoryError>,
}

/// Map every complete document in `documents`.
pub fn map_documents(documents: &[Value], config: &MappingConfig) -> MappingOutcome {
    let fake_config = FakeFilterConfig::default();
    let canaries: HashSet<&str> = config.canary_keys.iter().map(String::as_str).collect();
    let mut best: Vec<Candidate> = Vec::new();
    let mut positions: HashMap<(String, String, u64, String), usize> = HashMap::new();
    let mut outcome = MappingOutcome::default();

    for document in documents {
        let Some(findings) = document.get("findings").and_then(Value::as_array) else {
            continue;
        };
        for item in findings {
            let Some(item) = item.as_object() else {
                continue;
            };
            outcome.stats.raw_findings += 1;
            let rule = item.get("rule").and_then(Value::as_object);
            let finding = item.get("finding").and_then(Value::as_object);
            let rule_text = rule_text(rule);
            if !is_ai_rule(&rule_text) {
                outcome.stats.skipped_findings += 1;
                continue;
            }
            let Some(finding) = finding else {
                outcome.stats.missing_secret += 1;
                push_finding_error(
                    &mut outcome,
                    HistoryError::MissingSecret {
                        path: String::new(),
                        line: 1,
                    },
                );
                continue;
            };
            let raw_key = extract_secret(finding);
            if raw_key.is_empty() {
                outcome.stats.missing_secret += 1;
                push_finding_error(
                    &mut outcome,
                    HistoryError::MissingSecret {
                        path: text(finding.get("path")),
                        line: positive_int(finding.get("line"), 1),
                    },
                );
                continue;
            }
            outcome.stats.ai_findings += 1;

            let path = relative_path(&text(finding.get("path")), config.repo_dir.as_deref());
            if !path_is_selected(&path, config) {
                outcome.stats.skipped_findings += 1;
                continue;
            }
            let line = positive_int(finding.get("line"), 1);
            let snippet = text(finding.get("snippet"));
            let (mut provider, mut key_type) = provider_for(&rule_text, &path);
            let mut match_reason = format!(
                "kingfisher:{}",
                rule_identifier(rule).unwrap_or_else(|| "unknown".to_owned())
            );
            if let Some((context_provider, context_key_type)) =
                yaml_context_provider(config.repo_dir.as_deref(), &path, line)
            {
                provider = context_provider;
                key_type = context_key_type;
                match_reason.push_str(":context_override");
            }

            let policy =
                classify_candidate(&raw_key, &path, &snippet, &snippet, &provider, &fake_config);
            let confidence = round3(
                (rule_confidence(finding.get("confidence")) - policy.confidence_penalty).max(0.0),
            );
            // Mirror 0.3.0: the downgrade happens after the penalty is applied.
            let mut policy = policy;
            policy.apply_min_confidence(confidence, config.min_confidence);

            let commit = item
                .get("git_metadata")
                .and_then(Value::as_object)
                .and_then(|metadata| metadata.get("commit"))
                .and_then(Value::as_object);
            let commit_id = commit.map_or_else(String::new, |value| text(value.get("id")));
            let commit_date = commit.map_or_else(String::new, |value| text(value.get("date")));
            if after_until(&commit_date, &config.history_until) {
                continue;
            }

            let candidate = Candidate {
                repo: config.repo.clone(),
                repo_source: config.repo_source.clone(),
                provider,
                key_type,
                fingerprint: akc_core::fingerprint(&raw_key, config.pepper.as_deref()),
                path: path.clone(),
                line,
                line_text: snippet,
                scope: config.scope.clone(),
                blob_oid: commit_id.clone(),
                confidence,
                status: policy.status.as_str().to_owned(),
                reasons: policy.reasons.clone(),
                match_reason,
                is_canary: canaries.contains(raw_key.as_str()),
                candidate_class: policy.candidate_class.as_str().to_owned(),
                key_verdict: policy.key_verdict.as_str().to_owned(),
                context_class: policy.context_class.as_str().to_owned(),
                context_flags: policy.context_flags.clone(),
                candidate_reasons: policy.reasons.clone(),
                filter_version: policy.filter_version.clone(),
                discovery_query: config.discovery_query.clone(),
                raw_key,
                ..Candidate::default()
            };
            let key = (
                candidate.raw_key.clone(),
                candidate.path.clone(),
                candidate.line,
                candidate.blob_oid.clone(),
            );
            match positions.get(&key) {
                Some(&index) => {
                    if candidate.confidence > best[index].confidence {
                        best[index] = candidate;
                    }
                }
                None => {
                    positions.insert(key, best.len());
                    best.push(candidate);
                }
            }
        }
    }

    redact(&mut best);
    best.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.line.cmp(&right.line))
            .then_with(|| {
                right
                    .confidence
                    .partial_cmp(&left.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    outcome.candidates = best;
    outcome
}

fn push_finding_error(outcome: &mut MappingOutcome, error: HistoryError) {
    if outcome.errors.len() < MAX_FINDING_ERRORS {
        outcome.errors.push(error);
    }
}

/// Whether a Kingfisher finding belongs to an AI provider rule.
pub fn is_ai_rule(text: &str) -> bool {
    for matched in ai_rule_pattern().find_iter(text) {
        // Python's pattern carries `(?<![nN])grok`; Rust's `regex` has no
        // lookbehind. The alternative is removed from the compiled pattern and
        // an occurrence of `grok` preceded by `n`/`N` is skipped here, which
        // reproduces the original semantics for every input.
        if matched.as_str().eq_ignore_ascii_case("grok") {
            if let Some(previous) = text[..matched.start()].chars().next_back() {
                if previous.eq_ignore_ascii_case(&'n') {
                    continue;
                }
            }
        }
        return true;
    }
    false
}

/// Extract the raw secret from a finding exactly like `kingfisher_scan.py`.
fn extract_secret(finding: &Map<String, Value>) -> String {
    let command = text(finding.get("validate_command"));
    if let Some(captures) = secret_from_command().captures(&command) {
        if let Some(secret) = captures.get(1) {
            return secret.as_str().to_owned();
        }
    }
    let snippet = text(finding.get("snippet"));
    let snippet = snippet
        .trim()
        .trim_matches(|character| matches!(character, '\'' | '"' | '`' | ',' | ';'));
    if snippet.chars().count() >= 16 && !snippet.chars().any(char::is_whitespace) {
        snippet.to_owned()
    } else {
        String::new()
    }
}

fn rule_text(rule: Option<&Map<String, Value>>) -> String {
    let Some(rule) = rule else {
        return String::new();
    };
    ["id", "name", "title", "description"]
        .iter()
        .map(|key| text(rule.get(*key)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn rule_identifier(rule: Option<&Map<String, Value>>) -> Option<String> {
    let rule = rule?;
    for key in ["id", "name"] {
        let value = text(rule.get(key));
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn positive_int(value: Option<&Value>, default: u64) -> u64 {
    let parsed = match value {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(number) if number > 0 => number as u64,
        _ => default,
    }
}

fn rule_confidence(value: Option<&Value>) -> f64 {
    let text = match value {
        Some(Value::String(text)) => text.to_lowercase(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string().to_lowercase(),
    };
    match text.as_str() {
        "high" => 0.9,
        "medium" => 0.7,
        "low" => 0.5,
        _ => 0.5,
    }
}

fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}

/// Whether a commit date is after an inclusive `--history-until` date.
fn after_until(commit_date: &str, until: &str) -> bool {
    if until.trim().is_empty() || commit_date.is_empty() {
        return false;
    }
    let observed: String = commit_date.chars().take(10).collect();
    let limit: String = until.chars().take(10).collect();
    let observed = chrono::NaiveDate::parse_from_str(&observed, "%Y-%m-%d");
    let limit = chrono::NaiveDate::parse_from_str(&limit, "%Y-%m-%d");
    match (observed, limit) {
        (Ok(observed), Ok(limit)) => observed > limit,
        // 0.3.0 ignores an unparseable date instead of failing the finding.
        _ => false,
    }
}

fn provider_for(rule_text: &str, path: &str) -> (String, String) {
    for (pattern, provider, key_type) in context_provider_map() {
        if pattern.is_match(path) {
            return ((*provider).to_owned(), (*key_type).to_owned());
        }
    }
    for (pattern, provider, key_type) in provider_map() {
        if pattern.is_match(rule_text) {
            return ((*provider).to_owned(), (*key_type).to_owned());
        }
    }
    ("ai_other".to_owned(), "api_key".to_owned())
}

/// The 0.3.0 YAML-section provider override (only readable on a checkout).
fn yaml_context_provider(
    repo_dir: Option<&Path>,
    path: &str,
    line: u64,
) -> Option<(String, String)> {
    let repo_dir = repo_dir?;
    if path.is_empty() || line == 0 {
        return None;
    }
    let bytes = std::fs::read(repo_dir.join(path)).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let start = line.clamp(1, lines.len() as u64) as usize;
    let end = start.saturating_sub(39);
    for index in (end..start).rev() {
        let Some(line) = lines.get(index) else {
            continue;
        };
        let Some(captures) = yaml_section().captures(line) else {
            continue;
        };
        let Some(name) = captures.get(2) else {
            continue;
        };
        return yaml_provider_map(name.as_str());
    }
    None
}

fn yaml_provider_map(name: &str) -> Option<(String, String)> {
    let provider = match name.to_lowercase().as_str() {
        "openai" => "openai",
        "anthropic" | "claude" => "anthropic",
        "stabilityai" | "stability" => "stability",
        "siliconflow" => "siliconflow",
        "deepseek" => "deepseek",
        "moonshot" | "kimi" => "moonshot",
        "zhipuai" | "zhipu" => "zhipu",
        "minimax" => "minimax",
        "dashscope" => "dashscope",
        "midjourney" => "midjourney",
        "hunyuan" => "hunyuan",
        "baichuan" => "baichuan",
        "stepfun" => "stepfun",
        "openrouter" => "openrouter",
        _ => return None,
    };
    Some((provider.to_owned(), "api_key".to_owned()))
}

fn path_is_selected(path: &str, config: &MappingConfig) -> bool {
    if !config.include_paths.is_empty()
        && !config
            .include_paths
            .iter()
            .any(|pattern| fnmatch(pattern, path))
    {
        return false;
    }
    if config
        .skip_paths
        .iter()
        .any(|pattern| fnmatch(pattern, path))
    {
        return false;
    }
    if !config.include_vendor && vendor_pattern().is_match(path) {
        return false;
    }
    let extension = Path::new(path)
        .extension()
        .map(|value| value.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let included: HashSet<String> = config
        .include_extensions
        .iter()
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_start_matches('.').to_lowercase())
        .collect();
    let skipped: HashSet<String> = config
        .skip_extensions
        .iter()
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_start_matches('.').to_lowercase())
        .collect();
    if !included.is_empty() && !included.contains(&extension) {
        return false;
    }
    if skipped.contains(&extension) {
        return false;
    }
    true
}

/// Relativise a Kingfisher path against the scanned repository.
///
/// Mirrors `_relative_path`: an absolute path inside the repository becomes
/// repository-relative, an absolute path outside it becomes a basename (0.3.0
/// did the same once `os.path.relpath` produced `..`), and a remote URL target
/// leaves the path in POSIX form.
pub fn relative_path(value: &str, repo_dir: Option<&Path>) -> String {
    let path = value.trim();
    if path.is_empty() {
        return String::new();
    }
    let Some(repo_dir) = repo_dir else {
        return normalize_slashes(path);
    };
    let repo_text = repo_dir.to_string_lossy();
    if repo_text.contains("://") || repo_text.starts_with("git@") {
        return normalize_slashes(path);
    }
    let candidate = Path::new(path);
    if !candidate.is_absolute() {
        return normalize_slashes(path);
    }
    if let Ok(relative) = candidate.strip_prefix(repo_dir) {
        let text = normalize_slashes(&relative.to_string_lossy());
        return if text.is_empty() {
            file_name(candidate)
        } else {
            text
        };
    }
    match relative_components(repo_dir, candidate) {
        Some(relative) if relative != ".." && !relative.starts_with("../") => relative,
        _ => file_name(candidate),
    }
}

fn relative_components(repo_dir: &Path, candidate: &Path) -> Option<String> {
    let repository = path_components(repo_dir);
    let target = path_components(candidate);
    if repository.is_empty() || target.is_empty() {
        return None;
    }
    let same = |left: &str, right: &str| {
        if cfg!(windows) {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let mut common = 0;
    while common < repository.len()
        && common < target.len()
        && same(&repository[common], &target[common])
    {
        common += 1;
    }
    if common == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..repository.len() {
        parts.push("..".to_owned());
    }
    parts.extend(target[common..].iter().cloned());
    if parts.is_empty() {
        return Some(file_name(candidate));
    }
    Some(parts.join("/"))
}

fn path_components(path: &Path) -> Vec<String> {
    path.to_string_lossy()
        .replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .map(str::to_owned)
        .collect()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| normalize_slashes(&path.to_string_lossy()))
}

fn normalize_slashes(value: &str) -> String {
    let mut normalized = value.replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_owned();
    }
    normalized
}

/// Python's `fnmatch.fnmatch` restricted to the 0.3.0 usage (both sides
/// lowercased): `*` crosses `/`, `?` is one character and `[...]` is a class.
fn fnmatch(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let text: Vec<char> = text.to_lowercase().chars().collect();
    let mut memo: HashMap<(usize, usize), bool> = HashMap::new();
    fn matches(
        pattern: &[char],
        text: &[char],
        pattern_index: usize,
        text_index: usize,
        memo: &mut HashMap<(usize, usize), bool>,
    ) -> bool {
        if let Some(cached) = memo.get(&(pattern_index, text_index)) {
            return *cached;
        }
        let result = if pattern_index == pattern.len() {
            text_index == text.len()
        } else {
            match pattern[pattern_index] {
                '*' => {
                    let mut result = false;
                    let mut next = text_index;
                    loop {
                        if matches(pattern, text, pattern_index + 1, next, memo) {
                            result = true;
                            break;
                        }
                        if next >= text.len() {
                            break;
                        }
                        next += 1;
                    }
                    result
                }
                '?' => {
                    text_index < text.len()
                        && matches(pattern, text, pattern_index + 1, text_index + 1, memo)
                }
                '[' => match character_class(pattern, pattern_index, text.get(text_index).copied())
                {
                    Some((matched, end)) => {
                        matched
                            && text_index < text.len()
                            && matches(pattern, text, end + 1, text_index + 1, memo)
                    }
                    None => {
                        text_index < text.len()
                            && text[text_index] == '['
                            && matches(pattern, text, pattern_index + 1, text_index + 1, memo)
                    }
                },
                literal => {
                    text_index < text.len()
                        && text[text_index] == literal
                        && matches(pattern, text, pattern_index + 1, text_index + 1, memo)
                }
            }
        };
        memo.insert((pattern_index, text_index), result);
        result
    }
    matches(&pattern, &text, 0, 0, &mut memo)
}

/// Match one `[...]` class starting at `start`; returns `(matched, closing)`.
fn character_class(
    pattern: &[char],
    start: usize,
    character: Option<char>,
) -> Option<(bool, usize)> {
    let mut index = start + 1;
    let mut negated = false;
    if matches!(pattern.get(index), Some('!') | Some('^')) {
        negated = true;
        index += 1;
    }
    let class_start = index;
    let mut closing = None;
    while index < pattern.len() {
        if pattern[index] == ']' && index > class_start {
            closing = Some(index);
            break;
        }
        index += 1;
    }
    let closing = closing?;
    let Some(character) = character else {
        return Some((false, closing));
    };
    let class = &pattern[class_start..closing];
    let mut matched = false;
    let mut cursor = 0;
    while cursor < class.len() {
        if cursor + 2 < class.len() && class[cursor + 1] == '-' {
            if class[cursor] <= character && character <= class[cursor + 2] {
                matched = true;
            }
            cursor += 3;
        } else {
            if class[cursor] == character {
                matched = true;
            }
            cursor += 1;
        }
    }
    Some((matched != negated, closing))
}

fn redact(candidates: &mut [Candidate]) {
    let mut keys: Vec<String> = candidates
        .iter()
        .map(|candidate| candidate.raw_key.clone())
        .filter(|key| !key.is_empty())
        .collect();
    keys.sort_by(|left, right| {
        right
            .chars()
            .count()
            .cmp(&left.chars().count())
            .then_with(|| left.cmp(right))
    });
    keys.dedup();
    for candidate in candidates.iter_mut() {
        let mut line = candidate.line_text.clone();
        for key in &keys {
            if line.contains(key.as_str()) {
                line = line.replace(key.as_str(), &mask_key(key));
            }
        }
        candidate.redacted_line_text = line;
    }
}

fn ai_rule_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)(?:openai|anthropic|claude|gemini|deepseek|kimi|moonshot|mistral|cohere|",
            r"togetherai|together-ai|groq|perplexity|fireworks|huggingface|replicate|",
            r"openrouter|xai|grok|cerebras|minimax|stability|voyage|elevenlabs|ai21|",
            r"jina|fal|bfl|runway|luma|ideogram|recraft|sambanova|deepinfra|novita|",
            r"hyperbolic|nebius|dashscope|qwen|siliconflow|zhipu|glm|volcengine|",
            r"volces|doubao|baichuan|stepfun|sensenova|hunyuan|qianfan|ernie|zai|z\.ai)"
        ))
        .expect("the AI rule pattern is a compile-time constant")
    })
}

fn secret_from_command() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r#"['"]([^'"]+)['"]\s*$"#)
            .expect("the validate_command pattern is a compile-time constant")
    })
}

fn vendor_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)(^|/)(vendor|node_modules)(/|$)")
            .expect("the vendor pattern is a compile-time constant")
    })
}

fn yaml_section() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^(\s{0,4})([A-Za-z][A-Za-z0-9_-]*)\s*:")
            .expect("the YAML section pattern is a compile-time constant")
    })
}

fn provider_map() -> &'static [(Regex, &'static str, &'static str)] {
    static MAP: OnceLock<Vec<(Regex, &'static str, &'static str)>> = OnceLock::new();
    MAP.get_or_init(|| {
        compile_table(&[
            (r"azure.*openai|openai.*azure", "azure_openai", "api_key"),
            (r"anthropic|claude", "anthropic", "api_key"),
            (r"kimi|moonshot", "moonshot", "api_key"),
            (r"deepseek", "deepseek", "api_key"),
            (r"mistral", "mistral", "api_key"),
            (r"cohere", "cohere", "api_key"),
            (
                r"togetherai|together-ai|together\.ai",
                "together",
                "api_key",
            ),
            (r"groq", "groq", "api_key"),
            (r"perplexity", "perplexity", "api_key"),
            (r"fireworks", "fireworks", "api_key"),
            (r"huggingface", "huggingface", "access_token"),
            (r"replicate", "replicate", "api_token"),
            (r"openrouter", "openrouter", "api_key"),
            (r"xai|grok", "xai", "api_key"),
            (r"cerebras", "cerebras", "api_key"),
            (r"minimax", "minimax", "api_key"),
            (r"stability", "stability", "api_key"),
            (r"voyage", "voyage", "api_key"),
            (r"elevenlabs", "elevenlabs", "api_key"),
            (r"fal", "fal", "api_key"),
            (r"zai|z\.ai", "zai", "api_key"),
            (r"gemini|google", "google_ai", "api_key"),
            (r"openai", "openai", "api_key"),
        ])
    })
}

fn context_provider_map() -> &'static [(Regex, &'static str, &'static str)] {
    static MAP: OnceLock<Vec<(Regex, &'static str, &'static str)>> = OnceLock::new();
    MAP.get_or_init(|| {
        compile_table(&[
            (r"mineru", "mineru", "api_key"),
            (r"siliconflow", "siliconflow", "api_key"),
            (r"deepseek", "deepseek", "api_key"),
            (r"moonshot|kimi", "moonshot", "api_key"),
            (r"zhipu|bigmodel|chatglm", "zhipu", "api_key"),
            (r"dashscope|qwen|bailian", "dashscope", "api_key"),
            (r"volcengine|volces|doubao", "volcengine", "api_key"),
            (r"baichuan", "baichuan", "api_key"),
            (r"minimax", "minimax", "api_key"),
            (r"fal", "fal", "api_key"),
            (r"zai|z\.ai", "zai", "api_key"),
            (r"stepfun", "stepfun", "api_key"),
            (r"hunyuan", "hunyuan", "api_key"),
            (r"qianfan|ernie", "baidu_qianfan", "api_key"),
            (r"openrouter", "openrouter", "api_key"),
            (r"together", "together", "api_key"),
            (r"groq", "groq", "api_key"),
            (r"perplexity", "perplexity", "api_key"),
            (r"fireworks", "fireworks", "api_key"),
            (r"huggingface", "huggingface", "access_token"),
            (r"replicate", "replicate", "api_token"),
            (r"cohere", "cohere", "api_key"),
            (r"mistral", "mistral", "api_key"),
            (r"anthropic|claude", "anthropic", "api_key"),
            (r"openai|gpt", "openai", "api_key"),
            (r"gemini|google", "google_ai", "api_key"),
        ])
    })
}

fn compile_table(
    entries: &[(&str, &'static str, &'static str)],
) -> Vec<(Regex, &'static str, &'static str)> {
    entries
        .iter()
        .map(|(pattern, provider, key_type)| {
            let compiled = Regex::new(&format!("(?i){pattern}"))
                .expect("provider patterns are compile-time constants");
            (compiled, *provider, *key_type)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_rule_filter_matches_the_python_pattern() {
        assert!(is_ai_rule("OpenAI API Key"));
        assert!(is_ai_rule("Anthropic API Key"));
        assert!(is_ai_rule("DeepSeek API key"));
        assert!(is_ai_rule("grok token"));
        assert!(!is_ai_rule("ngrok authtoken"));
        assert!(is_ai_rule("ngrok openai proxy"));
        assert!(!is_ai_rule("PostgreSQL Connection String"));
    }

    #[test]
    fn secret_extraction_prefers_the_last_quoted_token() {
        let finding = serde_json::json!({
            "validate_command": "printf '%s' 'sk-test-1234567890'",
            "snippet": "KEY=sk-test-1234567890"
        });
        let object = finding.as_object().expect("object");
        assert_eq!(extract_secret(object), "sk-test-1234567890");

        let fallback = serde_json::json!({
            "snippet": "'sk-fallback-1234567890',"
        });
        assert_eq!(
            extract_secret(fallback.as_object().expect("object")),
            "sk-fallback-1234567890"
        );

        let short = serde_json::json!({"snippet": "too-short"});
        assert!(extract_secret(short.as_object().expect("object")).is_empty());
        let spaced = serde_json::json!({"snippet": "not a single token value"});
        assert!(extract_secret(spaced.as_object().expect("object")).is_empty());
    }

    #[test]
    fn relative_paths_are_repository_relative() {
        let (root, inside, outside) = if cfg!(windows) {
            (
                Path::new("C:\\cache\\history\\repo-abc"),
                "C:\\cache\\history\\repo-abc\\config\\settings.env",
                "D:\\elsewhere\\secret.env",
            )
        } else {
            (
                Path::new("/cache/history/repo-abc"),
                "/cache/history/repo-abc/config/settings.env",
                "/elsewhere/secret.env",
            )
        };
        assert_eq!(relative_path(inside, Some(root)), "config/settings.env");
        assert_eq!(relative_path(outside, Some(root)), "secret.env");
        assert_eq!(
            relative_path("config/settings.env", Some(root)),
            "config/settings.env"
        );
        assert_eq!(
            relative_path(
                "https://host/owner/repo.git",
                Some(Path::new("https://remote"))
            ),
            "https://host/owner/repo.git"
        );
    }

    #[test]
    fn fnmatch_implements_python_semantics() {
        assert!(fnmatch("vendor/**", "vendor/pkg/file.go"));
        assert!(fnmatch("*.env", "config/settings.env"));
        assert!(fnmatch("config/*", "config/settings.env"));
        assert!(!fnmatch("config/*", "deploy/legacy.env"));
        assert!(fnmatch("src/f?le.go", "src/file.go"));
        assert!(fnmatch("*.[jt]s", "app/index.ts"));
        assert!(!fnmatch("*.[jt]s", "app/index.py"));
        assert!(fnmatch("[!a]bc", "xbc"));
        assert!(!fnmatch("[!a]bc", "abc"));
    }

    #[test]
    fn path_selection_replicates_the_030_filters() {
        let mut config = MappingConfig::default();
        assert!(path_is_selected("config/settings.env", &config));
        assert!(!path_is_selected("vendor/pkg/file.go", &config));
        config.include_extensions = vec![".env".to_owned()];
        assert!(path_is_selected("deploy/legacy.env", &config));
        assert!(!path_is_selected("src/main.rs", &config));
        config.include_extensions.clear();
        config.skip_extensions = vec!["lock".to_owned()];
        assert!(!path_is_selected("Cargo.lock", &config));
        config.include_paths = vec!["config/*".to_owned()];
        assert!(path_is_selected("config/settings.env", &config));
        assert!(!path_is_selected("deploy/legacy.env", &config));
    }

    #[test]
    fn provider_mapping_prefers_path_context() {
        let (provider, key_type) = provider_for("OpenAI API Key", "config/settings.env");
        assert_eq!(
            (provider.as_str(), key_type.as_str()),
            ("openai", "api_key")
        );
        let (provider, _) = provider_for("Unknown", "config/deepseek.env");
        assert_eq!(provider, "deepseek");
        let (provider, _) = provider_for("Anthropic API Key", "config/settings.env");
        assert_eq!(provider, "anthropic");
        let (provider, key_type) = provider_for("Unknown", "config/settings.env");
        assert_eq!(
            (provider.as_str(), key_type.as_str()),
            ("ai_other", "api_key")
        );
    }

    #[test]
    fn history_until_filters_only_later_dates() {
        assert!(after_until("2026-01-06T00:00:00Z", "2026-01-05"));
        assert!(!after_until("2026-01-05T23:59:00Z", "2026-01-05"));
        assert!(!after_until("not-a-date", "2026-01-05"));
        assert!(!after_until("2026-01-06T00:00:00Z", ""));
    }
}
