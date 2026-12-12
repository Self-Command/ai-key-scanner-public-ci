//! Behaviour of the built-in HEAD scanner that does not depend on the generated
//! control fixtures: line numbers, budgets, partial runs, binary content,
//! deduplication and empty repositories.
//!
//! Every repository here is created by the test, so these cases run in any
//! checkout.

mod common;

use std::collections::BTreeMap;

use akc_git::{CacheTier, CloneOptions, GitCache, is_shallow};
use akc_scan::{HeadConfig, HeadScanResult, PartialReason, ScanError, is_probably_text};
use common::{TempRepo, request, scanner, valid_key};

fn one_key(total_lines: usize, key_line: usize) -> String {
    key_file(total_lines, key_line, "filler")
}

/// A file with one valid key on `key_line`, plus a `tag` comment so two files
/// never share a blob object id (which the scanner reads only once).
fn key_file(total_lines: usize, key_line: usize, tag: &str) -> String {
    let key = valid_key();
    let mut text = String::new();
    for line in 1..=total_lines {
        if line == key_line {
            text.push_str(&format!("OPENAI_API_KEY={key}\n"));
        } else {
            text.push_str(&format!("// filler line {line}\n"));
        }
    }
    text.push_str(&format!("// {tag}\n"));
    text
}

fn scan(repo: &TempRepo, config: HeadConfig) -> HeadScanResult {
    scanner(config)
        .scan_dir(repo.path(), &request(repo.path(), "owner/temp-repo"))
        .expect("scan the temporary repository")
}

fn config_with_room() -> HeadConfig {
    // Wide budgets so only the rule under test can skip a blob.
    HeadConfig {
        max_file_bytes: 1024 * 1024,
        max_total_bytes: 16 * 1024 * 1024,
        ..HeadConfig::default()
    }
}

#[test]
fn line_numbers_and_line_text_handle_multibyte_and_crlf() {
    let repo = TempRepo::new();
    let key = valid_key();

    // Byte offsets must drive the line number: every CJK character is three
    // bytes, so a char-index implementation would report the wrong line.
    let mut env = String::new();
    for line in 1..=12 {
        env.push_str(&format!("# ascii preamble line {line}\n"));
    }
    env.push_str("# 密钥配置说明\n");
    env.push_str(&format!("OPENAI_API_KEY={key}\n"));
    env.push_str("# tail\n");
    assert!(
        is_probably_text(env.as_bytes()),
        "the sample must count as text: 0.3.0 measures printable bytes"
    );
    repo.write("config/settings.env", &env);

    // CRLF line endings: the stored blob keeps them, the line text must not.
    let crlf = format!("// first\r\n// second\r\nconst KEY: &str = \"{key}\";\r\n");
    repo.write(".gitattributes", "* -text\n");
    repo.write("src/crlf.rs", crlf.as_bytes());
    repo.commit("fixture");

    let result = scan(&repo, config_with_room());
    assert_eq!(result.findings.len(), 2, "one key per file");

    let env_finding = result
        .findings
        .iter()
        .find(|candidate| candidate.path == "config/settings.env")
        .expect("settings.env finding");
    assert_eq!(
        env_finding.line, 14,
        "the key follows 13 preamble/comment lines"
    );
    assert_eq!(
        env_finding.line_text,
        format!("OPENAI_API_KEY={key}"),
        "the whole raw line is kept"
    );
    assert!(!env_finding.redacted_line_text.contains(&key));
    assert!(
        env_finding
            .redacted_line_text
            .starts_with("OPENAI_API_KEY=")
    );

    let crlf_finding = result
        .findings
        .iter()
        .find(|candidate| candidate.path == "src/crlf.rs")
        .expect("crlf.rs finding");
    assert_eq!(crlf_finding.line, 3);
    assert!(
        !crlf_finding.line_text.contains('\r'),
        "CR must be stripped like Python's str.strip()"
    );
    assert_eq!(
        crlf_finding.line_text,
        format!("const KEY: &str = \"{key}\";")
    );
}

