//! End-to-end tests for the HEAD pipeline, the canary self-check and the
//! discovery-only command.
//!
//! Fixture-driven tests use the generated control repositories under
//! `fixtures/repos/.generated` (git-ignored build output). When this checkout
//! has not generated them the test prints a skip message and returns instead of
//! failing, exactly like the `akc-scan` fixture tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use akc_cli::canary;
use akc_cli::pipeline::{
    DiscoveryPlan, PipelineConfig, PipelineOutcome, SearchBackend, run_discovery,
    run_head_pipeline, run_manual_pipeline,
};
use akc_core::RunParams;
use akc_core::models::{RepoInfo, RunStatus};
use akc_discover::{DiscoverError, RepoSearch};
use akc_gitee::{RepoMeta, WidgetHit, WidgetQuery};
use akc_store::{ScanOutcome, StateStore};
use async_trait::async_trait;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Fixtures and helpers
// ---------------------------------------------------------------------------

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives in <root>/crates/akc-cli")
        .to_path_buf()
}

fn generated_repo(name: &str) -> Option<PathBuf> {
    let path = workspace_root()
        .join("fixtures")
        .join("repos")
        .join(".generated")
        .join(name);
    (path.join(".git").is_dir()).then_some(path)
}

/// Fetch a fixture or print the documented skip message and return `None`.
fn require_repo(name: &str) -> Option<PathBuf> {
    match generated_repo(name) {
        Some(path) => Some(path),
        None => {
            eprintln!(
                "skipping: fixtures/repos/.generated/{name} is absent; run \
                 fixtures/repos/scripts/generate.ps1 (or generate.sh)"
            );
            None
        }
    }
}

fn file_url(path: &Path) -> String {
    format!("file:///{}", path.display().to_string().replace('\\', "/"))
}

fn base_params(out: &Path) -> RunParams {
    RunParams {
        out_dir: out.display().to_string(),
        max_repos: 10,
        repo_retries: 0,
        repo_retry_delay_s: 0.0,
        ..RunParams::default()
    }
}

fn run_manual_at(
    out: &Path,
    state: Option<&Path>,
    repos: &[&Path],
    mutate: impl FnOnce(&mut RunParams),
) -> PipelineOutcome {
    let mut params = base_params(out);
    if let Some(state) = state {
        params.state_db = state.display().to_string();
    }
    mutate(&mut params);
    let config = PipelineConfig::from_run_params(params).expect("pipeline config");
    run_manual_pipeline(
        config,
        repos
            .iter()
            .map(|path| path.display().to_string())
            .collect(),
    )
    .expect("manual pipeline run")
}

fn read_events(out: &Path) -> Vec<Value> {
    let text = fs::read_to_string(out.join("events.jsonl")).expect("read events.jsonl");
    text.lines()
        .map(|line| serde_json::from_str(line).expect("event line is JSON"))
        .collect()
}

fn event_names(events: &[Value]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| event["event"].as_str())
        .map(ToOwned::to_owned)
        .collect()
}

fn find_event<'a>(events: &'a [Value], name: &str) -> &'a Value {
    events
        .iter()
        .find(|event| event["event"] == name)
        .unwrap_or_else(|| {
            panic!(
                "missing `{name}` event in {}",
                event_names(events).join(",")
            )
        })
}

fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("read {}: {error}", path.display());
    });
    serde_json::from_str(&text).expect("artifact is JSON")
}

/// `(header column count, data row count)` of a `candidates.csv`.
fn csv_shape(path: &Path) -> (usize, usize) {
    let text = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("read {}: {error}", path.display());
    });
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut lines = text.lines();
    let columns = lines.next().map_or(0, |header| header.split(',').count());
    (columns, lines.count())
}

fn summary(out: &Path) -> Value {
    read_json(&out.join("summary.json"))
}

// ---------------------------------------------------------------------------
// Fake keyword search
// ---------------------------------------------------------------------------

/// In-memory [`RepoSearch`] backend: one widget hit per known repository and a
/// detail lookup from the same map.
struct FakeSearch {
    hits: Vec<WidgetHit>,
    details: BTreeMap<String, RepoMeta>,
}

impl FakeSearch {
    fn new(details: Vec<RepoMeta>) -> Self {
        let hits = details.iter().map(widget_hit).collect();
        let details = details
            .into_iter()
            .map(|meta| (meta.full_name.clone(), meta))
            .collect();
        Self { hits, details }
    }
}

