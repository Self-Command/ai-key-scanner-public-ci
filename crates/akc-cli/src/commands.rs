//! Subcommand dispatch, exit codes and terminal output.
//!
//! `scan`, `discover`, `pipeline` and `canary` are fully implemented on top of
//! [`crate::pipeline`] and [`crate::canary`]. `serve`, `migrate` and `validate`
//! are still skeletons that exit with [`EXIT_UNAVAILABLE`] until their
//! milestones land.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use akc_discover::{DiscoveryOutcome, GiteeSearch};
use akc_gitee::{GiteeClient, GiteeConfig, WidgetTransport};
use serde::{Deserialize, Serialize};

use crate::args::{
    CanaryArgs, Cli, Command, HelpArgs, HelpTopic, MigrateArgs, ProvidersArgs, ScanArgs, ServeArgs,
    SharedArgs, ValidateArgs,
};
use crate::canary;
use crate::pipeline::{
    DiscoveryPlan, PipelineConfig, PipelineError, PipelineOutcome, SearchBackend, resolve_out_dir,
    run_discovery, run_manual_pipeline, run_pipeline,
};

/// The command completed successfully.
pub const EXIT_OK: u8 = 0;
/// The command ran but the run itself failed (all repositories failed,
/// discovery failed, or the pipeline could not complete). A run where some
/// repositories failed and at least one completed is `partial` and exits 0.
pub const EXIT_RUNTIME: u8 = 1;
/// The command line was invalid (clap also exits with 2 for parse errors).
pub const EXIT_USAGE: u8 = 2;
/// The command or a runtime step is not available in this milestone.
pub const EXIT_UNAVAILABLE: u8 = 3;

/// Dispatch one parsed command line.
pub fn run(cli: Cli) -> u8 {
    match cli.command {
        Command::Scan(args) => scan(args),
        Command::Discover(args) => discover(args),
        Command::Pipeline(args) => pipeline(args),
        Command::Providers(args) => providers(&args),
        Command::Validate(args) => validate(args),
        Command::Canary(args) => canary(args),
        Command::Help(args) => help(&args),
        Command::Serve(args) => serve(args),
        Command::Migrate(args) => migrate(args),
    }
}

fn scan(args: ScanArgs) -> u8 {
    let mut params = args.shared.to_run_params();
    if params.max_repos == 0 {
        return fail(&PipelineError::Usage("--max-repos must be >= 1".to_owned()));
    }
    let mut repos = args.repo;
    match read_line_file(args.repos_file.as_deref(), "repository") {
        Ok(mut extra) => repos.append(&mut extra),
        Err(error) => {
            eprintln!("error: {error}");
            return EXIT_RUNTIME;
        }
    }
    let repos: Vec<String> = repos
        .into_iter()
        .map(|repo| repo.trim().to_owned())
        .filter(|repo| !repo.is_empty())
        .take(params.max_repos as usize)
        .collect();
    if repos.is_empty() {
        eprintln!("error: provide --repo or --repos-file");
        return EXIT_USAGE;
    }
    params.repos.clone_from(&repos);
    params.out_dir = default_out_dir(&params.out_dir, "scan");

    let config = match PipelineConfig::from_run_params(params) {
        Ok(config) => config,
        Err(error) => return fail(&error),
    };
    match run_manual_pipeline(config, repos) {
        Ok(outcome) => print_outcome("scan", &outcome),
        Err(error) => fail(&error),
    }
}

fn discover(args: SharedArgs) -> u8 {
    let mut params = args.to_run_params();
    match resolved_queries(&args.query, args.query_file.as_deref()) {
        Ok(queries) => params.queries = queries,
        Err(error) => {
            eprintln!("error: {error}");
            return EXIT_RUNTIME;
        }
    }
    params.out_dir = discovery_out_dir(&params.out_dir);

    let config = match PipelineConfig::from_run_params(params) {
        Ok(config) => config,
        Err(error) => return fail(&error),
    };
    let search = match production_search() {
        Ok(search) => search,
        Err(error) => return fail(&error),
    };
    match run_discovery(&config, search) {
        Ok(outcome) => print_discovery(&config, &outcome),
        Err(error) => fail(&error),
    }
}

