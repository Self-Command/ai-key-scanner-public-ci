//! Engine tests for the 0.3.0 matching semantics.
//!
//! The parity corpus at the bottom of this file was produced by a temporary
//! Python 3.12 process running the `e2911a8` rule loop
//! (`providers.PROVIDER_RULES` + `scanner.KEY_LABEL`, with the scanner's
//! context window and key-label window, but without fake filtering or
//! deduplication). The expected `(provider, start, end)` triples are Python's
//! byte offsets; the Python helper itself is not committed.

use std::collections::BTreeSet;

use akc_rules::{GENERIC_SK_PATTERN, RuleError, RuleMatch, RuleSet, RuleSource};

fn rules() -> RuleSet {
    RuleSet::load_default().expect("frozen 0.3.0 rules load and compile")
}

fn repeat(ch: char, count: usize) -> String {
    std::iter::repeat_n(ch, count).collect()
}

fn rule_index(set: &RuleSet, provider: &str, key_type: &str) -> usize {
    set.rules()
        .iter()
        .position(|rule| rule.provider == provider && rule.key_type == key_type)
        .unwrap_or_else(|| panic!("missing rule {provider}/{key_type}"))
}

fn matches_for_rule(matches: &[RuleMatch], rule_index: usize) -> Vec<&RuleMatch> {
    matches
        .iter()
        .filter(|item| item.rule_index == rule_index)
        .collect()
}

#[test]
fn frozen_rule_set_loads_with_frozen_counts() {
    let set = rules();
    assert_eq!(set.len(), 72, "0.3.0 has 72 rules");
    assert!(!set.is_empty());

    let providers: BTreeSet<&str> = set
        .rules()
        .iter()
        .map(|rule| rule.provider.as_str())
        .collect();
    assert_eq!(providers.len(), 71, "0.3.0 covers 71 providers");
    assert_eq!(set.compiled_pattern_count(), 18, "18 unique patterns");

    let base = set
        .rules()
        .iter()
        .filter(|rule| rule.source == RuleSource::Base)
        .count();
    let magpie = set
        .rules()
        .iter()
        .filter(|rule| rule.source == RuleSource::Magpie)
        .count();
    assert_eq!((base, magpie), (23, 49));

    // Every rule points at one of the 18 compiled programs.
    let mut programs = BTreeSet::new();
    for index in 0..set.len() {
        let program = set
            .compiled_pattern_index(index)
            .expect("every rule has a compiled pattern");
        assert!(program < set.compiled_pattern_count());
        programs.insert(program);
    }
    assert_eq!(programs.len(), 18);

    // 55 rules share the generic sk- pattern and therefore one regex pass.
    let generic: Vec<usize> = set
        .rules()
        .iter()
        .enumerate()
        .filter(|(_, rule)| rule.pattern == GENERIC_SK_PATTERN)
        .map(|(index, _)| index)
        .collect();
    assert_eq!(generic.len(), 55);
    let generic_programs: BTreeSet<usize> = generic
        .iter()
        .map(|&index| set.compiled_pattern_index(index).expect("program"))
        .collect();
    assert_eq!(
        generic_programs.len(),
        1,
        "all 55 generic sk- rules must share one compiled matcher"
    );
}

/// One sample key per unique frozen pattern.
struct Sample {
    provider: &'static str,
    key_type: &'static str,
    key: String,
    context: &'static str,
    requires_label: bool,
    leading_class_char: char,
    trailing_class_char: Option<char>,
}

impl Sample {
    fn body(&self) -> String {
        let mut text = String::new();
        if !self.context.is_empty() {
            text.push_str(self.context);
            text.push(' ');
        }
        if self.requires_label {
            text.push_str("api_key = ");
        }
        text.push_str(&self.key);
        text
    }

    fn prefixed_body(&self) -> String {
        let mut text = String::new();
        if !self.context.is_empty() {
            text.push_str(self.context);
            text.push(' ');
        }
        if self.requires_label {
            text.push_str("api_key = ");
        }
        text.push(self.leading_class_char);
        text.push_str(&self.key);
        text
    }
}

