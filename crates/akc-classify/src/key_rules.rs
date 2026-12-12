//! Provider families and key-shape variants from the Python `key_rules.py`.

use std::sync::LazyLock;

use regex::Regex;

const PROVIDER_FAMILIES: &[(&str, &str)] = &[
    ("dashscope", "qwen"),
    ("google_ai", "google"),
    ("gemini", "google"),
    ("zai", "zhipu"),
    ("volcengine_ark", "volcengine"),
    ("volcengine-decision", "volcengine"),
    ("moonshot-cn", "moonshot"),
    ("kimi-code-cn", "kimi-code"),
    ("minimax-cn", "minimax"),
    ("stepfun-cn", "stepfun"),
    ("qwen-cn", "qwen"),
    ("qwen-token-plan", "qwen"),
    ("bailian-token-plan", "qwen"),
    ("alibaba-token-plan", "qwen"),
    ("qwencloud-token-plan", "qwen"),
    ("qwencloud", "qwen"),
    ("bailian-decision", "qwen"),
    ("qwen-decision", "qwen"),
    ("bedrock-mantle", "bedrock"),
    ("fireworks-nexus", "fireworks"),
    ("vercel-jev", "vercel"),
    ("cloudflare-jev", "cloudflare"),
];

#[allow(dead_code)]
#[derive(Clone, Copy)]
struct VariantSpec {
    family: &'static str,
    #[allow(dead_code)]
    variant: &'static str,
    pattern: &'static str,
    min_length: usize,
    max_length: usize,
}

impl VariantSpec {
    fn matches(self, key: &str) -> bool {
        let length = key.chars().count();
        length >= self.min_length
            && length <= self.max_length
            && fullmatch(self.pattern).is_match(key)
    }
}

static OPENAI: &[VariantSpec] = &[
    VariantSpec {
        family: "openai",
        variant: "project",
        pattern: r"sk-proj-(?P<body>[A-Za-z0-9_-]{70,})",
        min_length: 80,
        max_length: 260,
    },
    VariantSpec {
        family: "openai",
        variant: "service_account",
        pattern: r"sk-svcacct-(?P<body>[A-Za-z0-9_-]{70,})",
        min_length: 80,
        max_length: 260,
    },
    VariantSpec {
        family: "openai",
        variant: "admin",
        pattern: r"sk-admin-(?P<body>[A-Za-z0-9_-]{70,})",
        min_length: 80,
        max_length: 260,
    },
    VariantSpec {
        family: "openai",
        variant: "legacy",
        pattern: r"sk-(?P<body>[A-Za-z0-9_-]{32,})",
        min_length: 35,
        max_length: 260,
    },
];

static ANTHROPIC: &[VariantSpec] = &[
    VariantSpec {
        family: "anthropic",
        variant: "api03",
        pattern: r"sk-ant-api03-(?P<body>[A-Za-z0-9_-]{80,})",
        min_length: 95,
        max_length: 220,
    },
    VariantSpec {
        family: "anthropic",
        variant: "oat01",
        pattern: r"sk-ant-oat01-(?P<body>[A-Za-z0-9_-]{60,})",
        min_length: 75,
        max_length: 220,
    },
    VariantSpec {
        family: "anthropic",
        variant: "admin01",
        pattern: r"sk-ant-admin01-(?P<body>[A-Za-z0-9_-]{40,})",
        min_length: 55,
        max_length: 220,
    },
];

static OPENROUTER: &[VariantSpec] = &[VariantSpec {
    family: "openrouter",
    variant: "v1",
    pattern: r"sk-or-v1-(?P<body>[A-Za-z0-9_-]{32,})",
    min_length: 42,
    max_length: 180,
}];

static GOOGLE: &[VariantSpec] = &[
    VariantSpec {
        family: "google",
        variant: "aiza",
        pattern: r"(?P<body>AIza[A-Za-z0-9_-]{35})",
        min_length: 39,
        max_length: 39,
    },
    VariantSpec {
        family: "google",
        variant: "aq_ab",
        pattern: r"(?P<body>AQ\.Ab[A-Za-z0-9_-]{30,})",
        min_length: 36,
        max_length: 220,
    },
];

