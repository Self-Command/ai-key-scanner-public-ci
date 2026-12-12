//! Shared helpers for the Task 6.2/6.3 differential and performance gates.
//!
//! The differential gate must compare the Rust scanner against the **frozen
//! 0.3.0 product baseline** (`e2911a8`), not against whatever happens to be
//! checked out in the sibling Python repository.  The baseline locator below
//! therefore prefers an in-place 0.3.0 checkout and otherwise materializes
//! `e2911a8:src` from that repository's Git objects into a temporary
//! directory.  This keeps the gate honest when the Python working tree has
//! moved on (it is at `bab5024`, the validation-layer baseline, in the M6
//! checkout) without ever writing to the baseline repository.
//!
//! Everything here is test-only: no scanner code changes, no new dependencies.

#![allow(dead_code)]

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The frozen 0.3.0 `report.CSV_FIELDS` tuple, in order.
pub const CSV_FIELDS: [&str; 22] = [
    "repo",
    "repo_source",
    "provider",
    "key_type",
    "status",
    "reasons",
    "raw_key",
    "fingerprint",
    "path",
    "line",
    "line_text",
    "scope",
    "blob_oid",
    "confidence",
    "match_reason",
    "is_canary",
    "validation_status",
    "validation_method",
    "quota_status",
    "quota_kind",
    "quota_raw",
    "discovery_query",
];

/// The 17 columns compared by the differential: the 22 frozen columns minus
/// the five validation columns that have their own `bab5024` baseline.
pub const DIFFERENTIAL_FIELDS: [&str; 17] = [
    "repo",
    "repo_source",
    "provider",
    "key_type",
    "status",
    "reasons",
    "raw_key",
    "fingerprint",
    "path",
    "line",
    "line_text",
    "scope",
    "blob_oid",
    "confidence",
    "match_reason",
    "is_canary",
    "discovery_query",
];

/// The four control repositories required by the differential gate.
pub const CONTROL_REPOS: [&str; 4] = [
    "head-key-repo",
    "fake-key-repo",
    "clean-repo",
    "history-key-repo",
];

/// Repository root (`<root>/ai-key-scanner-rust`), from the crate manifest.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("crate lives in <root>/crates/akc-cli")
        .to_path_buf()
}

/// A generated control repository, when the fixture generator has run.
pub fn generated_repo(name: &str) -> Option<PathBuf> {
    let path = workspace_root()
        .join("fixtures")
        .join("repos")
        .join(".generated")
        .join(name);
    path.join(".git").is_dir().then_some(path)
}

/// Fetch a fixture or print the documented skip message and return `None`.
pub fn require_repo(name: &str) -> Option<PathBuf> {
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

// ---------------------------------------------------------------------------
// Python 0.3.0 baseline
// ---------------------------------------------------------------------------

/// A runnable 0.3.0 source tree plus provenance for the test log.
pub struct Baseline {
    /// Directory to put on `PYTHONPATH` (contains `gitee_key_scan/`).
    pub src: PathBuf,
    /// Commit the sources came from.
    pub commit: String,
    /// `true` when materialized from Git into a temp directory.
    pub pinned: bool,
    _temp: Option<tempfile::TempDir>,
}

impl Baseline {
    /// One-line provenance for the differential log.
    pub fn describe(&self) -> String {
        if self.pinned {
            format!("pinned {} from git archive", self.commit)
        } else {
            format!("in-place checkout {}", self.commit)
        }
    }
}

/// Read `[project] version` from `<root>/pyproject.toml`.
fn baseline_version(root: &Path) -> Option<String> {
    let text = fs::read_to_string(root.join("pyproject.toml")).ok()?;
    text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("version")
            .and_then(|rest| rest.trim_start().strip_prefix('='))
            .map(|value| value.trim().trim_matches('"').to_owned())
    })
}

