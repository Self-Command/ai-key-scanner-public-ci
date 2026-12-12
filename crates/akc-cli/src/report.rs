//! Run artifacts: `candidates.csv`, `report.json`, `report.md` and
//! `summary.json`.
//!
//! A run directory keeps the four artifacts described by design section 6.1:
//!
//! * `candidates.csv` — the fixed 22-column 0.3.0 view, written by
//!   [`akc_report::write_csv`] (cleartext by default, `--masked` optional);
//! * `report.json` — the 0.3.0 report shape (`scope`, `summary`, `canary`,
//!   `discovery`, per-repository `repos` with their findings) so the panel can
//!   ingest `report.summary.coverage` and `report.summary.keyword_engine`;
//! * `report.md` — the human-readable report from [`akc_report::write_markdown`];
//! * `summary.json` — the typed run summary ([`RunSummary`]), the machine
//!   readable contract the panel launcher and CI use.
//!
//! The summary counters reuse the 0.3.0 `ScanStats.to_dict()` field set
//! ([`SummaryCounters`]). Masking follows design D11: reports are cleartext by
//! default and `--masked` replaces every raw key (longest key first in free
//! text), exactly like 0.3.0's masked report pass.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use akc_core::mask_key;
use akc_core::models::{Candidate, HeadMode, OutputFormat, RepoInfo, ScanStats};
use serde::Serialize;

/// File name of the 22-column candidate export.
pub const CANDIDATES_FILE: &str = "candidates.csv";
/// File name of the structured report.
pub const REPORT_JSON_FILE: &str = "report.json";
/// File name of the Markdown report.
pub const REPORT_MARKDOWN_FILE: &str = "report.md";
/// File name of the typed run summary.
pub const SUMMARY_FILE: &str = "summary.json";

/// The 0.3.0 `ScanStats.to_dict()` counters.
///
/// These are the aggregate numbers the panel and the CLI summaries consume.
/// `repos_with_survivors`, `canary_*` and the rates are derived exactly like
/// [`ScanStats`] derives them (4-decimal rounding).
#[derive(Debug, Clone, Serialize)]
pub struct SummaryCounters {
    /// Repositories scanned.
    pub repos_scanned: u64,
    /// Blobs read and scanned.
    pub blobs_scanned: u64,
    /// Blobs skipped by a filter.
    pub blobs_skipped: u64,
    /// Raw matches before policy filtering.
    pub raw_candidates: u64,
    /// Candidates dropped as obvious fakes.
    pub obvious_fake_dropped: u64,
    /// Candidates dropped for low confidence.
    pub low_confidence_dropped: u64,
    /// Candidates reported by Kingfisher history.
    pub kingfisher_raw_candidates: u64,
    /// Kingfisher candidates that survived policy.
    pub kingfisher_survivors: u64,
    /// Surviving candidate occurrences.
    pub survivors: u64,
    /// Unique survivors by fingerprint.
    pub unique_survivors: u64,
    /// Unique findings by `(repo, fingerprint, path, line)`.
    pub findings: u64,
    /// Repositories with at least one survivor.
    pub repos_with_survivors: u64,
    /// Survivors divided by raw candidates.
    pub survivor_rate: f64,
    /// Repositories with survivors divided by repositories scanned.
    pub repo_hit_rate: f64,
    /// Canary keys planted.
    pub canary_expected: u64,
    /// Canary keys recovered.
    pub canary_found: u64,
    /// Canary keys recovered divided by keys planted.
    pub canary_recall: f64,
    /// Survivors per provider.
    pub by_provider: BTreeMap<String, u64>,
    /// Survivors per scope.
    pub by_scope: BTreeMap<String, u64>,
    /// Dropped candidates per reason.
    pub drop_reasons: BTreeMap<String, u64>,
}

