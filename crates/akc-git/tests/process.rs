//! Process control: clear errors when git is missing, timeouts that kill the
//! process tree, and the ordinary success/failure paths of [`Git::run`].

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use akc_git::{CacheTier, CloneOptions, Git, GitCache, GitError};
use common::TempRepo;

const MISSING_PROGRAM: &str = "akc-git-does-not-exist";

#[test]
fn missing_git_is_reported_with_an_actionable_message() {
    let git = Git::with_program(MISSING_PROGRAM);
    let error = git
        .run(None, &["--version"])
        .expect_err("a missing executable must fail");
    match &error {
        GitError::GitMissing { program, .. } => {
            assert!(program.to_string_lossy().contains(MISSING_PROGRAM));
        }
        other => panic!("expected GitMissing, got {other:?}"),
    }
    let rendered = error.to_string();
    assert!(rendered.contains("install git"), "{rendered}");
    assert!(rendered.contains("PATH"), "{rendered}");
}

#[test]
fn the_cache_surfaces_a_missing_git_executable() {
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::with_git(
        cache_root.path().join("cache"),
        Git::with_program(MISSING_PROGRAM),
    );
    let error = cache
        .ensure(
            CacheTier::Head,
            "file:///nonexistent/repository",
            &CloneOptions::default(),
        )
        .expect_err("a missing executable must fail");
    assert!(matches!(error, GitError::GitMissing { .. }), "{error:?}");
}

#[test]
fn runs_a_command_and_captures_its_output() {
    let repo = TempRepo::new();
    repo.write("a.txt", "one");
    repo.commit("one");

    let output = Git::new()
        .run(Some(repo.path()), &["rev-parse", "--is-bare-repository"])
        .expect("run git");
    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "false");
}

#[test]
fn failed_commands_expose_the_stderr_tail() {
    let dir = tempfile::tempdir().expect("temp dir");
    let error = Git::new()
        .run(Some(dir.path()), &["rev-parse", "HEAD"])
        .expect_err("not a repository");
    match error {
        GitError::Command { status, stderr, .. } => {
            assert!(status.is_some(), "the exit status must be reported");
            assert!(!stderr.is_empty(), "the stderr tail must be reported");
        }
        other => panic!("expected a Command error, got {other:?}"),
    }
}

/// Whether a pid is still visible to the OS.
fn process_exists(pid: u32) -> bool {
    if cfg!(windows) {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("run tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&pid.to_string())
    } else {
        // `kill -0` still succeeds for a zombie. A terminated grandchild can
        // remain visible briefly until init reaps it, so treat a `/proc` entry
        // in state `Z` as gone.
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            if stat
                .split_whitespace()
                .nth(2)
                .is_some_and(|state| state == "Z")
            {
                return false;
            }
        }
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

/// Poll until `pid` disappears; process teardown on Windows is synchronous but
/// debuggers and antivirus can delay it briefly.
fn wait_until_gone(pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn a_timed_out_command_is_killed_and_reported() {
    // Both branches use a real, always-present executable that sleeps; no fake
    // git binary or skipped platform is needed.
    if cfg!(windows) {
        let git = Git::with_program("cmd.exe").with_timeout(Duration::from_millis(500));
        let started = Instant::now();
        let error = git
            .run(None, &["/C", "ping -n 30 127.0.0.1"])
            .expect_err("the command must time out");
        let elapsed = started.elapsed();
        let pid = match error {
            GitError::Timeout { pid, timeout, .. } => {
                assert_eq!(timeout, Duration::from_millis(500));
                pid
            }
            other => panic!("expected Timeout, got {other:?}"),
        };
        assert!(
            elapsed < Duration::from_secs(10),
            "the timeout path waited {elapsed:?}"
        );
        assert!(
            wait_until_gone(pid),
            "the timed-out process {pid} is still running"
        );
    } else {
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("child.pid");
        let script = dir.path().join("fake-git.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\necho $! > {}\nwait\n",
                pid_file.display()
            ),
        )
        .expect("write fake git");
        make_executable(&script);

        let git = Git::with_program(&script).with_timeout(Duration::from_millis(500));
        let started = Instant::now();
        let error = git.run(None, &[]).expect_err("the command must time out");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(10),
            "the timeout path waited {elapsed:?}"
        );
        assert!(matches!(error, GitError::Timeout { .. }), "{error:?}");
        let child = wait_for_pid(&pid_file);
        assert!(
            wait_until_gone(child),
            "the grandchild process {child} survived the timeout"
        );
    }
}

fn wait_for_pid(path: &Path) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let parsed = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok());
        if let Some(pid) = parsed {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("the fake git never wrote {}", path.display());
}

#[cfg(unix)]
fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mut permissions = std::fs::metadata(path)
        .expect("stat fake git")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).expect("chmod fake git");
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) {}