fn git_ok(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn git_stdout(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Locate a runnable 0.3.0 source tree.
///
/// Resolution order:
/// 1. `AKC_BASELINE_ROOT` if it is a 0.3.0 checkout;
/// 2. the sibling `ai-key-scanner` checkout from the workspace's parent;
/// 3. if that checkout is newer, `AKC_BASELINE_COMMIT` (default `e2911a8`)
///    extracted to a temporary directory with `git archive`.
///
/// An `Err` is always a *skip* reason (missing fixture/tool/environment), never
/// a pass.
pub fn locate_baseline() -> Result<Baseline, String> {
    let root = match env::var_os("AKC_BASELINE_ROOT") {
        Some(value) => PathBuf::from(value),
        None => workspace_root()
            .parent()
            .ok_or("workspace root has no parent directory")?
            .join("ai-key-scanner"),
    };
    if !root.join("src").join("gitee_key_scan").is_dir() {
        return Err(format!(
            "0.3.0 baseline source not found under {} (set AKC_BASELINE_ROOT)",
            root.display()
        ));
    }

    let version = baseline_version(&root);
    if version.as_deref() == Some("0.3.0") {
        let commit = git_stdout(&root, &["rev-parse", "--short", "HEAD"])
            .unwrap_or_else(|| "unknown".to_owned());
        return Ok(Baseline {
            src: root.join("src"),
            commit,
            pinned: false,
            _temp: None,
        });
    }

    let commit = env::var("AKC_BASELINE_COMMIT").unwrap_or_else(|_| "e2911a8".to_owned());
    if !git_ok(&root, &["cat-file", "-e", &format!("{commit}^{{commit}}")]) {
        return Err(format!(
            "baseline checkout {} reports version {}; frozen 0.3.0 commit {commit} \
             is not available in that Git repository (set AKC_BASELINE_ROOT to a \
             0.3.0 checkout or AKC_BASELINE_COMMIT to an available commit)",
            root.display(),
            version.unwrap_or_else(|| "unknown".to_owned())
        ));
    }
    pin_baseline(&root, &commit)
}

/// Extract `<commit>:src` with `git archive` + `tar` into a temp directory.
fn pin_baseline(root: &Path, commit: &str) -> Result<Baseline, String> {
    let temp = tempfile::tempdir().map_err(|error| format!("create temp dir: {error}"))?;
    let src = temp.path().join("src-030");
    fs::create_dir_all(&src).map_err(|error| format!("create {}: {error}", src.display()))?;
    let archive = temp.path().join("baseline-030.tar");
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["archive", "--format=tar"])
        .arg(format!("--output={}", archive.display()))
        .arg(format!("{commit}:src"))
        .output()
        .map_err(|error| format!("run git archive: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git archive {commit}:src failed: {}",
            tail(&String::from_utf8_lossy(&output.stderr), 600)
        ));
    }
    let output = Command::new("tar")
        .arg("-xf")
        .arg(&archive)
        .arg("-C")
        .arg(&src)
        .output()
        .map_err(|error| format!("extract baseline with tar: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "tar extraction failed: {}",
            tail(&String::from_utf8_lossy(&output.stderr), 600)
        ));
    }
    if !src.join("gitee_key_scan").is_dir() {
        return Err(format!(
            "git archive {commit}:src did not produce {}",
            src.join("gitee_key_scan").display()
        ));
    }
    Ok(Baseline {
        src,
        commit: commit.to_owned(),
        pinned: true,
        _temp: Some(temp),
    })
}

/// Find a Python 3 interpreter (`AKC_PYTHON`, then `python`, then `python3`).
pub fn find_python() -> Option<String> {
    if let Ok(value) = env::var("AKC_PYTHON")
        && !value.trim().is_empty()
        && Command::new(&value)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    {
        return Some(value);
    }
    for candidate in ["python", "python3"] {
        if Command::new(candidate)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
        {
            return Some(candidate.to_owned());
        }
    }
    None
}

/// A command with the 0.3.0 source on `PYTHONPATH` and bytecode writes off.
pub fn python_command(python: &str, src: &Path) -> Command {
    let mut command = Command::new(python);
    command
        .env_remove("PYTHONHOME")
        .env_remove("PYTHONPATH")
        .env("PYTHONPATH", src)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "1");
    command
}

/// Preflight the baseline interpreter: importing the CLI must work.
pub fn python_import_ok(python: &str, src: &Path) -> Result<(), String> {
    let output = python_command(python, src)
        .args(["-c", "import gitee_key_scan.cli"])
        .output()
        .map_err(|error| format!("run {python}: {error}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "python could not import the 0.3.0 CLI: {}",
            tail(&String::from_utf8_lossy(&output.stderr), 800)
        ))
    }
}

/// One `0.3.0 scan --head-only` invocation.
pub fn python_scan(python: &str, src: &Path, repo: &Path, out: &Path, work: &Path) -> Command {
    let mut command = python_command(python, src);
    command
        .arg("-m")
        .arg("gitee_key_scan")
        .arg("scan")
        .arg("--repo")
        .arg(repo)
        .arg("--out")
        .arg(out)
        .arg("--head-only")
        .arg("--max-repos")
        .arg("1")
        .arg("--work-dir")
        .arg(work);
    command
}

