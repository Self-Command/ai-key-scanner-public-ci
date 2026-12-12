//! End-to-end CLI tests for `--scan-mode full-history` and the optional
//! Kingfisher HEAD detector.
//!
//! The tests drive the real `akc-cli` binary against the fixture Kingfisher
//! stub (copied into the test directory so its `normal.json` can carry the
//! control repository's history key) and the generated control repositories.
//! They never touch the network and never invoke a real Kingfisher.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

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
    path.join(".git").is_dir().then_some(path)
}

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

fn fixture_dir() -> PathBuf {
    workspace_root().join("fixtures").join("kingfisher")
}

fn stub_name() -> &'static str {
    if cfg!(windows) {
        "kingfisher-stub.cmd"
    } else {
        "kingfisher-stub.sh"
    }
}

fn fixture_stub() -> PathBuf {
    fixture_dir().join(stub_name())
}

fn sample(name: &str) -> PathBuf {
    fixture_dir().join("samples").join(format!("{name}.json"))
}

fn set_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = fs::metadata(path) {
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o755);
            let _ = fs::set_permissions(path, permissions);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// Copy the fixture stub next to a private `samples/` directory whose
/// `normal.json` is replaced by `normal_json`.
fn copy_stub(root: &Path, normal_json: &Value) -> PathBuf {
    let stub_dir = root.join("kingfisher");
    let samples = stub_dir.join("samples");
    fs::create_dir_all(&samples).expect("create stub samples directory");
    let stub = stub_dir.join(stub_name());
    fs::copy(fixture_stub(), &stub).expect("copy fixture stub");
    set_executable(&stub);
    for entry in fs::read_dir(fixture_dir().join("samples")).expect("list fixture samples") {
        let entry = entry.expect("sample entry");
        let name = entry.file_name();
        fs::copy(entry.path(), samples.join(&name)).expect("copy fixture sample");
    }
    fs::write(
        samples.join("normal.json"),
        serde_json::to_vec_pretty(normal_json).expect("serialize sample"),
    )
    .expect("write custom normal.json");
    if !cfg!(windows) {
        for entry in fs::read_dir(&samples).expect("list samples") {
            let entry = entry.expect("sample entry");
            set_executable(&entry.path());
        }
    }
    stub
}

/// A stub wrapper that records its argv before delegating to the fixture stub.
fn recording_stub(root: &Path, normal_json: &Value) -> (PathBuf, PathBuf) {
    let stub = copy_stub(root, normal_json);
    let stub_dir = stub.parent().expect("stub directory");
    let args_file = root.join("kingfisher-args.txt");
    let recorder = if cfg!(windows) {
        let path = stub_dir.join("kingfisher-recorder.cmd");
        let body = format!(
            "@echo off\r\necho %* > \"%AKC_STUB_ARGS_FILE%\"\r\ncall \"%~dp0{}\" %*\r\n",
            stub_name()
        );
        fs::write(&path, body).expect("write recording stub");
        path
    } else {
        let path = stub_dir.join("kingfisher-recorder.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"$AKC_STUB_ARGS_FILE\"\nexec \"$(dirname \"$0\")/{}\" \"$@\"\n",
            stub_name()
        );
        fs::write(&path, body).expect("write recording stub");
        set_executable(&path);
        path
    };
    (recorder, args_file)
}

fn run_cli(args: &[String], extra_env: &[(&str, &Path)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_akc-cli"));
    command
        .args(args)
        .current_dir(workspace_root())
        .env_remove("GITEE_TOKEN")
        .env_remove("AKC_KINGFISHER_STUB_MODE");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("execute akc-cli")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn exit_code(output: &Output) -> i32 {
    output
        .status
        .code()
        .expect("akc-cli exited without a status code")
}

fn read_json(path: &Path) -> Value {
    let text = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("read {}: {error}", path.display());
    });
    serde_json::from_str(&text).expect("artifact is JSON")
}

fn summary(out: &Path) -> Value {
    read_json(&out.join("summary.json"))
}

