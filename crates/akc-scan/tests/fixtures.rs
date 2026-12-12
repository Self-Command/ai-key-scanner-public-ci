//! Head-scan expectations for the generated control fixtures.
//!
//! Every expectation is read from `fixtures/repos/expected-candidates.json`, so
//! the fixture and the scanner cannot drift: the JSON is the machine-readable
//! contract frozen by Task 0.4.
//!
//! The generated repositories are git-ignored build output. When they are
//! absent (a fresh checkout without the generator run) each test prints why it
//! skipped instead of failing.

mod common;

use std::collections::BTreeMap;

use akc_core::models::Candidate;
use akc_git::{CloneOptions, GitCache};
use akc_scan::{HeadConfig, HeadScanResult, HeadScanner};
use common::{
    anthropic_prefix, derive_key, expected_candidates, generated_repo, missing_fixture,
    openai_prefix, request,
};

/// Prefix used by the seed named `key_ref` in the fixture contract.
fn prefix_for(key_ref: &str) -> Option<String> {
    match key_ref {
        "head" | "binary_node" | "binary_dist" | "binary_vendor" | "binary_lock"
        | "binary_oversize" => Some(openai_prefix()),
        "history" | "fake_test" => Some(anthropic_prefix()),
        _ => None,
    }
}

fn scan_fixture(name: &str, config: HeadConfig) -> Option<HeadScanResult> {
    let Some(path) = generated_repo(name) else {
        eprintln!("{}", missing_fixture(name));
        return None;
    };
    let cache = tempfile::tempdir().expect("create cache directory");
    let cache = GitCache::new(cache.path().join("cache"));
    let scanner = HeadScanner::new(config).expect("frozen rules load");
    let request = request(&path, &format!("owner/{name}"));
    let result = scanner
        .scan_repo(&cache, &request, &CloneOptions::default())
        .expect("scan the fixture repository");
    Some(result)
}

fn head_entries<'a>(expected: &'a serde_json::Value, repo: &str) -> &'a Vec<serde_json::Value> {
    expected["repos"][repo]["head"]
        .as_array()
        .expect("head expectation array")
}

fn expected_count(expected: &serde_json::Value, repo: &str, field: &str) -> u64 {
    expected["repos"][repo]["expected"][field]
        .as_u64()
        .unwrap_or_else(|| panic!("expected.{field} for {repo}"))
}

/// Find the one finding that matches `path`/`line`/`provider`.
fn finding<'a>(findings: &'a [Candidate], path: &str, line: u64, provider: &str) -> &'a Candidate {
    findings
        .iter()
        .find(|candidate| {
            candidate.path == path && candidate.line == line && candidate.provider == provider
        })
        .unwrap_or_else(|| {
            let paths: Vec<(&str, u64)> = findings
                .iter()
                .map(|candidate| (candidate.path.as_str(), candidate.line))
                .collect();
            panic!("no finding at {path}:{line} for {provider:?}; got {paths:?}")
        })
}

/// The exact fixture key for one expectation entry, unless it is a placeholder.
fn expected_key(expected: &serde_json::Value, entry: &serde_json::Value) -> Option<String> {
    let key_ref = entry["key_ref"].as_str().expect("key_ref");
    let prefix = prefix_for(key_ref)?;
    let seed = expected["seeds"][key_ref]
        .as_str()
        .unwrap_or_else(|| panic!("seed for {key_ref}"));
    Some(derive_key(&prefix, seed))
}

