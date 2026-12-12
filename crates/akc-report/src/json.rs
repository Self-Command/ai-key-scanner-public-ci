//! Writer for `report.json`.
//!
//! The document mirrors the 0.3.0 report shape at the level a standalone
//! findings report can support: metadata, scope, the [`ScanStats`] summary and
//! the flat `findings` array. The per-repository `repos` array of 0.3.0 needs
//! repository metadata, statistics and durations that are not carried by a
//! candidate row, so findings are emitted once at the top level instead of
//! being nested (and duplicated) per repository.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{self, Write};

use akc_core::format_rfc3339;
use akc_core::mask_key;
use akc_core::models::{Candidate, ScanStats};
use chrono::Utc;
use serde::Serialize;

use crate::{MaskPlan, distinct_repos, round3};

/// Write `report.json` to `writer`.
///
/// The summary counters are rebuilt from the candidate rows with
/// [`ScanStats::record`], so they follow 0.3.0's deduplication rules: unique
/// survivors are counted per fingerprint, findings per
/// `(repo, fingerprint, path, line)` and dropped statuses only update the
/// drop counters. `repos_scanned` is derived from the distinct repositories in
/// the rows because a standalone report does not receive the scan state.
///
/// With `masked = true`, `raw_key` and every key occurrence in `line_text` are
/// masked; `scope.raw_keys_in_report` is `false`. The JSON bytes are streamed
/// by `serde_json`, but a masked report first walks the single-pass iterator
/// once to collect the complete key set, retaining references only.
pub fn write_json<'a, W, I>(writer: &mut W, rows: I, masked: bool) -> io::Result<()>
where
    W: Write + ?Sized,
    I: IntoIterator<Item = &'a Candidate>,
{
    let rows: Vec<&Candidate> = rows.into_iter().collect();
    let plan = if masked {
        MaskPlan::new(&rows)
    } else {
        MaskPlan::default()
    };

    let mut stats = ScanStats::default();
    for &candidate in &rows {
        stats.record(candidate, candidate.is_canary);
    }
    stats.repos_scanned = distinct_repos(&rows);

    let report = JsonReport {
        generated_at: format_rfc3339(Utc::now()),
        tool: "gitee-key-scan",
        version: env!("CARGO_PKG_VERSION"),
        scope: JsonScope {
            public_repositories_only: true,
            validation_mode: "optional_not_run",
            raw_keys_in_report: !masked,
            history_scope: "not_applicable",
        },
        summary: JsonSummary::from_stats(&stats),
        findings: rows
            .iter()
            .map(|candidate| JsonFinding::new(candidate, masked, &plan))
            .collect(),
    };

    serde_json::to_writer_pretty(writer, &report).map_err(io::Error::from)
}

#[derive(Serialize)]
struct JsonReport<'a> {
    generated_at: String,
    tool: &'static str,
    version: &'static str,
    scope: JsonScope,
    summary: JsonSummary,
    findings: Vec<JsonFinding<'a>>,
}

#[derive(Serialize)]
struct JsonScope {
    public_repositories_only: bool,
    validation_mode: &'static str,
    raw_keys_in_report: bool,
    history_scope: &'static str,
}

/// 0.3.0 `ScanStats.to_dict()` field set and order.
#[derive(Serialize)]
struct JsonSummary {
    repos_scanned: u64,
    blobs_scanned: u64,
    blobs_skipped: u64,
    raw_candidates: u64,
    obvious_fake_dropped: u64,
    low_confidence_dropped: u64,
    kingfisher_raw_candidates: u64,
    kingfisher_survivors: u64,
    survivors: u64,
    unique_survivors: u64,
    findings: u64,
    repos_with_survivors: u64,
    survivor_rate: f64,
    repo_hit_rate: f64,
    canary_expected: u64,
    canary_found: u64,
    canary_recall: f64,
    by_provider: BTreeMap<String, u64>,
    by_scope: BTreeMap<String, u64>,
    drop_reasons: BTreeMap<String, u64>,
}

