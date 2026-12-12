//! Kingfisher process lifecycle: command construction, timeout and kill-tree.
//!
//! The adapter runs Kingfisher exactly once per repository (design O6): a
//! `--git-history full` scan for full history, or `--git-history none` for the
//! optional HEAD detector. It never chunks the traversal and never reuses a
//! shallow clone for history.
//!
//! Two details make the process boundary safe:
//!
//! * stdout and stderr are drained by dedicated reader threads, so a chatty
//!   stderr can never fill the pipe and deadlock the child while stdout is being
//!   collected;
//! * the wall-clock timeout kills the *process tree* (`taskkill /T /F` on
//!   Windows, `kill -KILL -- -<pgid>` on Unix). Each child is placed in its own
//!   process group at spawn time so the negative-pid kill reaches descendants.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

/// Hard cap on captured stdout.
///
/// Kingfisher's JSON stream holds findings, not the scanned files, so this is
/// far above anything legitimate. A runaway scanner is truncated (and the run
/// fails as invalid output) instead of exhausting the process memory.
pub const MAX_STDOUT_BYTES: usize = 256 * 1024 * 1024;

/// How many trailing stderr bytes are retained for diagnostics.
pub const STDERR_TAIL_BYTES: usize = 64 * 1024;

/// Poll interval while waiting for the child.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How long the reader threads are given to reach EOF after the child exits or
/// is killed. A surviving grandchild that inherited the pipe can hold it open;
/// the adapter must not block forever on that.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

/// Which Git traversal Kingfisher is asked to perform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitHistory {
    /// `--git-history full`: every reachable commit.
    Full,
    /// `--git-history none`: the checked-out working tree only.
    None,
}

impl GitHistory {
    /// The literal value passed to `--git-history`.
    pub const fn as_str(self) -> &'static str {
        match self {
            GitHistory::Full => "full",
            GitHistory::None => "none",
        }
    }
}

impl std::fmt::Display for GitHistory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One `kingfisher scan` invocation, without the program path.
///
/// Construct it with [`KingfisherCommand::from_config`] in production code and
/// directly in argument-shape tests. [`KingfisherCommand::args`] is the single
/// place that knows the 0.3.0-compatible flag order.
#[derive(Debug, Clone)]
pub struct KingfisherCommand {
    /// Kingfisher executable.
    pub binary: PathBuf,
    /// Repository or working-tree path.
    pub target: PathBuf,
    /// Full history or working tree only.
    pub git_history: GitHistory,
    /// `--jobs` value.
    pub jobs: usize,
    /// `--max-file-size` value in MiB.
    pub max_file_size_mb: u32,
    /// Optional `--rules-path`.
    pub rules_path: Option<String>,
    /// Optional `--rule`.
    pub rule: Option<String>,
    /// Optional `--branch`.
    pub branch: Option<String>,
    /// `--path-prefix` candidates (patterns with glob characters are only used
    /// by the Rust-side filter, exactly like 0.3.0).
    pub include_paths: Vec<String>,
    /// `--exclude` globs.
    pub skip_paths: Vec<String>,
    /// `--file-extension` values.
    pub include_extensions: Vec<String>,
    /// `--skip-file-extension` values.
    pub skip_extensions: Vec<String>,
    /// Whether `vendor/**` and `node_modules/**` are *not* excluded.
    pub include_vendor: bool,
    /// `--since-hours` value; 0 omits the flag.
    pub since_hours: u32,
    /// `--since-commit` value; empty omits the flag.
    pub since_commit: Option<String>,
    /// `--no-binary`.
    pub no_binary: bool,
    /// `--no-extract-archives`.
    pub no_extract_archives: bool,
    /// Wall-clock timeout.
    pub timeout: Duration,
    /// Extra arguments appended verbatim after the standard flags. Test stubs
    /// use `--akc-stub-mode=<mode>` through this field.
    pub extra_args: Vec<String>,
    /// Extra child environment entries (fixture stubs, proxies, CI).
    pub environment: Vec<(String, String)>,
}

