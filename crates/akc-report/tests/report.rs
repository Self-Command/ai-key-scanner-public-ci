//! Integration tests for the streaming CSV/JSON/Markdown report writers.
//!
//! The CSV parser below is intentionally small and independent of the writer:
//! it enforces RFC 4180 quoting so a bug in the escaping code cannot hide
//! behind the same implementation.

use akc_core::mask_key;
use akc_core::models::Candidate;
use akc_report::{CSV_FIELDS, write_csv, write_json, write_markdown};
use serde_json::{Value, json};

/// A candidate with deterministic defaults for all fields.
fn candidate(raw_key: &str) -> Candidate {
    Candidate {
        repo: "owner/repo".to_owned(),
        repo_source: "gitee".to_owned(),
        provider: "openai".to_owned(),
        key_type: "api_key".to_owned(),
        raw_key: raw_key.to_owned(),
        fingerprint: format!("fp-{}", raw_key.chars().rev().collect::<String>()),
        path: "app.py".to_owned(),
        line: 7,
        line_text: format!("OPENAI_API_KEY={raw_key}"),
        scope: "head".to_owned(),
        blob_oid: "0123456789abcdef".to_owned(),
        confidence: 0.9,
        status: "UNVERIFIED".to_owned(),
        reasons: Vec::new(),
        match_reason: "openai_api_key".to_owned(),
        is_canary: false,
        validation_status: "UNVERIFIED".to_owned(),
        discovery_query: "openai key".to_owned(),
        ..Candidate::default()
    }
}

/// Parse CSV text with quotes, doubled quotes and embedded newlines.
fn parse_csv(input: &str) -> Vec<Vec<String>> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut records = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = input.chars().peekable();

    while let Some(character) = chars.next() {
        if quoted {
            match character {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                _ => field.push(character),
            }
        } else {
            match character {
                '"' => quoted = true,
                ',' => record.push(std::mem::take(&mut field)),
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    record.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut record));
                }
                '\n' => {
                    record.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut record));
                }
                _ => field.push(character),
            }
        }
    }

    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    records
}

fn csv_field<'a>(record: &'a [String], name: &str) -> &'a str {
    let index = CSV_FIELDS
        .iter()
        .position(|column| *column == name)
        .expect("column exists");
    record
        .get(index)
        .unwrap_or_else(|| panic!("record has a {name} column"))
        .as_str()
}

#[test]
fn csv_header_has_the_22_legacy_columns_in_order() {
    let mut output = Vec::new();
    write_csv(&mut output, std::iter::empty::<&Candidate>(), false).expect("write csv");
    let text = String::from_utf8(output).expect("csv is utf-8");

    assert_eq!(&text.as_bytes()[..3], b"\xEF\xBB\xBF");
    assert!(text.ends_with("\r\n"));
    let records = parse_csv(&text);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].len(), 22);
    assert_eq!(
        records[0],
        CSV_FIELDS
            .iter()
            .map(|column| (*column).to_owned())
            .collect::<Vec<_>>()
    );

    #[rustfmt::skip]
    const LEGACY_ORDER: [&str; 22] = [
        "repo", "repo_source", "provider", "key_type", "status", "reasons",
        "raw_key", "fingerprint", "path", "line", "line_text", "scope",
        "blob_oid", "confidence", "match_reason", "is_canary",
        "validation_status", "validation_method", "quota_status", "quota_kind",
        "quota_raw", "discovery_query",
    ];
    assert_eq!(CSV_FIELDS, LEGACY_ORDER);
}

#[test]
fn csv_is_utf8_sig_crlf_and_python_booleans() {
    let survivor = candidate("sk-survivor-0123456789");
    let mut canary = candidate("sk-canary-0123456789");
    canary.is_canary = true;

    let mut output = Vec::new();
    write_csv(&mut output, [&survivor, &canary], false).expect("write csv");

    assert_eq!(&output[..3], b"\xEF\xBB\xBF");
    let text = String::from_utf8(output).expect("csv is utf-8");
    assert_eq!(text.matches('\u{feff}').count(), 1);
    assert!(text.ends_with("\r\n"));
    // Every newline is part of a CRLF pair, not a lone LF row terminator.
    assert!(!text[3..].replace("\r\n", "").contains('\n'));
    assert_eq!(text.matches("\r\n").count(), 3);

    let records = parse_csv(&text);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].len(), 22);
    assert_eq!(csv_field(&records[1], "is_canary"), "False");
    assert_eq!(csv_field(&records[2], "is_canary"), "True");
}