#[test]
fn max_files_truncation_is_a_run_level_partial() {
    let repo = TempRepo::new();
    for index in 0..5 {
        // Distinct tags keep the blob object ids distinct; otherwise only one
        // blob would be read and this test would measure OID deduplication.
        repo.write(
            &format!("src/f{index}.rs"),
            key_file(2, 1, &format!("f{index}")),
        );
    }
    repo.commit("fixture");

    let config = HeadConfig {
        max_files: 2,
        ..config_with_room()
    };
    let result = scan(&repo, config);
    assert_eq!(
        result.findings.len(),
        2,
        "only the two ranked files are read"
    );
    assert_eq!(result.stats.blobs_total, 5);
    assert_eq!(result.stats.blobs_scanned, 2);
    assert_eq!(result.stats.blobs_skipped, 3);
    assert_eq!(
        result.stats.blob_skip_reasons.get("limit:max_files"),
        Some(&3)
    );
    assert_eq!(result.partial_reasons, vec![PartialReason::MaxFiles]);
    assert!(result.is_partial());
}

#[test]
fn total_byte_budget_is_a_run_level_partial() {
    let repo = TempRepo::new();
    // Three identical-size files with distinct blobs: ranking is priority, size,
    // then path, so the scan order is a, b, c.
    let contents = [
        key_file(2, 1, "aaaa"),
        key_file(2, 1, "bbbb"),
        key_file(2, 1, "cccc"),
    ];
    let size = contents[0].len() as u64;
    assert!(contents.iter().all(|content| content.len() as u64 == size));
    for (name, content) in ["src/a.rs", "src/b.rs", "src/c.rs"].iter().zip(&contents) {
        repo.write(name, content);
    }
    repo.commit("fixture");

    let config = HeadConfig {
        max_total_bytes: 2 * size + size / 2,
        ..config_with_room()
    };
    let result = scan(&repo, config);
    assert_eq!(result.findings.len(), 2);
    assert_eq!(result.stats.blobs_scanned, 2);
    assert_eq!(result.stats.bytes_scanned, 2 * size);
    assert_eq!(result.stats.blob_skip_reasons.get("size:total"), Some(&1));
    assert_eq!(result.partial_reasons, vec![PartialReason::TotalBytes]);
}

#[test]
fn binary_content_is_skipped_and_counted() {
    let repo = TempRepo::new();
    let key = valid_key();
    // NUL bytes in the first 4 KiB make this a binary blob.
    let mut payload = format!("OPENAI_API_KEY={key}\n").into_bytes();
    payload.extend_from_slice(&[0u8, 1, 2, 3, 0, 4]);
    repo.write("assets/payload.txt", &payload);
    repo.write("src/main.rs", "fn main() {}\n");
    repo.commit("fixture");

    let result = scan(&repo, config_with_room());
    assert!(
        result.findings.is_empty(),
        "binary content must never match"
    );
    assert_eq!(result.stats.blobs_total, 2);
    assert_eq!(result.stats.blobs_scanned, 1);
    assert_eq!(
        result.stats.blob_skip_reasons.get("content:binary"),
        Some(&1)
    );
    assert!(
        !result.is_partial(),
        "a binary skip is not a budget shortfall"
    );
}

#[test]
fn per_file_size_cap_skips_before_reading() {
    let repo = TempRepo::new();
    repo.write("big.txt", one_key(4, 2));
    repo.commit("fixture");

    let config = HeadConfig {
        max_file_bytes: 32,
        ..config_with_room()
    };
    let result = scan(&repo, config);
    assert!(result.findings.is_empty());
    assert_eq!(result.stats.blobs_scanned, 0);
    assert_eq!(result.stats.blob_skip_reasons.get("size:file"), Some(&1));
    assert!(!result.is_partial());
}

#[test]
fn path_and_extension_filters_are_counted() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", one_key(3, 2));
    repo.write("config/app.env", one_key(3, 2));
    repo.commit("fixture");

    let config = HeadConfig {
        skip_paths: vec!["*.md".to_owned()],
        ..config_with_room()
    };
    let result = scan(&repo, config);
    let paths: Vec<&str> = result
        .findings
        .iter()
        .map(|candidate| candidate.path.as_str())
        .collect();
    assert_eq!(paths, vec!["config/app.env"]);
    assert_eq!(result.stats.blob_skip_reasons.get("path:filter"), Some(&1));
    assert_eq!(result.stats.blobs_skipped, 1);

    let config = HeadConfig {
        include_extensions: vec!["env".to_owned()],
        ..config_with_room()
    };
    let result = scan(&repo, config);
    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.findings[0].path, "config/app.env");
    assert_eq!(
        result.stats.blob_skip_reasons.get("extension:filter"),
        Some(&1)
    );
}

