//! Fixture-stub integration tests for the Kingfisher process adapter.
//!
//! The stub documents five behaviours (`normal`, `duplicate-coverage`,
//! `exit-nonzero`, `invalid-json`, `timeout`); these tests drive the real
//! `kingfisher scan` command shape against it and assert the adapter's mapping
//! and coverage rules. No network, no real Kingfisher and no real credentials
//! are involved.

use std::path::{Path, PathBuf};
use std::time::Duration;

use akc_history::{parse_stream, relative_path, run, GitHistory, HistoryConfig, HistoryError};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives in <root>/crates/akc-history")
        .to_path_buf()
}

fn fixture_dir() -> PathBuf {
    workspace_root().join("fixtures").join("kingfisher")
}

fn stub() -> PathBuf {
    let name = if cfg!(windows) {
        "kingfisher-stub.cmd"
    } else {
        "kingfisher-stub.sh"
    };
    fixture_dir().join(name)
}

fn sample(name: &str) -> PathBuf {
    fixture_dir().join("samples").join(format!("{name}.json"))
}

/// Build a config pointing at the stub in one of its documented modes.
fn config(mode: &str, scope: &str) -> HistoryConfig {
    let mut config = match scope {
        "head" => HistoryConfig::head("fixture/repo", fixture_dir(), stub()),
        _ => HistoryConfig::new("fixture/repo", fixture_dir(), stub()),
    };
    config.repo_dir = None;
    config.timeout = Duration::from_secs(30);
    config
        .environment
        .push(("AKC_KINGFISHER_STUB_MODE".to_owned(), mode.to_owned()));
    config
}

/// The synthetic key the normal fixture carries, read from the fixture itself
/// so no credential-shaped literal lives in the test source.
fn sample_key(name: &str) -> String {
    let bytes = std::fs::read(sample(name)).expect("read fixture sample");
    let documents = parse_stream(&bytes).expect("fixture sample is valid JSON");
    let command = documents[0]["findings"][0]["finding"]["validate_command"]
        .as_str()
        .expect("validate_command");
    let start = command.rfind('\'').expect("trailing quote") + 1;
    let end = command[..start - 1].rfind('\'').expect("opening quote");
    command[end + 1..start - 1].to_owned()
}

#[test]
fn normal_mode_maps_one_candidate_and_filters_the_non_ai_rule() {
    let result = run(&config("normal", "history"));
    assert!(
        result.errors.is_empty(),
        "errors: {:?}",
        result.error_codes()
    );
    assert!(!result.partial);
    assert!(!result.timed_out);
    assert_eq!(result.stats.documents, 1);
    assert_eq!(
        result.stats.raw_findings, 2,
        "both fixture findings are raw"
    );
    assert_eq!(result.stats.ai_findings, 1);
    assert_eq!(
        result.stats.skipped_findings, 1,
        "PostgreSQL rule is not AI"
    );
    assert_eq!(result.candidates.len(), 1, "only the AI finding survives");

    let coverage = result
        .coverage
        .as_ref()
        .expect("complete scan has coverage");
    assert_eq!(coverage.blobs_scanned, 32);
    assert_eq!(coverage.bytes_scanned, 8192);

    let candidate = &result.candidates[0];
    assert_eq!(candidate.raw_key, sample_key("normal"));
    assert_eq!(candidate.repo, "fixture/repo");
    assert_eq!(candidate.provider, "openai");
    assert_eq!(candidate.key_type, "api_key");
    assert_eq!(candidate.path, "config/settings.env");
    assert_eq!(candidate.line, 3);
    assert_eq!(candidate.scope, "history");
    assert_eq!(
        candidate.blob_oid,
        "1111111111111111111111111111111111111111"
    );
    assert_eq!(candidate.status, "UNVERIFIED");
    assert_eq!(candidate.confidence, 0.9);
    assert_eq!(candidate.match_reason, "kingfisher:openai-api-key");
    assert_eq!(candidate.candidate_class, "CANDIDATE");
    assert_eq!(candidate.key_verdict, "FORMAT_VALID");
    assert!(!candidate.fingerprint.is_empty());
    assert!(
        !candidate.redacted_line_text.contains(&candidate.raw_key),
        "redacted_line_text must not contain the raw key"
    );
    assert!(candidate.redacted_line_text.contains("sk-pro"));
}