#[test]
fn csv_escapes_commas_quotes_newlines_and_unicode() {
    let raw_key = "sk-abcdefghijklmnop";
    let mut candidate = candidate(raw_key);
    candidate.path = "src/秘密,\"配置\".rs".to_owned();
    candidate.line_text = format!("OPENAI_API_KEY=\"{raw_key}\"\n# 中文 | 行");
    candidate.match_reason = "label \"openai\"".to_owned();
    candidate.reasons = vec!["COMMENTED_OUT".to_owned(), "TEST_FIXTURE".to_owned()];

    let mut output = Vec::new();
    write_csv(&mut output, [&candidate], false).expect("write csv");
    let text = String::from_utf8(output).expect("csv is utf-8");

    // The whole path is quoted and its embedded quotes are doubled.
    assert!(text.contains("\"src/秘密,\"\"配置\"\".rs\""));
    // The embedded newline forces the line_text field to be quoted as well.
    assert!(text.contains("\"OPENAI_API_KEY=\"\"sk-abcdefghijklmnop\"\"\n# 中文 | 行\""));

    let records = parse_csv(&text);
    assert_eq!(records.len(), 2);
    let record = &records[1];
    assert_eq!(record.len(), CSV_FIELDS.len());
    assert_eq!(csv_field(record, "repo"), "owner/repo");
    assert_eq!(csv_field(record, "path"), "src/秘密,\"配置\".rs");
    assert_eq!(
        csv_field(record, "line_text"),
        format!("OPENAI_API_KEY=\"{raw_key}\"\n# 中文 | 行")
    );
    assert_eq!(csv_field(record, "match_reason"), "label \"openai\"");
    assert_eq!(csv_field(record, "reasons"), "COMMENTED_OUT;TEST_FIXTURE");
    assert_eq!(csv_field(record, "line"), "7");
}

#[test]
fn csv_defaults_to_cleartext_and_masked_replaces_every_key() {
    // The short key is a prefix of the long key, so masking must start with the
    // longest key or the long key would be partially masked and never match.
    let long_key = "sk-LONGKEY-0123456789ABCDEF";
    let short_key = "sk-LONGKEY";
    let mut first = candidate(long_key);
    first.line_text = format!("A={long_key} B={short_key}");
    let mut second = candidate(short_key);
    second.line_text = format!("ONLY={short_key}");
    let rows = [&first, &second];

    let mut raw_output = Vec::new();
    write_csv(&mut raw_output, rows, false).expect("write raw csv");
    let raw_text = String::from_utf8(raw_output).expect("csv is utf-8");
    assert!(raw_text.contains(long_key));
    assert!(raw_text.contains(short_key));

    let mut masked_output = Vec::new();
    write_csv(&mut masked_output, rows, true).expect("write masked csv");
    assert_eq!(&masked_output[..3], b"\xEF\xBB\xBF");
    let masked_text = String::from_utf8(masked_output).expect("csv is utf-8");
    assert!(masked_text.ends_with("\r\n"));
    assert!(!masked_text.contains(long_key));
    assert!(!masked_text.contains(short_key));

    let records = parse_csv(&masked_text);
    assert_eq!(records.len(), 3);
    assert_eq!(csv_field(&records[1], "raw_key"), mask_key(long_key));
    assert_eq!(csv_field(&records[2], "raw_key"), mask_key(short_key));
    let expected_line = format!("A={} B={}", mask_key(long_key), mask_key(short_key));
    assert_eq!(csv_field(&records[1], "line_text"), expected_line);
}