impl SummaryCounters {
    /// Project a [`ScanStats`] onto the 0.3.0 dictionary shape.
    pub fn from_stats(stats: &ScanStats) -> Self {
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

/// Canary self-check result recorded on the run.
///
/// Only counts are stored; a canary key value is never written to an artifact.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CanarySummary {
    /// Keys planted in the synthetic canary repository (0 for normal runs).
    pub expected: u64,
    /// Keys recovered.
    pub found: u64,
    /// `found / expected`; 0 when nothing was planted.
    pub recall: f64,
    /// Whether every planted key was recovered (true when nothing was planted).
    pub passed: bool,
}

/// `summary.coverage` block, shaped like the 0.3.0 pipeline summary.
#[derive(Debug, Clone, Serialize)]
pub struct CoverageBlock {
    /// `head_only` (the full-history mode is not wired in this milestone).
    pub mode: String,
    /// How the HEAD tree was obtained.
    pub head_coverage: String,
    /// How history was covered.
    pub history_coverage: String,
    /// Bounds applied to the history scan.
    pub history_bounds: Vec<String>,
    /// Whether the whole Git history was covered.
    pub exhaustive_full_history: bool,
    /// Human-readable coverage note (kept in the 0.3.0 Chinese wording).
    pub exhaustive_note: String,
    /// Detector that produced the candidates.
    pub detector: String,
}

impl CoverageBlock {
    /// The coverage block of a HEAD-only run.
    pub fn head_only(head_mode: HeadMode) -> Self {
        let head_coverage = match head_mode {
            HeadMode::Shallow => {
                "depth=1 single-branch shallow checkout; complete HEAD tree subject to path/size caps"
                    .to_owned()
            }
            HeadMode::Api => "default branch tree; truncated tree is flagged".to_owned(),
        };
        let detector = match head_mode {
            HeadMode::Shallow => "builtin rules (shallow HEAD)".to_owned(),
            HeadMode::Api => "builtin rules via Gitee tree/blob API (HEAD only)".to_owned(),
        };
        Self {
            mode: "head_only".to_owned(),
            head_coverage,
            history_coverage: "disabled (HEAD-only mode)".to_owned(),
            history_bounds: Vec::new(),
            exhaustive_full_history: false,
            exhaustive_note: "本次只扫描 HEAD，不扫描历史。".to_owned(),
            detector,
        }
    }
}

/// `summary.pipeline` block with the run control counters.
#[derive(Debug, Clone, Serialize)]
pub struct PipelineBlock {
    /// Wall-clock run duration in seconds.
    pub duration_s: f64,
    /// Caller-assigned run id.
    pub run_id: String,
    /// Whether the run resumed from the state database.
    pub resumed: bool,
    /// Repositories accepted into the queue.
    pub repos_discovered: u64,
    /// Repositories whose scan finished (successfully or not).
    pub repos_completed: u64,
    /// Repositories that failed.
    pub repos_failed: u64,
    /// Repositories skipped because the state database already attempted them.
    pub repos_skipped: u64,
    /// Repositories rejected by the per-owner cap.
    pub owner_capped: u64,
    /// Configured per-owner cap.
    pub max_repos_per_owner: u32,
    /// Requested success target (see [`PipelineBlock::shortfall`]).
    pub target_repos: u32,
    /// Repositories missing versus [`Self::target_repos`].
    pub shortfall: u64,
    /// Stable stop reason (`target_reached`, `manual_only`, ...).
    pub completion_reason: String,
    /// Survivor occurrences that produced a `finding` event.
    pub survivor_events: u64,
    /// Unique survivor fingerprints.
    pub unique_survivors: u64,
    /// Seconds until the first survivor, when any was found.
    pub first_hit_s: Option<f64>,
    /// Repositories discovered per minute.
    pub discover_per_min: f64,
    /// Repositories completed per minute.
    pub scan_per_min: f64,
    /// Median repository scan duration.
    pub latency_p50_s: Option<f64>,
    /// 95th percentile repository scan duration.
    pub latency_p95_s: Option<f64>,
    /// Configured worker count (the current pipeline runs repositories serially).
    pub workers: usize,
    /// Number of lines in `events.jsonl`, including this run's `pipeline_done`.
    pub events: u64,
}

/// `summary.state` block: a snapshot of the scanner state database.
#[derive(Debug, Clone, Serialize)]
pub struct StateBlock {
    /// Repositories discovered but not yet scanned.
    pub discovered: u64,
    /// Repositories currently owned by a scanner.
    pub scanning: u64,
    /// Repositories that completed.
    pub done: u64,
    /// Repositories that failed.
    pub failed: u64,
    /// Every row in the table.
    pub total: u64,
    /// `done + failed`.
    pub finished: u64,
}

impl StateBlock {
    /// Build the block from the store counters.
    pub fn from_counts(counts: akc_store::Counts) -> Self {
        Self {
            discovered: counts.discovered,
            scanning: counts.scanning,
            done: counts.done,
            failed: counts.failed,
            total: counts.total,
            finished: counts.finished,
        }
    }
}

/// Paths of the artifacts written by one run.
#[derive(Debug, Clone, Serialize)]
pub struct ArtifactPaths {
    /// `events.jsonl`.
    pub events: String,
    /// `candidates.csv`.
    pub candidates_csv: String,
    /// `report.json`, when the output format includes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_json: Option<String>,
    /// `report.md`, when the output format includes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_markdown: Option<String>,
    /// `summary.json`.
    pub summary_json: String,
}

impl ArtifactPaths {
    /// The artifact paths of a run writing into `out_dir`.
    pub fn for_out_dir(out_dir: &Path, format: OutputFormat) -> Self {
        let path = |name: &str| out_dir.join(name).display().to_string();
        Self {
            events: path(crate::events::EVENTS_FILE),
            candidates_csv: path(CANDIDATES_FILE),
            report_json: matches!(format, OutputFormat::All | OutputFormat::Json)
                .then(|| path(REPORT_JSON_FILE)),
            report_markdown: matches!(format, OutputFormat::All | OutputFormat::Markdown)
                .then(|| path(REPORT_MARKDOWN_FILE)),
            summary_json: path(SUMMARY_FILE),
        }
    }

