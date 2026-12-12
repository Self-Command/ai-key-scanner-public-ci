//! Black-box tests for the `akc-cli` command skeleton.
//!
//! The tests drive the real binary so that clap's exit-code contract
//! (0 success, 2 usage error, 3 unavailable) is exercised end to end without
//! touching the network, git or Kingfisher.

use std::process::{Command, Output};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_akc-cli"))
        .args(args)
        .env_remove("DATABASE_URL")
        .output()
        .expect("failed to execute akc-cli")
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
        .expect("akc-cli was terminated by a signal instead of exiting")
}

const SUBCOMMANDS: [&str; 9] = [
    "scan",
    "discover",
    "pipeline",
    "providers",
    "validate",
    "canary",
    "help",
    "serve",
    "migrate",
];

#[test]
fn top_level_help_lists_all_nine_subcommands() {
    let output = run(&["--help"]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let help = stdout(&output);
    for command in SUBCOMMANDS {
        assert!(
            help.contains(command),
            "top-level help must list `{command}`:\n{help}"
        );
    }
}

#[test]
fn every_subcommand_accepts_help() {
    for command in SUBCOMMANDS {
        let output = run(&[command, "--help"]);
        assert_eq!(
            exit_code(&output),
            0,
            "`{command} --help` failed: {}",
            stderr(&output)
        );
        assert!(
            !stdout(&output).is_empty(),
            "`{command} --help` printed no help text"
        );
    }
}

#[test]
fn no_arguments_is_a_usage_error() {
    let output = run(&[]);
    assert_eq!(exit_code(&output), 2);
}

#[test]
fn unknown_flag_and_unknown_subcommand_are_usage_errors() {
    let output = run(&["pipeline", "--definitely-not-a-real-flag"]);
    assert_eq!(exit_code(&output), 2);
    assert!(!stderr(&output).is_empty());

    let output = run(&["definitely-not-a-subcommand"]);
    assert_eq!(exit_code(&output), 2);
}

#[test]
fn masked_and_raw_are_mutually_exclusive() {
    for command in ["pipeline", "scan", "discover", "canary"] {
        let output = run(&[command, "--masked", "--raw"]);
        assert_eq!(
            exit_code(&output),
            2,
            "`{command} --masked --raw` must be a usage error"
        );
    }
}

#[test]
fn providers_prints_the_frozen_72_rules() {
    let output = run(&["providers"]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let text = stdout(&output);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        lines.len(),
        72,
        "expected 72 rule lines, got {}",
        lines.len()
    );
    assert!(lines[0].contains("openai"));
    assert!(lines[0].contains("project_key"));
    assert!(lines[0].contains("sk-(?:proj|svcacct|admin)"));

    let numbered: Vec<&str> = lines
        .iter()
        .map(|line| line.split_whitespace().next().unwrap_or_default())
        .collect();
    assert_eq!(numbered.first().copied(), Some("1"));
    assert_eq!(numbered.last().copied(), Some("72"));
}

#[test]
fn providers_json_lists_the_full_rule_shape() {
    let output = run(&["providers", "--json"]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let value: serde_json::Value =
        serde_json::from_str(&stdout(&output)).expect("providers --json must emit JSON");
    let rules = value
        .as_array()
        .expect("providers --json must emit an array");
    assert_eq!(rules.len(), 72);
    for rule in rules {
        for field in ["provider", "key_type", "pattern", "confidence", "source"] {
            assert!(
                rule.get(field).is_some(),
                "rule is missing the `{field}` field: {rule}"
            );
        }
    }
}

#[test]
fn providers_supports_paging() {
    let output = run(&["providers", "--page", "2", "--page-size", "10"]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let text = stdout(&output);
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(lines.len(), 10);
    assert_eq!(lines[0].split_whitespace().next(), Some("11"));
    assert_eq!(lines[9].split_whitespace().next(), Some("20"));

    let output = run(&["providers", "--page", "9", "--page-size", "10"]);
    assert_eq!(exit_code(&output), 2);
    assert!(stderr(&output).contains("past the last page"));
}

#[test]
fn fast_preset_arguments_parse() {
    // Values mirror the panel's "fast" preset: API HEAD scan, 24h window.
    // A zero repository budget is rejected after clap parsing and before any
    // network request, so this remains a deterministic parser test.
    let output = run(&[
        "pipeline",
        "--scan-mode",
        "head",
        "--head-mode",
        "api",
        "--max-repos",
        "0",
        "--since-days",
        "1",
        "--created-after",
        "2026-12-05T00:00:00Z",
        "--created-before",
        "2026-12-06T00:00:00Z",
        "--max-files",
        "12000",
        "--max-file-bytes",
        "1048576",
        "--large-repo-mode",
        "builtin",
        "--head-workers",
        "16",
        "--history-workers",
        "2",
        "--fetch-workers",
        "12",
        "--keyword-only",
    ]);
    assert_eq!(
        exit_code(&output),
        2,
        "fast preset must parse; stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("max-repos must be >= 1"));
}

#[test]
fn deep_preset_arguments_parse() {
    // Values mirror the panel's "deep" preset: full history, 30 days.
    // M3 wires full-history, so the run now fails at its first preflight step:
    // the default Kingfisher path does not exist in this checkout.
    let output = run(&[
        "pipeline",
        "--scan-mode",
        "full-history",
        "--head-mode",
        "shallow",
        "--max-repos",
        "100",
        "--since-days",
        "30",
        "--created-after",
        "2026-11-06T00:00:00Z",
        "--created-before",
        "2026-12-06T00:00:00Z",
        "--history-pages",
        "10",
        "--kingfisher-jobs",
        "8",
        "--kingfisher-timeout",
        "300",
        "--history-workers",
        "4",
    ]);
    assert_eq!(
        exit_code(&output),
        1,
        "deep preset must parse; stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("KINGFISHER_MISSING"));
}

#[test]
fn scan_requires_repositories_and_reports_a_missing_repos_file() {
    let output = run(&["scan"]);
    assert_eq!(exit_code(&output), 2);
    assert!(stderr(&output).contains("provide --repo or --repos-file"));

    let output = run(&["scan", "--repos-file", "definitely-missing-repos.txt"]);
    assert_eq!(
        exit_code(&output),
        1,
        "a missing --repos-file is a runtime error; stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("definitely-missing-repos.txt"));
}

#[test]
fn pipeline_does_not_accept_repo() {
    // The design deletes pipeline-level --repo; explicit repos belong to `scan`.
    let output = run(&["pipeline", "--repo", "oschina/git-osc"]);
    assert_eq!(exit_code(&output), 2);
}

#[test]
fn retained_0_3_0_aliases_parse() {
    // Aliases parse; the run stops at the Kingfisher preflight because the
    // default binary is absent from this checkout.
    let output = run(&[
        "pipeline",
        "--scan-mode",
        "full-history",
        "--history-since",
        "48",
        "--max-history-commits",
        "10",
        "--ref",
        "main",
        "--no-binary",
        "--no-extract-archives",
    ]);
    assert_eq!(
        exit_code(&output),
        1,
        "0.3.0 aliases must parse; stderr: {}",
        stderr(&output)
    );
    assert!(stderr(&output).contains("KINGFISHER_MISSING"));
}

#[test]
fn serve_and_migrate_parse_then_exit_three() {
    let output = run(&["serve"]);
    assert_eq!(exit_code(&output), 3);
    assert!(stderr(&output).contains("not implemented: serve"));

    let output = run(&[
        "serve",
        "--host",
        "0.0.0.0",
        "--port",
        "9000",
        "--auto-migrate",
    ]);
    assert_eq!(exit_code(&output), 3);
    assert!(stderr(&output).contains("bind=0.0.0.0:9000"));

    let output = run(&["migrate"]);
    assert_eq!(exit_code(&output), 3);
    assert!(stderr(&output).contains("not implemented: migrate"));

    let url = "postgres://scanner:scanner@localhost:5432/panel";
    let output = run(&["migrate", "--database-url", url]);
    assert_eq!(exit_code(&output), 3);
    assert!(
        !stderr(&output).contains(url),
        "the database URL must never be echoed"
    );
}

#[test]
fn validate_checks_provider_override_syntax() {
    let output = run(&[
        "validate",
        "--input",
        "findings.csv",
        "--output",
        "validation.csv",
        "--provider-endpoint",
        "openai=https://api.openai.com/v1",
        "--provider-header",
        "openai.X-Test=1",
        "--timeout",
        "5",
        "--concurrency",
        "3",
    ]);
    assert_eq!(
        exit_code(&output),
        3,
        "valid overrides must parse; stderr: {}",
        stderr(&output)
    );

    for bad in [
        vec![
            "validate",
            "--input",
            "in.csv",
            "--output",
            "out.csv",
            "--provider-endpoint",
            "no-equals",
        ],
        vec![
            "validate",
            "--input",
            "in.csv",
            "--output",
            "out.csv",
            "--provider-header",
            "openai=value",
        ],
        vec![
            "validate",
            "--input",
            "in.csv",
            "--output",
            "out.csv",
            "--timeout",
            "0",
        ],
        vec![
            "validate",
            "--input",
            "in.csv",
            "--output",
            "out.csv",
            "--concurrency",
            "0",
        ],
        vec!["validate", "--output", "out.csv"],
    ] {
        let output = run(&bad);
        assert_eq!(
            exit_code(&output),
            2,
            "expected a usage error for {bad:?}; stderr: {}",
            stderr(&output)
        );
    }
}

#[test]
fn help_prints_the_production_guide_with_security_warning() {
    let output = run(&["help"]);
    assert_eq!(exit_code(&output), 0, "stderr: {}", stderr(&output));
    let text = stdout(&output);
    for needle in [
        "COMMANDS",
        "SCAN MODES",
        "KEYWORD DISCOVERY",
        "HEAD SCANNING AND FILTERS",
        "KINGFISHER AND FULL HISTORY",
        "VALIDATION",
        "OUTPUT AND RUN CONTROL",
        "SECURITY WARNING",
        "--masked",
        "--raw",
        "--history-pages",
    ] {
        assert!(text.contains(needle), "help must mention `{needle}`");
    }

    let output = run(&["help", "--all"]);
    assert_eq!(exit_code(&output), 0);
    assert!(stdout(&output).contains("SECURITY WARNING"));
}

#[test]
fn help_topics_are_filtered_and_unknown_topics_are_usage_errors() {
    let output = run(&["help", "modes"]);
    assert_eq!(exit_code(&output), 0);
    let text = stdout(&output);
    assert!(text.contains("--scan-mode"));
    assert!(!text.contains("SECURITY WARNING"));

    let output = run(&["help", "history"]);
    assert_eq!(exit_code(&output), 0);
    assert!(stdout(&output).contains("KINGFISHER AND FULL HISTORY"));

    let output = run(&["help", "pipeline"]);
    assert_eq!(exit_code(&output), 0);
    assert!(stdout(&output).contains("PIPELINE"));

    let output = run(&["help", "keyword"]);
    assert_eq!(exit_code(&output), 0);
    assert!(stdout(&output).contains("KEYWORD DISCOVERY"));

    let output = run(&["help", "filters"]);
    assert_eq!(exit_code(&output), 0);
    assert!(stdout(&output).contains("HEAD SCANNING AND FILTERS"));

    let output = run(&["help", "bogus-topic"]);
    assert_eq!(exit_code(&output), 2);
}
