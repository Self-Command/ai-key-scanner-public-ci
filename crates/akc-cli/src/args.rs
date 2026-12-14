//! Command-line surface for `gitee-key-scan`.
//!
//! This module only describes and validates arguments; runtime behavior lives
//! in [`crate::commands`]. Every default that also exists in
//! [`akc_core::config`] is referenced from there instead of being duplicated,
//! so the CLI, the scanner and the panel cannot drift apart.

use std::path::PathBuf;
use std::str::FromStr;

use akc_core::RunParams;
use akc_core::config::{
    DEFAULT_CLI_VALIDATION_CONCURRENCY, DEFAULT_CLI_VALIDATION_TIMEOUT_SECS,
    DEFAULT_CLONE_TIMEOUT_SECS, DEFAULT_CODE_PREFILTER_CONCURRENCY,
    DEFAULT_CODE_PREFILTER_MIN_HITS, DEFAULT_CODE_PREFILTER_RETRIES,
    DEFAULT_CODE_PREFILTER_TIMEOUT_SECS, DEFAULT_FETCH_WORKERS, DEFAULT_HEAD_TOTAL_BYTES,
    DEFAULT_HEAD_WORKERS, DEFAULT_HISTORY_PAGES, DEFAULT_HISTORY_WORKERS, DEFAULT_KINGFISHER_BIN,
    DEFAULT_KINGFISHER_JOBS, DEFAULT_KINGFISHER_MAX_FILE_SIZE_MB, DEFAULT_KINGFISHER_TIMEOUT_SECS,
    DEFAULT_LARGE_REPO_FILES, DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_FILES, DEFAULT_MAX_FORKS,
    DEFAULT_MAX_REPOS, DEFAULT_MAX_REPOS_PER_OWNER, DEFAULT_MAX_RUN_SECS, DEFAULT_MAX_STARS,
    DEFAULT_REPO_RELEVANCE_MIN_SCORE, DEFAULT_REPO_RETRIES, DEFAULT_REPO_RETRY_DELAY_SECS,
    DEFAULT_REPO_TIMEOUT_SECS, DEFAULT_SCAN_HEARTBEAT_SECS, DEFAULT_SCAN_PROGRESS_TIMEOUT_SECS,
    DEFAULT_SINCE_DAYS, DEFAULT_TARGET_SUCCESS, DEFAULT_VALIDATION_CONCURRENCY,
    DEFAULT_VALIDATION_TIMEOUT_SECS,
};
use akc_core::models::{HeadMode, LargeRepoMode, OutputFormat, ScanMode};
use clap::{Args, Parser, Subcommand, ValueEnum};

/// Temporary panel bind defaults. Task 1.6/M5 moves these into the panel crate.
const DEFAULT_PANEL_HOST: &str = "127.0.0.1";
const DEFAULT_PANEL_PORT: u16 = 8000;
/// 0.3.0 working directory for canary and mirror data.
const DEFAULT_WORK_DIR: &str = "work";

/// Root command. The parser owns `--help`, `--version` and exit code 2.
#[derive(Debug, Parser)]
#[command(
    name = "gitee-key-scan",
    bin_name = "gitee-key-scan",
    version,
    about = "Defensive AI API key exposure scanner for Gitee repositories",
    long_about = "Defensive AI API key exposure scanner for Gitee repositories.\n\
                  Discovery is keyword-only; HEAD scanning uses the 72 built-in rules and \
                  full history is delegated to Kingfisher.",
    after_help = "Safety: reports are cleartext by default (0.3.0 compatibility). \
                  Use --masked whenever an artifact may leave the operator workstation.",
    disable_help_subcommand = true,
    propagate_version = true,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Subcommand to run.
    #[command(subcommand)]
    pub command: Command,
}

/// The nine supported subcommands.
#[derive(Debug, Subcommand)]
// Clap subcommands own their parsed payload; the enum is built once per run.
#[allow(clippy::large_enum_variant)]
pub enum Command {
    /// Scan explicit repositories (URL or local path).
    Scan(ScanArgs),
    /// Discover candidate Gitee repositories (auto channel chain by default).
    Discover(SharedArgs),
    /// Discover and scan in one live pipeline.
    Pipeline(SharedArgs),
    /// List the 72 built-in provider detection rules.
    Providers(ProvidersArgs),
    /// Validate raw keys from a findings CSV.
    Validate(ValidateArgs),
    /// Build and scan a synthetic canary repository.
    Canary(CanaryArgs),
    /// Print the production parameter guide.
    Help(HelpArgs),
    /// Serve the panel HTTP API (not implemented yet; exits 3).
    Serve(ServeArgs),
    /// Apply PostgreSQL schema migrations (not implemented yet; exits 3).
    Migrate(MigrateArgs),
}

/// Arguments shared by every scanner entry point.
///
/// This is the 0.3.0 parameter surface used by the panel: auto/recent/live/
/// range/keyword discovery, HEAD/history selection, path filtering,
/// Kingfisher passthrough and report masking.
#[derive(Debug, Args)]
pub struct SharedArgs {
    // ------------------------------------------------------------------
    // Discovery
    // ------------------------------------------------------------------
    /// Keyword search query (repeatable).
    #[arg(long, value_name = "TEXT")]
    pub query: Vec<String>,

    /// File with one keyword search query per line.
    #[arg(long, value_name = "PATH")]
    pub query_file: Option<PathBuf>,

    /// Run-scoped keyword engine configuration written by the panel.
    #[arg(long, value_name = "PATH")]
    pub keyword_config: Option<PathBuf>,