fn string_list(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().expect("string").to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Assert every documented expectation of `repo` against one scan.
fn assert_expected(repo: &str, result: &HeadScanResult) {
    let expected = expected_candidates();
    let entries = head_entries(&expected, repo);

    assert_eq!(
        result.findings.len() as u64,
        expected_count(&expected, repo, "head_raw_candidates"),
        "{repo}: raw candidate count"
    );
    assert_eq!(
        result.survivors().count() as u64,
        expected_count(&expected, repo, "head_survivors"),
        "{repo}: survivor count"
    );

    for entry in entries {
        let path = entry["path"].as_str().expect("path").to_owned();
        let line = entry["line"].as_u64().expect("line");
        let provider = entry["provider"].as_str().expect("provider").to_owned();
        let candidate = finding(&result.findings, &path, line, &provider);

        assert_eq!(
            candidate.key_type,
            entry["key_type"].as_str().expect("key_type"),
            "{repo}: {path}:{line} key_type"
        );
        assert_eq!(
            candidate.scope,
            entry["scope"].as_str().expect("scope"),
            "{repo}: {path}:{line} scope"
        );
        assert_eq!(
            candidate.status,
            entry["status"].as_str().expect("status"),
            "{repo}: {path}:{line} status"
        );
        assert_eq!(
            candidate.match_reason,
            entry["match_reason"].as_str().expect("match_reason"),
            "{repo}: {path}:{line} match_reason"
        );
        let expected_confidence = entry["confidence"].as_f64().expect("confidence");
        assert!(
            (candidate.confidence - expected_confidence).abs() < 1e-9,
            "{repo}: {path}:{line} confidence {} != {expected_confidence}",
            candidate.confidence
        );
        if let Some(reasons) = entry.get("reasons") {
            assert_eq!(
                candidate.reasons,
                string_list(reasons),
                "{repo}: {path}:{line} reasons"
            );
        }

        if let Some(key) = expected_key(&expected, entry) {
            assert_eq!(
                candidate.raw_key, key,
                "{repo}: {path}:{line} raw key must match the seed derivation"
            );
        }
        // Whatever the key is, it must be masked on every reporting path.
        assert!(
            !candidate.redacted_line_text.contains(&candidate.raw_key),
            "{repo}: {path}:{line} redacted line must not contain the raw key"
        );
        assert!(
            candidate.line_text.contains(&candidate.raw_key),
            "{repo}: {path}:{line} line_text must be the raw matching line"
        );
        assert_eq!(candidate.repo, format!("owner/{repo}"));
        assert_eq!(candidate.repo_source, "keyword");
        assert!(!candidate.blob_oid.is_empty(), "blob oid must be recorded");
        assert!(!candidate.is_canary);
    }
}

#[test]
fn head_key_repo_reports_the_documented_candidate() {
    let Some(result) = scan_fixture("head-key-repo", HeadConfig::default()) else {
        return;
    };
    assert_expected("head-key-repo", &result);
    assert!(!result.is_partial(), "a small fixture must not be partial");
    assert!(!result.is_large_repo);
    assert_eq!(
        result.stats.blobs_total, 4,
        ".gitattributes, README, config/settings.env, src/main.rs"
    );
    assert_eq!(result.stats.blobs_scanned, 4);
    assert_eq!(result.stats.blobs_skipped, 0);
    assert!(result.stats.bytes_scanned > 0);
    assert_eq!(result.stats.raw_candidates, 1);
    assert_eq!(result.stats.survivors, 1);
    assert_eq!(result.stats.unique_survivors, 1);
    assert_eq!(result.stats.findings, 1);
    // The rule engine produces several hits for one key (structured prefix plus
    // the generic `sk-` rules); deduplication must keep exactly one candidate.
    assert_eq!(result.findings.len(), 1);
}

#[test]
fn fake_key_repo_matches_the_expected_candidate_table() {
    let Some(result) = scan_fixture("fake-key-repo", HeadConfig::default()) else {
        return;
    };
    assert_expected("fake-key-repo", &result);
    assert!(!result.is_partial());

    // Three placeholders are labelled and dropped; the valid test-fixture key is
    // context-suspect but survives.
    let by_path: BTreeMap<&str, &Candidate> = result
        .findings
        .iter()
        .map(|candidate| (candidate.path.as_str(), candidate))
        .collect();
    assert_eq!(
        by_path["config/example.env"].candidate_class, "CONFIRMED_FAKE",
        "a placeholder word is a key-level fake"
    );
    assert_eq!(by_path["config/example.env"].key_verdict, "PLACEHOLDER");
    assert!(
        by_path["config/example.env"].is_dropped(),
        "PLACEHOLDER must not survive"
    );

    let test_fixture = by_path["tests/fixtures/sample.ts"];
    assert_eq!(test_fixture.status, "UNVERIFIED");
    assert_eq!(test_fixture.candidate_class, "CONTEXT_SUSPECT");
    assert_eq!(test_fixture.key_verdict, "FORMAT_VALID");
    assert_eq!(test_fixture.context_class, "TEST_FIXTURE");
    assert!(
        test_fixture
            .context_flags
            .iter()
            .any(|flag| flag == "test_fixture_path")
    );
    assert!(
        !test_fixture.is_dropped(),
        "a test path must not drop a candidate"
    );

    let survivors: Vec<&str> = result
        .survivors()
        .map(|candidate| candidate.path.as_str())
        .collect();
    assert_eq!(survivors, vec!["tests/fixtures/sample.ts"]);
    assert_eq!(result.stats.blobs_skipped, 0);
}

#[test]
fn binary_large_repo_skips_every_planted_key() {
    let Some(result) = scan_fixture("binary-large-repo", HeadConfig::default()) else {
        return;
    };
    assert_expected("binary-large-repo", &result);
    assert!(
        result.findings.is_empty(),
        "every key sits in a skipped path"
    );
    assert!(
        !result.is_partial(),
        "skips are ordinary, not a budget shortfall"
    );

    // 12 blobs: 8 skipped by the documented rules, 4 ordinary text files read.
    assert_eq!(result.stats.blobs_total, 12);
    assert_eq!(result.stats.blobs_scanned, 4);
    assert_eq!(result.stats.blobs_skipped, 8);

    let skips = &result.stats.blob_skip_reasons;
    let expected_skips = BTreeMap::from([
        ("path:node_modules".to_owned(), 2),
        ("path:dist".to_owned(), 1),
        ("path:vendor".to_owned(), 1),
        ("filename:lockfile".to_owned(), 1),
        ("extension:binary".to_owned(), 2),
        ("size:file".to_owned(), 1),
    ]);
    assert_eq!(skips, &expected_skips);
}

#[test]
fn include_vendor_reads_the_vendor_and_node_modules_keys() {
    let config = HeadConfig {
        include_vendor: true,
        ..HeadConfig::default()
    };
    let Some(result) = scan_fixture("binary-large-repo", config) else {
        return;
    };
    let mut paths: Vec<&str> = result
        .findings
        .iter()
        .map(|candidate| candidate.path.as_str())
        .collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        vec![
            "node_modules/example-package/index.js",
            "vendor/lib/config.env"
        ]
    );
    assert!(
        result
            .findings
            .iter()
            .all(|candidate| candidate.status == "UNVERIFIED")
    );
    assert_eq!(result.stats.blobs_skipped, 5);
    assert_eq!(
        result.stats.blob_skip_reasons.get("path:node_modules"),
        None,
        "the vendor exemption must clear the directory skip"
    );
}