#[test]
fn head_scope_uses_a_working_tree_invocation() {
    let result = run(&config("normal", "head"));
    assert!(result.coverage.is_some());
    assert_eq!(result.candidates.len(), 1);
    assert_eq!(result.candidates[0].scope, "head");
    let args = config("normal", "head").command().args();
    let index = args
        .iter()
        .position(|arg| arg == "--git-history")
        .expect("--git-history is always passed");
    assert_eq!(args[index + 1], "none");
    assert_eq!(config("normal", "history").git_history, GitHistory::Full);
}

#[test]
fn duplicate_coverage_takes_the_maximum_and_dedupes() {
    let result = run(&config("duplicate-coverage", "history"));
    assert!(result.errors.is_empty());
    assert_eq!(result.stats.documents, 2);
    assert_eq!(result.stats.raw_findings, 2);
    assert_eq!(result.stats.ai_findings, 2);
    assert_eq!(
        result.candidates.len(),
        1,
        "same (raw_key,path,line,commit)"
    );
    let coverage = result.coverage.as_ref().expect("coverage");
    assert_eq!(
        coverage.blobs_scanned, 32,
        "coverage is max(32, 32), never the sum 64"
    );
    assert_eq!(
        coverage.bytes_scanned, 8192,
        "coverage is max(8192, 8192), never the sum 16384"
    );
}

#[test]
fn nonzero_exit_is_fatal_and_ignores_valid_looking_stdout() {
    let result = run(&config("exit-nonzero", "history"));
    assert!(result.candidates.is_empty());
    assert!(result.coverage.is_none());
    assert!(result.stats.raw_findings == 0);
    assert!(!result.partial);
    let error = result
        .errors
        .iter()
        .find(|error| matches!(error, HistoryError::ExitNonZero { .. }))
        .expect("exit-nonzero error");
    match error {
        HistoryError::ExitNonZero { status, stderr } => {
            assert_eq!(*status, Some(3));
            assert!(
                stderr.contains("simulated scanner failure"),
                "stderr must be drained: {stderr}"
            );
        }
        _ => unreachable!(),
    }
    assert_eq!(result.error_codes(), vec!["KINGFISHER_EXIT"]);
    assert!(!result.is_complete());
}

#[test]
fn invalid_json_is_a_fatal_parse_error() {
    let result = run(&config("invalid-json", "history"));
    assert!(result.candidates.is_empty());
    assert!(result.coverage.is_none());
    assert_eq!(result.error_codes(), vec!["KINGFISHER_INVALID_JSON"]);
    assert!(!result.partial);
}

#[test]
fn timeout_kills_the_tree_and_never_claims_coverage() {
    let mut config = config("timeout", "history");
    config.timeout = Duration::from_secs(1);
    let started = std::time::Instant::now();
    let result = run(&config);
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(30),
        "the adapter must not wait for the stub's 600s sleep; took {elapsed:?}"
    );
    assert!(result.timed_out);
    assert!(result.partial);
    assert!(!result.is_complete());
    assert!(result.coverage.is_none(), "timeout must not claim coverage");
    assert!(result.error_codes().contains(&"KINGFISHER_TIMEOUT"));
    // The document was written before the stub hung; keeping its candidate is
    // allowed, but the run must still be partial.
    assert_eq!(result.candidates.len(), 1);
}

#[test]
fn paths_are_relativised_against_the_scan_target() {
    let root = Path::new("C:\\cache\\history\\repo-abc");
    assert_eq!(
        relative_path(
            "C:\\cache\\history\\repo-abc\\deploy\\legacy.env",
            Some(root)
        ),
        "deploy/legacy.env"
    );
    assert_eq!(
        relative_path("C:\\somewhere\\else.env", Some(root)),
        "else.env"
    );
}
