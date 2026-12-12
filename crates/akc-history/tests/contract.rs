//! Mapping contract tests: AI filtering, context override, path selection,
//! confidence downgrade, deduplication, date bounds and masking.
//!
//! These are pure `map_documents` tests: no process is spawned. The synthetic
//! keys are assembled from fragments at run time so no key-shaped literal lives
//! in the source; every assembled value carries the `akcfixture` marker and is
//! not a credential.

use std::path::PathBuf;

use akc_history::{map_documents, MappingConfig};
use serde_json::{json, Value};

fn key() -> String {
    ["sk-", "proj-", "akcfixture-", "f8cc50460a44da8fa28da53a"].concat()
}

fn key_long() -> String {
    [
        "sk-",
        "proj-",
        "akcfixture-",
        "9d3e7a1c5b8f2046e6d1c9b7",
        "ff",
    ]
    .concat()
}

const COMMIT: &str = "1111111111111111111111111111111111111111";

fn finding(rule: &str, path: &str, line: u64, confidence: &str, key: &str) -> Value {
    json!({
        "rule": {"id": rule, "name": rule, "description": "fixture rule"},
        "finding": {
            "snippet": format!("OPENAI_API_KEY={key}"),
            "path": path,
            "line": line,
            "confidence": confidence,
            "validate_command": format!("printf '%s' '{key}'")
        },
        "git_metadata": {"commit": {"id": COMMIT, "date": "2026-01-05T12:20:00Z"}}
    })
}

fn config() -> MappingConfig {
    MappingConfig {
        repo: "fixture/repo".to_owned(),
        repo_source: "manual".to_owned(),
        scope: "history".to_owned(),
        ..MappingConfig::default()
    }
}

fn documents(findings: Vec<Value>) -> Vec<Value> {
    vec![json!({"findings": findings})]
}

#[test]
fn non_ai_findings_are_skipped_before_key_parsing() {
    let key = key();
    let mut postgres = finding(
        "postgres-connection-string",
        "config/database.env",
        2,
        "medium",
        &key,
    );
    postgres["rule"]["name"] = json!("PostgreSQL Connection String");
    let outcome = map_documents(
        &documents(vec![
            finding("openai-api-key", "config/settings.env", 3, "high", &key),
            postgres,
        ]),
        &config(),
    );
    assert_eq!(outcome.stats.raw_findings, 2);
    assert_eq!(outcome.stats.ai_findings, 1);
    assert_eq!(outcome.stats.skipped_findings, 1);
    assert_eq!(outcome.candidates.len(), 1);
    assert_eq!(outcome.candidates[0].path, "config/settings.env");
    assert_eq!(outcome.candidates[0].provider, "openai");
}

#[test]
fn path_and_extension_filters_drop_findings_like_the_second_pass() {
    let key = key();
    let mut config = config();
    config.skip_paths = vec!["node_modules/**".to_owned()];
    config.skip_extensions = vec!["lock".to_owned()];
    let outcome = map_documents(
        &documents(vec![
            finding("openai-api-key", "config/settings.env", 3, "high", &key),
            finding(
                "openai-api-key",
                "node_modules/pkg/index.js",
                1,
                "high",
                &key,
            ),
            finding("openai-api-key", "Cargo.lock", 1, "high", &key),
            finding("openai-api-key", "vendor/pkg/api.go", 1, "high", &key),
        ]),
        &config,
    );
    assert_eq!(outcome.stats.raw_findings, 4);
    assert_eq!(outcome.stats.ai_findings, 4);
    assert_eq!(outcome.stats.skipped_findings, 3);
    assert_eq!(outcome.candidates.len(), 1);
    assert_eq!(outcome.candidates[0].path, "config/settings.env");
}

#[test]
fn include_globs_and_extensions_select_only_the_expected_paths() {
    let key = key();
    let mut config = config();
    config.include_paths = vec!["config/*".to_owned()];
    config.include_extensions = vec![".env".to_owned()];
    let outcome = map_documents(
        &documents(vec![
            finding("openai-api-key", "config/settings.env", 3, "high", &key),
            finding("openai-api-key", "deploy/legacy.env", 3, "high", &key),
            finding("openai-api-key", "config/settings.yaml", 3, "high", &key),
        ]),
        &config,
    );
    assert_eq!(outcome.candidates.len(), 1);
    assert_eq!(outcome.candidates[0].path, "config/settings.env");
}