fn widget_hit(meta: &RepoMeta) -> WidgetHit {
    let owner = meta
        .full_name
        .split_once('/')
        .map_or("acme", |(owner, _)| owner)
        .to_owned();
    WidgetHit {
        repo_id: Some(60_000_000),
        full_name: meta.full_name.clone(),
        owner,
        url: meta.html_url.clone(),
        description: String::new(),
        stars: meta.stars,
        forks: meta.forks,
        is_fork: false,
        language: None,
        last_push_at: String::new(),
        fields: BTreeMap::new(),
    }
}

fn repo_meta(name: &str, clone_url: String) -> RepoMeta {
    RepoMeta {
        repo_id: Some(42),
        full_name: name.to_owned(),
        html_url: format!("https://gitee.com/{name}"),
        clone_url,
        description: String::new(),
        default_branch: "main".to_owned(),
        created_at: "2026-01-01T00:00:00+08:00".to_owned(),
        updated_at: String::new(),
        pushed_at: String::new(),
        stars: 1,
        forks: 0,
        watches: 0,
        fork: false,
        size_kb: 10,
        language: None,
        topics: Vec::new(),
        raw: serde_json::Map::new(),
    }
}

#[async_trait]
impl RepoSearch for FakeSearch {
    async fn search_widget(&self, _query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        Ok(self.hits.clone())
    }

    async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, DiscoverError> {
        self.details
            .get(full_name)
            .cloned()
            .ok_or_else(|| DiscoverError::api_status(404))
    }
}

struct StreamingSearch {
    hits: Vec<WidgetHit>,
    details: BTreeMap<String, RepoMeta>,
    out: PathBuf,
    blocked_repo: String,
}

impl StreamingSearch {
    fn new(details: Vec<RepoMeta>, out: PathBuf, blocked_repo: &str) -> Self {
        let hits = details.iter().map(widget_hit).collect();
        let details = details
            .into_iter()
            .map(|meta| (meta.full_name.clone(), meta))
            .collect();
        Self {
            hits,
            details,
            out,
            blocked_repo: blocked_repo.to_owned(),
        }
    }
}

#[async_trait]
impl RepoSearch for StreamingSearch {
    async fn search_widget(&self, _query: &WidgetQuery) -> Result<Vec<WidgetHit>, DiscoverError> {
        Ok(self.hits.clone())
    }

    async fn repo_detail(&self, full_name: &str) -> Result<RepoMeta, DiscoverError> {
        if full_name == self.blocked_repo {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let started = fs::read_to_string(self.out.join("events.jsonl"))
                    .ok()
                    .is_some_and(|text| {
                        text.lines().any(|line| {
                            line.contains("\"event\":\"repo_scan_start\"")
                                && line.contains("\"repo\":\"acme/first\"")
                        })
                    });
                if started {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        }
        self.details
            .get(full_name)
            .cloned()
            .ok_or_else(|| DiscoverError::api_status(404))
    }
}

struct LocalRepo {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl LocalRepo {
    fn new(label: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp repo dir");
        let path = dir.path().join(label);
        fs::create_dir_all(&path).expect("create repo");
        run_git(&path, &["init", "-q", "-b", "main"]);
        run_git(&path, &["config", "user.name", "akc-pipeline-test"]);
        run_git(
            &path,
            &["config", "user.email", "akc-pipeline-test@example.invalid"],
        );
        fs::write(path.join("README.md"), "clean streaming fixture\n").expect("write readme");
        run_git(&path, &["add", "-A"]);
        run_git(&path, &["commit", "-q", "-m", "fixture"]);
        Self { _dir: dir, path }
    }
}

fn run_git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------
// `scan --repo` end to end (binary)
// ---------------------------------------------------------------------------

#[test]
fn scan_repo_binary_scans_the_head_fixture_and_writes_every_artifact() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let output = Command::new(env!("CARGO_BIN_EXE_akc-cli"))
        .args([
            "scan",
            "--repo",
            &repo.display().to_string(),
            "--out",
            &out.display().to_string(),
            "--max-repos",
            "1",
        ])
        .env_remove("GITEE_TOKEN")
        .env("RUST_LOG", "warn")
        .output()
        .expect("run akc-cli scan");
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("survivors=1"),
        "scan summary must report one survivor:\n{stdout}"
    );
    assert!(
        stdout.contains("status=completed"),
        "a one-repository explicit scan is complete:\n{stdout}"
    );

    // Artifacts.
    for name in [
        "events.jsonl",
        "candidates.csv",
        "report.json",
        "report.md",
        "summary.json",
    ] {
        assert!(
            out.join(name).is_file(),
            "missing artifact {name} in {}",
            out.display()
        );
    }

    // Exactly one 22-column candidate row.
    assert_eq!(csv_shape(&out.join("candidates.csv")), (22, 1));