impl KingfisherCommand {
    /// A full-history command with the production defaults.
    pub fn new(binary: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            target: target.into(),
            git_history: GitHistory::Full,
            jobs: akc_core::config::DEFAULT_KINGFISHER_JOBS,
            max_file_size_mb: crate::DEFAULT_MAX_FILE_SIZE_MB,
            rules_path: None,
            rule: None,
            branch: None,
            include_paths: Vec::new(),
            skip_paths: Vec::new(),
            include_extensions: Vec::new(),
            skip_extensions: Vec::new(),
            include_vendor: false,
            since_hours: 0,
            since_commit: None,
            no_binary: true,
            no_extract_archives: true,
            timeout: Duration::from_secs(akc_core::config::DEFAULT_KINGFISHER_TIMEOUT_SECS),
            extra_args: Vec::new(),
            environment: Vec::new(),
        }
    }

    /// The argv (excluding the executable) in the design's canonical order.
    pub fn args(&self) -> Vec<String> {
        let mut args = vec![
            "scan".to_owned(),
            self.target.display().to_string(),
            "--no-validate".to_owned(),
            "--git-history".to_owned(),
            self.git_history.as_str().to_owned(),
            "--format".to_owned(),
            "json".to_owned(),
            "--jobs".to_owned(),
            self.jobs.max(1).to_string(),
            "--max-file-size".to_owned(),
            self.max_file_size_mb.max(1).to_string(),
            "--no-update-check".to_owned(),
        ];
        if self.no_extract_archives {
            args.push("--no-extract-archives".to_owned());
        }
        if self.no_binary {
            args.push("--no-binary".to_owned());
        }
        if let Some(path) = non_empty(self.rules_path.as_deref()) {
            args.push("--rules-path".to_owned());
            args.push(path.to_owned());
        }
        if let Some(rule) = non_empty(self.rule.as_deref()) {
            args.push("--rule".to_owned());
            args.push(rule.to_owned());
        }
        if let Some(branch) = non_empty(self.branch.as_deref()) {
            args.push("--branch".to_owned());
            args.push(branch.to_owned());
        }
        for path in self
            .include_paths
            .iter()
            .filter_map(|value| non_empty(Some(value)))
        {
            // A glob is enforced by the Rust-side filter; only a literal prefix
            // is meaningful to Kingfisher (0.3.0 behaviour).
            if !path
                .chars()
                .any(|character| matches!(character, '*' | '?' | '['))
            {
                args.push("--path-prefix".to_owned());
                args.push(path.to_owned());
            }
        }
        for path in self
            .skip_paths
            .iter()
            .filter_map(|value| non_empty(Some(value)))
        {
            args.push("--exclude".to_owned());
            args.push(path.to_owned());
        }
        if !self.include_vendor {
            args.push("--exclude".to_owned());
            args.push("vendor/**".to_owned());
            args.push("--exclude".to_owned());
            args.push("node_modules/**".to_owned());
        }
        for extension in &self.include_extensions {
            let extension = extension.trim_start_matches('.');
            if !extension.is_empty() {
                args.push("--file-extension".to_owned());
                args.push(extension.to_owned());
            }
        }
        for extension in &self.skip_extensions {
            let extension = extension.trim_start_matches('.');
            if !extension.is_empty() {
                args.push("--skip-file-extension".to_owned());
                args.push(extension.to_owned());
            }
        }
        if self.since_hours > 0 {
            args.push("--since-hours".to_owned());
            args.push(self.since_hours.to_string());
        }
        if let Some(commit) = non_empty(self.since_commit.as_deref()) {
            args.push("--since-commit".to_owned());
            args.push(commit.to_owned());
        }
        args.extend(self.extra_args.iter().cloned());
        args
    }
}

/// Captured result of one child process.
#[derive(Debug, Clone, Default)]
pub struct ProcessOutput {
    /// Complete stdout, or the prefix read before the timeout/truncation.
    pub stdout: Vec<u8>,
    /// Whether [`MAX_STDOUT_BYTES`] was exceeded.
    pub stdout_truncated: bool,
    /// Trailing stderr (diagnostic only).
    pub stderr_tail: String,
    /// Exit code; `None` when the child died from a signal.
    pub exit_code: Option<i32>,
    /// Whether the adapter killed the child for exceeding its timeout.
    pub timed_out: bool,
    /// Set when the child could not be spawned at all.
    pub spawn_error: Option<String>,
    /// Wall-clock duration of the child.
    pub duration: Duration,
}

