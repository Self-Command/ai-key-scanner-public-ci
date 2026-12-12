//! Defaults and run parameters shared by the scanner, the panel backend and
//! the CLI.
//!
//! Every tunable default lives here so that the three front ends cannot drift
//! apart. Values are taken from the 0.3.0 product baseline and the approved
//! design report (v1.4); the design report wins whenever the two disagree.

use serde::{Deserialize, Serialize};

use crate::models::{HeadMode, LargeRepoMode, OutputFormat, ScanMode};

/// Host that repository identities and clone URLs are built for.
pub const GITEE_HOST: &str = "gitee.com";

/// Pepper used when the caller does not configure one.
///
/// 0.3.0 fell back to this literal in `util.get_pepper()`; keeping the same
/// value preserves existing fingerprints for users who never set a pepper.
pub const DEV_PEPPER: &str = "gitee-key-scan-dev-pepper-change-me";

/// Kingfisher release pinned by the design.
pub const KINGFISHER_VERSION: &str = "2.20.0";

/// Default Kingfisher executable, relative to the working directory.
#[cfg(windows)]
pub const DEFAULT_KINGFISHER_BIN: &str = "tools\\kingfisher\\kingfisher.exe";
/// Default Kingfisher executable, relative to the working directory.
#[cfg(not(windows))]
pub const DEFAULT_KINGFISHER_BIN: &str = "tools/kingfisher/kingfisher";

/// Default repository cap for the CLI pipeline (0.3.0 default).
pub const DEFAULT_MAX_REPOS: u32 = 20;
/// Default repository cap for a panel-created run (0.3.0 panel default).
pub const DEFAULT_PANEL_MAX_REPOS: u32 = 100;
/// Discovery look-back window in days (0.3.0 pipeline default).
pub const DEFAULT_SINCE_DAYS: u32 = 7;
/// Discovery look-back window in hours (0.3.0 `discover` default).
pub const DEFAULT_SINCE_HOURS: u32 = 24;
/// Maximum repository stars accepted by discovery (0.3.0 default).
pub const DEFAULT_MAX_STARS: u32 = 5;
/// Maximum repository forks accepted by discovery (0.3.0 default).
pub const DEFAULT_MAX_FORKS: u32 = 5;
/// Default per-owner repository cap.
pub const DEFAULT_MAX_REPOS_PER_OWNER: u32 = 3;
/// Default metadata relevance threshold.
pub const DEFAULT_REPO_RELEVANCE_MIN_SCORE: u32 = 2;
/// Default concurrent project code-search requests.
pub const DEFAULT_CODE_PREFILTER_CONCURRENCY: usize = 6;
/// Default per-request code-search timeout.
pub const DEFAULT_CODE_PREFILTER_TIMEOUT_SECS: f64 = 8.0;
/// Default code-search transport attempts.
pub const DEFAULT_CODE_PREFILTER_RETRIES: u32 = 2;
/// Default code-signal path threshold.
pub const DEFAULT_CODE_PREFILTER_MIN_HITS: u32 = 1;
/// Default target-success value: disabled.
pub const DEFAULT_TARGET_SUCCESS: u32 = 0;
/// Default repository-level retry count (0.3.0 default).
pub const DEFAULT_REPO_RETRIES: u32 = 2;
/// Default delay between repository-level retries, in seconds.
pub const DEFAULT_REPO_RETRY_DELAY_SECS: f64 = 3.0;

/// Default number of concurrent HEAD workers (0.3.0 default).
pub const DEFAULT_HEAD_WORKERS: usize = 4;
/// Default number of concurrent full-history workers (0.3.0 default).
pub const DEFAULT_HISTORY_WORKERS: usize = 2;
/// Default number of concurrent blob fetch workers (0.3.0 default).
pub const DEFAULT_FETCH_WORKERS: usize = 6;

/// Default file cap for a HEAD scan (0.3.0 default).
pub const DEFAULT_MAX_FILES: usize = 20_000;
/// Default per-file size cap: 2 MiB (0.3.0 default).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Default total decoded HEAD byte budget: 128 MiB (0.3.0 default).
pub const DEFAULT_HEAD_TOTAL_BYTES: u64 = 128 * 1024 * 1024;
/// Default git clone timeout in seconds (0.3.0 default).
pub const DEFAULT_CLONE_TIMEOUT_SECS: u64 = 180;
/// Default whole-run timeout. The panel and CLI both enforce it.
pub const DEFAULT_MAX_RUN_SECS: u64 = 8 * 60 * 60;
/// Default per-repository timeout. P0 still has the process-tree watchdog.
pub const DEFAULT_REPO_TIMEOUT_SECS: u64 = 15 * 60;
/// Default scan heartbeat interval.
pub const DEFAULT_SCAN_HEARTBEAT_SECS: u64 = 15;
/// Default no-heartbeat liveness threshold.
pub const DEFAULT_SCAN_PROGRESS_TIMEOUT_SECS: u64 = 10 * 60;
/// Repository file count above which the large-repository policy applies.
pub const DEFAULT_LARGE_REPO_FILES: u64 = 5_000;
/// File cap for the Gitee tree/blob API HEAD mode (0.3.0 `HeadScanner`).
pub const API_HEAD_MAX_FILES: usize = 250;