    let events = read_events(&out);
    for required in [
        "pipeline_start",
        "discovery_done",
        "repo_discovered",
        "repo_scan_start",
        "repo_scan_done",
        "finding",
        "pipeline_done",
    ] {
        assert!(
            event_names(&events).iter().any(|name| name == required),
            "events must contain `{required}`: {:?}",
            event_names(&events)
        );
    }

    let start = find_event(&events, "pipeline_start");
    assert_eq!(start["scan_mode"], "head");
    assert_eq!(start["discovery_mode"], "manual");
    assert_eq!(start["max_repos"], 1);
    assert!(
        start["cutoff"]
            .as_str()
            .is_some_and(|cutoff| !cutoff.is_empty())
    );

    let finding = find_event(&events, "finding");
    assert_eq!(finding["repo"], "local/head-key-repo");
    assert_eq!(finding["provider"], "openai");
    assert_eq!(finding["new_fingerprint"], true);
    assert_eq!(finding["is_canary"], false);
    assert!(finding["ttfh_s"].is_number());
    assert!(
        finding["raw_key"]
            .as_str()
            .is_some_and(|key| !key.is_empty())
    );

    let done = find_event(&events, "pipeline_done");
    assert_eq!(done["repos"], 1);
    assert_eq!(done["shortfall"], 0);
    assert_eq!(done["completion_reason"], "manual_only");
    assert!(
        done["json"]
            .as_str()
            .is_some_and(|path| path.ends_with("report.json"))
    );

    let run = summary(&out);
    assert_eq!(run["status"], "completed");
    assert_eq!(run["scan_mode"], "head");
    assert_eq!(run["discovery_mode"], "manual");
    assert_eq!(run["repos_scanned"], 1);
    assert_eq!(run["repos_done"], 1);
    assert_eq!(run["repos_failed"], 0);
    assert_eq!(run["raw"], 1);
    assert_eq!(run["survivors"], 1);
    assert_eq!(run["unique"], 1);
    assert_eq!(run["counters"]["repos_with_survivors"], 1);
    assert_eq!(run["coverage"]["mode"], "head_only");
    assert!(run["artifacts"]["events"].as_str().is_some());

    let report = read_json(&out.join("report.json"));
    assert_eq!(report["tool"], "gitee-key-scan");
    assert_eq!(report["summary"]["survivors"], 1);
    assert_eq!(report["scope"]["raw_keys_in_report"], true);
    let repos = report["repos"].as_array().expect("repos array");
    assert_eq!(repos.len(), 1);
    assert_eq!(repos[0]["error"], "");
    assert_eq!(repos[0]["findings"][0]["provider"], "openai");

    let markdown = fs::read_to_string(out.join("report.md")).expect("read report.md");
    assert!(markdown.contains("## Summary"));
    assert!(markdown.contains("## Findings"));
}

// ---------------------------------------------------------------------------
// Fixture matrix
// ---------------------------------------------------------------------------

