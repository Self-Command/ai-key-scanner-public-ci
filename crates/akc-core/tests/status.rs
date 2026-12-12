use akc_core::{HeadMode, LargeRepoMode, OutputFormat, RepoStatus, RunStatus, ScanMode};

#[test]
fn repo_status_serializes_to_the_0_3_0_strings() {
    let cases = [
        (RepoStatus::Discovered, "discovered"),
        (RepoStatus::Scanning, "scanning"),
        (RepoStatus::Done, "done"),
        (RepoStatus::Failed, "failed"),
    ];
    for (status, expected) in cases {
        assert_eq!(status.as_str(), expected);
        assert_eq!(status.to_string(), expected);
        assert_eq!(
            serde_json::to_string(&status).expect("repo status serializes"),
            format!("\"{expected}\"")
        );
        let parsed: RepoStatus =
            serde_json::from_str(&format!("\"{expected}\"")).expect("repo status parses");
        assert_eq!(parsed, status);
    }
}

#[test]
fn run_status_serializes_to_the_0_3_0_strings() {
    let cases = [
        (RunStatus::Queued, "queued"),
        (RunStatus::Running, "running"),
        (RunStatus::Stopping, "stopping"),
        (RunStatus::Completed, "completed"),
        (RunStatus::Partial, "partial"),
        (RunStatus::Failed, "failed"),
        (RunStatus::Stopped, "stopped"),
    ];
    for (status, expected) in cases {
        assert_eq!(status.as_str(), expected);
        assert_eq!(status.to_string(), expected);
        assert_eq!(
            serde_json::to_string(&status).expect("run status serializes"),
            format!("\"{expected}\"")
        );
        let parsed: RunStatus =
            serde_json::from_str(&format!("\"{expected}\"")).expect("run status parses");
        assert_eq!(parsed, status);
    }

    assert!(RunStatus::Queued.is_active());
    assert!(RunStatus::Running.is_active());
    assert!(RunStatus::Stopping.is_active());
    assert!(!RunStatus::Completed.is_active());
    assert!(RunStatus::Completed.is_terminal());
    assert!(RunStatus::Partial.is_terminal());
    assert!(RunStatus::Failed.is_terminal());
    assert!(RunStatus::Stopped.is_terminal());
    assert!(!RunStatus::Running.is_terminal());

    assert!(RepoStatus::Done.is_terminal());
    assert!(RepoStatus::Failed.is_terminal());
    assert!(!RepoStatus::Discovered.is_terminal());
    assert!(!RepoStatus::Scanning.is_terminal());
}

#[test]
fn scan_parameter_enums_serialize_to_cli_strings() {
    assert_eq!(
        serde_json::to_string(&ScanMode::FullHistory).expect("scan mode"),
        "\"full-history\""
    );
    assert_eq!(
        serde_json::to_string(&HeadMode::Api).expect("head mode"),
        "\"api\""
    );
    assert_eq!(
        serde_json::to_string(&LargeRepoMode::Checkout).expect("large repo mode"),
        "\"checkout\""
    );
    assert_eq!(
        serde_json::to_string(&OutputFormat::Markdown).expect("output format"),
        "\"md\""
    );
    assert_eq!(ScanMode::default(), ScanMode::Head);
    assert_eq!(HeadMode::default(), HeadMode::Shallow);
    assert_eq!(LargeRepoMode::default(), LargeRepoMode::Builtin);
    assert_eq!(OutputFormat::default(), OutputFormat::All);
}
