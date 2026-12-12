use akc_core::{Candidate, Event};
use chrono::{TimeZone, Utc};
use serde_json::{json, Value};

fn ts() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 6, 10, 17, 42)
        .single()
        .expect("valid timestamp")
}

fn line_value(event: &Event) -> Value {
    let line = event.to_json_line_at(ts());
    assert!(
        !line.contains('\n'),
        "event line must not end with a newline"
    );
    assert!(
        line.starts_with(&format!(
            "{{\"event\":\"{}\",\"ts\":\"2026-12-06T10:17:42+00:00\"",
            event.name()
        )),
        "unexpected line prefix: {line}"
    );
    serde_json::from_str(&line).expect("event line is valid JSON")
}

fn assert_keys(value: &Value, expected: &[&str]) {
    let object = value.as_object().expect("event line is a JSON object");
    let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
    actual.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected, "unexpected keys in {value}");
}

fn candidate() -> Candidate {
    Candidate {
        repo: "owner/repo".to_owned(),
        repo_source: "gitee".to_owned(),
        provider: "openai".to_owned(),
        key_type: "project_key".to_owned(),
        raw_key: "unit-test-key-value".to_owned(),
        fingerprint: "3df5b01ac6e7b58d588bdc89d929c5b1".to_owned(),
        path: "src/config.py".to_owned(),
        line: 12,
        line_text: "OPENAI_KEY=redacted-line-value".to_owned(),
        redacted_line_text: "OPENAI_KEY=uni**********alue".to_owned(),
        scope: "head".to_owned(),
        blob_oid: "0123456789abcdef".to_owned(),
        confidence: 0.123456,
        status: "UNVERIFIED".to_owned(),
        reasons: vec!["openai_structured_prefix".to_owned()],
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

fn minimal_start() -> Event {
    Event::PipelineStart {
        scan_mode: "head".to_owned(),
        discovery_mode: "auto".to_owned(),
        since_days: 7,
        cutoff: "2026-11-29T00:00:00+00:00".to_owned(),
        max_stars: 5,
        max_forks: 5,
        max_repos: 100,
        range_key: None,
        range_top_id: None,
        range_bottom_id: None,
        head_workers: 4,
        history_workers: 2,
        validation_mode: "optional_not_run".to_owned(),
    }
}

#[test]
fn event_name_set_is_exactly_the_twelve_0_3_0_events() {
    let events = [
        minimal_start(),
        Event::PipelineDone {
            duration_s: 1.0,
            repos: 1,
            target_repos: 2,
            shortfall: 1,
            owner_capped: 0,
            completion_reason: "discovery_exhausted".to_owned(),
            raw: 1,
            fake: 0,
            survivors: 1,
            unique: 1,
            json: None,
            markdown: None,
        },
        Event::DiscoveryError {
            error: "boom".to_owned(),
        },
        Event::DiscoveryDone {
            discovered: 1,
            health: json!({"completion_reason": "discovery_exhausted"}),
            completion_reason: "discovery_exhausted".to_owned(),
            requests: 1,
            retries: 0,
            rate_limit_waits: 0,
            rate_limit_wait_seconds: 0.0,
        },
        Event::RepoDiscovered {
            n: 1,
            repo: "owner/repo".to_owned(),
            repo_id: Some(42),
            created_at: "2026-01-02T03:04:05+08:00".to_owned(),
            stars: 3,
            forks: 1,
            source: "gitee".to_owned(),
        },
        Event::RepoDetailError {
            repo: "owner/repo".to_owned(),
            error: "boom".to_owned(),
        },
        Event::SeedMissing {
            path: "seed.json".to_owned(),
        },
        Event::RepoScanStart {
            repo: "owner/repo".to_owned(),
            branch: "main".to_owned(),
        },
        Event::RepoScanDone {
            repo: "owner/repo".to_owned(),
            error: String::new(),
            duration_s: 1.0,
            raw: 1,
            fake: 0,
            survivors: 1,
            progressed: 1,
        },
        Event::RepoRetry {
            repo: "owner/repo".to_owned(),
            attempt: 1,
            max_attempts: 3,
            error: "boom".to_owned(),
            wait_s: 3.0,
        },
        Event::RateLimitWait {
            seconds: 1.5,
            retries: 2,
        },
        Event::finding(&candidate(), true, 0.125),
    ];

    let names: Vec<&str> = events.iter().map(Event::name).collect();
    assert_eq!(
        names,
        vec![
            "pipeline_start",
            "pipeline_done",
            "discovery_error",
            "discovery_done",
            "repo_discovered",
            "repo_detail_error",
            "seed_missing",
            "repo_scan_start",
            "repo_scan_done",
            "repo_retry",
            "rate_limit_wait",
            "finding",
        ]
    );
    assert!(names.iter().all(|name| !name.starts_with("range_")));
}

#[test]
fn pipeline_start_snapshot_and_optional_range_fields() {
    let value = line_value(&minimal_start());
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "scan_mode",
            "discovery_mode",
            "since_days",
            "cutoff",
            "max_stars",
            "max_forks",
            "max_repos",
            "head_workers",
            "history_workers",
            "validation_mode",
        ],
    );
    assert_eq!(value["scan_mode"], "head");
    assert_eq!(value["discovery_mode"], "auto");
    assert_eq!(value["since_days"], 7);
    assert_eq!(value["cutoff"], "2026-11-29T00:00:00+00:00");
    assert_eq!(value["max_stars"], 5);
    assert_eq!(value["max_forks"], 5);
    assert_eq!(value["max_repos"], 100);
    assert_eq!(value["head_workers"], 4);
    assert_eq!(value["history_workers"], 2);
    assert_eq!(value["validation_mode"], "optional_not_run");

    let mut with_range = minimal_start();
    if let Event::PipelineStart {
        range_key,
        range_top_id,
        range_bottom_id,
        ..
    } = &mut with_range
    {
        *range_key = Some("range-key".to_owned());
        *range_top_id = Some(7_000_000);
        *range_bottom_id = Some(6_000_000);
    }
    let value = line_value(&with_range);
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "scan_mode",
            "discovery_mode",
            "since_days",
            "cutoff",
            "max_stars",
            "max_forks",
            "max_repos",
            "range_key",
            "range_top_id",
            "range_bottom_id",
            "head_workers",
            "history_workers",
            "validation_mode",
        ],
    );
    assert_eq!(value["range_key"], "range-key");
    assert_eq!(value["range_top_id"], 7_000_000);
    assert_eq!(value["range_bottom_id"], 6_000_000);
}