#[test]
fn duplicate_occurrences_are_deduplicated_by_key_path_line_blob() {
    let repo = TempRepo::new();
    let key = valid_key();
    // The same key twice on one line collapses into one candidate: several rules
    // match the same text and the dedup key has no column component.
    repo.write(
        "src/one_line.rs",
        format!("OPENAI_API_KEY={key} OPENAI_API_KEY={key}\n"),
    );
    // The same key on two lines is two candidates: `line` is part of the key.
    repo.write(
        "src/two_lines.rs",
        format!("OPENAI_API_KEY={key}\nOPENAI_API_KEY={key}\n"),
    );
    repo.commit("fixture");

    let result = scan(&repo, config_with_room());
    assert_eq!(result.findings.len(), 3);
    let mut per_path: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    for candidate in &result.findings {
        per_path
            .entry(candidate.path.as_str())
            .or_default()
            .push(candidate.line);
    }
    assert_eq!(per_path["src/one_line.rs"], vec![1]);
    assert_eq!(per_path["src/two_lines.rs"], vec![1, 2]);
    // The two line-1 hits are the same occurrence as far as `ScanStats` is
    // concerned (repo, path, line, raw_key); unique fingerprints still count 1.
    assert_eq!(result.stats.findings, 3);
    assert_eq!(result.stats.unique_survivors, 1);
}

#[test]
fn invalid_utf8_is_decoded_lossily() {
    let repo = TempRepo::new();
    let key = valid_key();
    // Latin-1 source: 0xE9 is not valid UTF-8 but the blob is still printable
    // text, so it must be scanned with lossy decoding instead of skipped.
    const PADDING_LINES: usize = 20;
    let mut content = b"// caf".to_vec();
    content.push(0xE9);
    content.extend_from_slice(b" comment\n");
    for _ in 0..PADDING_LINES {
        content.extend_from_slice(b"// ascii padding keeps the printable ratio up\n");
    }
    content.extend_from_slice(format!("OPENAI_API_KEY={key}\n").as_bytes());
    assert!(
        is_probably_text(&content),
        "0xE9 alone must not mark it binary"
    );
    repo.write("config/latin1.env", &content);
    repo.commit("fixture");

    let result = scan(&repo, config_with_room());
    assert_eq!(
        result.findings.len(),
        1,
        "the key after the bad byte is found"
    );
    let candidate = &result.findings[0];
    assert_eq!(candidate.line, (PADDING_LINES + 2) as u64);
    assert_eq!(candidate.line_text, format!("OPENAI_API_KEY={key}"));
}

#[test]
fn scan_repo_uses_the_head_cache_tier() {
    let repo = TempRepo::new();
    repo.write("config/settings.env", one_key(2, 2));
    repo.commit("fixture");

    let cache_dir = tempfile::tempdir().expect("cache dir");
    let cache = GitCache::new(cache_dir.path().join("cache"));
    let scanner = scanner(config_with_room());
    let request = request(repo.path(), "owner/temp-repo");
    let url = request.repo.resolved_clone_url();

    let first = scanner
        .scan_repo(&cache, &request, &CloneOptions::default())
        .expect("first scan");
    assert_eq!(first.findings.len(), 1);

    let cached = cache.path_for(CacheTier::Head, &url);
    assert!(
        cached.join(".git").is_dir(),
        "the head tier is a worktree clone"
    );
    assert!(
        is_shallow(&cached).expect("shallow probe"),
        "the head tier must be a shallow clone"
    );
    assert!(
        !cached.join("HEAD").is_file(),
        "a head cache is not a bare mirror"
    );

    let second = scanner
        .scan_repo(&cache, &request, &CloneOptions::default())
        .expect("second scan");
    assert_eq!(second.findings.len(), 1);
    assert_eq!(
        first.findings[0].blob_oid, second.findings[0].blob_oid,
        "the reused cache must produce the same blob ids"
    );
}