#[test]
fn csv_renders_booleans_reasons_and_confidence_like_0_3_0() {
    let mut candidate = candidate("sk-abcdefghijklmnop");
    candidate.is_canary = true;
    candidate.reasons = vec!["FAKE_PLACEHOLDER".to_owned()];
    candidate.status = "LIKELY_FAKE".to_owned();
    candidate.confidence = 0.87654;

    let mut output = Vec::new();
    write_csv(&mut output, [&candidate], false).expect("write csv");
    let text = String::from_utf8(output).expect("csv is utf-8");
    let records = parse_csv(&text);
    let record = &records[1];

    assert_eq!(csv_field(record, "is_canary"), "True");
    assert_eq!(csv_field(record, "reasons"), "FAKE_PLACEHOLDER");
    assert_eq!(csv_field(record, "confidence"), "0.877");

    candidate.is_canary = false;
    candidate.confidence = 1.0;
    let mut output = Vec::new();
    write_csv(&mut output, [&candidate], false).expect("write csv");
    let text = String::from_utf8(output).expect("csv is utf-8");
    let records = parse_csv(&text);
    assert_eq!(csv_field(&records[1], "is_canary"), "False");
    assert_eq!(csv_field(&records[1], "confidence"), "1.0");
}

#[test]
fn csv_empty_result_writes_only_the_header() {
    let mut output = Vec::new();
    write_csv(&mut output, std::iter::empty::<&Candidate>(), true).expect("write csv");
    let text = String::from_utf8(output).expect("csv is utf-8");
    assert_eq!(text, format!("\u{feff}{}\r\n", CSV_FIELDS.join(",")));
}

#[test]
fn json_matches_legacy_summary_and_findings_shape() {
    let mut first = candidate("sk-first-0123456789");
    first.repo = "owner/first".to_owned();
    first.fingerprint = "fp-1".to_owned();
    first.is_canary = true;
    let mut second = candidate("sk-second-0123456789");
    second.repo = "owner/second".to_owned();
    second.fingerprint = "fp-2".to_owned();
    second.provider = "deepseek".to_owned();
    second.scope = "history:abc".to_owned();
    let mut dropped = candidate("sk-dropped-0123456789");
    dropped.repo = "owner/second".to_owned();
    dropped.fingerprint = "fp-3".to_owned();
    dropped.status = "LIKELY_FAKE".to_owned();
    dropped.reasons = vec!["FAKE_PLACEHOLDER".to_owned()];
    let rows = [&first, &second, &dropped];

    let mut output = Vec::new();
    write_json(&mut output, rows, false).expect("write json");
    let report: Value = serde_json::from_slice(&output).expect("json parses");

    assert_eq!(report["tool"], "gitee-key-scan");
    assert_eq!(report["scope"]["public_repositories_only"], true);
    assert_eq!(report["scope"]["raw_keys_in_report"], true);

    assert_eq!(report["summary"]["repos_scanned"], 2);
    assert_eq!(report["summary"]["raw_candidates"], 3);
    assert_eq!(report["summary"]["obvious_fake_dropped"], 1);
    assert_eq!(report["summary"]["survivors"], 2);
    assert_eq!(report["summary"]["unique_survivors"], 2);
    assert_eq!(report["summary"]["findings"], 2);
    assert_eq!(report["summary"]["repos_with_survivors"], 2);
    assert_eq!(report["summary"]["canary_found"], 1);
    assert_eq!(report["summary"]["survivor_rate"], 0.6667);
    assert_eq!(report["summary"]["by_provider"]["openai"], 1);
    assert_eq!(report["summary"]["by_provider"]["deepseek"], 1);
    assert_eq!(report["summary"]["by_scope"]["head"], 1);
    assert_eq!(report["summary"]["by_scope"]["history:abc"], 1);
    assert_eq!(report["summary"]["drop_reasons"]["FAKE_PLACEHOLDER"], 1);

    let findings = report["findings"].as_array().expect("findings array");
    assert_eq!(findings.len(), 3);
    let finding = &findings[0];
    assert_eq!(finding["repo"], "owner/first");
    assert_eq!(finding["repo_source"], "gitee");
    assert_eq!(finding["provider"], "openai");
    assert_eq!(finding["key_type"], "api_key");
    assert_eq!(finding["raw_key"], "sk-first-0123456789");
    assert_eq!(finding["line"], 7);
    assert_eq!(finding["scope"], "head");
    assert_eq!(finding["confidence"], 0.9);
    assert_eq!(finding["is_canary"], true);
    assert_eq!(finding["reasons"], json!([]));
    assert_eq!(finding["candidate_class"], "UNCLASSIFIED");
    assert_eq!(finding["context_flags"], json!([]));
}

