//! Deterministic filter ports used by `candidate-policy-v5`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

fn entropy(value: &str) -> f64 {
    if value.is_empty() {
        return 0.0;
    }
    let mut counts: HashMap<char, usize> = HashMap::new();
    for character in value.chars() {
        *counts.entry(character).or_insert(0) += 1;
    }
    let length = value.chars().count() as f64;
    -counts
        .values()
        .map(|count| {
            let probability = *count as f64 / length;
            probability * probability.log2()
        })
        .sum::<f64>()
}

fn regex(pattern: &'static str) -> Regex {
    static CACHE: LazyLock<std::sync::Mutex<HashMap<&'static str, Regex>>> =
        LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(regex) = cache.get(pattern) {
        return regex.clone();
    }
    let regex = Regex::new(pattern).expect("static filter-port regex");
    cache.insert(pattern, regex.clone());
    regex
}

fn fullmatch(pattern: &'static str, value: &str) -> bool {
    regex(pattern).is_match(value)
}

// ---------------------------------------------------------------------------
// Prowl
// ---------------------------------------------------------------------------

const EXAMPLE_VALUES: &[&str] = &[
    "akiaiosfodnn7example",
    "wjalrxutnfemi/k7mdeng/bpxrficyexamplekey",
    "sk_test_public_ci_placeholder",
    "rk_test_public_ci_placeholder",
    "1234567890abcdef1234567890abcdef",
    "00000000-0000-0000-0000-000000000000",
];

const PLACEHOLDER_SUBSTR: &[&str] = &[
    "example",
    "your_",
    "your-",
    "changeme",
    "change_me",
    "change_this",
    "change-this",
    "changethis",
    "placeholder",
    "dummy",
    "redacted",
    "<",
    ">",
    "xxxx",
    "myapikey",
    "secret_here",
    "lorem",
    "${",
    "{{",
    "os.environ",
    "process.env",
    "getenv",
    "user:password",
    ":password@",
    "/dbname",
    "user:pass@",
    ":pass@",
    ":pw@",
    "test_password",
    "test_user",
    "fakeurl",
    "dani:pass",
];

const PLACEHOLDER_SUBSTR_WEAK: &[&str] = &["insert", "replace", "fake", "sample", "todo", "fixme"];

const PLACEHOLDER_TOKENS: &[&str] = &[
    "here",
    "aqui",
    "aquí",
    "sini",
    "disini",
    "disama",
    "buraya",
    "burada",
    "hier",
    "ici",
    "yourkey",
    "yourapikey",
    "yourtoken",
    "yoursecret",
    "mykey",
    "myapikey",
    "mytoken",
    "mysecret",
    "changethis",
    "replaceme",
];

fn weak_placeholder_token(value: &str) -> bool {
    if entropy(value) >= 4.2 {
        return false;
    }
    let lowered = value.to_ascii_lowercase();
    PLACEHOLDER_SUBSTR_WEAK
        .iter()
        .any(|word| lowered.contains(word))
}

fn is_template_placeholder(value: &str) -> bool {
    fullmatch(
        r"(?s)^\s*(?:\$\{[^}]*\}|\$\([^)]*\)|\$[A-Za-z_][A-Za-z0-9_]*|\{\{.*?\}\}|%\([^)]*\)[a-z]|<[^>]*>|__[A-Za-z0-9]+__)\s*$",
        value,
    )
}

fn placeholder_run_dominates(value: &str) -> bool {
    let matches: Vec<&str> = regex(r"0{6,}|1234567|abcdef0123|deadbeef")
        .find_iter(value)
        .map(|found| found.as_str())
        .collect();
    if matches.is_empty() {
        return false;
    }
    if value.chars().count() <= 16 {
        return true;
    }
    let covered: usize = matches.iter().map(|found| found.chars().count()).sum();
    covered * 2 >= value.chars().count()
}

fn is_example_or_placeholder(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    if EXAMPLE_VALUES.iter().any(|example| *example == lowered) {
        return true;
    }
    if PLACEHOLDER_SUBSTR.iter().any(|part| lowered.contains(part)) {
        return true;
    }
    if weak_placeholder_token(value) {
        return true;
    }
    if regex(r"x{4,}|X{4,}|\*{4,}").is_match(value) {
        return true;
    }
    if is_template_placeholder(value) {
        return true;
    }
    placeholder_run_dominates(&lowered)
}

