use akc_core::{
    Candidate, HeadMode, LargeRepoMode, OutputFormat, RepoInfo, RunParams, ScanMode, ScanStats,
};
use serde_json::json;

fn candidate(repo: &str, raw_key: &str, fingerprint: &str, status: &str) -> Candidate {
    Candidate {
        repo: repo.to_owned(),
        repo_source: "gitee".to_owned(),
        provider: "openai".to_owned(),
        key_type: "project_key".to_owned(),
        raw_key: raw_key.to_owned(),
        fingerprint: fingerprint.to_owned(),
        path: "src/main.rs".to_owned(),
        line: 1,
        line_text: "KEY=value".to_owned(),
        redacted_line_text: "KEY=***".to_owned(),
        scope: "head".to_owned(),
        blob_oid: "0123456789abcdef".to_owned(),
        confidence: 0.95,
        status: status.to_owned(),
        reasons: Vec::new(),
        match_reason: "openai_structured_prefix".to_owned(),
        is_canary: false,
        candidate_class: "CANDIDATE".to_owned(),
        key_verdict: "FORMAT_VALID".to_owned(),
        context_class: "NONE".to_owned(),
        context_flags: Vec::new(),
        candidate_reasons: Vec::new(),
        filter_version: String::new(),
        validation_status: String::new(),
        validation_method: String::new(),
        quota_status: String::new(),
        quota_kind: String::new(),
        quota_raw: String::new(),
        discovery_query: "openai key".to_owned(),
    }
}

#[test]
fn candidate_defaults_match_the_bab5024_policy_defaults() {
    let candidate = Candidate::default();
    assert_eq!(candidate.status, "UNVERIFIED");
    assert_eq!(candidate.candidate_class, "UNCLASSIFIED");
    assert_eq!(candidate.context_class, "NONE");
    assert_eq!(candidate.key_verdict, "");
    assert!(candidate.reasons.is_empty());
    assert!(candidate.context_flags.is_empty());
    assert!(!candidate.is_dropped());

    assert!(candidate_with_status("PLACEHOLDER").is_dropped());
    assert!(candidate_with_status("INVALID_FORMAT").is_dropped());
    assert!(candidate_with_status("LIKELY_FAKE").is_dropped());
    assert!(candidate_with_status("LOW_CONFIDENCE").is_dropped());
    assert!(!candidate_with_status("UNVERIFIED").is_dropped());
}

fn candidate_with_status(status: &str) -> Candidate {
    Candidate {
        status: status.to_owned(),
        ..Candidate::default()
    }
}

#[test]
fn candidate_round_trips_through_json_with_0_3_0_field_names() {
    let candidate = candidate("owner/repo", "unit-test-key-value", "abc123", "UNVERIFIED");
    let value = serde_json::to_value(&candidate).expect("candidate serializes");
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["repo_source"], "gitee");
    assert_eq!(value["raw_key"], "unit-test-key-value");
    assert_eq!(value["redacted_line_text"], "KEY=***");
    assert_eq!(value["candidate_class"], "CANDIDATE");
    assert_eq!(value["context_flags"], json!([]));

    let parsed: Candidate = serde_json::from_value(value).expect("candidate parses");
    assert_eq!(parsed, candidate);
}