static MINIMAX: &[VariantSpec] = &[
    VariantSpec {
        family: "minimax",
        variant: "jwt",
        pattern: r"(?P<body>eyJ[A-Za-z0-9_.-]{80,})",
        min_length: 83,
        max_length: 300,
    },
    VariantSpec {
        family: "minimax",
        variant: "sk",
        pattern: r"sk-(?P<body>[A-Za-z0-9_-]{24,})",
        min_length: 27,
        max_length: 180,
    },
];

static ZHIPU: &[VariantSpec] = &[VariantSpec {
    family: "zhipu",
    variant: "id_secret",
    pattern: r"(?P<body>[A-Fa-f0-9]{24,32}\.[A-Za-z0-9]{16,64})",
    min_length: 41,
    max_length: 100,
}];

static GROQ: &[VariantSpec] = &[VariantSpec {
    family: "groq",
    variant: "gsk",
    pattern: r"(?P<body>gsk_[A-Za-z0-9]{40,80})",
    min_length: 44,
    max_length: 90,
}];

static XAI: &[VariantSpec] = &[VariantSpec {
    family: "xai",
    variant: "xai",
    pattern: r"(?P<body>xai-[A-Za-z0-9]{20,90})",
    min_length: 24,
    max_length: 120,
}];

static HUGGINGFACE: &[VariantSpec] = &[VariantSpec {
    family: "huggingface",
    variant: "hf",
    pattern: r"(?P<body>hf_[A-Za-z0-9]{30,50})",
    min_length: 33,
    max_length: 60,
}];

static REPLICATE: &[VariantSpec] = &[VariantSpec {
    family: "replicate",
    variant: "r8",
    pattern: r"(?P<body>r8_[A-Za-z0-9]{30,60})",
    min_length: 33,
    max_length: 70,
}];

static FIREWORKS: &[VariantSpec] = &[VariantSpec {
    family: "fireworks",
    variant: "fw",
    pattern: r"(?P<body>fw_[A-Za-z0-9]{30,60})",
    min_length: 33,
    max_length: 70,
}];

static PERPLEXITY: &[VariantSpec] = &[VariantSpec {
    family: "perplexity",
    variant: "pplx",
    pattern: r"(?P<body>pplx-[A-Za-z0-9]{30,80})",
    min_length: 35,
    max_length: 90,
}];

static NVIDIA: &[VariantSpec] = &[VariantSpec {
    family: "nvidia",
    variant: "nvapi",
    pattern: r"(?P<body>nvapi-[A-Za-z0-9_-]{30,120})",
    min_length: 36,
    max_length: 130,
}];

static AWS_BEDROCK: &[VariantSpec] = &[VariantSpec {
    family: "aws_bedrock",
    variant: "access_key",
    pattern: r"(?P<body>(?:AKIA|ASIA)[0-9A-Z]{16})",
    min_length: 20,
    max_length: 20,
}];

static VOLCENGINE: &[VariantSpec] = &[VariantSpec {
    family: "volcengine",
    variant: "ark",
    pattern: r"(?P<body>ark-[0-9a-fA-F-]{36}-[A-Za-z0-9_-]{8,})",
    min_length: 48,
    max_length: 120,
}];

static DEEPSEEK: &[VariantSpec] = &[VariantSpec {
    family: "deepseek",
    variant: "sk_hex",
    pattern: r"sk-(?P<body>[0-9a-fA-F]{32,64})",
    min_length: 35,
    max_length: 67,
}];

static QWEN: &[VariantSpec] = &[VariantSpec {
    family: "qwen",
    variant: "sk",
    pattern: r"sk-(?:ws-)?(?P<body>[A-Za-z0-9_-]{24,})",
    min_length: 27,
    max_length: 180,
}];

