//! Differential gate: Rust HEAD candidates vs the frozen 0.3.0 baseline.
//!
//! Task 6.2 / DESIGN.md 12.1: for the four generated control repositories
//! (`head-key-repo`, `fake-key-repo`, `clean-repo`, `history-key-repo`, HEAD
//! mode) run 0.3.0 and the Rust CLI, parse `candidates.csv` and compare the 17
//! non-validation columns value by value after sorting rows.  The five
//! validation columns (`validation_status`, `validation_method`, `quota_status`,
//! `quota_kind`, `quota_raw`) are exempt because they have their own `bab5024`
//! baseline.
//!
//! The same run also compares the aggregate counters (`report.json` `summary`
//! against `summary.json` `counters`), because DESIGN.md 12.1 says candidates,
//! statistics **and** reports must match.
//!
//! # Baseline pinning
//!
//! The sibling Python checkout is at `bab5024` (the validation-layer baseline)
//! in the M6 tree, i.e. not 0.3.0.  [`common::locate_baseline`] therefore uses
//! the working tree only when its `pyproject.toml` says `0.3.0`; otherwise it
//! extracts the frozen `e2911a8:src` from that repository's Git objects into a
//! temporary directory with `git archive` + `tar`.  Nothing is written to the
//! baseline checkout.
//!
//! # Local-path repository identity
//!
//! 0.3.0 names a local `--repo` by its directory basename (`head-key-repo`);
//! the Rust manual-repo normalizer deliberately uses `local/<basename>` so a
//! local scan cannot collide with a Gitee `owner/repo`.  The `repo` column is
//! therefore compared after stripping the `local/` prefix.  That is the only
//! accepted translation; the other 16 columns and every other value are
//! compared byte for byte.
//!
//! # Skipping
//!
//! If the generated fixtures, Python, PyYAML or the 0.3.0 sources are missing
//! the test prints a `SKIP:` line and returns.  It never reports a pass for an
//! environment it could not exercise.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

const MAX_DIFFS: usize = 100;

/// The 0.3.0 `report.json` summary counters compared against the Rust
/// `summary.json` `counters` object.
const SUMMARY_FIELDS: [&str; 20] = [
    "repos_scanned",
    "blobs_scanned",
    "blobs_skipped",
    "raw_candidates",
    "obvious_fake_dropped",
    "low_confidence_dropped",
    "kingfisher_raw_candidates",
    "kingfisher_survivors",
    "survivors",
    "unique_survivors",
    "findings",
    "repos_with_survivors",
    "survivor_rate",
    "repo_hit_rate",
    "canary_expected",
    "canary_found",
    "canary_recall",
    "by_provider",
    "by_scope",
    "drop_reasons",
];

#[test]
fn differential_head_candidates_match_python_030() {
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

    let Some(python) = common::find_python() else {
        eprintln!(
            "SKIP: no Python interpreter found; install Python 3.12 with PyYAML \
             or point AKC_PYTHON at one"
        );
        return;
    };
    let baseline = match common::locate_baseline() {
        Ok(baseline) => baseline,
        Err(reason) => {
            eprintln!("SKIP: {reason}");
            return;
        }
    };
    if let Err(reason) = common::python_import_ok(&python, &baseline.src) {
        eprintln!("SKIP: {reason}");
        return;
    }
    eprintln!(
        "differential: 0.3.0 baseline {}; interpreter `{python}`",
        baseline.describe()
    );

    let temp = tempfile::tempdir().expect("differential temp dir");
    let mut diffs: Vec<String> = Vec::new();
    let mut compared_rows = 0usize;
    let mut compared_repos = 0usize;

    for (name, repo) in &repos {
        let py_out = temp.path().join(format!("py-{name}"));
        let py_work = temp.path().join(format!("py-work-{name}"));
        let output = common::python_scan(&python, &baseline.src, repo, &py_out, &py_work)
            .output()
            .expect("execute 0.3.0 scan");
        if !output.status.success() {
            eprintln!(
                "SKIP: 0.3.0 scan failed for {name} (exit {:?}): {}",
                output.status.code(),
                common::tail(&String::from_utf8_lossy(&output.stderr), 1200)
            );
            return;
        }

        let rust_out = temp.path().join(format!("rust-{name}"));
        let state_db = temp.path().join(format!("state-{name}.db"));
        let output = common::rust_scan(repo, &rust_out, &state_db)
            .output()
            .expect("execute akc-cli scan");
        assert!(
            output.status.success(),
            "Rust scan failed for {name} (exit {:?}):\n{}",
            output.status.code(),
            common::tail(&String::from_utf8_lossy(&output.stderr), 2000)
        );

        let py_csv = py_out.join("candidates.csv");
        let rust_csv = rust_out.join("candidates.csv");
        if !py_csv.is_file() {
            eprintln!(
                "SKIP: 0.3.0 wrote no candidates.csv for {name} at {}",
                py_csv.display()
            );
            return;
        }
        assert!(
            rust_csv.is_file(),
            "Rust scan wrote no candidates.csv for {name} at {}",
            rust_csv.display()
        );

        let py_rows = match comparable_rows(&py_csv) {
            Ok(rows) => rows,
            Err(reason) => {
                eprintln!("SKIP: {reason}");
                return;
            }
        };
        let rust_rows = match comparable_rows(&rust_csv) {
            Ok(rows) => rows,
            Err(reason) => panic!("Rust candidates.csv is not the frozen shape: {reason}"),
        };

        compared_rows += py_rows.len();
        compared_repos += 1;
        compare_candidates(name, &py_rows, &rust_rows, &mut diffs);

        let py_report = read_json(&py_out.join("report.json"));
        let rust_summary = read_json(&rust_out.join("summary.json"));
        match (py_report, rust_summary) {
            (Ok(py_report), Ok(rust_summary)) => {
                compare_summary(name, &py_report, &rust_summary, &mut diffs);
            }
            (py_report, rust_summary) => {
                push_diff(
                    &mut diffs,
                    format!(
                        "{name}: summary artifacts unreadable: 0.3.0 report.json={}, \
                         rust summary.json={}",
                        py_report.err().unwrap_or_default(),
                        rust_summary.err().unwrap_or_default()
                    ),
                );
            }
        }

        eprintln!(
            "differential[{name}]: 0.3.0={} rows, rust={} rows (17 columns, sorted)",
            py_rows.len(),
            rust_rows.len()
        );
    }

    assert!(
        diffs.is_empty(),
        "differential vs 0.3.0 found {} difference(s) across {} repositories \
         ({} candidate rows compared on 17 columns plus {} summary counters):\n{}",
        diffs.len(),
        compared_repos,
        compared_rows,
        SUMMARY_FIELDS.len(),
        diffs.join("\n")
    );
    eprintln!(
        "differential: OK — {} candidate rows across {} repositories matched the \
         0.3.0 baseline on all 17 columns; {} summary counters matched",
        compared_rows,
        compared_repos,
        SUMMARY_FIELDS.len()
    );
}