    /// Shared per-mode keyword-engine state (loaded before scheduling).
    #[arg(long, value_name = "PATH")]
    pub keyword_stats: Option<PathBuf>,

    /// Append-only validation feedback exported by the panel.
    #[arg(long, value_name = "PATH")]
    pub keyword_feedback: Option<PathBuf>,

    /// Discovery channel chain: auto, keyword or range-id.
    #[arg(
        long,
        default_value = "keyword",
        value_parser = parse_discovery_mode,
        value_name = "auto|keyword|range-id"
    )]
    pub discovery_mode: String,

    /// Range-id discovery upper bound; 0 uses the calibrated default.
    #[arg(long, default_value_t = 0, value_name = "ID")]
    pub range_top_id: u64,

    /// Range-id discovery cursor.
    #[arg(long, default_value_t = 0, value_name = "ID")]
    pub range_cursor: u64,

    /// Range-id discovery lower bound.
    #[arg(long, default_value_t = 0, value_name = "ID")]
    pub range_bottom_id: u64,

    /// Range-id probe batch size.
    #[arg(long, default_value_t = 300, value_name = "N")]
    pub range_id_batch: u32,

    /// Range-id probe workers.
    #[arg(long, default_value_t = 8, value_name = "N")]
    pub range_id_workers: u32,

    /// Range boundary guard.
    #[arg(long, default_value_t = 300, value_name = "N")]
    pub range_boundary_guard: u32,

    /// Range-id sweep direction.
    #[arg(long, default_value = "desc", value_parser = parse_direction, value_name = "asc|desc")]
    pub range_direction: String,

    /// Discovery look-back window in days.
    #[arg(long, default_value_t = DEFAULT_SINCE_DAYS, value_name = "DAYS")]
    pub since_days: u32,

    /// Maximum number of repositories to scan.
    #[arg(long, default_value_t = DEFAULT_MAX_REPOS, value_name = "N")]
    pub max_repos: u32,

    /// Maximum repositories accepted per owner.
    #[arg(long, default_value_t = DEFAULT_MAX_REPOS_PER_OWNER, value_name = "N")]
    pub max_repos_per_owner: u32,

    /// Enable the metadata relevance gate (opt-in, matching the Python panel).
    #[arg(long, overrides_with = "no_repo_relevance_enabled")]
    pub repo_relevance_enabled: bool,

    /// Disable the metadata relevance gate.
    #[arg(
        long = "no-repo-relevance-enabled",
        overrides_with = "repo_relevance_enabled"
    )]
    pub no_repo_relevance_enabled: bool,

    /// Minimum repository relevance score.
    #[arg(
        long,
        default_value_t = DEFAULT_REPO_RELEVANCE_MIN_SCORE,
        value_name = "N"
    )]
    pub repo_relevance_min_score: u32,

    /// Comma-separated extra strong relevance terms.
    #[arg(long, value_delimiter = ',', value_name = "CSV")]
    pub repo_relevance_strong_terms: Vec<String>,

    /// Comma-separated extra weak relevance terms.
    #[arg(long, value_delimiter = ',', value_name = "CSV")]
    pub repo_relevance_weak_terms: Vec<String>,

    /// Comma-separated repository-name exclusion regexes.
    #[arg(long, value_delimiter = ',', value_name = "CSV")]
    pub repo_relevance_exclude_patterns: Vec<String>,

    /// Exempt manual and seed repositories from the relevance gate.
    #[arg(long, overrides_with = "no_repo_relevance_manual_exempt")]
    pub repo_relevance_manual_exempt: bool,

    /// Do not exempt manual and seed repositories.
    #[arg(
        long = "no-repo-relevance-manual-exempt",
        overrides_with = "repo_relevance_manual_exempt"
    )]
    pub no_repo_relevance_manual_exempt: bool,

    /// Project code-signal prefilter mode.
    #[arg(
        long,
        default_value = "off",
        value_parser = parse_code_prefilter_mode,
        value_name = "off|code|hybrid"
    )]
    pub gitlab_code_prefilter_mode: String,

    /// Comma-separated project code-search queries.
    #[arg(long, value_delimiter = ',', value_name = "CSV")]
    pub gitlab_code_prefilter_queries: Vec<String>,

    /// Per-repository code-search query cap; 0 uses all queries.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub gitlab_code_prefilter_max_queries_per_repo: u32,

    /// Concurrent project code-search requests.
    #[arg(
        long,
        default_value_t = DEFAULT_CODE_PREFILTER_CONCURRENCY,
        value_parser = parse_concurrency,
        value_name = "N"
    )]
    pub gitlab_code_prefilter_concurrency: usize,

    /// Per-request code-search timeout in seconds.
    #[arg(
        long,
        default_value_t = DEFAULT_CODE_PREFILTER_TIMEOUT_SECS,
        value_parser = parse_positive_f64,
        value_name = "SECONDS"
    )]
    pub gitlab_code_prefilter_timeout: f64,

    /// Per-request code-search transport attempts.
    #[arg(
        long,
        default_value_t = DEFAULT_CODE_PREFILTER_RETRIES,
        value_parser = clap::value_parser!(u32).range(1..),
        value_name = "N"
    )]
    pub gitlab_code_prefilter_retries: u32,

    /// Number of distinct paths required for a code-signal hit.
    #[arg(
        long,
        default_value_t = DEFAULT_CODE_PREFILTER_MIN_HITS,
        value_parser = clap::value_parser!(u32).range(1..),
        value_name = "N"
    )]
    pub gitlab_code_prefilter_min_hits: u32,

    /// Allow hybrid mode to fall back after code misses.
    #[arg(long, overrides_with = "no_gitlab_code_prefilter_metadata_fallback")]
    pub gitlab_code_prefilter_metadata_fallback: bool,

    /// Disable hybrid-mode metadata fallback.
    #[arg(
        long = "no-gitlab-code-prefilter-metadata-fallback",
        overrides_with = "gitlab_code_prefilter_metadata_fallback"
    )]
    pub no_gitlab_code_prefilter_metadata_fallback: bool,

    /// Maximum repositories checked by the code prefilter; 0 disables.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub gitlab_code_prefilter_max_candidates: u64,

    /// Stop after this many repositories reach `done`; 0 disables (needs --state-db).
    #[arg(long, default_value_t = DEFAULT_TARGET_SUCCESS, value_name = "N")]
    pub target_success: u32,

    /// Extra acceptance slots used to replace failed repositories.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub replacement_buffer: u32,

    /// Whole-run wall-clock budget in seconds (0 is rejected by the CLI).
    #[arg(long, default_value_t = DEFAULT_MAX_RUN_SECS, value_name = "SECONDS")]
    pub max_run: u64,

    /// Per-repository wall-clock budget in seconds.
    #[arg(long, default_value_t = DEFAULT_REPO_TIMEOUT_SECS, value_name = "SECONDS")]
    pub repo_timeout: u64,

    /// Scanner heartbeat interval in seconds.
    #[arg(long, default_value_t = DEFAULT_SCAN_HEARTBEAT_SECS, value_name = "SECONDS")]
    pub scan_heartbeat: u64,

    /// Panel liveness threshold when no heartbeat arrives.
    #[arg(long, default_value_t = DEFAULT_SCAN_PROGRESS_TIMEOUT_SECS, value_name = "SECONDS")]
    pub scan_progress_timeout: u64,

    /// Retry repositories that previously failed.
    #[arg(long)]
    pub retry_failed: bool,

    /// Repository creation lower bound (ISO-8601).
    #[arg(long, value_name = "ISO8601")]
    pub created_after: Option<String>,

    /// Repository creation upper bound (ISO-8601).
    #[arg(long, value_name = "ISO8601")]
    pub created_before: Option<String>,

    /// Maximum repository stars accepted by discovery.
    #[arg(long, default_value_t = DEFAULT_MAX_STARS, value_name = "N")]
    pub max_stars: u32,

    /// Maximum repository forks accepted by discovery.
    #[arg(long, default_value_t = DEFAULT_MAX_FORKS, value_name = "N")]
    pub max_forks: u32,

    /// Minimum repository stars accepted by discovery.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub min_stars: u32,

    /// Minimum repository forks accepted by discovery.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub min_forks: u32,

    /// Include forked repositories.
    #[arg(long)]
    pub allow_fork: bool,

    /// Include only forked repositories.
    #[arg(long)]
    pub only_fork: bool,

    /// Restrict discovery to the keyword channel.
    #[arg(long)]
    pub keyword_only: bool,

    /// Repository-level retry count.
    #[arg(long, default_value_t = DEFAULT_REPO_RETRIES, value_name = "N")]
    pub repo_retries: u32,

    /// Delay between repository-level retries, in seconds.
    #[arg(long, default_value_t = DEFAULT_REPO_RETRY_DELAY_SECS, value_name = "SECONDS")]
    pub repo_retry_delay: f64,

    // ------------------------------------------------------------------
    // HEAD scanning
    // ------------------------------------------------------------------
    /// Scan HEAD only or delegate complete Git history to Kingfisher.
    #[arg(
        long,
        value_name = "head|full-history",
        value_parser = parse_scan_mode,
        default_value_t = ScanMode::Head
    )]
    pub scan_mode: ScanMode,

    /// Obtain the HEAD tree with a shallow clone or through the Gitee API.
    #[arg(
        long,
        value_name = "shallow|api",
        value_parser = parse_head_mode,
        default_value_t = HeadMode::Shallow
    )]
    pub head_mode: HeadMode,

    /// Kingfisher behavior above --large-repo-files.
    #[arg(
        long,
        value_name = "builtin|checkout",
        value_parser = parse_large_repo_mode,
        default_value_t = LargeRepoMode::Builtin
    )]
    pub large_repo_mode: LargeRepoMode,

    /// Repository file count above which the large-repository policy applies.
    #[arg(long, default_value_t = DEFAULT_LARGE_REPO_FILES, value_name = "N")]
    pub large_repo_files: u64,

    /// Maximum files considered per repository.
    #[arg(long, default_value_t = DEFAULT_MAX_FILES, value_name = "N")]
    pub max_files: usize,

    /// Maximum bytes read from one file.
    #[arg(long, default_value_t = DEFAULT_MAX_FILE_BYTES, value_name = "BYTES")]
    pub max_file_bytes: u64,

    /// Total decoded HEAD byte budget.
    #[arg(long, default_value_t = DEFAULT_HEAD_TOTAL_BYTES, value_name = "BYTES")]
    pub head_total_bytes: u64,

    /// Path include glob (repeatable).
    #[arg(long, value_name = "GLOB")]
    pub include_path: Vec<String>,

    /// Path exclude glob (repeatable).
    #[arg(long, value_name = "GLOB")]
    pub skip_path: Vec<String>,

    /// File-extension include list (repeatable).
    #[arg(long, value_name = "EXT")]
    pub include_extension: Vec<String>,

    /// File-extension exclude list (repeatable).
    #[arg(long, value_name = "EXT")]
    pub skip_extension: Vec<String>,

    /// Scan vendor directories (skipped by default).
    #[arg(long)]
    pub include_vendor: bool,

    /// Git clone timeout in seconds.
    #[arg(long, default_value_t = DEFAULT_CLONE_TIMEOUT_SECS, value_name = "SECONDS")]
    pub clone_timeout: u64,

    /// Branch or ref to scan; empty uses the default branch.
    #[arg(long, visible_alias = "ref", value_name = "NAME")]
    pub branch: Option<String>,

    /// Concurrent HEAD scanners.
    #[arg(long, default_value_t = DEFAULT_HEAD_WORKERS, value_name = "N")]
    pub head_workers: usize,

    /// Concurrent full-history scanners.
    #[arg(long, default_value_t = DEFAULT_HISTORY_WORKERS, value_name = "N")]
    pub history_workers: usize,

    /// Concurrent blob fetchers.
    #[arg(long, default_value_t = DEFAULT_FETCH_WORKERS, value_name = "N")]
    pub fetch_workers: usize,

    // ------------------------------------------------------------------
    // Kingfisher / full history
    // ------------------------------------------------------------------
    /// Kingfisher executable; an empty string disables the optional HEAD pass.
    #[arg(long, default_value = DEFAULT_KINGFISHER_BIN, value_name = "PATH")]
    pub kingfisher_bin: String,

    /// Kingfisher job count.
    #[arg(long, default_value_t = DEFAULT_KINGFISHER_JOBS, value_name = "N")]
    pub kingfisher_jobs: usize,

    /// Kingfisher per-repository timeout in seconds.
    #[arg(long, default_value_t = DEFAULT_KINGFISHER_TIMEOUT_SECS, value_name = "SECONDS")]
    pub kingfisher_timeout: u64,

    /// Kingfisher --max-file-size value in MiB; 0 leaves it unset.
    #[arg(long, default_value_t = DEFAULT_KINGFISHER_MAX_FILE_SIZE_MB, value_name = "MB")]
    pub kingfisher_max_file_size: u32,

    /// Optional Kingfisher rules directory or file.
    #[arg(long, value_name = "PATH")]
    pub kingfisher_rules_path: Option<String>,

    /// Optional single Kingfisher rule id.
    #[arg(long, value_name = "RULE")]
    pub kingfisher_rule: Option<String>,

    /// Pass --no-binary to Kingfisher (hardened default).
    #[arg(long, visible_alias = "no-binary")]
    pub kingfisher_no_binary: bool,

    /// Pass --no-extract-archives to Kingfisher (hardened default).
    #[arg(long, visible_alias = "no-extract-archives")]
    pub kingfisher_no_extract_archives: bool,

    /// Incremental full-history lower bound: start after this commit.
    #[arg(long, value_name = "SHA")]
    pub history_since_commit: Option<String>,

    /// Full-history lower bound in hours.
    #[arg(
        long,
        visible_alias = "history-since",
        default_value_t = 0,
        value_name = "HOURS"
    )]
    pub history_since_hours: u32,

    /// Full-history upper bound (ISO-8601).
    #[arg(long, value_name = "ISO8601")]
    pub history_until: Option<String>,

    /// Newest-commit cap; 0 scans complete history.
    #[arg(
        long,
        visible_alias = "max-history-commits",
        default_value_t = 0,
        value_name = "N"
    )]
    pub history_max_commits: u32,

    /// Commit-API page cap used to resolve --history-max-commits.
    #[arg(long, default_value_t = DEFAULT_HISTORY_PAGES, value_name = "N")]
    pub history_pages: u32,

    // ------------------------------------------------------------------
    // Run control, validation and output
    // ------------------------------------------------------------------
    /// Caller-assigned run id.
    #[arg(long, value_name = "ID")]
    pub run_id: Option<String>,

    /// Resume a previous run from --state-db.
    #[arg(long)]
    pub resume: bool,

    /// SQLite state database; empty disables resume/dedup.
    #[arg(long, value_name = "PATH")]
    pub state_db: Option<String>,

    /// Output directory for events.jsonl and report artifacts.
    #[arg(long, value_name = "DIR")]
    pub out: Option<String>,

    /// Mask keys in reports and structured output.
    #[arg(long, conflicts_with = "raw")]
    pub masked: bool,

    /// Export raw keys (the 0.3.0 default; explicit cleartext acknowledgement).
    #[arg(long)]
    pub raw: bool,

    /// Report output selection.
    #[arg(
        long,
        value_name = "all|json|md|csv",
        value_parser = parse_output_format,
        default_value_t = OutputFormat::All
    )]
    pub output_format: OutputFormat,

    /// Validate findings at the end of the run.
    #[arg(long)]
    pub validate_findings: bool,

    /// Per-probe validation timeout in seconds.
    #[arg(
        long,
        default_value_t = DEFAULT_VALIDATION_TIMEOUT_SECS,
        value_parser = parse_positive_f64,
        value_name = "SECONDS"
    )]
    pub validation_timeout: f64,

    /// Validation concurrency.
    #[arg(
        long,
        default_value_t = DEFAULT_VALIDATION_CONCURRENCY,
        value_parser = parse_concurrency,
        value_name = "N"
    )]
    pub validation_concurrency: usize,

    /// Disable the minimal chat probe (models/balance only).
    #[arg(long)]
    pub no_minimal_request: bool,
}