#[test]
fn json_masked_hides_raw_keys_and_marks_scope() {
    let long_key = "sk-LONGKEY-0123456789ABCDEF";
    let short_key = "sk-LONGKEY";
    let mut first = candidate(long_key);
    first.line_text = format!("A={long_key} B={short_key}");
    first.redacted_line_text = format!("A={long_key} B={short_key}");
    let mut second = candidate(short_key);
    second.line_text = format!("ONLY={short_key}");

    let mut output = Vec::new();
    write_json(&mut output, [&first, &second], true).expect("write json");
    let text = String::from_utf8(output).expect("json is utf-8");
    assert!(!text.contains(long_key));
    assert!(!text.contains(short_key));

    let report: Value = serde_json::from_str(&text).expect("json parses");
    assert_eq!(report["scope"]["raw_keys_in_report"], false);
    assert_eq!(report["findings"][0]["raw_key"], mask_key(long_key));
    assert_eq!(
        report["findings"][0]["line_text"],
        format!("A={} B={}", mask_key(long_key), mask_key(short_key))
    );
    assert_eq!(
        report["findings"][0]["redacted_line_text"],
        format!("A={} B={}", mask_key(long_key), mask_key(short_key))
    );
    assert_eq!(report["findings"][1]["raw_key"], mask_key(short_key));
}

#[test]
fn json_empty_result_has_zeroed_summary_and_empty_findings() {
    let mut output = Vec::new();
    write_json(&mut output, std::iter::empty::<&Candidate>(), false).expect("write json");
    let report: Value = serde_json::from_slice(&output).expect("json parses");

    assert_eq!(report["findings"], json!([]));
    assert_eq!(report["summary"]["repos_scanned"], 0);
    assert_eq!(report["summary"]["raw_candidates"], 0);
    assert_eq!(report["summary"]["survivors"], 0);
    assert_eq!(report["summary"]["survivor_rate"], 0.0);
    assert_eq!(report["summary"]["by_provider"], json!({}));
}

#[test]
fn markdown_lists_summary_repositories_and_candidates_without_raw_keys() {
    let raw_key = "sk-abcdefghijklmnop";
    let mut first = candidate(raw_key);
    first.repo = "owner/first".to_owned();
    first.path = "src/main.rs".to_owned();
    first.line = 12;
    let mut dropped = candidate("sk-second-0123456789");
    dropped.repo = "owner/second".to_owned();
    dropped.provider = "deepseek".to_owned();
    dropped.status = "LIKELY_FAKE".to_owned();

    let mut output = Vec::new();
    write_markdown(&mut output, [&first, &dropped]).expect("write markdown");
    let text = String::from_utf8(output).expect("markdown is utf-8");

    assert!(text.starts_with("# Gitee AI Key Exposure Scan\n"));
    assert!(text.contains("## Summary"));
    assert!(text.contains("## Repositories"));
    assert!(text.contains("## Findings"));
    assert!(text.contains("| owner/first | gitee | 1 | 1 |"));
    assert!(text.contains("| owner/second | gitee | 1 | 0 |"));
    assert!(
        text.contains(
            "| owner/first | openai | api_key | head | src/main.rs:12 | 0.9 | UNVERIFIED |"
        )
    );
    assert!(!text.contains(raw_key));
    assert!(!text.contains("sk-second-0123456789"));
    assert!(text.contains("Only survivors are listed."));
}

#[test]
fn markdown_empty_result_reports_no_repositories_or_candidates() {
    let mut output = Vec::new();
    write_markdown(&mut output, std::iter::empty::<&Candidate>()).expect("write markdown");
    let text = String::from_utf8(output).expect("markdown is utf-8");

    assert!(text.contains("## Summary"));
    assert!(text.contains("| Raw candidates | 0 |"));
    assert!(text.contains("No repositories."));
    assert!(text.contains("No surviving candidates."));
}

#[test]
fn markdown_escapes_pipes_and_newlines_in_table_cells() {
    let mut candidate = candidate("sk-abcdefghijklmnop");
    candidate.repo = "owner/pipe|repo".to_owned();
    candidate.path = "src/a|b.rs".to_owned();
    candidate.line = 3;

    let mut output = Vec::new();
    write_markdown(&mut output, [&candidate]).expect("write markdown");
    let text = String::from_utf8(output).expect("markdown is utf-8");

    assert!(text.contains("owner/pipe\\|repo"));
    assert!(text.contains("src/a\\|b.rs:3"));
}