    /// One-line rendering for the CLI summary, listing only written artifacts.
    pub fn display_line(&self) -> String {
        let mut parts = vec![
            format!("events={}", self.events),
            format!("candidates={}", self.candidates_csv),
        ];
        if let Some(path) = &self.report_json {
            parts.push(format!("report={path}"));
        }
        if let Some(path) = &self.report_markdown {
            parts.push(format!("markdown={path}"));
        }
        parts.push(format!("summary={}", self.summary_json));
        parts.join(" ")
    }
}

/// One repository's contribution to the run.
#[derive(Debug, Clone)]
pub struct RepoReport {
    /// Repository metadata.
    pub repo: RepoInfo,
    /// Per-repository counters.
    pub stats: ScanStats,
    /// Every candidate, dropped ones included.
    pub findings: Vec<Candidate>,
    /// Failure reason; empty on success.
    pub error: String,
    /// Wall-clock duration including the clone.
    pub duration_s: f64,
    /// Run-level partial reasons contributed by this repository.
    pub partial_reasons: Vec<String>,
}

/// Typed `summary.json` document.
#[derive(Debug, Clone, Serialize)]
pub struct RunSummary {
    /// Generation timestamp (RFC 3339, UTC).
    pub generated_at: String,
    /// Caller-assigned run id.
    pub run_id: String,
    /// Run directory.
    pub out_dir: String,
    /// `head` (full history is not wired in this milestone).
    pub scan_mode: String,
    /// `shallow` or `api`.
    pub head_mode: String,
    /// `keyword` or `manual`.
    pub discovery_mode: String,
    /// `completed`, `partial` or `failed`.
    pub status: String,
    /// Whether the run is run-level partial.
    pub partial: bool,
    /// Reasons the run is partial (`max_files`, `total_bytes`, ...).
    pub partial_reasons: Vec<String>,
    /// Stable stop reason.
    pub completion_reason: String,
    /// Discovery failure text; empty when discovery succeeded.
    pub discovery_error: String,
    /// Wall-clock duration in seconds.
    pub duration_s: f64,
    /// Repositories accepted into the queue.
    pub repos_discovered: u64,
    /// Repositories scanned.
    pub repos_scanned: u64,
    /// Repositories that completed successfully in this run.
    pub repos_done: u64,
    /// Repositories that failed in this run.
    pub repos_failed: u64,
    /// Repositories skipped because the state database already attempted them.
    pub repos_skipped: u64,
    /// Requested success target (`target_success`, else the repository budget).
    pub target_repos: u32,
    /// Repositories missing versus [`Self::target_repos`].
    pub shortfall: u64,
    /// Repositories rejected by the per-owner cap.
    pub owner_capped: u64,
    /// Raw candidates.
    pub raw: u64,
    /// Obvious fakes dropped.
    pub fake: u64,
    /// Surviving candidate occurrences.
    pub survivors: u64,
    /// Unique survivors by fingerprint.
    pub unique: u64,
    /// Canary self-check counters.
    pub canary: CanarySummary,
    /// The 0.3.0 `ScanStats.to_dict()` counters.
    pub counters: SummaryCounters,
    /// Coverage block.
    pub coverage: CoverageBlock,
    /// Run control block.
    pub pipeline: PipelineBlock,
    /// State database snapshot, when a state database was used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<StateBlock>,
    /// Keyword engine snapshot, when keyword discovery ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyword_engine: Option<serde_json::Value>,
    /// Discovery counters and health.
    pub discovery: serde_json::Value,
    /// Artifact paths.
    pub artifacts: ArtifactPaths,
}

/// Write every artifact selected by the run parameters.
///
/// `candidates.csv` and `summary.json` are always written;
/// `report.json`/`report.md` follow `params.output_format`.
///
/// # Errors
///
/// Returns an I/O error for any file that cannot be created or written.
pub fn write_artifacts(
    out_dir: &Path,
    summary: &RunSummary,
    repos: &[RepoReport],
    params: &akc_core::RunParams,
) -> io::Result<()> {
    std::fs::create_dir_all(out_dir)?;

    let rows: Vec<&Candidate> = repos
        .iter()
        .flat_map(|repo| repo.findings.iter())
        .filter(|candidate| params.include_dropped || !candidate.is_dropped())
        .collect();

    let csv_file = File::create(&summary.artifacts.candidates_csv)?;
    let mut csv_writer = BufWriter::new(csv_file);
    akc_report::write_csv(&mut csv_writer, rows.iter().copied(), params.masked)?;
    csv_writer.flush()?;

    if let Some(path) = &summary.artifacts.report_markdown {
        let file = File::create(path)?;
        let mut writer = BufWriter::new(file);
        akc_report::write_markdown(&mut writer, rows.iter().copied())?;
        writer.flush()?;
    }

    if let Some(path) = &summary.artifacts.report_json {
        write_report_json(Path::new(path), summary, repos, params.masked)?;
    }

    let file = File::create(&summary.artifacts.summary_json)?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, summary)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// Write the 0.3.0-shaped `report.json`.
fn write_report_json(
    path: &Path,
    summary: &RunSummary,
    repos: &[RepoReport],
    masked: bool,
) -> io::Result<()> {
    let plan = MaskPlan::new(repos);
    let documents: Vec<RepoDocument<'_>> = repos
        .iter()
        .map(|repo| RepoDocument::new(repo, masked, &plan))
        .collect();
    let report = ReportDocument {
        generated_at: summary.generated_at.clone(),
        tool: TOOL_NAME,
        version: env!("CARGO_PKG_VERSION"),
        scope: ScopeBlock {
            public_repositories_only: true,
            validation_mode: "optional_not_run",
            raw_keys_in_report: !masked,
            history_scope: "not_applicable",
            history_bounds: Vec::new(),
            exhaustive_full_history: false,
        },
        summary,
        canary: &summary.canary,
        discovery: &summary.discovery,
        repos: documents,
    };

    let file = File::create(path)?;
    let mut writer = BufWriter::new(file);
    serde_json::to_writer_pretty(&mut writer, &report)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

/// `tool` field of the report.
const TOOL_NAME: &str = "gitee-key-scan";

#[derive(Serialize)]
struct ReportDocument<'a> {
    generated_at: String,
    tool: &'static str,
    version: &'static str,
    scope: ScopeBlock,
    summary: &'a RunSummary,
    canary: &'a CanarySummary,
    discovery: &'a serde_json::Value,
    repos: Vec<RepoDocument<'a>>,
}

#[derive(Serialize)]
struct ScopeBlock {
    public_repositories_only: bool,
    validation_mode: &'static str,
    raw_keys_in_report: bool,
    history_scope: &'static str,
    history_bounds: Vec<String>,
    exhaustive_full_history: bool,
}

struct RepoDocument<'a> {
    document: RepoDocumentInner<'a>,
}

