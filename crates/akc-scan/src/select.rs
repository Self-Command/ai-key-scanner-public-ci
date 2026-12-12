//! HEAD file selection: the path, extension, size and count filters of the
//! 0.3.0 built-in scanner.
//!
//! The rules are a port of `head_scan.py` (`SKIP_PATH`, `SKIP_EXTENSIONS`,
//! `SKIP_NAMES`, `TEXT_EXTENSIONS`, `HIGH_RISK_NAME`, `_skip_path`,
//! `_path_priority`) as used by `shallow_scan.py`:
//!
//! * a blob is skipped when its path walks through a vendor/build directory, it
//!   has a binary extension, it is a lock file or a minified bundle, or the
//!   configured include/skip globs reject it;
//! * every other blob is *kept*, including files with an unknown extension.
//!   `shallow_scan.py` lowers a zero priority to `1`, so `git ls-tree` entries
//!   never disappear for being unrecognised. The API-mode scanner reuses this
//!   selection, so an unknown extension read through the tree API is kept too.
//! * the survivors are ranked by path priority (`env`/secret/config files
//!   first, source next, tests/docs last), then by size, then by path, and the
//!   `max_files` cap truncates the tail.
//!
//! The `fnmatch` include/skip globs are reproduced locally because the
//! workspace does not depend on a glob crate: `*` and `?` match any character
//! (including `/`, as Python's `fnmatch` does), `[seq]`/`[!seq]` are character
//! classes, and matching is case-insensitive like `_matches_any`.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::LazyLock;

use akc_git::TreeEntry;
use regex::Regex;

use crate::HeadConfig;

/// Directories whose contents are never scanned without `include_vendor`.
///
/// 0.3.0 `SKIP_PATH`; the leading `(` `|/` and trailing `(/|$)` anchors make it
/// a whole-segment test.
const SKIP_DIRECTORIES: &[&str] = &[
    "node_modules",
    "vendor",
    "dist",
    "build",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".git",
    ".idea",
    ".vscode",
    ".gradle",
    ".mvn",
    "third_party",
    "external",
];

/// Extensions that are always skipped, binaries and lock files alike.
const SKIP_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".webp", ".ico", ".svg", ".pdf", ".zip", ".gz", ".tgz",
    ".bz2", ".xz", ".7z", ".rar", ".jar", ".war", ".mp3", ".mp4", ".mov", ".avi", ".woff",
    ".woff2", ".ttf", ".otf", ".so", ".dll", ".dylib", ".exe", ".bin", ".wasm", ".class", ".pyc",
    ".map", ".lock",
];

/// Dependency lock files skipped by name (0.3.0 `SKIP_NAMES`, lowercased).
const LOCK_FILES: &[&str] = &[
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "cargo.lock",
    "go.sum",
    "composer.lock",
    "poetry.lock",
    "pipfile.lock",
];

/// Extensions treated as source/configuration text.
const TEXT_EXTENSIONS: &[&str] = &[
    ".env",
    ".envrc",
    ".ini",
    ".toml",
    ".yaml",
    ".yml",
    ".json",
    ".json5",
    ".properties",
    ".conf",
    ".config",
    ".cfg",
    ".xml",
    ".gradle",
    ".py",
    ".pyi",
    ".js",
    ".jsx",
    ".mjs",
    ".cjs",
    ".ts",
    ".tsx",
    ".vue",
    ".svelte",
    ".go",
    ".java",
    ".kt",
    ".kts",
    ".scala",
    ".groovy",
    ".rs",
    ".c",
    ".h",
    ".cc",
    ".cpp",
    ".hpp",
    ".cs",
    ".php",
    ".rb",
    ".lua",
    ".dart",
    ".swift",
    ".m",
    ".mm",
    ".sh",
    ".bash",
    ".zsh",
    ".fish",
    ".ps1",
    ".bat",
    ".cmd",
    ".sql",
    ".ipynb",
    ".md",
    ".mdx",
    ".rst",
    ".txt",
    ".html",
    ".htm",
    ".css",
    ".scss",
    ".less",
    ".dockerfile",
];