#[test]
fn clean_fixture_has_no_candidates() {
    let Some(repo) = require_repo("clean-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, None, &[&repo], |_| {});

    assert_eq!(outcome.stats.raw_candidates, 0);
    assert_eq!(outcome.stats.survivors, 0);
    assert_eq!(outcome.candidates.len(), 0);
    assert_eq!(csv_shape(&out.join("candidates.csv")), (22, 0));
    assert_eq!(summary(&out)["status"], "completed");
    let events = read_events(&out);
    assert!(
        event_names(&events)
            .iter()
            .any(|name| name == "pipeline_start")
    );
    assert!(
        event_names(&events)
            .iter()
            .any(|name| name == "pipeline_done")
    );
    assert!(
        !event_names(&events).iter().any(|name| name == "finding"),
        "a clean repository must not emit finding events"
    );
}

#[test]
fn fake_key_fixture_reports_four_raw_candidates_and_one_survivor() {
    let Some(repo) = require_repo("fake-key-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, None, &[&repo], |_| {});

    assert_eq!(outcome.stats.raw_candidates, 4);
    assert_eq!(outcome.stats.obvious_fake_dropped, 3);
    assert_eq!(outcome.stats.survivors, 1);
    assert_eq!(outcome.stats.unique_survivors, 1);
    assert_eq!(outcome.candidates.len(), 4);
    assert_eq!(
        outcome
            .candidates
            .iter()
            .filter(|candidate| candidate.is_dropped())
            .count(),
        3
    );

    // Dropped candidates stay in the default (include_dropped) CSV export.
    assert_eq!(csv_shape(&out.join("candidates.csv")), (22, 4));
    let events = read_events(&out);
    let findings: Vec<&Value> = events
        .iter()
        .filter(|event| event["event"] == "finding")
        .collect();
    assert_eq!(findings.len(), 1, "only survivors produce finding events");
    assert_eq!(findings[0]["provider"], "anthropic");
    assert_eq!(summary(&out)["fake"], 3);
}

// ---------------------------------------------------------------------------
// Resume / target / budget
// ---------------------------------------------------------------------------

#[test]
fn a_second_run_does_not_rescan_done_repositories() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let state = dir.path().join("state.db");

    let first = run_manual_at(&dir.path().join("run-1"), Some(&state), &[&repo], |_| {});
    assert_eq!(first.stats.repos_scanned, 1);
    assert_eq!(first.summary.repos_done, 1);

    let second = run_manual_at(&dir.path().join("run-2"), Some(&state), &[&repo], |_| {});
    assert_eq!(
        second.stats.repos_scanned, 0,
        "the second run must not scan a done repository again"
    );
    assert_eq!(second.summary.repos_skipped, 1);
    assert_eq!(second.summary.repos_done, 0);
    assert_eq!(second.summary.status, "completed");
    let state_block = second.summary.state.as_ref().expect("state summary");
    assert_eq!(state_block.done, 1);

    let events = read_events(&dir.path().join("run-2"));
    assert!(
        !event_names(&events)
            .iter()
            .any(|name| name == "repo_scan_start"),
        "a skipped repository must not emit repo_scan_start"
    );
    assert_eq!(find_event(&events, "pipeline_done")["repos"], 0);
    assert_eq!(summary(&dir.path().join("run-2"))["repos_skipped"], 1);
}

#[test]
fn target_success_stops_after_the_requested_done_count() {
    let (Some(head), Some(clean)) = (require_repo("head-key-repo"), require_repo("clean-repo"))
    else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let state = dir.path().join("state.db");
    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, Some(&state), &[&head, &clean], |params| {
        params.target_success = 1;
        params.max_repos = 2;
    });

    assert_eq!(outcome.stats.repos_scanned, 1, "the target stops the run");
    assert_eq!(outcome.summary.repos_done, 1);
    assert_eq!(outcome.summary.shortfall, 0);
    assert_eq!(outcome.summary.completion_reason, "target_reached");
    assert_eq!(outcome.summary.status, "completed");
    assert!(!outcome.summary.partial);

    let events = read_events(&out);
    let start = find_event(&events, "pipeline_start");
    assert_eq!(start["max_repos"], 2);
    let done = find_event(&events, "pipeline_done");
    assert_eq!(done["repos"], 1);
    assert_eq!(done["shortfall"], 0);
    assert_eq!(done["completion_reason"], "target_reached");
    assert_eq!(done["target_repos"], 1);
}

#[test]
fn an_unmet_target_success_reports_a_shortfall_and_a_partial_run() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let state = dir.path().join("state.db");
    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, Some(&state), &[&repo], |params| {
        params.target_success = 2;
        params.max_repos = 2;
    });

    assert_eq!(outcome.status, akc_core::models::RunStatus::Partial);
    assert_eq!(outcome.summary.shortfall, 1);
    assert_eq!(outcome.summary.target_repos, 2);
    assert!(outcome.summary.partial);
    assert_eq!(outcome.summary.partial_reasons.len(), 0);

    let run = summary(&out);
    assert_eq!(run["status"], "partial");
    assert_eq!(run["partial"], true);
    assert_eq!(run["shortfall"], 1);
    assert_eq!(run["target_repos"], 2);

    let events = read_events(&out);
    let done = find_event(&events, "pipeline_done");
    assert_eq!(done["shortfall"], 1);
    assert_eq!(done["target_repos"], 2);
}

#[test]
fn max_repos_caps_the_explicit_repository_budget() {
    let (Some(head), Some(clean)) = (require_repo("head-key-repo"), require_repo("clean-repo"))
    else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, None, &[&head, &clean], |params| {
        params.max_repos = 1;
    });

    assert_eq!(outcome.summary.repos_discovered, 1);
    assert_eq!(outcome.stats.repos_scanned, 1);
    assert_eq!(outcome.summary.repos_failed, 0);
    let events = read_events(&out);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "repo_discovered")
            .count(),
        1
    );
}

// ---------------------------------------------------------------------------
// Keyword discovery
// ---------------------------------------------------------------------------