#[derive(Serialize)]
struct RepoDocumentInner<'a> {
    repo: RepoInfoDocument<'a>,
    findings: Vec<FindingDocument<'a>>,
    stats: SummaryCounters,
    error: &'a str,
    duration_seconds: f64,
}

impl<'a> RepoDocument<'a> {
    fn new(repo: &'a RepoReport, masked: bool, plan: &MaskPlan) -> Self {
        Self {
            document: RepoDocumentInner {
                repo: RepoInfoDocument::new(&repo.repo),
                findings: repo
                    .findings
                    .iter()
                    .map(|candidate| FindingDocument::new(candidate, masked, plan))
                    .collect(),
                stats: SummaryCounters::from_stats(&repo.stats),
                error: repo.error.as_str(),
                duration_seconds: round3(repo.duration_s),
            },
        }
    }
}

// Serde needs the wrapper to be transparent so `repos[]` keeps the 0.3.0 shape.
impl Serialize for RepoDocument<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.document.serialize(serializer)
    }
}

#[derive(Serialize)]
struct RepoInfoDocument<'a> {
    full_name: &'a str,
    repo_id: Option<i64>,
    html_url: &'a str,
    clone_url: &'a str,
    created_at: &'a str,
    updated_at: &'a str,
    pushed_at: &'a str,
    stars: u64,
    forks: u64,
    fork: bool,
    size_kb: u64,
    source: &'a str,
}