/// Default Kingfisher job count (0.3.0 default).
pub const DEFAULT_KINGFISHER_JOBS: usize = 8;
/// Default Kingfisher timeout in seconds (0.3.0 default).
pub const DEFAULT_KINGFISHER_TIMEOUT_SECS: u64 = 180;
/// Default Kingfisher `--max-file-size` value in MiB (0 means unset).
pub const DEFAULT_KINGFISHER_MAX_FILE_SIZE_MB: u32 = 0;
/// Default commit-API page cap used to resolve `--history-max-commits`.
pub const DEFAULT_HISTORY_PAGES: u32 = 10;

/// Default per-probe validation timeout for requested runs.
pub const DEFAULT_VALIDATION_TIMEOUT_SECS: f64 = 6.0;
/// Default per-probe validation timeout for the `validate` subcommand.
pub const DEFAULT_CLI_VALIDATION_TIMEOUT_SECS: f64 = 12.0;
/// Default timeout for a manual panel validation.
pub const DEFAULT_MANUAL_VALIDATION_TIMEOUT_SECS: f64 = 30.0;
/// Default validation concurrency for the panel worker.
pub const DEFAULT_VALIDATION_CONCURRENCY: usize = 8;
/// Default validation concurrency for the `validate` subcommand.
pub const DEFAULT_CLI_VALIDATION_CONCURRENCY: usize = 2;

/// Default PostgreSQL connection-pool size for the panel.
pub const DEFAULT_DB_POOL_SIZE: u32 = 10;
/// Default PostgreSQL acquire timeout in seconds.
pub const DEFAULT_DB_ACQUIRE_TIMEOUT_SECS: u64 = 10;
/// Default bounded-channel capacity for scanner pipelines.
pub const DEFAULT_CHANNEL_CAPACITY: usize = 64;
/// Maximum concurrent panel-launched runs.
pub const MAX_CONCURRENT_RUNS: usize = 4;
/// Maximum concurrent panel-launched runs of the same mode.
pub const MAX_CONCURRENT_RUNS_PER_MODE: usize = 1;

/// Default Gitee REST timeout in seconds (0.3.0 default).
pub const DEFAULT_HTTP_TIMEOUT_SECS: u64 = 30;
/// Default Gitee REST attempt count (0.3.0 default).
pub const DEFAULT_HTTP_RETRIES: u32 = 4;
/// Default exponential-backoff base in seconds (0.3.0 default).
pub const DEFAULT_HTTP_BACKOFF_SECS: f64 = 3.0;
/// Default exponential-backoff jitter in seconds (0.3.0 default).
pub const DEFAULT_HTTP_JITTER_SECS: f64 = 1.5;
/// Default minimum interval between Gitee API requests, in seconds.
pub const DEFAULT_API_MIN_INTERVAL_SECS: f64 = 0.2;
/// Default minimum interval between Gitee widget-search requests, in seconds.
pub const DEFAULT_WIDGET_MIN_INTERVAL_SECS: f64 = 0.5;

/// Default page size for `GET /api/runs`.
pub const DEFAULT_RUNS_PAGE_SIZE: u32 = 20;
/// Maximum page size for `GET /api/runs`.
pub const MAX_RUNS_PAGE_SIZE: u32 = 200;
/// Default page size for `GET /api/findings`.
pub const DEFAULT_FINDINGS_PAGE_SIZE: u32 = 50;
/// Maximum page size for `GET /api/findings`.
pub const MAX_FINDINGS_PAGE_SIZE: u32 = 200;
/// Default page size for `GET /api/audit`.
pub const DEFAULT_AUDIT_PAGE_SIZE: u32 = 100;
/// Maximum page size for `GET /api/audit`.
pub const MAX_AUDIT_PAGE_SIZE: u32 = 500;
/// Default page size for `GET /api/repositories`.
pub const DEFAULT_REPOSITORIES_PAGE_SIZE: u32 = 50;
/// Maximum page size for `GET /api/repositories`.
pub const MAX_REPOSITORIES_PAGE_SIZE: u32 = 200;
/// Default page size for `GET /api/runs/{id}/events`.
pub const DEFAULT_RUN_EVENTS_PAGE_SIZE: u32 = 500;
/// Maximum page size for `GET /api/runs/{id}/events`.
pub const MAX_RUN_EVENTS_PAGE_SIZE: u32 = 2_000;