#[test]
fn keyword_pipeline_scans_a_discovered_repository() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let mut params = base_params(&out);
    params.max_repos = 1;
    params.since_days = 36_500;
    params.queries = vec!["ai api key".to_owned()];
    let config = PipelineConfig::from_run_params(params).expect("config");
    let search = FakeSearch::new(vec![repo_meta("fixture/head", file_url(&repo))]);

    let outcome = run_head_pipeline(config, DiscoveryPlan::Keyword(SearchBackend::new(search)))
        .expect("keyword pipeline run");
    assert_eq!(outcome.summary.discovery_mode, "keyword");
    assert_eq!(outcome.stats.repos_scanned, 1);
    assert_eq!(outcome.stats.survivors, 1);
    assert_eq!(outcome.summary.completion_reason, "max_repos_reached");

    let events = read_events(&out);
    assert_eq!(
        find_event(&events, "pipeline_start")["discovery_mode"],
        "keyword"
    );
    let discovery = find_event(&events, "discovery_done");
    assert_eq!(discovery["discovered"], 1);
    assert!(
        discovery["requests"].as_u64().unwrap_or(0) >= 2,
        "discovery must issue a widget and a detail request: {discovery}"
    );
    assert_eq!(find_event(&events, "repo_discovered")["source"], "keyword");
}

#[test]
fn repository_lifecycle_events_include_scan_cleanup_and_pipeline_summary() {
    let repo = LocalRepo::new("lifecycle");
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let mut params = base_params(&out);
    params.max_repos = 1;
    params.since_days = 36_500;
    params.queries = vec!["ai api key".to_owned()];
    let config = PipelineConfig::from_run_params(params).expect("config");
    let search = FakeSearch::new(vec![repo_meta("acme/lifecycle", file_url(&repo.path))]);

    let outcome = run_head_pipeline(config, DiscoveryPlan::Keyword(SearchBackend::new(search)))
        .expect("keyword pipeline run");
    assert_eq!(outcome.stats.repos_scanned, 1);

    let events = read_events(&out);
    let discovered = find_event(&events, "repo_discovered");
    assert_eq!(discovered["repo"], "acme/lifecycle");
    assert_eq!(discovered["repo_id"], 42);
    assert!(
        discovered["discovery_query"]
            .as_str()
            .is_some_and(|query| !query.is_empty()),
        "repo_discovered must carry the query that found the repository: {discovered}"
    );

    assert!(
        !event_names(&events)
            .iter()
            .any(|name| name == "repo_queued"),
        "admission must not emit a fake repo_queued event"
    );

    let started = find_event(&events, "repo_scan_start");
    assert_eq!(started["scan_scope"], "head");
    assert_eq!(started["phase"], "scan");
    assert_eq!(started["attempt"], 1);
    assert_eq!(started["repo_id"], 42);
    assert!(
        started["queued_at"]
            .as_str()
            .is_some_and(|timestamp| !timestamp.is_empty()),
        "repo_scan_start must carry queued_at: {started}"
    );
    let discovered_pos = events
        .iter()
        .position(|event| event["event"] == "repo_discovered")
        .expect("repo_discovered position");
    let started_pos = events
        .iter()
        .position(|event| event["event"] == "repo_scan_start")
        .expect("repo_scan_start position");
    assert!(
        discovered_pos < started_pos,
        "lifecycle order must be discovered < scan_start: {:?}",
        event_names(&events)
    );

    let done = find_event(&events, "repo_scan_done");
    assert_eq!(done["scan_status"], "done");
    assert_eq!(done["cleanup_state"], "pending");
    assert_eq!(done["cleanup_ms"], 0);
    assert_eq!(done["retry_count"], 0);
    assert_eq!(done["attempt"], 1);
    assert_eq!(done["unique"], 0);
    assert_eq!(done["repo_id"], 42);
    assert_eq!(done["skip_reason"], "");
    assert_eq!(done["partial_reasons"].as_array().map(Vec::len), Some(0));
    assert!(
        done["files_scanned"].as_u64().unwrap_or(0) >= 1,
        "repo_scan_done must carry files_scanned: {done}"
    );
    assert!(
        done["bytes_scanned"].as_u64().unwrap_or(0) > 0,
        "repo_scan_done must carry bytes_scanned: {done}"
    );

    let cleanup = find_event(&events, "repo_cleanup_done");
    assert_eq!(cleanup["repo"], "acme/lifecycle");
    assert_eq!(cleanup["cache_kind"], "head+history");
    assert_eq!(cleanup["residual"], false);
    assert!(cleanup["duration_ms"].is_number());

    let pipeline = find_event(&events, "pipeline_done");
    assert_eq!(pipeline["cleanup_status"], "done");
    assert_eq!(pipeline["cleanup_error"], "");
    assert_eq!(pipeline["cache_removed"], true);
    assert_eq!(pipeline["residual_paths"].as_array().map(Vec::len), Some(0));

    for event in &events {
        if event["event"] != "finding" {
            assert!(
                event.get("raw_key").is_none(),
                "lifecycle events must never contain a raw key: {event}"
            );
        }
    }
}