fn pipeline(args: SharedArgs) -> u8 {
    let mut params = args.to_run_params();
    match resolved_queries(&args.query, args.query_file.as_deref()) {
        Ok(queries) => params.queries = queries,
        Err(error) => {
            eprintln!("error: {error}");
            return EXIT_RUNTIME;
        }
    }
    params.out_dir = default_out_dir(&params.out_dir, "pipeline");

    let config = match PipelineConfig::from_run_params(params) {
        Ok(config) => config,
        Err(error) => return fail(&error),
    };
    let search = match production_search() {
        Ok(search) => search,
        Err(error) => return fail(&error),
    };
    let plan = if config.params.keyword_only || config.params.discovery_mode == "keyword" {
        DiscoveryPlan::Keyword(search)
    } else if config.params.discovery_mode == "range-id" {
        DiscoveryPlan::RangeId(search)
    } else {
        DiscoveryPlan::Auto(search)
    };
    match run_pipeline(config, plan) {
        Ok(outcome) => print_outcome("pipeline", &outcome),
        Err(error) => fail(&error),
    }
}

fn canary(args: CanaryArgs) -> u8 {
    let mut params = args.shared.to_run_params();
    params.out_dir = default_out_dir(&params.out_dir, "canary");
    let config = match PipelineConfig::from_run_params(params) {
        Ok(config) => config,
        Err(error) => return fail(&error),
    };
    match canary::run_canary(config, &args.work_dir, args.keep) {
        Ok(result) => {
            println!(
                "canary: expected={} found={} recall={:.3} status={}",
                result.spec.expected,
                result.outcome.canary_found(),
                result.outcome.canary_recall(),
                result.outcome.summary.status,
            );
            println!("canary: {}", result.spec.to_document());
            println!("artifacts: {}", result.outcome.artifacts().display_line());
            EXIT_OK
        }
        Err(error) => fail(&error),
    }
}

/// Print the standard run summary and return the run's exit code.
fn print_outcome(command: &str, outcome: &PipelineOutcome) -> u8 {
    let summary = &outcome.summary;
    println!(
        "{command}: mode={} status={} discovered={} scanned={} done={} failed={} skipped={} \
         raw={} fake={} survivors={} unique={} coverage_blobs={} coverage_bytes={}",
        summary.scan_mode,
        summary.status,
        summary.repos_discovered,
        summary.repos_scanned,
        summary.repos_done,
        summary.repos_failed,
        summary.repos_skipped,
        summary.raw,
        summary.fake,
        summary.survivors,
        summary.unique,
        outcome.stats.blobs_scanned,
        outcome.stats.bytes_scanned,
    );
    if summary.partial && !summary.partial_reasons.is_empty() {
        println!("partial: {}", summary.partial_reasons.join(","));
    }
    println!("artifacts: {}", outcome.artifacts().display_line());
    if outcome.failed() {
        EXIT_RUNTIME
    } else {
        EXIT_OK
    }
}

fn print_discovery(config: &PipelineConfig, outcome: &DiscoveryOutcome) -> u8 {
    println!(
        "discovered={} gated={} owner_capped={} requests={} terminal={}",
        outcome.stats.discovered,
        outcome.stats.gated,
        outcome.stats.owner_capped,
        outcome.stats.requests,
        outcome.stats.terminal_reason,
    );
    for discovered in &outcome.repos {
        println!(
            "repo {} query={} stars={} forks={}",
            discovered.repo.full_name,
            discovered.query,
            discovered.repo.stars,
            discovered.repo.forks,
        );
    }
    println!(
        "artifacts: discovery={} keyword_engine={}",
        config
            .out_dir
            .join(crate::pipeline::DISCOVERY_FILE)
            .display(),
        config
            .out_dir
            .join(crate::pipeline::KEYWORD_ENGINE_FILE)
            .display(),
    );
    EXIT_OK
}