static GENERIC: &[VariantSpec] = &[
    VariantSpec {
        family: "generic",
        variant: "sk",
        pattern: r"sk-(?P<body>[A-Za-z0-9_-]{20,})",
        min_length: 23,
        max_length: 300,
    },
    VariantSpec {
        family: "generic",
        variant: "jwt",
        pattern: r"(?P<body>eyJ[A-Za-z0-9_.-]{60,})",
        min_length: 63,
        max_length: 300,
    },
    VariantSpec {
        family: "generic",
        variant: "hex_pair",
        pattern: r"(?P<body>[a-fA-F0-9]{24,32}\.[A-Za-z0-9]{16,64})",
        min_length: 41,
        max_length: 100,
    },
    VariantSpec {
        family: "generic",
        variant: "alnum",
        pattern: r"(?P<body>[A-Za-z0-9_-]{24,})",
        min_length: 24,
        max_length: 300,
    },
];

fn family_variants(family: &str) -> Option<&'static [VariantSpec]> {
    match family {
        "openai" => Some(OPENAI),
        "anthropic" => Some(ANTHROPIC),
        "openrouter" => Some(OPENROUTER),
        "google" => Some(GOOGLE),
        "minimax" => Some(MINIMAX),
        "zhipu" => Some(ZHIPU),
        "groq" => Some(GROQ),
        "xai" => Some(XAI),
        "huggingface" => Some(HUGGINGFACE),
        "replicate" => Some(REPLICATE),
        "fireworks" => Some(FIREWORKS),
        "perplexity" => Some(PERPLEXITY),
        "nvidia" => Some(NVIDIA),
        "aws_bedrock" => Some(AWS_BEDROCK),
        "volcengine" => Some(VOLCENGINE),
        "deepseek" => Some(DEEPSEEK),
        "qwen" => Some(QWEN),
        _ => None,
    }
}

fn regex_cache() -> &'static std::sync::Mutex<std::collections::HashMap<&'static str, Regex>> {
    static CACHE: LazyLock<std::sync::Mutex<std::collections::HashMap<&'static str, Regex>>> =
        LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    &CACHE
}

fn fullmatch(pattern: &'static str) -> Regex {
    let mut cache = regex_cache()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(regex) = cache.get(pattern) {
        return regex.clone();
    }
    let regex = Regex::new(&format!(r"\A(?:{pattern})\z")).expect("static key variant regex");
    cache.insert(pattern, regex.clone());
    regex
}

/// Canonical provider family used by the v5 policy.
pub fn canonical_family(provider: &str) -> String {
    let value = provider.trim().to_ascii_lowercase();
    if value.is_empty() {
        return String::new();
    }
    PROVIDER_FAMILIES
        .iter()
        .find_map(|(alias, family)| (*alias == value).then_some((*family).to_owned()))
        .unwrap_or(value)
}

/// Whether `key` matches one of the family's known variants.
pub fn matched_variant(key: &str, family: &str) -> bool {
    let canonical = canonical_family(family);
    if let Some(rules) = family_variants(&canonical) {
        return rules.iter().any(|rule| rule.matches(key));
    }
    GENERIC.iter().any(|rule| rule.matches(key))
}

/// Infer a vendor only from a vendor-specific prefix.
pub fn infer_provider_from_key(key: &str) -> &'static str {
    let value = key.trim();
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("sk-proj-")
        || lower.starts_with("sk-svcacct-")
        || lower.starts_with("sk-admin-")
    {
        "openai"
    } else if lower.starts_with("sk-ant-") {
        "anthropic"
    } else if lower.starts_with("sk-or-v1-") {
        "openrouter"
    } else if value.starts_with("gsk_") {
        "groq"
    } else if value.starts_with("hf_") {
        "huggingface"
    } else if value.starts_with("r8_") {
        "replicate"
    } else if value.starts_with("fw_") {
        "fireworks"
    } else if lower.starts_with("pplx-") {
        "perplexity"
    } else if lower.starts_with("xai-") {
        "xai"
    } else if value.starts_with("AIza") || value.starts_with("AQ.Ab") {
        "google_ai"
    } else if lower.starts_with("nvapi-") {
        "nvidia"
    } else if lower.starts_with("ark-") {
        "volcengine_ark"
    } else if value.len() == 20
        && (value.starts_with("AKIA") || value.starts_with("ASIA"))
        && value[4..]
            .chars()
            .all(|character| character.is_ascii_digit() || character.is_ascii_uppercase())
    {
        "aws_bedrock"
    } else {
        ""
    }
}