impl SharedArgs {
    /// Translate parsed arguments into the shared run description.
    ///
    /// Fields this skeleton does not own yet keep their [`RunParams`] default.
    /// `--query-file` is resolved by the command dispatcher (it is an input
    /// file, not a run parameter), so `advanced_args` stays empty.
    ///
    /// Keyword discovery is the only channel and both Kingfisher hardening
    /// flags are on by default, so `--keyword-only`, `--kingfisher-no-binary`
    /// and `--kingfisher-no-extract-archives` only confirm the default
    /// (0.3.0's `--include-binary` is not retained).
    pub fn to_run_params(&self) -> RunParams {
        let defaults = RunParams::default();
        let advanced_args = Vec::new();

        RunParams {
            run_id: self.run_id.clone().unwrap_or_default(),
            out_dir: self.out.clone().unwrap_or_default(),
            state_db: self.state_db.clone().unwrap_or_default(),
            scan_mode: self.scan_mode,
            head_mode: self.head_mode,
            large_repo_mode: self.large_repo_mode,
            max_repos: self.max_repos,
            since_days: self.since_days,
            created_after: self.created_after.clone().unwrap_or_default(),
            created_before: self.created_before.clone().unwrap_or_default(),
            max_stars: self.max_stars,
            max_forks: self.max_forks,
            min_stars: self.min_stars,
            min_forks: self.min_forks,
            allow_fork: self.allow_fork,
            only_fork: self.only_fork,
            keyword_only: self.keyword_only || self.discovery_mode == "keyword",
            discovery_mode: self.discovery_mode.clone(),
            queries: self.query.clone(),
            keyword_config_path: self
                .keyword_config
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            keyword_stats_path: self
                .keyword_stats
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            keyword_feedback_path: self
                .keyword_feedback
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            range_top_id: self.range_top_id,
            range_cursor: self.range_cursor,
            range_bottom_id: self.range_bottom_id,
            range_id_batch: self.range_id_batch,
            range_id_workers: self.range_id_workers,
            range_boundary_guard: self.range_boundary_guard,
            range_direction: self.range_direction.clone(),
            max_repos_per_owner: self.max_repos_per_owner,
            repo_relevance_enabled: self.repo_relevance_enabled && !self.no_repo_relevance_enabled,
            repo_relevance_min_score: self.repo_relevance_min_score,
            repo_relevance_strong_terms: clean_csv(&self.repo_relevance_strong_terms),
            repo_relevance_weak_terms: clean_csv(&self.repo_relevance_weak_terms),
            repo_relevance_exclude_patterns: clean_csv(&self.repo_relevance_exclude_patterns),
            repo_relevance_manual_exempt: !self.no_repo_relevance_manual_exempt,
            gitlab_code_prefilter_mode: self.gitlab_code_prefilter_mode.clone(),
            gitlab_code_prefilter_queries: clean_csv(&self.gitlab_code_prefilter_queries),
            gitlab_code_prefilter_max_queries_per_repo: self
                .gitlab_code_prefilter_max_queries_per_repo,
            gitlab_code_prefilter_concurrency: self.gitlab_code_prefilter_concurrency,
            gitlab_code_prefilter_timeout_s: self.gitlab_code_prefilter_timeout,
            gitlab_code_prefilter_retries: self.gitlab_code_prefilter_retries,
            gitlab_code_prefilter_min_hits: self.gitlab_code_prefilter_min_hits,
            gitlab_code_prefilter_metadata_fallback: !self
                .no_gitlab_code_prefilter_metadata_fallback,
            gitlab_code_prefilter_max_candidates: self.gitlab_code_prefilter_max_candidates,
            target_success: self.target_success,
            replacement_buffer: self.replacement_buffer,
            max_run_s: self.max_run,
            repo_timeout_s: self.repo_timeout,
            heartbeat_s: self.scan_heartbeat,
            progress_timeout_s: self.scan_progress_timeout,
            repo_retries: self.repo_retries,
            repo_retry_delay_s: self.repo_retry_delay,
            head_workers: self.head_workers,
            history_workers: self.history_workers,
            fetch_workers: self.fetch_workers,
            max_files: self.max_files,
            max_file_bytes: self.max_file_bytes,
            include_paths: self.include_path.clone(),
            skip_paths: self.skip_path.clone(),
            include_extensions: self.include_extension.clone(),
            skip_extensions: self.skip_extension.clone(),
            include_vendor: self.include_vendor,
            head_total_bytes: self.head_total_bytes,
            clone_timeout_s: self.clone_timeout,
            kingfisher_bin: self.kingfisher_bin.clone(),
            kingfisher_jobs: self.kingfisher_jobs,
            kingfisher_timeout_s: self.kingfisher_timeout,
            kingfisher_rules_path: self.kingfisher_rules_path.clone().unwrap_or_default(),
            kingfisher_rule: self.kingfisher_rule.clone().unwrap_or_default(),
            kingfisher_no_binary: self.kingfisher_no_binary || defaults.kingfisher_no_binary,
            kingfisher_no_extract_archives: self.kingfisher_no_extract_archives
                || defaults.kingfisher_no_extract_archives,
            kingfisher_max_file_size_mb: self.kingfisher_max_file_size,
            history_since_commit: self.history_since_commit.clone().unwrap_or_default(),
            history_since_hours: self.history_since_hours,
            history_until: self.history_until.clone().unwrap_or_default(),
            history_max_commits: self.history_max_commits,
            history_pages: self.history_pages,
            branch: self.branch.clone().unwrap_or_default(),
            large_repo_files: self.large_repo_files,
            validate_findings: self.validate_findings,
            validation_timeout_s: self.validation_timeout,
            validation_concurrency: self.validation_concurrency,
            validation_minimal: !self.no_minimal_request,
            masked: self.masked && !self.raw,
            output_format: self.output_format,
            retry_failed: self.retry_failed,
            resume: self.resume,
            advanced_args,
            ..defaults
        }
    }
}