/// Extensions that are configuration-ish and therefore medium risk.
const MEDIUM_RISK_EXTENSIONS: &[&str] = &[
    ".env",
    ".envrc",
    ".yaml",
    ".yml",
    ".toml",
    ".json",
    ".json5",
    ".ini",
    ".properties",
    ".conf",
    ".config",
    ".cfg",
    ".xml",
    ".sh",
    ".ps1",
    ".bat",
    ".cmd",
];

/// Extensions that are source code and therefore medium priority.
const CODE_EXTENSIONS: &[&str] = &[
    ".py", ".pyi", ".js", ".jsx", ".mjs", ".cjs", ".ts", ".tsx", ".vue", ".svelte", ".go", ".java",
    ".kt", ".kts", ".scala", ".groovy", ".rs", ".php", ".rb", ".lua", ".dart", ".swift", ".cs",
    ".c", ".h", ".cpp", ".hpp", ".sql", ".ipynb", ".md", ".mdx", ".rst", ".txt", ".html",
];

static HIGH_RISK_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(^|/)(\.env(\..*)?|\.envrc|secrets?(\..*)?|credentials?(\..*)?|config(\..*)?|settings(\..*)?|application(\..*)?|docker-compose(\..*)?|dockerfile|makefile|\.npmrc|\.pypirc|\.netrc|\.git-credentials|auth(\..*)?|keys?(\..*)?)(/|$)",
    )
    .expect("static high-risk path regex")
});

/// Why one listed blob was not scanned.
///
/// The labels are stable strings used as `ScanStats::blob_skip_reasons` keys, so
/// the panel and the reports can group skips without re-parsing log lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SkipReason {
    /// The path walks through a skipped directory such as `node_modules`.
    PathDirectory(&'static str),
    /// An include/skip glob rejected the path.
    PathFilter,
    /// The file name is a dependency lock file.
    LockFile,
    /// The file name is a minified bundle (`.min.js`, `.min.css`).
    MinifiedFile,
    /// The extension is a known binary format.
    BinaryExtension,
    /// The extension include/skip list rejected the file.
    ExtensionFilter,
    /// The blob is above `max_file_bytes`.
    FileSize,
    /// The blob would exceed the total decoded byte budget.
    TotalBytes,
    /// The `max_files` cap truncated the ranked selection.
    MaxFiles,
    /// Another selected file has the same blob object id.
    DuplicateOid,
    /// The content has NUL bytes or is not predominantly printable text.
    BinaryContent,
    /// `git cat-file` failed for one blob (for example a missing object).
    ReadError,
}

impl SkipReason {
    /// Stable key written to `ScanStats::blob_skip_reasons`.
    pub fn label(self) -> String {
        match self {
            Self::PathDirectory(directory) => format!("path:{directory}"),
            Self::PathFilter => "path:filter".to_owned(),
            Self::LockFile => "filename:lockfile".to_owned(),
            Self::MinifiedFile => "filename:minified".to_owned(),
            Self::BinaryExtension => "extension:binary".to_owned(),
            Self::ExtensionFilter => "extension:filter".to_owned(),
            Self::FileSize => "size:file".to_owned(),
            Self::TotalBytes => "size:total".to_owned(),
            Self::MaxFiles => "limit:max_files".to_owned(),
            Self::DuplicateOid => "dedup:oid".to_owned(),
            Self::BinaryContent => "content:binary".to_owned(),
            Self::ReadError => "content:read_error".to_owned(),
        }
    }
}

impl fmt::Display for SkipReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.label())
    }
}

/// One blob that passed selection, in scan order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedFile {
    /// Repository-relative path.
    pub path: String,
    /// Git blob object id.
    pub oid: String,
    /// Blob size reported by `git ls-tree`.
    pub size: u64,
    /// 0.3.0 path priority (`100` highest, `1` when unknown).
    pub priority: u32,
}

/// Outcome of selecting blobs from one `git ls-tree` listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// Selected blobs, ranked and truncated to `max_files`.
    pub files: Vec<SelectedFile>,
    /// Blobs rejected during selection, grouped by reason.
    pub skipped: BTreeMap<SkipReason, u64>,
    /// Number of blob entries in the listing (trees and submodules excluded).
    pub blobs_total: u64,
    /// Whether `max_files` truncated the selection.
    pub truncated: bool,
}

impl Selection {
    /// Total number of blobs rejected during selection.
    pub fn skipped_count(&self) -> u64 {
        self.skipped.values().sum()
    }
}