/// Map a pipeline error onto the documented exit code.
fn fail(error: &PipelineError) -> u8 {
    eprintln!("error: {error}");
    match error {
        PipelineError::Usage(_) => EXIT_USAGE,
        PipelineError::Unsupported(_) => EXIT_UNAVAILABLE,
        _ => EXIT_RUNTIME,
    }
}

fn default_out_dir(value: &str, prefix: &str) -> String {
    resolve_out_dir(value, prefix).display().to_string()
}

/// `discover` keeps the 0.3.0 default `reports/discovery` (no timestamp) so
/// repeated discovery runs merge into one operator-visible directory.
fn discovery_out_dir(value: &str) -> String {
    if value.trim().is_empty() {
        PathBuf::from("reports")
            .join("discovery")
            .display()
            .to_string()
    } else {
        value.trim().to_owned()
    }
}

/// The production keyword-search backend (Gitee).
fn production_search() -> Result<SearchBackend, PipelineError> {
    let mut config = GiteeConfig::default()
        .with_widget_transport(WidgetTransport::Curl)
        // The system curl is challenged by so.gitee.com with HTTP 405 on this
        // host.  Use the Chrome-fingerprint curl-impersonate binary directly
        // instead of paying for a guaranteed challenge on every query.
        .with_widget_curl_bin("")
        .with_widget_impersonate_bin("/usr/local/bin/curl-impersonate-chrome")
        .with_timeout(std::time::Duration::from_secs(15));
    // Keyword discovery has a per-request hard timeout at the scheduler
    // boundary. Repeating a slow request here multiplies tail latency instead
    // of improving the run.
    config.max_attempts = 1;
    if let Ok(value) = std::env::var("AKC_GITEE_QPS")
        && let Ok(qps) = value.trim().parse::<f64>()
        && qps.is_finite()
        && qps >= 0.0
    {
        config = config.with_qps(qps);
    }
    match resolve_gitee_token() {
        Some(token) => config = config.with_token(token),
        None => eprintln!(
            "warning: GITEE_TOKEN is not set and config.toml has no [gitee].token; \
             keyword discovery runs anonymously and may be rate-limited"
        ),
    }
    let client = GiteeClient::new(config)?;
    Ok(SearchBackend::new(GiteeSearch::new(client)))
}

/// `GITEE_TOKEN` first, then `[gitee].token` in `config.toml`.
pub(crate) fn resolve_gitee_token() -> Option<String> {
    if let Ok(token) = std::env::var("GITEE_TOKEN") {
        let token = token.trim().to_owned();
        if !token.is_empty() {
            return Some(token);
        }
    }
    read_config_token(Path::new("config.toml"))
}

fn read_config_token(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path)
        .ok()?
        .trim_start_matches('\u{feff}')
        .to_owned();
    let mut in_gitee = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_gitee = line == "[gitee]";
            continue;
        }
        if !in_gitee {
            continue;
        }
        let Some(rest) = line.strip_prefix("token") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let value = rest.trim().trim_matches('"').trim_matches('\'').trim();
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    None
}

/// Query values from `--query` plus `--query-file`, deduplicated in order.
fn resolved_queries(query: &[String], query_file: Option<&Path>) -> Result<Vec<String>, String> {
    let mut queries: Vec<String> = Vec::new();
    for item in query {
        let item = item.trim();
        if !item.is_empty() && !queries.iter().any(|seen| seen == item) {
            queries.push(item.to_owned());
        }
    }
    for item in read_line_file(query_file, "query")? {
        if !queries.iter().any(|seen| seen == &item) {
            queries.push(item);
        }
    }
    Ok(queries)
}

