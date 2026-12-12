//! Incremental ingest contract (Task 5.4).
//!
//! The pure half of the pipeline is exercised without a database: `seek(offset)`
//! semantics, noise aggregation, progress derivation and the `partial` rule.
//! The PostgreSQL half is covered by `tests/api_contract.rs` through the store
//! seam and by `tests/import.rs` for the migrated rows.

use akc_panel::crypto::Sealer;
use akc_panel::ingest::{
    NOISE_EVENTS, classify_finish, mask_event, progress_from_records, summary_envelope, tail_events,
};
use serde_json::json;

#[test]
fn tail_reads_complete_lines_and_never_loses_a_partial_one() {
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("events.jsonl");
    let first = json!({"event": "pipeline_start", "max_repos": 3}).to_string();
    std::fs::write(&path, format!("{first}\n{{\"event\":\"repo_scan_start\"")).expect("write");

    let tail = tail_events(&path, 0).expect("tail");
    assert_eq!(tail.records.len(), 1);
    let next = tail.next_offset;
    // The half-written line is re-read on the next tick once it is complete.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open");
    use std::io::Write as _;
    writeln!(file, "}}").expect("finish line");
    let tail = tail_events(&path, next).expect("tail");
    assert_eq!(tail.records.len(), 1);
    assert_eq!(tail.records[0]["event"], "repo_scan_start");
    // Offsets only move forward: a second read at the new offset is empty.
    let tail = tail_events(&path, tail.next_offset).expect("tail");
    assert!(tail.records.is_empty());
}

#[test]
fn high_frequency_events_are_aggregated_not_persisted() {
    assert_eq!(NOISE_EVENTS, ["file_scanned", "file_skipped"]);
    let directory = tempfile::tempdir().expect("tempdir");
    let path = directory.path().join("events.jsonl");
    let lines = [
        json!({"event": "file_scanned"}),
        json!({"event": "file_skipped"}),
        json!({"event": "repo_scan_done", "repo": "a/b", "progressed": 1}),
    ]
    .iter()
    .map(std::string::ToString::to_string)
    .collect::<Vec<String>>()
    .join("\n");
    std::fs::write(&path, format!("{lines}\n")).expect("write");
    let tail = tail_events(&path, 0).expect("tail");
    assert_eq!(tail.noise, 2, "file_* events are counted, not written");
    assert_eq!(tail.records.len(), 1);
}

#[test]
fn progress_and_partial_match_the_0_3_0_rules() {
    let records = vec![
        json!({"event": "pipeline_start", "max_repos": 4, "discovery_mode": "auto"}),
        json!({"event": "repo_scan_start", "repo": "a/b"}),
        json!({"event": "repo_scan_done", "repo": "a/b", "progressed": 1, "raw": 3, "fake": 1}),
        json!({"event": "finding", "repo": "a/b"}),
        json!({"event": "pipeline_done", "repos": 1, "raw": 3, "fake": 1, "unique": 1}),
    ];
    let progress = progress_from_records(&records);
    assert_eq!(progress["max_repos"], 4);
    assert_eq!(progress["started"], 1);
    assert_eq!(progress["completed"], 1);
    assert_eq!(progress["survivors"], 1);
    assert_eq!(progress["finished"], true);

    let params = json!({"max_repos": 4});
    let (status, error) = classify_finish(&params, &progress, &json!({}), Some(0), false);
    assert_eq!(status, "partial");
    assert!(error.starts_with("未达到目标仓库数"));
    let (status, _) = classify_finish(&params, &progress, &json!({}), Some(0), true);
    assert_eq!(status, "stopped");
    let (status, _) = classify_finish(&params, &progress, &json!({}), Some(2), false);
    assert_eq!(status, "failed");
    let (status, _) = classify_finish(
        &params,
        &json!({"completed": 4}),
        &json!({}),
        Some(0),
        false,
    );
    assert_eq!(status, "completed");
}

#[test]
fn event_records_are_masked_before_they_are_stored() {
    let sealer = Sealer::new("panel-test-secret");
    let record = json!({
        "event": "finding",
        "raw_key": "sk-live-very-secret-value",
        "line_text": "API_KEY=sk-live-very-secret-value",
    });
    let masked = mask_event(&record, &sealer);
    let text = masked.to_string();
    assert!(!text.contains("sk-live-very-secret-value"));
    assert!(text.contains("sk-liv"));
}

#[test]
fn report_summaries_keep_the_three_sections() {
    let report = json!({"summary": {"repos_scanned": 2, "coverage": {"mode": "head_only"}}});
    let envelope = summary_envelope(&report);
    assert_eq!(envelope["summary"]["repos_scanned"], 2);
    assert_eq!(envelope["coverage"]["mode"], "head_only");
    assert_eq!(envelope["keyword_engine"], json!({}));
}