/// `scan` arguments: the shared surface plus explicit repositories.
#[derive(Debug, Args)]
pub struct ScanArgs {
    /// Repository URL or local path (repeatable).
    #[arg(long, value_name = "REPO")]
    pub repo: Vec<String>,

    /// File with one repository URL or local path per line.
    #[arg(long, value_name = "PATH")]
    pub repos_file: Option<PathBuf>,

    #[command(flatten)]
    pub shared: SharedArgs,
}

/// `providers` arguments.
#[derive(Debug, Args)]
pub struct ProvidersArgs {
    /// Print the page as JSON instead of one summary line per rule.
    #[arg(long)]
    pub json: bool,

    /// 1-based page number.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..), value_name = "N")]
    pub page: u32,

    /// Rules per page; 0 prints every rule.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub page_size: u32,
}

/// `validate` arguments.
#[derive(Debug, Args)]
pub struct ValidateArgs {
    /// findings.csv containing raw keys.
    #[arg(long, value_name = "PATH")]
    pub input: PathBuf,

    /// validation.csv output path.
    #[arg(long, value_name = "PATH")]
    pub output: PathBuf,

    /// Per-probe timeout in seconds.
    #[arg(
        long,
        default_value_t = DEFAULT_CLI_VALIDATION_TIMEOUT_SECS,
        value_parser = parse_positive_f64,
        value_name = "SECONDS"
    )]
    pub timeout: f64,

    /// Concurrent probes.
    #[arg(
        long,
        default_value_t = DEFAULT_CLI_VALIDATION_CONCURRENCY,
        value_parser = parse_concurrency,
        value_name = "N"
    )]
    pub concurrency: usize,

    /// Disable the minimal chat probe (models/balance only).
    #[arg(long)]
    pub no_minimal_request: bool,

    /// Restrict validation to these providers (repeatable).
    #[arg(long, value_name = "PROVIDER")]
    pub validation_provider: Vec<String>,

    /// Per-provider endpoint override, as provider=URL (repeatable).
    #[arg(long, value_name = "PROVIDER=URL", value_parser = ProviderEndpoint::from_str)]
    pub provider_endpoint: Vec<ProviderEndpoint>,

    /// Per-provider header override, as provider.header=value (repeatable).
    #[arg(long, value_name = "PROVIDER.HEADER=VALUE", value_parser = ProviderHeader::from_str)]
    pub provider_header: Vec<ProviderHeader>,
}