/// Select the blobs of `entries` that a built-in HEAD scan may read.
///
/// The result is ordered like 0.3.0 `shallow_scan.py`: descending path
/// priority, then ascending size, then ascending path. When the ranking exceeds
/// [`HeadConfig::max_files`] the tail is counted as [`SkipReason::MaxFiles`] and
/// [`Selection::truncated`] is set, which the scanner turns into a run-level
/// partial reason.
pub fn select_files(entries: &[TreeEntry], config: &HeadConfig) -> Selection {
    let mut selection = Selection::default();
    let mut ranked: Vec<(u32, u64, String, String)> = Vec::new();
    for entry in entries {
        if !entry.is_blob() {
            continue;
        }
        selection.blobs_total += 1;
        let size = entry.size.unwrap_or(0);
        if size > config.max_file_bytes {
            record_skip(&mut selection.skipped, SkipReason::FileSize, 1);
            continue;
        }
        if let Some(reason) = skip_reason(&entry.path, config) {
            record_skip(&mut selection.skipped, reason, 1);
            continue;
        }
        ranked.push((
            path_priority(&entry.path).max(1),
            size,
            entry.path.clone(),
            entry.oid.clone(),
        ));
    }
    ranked.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.cmp(&right.1))
            .then_with(|| left.2.cmp(&right.2))
    });
    if config.max_files > 0 && ranked.len() > config.max_files {
        let overflow = ranked.len() - config.max_files;
        record_skip(
            &mut selection.skipped,
            SkipReason::MaxFiles,
            overflow as u64,
        );
        ranked.truncate(config.max_files);
        selection.truncated = true;
    }
    selection.files = ranked
        .into_iter()
        .map(|(priority, size, path, oid)| SelectedFile {
            path,
            oid,
            size,
            priority,
        })
        .collect();
    selection
}

/// Add `amount` to one skip counter.
pub(crate) fn record_skip(
    counters: &mut BTreeMap<SkipReason, u64>,
    reason: SkipReason,
    amount: u64,
) {
    *counters.entry(reason).or_insert(0) += amount;
}

/// Why `path` must not be scanned, if it must not be.
///
/// Mirrors 0.3.0 `_skip_path` in the same order: include globs, skip globs,
/// skipped directories (with the `include_vendor` exemption), lock file names,
/// extension lists, binary extensions and minified bundles.
pub fn skip_reason(path: &str, config: &HeadConfig) -> Option<SkipReason> {
    let lowered = path.to_lowercase();
    if !config.include_paths.is_empty() && !matches_any(&lowered, &config.include_paths) {
        return Some(SkipReason::PathFilter);
    }
    if matches_any(&lowered, &config.skip_paths) {
        return Some(SkipReason::PathFilter);
    }
    if let Some(directory) = skipped_directory(&lowered) {
        let vendor_exempt = config.include_vendor && matches!(directory, "vendor" | "node_modules");
        if !vendor_exempt {
            return Some(SkipReason::PathDirectory(directory));
        }
    }
    let name = file_name(&lowered);
    if LOCK_FILES.contains(&name) {
        return Some(SkipReason::LockFile);
    }
    let extension = extension_with_dot(&lowered);
    let extension_without_dot = extension.trim_start_matches('.');
    // 0.3.0 builds the include set from non-empty configured values, so a value
    // such as `"."` normalises to `""` and still counts as an include filter.
    let included: Vec<String> = config
        .include_extensions
        .iter()
        .filter(|value| !value.is_empty())
        .map(|value| normalized_extension(value))
        .collect();
    if !included.is_empty()
        && !included
            .iter()
            .any(|value| value.as_str() == extension_without_dot)
    {
        return Some(SkipReason::ExtensionFilter);
    }
    if config
        .skip_extensions
        .iter()
        .any(|value| normalized_extension(value) == extension_without_dot)
    {
        return Some(SkipReason::ExtensionFilter);
    }
    if SKIP_EXTENSIONS.contains(&extension) {
        return Some(SkipReason::BinaryExtension);
    }
    if name.ends_with(".min.js") || name.ends_with(".min.css") {
        return Some(SkipReason::MinifiedFile);
    }
    None
}