fn csv_rows(out: &Path) -> Vec<Vec<String>> {
    let text = fs::read_to_string(out.join("candidates.csv")).expect("read candidates.csv");
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.lines()
        .map(|line| line.split(',').map(str::to_owned).collect())
        .collect()
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The synthetic `history-key-repo` key and the commit that introduced it.
fn control_history_key(repo: &Path) -> (String, String) {
    let commit = git(repo, &["rev-parse", "HEAD~1"]);
    let text = git(repo, &["show", "HEAD~1:deploy/legacy.env"]);
    let key = text
        .split(|character: char| {
            !(character.is_ascii_alphanumeric() || character == '-' || character == '_')
        })
        .find(|token| token.starts_with("sk-ant-"))
        .expect("history fixture carries an Anthropic-shaped synthetic key")
        .to_owned();
    (key, commit)
}

fn history_sample(key: &str, commit: &str) -> Value {
    json!({
        "findings": [{
            "rule": {
                "id": "anthropic-api-key",
                "name": "Anthropic API Key",
                "description": "Anthropic API key (fixture rule name)"
            },
            "finding": {
                "snippet": format!("ANTHROPIC_API_KEY={key}"),
                "path": "deploy/legacy.env",
                "line": 3,
                "confidence": "high",
                "validate_command": format!("printf '%s' '{key}'")
            },
            "git_metadata": {
                "commit": {
                    "id": commit,
                    "date": "2026-01-05T12:40:00Z",
                    "message": "feat(fixture): add legacy deployment env"
                }
            }
        }],
        "audit": {
            "repositories": [{
                "name": "history-key-repo",
                "stats": {"blobs_scanned": 9, "bytes_scanned": 1234}
            }]
        }
    })
}

fn full_history_args(repo: &Path, stub: &Path, out: &Path) -> Vec<String> {
    vec![
        "scan".to_owned(),
        "--repo".to_owned(),
        repo.display().to_string(),
        "--scan-mode".to_owned(),
        "full-history".to_owned(),
        "--kingfisher-bin".to_owned(),
        stub.display().to_string(),
        "--out".to_owned(),
        out.display().to_string(),
        "--max-repos".to_owned(),
        "1".to_owned(),
        "--max-repos-per-owner".to_owned(),
        "0".to_owned(),
        "--repo-retries".to_owned(),
        "0".to_owned(),
        "--raw".to_owned(),
    ]
}

// ---------------------------------------------------------------------------
// Full history
// ---------------------------------------------------------------------------

#[test]
fn full_history_scan_reports_the_control_repository_history_key() {
    let Some(repo) = require_repo("history-key-repo") else {
        return;
    };
    let (key, commit) = control_history_key(&repo);
    let temp = tempfile::tempdir().expect("temp dir");
    let stub = copy_stub(temp.path(), &history_sample(&key, &commit));
    let out = temp.path().join("run");
    let db = temp.path().join("state.db");
    let mut args = full_history_args(&repo, &stub, &out);
    args.extend([
        "--state-db".to_owned(),
        db.display().to_string(),
        "--kingfisher-jobs".to_owned(),
        "2".to_owned(),
        "--kingfisher-timeout".to_owned(),
        "60".to_owned(),
    ]);

    let output = run_cli(&args, &[]);
    assert_eq!(
        exit_code(&output),
        0,
        "full-history scan failed; stdout: {}\nstderr: {}",
        stdout(&output),
        stderr(&output)
    );
    assert!(stdout(&output).contains("mode=full-history"));

    let summary = summary(&out);
    assert_eq!(summary["scan_mode"], "full-history");
    assert_eq!(summary["status"], "completed");
    assert_eq!(summary["partial"], false);
    assert_eq!(summary["repos_done"], 1);
    assert_eq!(summary["counters"]["kingfisher_raw_candidates"], 1);
    assert_eq!(summary["counters"]["kingfisher_survivors"], 1);
    assert_eq!(summary["counters"]["blobs_scanned"], 9);
    assert_eq!(summary["coverage"]["mode"], "full_history");
    assert_eq!(summary["coverage"]["exhaustive_full_history"], true);
    assert!(
        summary["coverage"]["history_coverage"]
            .as_str()
            .is_some_and(|text| text.contains("complete Git history"))
    );

    let rows = csv_rows(&out);
    assert_eq!(rows.len(), 2, "header plus one finding");
    assert_eq!(rows[0].len(), 22);
    assert!(rows[1].contains(&key));
    assert!(rows[1].contains(&"deploy/legacy.env".to_owned()));
    assert!(rows[1].contains(&"history".to_owned()));

    let report = read_json(&out.join("report.json"));
    let finding = &report["repos"][0]["findings"][0];
    assert_eq!(finding["raw_key"], key);
    assert_eq!(finding["path"], "deploy/legacy.env");
    assert_eq!(finding["line"], 3);
    assert_eq!(finding["scope"], "history");
    assert_eq!(finding["blob_oid"], commit);
    assert_eq!(finding["provider"], "anthropic");

    let events = fs::read_to_string(out.join("events.jsonl")).expect("read events.jsonl");
    assert!(events.contains("\"scan_mode\":\"full-history\""));
    assert!(events.contains("\"event\":\"repo_scan_done\""));

    let state = akc_store::StateStore::open(&db).expect("open state db");
    assert_eq!(
        state.status("local/history-key-repo").expect("repo status"),
        "done"
    );
}

#[test]
fn full_history_requires_an_existing_kingfisher_binary() {
    let Some(repo) = require_repo("history-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let missing = temp.path().join("no-such-kingfisher.exe");
    let out = temp.path().join("run");
    let args = full_history_args(&repo, &missing, &out);
    let output = run_cli(&args, &[]);
    assert_eq!(exit_code(&output), 1, "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).contains("KINGFISHER_MISSING"),
        "stderr must name the stable code: {}",
        stderr(&output)
    );
    assert!(
        !out.exists(),
        "preflight failure must not create a run directory"
    );
}

#[test]
fn history_max_commits_resolves_the_exclusive_since_commit() {
    let Some(repo) = require_repo("history-key-repo") else {
        return;
    };
    let (_key, middle) = control_history_key(&repo);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let temp = tempfile::tempdir().expect("temp dir");
    let normal = read_json(&sample("normal"));
    let (recorder, args_file) = recording_stub(temp.path(), &normal);
    let out = temp.path().join("run");
    let mut args = full_history_args(&repo, &recorder, &out);
    args.extend([
        "--history-max-commits".to_owned(),
        "1".to_owned(),
        "--history-pages".to_owned(),
        "10".to_owned(),
    ]);

    let output = run_cli(&args, &[("AKC_STUB_ARGS_FILE", &args_file)]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let recorded = fs::read_to_string(&args_file).expect("recorded argv");
    assert!(
        recorded.contains("--git-history full"),
        "recorded: {recorded}"
    );
    assert!(
        recorded.contains(&format!("--branch {head}")),
        "the mirrored head is the branch bound; recorded: {recorded}"
    );
    assert!(
        recorded.contains(&format!("--since-commit {middle}")),
        "--history-max-commits=1 must start after HEAD~1; recorded: {recorded}"
    );
    assert!(recorded.contains("--max-file-size 2"));
    assert!(recorded.contains("--exclude vendor/**"));
}

#[test]
fn history_pages_bounds_the_max_commit_resolution() {
    let Some(repo) = require_repo("history-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let (recorder, args_file) = recording_stub(temp.path(), &read_json(&sample("normal")));
    let out = temp.path().join("run");
    let mut args = full_history_args(&repo, &recorder, &out);
    args.extend([
        "--history-max-commits".to_owned(),
        "150".to_owned(),
        "--history-pages".to_owned(),
        "1".to_owned(),
    ]);

    let output = run_cli(&args, &[("AKC_STUB_ARGS_FILE", &args_file)]);
    assert_eq!(exit_code(&output), 1, "stderr: {}", stderr(&output));
    assert!(
        !args_file.exists(),
        "the bound must be rejected before Kingfisher is spawned"
    );
    let summary = summary(&out);
    assert_eq!(summary["status"], "failed");
    assert_eq!(summary["partial"], true);
    let report = read_json(&out.join("report.json"));
    let error = report["repos"][0]["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("require 2 pages") && error.contains("--history-pages=1"),
        "unexpected repo error: {error}"
    );
}

#[test]
fn explicit_since_commit_must_be_an_ancestor_of_head() {
    let Some(repo) = require_repo("history-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let (recorder, args_file) = recording_stub(temp.path(), &read_json(&sample("normal")));
    let out = temp.path().join("run");
    let mut args = full_history_args(&repo, &recorder, &out);
    args.extend([
        "--history-since-commit".to_owned(),
        "0000000000000000000000000000000000000000".to_owned(),
    ]);

    let output = run_cli(&args, &[("AKC_STUB_ARGS_FILE", &args_file)]);
    assert_eq!(exit_code(&output), 1, "stderr: {}", stderr(&output));
    assert!(!args_file.exists(), "Kingfisher must not run");
    let summary = summary(&out);
    assert_eq!(summary["repos_failed"], 1);
    let report = read_json(&out.join("report.json"));
    assert!(
        report["repos"][0]["error"]
            .as_str()
            .unwrap_or_default()
            .contains("history_since_commit_not_ancestor")
    );
}

#[test]
fn timeout_is_partial_and_never_fabricates_coverage() {
    let Some(repo) = require_repo("history-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let normal = read_json(&sample("normal"));
    let stub = copy_stub(temp.path(), &normal);
    let out = temp.path().join("run");
    let mut args = full_history_args(&repo, &stub, &out);
    args.extend(["--kingfisher-timeout".to_owned(), "1".to_owned()]);
    let started = Instant::now();
    let output = run_cli(&args, &[("AKC_KINGFISHER_STUB_MODE", Path::new("timeout"))]);
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(30),
        "the timeout must kill the stub's sleep; took {elapsed:?}"
    );
    assert_eq!(exit_code(&output), 1, "stderr: {}", stderr(&output));
    let summary = summary(&out);
    assert_eq!(summary["partial"], true, "the run must be partial");
    assert_ne!(summary["status"], "completed");
    assert_eq!(summary["repos_failed"], 1);
    assert_eq!(
        summary["counters"]["blobs_scanned"], 0,
        "a timeout must not project the timeout sample's coverage"
    );
    assert_eq!(summary["coverage"]["exhaustive_full_history"], false);
}

// ---------------------------------------------------------------------------
// Optional Kingfisher HEAD (Task 2.8)
// ---------------------------------------------------------------------------

fn head_args(repo: &Path, stub: &Path, out: &Path, extra: &[&str]) -> Vec<String> {
    let mut args = vec![
        "scan".to_owned(),
        "--repo".to_owned(),
        repo.display().to_string(),
        "--kingfisher-bin".to_owned(),
        stub.display().to_string(),
        "--out".to_owned(),
        out.display().to_string(),
        "--max-repos".to_owned(),
        "1".to_owned(),
        "--max-repos-per-owner".to_owned(),
        "0".to_owned(),
        "--repo-retries".to_owned(),
        "0".to_owned(),
        "--raw".to_owned(),
    ];
    args.extend(extra.iter().map(|value| (*value).to_owned()));
    args
}

#[test]
fn kingfisher_head_merges_with_the_builtin_detector() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let stub = copy_stub(temp.path(), &read_json(&sample("normal")));
    let out = temp.path().join("run");
    let args = head_args(&repo, &stub, &out, &[]);

    let output = run_cli(&args, &[]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let summary = summary(&out);
    assert_eq!(summary["counters"]["kingfisher_raw_candidates"], 1);
    assert_eq!(summary["counters"]["kingfisher_survivors"], 1);
    assert_eq!(summary["counters"]["raw_candidates"], 2);
    assert_eq!(summary["counters"]["survivors"], 2);
    let rows = csv_rows(&out);
    assert_eq!(
        rows.len(),
        3,
        "header plus one built-in and one Kingfisher finding"
    );
    assert!(
        rows.iter()
            .any(|row| row.contains(&"config/settings.env".to_owned())),
        "the Kingfisher HEAD finding must be reported"
    );
}

#[test]
fn large_repository_builtin_mode_skips_kingfisher_head() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let stub = copy_stub(temp.path(), &read_json(&sample("normal")));
    let out = temp.path().join("run");
    let args = head_args(&repo, &stub, &out, &["--large-repo-files", "1"]);

    let output = run_cli(&args, &[]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let summary = summary(&out);
    assert_eq!(summary["counters"]["kingfisher_raw_candidates"], 0);
    assert_eq!(summary["counters"]["raw_candidates"], 1);
}

#[test]
fn large_repository_checkout_mode_still_runs_kingfisher_head() {
    let Some(repo) = require_repo("head-key-repo") else {
        return;
    };
    let temp = tempfile::tempdir().expect("temp dir");
    let stub = copy_stub(temp.path(), &read_json(&sample("normal")));
    let out = temp.path().join("run");
    let args = head_args(
        &repo,
        &stub,
        &out,
        &["--large-repo-files", "1", "--large-repo-mode", "checkout"],
    );

    let output = run_cli(&args, &[]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let summary = summary(&out);
    assert_eq!(summary["counters"]["kingfisher_raw_candidates"], 1);
    assert_eq!(summary["counters"]["raw_candidates"], 2);
}