#[test]
fn candidate_missing_fields_fall_back_to_defaults() {
    let parsed: Candidate =
        serde_json::from_str(r#"{"repo":"owner/repo","raw_key":"unit-test-key-value"}"#)
            .expect("partial candidate parses");
    assert_eq!(parsed.repo, "owner/repo");
    assert_eq!(parsed.raw_key, "unit-test-key-value");
    assert_eq!(parsed.status, "UNVERIFIED");
    assert_eq!(parsed.candidate_class, "UNCLASSIFIED");
}

#[test]
fn repo_info_derives_identity_and_clone_urls() {
    let repo = RepoInfo::new("Owner/Repo");
    assert_eq!(repo.full_name, "Owner/Repo");
    assert_eq!(repo.source, "manual");
    assert_eq!(repo.clone_url, "https://gitee.com/Owner/Repo.git");
    assert_eq!(repo.repo_key(), "gitee.com/owner/repo");
    assert_eq!(
        repo.resolved_clone_url(),
        "https://gitee.com/Owner/Repo.git"
    );

    let mut without_clone = RepoInfo::new("owner/repo");
    without_clone.clone_url.clear();
    assert_eq!(
        without_clone.resolved_clone_url(),
        "https://gitee.com/owner/repo.git"
    );

    let mut with_metadata = RepoInfo::new("owner/repo");
    with_metadata
        .metadata
        .insert("default_branch".to_owned(), json!("main"));
    assert_eq!(with_metadata.metadata_str("default_branch"), Some("main"));
    assert_eq!(with_metadata.metadata_str("missing"), None);

    let default = RepoInfo::default();
    assert_eq!(default.source, "manual");
    assert_eq!(default.repo_key(), "gitee.com/");
}

#[test]
fn run_params_defaults_match_the_documented_defaults() {
    let params = RunParams::default();
    assert_eq!(params.scan_mode, ScanMode::Head);
    assert_eq!(params.head_mode, HeadMode::Shallow);
    assert_eq!(params.large_repo_mode, LargeRepoMode::Builtin);
    assert_eq!(params.max_repos, 20);
    assert_eq!(params.since_days, 7);
    assert_eq!(params.max_stars, 5);
    assert_eq!(params.max_forks, 5);
    assert_eq!(params.max_repos_per_owner, 3);
    assert_eq!(params.repo_retries, 2);
    assert_eq!(params.head_workers, 4);
    assert_eq!(params.history_workers, 2);
    assert_eq!(params.fetch_workers, 6);
    assert_eq!(params.max_file_bytes, 2 * 1024 * 1024);
    assert_eq!(params.head_total_bytes, 128 * 1024 * 1024);
    assert_eq!(params.clone_timeout_s, 180);
    assert_eq!(params.kingfisher_jobs, 8);
    assert_eq!(params.kingfisher_timeout_s, 180);
    assert_eq!(params.history_pages, 10);
    assert_eq!(params.large_repo_files, 5_000);
    assert_eq!(params.output_format, OutputFormat::All);
    assert!(!params.masked);
    assert!(params.include_dropped);
    assert!(!params.keyword_only);
    assert_eq!(params.discovery_mode, "auto");
    assert!(!params.kingfisher_bin.is_empty());
}

#[test]
fn run_params_deserialize_partial_panel_payloads_over_defaults() {
    let params: RunParams = serde_json::from_str(
        r#"{"scan_mode":"full-history","max_repos":5,"masked":true,"repos":["owner/repo"]}"#,
    )
    .expect("partial run params parse");
    assert_eq!(params.scan_mode, ScanMode::FullHistory);
    assert_eq!(params.max_repos, 5);
    assert!(params.masked);
    assert_eq!(params.repos, vec!["owner/repo"]);
    assert_eq!(params.head_mode, HeadMode::Shallow);
    assert_eq!(params.output_format, OutputFormat::All);

    let encoded = serde_json::to_string(&params).expect("run params serialize");
    let decoded: RunParams = serde_json::from_str(&encoded).expect("run params round trip");
    assert_eq!(decoded, params);
}

#[test]
fn scan_stats_counts_unique_survivors_and_occurrences_like_0_3_0() {
    let mut stats = ScanStats {
        repos_scanned: 2,
        ..ScanStats::default()
    };
    let first = candidate("owner/repo", "raw-one", "fp-1", "UNVERIFIED");

    assert!(stats.record(&first, true));
    assert_eq!(stats.raw_candidates, 1);
    assert_eq!(stats.survivors, 1);
    assert_eq!(stats.unique_survivors, 1);
    assert_eq!(stats.findings, 1);
    assert_eq!(stats.repos_with_survivors(), 1);
    assert_eq!(stats.canary_found(), 1);
    assert_eq!(stats.by_provider.get("openai"), Some(&1));
    assert_eq!(stats.by_scope.get("head"), Some(&1));
    assert_eq!(stats.by_candidate_class.get("CANDIDATE"), Some(&1));

    // Same occurrence is ignored.
    assert!(!stats.record(&first, true));
    assert_eq!(stats.raw_candidates, 1);

    // Same fingerprint at a different location is a new occurrence and finding,
    // but not a new unique survivor.
    let mut second = first.clone();
    second.path = "src/other.rs".to_owned();
    second.line = 2;
    assert!(stats.record(&second, false));
    assert_eq!(stats.raw_candidates, 2);
    assert_eq!(stats.survivors, 2);
    assert_eq!(stats.unique_survivors, 1);
    assert_eq!(stats.findings, 2);
    assert_eq!(stats.by_provider.get("openai"), Some(&1));
    assert_eq!(stats.canary_found(), 1);

    assert_eq!(stats.survivor_rate(), 1.0);
    assert_eq!(stats.repo_hit_rate(), 0.5);
}

#[test]
fn scan_stats_counts_dropped_candidates_without_marking_them_as_survivors() {
    let mut stats = ScanStats::default();
    let mut fake = candidate("owner/repo", "raw-fake", "fp-fake", "PLACEHOLDER");
    fake.reasons = vec!["example_file_path".to_owned()];
    assert!(!stats.record(&fake, false));
    assert_eq!(stats.raw_candidates, 1);
    assert_eq!(stats.obvious_fake_dropped, 1);
    assert_eq!(stats.low_confidence_dropped, 0);
    assert_eq!(stats.survivors, 0);
    assert_eq!(stats.drop_reasons.get("example_file_path"), Some(&1));

    let mut low = candidate("owner/repo", "raw-low", "fp-low", "LOW_CONFIDENCE");
    low.reasons = vec!["low_confidence".to_owned()];
    assert!(!stats.record(&low, false));
    assert_eq!(stats.raw_candidates, 2);
    assert_eq!(stats.obvious_fake_dropped, 1);
    assert_eq!(stats.low_confidence_dropped, 1);
    assert_eq!(stats.drop_reasons.get("low_confidence"), Some(&1));
    assert_eq!(stats.drop_reasons.get("example_file_path"), Some(&1));
}

#[test]
fn scan_stats_rates_are_bounded_and_round_to_four_decimals() {
    let mut stats = ScanStats {
        repos_scanned: 3,
        canary_expected: 3,
        ..ScanStats::default()
    };

    let mut fake_one = candidate("owner/repo", "raw-fake-one", "fp-fake-one", "PLACEHOLDER");
    fake_one.path = "src/fake_one.rs".to_owned();
    assert!(!stats.record(&fake_one, false));

    let mut fake_two = candidate("owner/repo", "raw-fake-two", "fp-fake-two", "PLACEHOLDER");
    fake_two.path = "src/fake_two.rs".to_owned();
    assert!(!stats.record(&fake_two, false));

    let survivor = candidate("owner/repo", "raw-live", "fp-live", "UNVERIFIED");
    assert!(stats.record(&survivor, true));

    assert_eq!(stats.survivor_rate(), 0.3333);
    assert_eq!(stats.repo_hit_rate(), 0.3333);
    assert_eq!(stats.canary_recall(), 0.3333);

    let empty = ScanStats::default();
    assert_eq!(empty.survivor_rate(), 0.0);
    assert_eq!(empty.repo_hit_rate(), 0.0);
    assert_eq!(empty.canary_recall(), 0.0);

    // CPython's round() uses ties-to-even: 1/32 = 0.03125 -> 0.0312.
    let tie = ScanStats {
        raw_candidates: 32,
        survivors: 1,
        ..ScanStats::default()
    };
    assert_eq!(tie.survivor_rate(), 0.0312);
}

#[test]
fn scan_stats_serializes_visible_counters_and_skips_dedup_state() {
    let mut stats = ScanStats::default();
    stats.record(
        &candidate("owner/repo", "raw-one", "fp-1", "UNVERIFIED"),
        false,
    );
    let encoded = serde_json::to_string(&stats).expect("stats serialize");
    assert!(encoded.contains("\"raw_candidates\":1"));
    assert!(!encoded.contains("seen_candidates"));

    let parsed: ScanStats = serde_json::from_str(&encoded).expect("stats parse");
    assert_eq!(parsed.raw_candidates, 1);
    assert_eq!(parsed.survivors, 1);
    assert_eq!(parsed.findings, 1);
    assert_eq!(parsed.repos_with_survivors(), 0);
}