/// 0.3.0 path priority: higher is scanned first.
///
/// Order matches the current Python `_path_priority`: tests and tabular data
/// first, then env/secret/config names, examples, configuration, source/docs,
/// and finally unknown extensions. Callers raise `0` to `1` in shallow mode.
pub fn path_priority(path: &str) -> u32 {
    let lowered = path.to_lowercase();
    let probe = format!("/{lowered}");
    let in_tests = [
        "/test/",
        "/tests/",
        "/__tests__/",
        "/spec/",
        "/specs/",
        "/fixtures/",
    ]
    .iter()
    .any(|part| probe.contains(part));
    let in_examples = ["/example/", "/examples/", "/sample/", "/samples/"]
        .iter()
        .any(|part| probe.contains(part));
    let extension = extension_with_dot(&lowered);
    if in_tests {
        return 10;
    }
    if matches!(extension, ".jsonl" | ".csv" | ".tsv") {
        return 10;
    }
    if HIGH_RISK_NAME.is_match(path) {
        return 100;
    }
    if in_examples {
        return 55;
    }
    if MEDIUM_RISK_EXTENSIONS.contains(&extension) {
        return 80;
    }
    if CODE_EXTENSIONS.contains(&extension) || TEXT_EXTENSIONS.contains(&extension) {
        const DEMOTED_NEEDLES: [&str; 4] = ["/readme", "readme.", "/docs/", "/doc/"];
        let demoted = DEMOTED_NEEDLES
            .iter()
            .any(|needle| lowered.contains(needle));
        return if demoted { 30 } else { 40 };
    }
    let name = file_name(&lowered);
    if matches!(
        name,
        "dockerfile" | "makefile" | ".npmrc" | ".pypirc" | ".netrc"
    ) {
        return 90;
    }
    0
}

/// The skipped directory segment a path walks through, if any.
fn skipped_directory(lowered_path: &str) -> Option<&'static str> {
    lowered_path.split('/').find_map(|segment| {
        SKIP_DIRECTORIES
            .iter()
            .find(|name| **name == segment)
            .copied()
    })
}

/// The lowercased file name of a POSIX-style relative path.
fn file_name(lowered_path: &str) -> &str {
    match lowered_path.rsplit_once('/') {
        Some((_directory, name)) => name,
        None => lowered_path,
    }
}

/// The last dot suffix of the file name including the dot, or `""`.
///
/// `PurePosixPath('.env').suffix` and `PurePosixPath('file.').suffix` are both
/// empty in Python, hence the explicit hidden-file and trailing-dot cases.
fn extension_with_dot(lowered_path: &str) -> &str {
    let name = file_name(lowered_path);
    match name.rfind('.') {
        Some(index) if index > 0 && index + 1 < name.len() => &name[index..],
        _ => "",
    }
}

/// Normalise one configured extension the way 0.3.0 does (`lower().lstrip('.')`).
fn normalized_extension(value: &str) -> String {
    value.trim_start_matches('.').to_lowercase()
}

/// Whether `lowered_path` matches any of the `fnmatch` patterns.
fn matches_any(lowered_path: &str, patterns: &[String]) -> bool {
    patterns
        .iter()
        .any(|pattern| glob_match(lowered_path, pattern))
}

/// One compiled `fnmatch` element.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    /// A literal character.
    Literal(char),
    /// `?`: exactly one character.
    AnyOne,
    /// `*`: any run of characters, `/` included.
    Star,
    /// `[seq]` or `[!seq]`.
    Class {
        /// Inclusive character ranges.
        ranges: Vec<(char, char)>,
        /// Whether the class is negated.
        negated: bool,
    },
}

/// Python `fnmatch.fnmatchcase(path.lower(), pattern.lower())`.
fn glob_match(lowered_path: &str, pattern: &str) -> bool {
    let tokens = compile_glob(pattern);
    let text: Vec<char> = lowered_path.chars().collect();
    let mut pattern_index = 0;
    let mut text_index = 0;
    // Position to resume from when a `*` has to swallow one more character.
    let mut star: Option<(usize, usize)> = None;
    loop {
        if pattern_index < tokens.len() {
            match &tokens[pattern_index] {
                Token::Star => {
                    star = Some((pattern_index + 1, text_index));
                    pattern_index += 1;
                    continue;
                }
                token => {
                    if text_index < text.len() && token_matches(token, text[text_index]) {
                        pattern_index += 1;
                        text_index += 1;
                        continue;
                    }
                }
            }
        } else if text_index == text.len() {
            return true;
        }
        match star {
            Some((resume_pattern, resume_text)) if resume_text < text.len() => {
                star = Some((resume_pattern, resume_text + 1));
                pattern_index = resume_pattern;
                text_index = resume_text + 1;
            }
            _ => return false,
        }
    }
}

