//! Writer for `report.md`.
//!
//! The Markdown report is the human-readable counterpart of `report.json`:
//! summary statistics, a repository table and a candidate table. It never
//! prints a raw key, even when the JSON/CSV artifacts are written in cleartext
//! mode, so it is safe to attach to a ticket without an extra masking pass.
//!
//! The section titles, summary metric labels and the "Only survivors are
//! listed" wording follow the 0.3.0 renderer. The repository table is new: a
//! standalone report has no repository metadata beyond the candidate rows, so
//! it aggregates the rows by repository instead.

use std::collections::BTreeMap;
use std::io::{self, Write};

use akc_core::format_rfc3339;
use akc_core::models::{Candidate, ScanStats};
use chrono::Utc;

use crate::{distinct_repos, format_confidence, format_number};

/// Write `report.md` to `writer`.
///
/// The output contains `## Summary`, `## Repositories` and `## Findings`, in
/// that order, plus the provider/drop-reason breakdowns when they are non-empty.
/// Dropped candidate statuses are excluded from the findings table (0.3.0
/// behaviour) while the repository table counts every row and shows how many
/// survived.
///
/// Producing the summary and repository sections before the candidate rows
/// requires walking the single-pass iterator once up front; only references to
/// the caller's candidates are retained.
pub fn write_markdown<'a, W, I>(writer: &mut W, rows: I) -> io::Result<()>
where
    W: Write + ?Sized,
    I: IntoIterator<Item = &'a Candidate>,
{
    let rows: Vec<&Candidate> = rows.into_iter().collect();

    let mut stats = ScanStats::default();
    for &candidate in &rows {
        stats.record(candidate, candidate.is_canary);
    }
    stats.repos_scanned = distinct_repos(&rows);
    let repos = repository_rows(&rows);

    writeln!(writer, "# Gitee AI Key Exposure Scan")?;
    writeln!(writer)?;
    writeln!(writer, "- Generated: `{}`", format_rfc3339(Utc::now()))?;
    writeln!(writer, "- Scope: public repositories only")?;
    writeln!(writer, "- Network validation: **optional_not_run**")?;
    writeln!(writer, "- Raw keys in report: **masked**")?;
    writeln!(writer)?;

    write_summary(writer, &stats)?;
    write_breakdowns(writer, &stats)?;
    write_repositories(writer, &repos)?;
    write_findings(writer, &rows)?;

    Ok(())
}

fn write_summary<W: Write + ?Sized>(writer: &mut W, stats: &ScanStats) -> io::Result<()> {
    writeln!(writer, "## Summary")?;
    writeln!(writer)?;
    writeln!(writer, "| Metric | Value |")?;
    writeln!(writer, "|---|---:|")?;
    let metrics = [
        ("Repos scanned", stats.repos_scanned.to_string()),
        ("Blobs scanned", stats.blobs_scanned.to_string()),
        ("Blobs skipped", stats.blobs_skipped.to_string()),
        ("Raw candidates", stats.raw_candidates.to_string()),
        (
            "Obvious fake dropped",
            stats.obvious_fake_dropped.to_string(),
        ),
        (
            "Low-confidence dropped",
            stats.low_confidence_dropped.to_string(),
        ),
        ("Survivors", stats.survivors.to_string()),
        ("Unique survivors", stats.unique_survivors.to_string()),
        ("Findings", stats.findings.to_string()),
        (
            "Repos with survivors",
            stats.repos_with_survivors().to_string(),
        ),
        ("Survivor rate", format_number(stats.survivor_rate())),
        ("Repo hit rate", format_number(stats.repo_hit_rate())),
        ("Canary expected", stats.canary_expected.to_string()),
        ("Canary found", stats.canary_found().to_string()),
        ("Canary recall", format_number(stats.canary_recall())),
    ];
    for (label, value) in metrics {
        writeln!(writer, "| {label} | {value} |")?;
    }
    writeln!(writer)
}