#[test]
fn repo_scan_done_unique_counts_real_survivors() {
    let Some(repo) = require_repo("fake-key-repo") else {
        return;
    };
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, None, &[&repo], |_| {});
    assert_eq!(outcome.stats.survivors, 1);
    assert_eq!(outcome.stats.unique_survivors, 1);

    let events = read_events(&out);
    let done = find_event(&events, "repo_scan_done");
    assert_eq!(done["unique"], 1);
    assert_eq!(done["raw"], 4);
    assert_eq!(done["fake"], 3);
    assert_eq!(done["survivors"], 1);
    assert_eq!(done["scan_status"], "done");
}

#[test]
fn repository_skips_emit_reason_context_for_duplicates_covered_and_retry_skips() {
    let duplicate = LocalRepo::new("duplicate-skip");
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("duplicate-run");
    run_manual_at(&out, None, &[&duplicate.path, &duplicate.path], |_| {});
    let duplicate_events = read_events(&out);
    let duplicate_skip = duplicate_events
        .iter()
        .find(|event| event["event"] == "repo_skipped" && event["reason"] == "duplicate")
        .unwrap_or_else(|| {
            panic!(
                "duplicate skip event missing: {:?}",
                event_names(&duplicate_events)
            )
        });
    assert_eq!(duplicate_skip["phase"], "admission");
    assert_eq!(duplicate_skip["count"], 1);
    assert_eq!(duplicate_skip["source"], "manual");
    assert_eq!(duplicate_skip["query"], "");
    assert_eq!(duplicate_skip["discovery_query"], "");
    assert!(
        duplicate_skip["detail"]
            .as_str()
            .is_some_and(|detail| !detail.is_empty())
    );

    let covered = LocalRepo::new("covered-skip");
    let state = dir.path().join("covered-state.db");
    run_manual_at(
        &dir.path().join("covered-first"),
        Some(&state),
        &[&covered.path],
        |_| {},
    );
    let covered_out = dir.path().join("covered-second");
    run_manual_at(&covered_out, Some(&state), &[&covered.path], |_| {});
    let covered_events = read_events(&covered_out);
    let covered_skip = covered_events
        .iter()
        .find(|event| event["event"] == "repo_skipped" && event["reason"] == "covered")
        .unwrap_or_else(|| {
            panic!(
                "covered skip event missing: {:?}",
                event_names(&covered_events)
            )
        });
    assert_eq!(covered_skip["phase"], "admission");
    assert_eq!(covered_skip["count"], 1);

    let retry = LocalRepo::new("retry-skip");
    let retry_state_path = dir.path().join("retry-state.db");
    let retry_state = StateStore::open(&retry_state_path).expect("retry state");
    let mut failed_repo = RepoInfo::new("local/retry-skip");
    failed_repo.clone_url = file_url(&retry.path);
    failed_repo.source = "manual".to_owned();
    retry_state
        .add_repo(&failed_repo)
        .expect("insert failed repo");
    retry_state
        .mark_started(&failed_repo.full_name)
        .expect("mark retry repo started");
    retry_state
        .mark_done(
            &failed_repo.full_name,
            &ScanOutcome {
                error: Some("previous attempt failed".to_owned()),
                ..ScanOutcome::default()
            },
        )
        .expect("mark retry repo failed");
    drop(retry_state);
    let retry_out = dir.path().join("retry-run");
    run_manual_at(&retry_out, Some(&retry_state_path), &[&retry.path], |_| {});
    let retry_events = read_events(&retry_out);
    let retry_skip = retry_events
        .iter()
        .find(|event| event["event"] == "repo_skipped" && event["reason"] == "retry_skipped")
        .unwrap_or_else(|| panic!("retry skip event missing: {:?}", event_names(&retry_events)));
    assert_eq!(retry_skip["phase"], "admission");
    assert_eq!(retry_skip["count"], 1);
}

#[test]
fn partial_scan_uses_partial_reasons_and_keeps_skip_reason_empty() {
    let repo = LocalRepo::new("partial-scan");
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    run_manual_at(&out, None, &[&repo.path], |params| {
        params.head_total_bytes = 1;
    });

    let events = read_events(&out);
    let done = find_event(&events, "repo_scan_done");
    assert_eq!(done["scan_status"], "partial");
    assert_eq!(
        done["skip_reason"], "",
        "partial scan must not reuse skip_reason: {done}"
    );
    assert!(
        done["partial_reasons"]
            .as_array()
            .is_some_and(|reasons| reasons.iter().any(|reason| reason == "total_bytes")),
        "partial reasons must be explicit: {done}"
    );
}