#[test]
fn pipeline_done_snapshot_and_optional_report_paths() {
    let event = Event::PipelineDone {
        duration_s: 9.5,
        repos: 3,
        target_repos: 5,
        shortfall: 2,
        owner_capped: 1,
        completion_reason: "discovery_exhausted".to_owned(),
        raw: 10,
        fake: 4,
        survivors: 3,
        unique: 2,
        json: Some("report.json".to_owned()),
        markdown: Some("report.md".to_owned()),
    };
    let value = line_value(&event);
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "duration_s",
            "repos",
            "target_repos",
            "shortfall",
            "owner_capped",
            "completion_reason",
            "raw",
            "fake",
            "survivors",
            "unique",
            "json",
            "markdown",
        ],
    );
    assert_eq!(value["duration_s"], 9.5);
    assert_eq!(value["repos"], 3);
    assert_eq!(value["target_repos"], 5);
    assert_eq!(value["shortfall"], 2);
    assert_eq!(value["owner_capped"], 1);
    assert_eq!(value["completion_reason"], "discovery_exhausted");
    assert_eq!(value["raw"], 10);
    assert_eq!(value["fake"], 4);
    assert_eq!(value["survivors"], 3);
    assert_eq!(value["unique"], 2);
    assert_eq!(value["json"], "report.json");
    assert_eq!(value["markdown"], "report.md");

    let mut no_paths = event.clone();
    if let Event::PipelineDone { json, markdown, .. } = &mut no_paths {
        *json = None;
        *markdown = None;
    }
    let value = line_value(&no_paths);
    assert!(value.get("json").is_none());
    assert!(value.get("markdown").is_none());
}

#[test]
fn discovery_error_snapshot() {
    let value = line_value(&Event::DiscoveryError {
        error: "boom".to_owned(),
    });
    assert_keys(&value, &["event", "ts", "error"]);
    assert_eq!(value["error"], "boom");
}

#[test]
fn discovery_done_snapshot() {
    let value = line_value(&Event::DiscoveryDone {
        discovered: 12,
        health: json!({"completion_reason": "target_reached", "owner_capped": 1}),
        completion_reason: "target_reached".to_owned(),
        requests: 30,
        retries: 2,
        rate_limit_waits: 1,
        rate_limit_wait_seconds: 1.5,
    });
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "discovered",
            "health",
            "completion_reason",
            "requests",
            "retries",
            "rate_limit_waits",
            "rate_limit_wait_seconds",
        ],
    );
    assert_eq!(value["discovered"], 12);
    assert_eq!(value["health"]["completion_reason"], "target_reached");
    assert_eq!(value["health"]["owner_capped"], 1);
    assert_eq!(value["completion_reason"], "target_reached");
    assert_eq!(value["requests"], 30);
    assert_eq!(value["retries"], 2);
    assert_eq!(value["rate_limit_waits"], 1);
    assert_eq!(value["rate_limit_wait_seconds"], 1.5);
}

#[test]
fn repo_discovered_snapshot_and_optional_repo_id() {
    let event = Event::RepoDiscovered {
        n: 7,
        repo: "owner/repo".to_owned(),
        repo_id: Some(42),
        created_at: "2026-01-02T03:04:05+08:00".to_owned(),
        stars: 3,
        forks: 1,
        source: "gitee".to_owned(),
    };
    let value = line_value(&event);
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "n",
            "repo",
            "repo_id",
            "created_at",
            "stars",
            "forks",
            "source",
        ],
    );
    assert_eq!(value["n"], 7);
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["repo_id"], 42);
    assert_eq!(value["created_at"], "2026-01-02T03:04:05+08:00");
    assert_eq!(value["stars"], 3);
    assert_eq!(value["forks"], 1);
    assert_eq!(value["source"], "gitee");

    let mut without_id = event.clone();
    if let Event::RepoDiscovered { repo_id, .. } = &mut without_id {
        *repo_id = None;
    }
    let value = line_value(&without_id);
    assert!(value.get("repo_id").is_none());
}

