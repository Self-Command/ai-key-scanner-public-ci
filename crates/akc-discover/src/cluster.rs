//! Query-intent clustering for the v3 scheduler.

use crate::query::HARD_PROVIDERS;

/// One query's normalized scheduling identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryCluster {
    /// Stable cluster key.
    pub key: String,
    /// Canonical provider or a term fallback.
    pub provider: String,
    /// Intent family.
    pub intent: &'static str,
}

const INTENT_WORDS: &[(&str, &[&str])] = &[
    ("relay", &["中转", "代理", "proxy", "relay", "gateway"]),
    (
        "config",
        &[
            "env", ".env", "config", "base_url", "base url", "接口", "配置",
        ],
    ),
    (
        "credential",
        &[
            "api key",
            "api_key",
            "apikey",
            "access key",
            "secret key",
            "token",
            "密钥",
            "key",
        ],
    ),
    (
        "deployment",
        &["项目", "应用", "部署", "助手", "平台", "agent", "mcp"],
    ),
    ("quota", &["额度", "余额"]),
];

const PROVIDER_ALIASES: &[(&str, &str)] = &[
    ("通义千问", "qwen"),
    ("qwen", "qwen"),
    ("anthropic", "anthropic"),
    ("claude", "anthropic"),
    ("deepseek", "deepseek"),
    ("kimi", "moonshot"),
    ("moonshot", "moonshot"),
    ("zhipu", "zhipu"),
    ("智谱", "zhipu"),
    ("glm", "zhipu"),
    ("zai", "zhipu"),
    ("z.ai", "zhipu"),
    ("gemini", "gemini"),
    ("google", "gemini"),
    ("siliconflow", "siliconflow"),
    ("硅基流动", "siliconflow"),
    ("openrouter", "openrouter"),
    ("groq", "groq"),
    ("xai", "xai"),
    ("grok", "xai"),
    ("mistral", "mistral"),
    ("cohere", "cohere"),
    ("together", "together"),
    ("fireworks", "fireworks"),
    ("huggingface", "huggingface"),
    ("replicate", "replicate"),
    ("perplexity", "perplexity"),
    ("cerebras", "cerebras"),
    ("elevenlabs", "elevenlabs"),
    ("minimax", "minimax"),
    ("stability", "stability"),
    ("voyage", "voyage"),
    ("fal", "fal"),
    ("mineru", "mineru"),
    ("volcengine", "volcengine"),
    ("doubao", "volcengine"),
    ("豆包", "volcengine"),
    ("hunyuan", "hunyuan"),
    ("混元", "hunyuan"),
    ("dashscope", "dashscope"),
    ("bailian", "dashscope"),
    ("百炼", "dashscope"),
    ("openai", "openai"),
];

/// Normalize query text without losing word boundaries.
#[must_use]
pub fn normalize_query_text(query: &str) -> String {
    let lowered = query.trim().to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut space = false;
    for ch in lowered.chars() {
        if ch.is_alphanumeric() || matches!(ch, '\u{4e00}'..='\u{9fff}') {
            if space && !out.is_empty() {
                out.push(' ');
            }
            out.push(ch);
            space = false;
        } else if ch.is_whitespace() || matches!(ch, '_' | '.' | '-' | '/' | '\\' | ':' | '|') {
            space = true;
        } else {
            space = true;
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Return the normalized intent family for one query.
#[must_use]
pub fn query_intent(query: &str) -> &'static str {
    let raw = query.to_lowercase();
    if raw.contains("://")
        || raw.starts_with("api.")
        || raw.starts_with("open.")
        || raw.starts_with("www.")
    {
        return "host";
    }
    let text = normalize_query_text(query);
    for (intent, words) in INTENT_WORDS {
        if words.iter().any(|word| text.contains(word)) {
            return intent;
        }
    }
    "general"
}

fn canonical_provider(query: &str) -> Option<&'static str> {
    let text = normalize_query_text(query);
    let mut aliases: Vec<(&str, &str)> = PROVIDER_ALIASES.to_vec();
    for provider in HARD_PROVIDERS {
        aliases.push((provider, provider));
    }
    aliases.sort_by_key(|(alias, _)| std::cmp::Reverse(alias.chars().count()));
    aliases.into_iter().find_map(|(alias, canonical)| {
        let alias = normalize_query_text(alias);
        (alias == text
            || text == format!("{alias} api")
            || text.starts_with(&format!("{alias} "))
            || text.ends_with(&format!(" {alias}")))
        .then_some(canonical)
    })
}

fn fallback_term(query: &str, intent: &str) -> String {
    let mut text = normalize_query_text(query);
    for (_, words) in INTENT_WORDS {
        for word in *words {
            text = text.replace(word, " ");
        }
    }
    let compact = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        format!("{intent}:{text}")
    } else {
        compact
    }
}

/// Describe one query's cluster identity.
#[must_use]
pub fn describe(query: &str) -> QueryCluster {
    let intent = query_intent(query);
    if let Some(provider) = canonical_provider(query) {
        QueryCluster {
            key: format!("p:{provider}|i:{intent}"),
            provider: provider.to_owned(),
            intent,
        }
    } else {
        let term = fallback_term(query, intent);
        QueryCluster {
            key: format!("t:{term}|i:{intent}"),
            provider: term,
            intent,
        }
    }
}

/// Stable FNV-1a hash used for deterministic tie-breaking.
#[must_use]
pub fn stable_hash(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