/// One value per line, ignoring blanks and `#` comments.
fn read_line_file(path: Option<&Path>, what: &str) -> Result<Vec<String>, String> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("failed to read {what} file {}: {error}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(ToOwned::to_owned)
        .collect())
}

fn validate(args: ValidateArgs) -> u8 {
    // Format errors already exited with 2 during parsing. Semantic checks
    // (unknown provider ids, catalog membership) belong to the M4 engine.
    let endpoints = args
        .provider_endpoint
        .iter()
        .map(|endpoint| format!("{}={}", endpoint.provider, endpoint.url))
        .collect::<Vec<_>>()
        .join(",");
    let headers = args
        .provider_header
        .iter()
        .map(|header| format!("{}.{}", header.provider, header.name))
        .collect::<Vec<_>>()
        .join(",");
    let providers = args.validation_provider.join(",");
    not_implemented(
        "validate",
        &format!(
            "input={}, output={}, timeout={}, concurrency={}, minimal={}, \
             providers=[{providers}], endpoints=[{endpoints}], headers=[{headers}]",
            args.input.display(),
            args.output.display(),
            args.timeout,
            args.concurrency,
            !args.no_minimal_request,
        ),
    )
}

fn serve(args: ServeArgs) -> u8 {
    not_implemented(
        "serve",
        &format!(
            "bind={}:{}, database_url={}, auto_migrate={}",
            args.host,
            args.port,
            database_state(args.database_url.as_deref()),
            args.auto_migrate,
        ),
    )
}

fn migrate(args: MigrateArgs) -> u8 {
    not_implemented(
        "migrate",
        &format!(
            "database_url={}",
            database_state(args.database_url.as_deref())
        ),
    )
}

fn not_implemented(command: &str, detail: &str) -> u8 {
    eprintln!("not implemented: {command} ({detail})");
    eprintln!("run `gitee-key-scan help` for the production parameter guide");
    EXIT_UNAVAILABLE
}

/// Report whether a database URL is configured without echoing its contents.
fn database_state(url: Option<&str>) -> &'static str {
    if url.is_some_and(|value| !value.is_empty()) {
        "configured"
    } else {
        "unset"
    }
}

// ---------------------------------------------------------------------------
// providers
// ---------------------------------------------------------------------------

/// Frozen 0.3.0 rule export (72 rules). Read-only at compile time.
const RULES_JSON: &str = include_str!("../../akc-rules/data/rules.json");

/// One entry of `crates/akc-rules/data/rules.json`.
#[derive(Debug, Deserialize, Serialize)]
struct Rule {
    provider: String,
    key_type: String,
    pattern: String,
    confidence: f64,
    require_context: bool,
    require_key_label: bool,
    context_patterns: Vec<String>,
    match_reason: String,
    source: String,
}

fn providers(args: &ProvidersArgs) -> u8 {
    let rules: Vec<Rule> = match serde_json::from_str(RULES_JSON) {
        Ok(rules) => rules,
        Err(error) => {
            eprintln!("error: embedded rule data is invalid: {error}");
            return EXIT_UNAVAILABLE;
        }
    };

    let total = rules.len();
    let page = args.page as usize;
    let page_size = if args.page_size == 0 {
        total
    } else {
        args.page_size as usize
    };
    let start = page.saturating_sub(1).saturating_mul(page_size);
    if page > 1 && (page_size == 0 || start >= total) {
        eprintln!("error: page {page} is past the last page ({total} rules, {page_size} per page)");
        return EXIT_USAGE;
    }
    let end = start.saturating_add(page_size).min(total);
    let visible = &rules[start..end];

    if args.json {
        let json = match serde_json::to_string_pretty(visible) {
            Ok(json) => json,
            Err(error) => {
                eprintln!("error: failed to render provider rules as JSON: {error}");
                return EXIT_UNAVAILABLE;
            }
        };
        emit_stdout(&json)
    } else {
        let mut text = String::new();
        for (offset, rule) in visible.iter().enumerate() {
            // Writing to a String is infallible.
            let _ = writeln!(
                text,
                "{:>3}  {:<28} {:<14} {}",
                start + offset + 1,
                rule.provider,
                rule.key_type,
                rule.pattern,
            );
        }
        emit_stdout(&text)
    }
}