fn looks_random_segment(segment: &str) -> bool {
    let has_upper = segment
        .chars()
        .any(|character| character.is_ascii_uppercase());
    let has_lower = segment
        .chars()
        .any(|character| character.is_ascii_lowercase());
    let has_digit = segment.chars().any(|character| character.is_ascii_digit());
    if has_upper && has_lower {
        return true;
    }
    segment.chars().count() >= 16 && (has_upper || has_lower) && has_digit
}

fn placeholder_ramp_tail(value: &str) -> bool {
    let lowered = value.to_ascii_lowercase();
    if !regex(
        r"(?:0000+|1111+|2222+|3333+|4444+|5555+|6666+|7777+|8888+|9999+|0123|1234|2345|3456|4567|5678|6789|7890|abcd|bcde|cdef|defg|efgh|fghi|ghij|hijk|wxyz|vwxy|uvwx)$",
    )
    .is_match(&lowered)
    {
        return false;
    }
    if value.chars().count() > 16 && !regex(r"[A-Za-z0-9][^A-Za-z0-9][A-Za-z0-9]").is_match(value) {
        return false;
    }
    split_non_alnum(value)
        .into_iter()
        .all(|part| !looks_random_segment(part))
}

fn split_non_alnum(value: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0usize;
    for (index, character) in value.char_indices() {
        if !character.is_ascii_alphanumeric() {
            if start < index {
                result.push(&value[start..index]);
            }
            start = index + character.len_utf8();
        }
    }
    if start < value.len() {
        result.push(&value[start..]);
    }
    result
}

fn is_placeholder_api_key(value: &str) -> bool {
    if is_example_or_placeholder(value) {
        return true;
    }
    if regex(r"(?:HERE|YOUR)$").is_match(value) {
        return true;
    }
    let lowered = value.to_ascii_lowercase();
    if split_non_alnum(&lowered)
        .into_iter()
        .any(|token| PLACEHOLDER_TOKENS.contains(&token))
    {
        return true;
    }
    placeholder_ramp_tail(value)
}

// ---------------------------------------------------------------------------
// DarkForest
// ---------------------------------------------------------------------------

const DARKFOREST_BAD: &[&str] = &[
    "your",
    "xxx",
    "example",
    "placeholder",
    "replace",
    "here",
    "fake",
    "dummy",
    "changeme",
    "insert",
    "sample",
    "sk-xxxx",
    "sk-0000",
    "sk-1111",
    "sk-aaaa",
    "sk-bbbb",
    "change_me",
    "change-me",
    "change me",
    "coloque",
    "sua_chave",
    "sua-chave",
    "aqui",
    "not-a-real",
    "not_real",
    "notreal",
    "not-real",
    "master-key",
    "master_key",
    "masterkey",
    "test-key",
    "test_key",
    "testkey",
    "-test-",
    "_test_",
    "test-deepseek",
    "deepseek-test",
    "deepseek_test",
    "not-secure",
    "not_secure",
    "your_",
    "your-",
    "_your",
    "-your",
    "literal",
    "malformed",
    "provider-key",
    "provider_key",
    "por-prompt",
    "invalid",
    "default-key",
    "linehei",
    "fontsiz",
    "colors-",
    "sensiti",
    "interna",
    "none-",
    "nano-",
    "ckpt",
];

fn darkforest_body(key: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "sk-proj-",
        "sk-ant-",
        "sk-svcacct-",
        "sk-admin-",
        "sk-ws-",
        "sk-api-",
        "sk-kimi-",
        "sk-sp-",
        "sk-cp-",
        "sk-or-v1-",
        "sk-",
        "tp-",
        "gsk_",
        "r8_",
        "hf_",
        "nvapi-",
        "xai-",
        "ms-",
        "AIza",
        "fw_",
        "pplx-",
        "jina_",
        "pa-",
    ];
    PREFIXES
        .iter()
        .find_map(|prefix| key.strip_prefix(prefix))
        .unwrap_or(key)
}

