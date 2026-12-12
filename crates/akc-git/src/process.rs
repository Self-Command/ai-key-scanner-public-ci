//! One-shot `git` process execution with a wall-clock timeout.
//!
//! A command that runs past [`Git::timeout`] is killed as a *process tree*:
//! `taskkill /T /F` on Windows, `kill -KILL -- -<pgid>` on Unix (each child is
//! put in its own process group at spawn time). The output pipes are drained by
//! dedicated threads while the parent polls `try_wait`, so a full pipe can
//! never deadlock the timeout path.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use akc_core::config::DEFAULT_CLONE_TIMEOUT_SECS;
use tracing::{debug, warn};

use crate::{GitError, Result};

/// Maximum stdout kept from a one-shot command.
///
/// The largest legitimate output is `git ls-tree -r` on a very large
/// repository; anything above this cap is a bug or a hostile remote, and is
/// reported as [`GitError::OutputTooLarge`] instead of silently truncated.
const MAX_STDOUT_BYTES: usize = 128 * 1024 * 1024;

/// Maximum stderr kept from a one-shot command; stderr is diagnostic only and
/// is cut short instead of failing the command.
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Sleep between `try_wait` polls.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How many stderr characters are folded into [`GitError::Command`] (0.3.0
/// sliced clone errors at 800 characters).
const ERROR_STDERR_CHARS: usize = 800;

/// A configured `git` invocation environment.
///
/// The handle is cheap to clone and carries the executable path plus the
/// timeout shared by clone, fetch and every inspection command. Construct one
/// with [`Git::new`] and customise it with [`Git::with_program`] and
/// [`Git::with_timeout`].
#[derive(Debug, Clone)]
pub struct Git {
    program: PathBuf,
    timeout: Duration,
}

impl Default for Git {
    fn default() -> Self {
        Self::new()
    }
}

impl Git {
    /// A handle for the `git` on `PATH` with the 180 s production timeout.
    pub fn new() -> Self {
        Self {
            program: PathBuf::from("git"),
            timeout: Duration::from_secs(DEFAULT_CLONE_TIMEOUT_SECS),
        }
    }

    /// A handle that runs `program` instead of `git`.
    ///
    /// Used by tests (for example to make a timeout observable) and by callers
    /// that bundle a git executable next to the scanner.
    pub fn with_program(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Self::new()
        }
    }

    /// The executable that will be invoked.
    pub fn program(&self) -> &Path {
        self.program.as_path()
    }

    /// The timeout applied to every one-shot command.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Replace the timeout applied to every one-shot command.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Run `program` with `args`, returning its captured output.
    ///
    /// `repo_dir` becomes `git -C <dir>`; `None` runs in the current directory.
    /// This is the generic escape hatch for callers that need a git plumbing
    /// command this crate does not wrap; use [`Git::list_tree`],
    /// [`Git::rev_list`] or [`Git::is_shallow`] for the wrapped ones.
    pub fn run(&self, repo_dir: Option<&Path>, args: &[&str]) -> Result<Output> {
        let mut command = self.command(repo_dir);
        command.args(args);
        let context = format!("{} {}", self.program.display(), args.join(" "));
        self.execute(command, context)
    }

    /// Build a command with the environment this crate guarantees.
    ///
    /// The child is put in its own process group on Unix so that a timeout can
    /// kill every descendant, and `core.longpaths` is injected through
    /// `GIT_CONFIG_*` rather than `-c` so no value shows up in an argv.
    pub(crate) fn command(&self, repo_dir: Option<&Path>) -> Command {
        let mut command = Command::new(&self.program);
        if let Some(dir) = repo_dir {
            command.arg("-C").arg(dir);
        }
        command
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_LFS_SKIP_SMUDGE", "1")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", "core.longpaths")
            .env("GIT_CONFIG_VALUE_0", "true")
            .env("GIT_CONFIG_KEY_1", "credential.helper")
            .env("GIT_CONFIG_VALUE_1", "");
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        command
    }

    /// Spawn `command`, enforce the timeout and map failures to [`GitError`].
    pub(crate) fn execute(&self, mut command: Command, context: String) -> Result<Output> {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        debug!(%context, "running git command");
        let mut child = command
            .spawn()
            .map_err(|source| map_spawn_error(&self.program, &context, source))?;
        let stdout = child.stdout.take().ok_or_else(|| GitError::Io {
            context: context.clone(),
            source: io::Error::other("git stdout was not captured"),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| GitError::Io {
            context: context.clone(),
            source: io::Error::other("git stderr was not captured"),
        })?;
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();
        let _stdout_reader = thread::spawn(move || {
            let _ = stdout_tx.send(read_capped(stdout, MAX_STDOUT_BYTES));
        });
        let _stderr_reader = thread::spawn(move || {
            let _ = stderr_tx.send(read_capped(stderr, MAX_STDERR_BYTES));
        });
        let deadline = Instant::now().checked_add(self.timeout);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(source) => {
                    kill_tree(&mut child);
                    let _ = child.wait();
                    return Err(GitError::Io { context, source });
                }
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                let pid = child.id();
                warn!(
                    pid,
                    timeout = ?self.timeout,
                    %context,
                    "git command timed out; killing its process tree"
                );
                kill_tree(&mut child);
                let _ = child.wait();
                // The output readers are detached rather than joined: a
                // grandchild that escaped the tree kill would otherwise keep
                // its copy of the pipe open and stall the timeout path.
                return Err(GitError::Timeout {
                    context,
                    timeout: self.timeout,
                    pid,
                });
            }
            thread::sleep(POLL_INTERVAL);
        };
        let (stdout, stdout_truncated) = join_reader(stdout_rx, &context, self.timeout)?;
        let (stderr, _) = join_reader(stderr_rx, &context, self.timeout)?;
        if stdout_truncated {
            return Err(GitError::OutputTooLarge {
                context,
                limit: MAX_STDOUT_BYTES,
            });
        }
        if !status.success() {
            return Err(GitError::Command {
                context,
                status: status.code(),
                stderr: summarize_stderr(&stderr),
            });
        }
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }
}