/// Write buffered output, treating a closed pipe (for example `providers | head`)
/// as success instead of panicking.
fn emit_stdout(text: &str) -> u8 {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    match handle
        .write_all(text.as_bytes())
        .and_then(|()| handle.flush())
    {
        Ok(()) => EXIT_OK,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => EXIT_OK,
        Err(error) => {
            eprintln!("error: failed to write output: {error}");
            EXIT_UNAVAILABLE
        }
    }
}

// ---------------------------------------------------------------------------
// help
// ---------------------------------------------------------------------------

fn help(args: &HelpArgs) -> u8 {
    let topic = if args.all {
        HelpTopic::All
    } else {
        args.topic.unwrap_or(HelpTopic::All)
    };
    let mut text = String::new();
    for section in sections(topic) {
        text.push_str(section);
        text.push_str("\n\n");
    }
    emit_stdout(&text)
}

fn sections(topic: HelpTopic) -> &'static [&'static str] {
    match topic {
        HelpTopic::Commands => &[GUIDE_COMMANDS],
        HelpTopic::Pipeline => &[GUIDE_PIPELINE],
        HelpTopic::Modes => &[GUIDE_MODES],
        HelpTopic::Discovery => &[GUIDE_DISCOVERY],
        HelpTopic::Scan => &[GUIDE_SCAN],
        HelpTopic::Kingfisher => &[GUIDE_KINGFISHER],
        HelpTopic::Validation => &[GUIDE_VALIDATION],
        HelpTopic::Output => &[GUIDE_OUTPUT],
        HelpTopic::Security => &[GUIDE_SECURITY],
        HelpTopic::All => ALL_SECTIONS,
    }
}

const ALL_SECTIONS: &[&str] = &[
    GUIDE_INTRO,
    GUIDE_COMMANDS,
    GUIDE_PIPELINE,
    GUIDE_MODES,
    GUIDE_DISCOVERY,
    GUIDE_SCAN,
    GUIDE_KINGFISHER,
    GUIDE_VALIDATION,
    GUIDE_OUTPUT,
    GUIDE_SECURITY,
];

const GUIDE_INTRO: &str = r#"AI KEY SCANNER (gitee-key-scan) - PRODUCTION PARAMETER GUIDE
Keyword discovery -> repository gate -> HEAD/full-history scan -> classify ->
validate -> report. Run `gitee-key-scan help <topic>` for a single section
(topics: commands, pipeline, modes, discovery, scan, kingfisher, validation,
output, security, all)."#;

const GUIDE_COMMANDS: &str = r#"COMMANDS
  pipeline    discover, HEAD-scan and history-backfill in one live run
  scan        scan explicit repositories from --repo / --repos-file
  discover    keyword discovery only (the only supported discovery channel)
  providers   list the 72 frozen built-in detection rules
  validate    validate raw keys from a findings CSV (skeleton: exits 3)
  canary      build and scan the synthetic canary repository
  help        print this production parameter guide
  serve       panel HTTP API (skeleton: exits 3)
  migrate     PostgreSQL schema migrations (skeleton: exits 3)

  Every subcommand accepts --help.

EXIT CODES
  0  success
  1  runtime failure: all repositories failed, discovery failed, or an artifact
     could not be written (some failed repositories are reported as partial)
  2  usage error: unknown flag, invalid value or conflicting flags
  3  command or scan mode not implemented in this milestone"#;