#[test]
fn one_failed_repository_does_not_abort_the_other_repositories() {
    let healthy = LocalRepo::new("mixed-healthy");
    let dir = tempfile::tempdir().expect("temp dir");
    let broken = dir.path().join("mixed-broken");
    fs::create_dir_all(&broken).expect("create broken repo");
    fs::write(broken.join("HEAD"), "ref: refs/heads/main\n").expect("write broken HEAD");

    let out = dir.path().join("run");
    let outcome = run_manual_at(&out, None, &[&healthy.path, &broken], |_| {});

    assert_eq!(
        outcome.summary.repos_done, 1,
        "the healthy repository must finish"
    );
    assert_eq!(
        outcome.summary.repos_failed, 1,
        "the broken repository must be counted"
    );
    assert_eq!(outcome.status, RunStatus::Partial);
    assert!(
        !outcome.failed(),
        "a mixed batch is partial, not a run-level failure"
    );

    let events = read_events(&out);
    assert!(
        events.iter().any(|event| {
            event["event"] == "repo_scan_done" && event["scan_status"] == "failed"
        }),
        "the failed repository must have a terminal event: {:?}",
        event_names(&events)
    );
    assert!(
        events
            .iter()
            .any(|event| { event["event"] == "repo_scan_done" && event["scan_status"] == "done" }),
        "the healthy repository must still be scanned: {:?}",
        event_names(&events)
    );
}

#[test]
fn first_repository_starts_scanning_before_discovery_done() {
    let first = LocalRepo::new("first");
    let second = LocalRepo::new("second");
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let mut params = base_params(&out);
    params.max_repos = 2;
    params.head_workers = 2;
    params.since_days = 36_500;
    params.queries = vec!["ai api key".to_owned()];
    let config = PipelineConfig::from_run_params(params).expect("config");
    let search = StreamingSearch::new(
        vec![
            repo_meta("acme/first", file_url(&first.path)),
            repo_meta("acme/second", file_url(&second.path)),
        ],
        out.clone(),
        "acme/second",
    );

    let outcome = run_head_pipeline(config, DiscoveryPlan::Keyword(SearchBackend::new(search)))
        .expect("streaming keyword pipeline");
    assert_eq!(outcome.stats.repos_scanned, 2);

    let events = read_events(&out);
    let first_discovered = events
        .iter()
        .position(|event| event["event"] == "repo_discovered" && event["repo"] == "acme/first")
        .expect("first repo_discovered");
    let first_started = events
        .iter()
        .position(|event| event["event"] == "repo_scan_start" && event["repo"] == "acme/first")
        .expect("first repo_scan_start");
    let discovery_done = events
        .iter()
        .position(|event| event["event"] == "discovery_done")
        .expect("discovery_done");
    assert!(
        first_discovered < first_started && first_started < discovery_done,
        "scanning must overlap discovery; event order was {:?}",
        event_names(&events)
    );
    assert!(
        events
            .iter()
            .any(|event| { event["event"] == "discovery_progress" && event["stage"] == "done" }),
        "discovery must publish progress while the producer is active"
    );
}

#[test]
fn skipped_repository_does_not_stop_later_discovery() {
    let skipped = LocalRepo::new("skipped");
    let scanned = LocalRepo::new("scanned");
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let state_path = dir.path().join("state.db");
    let state = StateStore::open(&state_path).expect("open seed state");
    let mut attempted = RepoInfo::new("acme/skipped");
    attempted.clone_url = file_url(&skipped.path);
    attempted.source = "keyword".to_owned();
    state.add_repo(&attempted).expect("insert attempted repo");
    state
        .mark_done(
            "acme/skipped",
            &ScanOutcome {
                error: None,
                duration_s: 0.1,
                files_total: 1,
                files_scanned: 1,
                detector: "builtin".to_owned(),
                ..ScanOutcome::default()
            },
        )
        .expect("mark attempted repo done");
    drop(state);

    let mut params = base_params(&out);
    params.max_repos = 2;
    params.head_workers = 2;
    params.since_days = 36_500;
    params.queries = vec!["ai api key".to_owned()];
    params.state_db = state_path.display().to_string();
    let config = PipelineConfig::from_run_params(params).expect("config");
    let search = FakeSearch::new(vec![
        repo_meta("acme/skipped", file_url(&skipped.path)),
        repo_meta("acme/scanned", file_url(&scanned.path)),
    ]);

    let outcome = run_head_pipeline(config, DiscoveryPlan::Keyword(SearchBackend::new(search)))
        .expect("streaming keyword pipeline");
    assert_eq!(outcome.stats.repos_scanned, 1);
    assert_eq!(outcome.summary.repos_skipped, 1);
    let events = read_events(&out);
    assert!(
        events.iter().any(|event| {
            event["event"] == "repo_scan_start" && event["repo"] == "acme/scanned"
        }),
        "a skipped candidate must not stop later discovery: {:?}",
        event_names(&events)
    );
    assert!(
        !events.iter().any(|event| {
            event["event"] == "repo_scan_start" && event["repo"] == "acme/skipped"
        })
    );
}