/// `canary` arguments.
#[derive(Debug, Args)]
pub struct CanaryArgs {
    /// Working directory for canary and mirror data.
    #[arg(long, default_value = DEFAULT_WORK_DIR, value_name = "DIR")]
    pub work_dir: PathBuf,

    /// Keep the generated canary repository.
    #[arg(long)]
    pub keep: bool,

    #[command(flatten)]
    pub shared: SharedArgs,
}

/// A provider endpoint override in `provider=URL` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderEndpoint {
    /// Provider id (`openai`, `deepseek`, ...).
    pub provider: String,
    /// Base URL override.
    pub url: String,
}

impl FromStr for ProviderEndpoint {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (provider, url) = value
            .split_once('=')
            .ok_or_else(|| format!("expected provider=URL, got `{value}`"))?;
        if provider.is_empty() || url.is_empty() {
            return Err(format!(
                "provider and URL must both be non-empty in `{value}`"
            ));
        }
        Ok(Self {
            provider: provider.to_owned(),
            url: url.to_owned(),
        })
    }
}

/// A provider header override in `provider.header=value` form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHeader {
    /// Provider id (`openai`, `deepseek`, ...).
    pub provider: String,
    /// HTTP header name.
    pub name: String,
    /// Header value; never logged or printed.
    #[allow(dead_code)] // Read by the validation runtime in M4.
    pub value: String,
}