const GUIDE_PIPELINE: &str = r#"PIPELINE
  pipeline is the production entry point: keyword discovery, repository gate,
  HEAD scan, optional full-history Kingfisher pass, classification, optional
  validation and report writing run as one bounded live pipeline.

  It accepts the discovery, scan, Kingfisher/history, validation and output
  flags documented in the other sections. It deliberately does not accept
  --repo; use `scan --repo` for explicit repositories.

  Examples:
    gitee-key-scan pipeline --since-days 7 --max-repos 20 --out reports/run1
    gitee-key-scan pipeline --scan-mode full-history --head-mode shallow \
      --since-days 30 --history-pages 10 --kingfisher-timeout 600 \
      --masked --out reports/deep"#;

const GUIDE_MODES: &str = r#"SCAN MODES
  --scan-mode head|full-history
                       head (default) scans the current tree; full-history
                       delegates the complete Git history to Kingfisher.
  --head-mode shallow|api
                       shallow (default) clones into a cache and scans with the
                       built-in 72 rules; api reads tree/blobs through the Gitee
                       API and never checks out a working tree.
  --large-repo-mode builtin|checkout
                       For repositories above --large-repo-files: builtin
                       (default) skips the optional Kingfisher HEAD pass,
                       checkout still checks out and runs it.
  --large-repo-files N Large-repository threshold (default 5000).

  --head-mode api and the Kingfisher HEAD pass are mutually exclusive: API mode
  has no checkout for Kingfisher to inspect."#;

const GUIDE_DISCOVERY: &str = r#"KEYWORD DISCOVERY
  --query TEXT                 Keyword search query (repeatable).
  --query-file PATH            One query per line.
  --since-days N               Look-back window in days (default 7).
  --max-repos N                Repository cap (default 20).
  --max-repos-per-owner N      Per-owner cap (default 3).
  --target-success N           Stop after N repositories reach `done`; needs
                               --state-db; 0 disables (default).
  --replacement-buffer N       Extra admission slots for failed repositories;
                               max-repos = target-success + buffer.
  --retry-failed               Retry repositories that failed previously.
  --state-db PATH              SQLite state for resume/dedup.
  --out DIR                    Output directory for events and reports.
  --created-after ISO8601      Repository creation lower bound.
  --created-before ISO8601     Repository creation upper bound.
  --max-stars N                Maximum accepted stars (default 5).
  --max-forks N                Maximum accepted forks (default 5).
  --min-stars N                Minimum accepted stars (default 0).
  --min-forks N                Minimum accepted forks (default 0).
  --allow-fork                 Include forked repositories.
  --only-fork                  Include only forked repositories.
  --keyword-only               Accepted for 0.3.0 compatibility; keyword
                               discovery is the only channel.
  --repo-retries N             Repository-level retries (default 2).
  --repo-retry-delay SECONDS   Delay between retries (default 3).

  Deleted by the Rust design: --discovery-mode (except keyword behavior),
  --manual-only, range-id discovery, --live-widget, --prefix/--expand-* and
  pipeline-level --repo. Use `scan --repo` for explicit repositories."#;

const GUIDE_SCAN: &str = r#"HEAD SCANNING AND FILTERS
  --max-files N                Files considered per repository (default 20000).
  --max-file-bytes BYTES       Per-file byte cap (default 2097152).
  --head-total-bytes BYTES     Total decoded HEAD budget (default 134217728).
  --include-path GLOB          Path include glob (repeatable).
  --skip-path GLOB             Path exclude glob (repeatable).
  --include-extension EXT      Extension include list (repeatable).
  --skip-extension EXT         Extension exclude list (repeatable).
  --include-vendor             Scan vendor/ directories (skipped by default).
  --clone-timeout SECONDS      Git clone timeout (default 180).
  --branch NAME                Branch/ref to scan (alias: --ref).
  --head-workers N             Concurrent HEAD scanners (default 4).
  --history-workers N          Concurrent full-history scanners (default 2).
  --fetch-workers N            Concurrent blob fetchers (default 6).

  `scan` accepts --repo REPO (repeatable) and --repos-file PATH. The pipeline
  command deliberately does not accept --repo."#;