fn darkforest_too_long(key: &str) -> bool {
    let length = key.chars().count();
    if key.starts_with("eyJ") {
        length > 250
    } else if key.starts_with("sk-ant-api03-") || key.starts_with("sk-ant-oat01-") {
        length > 150
    } else if key.starts_with("sk-proj-")
        || key.starts_with("sk-svcacct-")
        || key.starts_with("sk-admin-")
    {
        length > 250
    } else if key.starts_with("AQ.Ab") {
        length > 200
    } else if key.starts_with("xai-") || key.starts_with("nvapi-") {
        length > 120
    } else if key.starts_with("sk-api-") {
        length > 180
    } else if key.starts_with("bce-v3/") {
        length > 110
    } else if key.starts_with("sk-or-v1-") {
        length > 120
    } else {
        length > 80
    }
}

fn darkforest_bad_key(key: &str) -> bool {
    if key.is_empty() || darkforest_too_long(key) {
        return true;
    }
    let lowered = key.to_ascii_lowercase();
    if DARKFOREST_BAD
        .iter()
        .any(|pattern| lowered.contains(pattern))
    {
        return true;
    }
    let body = darkforest_body(key);
    if !body.is_empty()
        && (body.chars().all(|character| character.is_ascii_digit())
            || body.chars().collect::<HashSet<_>>().len() < 4)
    {
        return true;
    }
    if body.chars().count() >= 6 {
        let sequences = [
            "0123456789",
            "abcdefghijklmnopqrstuvwxyz",
            "zyxwvutsrqponmlkjihgfedcba",
        ];
        if sequences.iter().any(|sequence| {
            sequence.as_bytes().windows(6).any(|window| {
                body.as_bytes()
                    .windows(6)
                    .any(|candidate| candidate == window)
            })
        }) {
            return true;
        }
    }
    if body == body.to_ascii_lowercase()
        && regex(r"(?s)^[a-z0-9]+(?:[-_][a-z0-9]+)+$").is_match(body)
    {
        let words: Vec<&str> = body.split(['-', '_']).collect();
        if words
            .iter()
            .filter(|word| {
                word.chars().count() >= 3 && word.chars().all(|c| c.is_ascii_alphabetic())
            })
            .count()
            >= 3
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Coff0xc
// ---------------------------------------------------------------------------

const COFF0XC_TEST: &[&str] = &[
    "test",
    "demo",
    "example",
    "sample",
    "fake",
    "dummy",
    "placeholder",
    "xxx",
    "your_",
    "your-",
    "<your",
    "{your",
    "abcdef",
    "123456",
    "insert",
    "replace",
    "xxxxxx",
    "aaaaaa",
    "dev_",
    "dev-",
    "staging",
    "sandbox",
    "tutorial",
    "workshop",
    "playground",
    "temp_",
    "tmp_",
    "mock_",
    "stub_",
    "changeme",
    "fixme",
    "todo",
    "secret",
    "password",
    "credential",
    "redacted",
    "hidden",
    "masked",
    "obfuscated",
    "censored",
    "null",
    "none",
    "undefined",
    "empty",
    "blank",
    "default",
    "template",
    "boilerplate",
    "skeleton",
    "api_key_here",
    "your_api_key",
    "enter_key",
    "put_key",
    "add_your",
    "fill_in",
    "replace_with",
    "insert_your",
];

const COFF0XC_FAKE: &[&str] = &[
    "your_api_key",
    "your-api-key",
    "api_key_here",
    "insert_key",
    "replace_me",
    "placeholder",
    "xxxxxxxx",
    "yyyyyyyy",
    "12345678",
    "abcdefgh",
    "test1234",
    "demo1234",
    "sample12",
];

fn coff0xc_body(key: &str) -> &str {
    const PREFIXES: &[&str] = &[
        "sk-proj-",
        "sk-svcacct-",
        "sk-ant-api03-",
        "sk-ant-",
        "sk-or-v1-",
        "sk-",
        "AIza",
        "hf_",
        "gsk_",
        "xai-",
        "llama-",
        "moonshot-",
    ];
    PREFIXES
        .iter()
        .find_map(|prefix| key.strip_prefix(prefix))
        .unwrap_or(key)
}

fn coff0xc_test_key(key: &str) -> bool {
    let lowered = key.to_ascii_lowercase();
    COFF0XC_TEST.iter().any(|pattern| lowered.contains(pattern))
}

fn has_sequential_chars(value: &str, min_len: usize) -> bool {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < min_len {
        return false;
    }
    let mut count = 1usize;
    for pair in chars.windows(2) {
        if (pair[0] as i32 - pair[1] as i32).unsigned_abs() == 1 {
            count += 1;
            if count >= min_len {
                return true;
            }
        } else {
            count = 1;
        }
    }
    false
}

fn coff0xc_should_drop(key: &str) -> bool {
    if coff0xc_test_key(key) {
        return true;
    }
    let body = coff0xc_body(key);
    if entropy(body) < 3.8 || body.chars().collect::<HashSet<_>>().len() < 5 {
        return true;
    }
    let lowered = key.to_ascii_lowercase();
    if COFF0XC_FAKE.iter().any(|marker| lowered.contains(marker)) {
        return true;
    }
    has_sequential_chars(body, 6)
}

// ---------------------------------------------------------------------------
// APIRadar key-shape checks
// ---------------------------------------------------------------------------

fn apir_body(key: &str) -> &str {
    regex(
        r"^(?:sk-(?:proj|svcacct|admin|ant-api03|ant|or-v1)-|sk-|AIza|hf_|gsk_|xai-|r8_|fw_|pplx-|nvapi-|AKIA|ASIA)",
    )
    .find(key)
    .map_or(key, |found| &key[found.end()..])
}

fn apir_keyboard_sequence(key: &str) -> bool {
    let body = apir_body(key).to_ascii_lowercase();
    ["qwertyuiop", "asdfghjkl", "zxcvbnm"]
        .iter()
        .any(|sequence| body.contains(sequence))
}

fn apir_human_readable(key: &str) -> bool {
    let body = apir_body(key);
    if body.is_empty() || !body.chars().any(|character| character.is_ascii_digit()) {
        return false;
    }
    if regex(r"[A-Z][a-z]").find_iter(body).count() < 4 {
        return false;
    }
    let segments: Vec<&str> = regex(r"[A-Za-z0-9]+")
        .find_iter(body)
        .map(|found| found.as_str())
        .collect();
    !segments.is_empty() && segments.iter().map(|s| s.len()).max().unwrap_or(0) <= 15
}

fn apir_phrase_like(key: &str) -> bool {
    let body = apir_body(key);
    if body.is_empty() || entropy(body) >= 4.6 {
        return false;
    }
    let runs: Vec<&str> = regex(r"[A-Za-z]{4,}")
        .find_iter(body)
        .map(|found| found.as_str())
        .collect();
    if runs.len() >= 2 {
        let total: usize = runs.iter().map(|run| run.len()).sum();
        if total >= 10 && runs.iter().map(|run| run.len()).max().unwrap_or(0) >= 6 {
            return true;
        }
    }
    runs.len() == 1 && (12..=18).contains(&runs[0].len()) && key.chars().count() <= 30
}

// ---------------------------------------------------------------------------
// Global allowlists and provider entropy filters
// ---------------------------------------------------------------------------

fn gitleaks_global_allowlisted(secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let lowered = secret.to_ascii_lowercase();
    if [
        "014df517-39d1-4453-b7b3-9930c563627c",
        "abcdefghijklmnopqrstuvwxyz",
    ]
    .iter()
    .any(|word| lowered.contains(word))
    {
        return true;
    }
    const PATTERNS: &[&str] = &[
        r"(?i)^true|false|null$",
        r"(?i)^(?:a+|b+|c+|d+|e+|f+|g+|h+|i+|j+|k+|l+|m+|n+|o+|p+|q+|r+|s+|t+|u+|v+|w+|x+|y+|z+|\*+|\.+)$",
        r"^\$(?:\d+|\{\d+\})$",
        r"^\$(?:[A-Z_]+|[a-z_]+)$",
        r"^\$\{(?:[A-Z_]+|[a-z_]+)\}$",
        r"^\{\{[ \t]*[\w ().|]+[ \t]*}}$",
        r#"^\$\{\{[ \t]*(?:(?:env|github|secrets|vars)(?:\.[A-Za-z]\w+)+[\w "'&./=|]*)[ \t]*}}$"#,
        r"^%(?:[A-Z_]+|[a-z_]+)%$",
        r"^%[+\-# 0]?[bcdeEfFgGoOpqstTUvxX]$",
        r"^\{\d{0,2}}$",
        r"^@(?:[A-Z_]+|[a-z_]+)@$",
        r"(?i)^/Users/[a-z0-9]+/[\w .-/]+$",
        r"^/(?:bin|etc|home|opt|tmp|usr|var)/[\w ./-]+$",
    ];
    PATTERNS
        .iter()
        .any(|pattern| regex(pattern).is_match(secret))
}

fn detectsecrets_safe(secret: &str) -> bool {
    if secret.is_empty() {
        return true;
    }
    if (secret.starts_with('{') && secret.ends_with('}'))
        || (secret.starts_with('<') && secret.ends_with('>'))
        || (secret.starts_with("${") && secret.ends_with('}'))
    {
        return true;
    }
    if !secret
        .chars()
        .any(|character| character.is_ascii_alphabetic())
    {
        return true;
    }
    const SEQUENCES: &[&str] = &[
        "ABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/",
        "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZABCDEFGHIJKLMNOPQRSTUVWXYZ+/",
        "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "01234567890123456789",
        "0123456789ABCDEFABCDEF0123456789ABCDEFABCDEF",
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ=/",
    ];
    let upper = secret.to_ascii_uppercase();
    SEQUENCES.iter().any(|sequence| sequence.contains(&upper))
}

fn medusa_generic_allowlisted(value: &str) -> bool {
    const PATTERNS: &[&str] = &[
        r"\*{10,}",
        r"(?i)(REDACTED|MASKED|\[REMOVED\]|\[HIDDEN\]|XXXXXXX)",
        r"(?i)(YOUR_|REPLACE_|EXAMPLE_|CHANGEME|TODO:|FIXME:)[A-Z_]*",
        r"\$\{[A-Z_][A-Z0-9_]*\}",
        r"%[A-Z_][A-Z0-9_]*%",
    ];
    PATTERNS
        .iter()
        .any(|pattern| regex(pattern).is_match(value))
}

fn token_ratio(value: &str) -> f64 {
    let mut tokens = 0usize;
    let mut in_letters = false;
    let mut in_digits = false;
    for character in value.chars() {
        let letter = character.is_ascii_alphabetic();
        let digit = character.is_ascii_digit();
        if letter {
            if !in_letters {
                tokens += 1;
            }
        } else if digit {
            if !in_digits {
                tokens += 1;
            }
        } else {
            tokens += 1;
        }
        in_letters = letter;
        in_digits = digit;
    }
    let tokens = tokens.max(1);
    value.chars().count() as f64 / tokens as f64
}

fn betterleaks_provider_filter(provider: &str, secret: &str) -> bool {
    let value_entropy = entropy(secret);
    let ratio_high = token_ratio(secret) >= 2.5;
    match provider {
        "openai" => value_entropy <= 3.0,
        "deepseek" | "openrouter" | "xai" | "groq" | "huggingface" | "stability" | "elevenlabs"
        | "zhipu" | "moonshot" | "minimax" | "nvidia" | "jina" | "cursor" => value_entropy <= 3.5,
        "google" | "voyage" | "perplexity" | "azure" => value_entropy <= 4.0,
        "together" | "cerebras" | "replicate" | "alibaba" | "langfuse" | "retell" => {
            value_entropy <= 3.0
        }
        "fal" => value_entropy < 3.5,
        "mistral" | "cohere" | "assemblyai" | "lighton" | "upstage" | "greptile" | "privateai"
        | "vercel" => value_entropy < 3.5 || ratio_high,
        "anthropic" => false,
        // The remaining catalog providers have no discard filter.
        _ => false,
    }
}

/// v5 key-level filter evaluation.
pub(crate) struct KeyEvidence {
    pub verdict: Verdict,
    pub reasons: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    FormatValid,
    FormatInvalid,
    Placeholder,
    HeuristicFake,
}

pub(crate) fn key_evidence(key: &str, provider_hint: &str, min_length: usize) -> KeyEvidence {
    if key.chars().count() < min_length {
        return KeyEvidence {
            verdict: Verdict::FormatInvalid,
            reasons: vec!["too_short".to_owned()],
        };
    }
    let lowered = key.to_ascii_lowercase();
    if ["harbor", "photoprism", "perplexideez"]
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return KeyEvidence {
            verdict: Verdict::FormatInvalid,
            reasons: vec!["non_ai_secret".to_owned()],
        };
    }
    if is_example_or_placeholder(key) || is_placeholder_api_key(key) {
        return KeyEvidence {
            verdict: Verdict::Placeholder,
            reasons: vec!["prowl_placeholder".to_owned()],
        };
    }
    if darkforest_bad_key(key) {
        return KeyEvidence {
            verdict: Verdict::HeuristicFake,
            reasons: vec!["darkforest_bad_key".to_owned()],
        };
    }
    if coff0xc_test_key(key) {
        return KeyEvidence {
            verdict: Verdict::Placeholder,
            reasons: vec!["coff0xc_test_key".to_owned()],
        };
    }

    let hinted = if provider_hint.trim().is_empty() {
        super::key_rules::infer_provider_from_key(key).to_owned()
    } else {
        provider_hint.to_owned()
    };
    let family = super::key_rules::canonical_family(&hinted);
    let variant = super::key_rules::matched_variant(key, &family);
    let apir_placeholder = apir_phrase_like(key) || apir_keyboard_sequence(key);
    let apir_human = apir_human_readable(key);
    let sequential = has_sequential_chars(key, 6);
    if !variant {
        if apir_placeholder || sequential || apir_human {
            let mut reasons: Vec<String> = Vec::new();
            if apir_placeholder {
                reasons.push("apir_placeholder".to_owned());
            }
            if sequential {
                reasons.push("coff0xc_sequential".to_owned());
            }
            if apir_human {
                reasons.push("apir_human_readable".to_owned());
            }
            return KeyEvidence {
                verdict: Verdict::HeuristicFake,
                reasons,
            };
        }
        return KeyEvidence {
            verdict: Verdict::FormatInvalid,
            reasons: vec!["provider_variant_mismatch".to_owned()],
        };
    }
    if (family == "aws_bedrock" || family == "aws") && (apir_placeholder || sequential) {
        let mut reasons: Vec<String> = Vec::new();
        if apir_placeholder {
            reasons.push("apir_placeholder".to_owned());
        }
        if sequential {
            reasons.push("coff0xc_sequential".to_owned());
        }
        return KeyEvidence {
            verdict: Verdict::HeuristicFake,
            reasons,
        };
    }
    if gitleaks_global_allowlisted(key) || detectsecrets_safe(key) {
        return KeyEvidence {
            verdict: Verdict::Placeholder,
            reasons: vec!["global_allowlist".to_owned()],
        };
    }
    if family.is_empty() && medusa_generic_allowlisted(key) {
        return KeyEvidence {
            verdict: Verdict::Placeholder,
            reasons: vec!["medusa_generic_allowlist".to_owned()],
        };
    }
    if betterleaks_provider_filter(&family, key) {
        return KeyEvidence {
            verdict: Verdict::HeuristicFake,
            reasons: vec![format!("betterleaks_filter:{family}")],
        };
    }
    if family.is_empty() && coff0xc_should_drop(key) {
        return KeyEvidence {
            verdict: Verdict::HeuristicFake,
            reasons: vec!["coff0xc_should_drop".to_owned()],
        };
    }
    KeyEvidence {
        verdict: Verdict::FormatValid,
        reasons: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_and_generic_allowlists_match_the_port_contracts() {
        assert!(gitleaks_global_allowlisted("true"));
        assert!(gitleaks_global_allowlisted("abcdefghijklmnopqrstuvwxyz"));
        assert!(detectsecrets_safe("${OPENAI_API_KEY}"));
        assert!(medusa_generic_allowlisted("********************"));
        assert!(medusa_generic_allowlisted("${API_KEY}"));
        assert!(medusa_generic_allowlisted("%API_KEY%"));
        assert!(betterleaks_provider_filter(
            "openai",
            "abcdabcdabcdabcdabcdabcdabcdabcdabcd"
        ));
    }
}