impl FromStr for ProviderHeader {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (left, header_value) = value
            .split_once('=')
            .ok_or_else(|| format!("expected provider.header=value, got `{value}`"))?;
        let (provider, name) = left
            .split_once('.')
            .ok_or_else(|| format!("expected provider.header=value, got `{value}`"))?;
        if provider.is_empty() || name.is_empty() {
            return Err(format!(
                "provider and header name must both be non-empty in `{value}`"
            ));
        }
        Ok(Self {
            provider: provider.to_owned(),
            name: name.to_owned(),
            value: header_value.to_owned(),
        })
    }
}

/// `help` arguments.
#[derive(Debug, Args)]
pub struct HelpArgs {
    /// Guide section to print (omitted prints the complete guide).
    #[arg(value_enum)]
    pub topic: Option<HelpTopic>,

    /// Print the complete guide.
    #[arg(long)]
    pub all: bool,
}

/// Sections of the static production parameter guide.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum HelpTopic {
    /// Command inventory and exit codes.
    Commands,
    /// The production pipeline entry point.
    Pipeline,
    /// HEAD/full-history mode selection.
    Modes,
    /// Keyword discovery and repository filters.
    #[value(alias = "keyword")]
    Discovery,
    /// HEAD scanning, file filters and concurrency.
    #[value(alias = "filters")]
    Scan,
    /// Kingfisher passthrough and full-history bounds.
    #[value(alias = "history")]
    Kingfisher,
    /// The validate subcommand and provider overrides.
    Validation,
    /// Reports, masking and run control.
    Output,
    /// Cleartext-by-default warning and handling rules.
    Security,
    /// Print every section.
    All,
}