#[test]
fn repo_detail_error_snapshot() {
    let value = line_value(&Event::RepoDetailError {
        repo: "owner/repo".to_owned(),
        error: "boom".to_owned(),
    });
    assert_keys(&value, &["event", "ts", "repo", "error"]);
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["error"], "boom");
}

#[test]
fn seed_missing_snapshot() {
    let value = line_value(&Event::SeedMissing {
        path: "seed.json".to_owned(),
    });
    assert_keys(&value, &["event", "ts", "path"]);
    assert_eq!(value["path"], "seed.json");
}

#[test]
fn repo_scan_start_snapshot() {
    let value = line_value(&Event::RepoScanStart {
        repo: "owner/repo".to_owned(),
        branch: "main".to_owned(),
    });
    assert_keys(&value, &["event", "ts", "repo", "branch"]);
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["branch"], "main");
}

#[test]
fn repo_scan_done_snapshot() {
    let value = line_value(&Event::RepoScanDone {
        repo: "owner/repo".to_owned(),
        error: String::new(),
        duration_s: 1.25,
        raw: 10,
        fake: 4,
        survivors: 3,
        progressed: 2,
    });
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "repo",
            "error",
            "duration_s",
            "raw",
            "fake",
            "survivors",
            "progressed",
        ],
    );
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["error"], "");
    assert_eq!(value["duration_s"], 1.25);
    assert_eq!(value["raw"], 10);
    assert_eq!(value["fake"], 4);
    assert_eq!(value["survivors"], 3);
    assert_eq!(value["progressed"], 2);
}

#[test]
fn repo_retry_snapshot() {
    let value = line_value(&Event::RepoRetry {
        repo: "owner/repo".to_owned(),
        attempt: 1,
        max_attempts: 3,
        error: "boom".to_owned(),
        wait_s: 3.0,
    });
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "repo",
            "attempt",
            "max_attempts",
            "error",
            "wait_s",
        ],
    );
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["attempt"], 1);
    assert_eq!(value["max_attempts"], 3);
    assert_eq!(value["error"], "boom");
    assert_eq!(value["wait_s"], 3.0);
}

#[test]
fn rate_limit_wait_snapshot() {
    let value = line_value(&Event::RateLimitWait {
        seconds: 1.5,
        retries: 2,
    });
    assert_keys(&value, &["event", "ts", "seconds", "retries"]);
    assert_eq!(value["seconds"], 1.5);
    assert_eq!(value["retries"], 2);
}

#[test]
fn finding_snapshot_is_the_0_3_0_public_candidate_plus_two_fields() {
    let value = line_value(&Event::finding(&candidate(), true, 0.123456));
    assert_keys(
        &value,
        &[
            "event",
            "ts",
            "repo",
            "provider",
            "key_type",
            "raw_key",
            "fingerprint",
            "path",
            "line",
            "line_text",
            "scope",
            "blob_oid",
            "confidence",
            "status",
            "reasons",
            "match_reason",
            "is_canary",
            "discovery_query",
            "validation_status",
            "validation_method",
            "quota_status",
            "quota_kind",
            "quota_raw",
            "new_fingerprint",
            "ttfh_s",
        ],
    );
    assert_eq!(value["repo"], "owner/repo");
    assert_eq!(value["provider"], "openai");
    assert_eq!(value["key_type"], "project_key");
    assert_eq!(value["raw_key"], "unit-test-key-value");
    assert_eq!(value["path"], "src/config.py");
    assert_eq!(value["line"], 12);
    assert_eq!(value["scope"], "head");
    assert_eq!(value["new_fingerprint"], true);
    assert_eq!(value["confidence"], 0.123);
    assert_eq!(value["ttfh_s"], 0.123);
    assert!(value["reasons"].is_array());
    assert!(value["is_canary"].is_boolean());
    assert!(value.get("candidate_class").is_none());
    assert!(value.get("key_verdict").is_none());
    assert!(value.get("context_class").is_none());
    assert!(value.get("context_flags").is_none());
    assert!(value.get("repo_source").is_none());
    assert!(value.get("redacted_line_text").is_none());
}

#[test]
fn to_json_line_uses_an_aware_utc_timestamp_and_no_newline() {
    let line = minimal_start().to_json_line();
    assert!(!line.contains('\n'));
    let value: Value = serde_json::from_str(&line).expect("event line is valid JSON");
    let timestamp = value["ts"].as_str().expect("ts is a string");
    assert!(
        timestamp.ends_with("+00:00"),
        "unexpected timestamp: {timestamp}"
    );
    assert!(!timestamp.ends_with('Z'));
    assert!(value.get("run_id").is_none());
}