fn token_matches(token: &Token, character: char) -> bool {
    match token {
        Token::Literal(expected) => *expected == character,
        Token::AnyOne => true,
        Token::Star => true,
        Token::Class { ranges, negated } => {
            let contained = ranges
                .iter()
                .any(|(low, high)| (*low..=*high).contains(&character));
            contained != *negated
        }
    }
}

/// Translate one `fnmatch` pattern into tokens.
fn compile_glob(pattern: &str) -> Vec<Token> {
    let characters: Vec<char> = pattern.to_lowercase().chars().collect();
    let mut tokens = Vec::with_capacity(characters.len());
    let mut index = 0;
    while index < characters.len() {
        match characters[index] {
            '*' => {
                tokens.push(Token::Star);
                index += 1;
            }
            '?' => {
                tokens.push(Token::AnyOne);
                index += 1;
            }
            '[' => match class_end(&characters, index + 1) {
                Some(end) => {
                    tokens.push(parse_class(&characters[index + 1..end]));
                    index = end + 1;
                }
                // An unterminated `[` is a literal, as in Python.
                None => {
                    tokens.push(Token::Literal('['));
                    index += 1;
                }
            },
            other => {
                tokens.push(Token::Literal(other));
                index += 1;
            }
        }
    }
    tokens
}

/// Index of the `]` closing a class that starts at `start`.
fn class_end(characters: &[char], start: usize) -> Option<usize> {
    let mut cursor = start;
    // `!`/`^` as the first character negates; `]` as the first character is a
    // literal member of the class.
    if cursor < characters.len() && (characters[cursor] == '!' || characters[cursor] == '^') {
        cursor += 1;
    }
    if cursor < characters.len() && characters[cursor] == ']' {
        cursor += 1;
    }
    while cursor < characters.len() {
        if characters[cursor] == ']' {
            return Some(cursor);
        }
        cursor += 1;
    }
    None
}

