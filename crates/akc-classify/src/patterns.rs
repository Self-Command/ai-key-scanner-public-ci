//! Path-context classification from `candidate-policy-v5`.

use std::sync::LazyLock;

use regex::RegexBuilder;

use crate::config::FakeFilterConfig;
use crate::ContextClass;

static TEST_FIXTURE_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(^|/)(testdata|tests?|__tests__|specs?|fixtures?)(/|$)|(_test\.(go|py|js|ts|tsx|java|rb|rs)$)|(\.(test|spec)\.(js|ts|tsx|py|go|java|rb|rs)$)|((^|/)test[^/]*\.(py|js|ts|tsx|rs|go|java|kt|php|rb)$)|((^|/)tests?\.(py|js|ts|tsx|rs|go|java|kt|php|rb)$)",
    )
    .expect("test fixture regex")
});

static EXAMPLE_FILE_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(^|/)(\.env\.(example|sample|template|dist|defaults?)([._-].*)?$|[^/]+\.(example|sample|template|dist)([._-].*)?$|example\.env$|testing_utils?(\.[a-z0-9]+)?|test_utils?(\.[a-z0-9]+)?)$",
    )
    .expect("example file regex")
});

static BUILD_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)(^|/)(build|dist|target|classes|bin/|out/|\.next|coverage)(/|$)")
        .expect("build path regex")
});

static DOC_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(^|/)(readme|docs?|documentation|site/public|public/static)(/|\.|$)|\.(md|mdx|rst)$",
    )
    .expect("doc path regex")
});

static SUSPICIOUS_PATH: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(^|/)(demo|demos|sample|samples|example|examples|mock|mocks|backup|backups|archive|legacy|tmp|temp)(/|\.|$)",
    )
    .expect("suspicious path regex")
});

/// Return the context class, flags and confidence penalty.
pub(crate) fn classify_context(
    path: &str,
    config: &FakeFilterConfig,
) -> (ContextClass, Vec<String>, f64) {
    if path.is_empty() {
        return (ContextClass::None, Vec::new(), 0.0);
    }
    if config.extra_path_patterns.iter().any(|pattern| {
        RegexBuilder::new(pattern)
            .case_insensitive(true)
            .build()
            .is_ok_and(|regex| regex.is_match(path))
    }) {
        return (
            ContextClass::Suspicious,
            vec!["custom_path".to_owned()],
            0.30,
        );
    }
    if config.include_test_candidates {
        return (ContextClass::None, Vec::new(), 0.0);
    }
    if TEST_FIXTURE_PATH.is_match(path) {
        return (
            ContextClass::TestFixture,
            vec!["test_fixture_path".to_owned()],
            0.30,
        );
    }
    if EXAMPLE_FILE_PATH.is_match(path) {
        return (
            ContextClass::Example,
            vec!["example_file_path".to_owned()],
            0.30,
        );
    }
    if BUILD_PATH.is_match(path) {
        return (ContextClass::Build, vec!["build_path".to_owned()], 0.20);
    }
    if DOC_PATH.is_match(path) {
        return (ContextClass::Doc, vec!["doc_path".to_owned()], 0.20);
    }
    if SUSPICIOUS_PATH.is_match(path) {
        return (
            ContextClass::Suspicious,
            vec!["suspicious_path".to_owned()],
            0.25,
        );
    }
    (ContextClass::None, Vec::new(), 0.0)
}