fn write_breakdowns<W: Write + ?Sized>(writer: &mut W, stats: &ScanStats) -> io::Result<()> {
    if !stats.by_provider.is_empty() {
        writeln!(writer)?;
        writeln!(writer, "## Survivors by provider")?;
        writeln!(writer)?;
        writeln!(writer, "| Provider | Count |")?;
        writeln!(writer, "|---|---:|")?;
        for (provider, count) in &stats.by_provider {
            writeln!(writer, "| {} | {count} |", cell(provider))?;
        }
    }
    if !stats.drop_reasons.is_empty() {
        writeln!(writer)?;
        writeln!(writer, "## Dropped by reason")?;
        writeln!(writer)?;
        writeln!(writer, "| Reason | Count |")?;
        writeln!(writer, "|---|---:|")?;
        for (reason, count) in &stats.drop_reasons {
            writeln!(writer, "| {} | {count} |", cell(reason))?;
        }
    }
    Ok(())
}

/// Per-repository aggregation derived from the candidate rows.
struct RepositoryRow {
    source: String,
    candidates: u64,
    survivors: u64,
}

fn repository_rows(rows: &[&Candidate]) -> BTreeMap<String, RepositoryRow> {
    let mut repos: BTreeMap<String, RepositoryRow> = BTreeMap::new();
    for &candidate in rows {
        let entry = repos
            .entry(candidate.repo.clone())
            .or_insert_with(|| RepositoryRow {
                source: candidate.repo_source.clone(),
                candidates: 0,
                survivors: 0,
            });
        if entry.source.is_empty() && !candidate.repo_source.is_empty() {
            entry.source.clone_from(&candidate.repo_source);
        }
        entry.candidates += 1;
        if !candidate.is_dropped() {
            entry.survivors += 1;
        }
    }
    repos
}

fn write_repositories<W: Write + ?Sized>(
    writer: &mut W,
    repos: &BTreeMap<String, RepositoryRow>,
) -> io::Result<()> {
    writeln!(writer, "## Repositories")?;
    writeln!(writer)?;
    writeln!(writer, "| Repository | Source | Candidates | Survivors |")?;
    writeln!(writer, "|---|---|---:|---:|")?;
    if repos.is_empty() {
        writeln!(writer, "No repositories.")?;
    } else {
        for (repo, aggregate) in repos {
            writeln!(
                writer,
                "| {} | {} | {} | {} |",
                cell(repo),
                cell(&aggregate.source),
                aggregate.candidates,
                aggregate.survivors
            )?;
        }
    }
    writeln!(writer)
}

fn write_findings<W: Write + ?Sized>(writer: &mut W, rows: &[&Candidate]) -> io::Result<()> {
    writeln!(writer, "## Findings")?;
    writeln!(writer)?;
    writeln!(
        writer,
        "Only survivors are listed. These are **unverified candidates** unless a separate validation step was run."
    )?;
    writeln!(writer)?;

    let survivors: Vec<&Candidate> = rows
        .iter()
        .copied()
        .filter(|candidate| !candidate.is_dropped())
        .collect();
    if survivors.is_empty() {
        writeln!(writer, "No surviving candidates.")?;
        return Ok(());
    }

    writeln!(
        writer,
        "| Repo | Provider | Key type | Scope | Location | Confidence | Status |"
    )?;
    writeln!(writer, "|---|---|---|---|---|---:|---|")?;
    for candidate in survivors {
        let location = format!("{}:{}", candidate.path, candidate.line);
        writeln!(
            writer,
            "| {} | {} | {} | {} | {} | {} | {} |",
            cell(&candidate.repo),
            cell(&candidate.provider),
            cell(&candidate.key_type),
            cell(&candidate.scope),
            cell(&location),
            format_confidence(candidate.confidence),
            cell(&candidate.status)
        )?;
    }
    Ok(())
}

/// Escape a value for a Markdown table cell, like 0.3.0's `_cell`.
fn cell(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '|' => escaped.push_str("\\|"),
            '\n' | '\r' => escaped.push(' '),
            _ => escaped.push(character),
        }
    }
    escaped
}