/// `serve` arguments. Only parsing is implemented in this milestone.
#[derive(Debug, Args)]
pub struct ServeArgs {
    /// Bind host.
    #[arg(long, default_value = DEFAULT_PANEL_HOST, value_name = "HOST")]
    pub host: String,

    /// Bind port.
    #[arg(long, default_value_t = DEFAULT_PANEL_PORT, value_name = "PORT")]
    pub port: u16,

    /// PostgreSQL connection URL; defaults to the DATABASE_URL environment variable.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, value_name = "URL")]
    pub database_url: Option<String>,

    /// Apply migrations before serving.
    #[arg(long)]
    pub auto_migrate: bool,
}

/// `migrate` arguments. Only parsing is implemented in this milestone.
#[derive(Debug, Args)]
pub struct MigrateArgs {
    /// PostgreSQL connection URL; defaults to the DATABASE_URL environment variable.
    #[arg(long, env = "DATABASE_URL", hide_env_values = true, value_name = "URL")]
    pub database_url: Option<String>,
}

fn parse_scan_mode(value: &str) -> Result<ScanMode, String> {
    match value {
        "head" => Ok(ScanMode::Head),
        "full-history" => Ok(ScanMode::FullHistory),
        other => Err(format!(
            "invalid scan mode `{other}`: expected `head` or `full-history`"
        )),
    }
}

fn parse_discovery_mode(value: &str) -> Result<String, String> {
    match value {
        "auto" | "keyword" | "range-id" => Ok(value.to_owned()),
        other => Err(format!(
            "invalid discovery mode `{other}`: expected `auto`, `keyword` or `range-id`"
        )),
    }
}

fn parse_code_prefilter_mode(value: &str) -> Result<String, String> {
    match value.to_ascii_lowercase().as_str() {
        "off" | "code" | "hybrid" => Ok(value.to_ascii_lowercase()),
        other => Err(format!(
            "invalid code prefilter mode `{other}`: expected `off`, `code` or `hybrid`"
        )),
    }
}