#[test]
fn identical_blobs_are_read_once() {
    let repo = TempRepo::new();
    let content = one_key(2, 1);
    repo.write("src/a.rs", &content);
    // Same bytes, same object id: the ranking scans `src/a.rs` and skips this.
    repo.write("src/b.rs", &content);
    repo.commit("fixture");

    let result = scan(&repo, config_with_room());
    assert_eq!(
        result.findings.len(),
        1,
        "only the first ranked path is read"
    );
    assert_eq!(result.stats.blobs_total, 2);
    assert_eq!(result.stats.blobs_scanned, 1);
    assert_eq!(result.stats.blob_skip_reasons.get("dedup:oid"), Some(&1));
}

#[test]
fn canary_keys_are_flagged_and_counted() {
    let repo = TempRepo::new();
    let key = valid_key();
    repo.write("config/canary.env", format!("OPENAI_API_KEY={key}\n"));
    repo.commit("fixture");

    let result = scanner(config_with_room())
        .with_canary_keys([key.as_str()])
        .scan_dir(repo.path(), &request(repo.path(), "owner/temp-repo"))
        .expect("scan");
    assert_eq!(result.findings.len(), 1);
    assert!(result.findings[0].is_canary);
    assert_eq!(result.stats.canary_expected, 1);
    assert_eq!(result.stats.canary_found(), 1);
    assert!((result.stats.canary_recall() - 1.0).abs() < f64::EPSILON);
}

#[test]
fn min_confidence_downgrades_a_test_path_candidate() {
    let repo = TempRepo::new();
    let key = valid_key();
    repo.write(
        "tests/fixtures/sample.ts",
        format!("export const apiKey = \"{key}\";\n"),
    );
    repo.commit("fixture");

    let result = scan(&repo, config_with_room());
    assert_eq!(result.findings.len(), 1);
    let candidate = &result.findings[0];
    assert_eq!(candidate.status, "UNVERIFIED");
    assert_eq!(candidate.context_class, "TEST_FIXTURE");
    assert!((candidate.confidence - 0.65).abs() < 1e-9);

    let result = scanner(config_with_room())
        .with_min_confidence(0.7)
        .scan_dir(repo.path(), &request(repo.path(), "owner/temp-repo"))
        .expect("scan");
    let candidate = &result.findings[0];
    assert_eq!(candidate.status, "LOW_CONFIDENCE");
    assert!(
        candidate
            .reasons
            .contains(&"below_min_confidence".to_owned())
    );
    assert!(candidate.is_dropped());
    assert_eq!(result.survivors().count(), 0);
}

#[test]
fn empty_repository_scans_to_nothing() {
    let repo = TempRepo::new();
    repo.commit("empty");
    let result = scan(&repo, config_with_room());
    assert!(result.findings.is_empty());
    assert_eq!(result.stats.blobs_total, 0);
    assert_eq!(result.stats.blobs_scanned, 0);
    assert!(!result.is_partial());
    assert_eq!(result.stats.repos_scanned, 1);
}

#[test]
fn repository_without_commits_is_an_error() {
    let repo = TempRepo::new();
    let error = scanner(config_with_room())
        .scan_dir(repo.path(), &request(repo.path(), "owner/temp-repo"))
        .expect_err("an unborn HEAD cannot be listed");
    assert!(matches!(error, ScanError::Git(_)), "got {error:?}");
}

#[test]
fn scan_request_metadata_reaches_candidates() {
    let repo = TempRepo::new();
    repo.write("config/settings.env", one_key(2, 2));
    repo.commit("fixture");

    let mut request = request(repo.path(), "owner/temp-repo");
    request.repo.metadata.insert(
        "discovery_query".to_owned(),
        serde_json::Value::String("deepseek api key".to_owned()),
    );
    let result = scanner(config_with_room())
        .scan_dir(repo.path(), &request)
        .expect("scan");
    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.findings[0].discovery_query, "deepseek api key");
    assert_eq!(result.findings[0].repo, "owner/temp-repo");
    assert_eq!(result.findings[0].scope, "head");
    assert_eq!(result.findings[0].repo_source, "keyword");

    let request = request.with_repo_source("manual").with_discovery_query("q");
    let result = scanner(config_with_room())
        .scan_dir(repo.path(), &request)
        .expect("scan");
    assert_eq!(result.findings[0].repo_source, "manual");
    assert_eq!(result.findings[0].discovery_query, "q");
}