fn samples() -> Vec<Sample> {
    vec![
        Sample {
            provider: "openai",
            key_type: "project_key",
            key: format!("sk-proj-{}", repeat('A', 20)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "anthropic",
            key_type: "api_key",
            key: format!("sk-ant-api03-{}", repeat('B', 20)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "openrouter",
            key_type: "api_key",
            key: format!("sk-or-v1-{}", repeat('C', 40)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "huggingface",
            key_type: "access_token",
            key: format!("hf_{}", repeat('D', 30)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "groq",
            key_type: "api_key",
            key: format!("gsk_{}", repeat('E', 40)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "xai",
            key_type: "api_key",
            key: format!("xai-{}", repeat('F', 40)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "perplexity",
            key_type: "api_key",
            key: format!("pplx-{}", repeat('G', 30)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "replicate",
            key_type: "api_token",
            key: format!("r8_{}", repeat('H', 30)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "fireworks",
            key_type: "api_key",
            key: format!("fw_{}", repeat('I', 30)),
            context: "",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "google_ai",
            key_type: "api_key",
            key: format!("AIza{}", repeat('J', 35)),
            context: "gemini",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "zhipu",
            key_type: "api_key",
            key: format!("0123456789abcdef01234567.{}", repeat('K', 32)),
            context: "bigmodel",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: Some('Z'),
        },
        Sample {
            provider: "volcengine_ark",
            key_type: "api_key",
            key: format!("ark-{}-{}", repeat('0', 36), repeat('L', 8)),
            context: "volces",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
        Sample {
            provider: "aws_bedrock",
            key_type: "access_key_id",
            key: format!("AKIA{}", repeat('0', 16)),
            context: "aws",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: Some('Z'),
        },
        Sample {
            provider: "azure_openai",
            key_type: "api_key",
            key: repeat('a', 32),
            context: "azure openai",
            requires_label: true,
            leading_class_char: 'a',
            trailing_class_char: Some('f'),
        },
        Sample {
            provider: "mistral",
            key_type: "api_key",
            key: repeat('Z', 32),
            context: "mistral",
            requires_label: true,
            leading_class_char: 'x',
            trailing_class_char: Some('Z'),
        },
        Sample {
            provider: "cohere",
            key_type: "api_key",
            key: repeat('Z', 40),
            context: "cohere",
            requires_label: true,
            leading_class_char: 'x',
            trailing_class_char: Some('Z'),
        },
        Sample {
            provider: "together",
            key_type: "api_key",
            key: repeat('a', 64),
            context: "together",
            requires_label: true,
            leading_class_char: 'a',
            trailing_class_char: Some('f'),
        },
        Sample {
            provider: "deepseek",
            key_type: "api_key",
            key: format!("sk-{}", repeat('A', 24)),
            context: "deepseek",
            requires_label: false,
            leading_class_char: 'x',
            trailing_class_char: None,
        },
    ]
}

#[test]
fn every_unique_pattern_has_positive_and_boundary_negative_cases() {
    let set = rules();
    let samples = samples();
    assert_eq!(samples.len(), 18, "one sample per unique frozen pattern");

    let mut covered = BTreeSet::new();
    for sample in &samples {
        let index = rule_index(&set, sample.provider, sample.key_type);
        covered.insert(
            set.compiled_pattern_index(index)
                .expect("sample rule has a compiled pattern"),
        );

        let text = format!("{}\n", sample.body());
        let matches = set.scan_text(&text, "");
        assert_eq!(
            matches.len(),
            1,
            "{} sample must produce exactly one match in {text:?}: {matches:?}",
            sample.provider
        );
        let found = &matches[0];
        assert_eq!(found.rule_index, index);
        assert_eq!(found.provider, sample.provider);
        assert_eq!(found.key_type, sample.key_type);
        assert_eq!(found.raw_key, sample.key);
        let start = text.find(&sample.key).expect("sample key occurs in text");
        assert_eq!(found.start, start);
        assert_eq!(found.end, start + sample.key.len());
        assert_eq!(&text[found.start..found.end], sample.key);
        assert_eq!(found.confidence, set.rules()[index].confidence);
        assert_eq!(found.match_reason, set.rules()[index].match_reason);

        // A character in the stripped leading lookbehind class must reject the
        // match, exactly like Python's `(?<![CLASS])`.
        let bad = format!("{}\n", sample.prefixed_body());
        let matches = set.scan_text(&bad, "");
        assert!(
            matches_for_rule(&matches, index).is_empty(),
            "{} must not match when preceded by {:?} in {bad:?}",
            sample.provider,
            sample.leading_class_char
        );

        // A character in the trailing lookahead class must reject the match.
        if let Some(trailing) = sample.trailing_class_char {
            let bad = format!("{}{trailing}\n", sample.body());
            let matches = set.scan_text(&bad, "");
            assert!(
                matches_for_rule(&matches, index).is_empty(),
                "{} must not match when followed by {trailing:?} in {bad:?}",
                sample.provider
            );
        }
    }
    assert_eq!(covered.len(), 18, "all 18 unique patterns are covered");
}

#[test]
fn generic_sk_lookbehind_rejects_token_characters() {
    let set = rules();
    let index = rule_index(&set, "deepseek", "api_key");
    let key = format!("sk-{}", repeat('A', 24));

    for prefix in ['x', '0', '_', '-'] {
        let text = format!("deepseek {prefix}{key}\n");
        let matches = set.scan_text(&text, "");
        assert!(
            matches_for_rule(&matches, index).is_empty(),
            "prefix {prefix:?} must reject the generic sk- match in {text:?}"
        );
    }

    for separator in [' ', '\t', '\n', ':', '/'] {
        let text = format!("deepseek{separator}{key}\n");
        let matches = set.scan_text(&text, "");
        let found = matches_for_rule(&matches, index);
        assert_eq!(found.len(), 1, "separator {separator:?} must allow a match");
        assert_eq!(found[0].raw_key, key);
    }

    // Start of text succeeds even with no preceding character, and context may
    // come after the key.
    let text = format!("{key}\ndeepseek\n");
    let matches = set.scan_text(&text, "");
    let found = matches_for_rule(&matches, index);
    assert_eq!(found.len(), 1);
    assert_eq!((found[0].start, found[0].end), (0, key.len()));
}

#[test]
fn trailing_lookahead_allows_non_class_characters() {
    let set = rules();
    for sample in samples()
        .into_iter()
        .filter(|sample| sample.trailing_class_char.is_some())
    {
        let index = rule_index(&set, sample.provider, sample.key_type);
        let text = format!("{};\n", sample.body());
        let matches = set.scan_text(&text, "");
        assert_eq!(
            matches_for_rule(&matches, index).len(),
            1,
            "{} must match when followed by ';'",
            sample.provider
        );
    }
}

#[test]
fn context_fans_shared_sk_pattern_out_by_context() {
    let set = rules();
    let deepseek = rule_index(&set, "deepseek", "api_key");
    let openai_legacy = rule_index(&set, "openai", "legacy_key");
    let key = format!("sk-{}", repeat('A', 24));

    let text = format!("deepseek key = {key}\n");
    let matches = set.scan_text(&text, "");
    assert_eq!(matches_for_rule(&matches, deepseek).len(), 1);
    assert!(matches_for_rule(&matches, openai_legacy).is_empty());

    let text = format!("OPENAI_API_KEY={key}\n");
    let matches = set.scan_text(&text, "");
    assert!(matches_for_rule(&matches, deepseek).is_empty());
    assert_eq!(matches_for_rule(&matches, openai_legacy).len(), 1);

    // Two rules, same pattern, same span: 0.3.0 rule order is preserved.
    let text = format!("deepseek openai {key}\n");
    let matches = set.scan_text(&text, "");
    assert_eq!(matches.len(), 2, "both context rules fan out: {matches:?}");
    assert_eq!(matches[0].rule_index, deepseek);
    assert_eq!(matches[1].rule_index, openai_legacy);
    assert_eq!(
        (matches[0].start, matches[0].end),
        (matches[1].start, matches[1].end)
    );
    assert_eq!(matches[0].raw_key, key);

    // Context can come from the path, exactly like 0.3.0's `path + "\n"`.
    let text = format!("key = {key}\n");
    let matches = set.scan_text(&text, "providers/deepseek/config.py");
    assert_eq!(matches_for_rule(&matches, deepseek).len(), 1);
    assert!(matches_for_rule(&matches, openai_legacy).is_empty());
}

#[test]
fn context_window_is_plus_or_minus_240_bytes() {
    let set = rules();
    let deepseek = rule_index(&set, "deepseek", "api_key");
    let openai_legacy = rule_index(&set, "openai", "legacy_key");
    let key = format!("sk-{}", repeat('A', 24));
    let padding = repeat('x', 300);

    // `deepseek` is outside the window; `openai` is inside.
    let text = format!("deepseek {padding} openai {key}\n");
    let matches = set.scan_text(&text, "");
    assert!(matches_for_rule(&matches, deepseek).is_empty());
    assert_eq!(matches_for_rule(&matches, openai_legacy).len(), 1);

    // `openai` is outside the window; `deepseek` is inside.
    let text = format!("openai {padding} deepseek {key}\n");
    let matches = set.scan_text(&text, "");
    assert_eq!(matches_for_rule(&matches, deepseek).len(), 1);
    assert!(matches_for_rule(&matches, openai_legacy).is_empty());
}

#[test]
fn key_label_rules_follow_the_python_window() {
    let set = rules();
    let mistral = rule_index(&set, "mistral", "api_key");
    let key = repeat('Z', 32);

    // No label: the rule must not fire.
    let text = format!("mistral {key}\n");
    assert!(matches_for_rule(&set.scan_text(&text, ""), mistral).is_empty());

    // Label before the key.
    let text = format!("mistral api_key = {key}\n");
    assert_eq!(
        matches_for_rule(&set.scan_text(&text, ""), mistral).len(),
        1
    );

    // Every label spelling Python's KEY_LABEL accepts.
    for label in [
        "API_KEY:",
        "apikey=",
        "secretKey:",
        "access-key =",
        "auth_key=",
        "credential =",
        "private_key =",
        "key:",
    ] {
        let text = format!("mistral {label} {key}\n");
        assert_eq!(
            matches_for_rule(&set.scan_text(&text, ""), mistral).len(),
            1,
            "label {label:?} must be accepted"
        );
    }

    // `monkey` must not count as the `key` label: it is preceded by a word char.
    let text = format!("mistral monkey = {key}\n");
    assert!(matches_for_rule(&set.scan_text(&text, ""), mistral).is_empty());

    // Label 200 bytes before the key is outside the -180 window.
    let text = format!("mistral api_key = {} {key}\n", repeat('x', 200));
    assert!(matches_for_rule(&set.scan_text(&text, ""), mistral).is_empty());

    // Label 150 bytes before the key is inside the window.
    let text = format!("mistral api_key = {} {key}\n", repeat('x', 150));
    assert_eq!(
        matches_for_rule(&set.scan_text(&text, ""), mistral).len(),
        1
    );

    // Label after the key: 72 bytes past the match is inside end+80.
    let text = format!("mistral {key} {} token:\n", repeat('x', 70));
    assert_eq!(
        matches_for_rule(&set.scan_text(&text, ""), mistral).len(),
        1
    );

    // 83 bytes past the match is outside end+80.
    let text = format!("mistral {key} {} token:\n", repeat('x', 81));
    assert!(matches_for_rule(&set.scan_text(&text, ""), mistral).is_empty());
}

#[test]
fn label_dependent_rules_need_a_label_in_their_own_window() {
    let set = rules();
    let cases = [
        ("azure_openai", "api_key", repeat('a', 32), "azure openai"),
        ("mistral", "api_key", repeat('Z', 32), "mistral"),
        ("cohere", "api_key", repeat('Z', 40), "cohere"),
        ("together", "api_key", repeat('a', 64), "together"),
    ];
    for (provider, key_type, key, context) in cases {
        let index = rule_index(&set, provider, key_type);
        let unlabelled = format!("{context} {key}\n");
        assert!(
            matches_for_rule(&set.scan_text(&unlabelled, ""), index).is_empty(),
            "{provider} must require a key label"
        );
        let labelled = format!("{context} token: {key}\n");
        assert_eq!(
            matches_for_rule(&set.scan_text(&labelled, ""), index).len(),
            1,
            "{provider} must match with a key label"
        );
    }
}

#[test]
fn raw_keys_longer_than_300_bytes_are_skipped() {
    let set = rules();
    let index = rule_index(&set, "deepseek", "api_key");

    let at_limit = format!("deepseek sk-{}\n", repeat('A', 297));
    let matches = set.scan_text(&at_limit, "");
    let found = matches_for_rule(&matches, index);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].raw_key.len(), 300);

    let over_limit = format!("deepseek sk-{}\n", repeat('A', 298));
    let matches = set.scan_text(&over_limit, "");
    assert!(matches_for_rule(&matches, index).is_empty());
}

#[test]
fn matches_are_ordered_by_rule_then_position() {
    let set = rules();
    let project = format!("sk-proj-{}", repeat('B', 20));
    let deepseek_key = format!("sk-{}", repeat('A', 24));
    // The project key is later in the text but belongs to an earlier rule.
    let text = format!(
        "deepseek {deepseek_key}\n{}\nconst P = \"{project}\";\n",
        repeat('x', 300)
    );
    let matches = set.scan_text(&text, "");
    assert_eq!(matches.len(), 2, "unexpected matches: {matches:?}");
    assert_eq!(matches[0].provider, "openai");
    assert_eq!(matches[0].key_type, "project_key");
    assert_eq!(matches[1].provider, "deepseek");
    assert!(
        matches[0].start > matches[1].start,
        "rule order wins over text order"
    );
}

#[test]
fn offsets_are_utf8_byte_offsets() {
    let set = rules();
    let index = rule_index(&set, "deepseek", "api_key");
    let key = format!("sk-{}", repeat('A', 24));
    let text = format!("密钥 deepseek {key}\n");
    let matches = set.scan_text(&text, "");
    let found = matches_for_rule(&matches, index);
    assert_eq!(found.len(), 1);
    let start = text.find(&key).expect("key occurs in text");
    assert_eq!(found[0].start, start);
    assert_eq!(found[0].end, start + key.len());
    assert_eq!(&text[found[0].start..found[0].end], key);
    assert_eq!(found[0].start, 16, "two CJK chars plus separators");
}

fn custom_rule_json(
    pattern: &str,
    context_patterns: &[&str],
    require_context: bool,
    require_key_label: bool,
) -> String {
    serde_json::json!([{
        "provider": "test",
        "key_type": "api_key",
        "pattern": pattern,
        "confidence": 0.5,
        "require_context": require_context,
        "require_key_label": require_key_label,
        "context_patterns": context_patterns,
        "match_reason": "test_rule",
        "source": "base",
    }])
    .to_string()
}

fn load_error(json: &str) -> RuleError {
    match RuleSet::from_json(json) {
        Ok(_) => panic!("expected the rule set to be rejected"),
        Err(error) => error,
    }
}

#[test]
fn unsupported_lookaround_is_a_load_error() {
    for pattern in [r"(?=sk-)", r"(?<=sk-)", r"(?<!foo)bar", r"bar(?![A-Z])tail"] {
        let error = load_error(&custom_rule_json(pattern, &[], false, false));
        assert!(
            matches!(error, RuleError::UnsupportedLookaround { .. }),
            "pattern {pattern:?} produced {error}"
        );
    }
}

#[test]
fn malformed_rule_and_context_patterns_are_load_errors() {
    let error = load_error(&custom_rule_json("(", &[], false, false));
    assert!(matches!(error, RuleError::Pattern { .. }), "{error}");

    let error = load_error(&custom_rule_json("ABC", &["(?=x)"], true, false));
    assert!(matches!(error, RuleError::ContextPattern { .. }), "{error}");
}

// --- Python parity -------------------------------------------------------

struct ParityCase {
    name: &'static str,
    path: &'static str,
    text: String,
}

fn parity_cases() -> Vec<ParityCase> {
    let structured_keys = [
        format!("sk-proj-{}", repeat('A', 20)),
        format!("sk-ant-api03-{}", repeat('B', 20)),
        format!("sk-or-v1-{}", repeat('C', 40)),
        format!("hf_{}", repeat('D', 30)),
        format!("gsk_{}", repeat('E', 40)),
        format!("xai-{}", repeat('F', 40)),
        format!("pplx-{}", repeat('G', 30)),
        format!("r8_{}", repeat('H', 30)),
        format!("fw_{}", repeat('I', 30)),
    ];
    let mut structured = String::new();
    for (index, key) in structured_keys.iter().enumerate() {
        structured.push_str(&format!("K{index}={key}\n"));
    }

    vec![
        ParityCase {
            name: "structured",
            path: "",
            text: structured,
        },
        ParityCase {
            name: "google",
            path: "",
            text: format!("gemini AIza{}\n", repeat('J', 35)),
        },
        ParityCase {
            name: "zhipu",
            path: "",
            text: format!("bigmodel 0123456789abcdef01234567.{}\n", repeat('K', 16)),
        },
        ParityCase {
            name: "volcengine",
            path: "",
            text: format!("volces ark-{}-{}\n", repeat('0', 36), repeat('L', 8)),
        },
        ParityCase {
            name: "aws",
            path: "",
            text: format!("aws AKIA{}\n", repeat('0', 16)),
        },
        ParityCase {
            name: "azure",
            path: "",
            text: format!("azure openai api_key = {}\n", repeat('a', 32)),
        },
        ParityCase {
            name: "mistral",
            path: "",
            text: format!("mistral api_key = {}\n", repeat('Z', 32)),
        },
        ParityCase {
            name: "cohere",
            path: "",
            text: format!("cohere token: {}\n", repeat('Z', 40)),
        },
        ParityCase {
            name: "together",
            path: "",
            text: format!("together api_key = {}\n", repeat('a', 64)),
        },
        ParityCase {
            name: "deepseek",
            path: "",
            text: format!("DEEPSEEK_API_KEY = sk-{}\n", repeat('A', 24)),
        },
        ParityCase {
            name: "openai_legacy",
            path: "",
            text: format!("OPENAI_API_KEY=sk-{}\n", repeat('A', 24)),
        },
        ParityCase {
            name: "path_context",
            path: "providers/deepseek/config.py",
            text: format!("key = sk-{}\n", repeat('A', 24)),
        },
        ParityCase {
            name: "unicode",
            path: "",
            text: format!("密钥 deepseek sk-{}\n", repeat('A', 24)),
        },
        ParityCase {
            name: "dual",
            path: "",
            text: format!("deepseek openai sk-{}\n", repeat('A', 24)),
        },
        ParityCase {
            name: "boundary_negative",
            path: "",
            text: format!("deepseek xsk-{}\n", repeat('A', 24)),
        },
        ParityCase {
            name: "mixed",
            path: "",
            text: format!(
                "deepseek sk-{}\n{}\nopenai sk-{}\n",
                repeat('A', 24),
                repeat('x', 300),
                repeat('B', 24)
            ),
        },
    ]
}

/// FNV-1a over the UTF-8 bytes of a key, used only to compare the Rust
/// `raw_key` with the Python oracle without embedding key-shaped literals.
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut value: u64 = 0xCBF2_9CE4_8422_2325;
    for &byte in bytes {
        value ^= u64::from(byte);
        value = value.wrapping_mul(0x0000_0100_0000_01B3);
    }
    value
}

/// Expected `(provider, byte_start, byte_end, raw_key FNV-1a)` from the Python
/// 0.3.0 baseline.
///
/// Python's `raw_key` for a match is exactly `text[start:end]`; the hash checks
/// that the Rust `raw_key` bytes equal the Python `match.group(0)` even where a
/// slice at the same offsets would look identical.
fn parity_expected(name: &str) -> &'static [(&'static str, usize, usize, u64)] {
    match name {
        "structured" => &[
            ("openai", 3, 31, 0x8023_16b4_cc3e_6a68),
            ("anthropic", 35, 68, 0xe771_48a1_234e_9c3a),
            ("openrouter", 72, 121, 0x59b0_ae6f_0327_5992),
            ("huggingface", 125, 158, 0x48d2_609e_8f7b_d50c),
            ("groq", 162, 206, 0x5ed2_64b8_9f04_7811),
            ("xai", 210, 254, 0x941c_34c8_a3ac_e9b4),
            ("perplexity", 258, 293, 0x3f57_76d2_46b9_43de),
            ("replicate", 297, 330, 0xeebb_bc25_623b_33a8),
            ("fireworks", 334, 367, 0x12e3_2b2c_dbb3_f23d),
        ],
        "google" => &[("google_ai", 7, 46, 0x85d1_c6cf_8f0a_e70c)],
        "zhipu" => &[("zhipu", 9, 50, 0x5447_7065_ce52_8a91)],
        "volcengine" => &[("volcengine_ark", 7, 56, 0x914e_1c0c_67c2_0a85)],
        "aws" => &[("aws_bedrock", 4, 24, 0x73c3_0935_2057_fc1f)],
        "azure" => &[("azure_openai", 23, 55, 0x4850_acf6_61df_ab85)],
        "mistral" => &[("mistral", 18, 50, 0xe448_3185_e335_fa25)],
        "cohere" => &[("cohere", 14, 54, 0x0ff3_10d7_3138_c6e5)],
        "together" => &[("together", 19, 83, 0xdb00_7849_f35e_bbe5)],
        "deepseek" => &[("deepseek", 19, 46, 0x00c5_38a8_b7a6_62ba)],
        "openai_legacy" => &[("openai", 15, 42, 0x00c5_38a8_b7a6_62ba)],
        "path_context" => &[("deepseek", 6, 33, 0x00c5_38a8_b7a6_62ba)],
        "unicode" => &[("deepseek", 16, 43, 0x00c5_38a8_b7a6_62ba)],
        "dual" => &[
            ("deepseek", 16, 43, 0x00c5_38a8_b7a6_62ba),
            ("openai", 16, 43, 0x00c5_38a8_b7a6_62ba),
        ],
        "boundary_negative" => &[],
        "mixed" => &[
            ("deepseek", 9, 36, 0x00c5_38a8_b7a6_62ba),
            ("openai", 345, 372, 0xb01a_862e_70d5_e002),
        ],
        _ => &[],
    }
}

#[test]
fn matches_python_baseline_on_fixed_corpus() {
    let set = rules();
    let cases = parity_cases();
    assert!(
        (10..=20).contains(&cases.len()),
        "the differential corpus stays small and fixed"
    );

    for case in cases {
        let matches = set.scan_text(&case.text, case.path);
        let expected = parity_expected(case.name);
        assert_eq!(
            matches.len(),
            expected.len(),
            "case {}: expected {expected:?}, got {matches:?}",
            case.name
        );
        for (actual, &(provider, start, end, key_hash)) in matches.iter().zip(expected) {
            assert_eq!(actual.provider, provider, "case {} provider", case.name);
            assert_eq!(actual.start, start, "case {} start", case.name);
            assert_eq!(actual.end, end, "case {} end", case.name);
            assert_eq!(
                actual.raw_key,
                &case.text[start..end],
                "case {} raw_key",
                case.name
            );
            assert_eq!(actual.raw_key.len(), end - start);
            assert_eq!(
                fnv1a64(actual.raw_key.as_bytes()),
                key_hash,
                "case {} raw_key bytes",
                case.name
            );
        }
    }
}
