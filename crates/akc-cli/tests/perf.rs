//! Performance baseline for the Rust HEAD scanner (Task 6.3).
//!
//! This is a measurement harness, not a correctness test: it is `#[ignore]`d so
//! the regular `cargo test` suite stays fast.  Run it with a release build:
//!
//! ```text
//! cargo test --release -p akc-cli --test perf -- --ignored --nocapture
//! ```
//!
//! It scans every generated control repository three times with the Rust CLI,
//! records wall time (P50/P95 via nearest rank), the sampled peak working set of
//! the main process and the candidate counts.  When the frozen 0.3.0 baseline
//! is runnable it performs the same three runs with the Python CLI for a
//! same-repository comparison.
//!
//! Set `AKC_PERF_LARGE_REPO` to a generated 2000-file / ~100 MiB repository
//! (`fixtures/perf/large-repo.md`) to add the large sample required by the
//! SPEC 12 head budget.  Without it the large row is reported as skipped.
//!
//! The 3-iteration P95 is the nearest-rank maximum (`ceil(0.95*3)-1 = 2`);
//! that is what [`common::percentile`] implements.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

const ITERATIONS: usize = 3;

#[test]
#[ignore = "performance baseline; run with --release --ignored --nocapture"]
fn perf_head_scan_baseline() {
    let repos: Vec<(&str, PathBuf)> = common::CONTROL_REPOS
        .iter()
        .filter_map(|name| common::require_repo(name).map(|path| (*name, path)))
        .collect();
    if repos.is_empty() {
        eprintln!(
            "SKIP: no generated control repository is available; run \
             fixtures/repos/scripts/generate.ps1 (or generate.sh)"
        );
        return;
    }

    let temp = tempfile::tempdir().expect("perf temp dir");
    println!(
        "perf: n={ITERATIONS}; host={}; profile release recommended; \
         RSS = sampled peak working set of the main process",
        std::env::consts::OS
    );

    for (name, repo) in &repos {
        measure_scenario(&temp, name, repo, "control");
    }

    match std::env::var_os("AKC_PERF_LARGE_REPO") {
        Some(path) => {
            let path = PathBuf::from(path);
            if path.join(".git").is_dir() {
                measure_scenario(&temp, "large-2000-files", &path, "large");
            } else {
                println!(
                    "perf: large sample skipped — AKC_PERF_LARGE_REPO={} is not a git repository",
                    path.display()
                );
            }
        }
        None => println!(
            "perf: large sample skipped — set AKC_PERF_LARGE_REPO to the \
             fixtures/perf/large-repo.md tree"
        ),
    }

    println!("perf: done");
}

fn measure_scenario(temp: &tempfile::TempDir, name: &str, repo: &Path, kind: &str) {
    let rust = measure_rust(temp, name, repo);
    report("rust", kind, name, &rust);

    match python_baseline() {
        Ok((python, baseline)) => {
            let python = measure_python(temp, name, repo, &python, &baseline.src);
            report("0.3.0", kind, name, &python);
        }
        Err(reason) => println!("perf: 0.3.0 comparison for {name} skipped — {reason}"),
    }

    if kind == "large"
        && let Some(p50) = rust.p50_ms
        && (p50 > 2_500.0 || rust.p95_ms.unwrap_or(f64::INFINITY) > 6_000.0)
    {
        println!(
            "perf: WARNING {name} misses SPEC 12 head budget \
             (P50 <= 2.5 s, P95 <= 6 s)"
        );
    }
}

struct ScenarioMeasurement {
    wall_ms: Vec<f64>,
    rss_kb: Option<u64>,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    raw: Option<u64>,
    survivors: Option<u64>,
}