impl<'a> RepoInfoDocument<'a> {
    fn new(repo: &'a RepoInfo) -> Self {
        Self {
            full_name: repo.full_name.as_str(),
            repo_id: repo.repo_id,
            html_url: repo.html_url.as_str(),
            clone_url: repo.clone_url.as_str(),
            created_at: repo.created_at.as_str(),
            updated_at: repo.updated_at.as_str(),
            pushed_at: repo.pushed_at.as_str(),
            stars: repo.stars,
            forks: repo.forks,
            fork: repo.fork,
            size_kb: repo.size_kb,
            source: repo.source.as_str(),
        }
    }
}

/// The 0.3.0 `Candidate.to_public_dict()` view.
#[derive(Serialize)]
struct FindingDocument<'a> {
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
    discovery_query: Cow<'a, str>,
    validation_status: &'a str,
    validation_method: &'a str,
    quota_status: &'a str,
    quota_kind: &'a str,
    quota_raw: Cow<'a, str>,
}

impl<'a> FindingDocument<'a> {
    fn new(candidate: &'a Candidate, masked: bool, plan: &MaskPlan) -> Self {
        if masked {
            Self {
                repo: candidate.repo.as_str(),
                provider: candidate.provider.as_str(),
                key_type: candidate.key_type.as_str(),
                raw_key: Cow::Owned(mask_key(&candidate.raw_key)),
                fingerprint: candidate.fingerprint.as_str(),
                path: candidate.path.as_str(),
                line: candidate.line,
                line_text: plan.mask(&candidate.line_text),
                scope: candidate.scope.as_str(),
                blob_oid: candidate.blob_oid.as_str(),
                confidence: round3(candidate.confidence),
                status: candidate.status.as_str(),
                reasons: candidate.reasons.as_slice(),
                match_reason: candidate.match_reason.as_str(),
                is_canary: candidate.is_canary,
                discovery_query: plan.mask(&candidate.discovery_query),
                validation_status: candidate.validation_status.as_str(),
                validation_method: candidate.validation_method.as_str(),
                quota_status: candidate.quota_status.as_str(),
                quota_kind: candidate.quota_kind.as_str(),
                quota_raw: plan.mask(&candidate.quota_raw),
            }
        } else {
            Self {
                repo: candidate.repo.as_str(),
                provider: candidate.provider.as_str(),
                key_type: candidate.key_type.as_str(),
                raw_key: Cow::Borrowed(candidate.raw_key.as_str()),
                fingerprint: candidate.fingerprint.as_str(),
                path: candidate.path.as_str(),
                line: candidate.line,
                line_text: Cow::Borrowed(candidate.line_text.as_str()),
                scope: candidate.scope.as_str(),
                blob_oid: candidate.blob_oid.as_str(),
                confidence: round3(candidate.confidence),
                status: candidate.status.as_str(),
                reasons: candidate.reasons.as_slice(),
                match_reason: candidate.match_reason.as_str(),
                is_canary: candidate.is_canary,
                discovery_query: Cow::Borrowed(candidate.discovery_query.as_str()),
                validation_status: candidate.validation_status.as_str(),
                validation_method: candidate.validation_method.as_str(),
                quota_status: candidate.quota_status.as_str(),
                quota_kind: candidate.quota_kind.as_str(),
                quota_raw: Cow::Borrowed(candidate.quota_raw.as_str()),
            }
        }
    }
}