#[test]
fn resumed_pending_repositories_do_not_consume_the_discovery_budget_twice() {
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("run");
    let state_path = dir.path().join("state.db");
    let state = StateStore::open(&state_path).expect("open seed state");
    for index in 0..2 {
        let mut pending = RepoInfo::new(format!("pending{index}/repo"));
        pending.source = "resume".to_owned();
        state.add_repo(&pending).expect("insert pending repo");
    }
    drop(state);

    let mut params = base_params(&out);
    params.max_repos = 4;
    params.resume = true;
    params.head_workers = 1;
    params.since_days = 36_500;
    params.queries = vec!["ai api key".to_owned()];
    params.state_db = state_path.display().to_string();
    let config = PipelineConfig::from_run_params(params).expect("config");
    let search = FakeSearch::new(vec![
        repo_meta("fresh0/one", "file:///definitely/missing/one".to_owned()),
        repo_meta("fresh1/two", "file:///definitely/missing/two".to_owned()),
    ]);

    let outcome = run_head_pipeline(config, DiscoveryPlan::Keyword(SearchBackend::new(search)))
        .expect("streaming keyword pipeline");

    assert_eq!(
        outcome.summary.repos_discovered, 4,
        "the discovery budget must be the total admission target, not the remaining slice"
    );
    let events = read_events(&out);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["event"] == "repo_discovered")
            .count(),
        4
    );
}

#[test]
fn discover_lists_repositories_and_does_not_scan() {
    let dir = tempfile::tempdir().expect("temp dir");
    let out = dir.path().join("discovery");
    let mut params = base_params(&out);
    params.max_repos = 2;
    params.since_days = 36_500;
    params.queries = vec!["ai api key".to_owned()];
    let config = PipelineConfig::from_run_params(params).expect("config");
    let search = FakeSearch::new(vec![
        repo_meta("alpha/one", "https://gitee.com/alpha/one.git".to_owned()),
        repo_meta("beta/two", "https://gitee.com/beta/two.git".to_owned()),
    ]);

    let outcome = run_discovery(&config, SearchBackend::new(search)).expect("discovery run");
    assert_eq!(outcome.repos.len(), 2);
    assert_eq!(outcome.stats.discovered, 2);
    assert_eq!(outcome.stats.terminal_reason, "max_repos_reached");

    let document = read_json(&out.join("discovery.json"));
    assert_eq!(document["repos"].as_array().map(Vec::len), Some(2));
    assert_eq!(document["stats"]["discovered"], 2);
    assert!(document["repos"][0]["query"].as_str().is_some());
    assert!(
        out.join("keyword-engine.json").is_file(),
        "keyword engine state must be persisted"
    );
    assert!(
        !out.join("candidates.csv").exists(),
        "discovery must not write scan artifacts"
    );
    assert!(!out.join("events.jsonl").exists());
}

// ---------------------------------------------------------------------------
// Canary
// ---------------------------------------------------------------------------

#[test]
fn canary_recovers_the_synthetic_key_without_network() {
    let dir = tempfile::tempdir().expect("temp dir");
    let work_dir = dir.path().join("work");
    let out = dir.path().join("run");
    let params = base_params(&out);
    let config = PipelineConfig::from_run_params(params).expect("config");

    let result = canary::run_canary(config, &work_dir, false).expect("canary run");
    assert_eq!(result.spec.expected, 1);
    assert_eq!(result.outcome.canary_found(), 1);
    assert_eq!(result.outcome.canary_recall(), 1.0);
    assert_eq!(
        result.outcome.status,
        akc_core::models::RunStatus::Completed
    );
    assert!(
        !work_dir.join(canary::CANARY_DIR).exists(),
        "the canary repository is removed unless --keep is set"
    );

    let run = summary(&out);
    assert_eq!(run["canary"]["expected"], 1);
    assert_eq!(run["canary"]["found"], 1);
    assert_eq!(run["canary"]["recall"], 1.0);
    assert_eq!(run["canary"]["passed"], true);
    assert_eq!(csv_shape(&out.join("candidates.csv")), (22, 1));

    let events = read_events(&out);
    let finding = find_event(&events, "finding");
    assert_eq!(finding["is_canary"], true);
    assert_eq!(finding["repo"], "local/canary-repo");
}