/// Read a `candidates.csv` and project it onto the 17 differential columns.
fn comparable_rows(path: &Path) -> Result<Vec<Vec<String>>, String> {
    let rows = common::parse_csv_file(path)?;
    let header = rows
        .first()
        .ok_or_else(|| format!("{} is empty", path.display()))?;
    let header_matches = header.len() == common::CSV_FIELDS.len()
        && header
            .iter()
            .zip(common::CSV_FIELDS)
            .all(|(actual, expected)| actual.as_str() == expected);
    if !header_matches {
        return Err(format!(
            "{} header is not the frozen 0.3.0 22-column header ({} columns: {:?}); \
             the differential only accepts the 0.3.0 baseline (e2911a8)",
            path.display(),
            header.len(),
            header
        ));
    }

    let indexes: Vec<usize> = common::DIFFERENTIAL_FIELDS
        .iter()
        .map(|field| {
            header
                .iter()
                .position(|column| column == field)
                .unwrap_or_else(|| panic!("frozen column `{field}` is missing from the header"))
        })
        .collect();

    let mut comparable = Vec::with_capacity(rows.len().saturating_sub(1));
    for (line, row) in rows.iter().enumerate().skip(1) {
        if row.len() != header.len() {
            return Err(format!(
                "{} data line {} has {} fields, expected {}",
                path.display(),
                line + 1,
                row.len(),
                header.len()
            ));
        }
        let mut values: Vec<String> = indexes.iter().map(|&index| row[index].clone()).collect();
        // See the module docs: `local/<dir>` is the Rust manual-repo identity;
        // 0.3.0 used the directory basename.  Nothing else is rewritten.
        if let Some(stripped) = values[0].strip_prefix("local/").map(str::to_owned) {
            values[0] = stripped;
        }
        comparable.push(values);
    }
    comparable.sort();
    Ok(comparable)
}

fn compare_candidates(
    repo: &str,
    expected: &[Vec<String>],
    actual: &[Vec<String>],
    diffs: &mut Vec<String>,
) {
    if expected.len() != actual.len() {
        push_diff(
            diffs,
            format!(
                "{repo}: candidate row count differs: 0.3.0={} rust={} (after sorting)",
                expected.len(),
                actual.len()
            ),
        );
    }
    for (index, (expected_row, actual_row)) in expected.iter().zip(actual.iter()).enumerate() {
        for (column, field) in common::DIFFERENTIAL_FIELDS.iter().enumerate() {
            if expected_row[column] != actual_row[column] {
                push_diff(
                    diffs,
                    format!(
                        "{repo}: row {index} column `{field}`: 0.3.0={:?} rust={:?}",
                        common::masked(field, &expected_row[column]),
                        common::masked(field, &actual_row[column])
                    ),
                );
            }
        }
    }
}

fn compare_summary(repo: &str, py_report: &Value, rust_summary: &Value, diffs: &mut Vec<String>) {
    let expected = &py_report["summary"];
    let actual = &rust_summary["counters"];
    for field in SUMMARY_FIELDS {
        let py_value = expected.get(field);
        let rust_value = actual.get(field);
        if py_value != rust_value {
            push_diff(
                diffs,
                format!(
                    "{repo}: summary `{field}`: 0.3.0={} rust={}",
                    render(py_value),
                    render(rust_value)
                ),
            );
        }
    }
}

fn render(value: Option<&Value>) -> String {
    value
        .map(ToString::to_string)
        .unwrap_or_else(|| "<missing>".to_owned())
}

fn push_diff(diffs: &mut Vec<String>, message: String) {
    if diffs.len() < MAX_DIFFS {
        diffs.push(message);
    } else if diffs.len() == MAX_DIFFS {
        diffs.push(format!(
            "… additional differences omitted (limit {MAX_DIFFS})"
        ));
    }
}

fn read_json(path: &Path) -> Result<Value, String> {
    let text =
        fs::read_to_string(path).map_err(|error| format!("read {}: {error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("parse {}: {error}", path.display()))
}