/// Parse the inside of a class (without the brackets) into ranges.
fn parse_class(members: &[char]) -> Token {
    let (negated, rest) = match members.split_first() {
        Some(('!', rest)) => (true, rest),
        _ => (false, members),
    };
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < rest.len() {
        let low = rest[cursor];
        let high = match rest.get(cursor + 1) {
            Some('-') => match rest.get(cursor + 2) {
                Some(high) => {
                    cursor += 3;
                    *high
                }
                None => {
                    cursor += 1;
                    low
                }
            },
            _ => {
                cursor += 1;
                low
            }
        };
        ranges.push((low, high));
    }
    Token::Class { ranges, negated }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use akc_git::{EntryKind, TreeEntry};

    use super::*;
    use crate::HeadConfig;

    fn entry(path: &str, size: u64) -> TreeEntry {
        TreeEntry {
            path: path.to_owned(),
            oid: format!("oid-{path}"),
            mode: 0o100644,
            size: Some(size),
            kind: EntryKind::Blob,
        }
    }

    fn reasons(selection: &Selection) -> BTreeMap<String, u64> {
        selection
            .skipped
            .iter()
            .fold(BTreeMap::new(), |mut acc, (reason, count)| {
                acc.insert(reason.label(), *count);
                acc
            })
    }

    #[test]
    fn skips_vendor_build_and_lock_paths() {
        let config = HeadConfig::default();
        let skipped = [
            "node_modules/pkg/index.js",
            "vendor/lib/config.env",
            "dist/bundle.js",
            "build/out.txt",
            "target/debug/app.rs",
            ".venv/lib/python.py",
            "package-lock.json",
            "Cargo.lock",
        ];
        for path in skipped {
            assert!(
                skip_reason(path, &config).is_some(),
                "{path} must be skipped"
            );
        }
        // Case-insensitive, like the 0.3.0 regex.
        assert!(skip_reason("NODE_MODULES/pkg/a.js", &config).is_some());
    }

    #[test]
    fn keeps_source_and_unknown_extensions() {
        let config = HeadConfig::default();
        for path in [
            "src/main.rs",
            "config/settings.env",
            "README.md",
            "weird.xyz",
        ] {
            assert_eq!(skip_reason(path, &config), None, "{path} must be kept");
        }
    }

    #[test]
    fn skips_binary_extensions_and_minified_bundles() {
        let config = HeadConfig::default();
        assert_eq!(
            skip_reason("assets/logo.png", &config),
            Some(SkipReason::BinaryExtension)
        );
        assert_eq!(
            skip_reason("assets/archive.bin", &config),
            Some(SkipReason::BinaryExtension)
        );
        assert_eq!(
            skip_reason("src/app.min.js", &config),
            Some(SkipReason::MinifiedFile)
        );
        assert_eq!(
            skip_reason("src/app.min.css", &config),
            Some(SkipReason::MinifiedFile)
        );
    }

    #[test]
    fn include_vendor_exempts_only_vendor_and_node_modules() {
        let config = HeadConfig {
            include_vendor: true,
            ..HeadConfig::default()
        };
        assert_eq!(skip_reason("vendor/lib/config.env", &config), None);
        assert_eq!(skip_reason("node_modules/pkg/index.js", &config), None);
        assert_eq!(
            skip_reason("dist/bundle.js", &config),
            Some(SkipReason::PathDirectory("dist"))
        );
    }

    #[test]
    fn honours_include_and_skip_globs_case_insensitively() {
        let config = HeadConfig {
            include_paths: vec!["Config/*".to_owned()],
            ..HeadConfig::default()
        };
        assert_eq!(skip_reason("config/settings.env", &config), None);
        assert_eq!(
            skip_reason("src/main.rs", &config),
            Some(SkipReason::PathFilter)
        );

        let config = HeadConfig {
            skip_paths: vec!["*.md".to_owned()],
            ..HeadConfig::default()
        };
        assert_eq!(
            skip_reason("README.MD", &config),
            Some(SkipReason::PathFilter)
        );
        assert_eq!(skip_reason("src/main.rs", &config), None);
    }

    #[test]
    fn honours_extension_lists() {
        let config = HeadConfig {
            include_extensions: vec![".env".to_owned(), "rs".to_owned()],
            ..HeadConfig::default()
        };
        assert_eq!(skip_reason("config/settings.env", &config), None);
        assert_eq!(skip_reason("src/main.rs", &config), None);
        assert_eq!(
            skip_reason("README.md", &config),
            Some(SkipReason::ExtensionFilter)
        );

        let config = HeadConfig {
            skip_extensions: vec!["md".to_owned()],
            ..HeadConfig::default()
        };
        assert_eq!(
            skip_reason("docs/readme.md", &config),
            Some(SkipReason::ExtensionFilter)
        );
    }

    #[test]
    fn locks_hidden_files_do_not_look_like_extensions() {
        assert_eq!(extension_with_dot(".env"), "");
        assert_eq!(extension_with_dot("a.b."), "");
        assert_eq!(extension_with_dot("dir/a.b"), ".b");
        assert_eq!(extension_with_dot("dir/.env"), "");
        assert_eq!(extension_with_dot("a.b.c"), ".c");
    }

    #[test]
    fn ranks_config_first_and_docs_tests_last() {
        assert_eq!(path_priority("config/settings.env"), 100);
        assert_eq!(path_priority("docker-compose.yml"), 100);
        assert_eq!(path_priority("secrets/prod.json"), 100);
        assert_eq!(path_priority("app.toml"), 80);
        assert_eq!(path_priority("src/main.rs"), 40);
        assert_eq!(path_priority("docs/readme.md"), 30);
        assert_eq!(path_priority("tests/fixtures/sample.ts"), 10);
        assert_eq!(path_priority("tests/secrets/prod.env"), 10);
        assert_eq!(path_priority("examples/app.js"), 55);
        assert_eq!(path_priority("data/keys.jsonl"), 10);
        assert_eq!(path_priority("weird.xyz"), 0);
        assert_eq!(path_priority("README.md"), 30);
    }

    #[test]
    fn does_not_treat_similar_words_as_high_risk() {
        assert_eq!(path_priority("secretive/notes.txt"), 40);
        assert_eq!(path_priority("keyboard/layout.rs"), 40);
        assert_eq!(path_priority("configurations/app.rs"), 40);
        assert_eq!(path_priority(".envrc"), 100);
        // The frozen regex anchors the alternative between `/` boundaries, so a
        // longer segment is not high risk.
        assert_eq!(path_priority(".envrc.local"), 0);
    }

    #[test]
    fn sorts_by_priority_then_size_then_path() {
        let entries = vec![
            entry("docs/readme.md", 5),
            entry("src/main.rs", 10),
            entry("config/settings.env", 50),
            entry("src/app.rs", 10),
        ];
        let selection = select_files(&entries, &HeadConfig::default());
        let paths: Vec<&str> = selection
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect();
        assert_eq!(
            paths,
            vec![
                "config/settings.env",
                "src/app.rs",
                "src/main.rs",
                "docs/readme.md"
            ]
        );
        assert_eq!(selection.blobs_total, 4);
        assert!(selection.skipped.is_empty());
        assert!(!selection.truncated);
    }

    #[test]
    fn counts_size_skips_before_path_skips() {
        let config = HeadConfig {
            max_file_bytes: 10,
            ..HeadConfig::default()
        };
        let entries = vec![
            entry("node_modules/pkg/index.js", 5),
            entry("big.txt", 11),
            entry("ok.txt", 3),
        ];
        let selection = select_files(&entries, &config);
        assert_eq!(selection.files.len(), 1);
        assert_eq!(selection.files[0].path, "ok.txt");
        let counts = reasons(&selection);
        assert_eq!(counts.get("path:node_modules"), Some(&1));
        assert_eq!(counts.get("size:file"), Some(&1));
        assert_eq!(selection.skipped_count(), 2);
    }

    #[test]
    fn truncates_to_max_files_and_reports_it() {
        let config = HeadConfig {
            max_files: 2,
            ..HeadConfig::default()
        };
        let entries = vec![entry("a.rs", 1), entry("b.rs", 1), entry("c.rs", 1)];
        let selection = select_files(&entries, &config);
        assert_eq!(selection.files.len(), 2);
        assert!(selection.truncated);
        assert_eq!(reasons(&selection).get("limit:max_files"), Some(&1));
    }

    #[test]
    fn test_fixture_config_does_not_outrank_application_code_under_a_cap() {
        let config = HeadConfig {
            max_files: 1,
            ..HeadConfig::default()
        };
        let entries = vec![
            entry("tests/fixtures/secrets.json", 5),
            entry("src/handler.ts", 10),
        ];
        let selection = select_files(&entries, &config);
        assert_eq!(
            selection.files[0].path, "src/handler.ts",
            "the Python policy ranks test fixtures at 10 and application code at 40"
        );
        assert_eq!(selection.files[0].priority, 40);
        assert!(selection.truncated);
    }

    #[test]
    fn ignores_trees_and_submodules() {
        let mut tree = entry("src", 0);
        tree.kind = EntryKind::Tree;
        let mut submodule = entry("vendor/lib", 0);
        submodule.kind = EntryKind::Commit;
        submodule.size = None;
        let selection = select_files(&[tree, submodule], &HeadConfig::default());
        assert_eq!(selection.blobs_total, 0);
        assert!(selection.files.is_empty());
    }

    #[test]
    fn glob_matching_matches_python_fnmatch() {
        assert!(glob_match("a/b.md", "*.md"));
        assert!(glob_match("a/b.md", "a/*"));
        assert!(glob_match("abc", "a?c"));
        assert!(glob_match("abc", "[a-c]bc"));
        assert!(!glob_match("abc", "[!a-c]bc"));
        assert!(glob_match("a]c", "a[]]c"));
        assert!(glob_match("a-c", "a[]-]c"));
        assert!(glob_match("[x]", "[[]x]"));
        assert!(glob_match("abc", "abc"));
        assert!(!glob_match("abcd", "abc"));
        assert!(!glob_match("abc", "abcd"));
        assert!(glob_match("", "*"));
        assert!(glob_match("abc", "[a-c][a-c][a-c]"));
        // Unterminated bracket is a literal `[`.
        assert!(glob_match("[abc", "[abc"));
        // `^` is a literal class member in Python, not a negation.
        assert!(glob_match("^", "[^a]"));
        assert!(!glob_match("b", "[^a]"));
    }
}