#[test]
fn yaml_section_overrides_the_rule_provider() {
    let key = key();
    let repo = tempfile::tempdir().expect("temp repo");
    let deploy = repo.path().join("deploy");
    std::fs::create_dir_all(&deploy).expect("create deploy");
    std::fs::write(
        deploy.join("legacy.env"),
        format!("anthropic:\n  - {key}\n"),
    )
    .expect("write fixture file");
    let mut config = config();
    config.repo_dir = Some(PathBuf::from(repo.path()));

    let outcome = map_documents(
        &documents(vec![finding(
            "openai-api-key",
            "deploy/legacy.env",
            2,
            "high",
            &key,
        )]),
        &config,
    );
    assert_eq!(outcome.candidates.len(), 1);
    let candidate = &outcome.candidates[0];
    assert_eq!(candidate.provider, "anthropic");
    assert_eq!(
        candidate.match_reason,
        "kingfisher:openai-api-key:context_override"
    );
}

#[test]
fn min_confidence_downgrades_but_keeps_the_candidate() {
    let key = key();
    let mut config = config();
    config.min_confidence = 0.95;
    let outcome = map_documents(
        &documents(vec![finding(
            "openai-api-key",
            "config/settings.env",
            3,
            "high",
            &key,
        )]),
        &config,
    );
    let candidate = &outcome.candidates[0];
    assert_eq!(candidate.confidence, 0.9);
    assert_eq!(candidate.status, "LOW_CONFIDENCE");
    assert!(candidate
        .reasons
        .contains(&"below_min_confidence".to_owned()));
}

#[test]
fn dedupe_keeps_the_highest_confidence_for_the_same_commit() {
    let key = key();
    let outcome = map_documents(
        &documents(vec![
            finding("openai-api-key", "config/settings.env", 3, "low", &key),
            finding("openai-api-key", "config/settings.env", 3, "high", &key),
            finding("openai-api-key", "config/settings.env", 3, "medium", &key),
        ]),
        &config(),
    );
    assert_eq!(outcome.candidates.len(), 1);
    assert_eq!(outcome.candidates[0].confidence, 0.9);
    assert_eq!(outcome.stats.ai_findings, 3);
}

#[test]
fn history_until_drops_only_later_commits() {
    let key = key();
    let mut config = config();
    config.history_until = "2026-01-05".to_owned();
    let mut later = finding("openai-api-key", "config/settings.env", 3, "high", &key);
    later["git_metadata"]["commit"]["date"] = json!("2026-01-06T00:00:00Z");
    let outcome = map_documents(
        &documents(vec![
            finding("openai-api-key", "config/settings.env", 3, "high", &key),
            later,
        ]),
        &config,
    );
    assert_eq!(outcome.stats.ai_findings, 2);
    assert_eq!(outcome.candidates.len(), 1);
    assert_eq!(outcome.candidates[0].line, 3);
    assert_eq!(outcome.candidates[0].confidence, 0.9);
}

#[test]
fn canary_keys_are_flagged() {
    let key = key();
    let mut config = config();
    config.canary_keys = vec![key.clone()];
    let outcome = map_documents(
        &documents(vec![finding(
            "openai-api-key",
            "config/settings.env",
            3,
            "high",
            &key,
        )]),
        &config,
    );
    assert!(outcome.candidates[0].is_canary);
}

#[test]
fn redaction_masks_the_longest_key_first() {
    let key = key();
    let long = key_long();
    let line = format!("FIRST={long} SECOND={key}");
    let mut first = finding("openai-api-key", "config/settings.env", 1, "high", &key);
    first["finding"]["snippet"] = json!(line);
    let mut second = finding("openai-api-key", "config/settings.env", 2, "high", &long);
    second["finding"]["snippet"] = json!("OTHER=value");
    let outcome = map_documents(&documents(vec![first, second]), &config());
    assert_eq!(outcome.candidates.len(), 2);
    let line = outcome
        .candidates
        .iter()
        .find(|candidate| candidate.line == 1)
        .expect("line 1 candidate");
    assert!(!line.redacted_line_text.contains(&key));
    assert!(!line.redacted_line_text.contains(&long));
    assert!(line.redacted_line_text.contains('*'));
}

#[test]
fn key_without_extractable_secret_is_reported_but_not_fatal() {
    let key = key();
    let mut finding = finding("openai-api-key", "config/settings.env", 3, "high", &key);
    finding["finding"]["validate_command"] = json!("");
    finding["finding"]["snippet"] = json!("not a single token");
    let outcome = map_documents(&documents(vec![finding]), &config());
    assert!(outcome.candidates.is_empty());
    assert_eq!(outcome.stats.missing_secret, 1);
    assert_eq!(outcome.errors[0].code(), "KINGFISHER_MISSING_SECRET");
    assert!(!outcome.errors[0].is_fatal());
}