fn measure_rust(temp: &tempfile::TempDir, name: &str, repo: &Path) -> ScenarioMeasurement {
    let mut wall_ms = Vec::with_capacity(ITERATIONS);
    let mut rss_kb: Option<u64> = None;
    for iteration in 0..ITERATIONS {
        let out = temp.path().join(format!("rust-{name}-{iteration}"));
        let db = temp.path().join(format!("rust-{name}-{iteration}.db"));
        let measurement = common::measure(common::rust_scan(repo, &out, &db))
            .unwrap_or_else(|error| panic!("rust scan {name} iteration {iteration}: {error}"));
        wall_ms.push(measurement.wall.as_secs_f64() * 1000.0);
        rss_kb = max_option(rss_kb, measurement.peak_rss_kb);
    }
    let last_out = temp.path().join(format!("rust-{name}-{}", ITERATIONS - 1));
    let (raw, survivors) = rust_counts(&last_out).unwrap_or((None, None));
    ScenarioMeasurement {
        p50_ms: Some(common::percentile(&wall_ms, 0.50)),
        p95_ms: Some(common::percentile(&wall_ms, 0.95)),
        wall_ms,
        rss_kb,
        raw,
        survivors,
    }
}

fn measure_python(
    temp: &tempfile::TempDir,
    name: &str,
    repo: &Path,
    python: &str,
    src: &Path,
) -> ScenarioMeasurement {
    let mut wall_ms = Vec::with_capacity(ITERATIONS);
    let mut rss_kb: Option<u64> = None;
    for iteration in 0..ITERATIONS {
        let out = temp.path().join(format!("py-{name}-{iteration}"));
        let work = temp.path().join(format!("py-work-{name}-{iteration}"));
        let measurement = common::measure(common::python_scan(python, src, repo, &out, &work))
            .unwrap_or_else(|error| panic!("0.3.0 scan {name} iteration {iteration}: {error}"));
        wall_ms.push(measurement.wall.as_secs_f64() * 1000.0);
        rss_kb = max_option(rss_kb, measurement.peak_rss_kb);
    }
    let last_out = temp.path().join(format!("py-{name}-{}", ITERATIONS - 1));
    let (raw, survivors) = python_counts(&last_out).unwrap_or((None, None));
    ScenarioMeasurement {
        p50_ms: Some(common::percentile(&wall_ms, 0.50)),
        p95_ms: Some(common::percentile(&wall_ms, 0.95)),
        wall_ms,
        rss_kb,
        raw,
        survivors,
    }
}

fn report(scanner: &str, kind: &str, name: &str, measurement: &ScenarioMeasurement) {
    let walls = measurement
        .wall_ms
        .iter()
        .map(|value| format!("{value:.1}"))
        .collect::<Vec<_>>()
        .join(",");
    println!(
        "perf: corpus={kind} repo={name} scanner={scanner} n={} wall_ms=[{walls}] \
         p50_ms={} p95_ms={} rss_peak_kb={} raw={} survivors={}",
        measurement.wall_ms.len(),
        option_f64(measurement.p50_ms),
        option_f64(measurement.p95_ms),
        option_u64(measurement.rss_kb),
        option_u64(measurement.raw),
        option_u64(measurement.survivors)
    );
}

/// Resolve the pinned 0.3.0 sources once per scenario.
///
/// The [`common::Baseline`] owns the temporary extraction, so it must stay
/// alive until the measurements finish.
fn python_baseline() -> Result<(String, common::Baseline), String> {
    let python = common::find_python()
        .ok_or_else(|| "no Python interpreter found (set AKC_PYTHON)".to_owned())?;
    let baseline = common::locate_baseline()?;
    common::python_import_ok(&python, &baseline.src)
        .map_err(|reason| format!("0.3.0 CLI not runnable: {reason}"))?;
    Ok((python, baseline))
}

fn rust_counts(out: &Path) -> Option<(Option<u64>, Option<u64>)> {
    let summary = read_json(&out.join("summary.json"))?;
    Some((
        summary["counters"]["raw_candidates"].as_u64(),
        summary["counters"]["survivors"].as_u64(),
    ))
}

fn python_counts(out: &Path) -> Option<(Option<u64>, Option<u64>)> {
    let report = read_json(&out.join("report.json"))?;
    Some((
        report["summary"]["raw_candidates"].as_u64(),
        report["summary"]["survivors"].as_u64(),
    ))
}

fn read_json(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn max_option(current: Option<u64>, next: Option<u64>) -> Option<u64> {
    match (current, next) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    }
}

fn option_f64(value: Option<f64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |value| format!("{value:.1}"))
}

fn option_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |value| value.to_string())
}