#[test]
fn clean_repo_scans_without_candidates() {
    let Some(result) = scan_fixture("clean-repo", HeadConfig::default()) else {
        return;
    };
    assert_expected("clean-repo", &result);
    assert!(result.findings.is_empty());
    assert!(
        result.stats.blobs_total > 0,
        "the clean repo still has files"
    );
    assert_eq!(result.stats.blobs_skipped, 0);
    assert!(result.stats.bytes_scanned > 0);
    assert!(result.stats.raw_candidates == 0);
}

#[test]
fn expected_candidates_json_matches_every_head_scan() {
    for repo in [
        "clean-repo",
        "head-key-repo",
        "fake-key-repo",
        "binary-large-repo",
    ] {
        let Some(result) = scan_fixture(repo, HeadConfig::default()) else {
            return;
        };
        assert_expected(repo, &result);
    }
}

#[test]
fn history_key_repo_head_scan_is_empty() {
    // The fixture's only key lives in the parent commit, so a HEAD scan must not
    // see it; the full-history scanner owns that case.
    let Some(result) = scan_fixture("history-key-repo", HeadConfig::default()) else {
        return;
    };
    assert_expected("history-key-repo", &result);
    assert!(result.findings.is_empty());
}

#[test]
fn cached_scan_rejects_a_history_tier_directory() {
    let Some(path) = generated_repo("clean-repo") else {
        eprintln!("{}", missing_fixture("clean-repo"));
        return;
    };
    let cache_dir = tempfile::tempdir().expect("cache dir");
    let cache = GitCache::new(cache_dir.path().join("cache"));
    let history = cache
        .ensure(
            akc_git::CacheTier::History,
            &common::file_url(&path),
            &CloneOptions::default(),
        )
        .expect("history mirror");
    let scanner = akc_scan::HeadScanner::new(HeadConfig::default()).expect("rules load");
    let error = scanner
        .scan_cached(&history, &request(&path, "owner/clean-repo"))
        .expect_err("a history-tier cache must not be scanned as HEAD");
    assert!(matches!(error, akc_scan::ScanError::NotHeadTier { .. }));
}