fn clean_csv(values: &[String]) -> Vec<String> {
    values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_direction(value: &str) -> Result<String, String> {
    match value {
        "asc" | "desc" => Ok(value.to_owned()),
        other => Err(format!(
            "invalid range direction `{other}`: expected `asc` or `desc`"
        )),
    }
}

fn parse_head_mode(value: &str) -> Result<HeadMode, String> {
    match value {
        "shallow" => Ok(HeadMode::Shallow),
        "api" => Ok(HeadMode::Api),
        other => Err(format!(
            "invalid head mode `{other}`: expected `shallow` or `api`"
        )),
    }
}

fn parse_large_repo_mode(value: &str) -> Result<LargeRepoMode, String> {
    match value {
        "builtin" => Ok(LargeRepoMode::Builtin),
        "checkout" => Ok(LargeRepoMode::Checkout),
        other => Err(format!(
            "invalid large-repo mode `{other}`: expected `builtin` or `checkout`"
        )),
    }
}

fn parse_output_format(value: &str) -> Result<OutputFormat, String> {
    match value {
        "all" => Ok(OutputFormat::All),
        "json" => Ok(OutputFormat::Json),
        "md" | "markdown" => Ok(OutputFormat::Markdown),
        "csv" => Ok(OutputFormat::Csv),
        other => Err(format!(
            "invalid output format `{other}`: expected `all`, `json`, `md` or `csv`"
        )),
    }
}

fn parse_positive_f64(value: &str) -> Result<f64, String> {
    let parsed: f64 = value
        .parse()
        .map_err(|_| format!("expected a number, got `{value}`"))?;
    if parsed.is_finite() && parsed > 0.0 {
        Ok(parsed)
    } else {
        Err(format!("expected a positive number, got `{value}`"))
    }
}

fn parse_concurrency(value: &str) -> Result<usize, String> {
    let parsed: usize = value
        .parse()
        .map_err(|_| format!("expected a positive integer, got `{value}`"))?;
    if parsed > 0 {
        Ok(parsed)
    } else {
        Err(format!("expected a positive integer, got `{value}`"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use akc_core::config::{DEFAULT_CLONE_TIMEOUT_SECS, DEFAULT_MAX_FILES, DEFAULT_SINCE_DAYS};

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("command line must parse")
    }

    #[test]
    fn pipeline_defaults_match_core_config() {
        let cli = parse(&["gitee-key-scan", "pipeline"]);
        let Command::Pipeline(args) = cli.command else {
            panic!("expected the pipeline subcommand");
        };
        let params = args.to_run_params();
        assert_eq!(params.scan_mode, ScanMode::Head);
        assert_eq!(params.head_mode, HeadMode::Shallow);
        assert_eq!(params.large_repo_mode, LargeRepoMode::Builtin);
        assert_eq!(params.max_repos, DEFAULT_MAX_REPOS);
        assert_eq!(params.since_days, DEFAULT_SINCE_DAYS);
        assert_eq!(params.max_files, DEFAULT_MAX_FILES);
        assert_eq!(params.clone_timeout_s, DEFAULT_CLONE_TIMEOUT_SECS);
        assert_eq!(params.kingfisher_jobs, DEFAULT_KINGFISHER_JOBS);
        assert_eq!(params.history_pages, DEFAULT_HISTORY_PAGES);
        assert!(!params.repo_relevance_enabled);
        assert_eq!(params.repo_relevance_min_score, 2);
        assert!(params.repo_relevance_manual_exempt);
        assert_eq!(params.gitlab_code_prefilter_mode, "off");
        assert_eq!(
            params.gitlab_code_prefilter_concurrency,
            DEFAULT_CODE_PREFILTER_CONCURRENCY
        );
        assert_eq!(
            params.gitlab_code_prefilter_timeout_s,
            DEFAULT_CODE_PREFILTER_TIMEOUT_SECS
        );
        assert!(params.gitlab_code_prefilter_metadata_fallback);
        assert_eq!(params.output_format, OutputFormat::All);
        assert!(params.validation_minimal);
        assert!(!params.masked);
    }

    #[test]
    fn masked_and_raw_conflict() {
        let error = Cli::try_parse_from(["gitee-key-scan", "pipeline", "--masked", "--raw"])
            .expect_err("conflicting flags must be rejected");
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn relevance_and_code_prefilter_parameters_are_forwarded() {
        let cli = parse(&[
            "gitee-key-scan",
            "pipeline",
            "--no-repo-relevance-enabled",
            "--repo-relevance-min-score",
            "4",
            "--repo-relevance-strong-terms",
            "alpha,beta",
            "--repo-relevance-weak-terms",
            "gamma",
            "--repo-relevance-exclude-patterns",
            "^demo-,fixture",
            "--no-repo-relevance-manual-exempt",
            "--gitlab-code-prefilter-mode",
            "code",
            "--gitlab-code-prefilter-queries",
            "OPENAI_API_KEY,DEEPSEEK_API_KEY",
            "--gitlab-code-prefilter-max-queries-per-repo",
            "3",
            "--gitlab-code-prefilter-concurrency",
            "8",
            "--gitlab-code-prefilter-timeout",
            "11",
            "--gitlab-code-prefilter-retries",
            "4",
            "--gitlab-code-prefilter-min-hits",
            "2",
            "--no-gitlab-code-prefilter-metadata-fallback",
            "--gitlab-code-prefilter-max-candidates",
            "1000",
        ]);
        let Command::Pipeline(args) = cli.command else {
            panic!("expected the pipeline subcommand");
        };
        let params = args.to_run_params();
        assert!(!params.repo_relevance_enabled);
        assert_eq!(params.repo_relevance_min_score, 4);
        assert_eq!(params.repo_relevance_strong_terms, ["alpha", "beta"]);
        assert_eq!(params.repo_relevance_weak_terms, ["gamma"]);
        assert_eq!(
            params.repo_relevance_exclude_patterns,
            ["^demo-", "fixture"]
        );
        assert!(!params.repo_relevance_manual_exempt);
        assert_eq!(params.gitlab_code_prefilter_mode, "code");
        assert_eq!(
            params.gitlab_code_prefilter_queries,
            ["OPENAI_API_KEY", "DEEPSEEK_API_KEY"]
        );
        assert_eq!(params.gitlab_code_prefilter_max_queries_per_repo, 3);
        assert_eq!(params.gitlab_code_prefilter_concurrency, 8);
        assert_eq!(params.gitlab_code_prefilter_timeout_s, 11.0);
        assert_eq!(params.gitlab_code_prefilter_retries, 4);
        assert_eq!(params.gitlab_code_prefilter_min_hits, 2);
        assert!(!params.gitlab_code_prefilter_metadata_fallback);
        assert_eq!(params.gitlab_code_prefilter_max_candidates, 1000);
    }

    #[test]
    fn provider_override_syntax_is_checked() {
        assert_eq!(
            ProviderEndpoint::from_str("openai=https://api.openai.com/v1").unwrap(),
            ProviderEndpoint {
                provider: "openai".to_owned(),
                url: "https://api.openai.com/v1".to_owned(),
            }
        );
        assert!(ProviderEndpoint::from_str("openai").is_err());
        assert!(ProviderEndpoint::from_str("=https://example.test").is_err());

        assert_eq!(
            ProviderHeader::from_str("openai.X-Api-Key=secret").unwrap(),
            ProviderHeader {
                provider: "openai".to_owned(),
                name: "X-Api-Key".to_owned(),
                value: "secret".to_owned(),
            }
        );
        assert!(ProviderHeader::from_str("openai=secret").is_err());
        assert!(ProviderHeader::from_str(".X-Api-Key=secret").is_err());
        assert!(ProviderHeader::from_str("openai.=secret").is_err());
    }

    #[test]
    fn deep_preset_maps_into_run_params() {
        let cli = parse(&[
            "gitee-key-scan",
            "pipeline",
            "--scan-mode",
            "full-history",
            "--head-mode",
            "shallow",
            "--max-repos",
            "100",
            "--since-days",
            "30",
            "--history-pages",
            "10",
            "--kingfisher-jobs",
            "8",
            "--kingfisher-timeout",
            "300",
            "--history-workers",
            "4",
        ]);
        let Command::Pipeline(args) = cli.command else {
            panic!("expected the pipeline subcommand");
        };
        let params = args.to_run_params();
        assert_eq!(params.scan_mode, ScanMode::FullHistory);
        assert_eq!(params.max_repos, 100);
        assert_eq!(params.since_days, 30);
        assert_eq!(params.history_pages, 10);
        assert_eq!(params.kingfisher_jobs, 8);
        assert_eq!(params.kingfisher_timeout_s, 300);
        assert_eq!(params.history_workers, 4);
    }
}