/// Parameters that fully describe one scan run.
///
/// This is the typed counterpart of the panel's `ScanRequest` and of the CLI
/// flags that are still supported after the design's discovery cleanup. It is
/// intentionally serializable so the panel can launch the CLI with a single
/// JSON document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RunParams {
    /// Caller-assigned run id.
    pub run_id: String,
    /// Directory that receives `events.jsonl` and the report artifacts.
    pub out_dir: String,
    /// SQLite state database; empty disables resume/dedup.
    pub state_db: String,
    /// HEAD or full-history.
    pub scan_mode: ScanMode,
    /// HEAD acquisition mode.
    pub head_mode: HeadMode,
    /// Large-repository policy for Kingfisher HEAD detection.
    pub large_repo_mode: LargeRepoMode,
    /// Maximum repositories to scan.
    pub max_repos: u32,
    /// Discovery look-back window in days.
    pub since_days: u32,
    /// Optional creation lower bound.
    pub created_after: String,
    /// Optional creation upper bound.
    pub created_before: String,
    /// Maximum accepted stars.
    pub max_stars: u32,
    /// Maximum accepted forks.
    pub max_forks: u32,
    /// Minimum accepted stars.
    pub min_stars: u32,
    /// Minimum accepted forks.
    pub min_forks: u32,
    /// Whether forked repositories are eligible.
    pub allow_fork: bool,
    /// Whether only forked repositories are eligible.
    pub only_fork: bool,
    /// Restrict discovery to the keyword channel.
    pub keyword_only: bool,
    /// `auto`, `keyword` or `range-id`.
    pub discovery_mode: String,
    /// Explicit discovery queries.
    pub queries: Vec<String>,
    /// Panel-written run-scoped keyword config.
    pub keyword_config_path: String,
    /// Shared per-mode keyword-engine state written by the panel.
    ///
    /// Empty keeps the legacy run-local state only. When set, the CLI loads
    /// this file before scheduling and updates it atomically at checkpoints.
    pub keyword_stats_path: String,
    /// Append-only validation feedback exported by the panel.
    pub keyword_feedback_path: String,
    /// Range-id discovery upper bound.
    pub range_top_id: u64,
    /// Range-id discovery cursor.
    pub range_cursor: u64,
    /// Range-id discovery lower bound.
    pub range_bottom_id: u64,
    /// Range-id probe batch size.
    pub range_id_batch: u32,
    /// Range-id probe workers.
    pub range_id_workers: u32,
    /// Range boundary guard.
    pub range_boundary_guard: u32,
    /// `asc` or `desc`.
    pub range_direction: String,
    /// Maximum repositories per owner.
    pub max_repos_per_owner: u32,
    /// Score repository metadata before scanning.
    pub repo_relevance_enabled: bool,
    /// Minimum passing metadata relevance score.
    pub repo_relevance_min_score: u32,
    /// Extra strong terms; empty uses the Python defaults.
    pub repo_relevance_strong_terms: Vec<String>,
    /// Extra weak terms; empty uses the Python defaults.
    pub repo_relevance_weak_terms: Vec<String>,
    /// Extra name exclusion regexes; empty uses the Python defaults.
    pub repo_relevance_exclude_patterns: Vec<String>,
    /// Exempt manual/seed repositories from the relevance gate.
    pub repo_relevance_manual_exempt: bool,
    /// Project code-signal prefilter mode (`off`, `code`, `hybrid`).
    pub gitlab_code_prefilter_mode: String,
    /// Code-search queries; empty uses the Python defaults.
    pub gitlab_code_prefilter_queries: Vec<String>,
    /// Per-repository query cap; 0 disables.
    pub gitlab_code_prefilter_max_queries_per_repo: u32,
    /// Bounded code-search concurrency.
    pub gitlab_code_prefilter_concurrency: usize,
    /// Per-request code-search timeout.
    pub gitlab_code_prefilter_timeout_s: f64,
    /// Per-request code-search transport attempts.
    pub gitlab_code_prefilter_retries: u32,
    /// Path threshold for a code-signal hit.
    pub gitlab_code_prefilter_min_hits: u32,
    /// Hybrid-mode metadata fallback after producer exhaustion.
    pub gitlab_code_prefilter_metadata_fallback: bool,
    /// Per-run code-prefilter candidate cap; 0 disables.
    pub gitlab_code_prefilter_max_candidates: u64,
    /// Stop once this many repositories reach `done`; 0 disables the target.
    pub target_success: u32,
    /// Extra admission slots used to replace failed repositories.
    ///
    /// Requires `target_success`; the effective acceptance ceiling is
    /// `target_success + replacement_buffer`.
    pub replacement_buffer: u32,
    /// Whole-run wall-clock budget in seconds; 0 disables the deadline only
    /// when an operator explicitly asks for it.
    pub max_run_s: u64,
    /// Per-repository wall-clock budget in seconds.
    pub repo_timeout_s: u64,
    /// Scanner heartbeat interval in seconds.
    pub heartbeat_s: u64,
    /// Panel liveness threshold for a missing scanner heartbeat.
    pub progress_timeout_s: u64,
    /// Repository-level retry count.
    pub repo_retries: u32,
    /// Delay between repository retries, in seconds.
    pub repo_retry_delay_s: f64,
    /// Concurrent HEAD scanners.
    pub head_workers: usize,
    /// Concurrent full-history scanners.
    pub history_workers: usize,
    /// Concurrent blob fetchers.
    pub fetch_workers: usize,
    /// Maximum files considered per repository.
    pub max_files: usize,
    /// Maximum bytes read from one file.
    pub max_file_bytes: u64,
    /// Path include globs.
    pub include_paths: Vec<String>,
    /// Path exclude globs.
    pub skip_paths: Vec<String>,
    /// Extension include list.
    pub include_extensions: Vec<String>,
    /// Extension exclude list.
    pub skip_extensions: Vec<String>,
    /// Whether vendor directories are scanned.
    pub include_vendor: bool,
    /// Total decoded HEAD byte budget.
    pub head_total_bytes: u64,
    /// Git clone timeout in seconds.
    pub clone_timeout_s: u64,
    /// Kingfisher executable path.
    pub kingfisher_bin: String,
    /// Kingfisher job count.
    pub kingfisher_jobs: usize,
    /// Kingfisher timeout in seconds.
    pub kingfisher_timeout_s: u64,
    /// Optional Kingfisher rules path.
    pub kingfisher_rules_path: String,
    /// Optional single Kingfisher rule.
    pub kingfisher_rule: String,
    /// Kingfisher `--no-binary`.
    pub kingfisher_no_binary: bool,
    /// Kingfisher `--no-extract-archives`.
    pub kingfisher_no_extract_archives: bool,
    /// Kingfisher `--max-file-size` in MiB; 0 leaves it unset.
    pub kingfisher_max_file_size_mb: u32,
    /// Incremental full-history lower bound.
    pub history_since_commit: String,
    /// Full-history time lower bound in hours.
    pub history_since_hours: u32,
    /// Full-history time upper bound.
    pub history_until: String,
    /// Newest-commit cap; 0 means complete history.
    pub history_max_commits: u32,
    /// Commit-API page cap used to resolve `history_max_commits`.
    pub history_pages: u32,
    /// Branch to scan; empty means the default branch.
    pub branch: String,
    /// Large-repository file threshold.
    pub large_repo_files: u64,
    /// Whether findings are validated at the end of the run.
    pub validate_findings: bool,
    /// Per-probe validation timeout in seconds.
    pub validation_timeout_s: f64,
    /// Validation concurrency.
    pub validation_concurrency: usize,
    /// Whether the minimal probe is used.
    pub validation_minimal: bool,
    /// Mask raw keys in reports and events.
    pub masked: bool,
    /// Report output selection.
    pub output_format: OutputFormat,
    /// Whether dropped candidates stay in `candidates.csv`.
    pub include_dropped: bool,
    /// Retry repositories that previously failed.
    pub retry_failed: bool,
    /// Resume a previous run from the state database.
    pub resume: bool,
    /// Explicit repositories to scan (the retained `scan --repo` path).
    pub repos: Vec<String>,
    /// Additional raw CLI arguments, kept for panel compatibility.
    pub advanced_args: Vec<String>,
}