const GUIDE_KINGFISHER: &str = r#"KINGFISHER AND FULL HISTORY
  --kingfisher-bin PATH        Kingfisher executable; an empty string disables
                               the optional HEAD pass.
  --kingfisher-jobs N          Jobs (default 8).
  --kingfisher-timeout SECONDS Per-repository timeout (default 180; use 600 for
                               5k-commit acceptance runs).
  --kingfisher-max-file-size MB
                               Kingfisher --max-file-size; 0 leaves it unset.
  --kingfisher-rules-path PATH Optional rules directory or file.
  --kingfisher-rule RULE       Optional single rule id.
  --kingfisher-no-binary       Pass --no-binary (hardened default; alias
                               --no-binary).
  --kingfisher-no-extract-archives
                               Pass --no-extract-archives (hardened default;
                               alias --no-extract-archives).

  --history-since-commit SHA   Incremental lower bound: start after this commit.
  --history-since-hours N      Time lower bound in hours (alias --history-since).
  --history-until ISO8601      Time upper bound.
  --history-max-commits N      Newest-commit cap; 0 scans complete history
                               (alias --max-history-commits).
  --history-pages N            Commit-API page cap used to resolve the
                               since-commit boundary (default 10).

  Full history is one Kingfisher invocation (`--git-history full`); there is no
  chunking cursor. A timeout kills the process tree and marks the repository
  partial; coverage is never fabricated."#;

const GUIDE_VALIDATION: &str = r#"VALIDATION
  `validate` arguments:
    --input PATH               findings.csv containing raw keys (required).
    --output PATH              validation.csv output path (required).
    --timeout SECONDS          Per-probe timeout (default 12; must be > 0).
    --concurrency N            Concurrent probes (default 2; must be >= 1).
    --no-minimal-request       Disable the minimal chat probe.
    --validation-provider NAME Restrict to a provider (repeatable).
    --provider-endpoint provider=URL
                               Endpoint override (repeatable).
    --provider-header provider.header=value
                               Header override (repeatable).

  Header overrides are accepted for a catalog provider or for a provider that
  also has --provider-endpoint; values are never logged.

  Pipeline-level flags: --validate-findings, --validation-timeout,
  --validation-concurrency, --no-minimal-request."#;

const GUIDE_OUTPUT: &str = r#"OUTPUT AND RUN CONTROL
  --out DIR                    Directory for events.jsonl and report artifacts.
  --masked                     Mask keys in reports and structured output.
  --raw                        Export cleartext keys (the 0.3.0 default).
  --masked and --raw are mutually exclusive.
  --output-format all|json|md|csv
                               Report selection (default all).
  --run-id ID                  Caller-assigned run id.
  --resume                     Resume a previous run from --state-db.
  --state-db PATH              SQLite state for resume/dedup.
  --validate-findings          Validate findings at the end of the run."#;

const GUIDE_SECURITY: &str = r#"SECURITY WARNING
  Reports are cleartext by default (0.3.0 compatibility, design D11). A run that
  exports raw keys is an explicit operator decision: never commit a report,
  paste it into a ticket, or share it outside the incident response channel.

  Use --masked for any artifact that leaves the operator workstation. The panel
  list/detail views mask by default; reveal and raw export are explicit,
  audited exceptions.

  Candidate keys are secrets. Do not put them in logs, analytics, screenshots or
  commit messages. Report leaked keys to the owning vendor through its security
  channel. Scan only repositories you are authorized to inspect."#;

#[cfg(test)]
mod tests {
    use super::read_config_token;

    #[test]
    fn config_token_tolerates_a_utf8_bom() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "\u{feff}[gitee]\ntoken = \"test-token\"\n").expect("write config");
        assert_eq!(read_config_token(&path).as_deref(), Some("test-token"));
    }
}