/// Map a spawn error, keeping "git is not installed" distinct from other IO
/// failures so callers can print an actionable message.
pub(crate) fn map_spawn_error(program: &Path, context: &str, source: io::Error) -> GitError {
    if source.kind() == io::ErrorKind::NotFound {
        GitError::GitMissing {
            program: program.to_path_buf(),
            source,
        }
    } else {
        GitError::Io {
            context: context.to_owned(),
            source,
        }
    }
}

fn join_reader(
    receiver: Receiver<io::Result<(Vec<u8>, bool)>>,
    context: &str,
    timeout: Duration,
) -> Result<(Vec<u8>, bool)> {
    match receiver.recv_timeout(timeout) {
        Ok(Ok(captured)) => Ok(captured),
        Ok(Err(source)) => Err(GitError::Io {
            context: context.to_owned(),
            source,
        }),
        Err(_) => Err(GitError::Io {
            context: context.to_owned(),
            source: io::Error::new(io::ErrorKind::TimedOut, "git output reader timed out"),
        }),
    }
}

/// Read `reader` to EOF, keeping at most `limit` bytes and reporting whether
/// anything was dropped.
fn read_capped(mut reader: impl Read, limit: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::new();
    let mut chunk = [0u8; 16 * 1024];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(kept.len());
        if remaining == 0 {
            truncated = true;
            continue;
        }
        let take = remaining.min(read);
        kept.extend_from_slice(&chunk[..take]);
        if take < read {
            truncated = true;
        }
    }
    Ok((kept, truncated))
}

fn summarize_stderr(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "git exited without an error message".to_owned()
    } else {
        trimmed.chars().take(ERROR_STDERR_CHARS).collect()
    }
}

/// Kill the child and every process it spawned.
#[cfg(windows)]
fn kill_tree(child: &mut Child) {
    let pid = child.id().to_string();
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // Belt and braces: terminate the direct child even if taskkill is missing.
    let _ = child.kill();
}

/// Kill the child and every process it spawned.
#[cfg(unix)]
fn kill_tree(child: &mut Child) {
    let pid = child.id();
    // The child leads its own process group (see `Git::command`), so a negative
    // PID addresses the whole tree. `sh` is used because libc is intentionally
    // not a dependency.
    let _ = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "kill -KILL -{pid} 2>/dev/null || kill -KILL {pid} 2>/dev/null; \
             pkill -KILL -P {pid} 2>/dev/null || true"
        ))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_reader_keeps_the_prefix_and_reports_truncation() {
        let (kept, truncated) = read_capped(&b"abcdef"[..], 3).expect("read");
        assert_eq!(kept, b"abc");
        assert!(truncated);

        let (kept, truncated) = read_capped(&b"abc"[..], 3).expect("read");
        assert_eq!(kept, b"abc");
        assert!(!truncated);
    }

    #[test]
    fn empty_stderr_still_produces_a_message() {
        assert_eq!(
            summarize_stderr(b"  \n"),
            "git exited without an error message"
        );
        assert_eq!(summarize_stderr(b" boom\n"), "boom");
    }
}