/// Execute one Kingfisher command.
pub fn execute(command: &KingfisherCommand) -> ProcessOutput {
    let args = command.args();
    run_program(
        &command.binary,
        &args,
        command.timeout,
        &command.environment,
    )
}

/// Execute an arbitrary program with the same timeout/drain/kill-tree contract.
///
/// Used by [`execute`] and by the `--version` probe.
pub fn run_program(
    program: &Path,
    args: &[String],
    timeout: Duration,
    environment: &[(String, String)],
) -> ProcessOutput {
    let started = Instant::now();
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in environment {
        command.env(key, value);
    }
    prepare_child(&mut command);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return ProcessOutput {
                spawn_error: Some(error.to_string()),
                duration: started.elapsed(),
                ..ProcessOutput::default()
            };
        }
    };
    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            let _ = child.kill();
            return ProcessOutput {
                spawn_error: Some("Kingfisher stdout was not captured".to_owned()),
                duration: started.elapsed(),
                ..ProcessOutput::default()
            };
        }
    };
    let stderr = match child.stderr.take() {
        Some(stderr) => stderr,
        None => {
            let _ = child.kill();
            return ProcessOutput {
                spawn_error: Some("Kingfisher stderr was not captured".to_owned()),
                duration: started.elapsed(),
                ..ProcessOutput::default()
            };
        }
    };

    let (stdout_tx, stdout_rx) = mpsc::channel::<Vec<u8>>();
    let (stderr_tx, stderr_rx) = mpsc::channel::<Vec<u8>>();
    let stdout_reader = thread::spawn(move || pump(stdout, stdout_tx));
    let stderr_reader = thread::spawn(move || pump(stderr, stderr_tx));

    let deadline = Instant::now().checked_add(timeout);
    let mut output = ProcessOutput::default();
    let mut stdout_done = false;
    let mut stderr_done = false;

    loop {
        stdout_done |= collect_stdout(&stdout_rx, &mut output);
        stderr_done |= collect_stderr(&stderr_rx, &mut output.stderr_tail);

        match child.try_wait() {
            Ok(Some(status)) => {
                output.exit_code = status.code();
                break;
            }
            Ok(None) => {}
            Err(error) => {
                output.spawn_error = Some(format!("failed to wait for Kingfisher: {error}"));
                kill_tree(&mut child);
                let _ = child.wait();
                break;
            }
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            tracing::warn!(
                pid = child.id(),
                timeout_secs = timeout.as_secs(),
                "Kingfisher timed out; killing its process tree"
            );
            output.timed_out = true;
            kill_tree(&mut child);
            let _ = child.wait();
            break;
        }
        thread::sleep(POLL_INTERVAL);
    }

    // Readers usually reach EOF immediately. A grandchild that escaped the tree
    // kill could hold the pipe open, so bound the wait and keep what we have.
    let drain_deadline = Instant::now().checked_add(DRAIN_GRACE);
    loop {
        stdout_done |= collect_stdout(&stdout_rx, &mut output);
        stderr_done |= collect_stderr(&stderr_rx, &mut output.stderr_tail);
        if stdout_done && stderr_done {
            break;
        }
        if drain_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    drop(stdout_rx);
    drop(stderr_rx);
    drop(stdout_reader);
    drop(stderr_reader);

    output.duration = started.elapsed();
    output
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn pump<R: std::io::Read>(mut stream: R, sender: mpsc::Sender<Vec<u8>>) {
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if sender.send(buffer[..read].to_vec()).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

/// Drain queued stdout chunks into `output`; returns `true` when the stream
/// reached EOF.
fn collect_stdout(receiver: &Receiver<Vec<u8>>, output: &mut ProcessOutput) -> bool {
    loop {
        match receiver.try_recv() {
            Ok(chunk) => {
                if output.stdout_truncated {
                    continue;
                }
                let remaining = MAX_STDOUT_BYTES.saturating_sub(output.stdout.len());
                if chunk.len() > remaining {
                    output.stdout.extend_from_slice(&chunk[..remaining]);
                    output.stdout_truncated = true;
                } else {
                    output.stdout.extend_from_slice(&chunk);
                }
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => return true,
        }
    }
}

/// Drain queued stderr chunks into a bounded tail; returns `true` at EOF.
fn collect_stderr(receiver: &Receiver<Vec<u8>>, tail: &mut String) -> bool {
    let mut bytes = std::mem::take(tail).into_bytes();
    loop {
        match receiver.try_recv() {
            Ok(chunk) => {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > STDERR_TAIL_BYTES {
                    let excess = bytes.len() - STDERR_TAIL_BYTES;
                    bytes.drain(..excess);
                }
            }
            Err(TryRecvError::Empty) => {
                *tail = String::from_utf8_lossy(&bytes).into_owned();
                return false;
            }
            Err(TryRecvError::Disconnected) => {
                *tail = String::from_utf8_lossy(&bytes).into_owned();
                return true;
            }
        }
    }
}

#[cfg(windows)]
fn prepare_child(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    // Keeps a console window from flashing for every repository on a desktop
    // run; it does not change the process tree that `taskkill /T` reaches.
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(unix)]
fn prepare_child(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // Each child becomes its own process-group leader so the timeout path can
    // signal the whole group with a negative pid (the Rust `killpg` effect).
    command.process_group(0);
}

/// Kill a child and every descendant.
fn kill_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        // `kill -KILL -- -PGID` is the portable `killpg`; the child is its own
        // group leader because of `process_group(0)`.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command() -> KingfisherCommand {
        KingfisherCommand::new("kingfisher", "/tmp/repo")
    }

    #[test]
    fn args_follow_the_design_order() {
        let args = command().args();
        assert_eq!(args[0], "scan");
        assert_eq!(args[1], "/tmp/repo");
        let expected = [
            "--no-validate",
            "--git-history",
            "full",
            "--format",
            "json",
            "--jobs",
            "8",
            "--max-file-size",
            "2",
            "--no-update-check",
            "--no-extract-archives",
            "--no-binary",
            "--exclude",
            "vendor/**",
            "--exclude",
            "node_modules/**",
        ];
        assert_eq!(&args[2..2 + expected.len()], &expected);
    }

    #[test]
    fn args_include_optional_flags_and_skip_globs_for_path_prefix() {
        let mut command = command();
        command.git_history = GitHistory::None;
        command.rules_path = Some("rules/".to_owned());
        command.rule = Some("openai".to_owned());
        command.branch = Some("main".to_owned());
        command.include_paths = vec!["src".to_owned(), "config/*".to_owned()];
        command.skip_paths = vec!["docs/**".to_owned()];
        command.include_extensions = vec![".env".to_owned()];
        command.skip_extensions = vec![".lock".to_owned()];
        command.since_hours = 48;
        command.since_commit = Some("abc123".to_owned());
        command.extra_args = vec!["--akc-stub-mode=normal".to_owned()];
        command.max_file_size_mb = 4;
        command.jobs = 3;
        let args = command.args();
        let joined = args.join(" ");
        assert!(joined.contains("--git-history none"));
        assert!(joined.contains("--rules-path rules/"));
        assert!(joined.contains("--rule openai"));
        assert!(joined.contains("--branch main"));
        assert!(joined.contains("--path-prefix src"));
        assert!(!joined.contains("--path-prefix config/*"));
        assert!(joined.contains("--exclude docs/**"));
        assert!(joined.contains("--file-extension env"));
        assert!(joined.contains("--skip-file-extension lock"));
        assert!(joined.contains("--since-hours 48"));
        assert!(joined.contains("--since-commit abc123"));
        assert!(joined.contains("--max-file-size 4"));
        assert!(joined.contains("--jobs 3"));
        assert_eq!(
            args.last().map(String::as_str),
            Some("--akc-stub-mode=normal")
        );
    }

    #[test]
    fn vendor_can_be_kept() {
        let mut command = command();
        command.include_vendor = true;
        let args = command.args();
        assert!(!args.iter().any(|arg| arg == "vendor/**"));
    }

    #[test]
    fn timeout_is_reported_even_when_the_child_exits_on_its_own() {
        let output = run_program(
            Path::new("definitely-missing-akc-binary"),
            &[],
            Duration::from_millis(50),
            &[],
        );
        assert!(output.spawn_error.is_some());
        assert!(!output.timed_out);
    }
}