impl Default for RunParams {
    fn default() -> Self {
        Self {
            run_id: String::new(),
            out_dir: String::new(),
            state_db: String::new(),
            scan_mode: ScanMode::default(),
            head_mode: HeadMode::default(),
            large_repo_mode: LargeRepoMode::default(),
            max_repos: DEFAULT_MAX_REPOS,
            since_days: DEFAULT_SINCE_DAYS,
            created_after: String::new(),
            created_before: String::new(),
            max_stars: DEFAULT_MAX_STARS,
            max_forks: DEFAULT_MAX_FORKS,
            min_stars: 0,
            min_forks: 0,
            allow_fork: false,
            only_fork: false,
            keyword_only: false,
            discovery_mode: "auto".to_owned(),
            queries: Vec::new(),
            keyword_config_path: String::new(),
            keyword_stats_path: String::new(),
            keyword_feedback_path: String::new(),
            range_top_id: 0,
            range_cursor: 0,
            range_bottom_id: 0,
            range_id_batch: 300,
            range_id_workers: 8,
            range_boundary_guard: 300,
            range_direction: "desc".to_owned(),
            max_repos_per_owner: DEFAULT_MAX_REPOS_PER_OWNER,
            repo_relevance_enabled: false,
            repo_relevance_min_score: DEFAULT_REPO_RELEVANCE_MIN_SCORE,
            repo_relevance_strong_terms: Vec::new(),
            repo_relevance_weak_terms: Vec::new(),
            repo_relevance_exclude_patterns: Vec::new(),
            repo_relevance_manual_exempt: true,
            gitlab_code_prefilter_mode: "off".to_owned(),
            gitlab_code_prefilter_queries: Vec::new(),
            gitlab_code_prefilter_max_queries_per_repo: 0,
            gitlab_code_prefilter_concurrency: DEFAULT_CODE_PREFILTER_CONCURRENCY,
            gitlab_code_prefilter_timeout_s: DEFAULT_CODE_PREFILTER_TIMEOUT_SECS,
            gitlab_code_prefilter_retries: DEFAULT_CODE_PREFILTER_RETRIES,
            gitlab_code_prefilter_min_hits: DEFAULT_CODE_PREFILTER_MIN_HITS,
            gitlab_code_prefilter_metadata_fallback: true,
            gitlab_code_prefilter_max_candidates: 0,
            target_success: DEFAULT_TARGET_SUCCESS,
            replacement_buffer: 0,
            max_run_s: DEFAULT_MAX_RUN_SECS,
            repo_timeout_s: DEFAULT_REPO_TIMEOUT_SECS,
            heartbeat_s: DEFAULT_SCAN_HEARTBEAT_SECS,
            progress_timeout_s: DEFAULT_SCAN_PROGRESS_TIMEOUT_SECS,
            repo_retries: DEFAULT_REPO_RETRIES,
            repo_retry_delay_s: DEFAULT_REPO_RETRY_DELAY_SECS,
            head_workers: DEFAULT_HEAD_WORKERS,
            history_workers: DEFAULT_HISTORY_WORKERS,
            fetch_workers: DEFAULT_FETCH_WORKERS,
            max_files: DEFAULT_MAX_FILES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            include_paths: Vec::new(),
            skip_paths: Vec::new(),
            include_extensions: Vec::new(),
            skip_extensions: Vec::new(),
            include_vendor: false,
            head_total_bytes: DEFAULT_HEAD_TOTAL_BYTES,
            clone_timeout_s: DEFAULT_CLONE_TIMEOUT_SECS,
            kingfisher_bin: DEFAULT_KINGFISHER_BIN.to_owned(),
            kingfisher_jobs: DEFAULT_KINGFISHER_JOBS,
            kingfisher_timeout_s: DEFAULT_KINGFISHER_TIMEOUT_SECS,
            kingfisher_rules_path: String::new(),
            kingfisher_rule: String::new(),
            kingfisher_no_binary: true,
            kingfisher_no_extract_archives: true,
            kingfisher_max_file_size_mb: DEFAULT_KINGFISHER_MAX_FILE_SIZE_MB,
            history_since_commit: String::new(),
            history_since_hours: 0,
            history_until: String::new(),
            history_max_commits: 0,
            history_pages: DEFAULT_HISTORY_PAGES,
            branch: String::new(),
            large_repo_files: DEFAULT_LARGE_REPO_FILES,
            validate_findings: false,
            validation_timeout_s: DEFAULT_VALIDATION_TIMEOUT_SECS,
            validation_concurrency: DEFAULT_VALIDATION_CONCURRENCY,
            validation_minimal: true,
            masked: false,
            output_format: OutputFormat::default(),
            include_dropped: true,
            retry_failed: false,
            resume: false,
            repos: Vec::new(),
            advanced_args: Vec::new(),
        }
    }
}