impl JsonSummary {
    fn from_stats(stats: &ScanStats) -> Self {
        Self {
            repos_scanned: stats.repos_scanned,
            blobs_scanned: stats.blobs_scanned,
            blobs_skipped: stats.blobs_skipped,
            raw_candidates: stats.raw_candidates,
            obvious_fake_dropped: stats.obvious_fake_dropped,
            low_confidence_dropped: stats.low_confidence_dropped,
            kingfisher_raw_candidates: stats.kingfisher_raw_candidates,
            kingfisher_survivors: stats.kingfisher_survivors,
            survivors: stats.survivors,
            unique_survivors: stats.unique_survivors,
            findings: stats.findings,
            repos_with_survivors: stats.repos_with_survivors(),
            survivor_rate: stats.survivor_rate(),
            repo_hit_rate: stats.repo_hit_rate(),
            canary_expected: stats.canary_expected,
            canary_found: stats.canary_found(),
            canary_recall: stats.canary_recall(),
            by_provider: stats.by_provider.clone(),
            by_scope: stats.by_scope.clone(),
            drop_reasons: stats.drop_reasons.clone(),
        }
    }
}

/// One finding, shaped like 0.3.0's `Candidate.to_public_dict()` and then the
/// classification fields introduced by the Rust domain model.
#[derive(Serialize)]
struct JsonFinding<'a> {
    repo: &'a str,
    provider: &'a str,
    key_type: &'a str,
    raw_key: Cow<'a, str>,
    fingerprint: &'a str,
    path: &'a str,
    line: u64,
    line_text: Cow<'a, str>,
    scope: &'a str,
    blob_oid: &'a str,
    confidence: f64,
    status: &'a str,
    reasons: &'a [String],
    match_reason: &'a str,
    is_canary: bool,
    discovery_query: &'a str,
    validation_status: &'a str,
    validation_method: &'a str,
    quota_status: &'a str,
    quota_kind: &'a str,
    quota_raw: &'a str,
    repo_source: &'a str,
    candidate_class: &'a str,
    key_verdict: &'a str,
    context_class: &'a str,
    context_flags: &'a [String],
    redacted_line_text: Cow<'a, str>,
}

impl<'a> JsonFinding<'a> {
    fn new(candidate: &'a Candidate, masked: bool, plan: &MaskPlan) -> Self {
        let raw_key: Cow<'a, str> = if masked {
            Cow::Owned(mask_key(&candidate.raw_key))
        } else {
            Cow::Borrowed(candidate.raw_key.as_str())
        };
        let line_text: Cow<'a, str> = if masked {
            plan.mask_line(&candidate.line_text)
        } else {
            Cow::Borrowed(candidate.line_text.as_str())
        };
        let redacted_line_text: Cow<'a, str> = if masked {
            plan.mask_line(&candidate.redacted_line_text)
        } else {
            Cow::Borrowed(candidate.redacted_line_text.as_str())
        };
        Self {
            repo: candidate.repo.as_str(),
            provider: candidate.provider.as_str(),
            key_type: candidate.key_type.as_str(),
            raw_key,
            fingerprint: candidate.fingerprint.as_str(),
            path: candidate.path.as_str(),
            line: candidate.line,
            line_text,
            scope: candidate.scope.as_str(),
            blob_oid: candidate.blob_oid.as_str(),
            confidence: round3(candidate.confidence),
            status: candidate.status.as_str(),
            reasons: candidate.reasons.as_slice(),
            match_reason: candidate.match_reason.as_str(),
            is_canary: candidate.is_canary,
            discovery_query: candidate.discovery_query.as_str(),
            validation_status: candidate.validation_status.as_str(),
            validation_method: candidate.validation_method.as_str(),
            quota_status: candidate.quota_status.as_str(),
            quota_kind: candidate.quota_kind.as_str(),
            quota_raw: candidate.quota_raw.as_str(),
            repo_source: candidate.repo_source.as_str(),
            candidate_class: candidate.candidate_class.as_str(),
            key_verdict: candidate.key_verdict.as_str(),
            context_class: candidate.context_class.as_str(),
            context_flags: candidate.context_flags.as_slice(),
            redacted_line_text,
        }
    }
}