/// Longest-key-first replacement plan, mirroring 0.3.0's masked report pass.
struct MaskPlan {
    replacements: Vec<(String, String)>,
}

impl MaskPlan {
    fn new(repos: &[RepoReport]) -> Self {
        let mut keys: Vec<&str> = repos
            .iter()
            .flat_map(|repo| repo.findings.iter())
            .map(|candidate| candidate.raw_key.as_str())
            .filter(|key| !key.is_empty())
            .collect();
        keys.sort_unstable_by(|left, right| {
            right
                .chars()
                .count()
                .cmp(&left.chars().count())
                .then_with(|| left.cmp(right))
        });
        keys.dedup();
        Self {
            replacements: keys
                .into_iter()
                .map(|key| (key.to_owned(), mask_key(key)))
                .collect(),
        }
    }

    fn mask<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut masked: Cow<'a, str> = Cow::Borrowed(text);
        for (raw, replacement) in &self.replacements {
            if masked.contains(raw.as_str()) {
                masked = Cow::Owned(masked.replace(raw.as_str(), replacement.as_str()));
            }
        }
        masked
    }
}

/// Round to three decimals like Python's `round(value, 3)`.
pub(crate) fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    use akc_core::models::{HeadMode, OutputFormat};

    #[test]
    fn artifact_paths_follow_the_output_format() {
        let out = Path::new("run");
        let all = ArtifactPaths::for_out_dir(out, OutputFormat::All);
        assert!(all.report_json.is_some());
        assert!(all.report_markdown.is_some());

        let json = ArtifactPaths::for_out_dir(out, OutputFormat::Json);
        assert!(json.report_json.is_some());
        assert!(json.report_markdown.is_none());

        let csv = ArtifactPaths::for_out_dir(out, OutputFormat::Csv);
        assert!(csv.report_json.is_none());
        assert!(csv.report_markdown.is_none());
        assert!(csv.display_line().contains("candidates="));
        assert!(csv.display_line().contains("summary="));
    }

    #[test]
    fn counters_projection_matches_the_stats_view() {
        let candidate = Candidate {
            repo: "owner/repo".to_owned(),
            provider: "openai".to_owned(),
            raw_key: "sk-proj-test".to_owned(),
            fingerprint: "abc".to_owned(),
            path: "a.env".to_owned(),
            line: 1,
            scope: "head".to_owned(),
            ..Candidate::default()
        };
        let mut stats = ScanStats {
            repos_scanned: 1,
            ..ScanStats::default()
        };
        stats.record(&candidate, false);
        let counters = SummaryCounters::from_stats(&stats);
        assert_eq!(counters.raw_candidates, 1);
        assert_eq!(counters.survivors, 1);
        assert_eq!(counters.unique_survivors, 1);
        assert_eq!(counters.by_scope.get("head"), Some(&1));
    }

    #[test]
    fn coverage_block_follows_the_head_mode() {
        let shallow = CoverageBlock::head_only(HeadMode::Shallow);
        assert_eq!(shallow.mode, "head_only");
        assert!(shallow.head_coverage.contains("depth=1"));
        assert!(shallow.exhaustive_note.contains("HEAD"));
        assert!(!shallow.exhaustive_full_history);
    }

    #[test]
    fn mask_plan_replaces_the_longest_key_first() {
        let short = Candidate {
            raw_key: "sk-proj-abc".to_owned(),
            line_text: "A=sk-proj-abc B=sk-proj-abcdef".to_owned(),
            ..Candidate::default()
        };
        let long = Candidate {
            raw_key: "sk-proj-abcdef".to_owned(),
            line_text: String::new(),
            ..Candidate::default()
        };
        let repo = RepoReport {
            repo: RepoInfo::new("owner/repo"),
            stats: ScanStats::default(),
            findings: vec![short, long],
            error: String::new(),
            duration_s: 0.0,
            partial_reasons: Vec::new(),
        };
        let plan = MaskPlan::new(&[repo]);
        let masked = plan.mask("A=sk-proj-abc B=sk-proj-abcdef");
        assert!(!masked.contains("sk-proj-abc"));
        assert!(!masked.contains("sk-proj-abcdef"));
    }
}