/// One Rust `scan --repo ... --raw` invocation (HEAD is the default mode).
pub fn rust_scan(repo: &Path, out: &Path, state_db: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_akc-cli"));
    command
        .args(["scan", "--repo"])
        .arg(repo)
        .arg("--out")
        .arg(out)
        .arg("--state-db")
        .arg(state_db)
        .arg("--max-repos")
        .arg("1")
        .arg("--raw")
        .current_dir(workspace_root())
        .env_remove("GITEE_TOKEN")
        .env("RUST_LOG", "warn");
    command
}

// ---------------------------------------------------------------------------
// CSV
// ---------------------------------------------------------------------------

/// Parse `candidates.csv` with RFC 4180 quoting, a UTF-8 BOM and CRLF/LF.
///
/// The 0.3.0 writer uses `utf-8-sig` + CRLF; the Rust writer is byte-compatible.
/// A hand-written parser keeps the test free of a new dependency and handles
/// quoted commas/newlines in `line_text`.
pub fn parse_csv_file(path: &Path) -> Result<Vec<Vec<String>>, String> {
    let bytes = fs::read(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    parse_csv(&bytes).map_err(|error| format!("parse {}: {error}", path.display()))
}

pub fn parse_csv(bytes: &[u8]) -> Result<Vec<Vec<String>>, String> {
    let text = std::str::from_utf8(bytes).map_err(|error| format!("CSV is not UTF-8: {error}"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => in_quotes = false,
                _ => field.push(ch),
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => in_quotes = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            _ => field.push(ch),
        }
    }
    if in_quotes {
        return Err("unterminated quoted field".to_owned());
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Statistical summaries
// ---------------------------------------------------------------------------

/// Neatest-rank percentile: sort, then take `ceil(p*N)-1` (0-based).
pub fn percentile(values: &[f64], p: f64) -> f64 {
    assert!(!values.is_empty(), "percentile of no values");
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

// ---------------------------------------------------------------------------
// Process measurement
// ---------------------------------------------------------------------------

/// Wall time plus a sampled peak of the *main process's* working set.
pub struct Measurement {
    pub wall: Duration,
    pub peak_rss_kb: Option<u64>,
}

/// Run a command, sampling its working set until it exits.
///
/// Only the direct child is sampled.  The scanner's `git` helpers are short
/// lived and small; the Python baseline's children are the same.  The main
/// process dominates, and the design's protocol documents the same sampling
/// caveat (`fixtures/perf/baseline.md`).
pub fn measure(mut command: Command) -> Result<Measurement, String> {
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let start = Instant::now();
    let mut child = command
        .spawn()
        .map_err(|error| format!("spawn {command:?}: {error}"))?;
    let mut peak: Option<u64> = None;
    loop {
        if let Some(kb) = working_set_kb(child.id()) {
            peak = Some(peak.map_or(kb, |previous| previous.max(kb)));
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let wall = start.elapsed();
                return if status.success() {
                    Ok(Measurement {
                        wall,
                        peak_rss_kb: peak,
                    })
                } else {
                    Err(format!("{command:?} exited with {status}"))
                };
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(error) => {
                let _ = child.kill();
                return Err(format!("wait for {command:?}: {error}"));
            }
        }
    }
}

/// Peak working set of one process in KiB, best effort.
pub fn working_set_kb(pid: u32) -> Option<u64> {
    #[cfg(windows)]
    {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let line = text.lines().find(|line| line.starts_with('"'))?;
        // Fields: image, PID, session, session#, "12,345 K".
        let field = line.trim_end().rsplit("\",\"").next()?;
        let field = field.trim_matches('"').trim_end_matches(" K").trim();
        field.replace(',', "").parse::<u64>().ok()
    }
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        status.lines().find_map(|line| {
            line.strip_prefix("VmRSS:")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|value| value.parse::<u64>().ok())
        })
    }
    #[cfg(target_os = "macos")]
    {
        let output = Command::new("ps")
            .args(["-o", "rss=", "-p", &pid.to_string()])
            .output()
            .ok()?;
        String::from_utf8_lossy(&output.stdout).trim().parse().ok()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Keep the tail of a tool's stderr for skip messages.
pub fn tail(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_owned();
    }
    let tail: String = trimmed
        .chars()
        .rev()
        .take(max)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{tail}")
}

/// Avoid printing raw fixture keys in a failure message.
pub fn masked(field: &str, value: &str) -> String {
    if field != "raw_key" && field != "line_text" {
        return value.to_owned();
    }
    if value.is_empty() {
        return String::new();
    }
    let prefix: String = value.chars().take(6).collect();
    format!("{prefix}…[{} chars masked]", value.chars().count())
}
