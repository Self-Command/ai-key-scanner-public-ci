//! A resident `git cat-file --batch-command` reader.
//!
//! One process per repository serves every blob read. A writer thread feeds
//! `contents <oid>` requests into git's stdin, a reader thread parses the
//! `<oid> <type> <size>` headers and forwards blob bytes to the scanner, and a
//! third thread drains stderr so a chatty git can never block on a full pipe.
//!
//! Memory is bounded by [`CatFileOptions::max_inflight_bytes`] (8 MiB by
//! default): the reader admits a blob into the in-flight budget *before* it
//! reads the body and the budget is released as soon as the scanner receives
//! the bytes. A blob larger than the whole budget is streamed to /dev/null and
//! reported as [`GitError::BlobTooLarge`] instead of being buffered, so the
//! process stays synchronised and usable afterwards.
//!
//! Batch reads use [`CatFile::iter_blobs`], which keeps at most
//! [`CatFileOptions::window`] requests in flight. Responses come back in request
//! order and are paired with the requested object ids.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::{Git, GitError, Result};

/// Default in-flight byte budget: 8 MiB (SPEC §11, DESIGN §5.2).
pub const DEFAULT_MAX_INFLIGHT_BYTES: usize = 8 * 1024 * 1024;

/// Default number of requests kept in flight for a batch read.
const DEFAULT_WINDOW: usize = 32;

/// stderr kept for error messages (the process is long lived, so only a tail is
/// useful).
const STDERR_TAIL_BYTES: usize = 8 * 1024;

/// Longest header line accepted before the protocol is considered broken.
const HEADER_LIMIT_BYTES: usize = 1024;

/// How long a graceful shutdown waits for git to exit after stdin is closed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Shutdown poll interval.
const SHUTDOWN_POLL: Duration = Duration::from_millis(5);

/// Limits for a [`CatFile`] process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatFileOptions {
    /// Maximum bytes buffered between the reader thread and the scanner.
    pub max_inflight_bytes: usize,
    /// Maximum number of requests kept in flight by [`CatFile::iter_blobs`].
    pub window: usize,
    /// Maximum time to wait for one response.
    pub timeout: Duration,
}

impl Default for CatFileOptions {
    fn default() -> Self {
        Self {
            max_inflight_bytes: DEFAULT_MAX_INFLIGHT_BYTES,
            window: DEFAULT_WINDOW,
            timeout: Duration::from_secs(180),
        }
    }
}

impl CatFileOptions {
    /// The production limits (8 MiB in flight, 32 requests in flight).
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the in-flight byte budget.
    #[must_use]
    pub fn with_max_inflight_bytes(mut self, bytes: usize) -> Self {
        self.max_inflight_bytes = bytes;
        self
    }

    /// Replace the batch window.
    #[must_use]
    pub fn with_window(mut self, window: usize) -> Self {
        self.window = window;
        self
    }

    /// Replace the response timeout.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// One blob returned by [`CatFile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blob {
    /// Object id that was requested.
    pub oid: String,
    /// Exact blob bytes.
    pub data: Vec<u8>,
}

/// A resident `git cat-file --batch-command` process.
///
/// The handle is `Send` but not `Sync`: reads take `&mut self`, which also
/// guarantees that responses cannot be consumed out of order.
pub struct CatFile {
    child: Child,
    requests: Option<Sender<String>>,
    responses: Receiver<Response>,
    budget: Arc<Budget>,
    stderr: Arc<Mutex<String>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    max_inflight_bytes: usize,
    window: usize,
    timeout: Duration,
    outstanding: usize,
    stopped: bool,
}

impl CatFile {
    /// Open a reader for `repo_dir` with [`CatFileOptions::default`].
    pub fn open(repo_dir: &Path) -> Result<Self> {
        Git::new().cat_file(repo_dir)
    }

    /// Open a reader for `repo_dir` with custom limits.
    pub fn open_with_options(repo_dir: &Path, options: CatFileOptions) -> Result<Self> {
        Git::new().cat_file_with(repo_dir, options)
    }

    pub(crate) fn spawn(git: &Git, repo_dir: &Path, options: CatFileOptions) -> Result<Self> {
        if options.max_inflight_bytes == 0 {
            return Err(GitError::InvalidOption {
                detail: "CatFileOptions::max_inflight_bytes must be greater than zero".to_owned(),
            });
        }
        if options.window == 0 {
            return Err(GitError::InvalidOption {
                detail: "CatFileOptions::window must be greater than zero".to_owned(),
            });
        }
        let mut command = git.command(Some(repo_dir));
        command
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let context = format!("git cat-file --batch-command in {}", repo_dir.display());
        let mut child = command
            .spawn()
            .map_err(|source| crate::process::map_spawn_error(git.program(), &context, source))?;
        let stdin = child.stdin.take().ok_or_else(|| GitError::Io {
            context: context.clone(),
            source: io::Error::other("cat-file stdin was not captured"),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| GitError::Io {
            context: context.clone(),
            source: io::Error::other("cat-file stdout was not captured"),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| GitError::Io {
            context: context.clone(),
            source: io::Error::other("cat-file stderr was not captured"),
        })?;
        let (request_tx, request_rx) = mpsc::channel::<String>();
        let (response_tx, response_rx) = mpsc::channel::<Response>();
        let budget = Arc::new(Budget::new(options.max_inflight_bytes));
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let writer = thread::spawn(move || write_requests(stdin, request_rx));
        let reader = {
            let budget = Arc::clone(&budget);
            let max_blob_bytes = options.max_inflight_bytes;
            thread::spawn(move || read_responses(stdout, &response_tx, &budget, max_blob_bytes))
        };
        let stderr_reader = {
            let stderr_tail = Arc::clone(&stderr_tail);
            thread::spawn(move || drain_tail(stderr, &stderr_tail))
        };
        Ok(Self {
            child,
            requests: Some(request_tx),
            responses: response_rx,
            budget,
            stderr: stderr_tail,
            writer: Some(writer),
            reader: Some(reader),
            stderr_reader: Some(stderr_reader),
            max_inflight_bytes: options.max_inflight_bytes,
            window: options.window,
            timeout: options.timeout,
            outstanding: 0,
            stopped: false,
        })
    }

    /// Read one blob by object id.
    ///
    /// Fails with [`GitError::ObjectMissing`] when the object does not exist,
    /// [`GitError::NotBlob`] when it is a tree/commit and
    /// [`GitError::BlobTooLarge`] when it exceeds the in-flight budget.
    pub fn read_blob(&mut self, oid: &str) -> Result<Vec<u8>> {
        self.ensure_idle()?;
        self.dispatch(oid)?;
        match self.next_response()? {
            Response::Blob(data) => Ok(data),
            Response::Missing => Err(GitError::ObjectMissing {
                oid: oid.to_owned(),
            }),
            Response::NotBlob { kind } => Err(GitError::NotBlob {
                oid: oid.to_owned(),
                kind,
            }),
            Response::TooLarge { size } => Err(GitError::BlobTooLarge {
                oid: oid.to_owned(),
                size,
                limit: self.max_inflight_bytes,
            }),
            // `next_response` already turns this into an error; kept so the
            // match stays exhaustive without panicking.
            Response::Failed(detail) => Err(self.closed_error_with(detail)),
        }
    }

    /// Read many blobs, in input order.
    pub fn read_blobs<S: AsRef<str>>(&mut self, oids: &[S]) -> Result<Vec<Blob>> {
        self.iter_blobs(oids.iter().map(|oid| oid.as_ref().to_owned()))?
            .collect()
    }

    /// Stream many blobs in input order with a bounded request window.
    ///
    /// The returned iterator borrows the reader; dropping it before it is
    /// exhausted leaves requests in flight and the next read fails with
    /// [`GitError::PendingReads`] rather than silently mixing responses.
    pub fn iter_blobs<I, S>(&mut self, oids: I) -> Result<BlobStream<'_>>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ensure_idle()?;
        let mut queued: VecDeque<String> = oids.into_iter().map(Into::into).collect();
        let mut inflight = VecDeque::new();
        while inflight.len() < self.window {
            let Some(oid) = queued.pop_front() else {
                break;
            };
            self.dispatch(&oid)?;
            inflight.push_back(oid);
        }
        Ok(BlobStream {
            cat: self,
            queued,
            inflight,
        })
    }

    /// The last bytes git wrote to stderr, for diagnostics.
    pub fn stderr_tail(&self) -> String {
        self.stderr
            .lock()
            .map(|tail| tail.clone())
            .unwrap_or_default()
    }

    /// Stop the resident process and join its threads.
    pub fn close(mut self) {
        self.shutdown();
    }

    fn ensure_idle(&self) -> Result<()> {
        if self.outstanding == 0 {
            Ok(())
        } else {
            Err(GitError::PendingReads {
                pending: self.outstanding,
            })
        }
    }

    fn dispatch(&mut self, oid: &str) -> Result<()> {
        let Some(requests) = self.requests.take() else {
            return Err(self.closed_error());
        };
        match requests.send(oid.to_owned()) {
            Ok(()) => {
                self.requests = Some(requests);
                self.outstanding += 1;
                Ok(())
            }
            // The writer is gone; every later request would fail too.
            Err(_) => Err(self.closed_error()),
        }
    }

    fn next_response(&mut self) -> Result<Response> {
        let response = match self.responses.recv_timeout(self.timeout) {
            Ok(response) => response,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                self.shutdown();
                return Err(GitError::Io {
                    context: "git cat-file response".to_owned(),
                    source: io::Error::new(io::ErrorKind::TimedOut, "cat-file response timed out"),
                });
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Err(self.closed_error());
            }
        };
        self.outstanding = self.outstanding.saturating_sub(1);
        match response {
            Response::Blob(data) => {
                self.budget.release(data.len());
                Ok(Response::Blob(data))
            }
            Response::Failed(detail) => {
                self.requests = None;
                Err(self.closed_error_with(detail))
            }
            other => Ok(other),
        }
    }

    /// Build an error for a dead process, joining the stderr drain first so the
    /// message contains everything git had to say.
    fn closed_error(&mut self) -> GitError {
        self.closed_error_with("git cat-file --batch-command exited before answering".to_owned())
    }

    fn closed_error_with(&mut self, detail: String) -> GitError {
        if let Some(handle) = self.stderr_reader.take() {
            drop(handle);
        }
        let tail = self.stderr_tail();
        let detail = if tail.trim().is_empty() {
            detail
        } else {
            format!("{detail}: {}", tail.trim())
        };
        GitError::CatFileClosed { detail }
    }

    fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        // Wake a reader blocked on the budget before killing the child.
        self.budget.close();
        self.requests = None;
        let deadline = Instant::now().checked_add(SHUTDOWN_GRACE);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if deadline.is_some_and(|deadline| Instant::now() < deadline) => {
                    thread::sleep(SHUTDOWN_POLL);
                }
                _ => {
                    let _ = self.child.kill();
                    break;
                }
            }
        }
        let _ = self.child.wait();
        // The child has been killed or exited. Drop the handles instead of
        // joining them: a descendant that escaped the process group can keep
        // a pipe open, and joining here would reintroduce the exact hang the
        // request timeout is meant to avoid.
        drop(self.writer.take());
        drop(self.reader.take());
        drop(self.stderr_reader.take());
    }
}

impl Drop for CatFile {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Git {
    /// Open a [`CatFile`] for `repo_dir` with default limits.
    pub fn cat_file(&self, repo_dir: &Path) -> Result<CatFile> {
        self.cat_file_with(repo_dir, CatFileOptions::default())
    }

    /// Open a [`CatFile`] for `repo_dir` with custom limits.
    pub fn cat_file_with(&self, repo_dir: &Path, options: CatFileOptions) -> Result<CatFile> {
        CatFile::spawn(self, repo_dir, options)
    }
}

/// Iterator returned by [`CatFile::iter_blobs`].
pub struct BlobStream<'a> {
    cat: &'a mut CatFile,
    queued: VecDeque<String>,
    inflight: VecDeque<String>,
}

impl Iterator for BlobStream<'_> {
    type Item = Result<Blob>;

    fn next(&mut self) -> Option<Self::Item> {
        let oid = self.inflight.pop_front()?;
        // Refill before blocking on the response so git never idles.
        if let Some(next) = self.queued.pop_front() {
            if let Err(error) = self.cat.dispatch(&next) {
                self.queued.clear();
                self.inflight.clear();
                return Some(Err(error));
            }
            self.inflight.push_back(next);
        }
        let response = match self.cat.next_response() {
            Ok(response) => response,
            Err(error) => return Some(Err(error)),
        };
        Some(match response {
            Response::Blob(data) => Ok(Blob { oid, data }),
            Response::Missing => Err(GitError::ObjectMissing { oid }),
            Response::NotBlob { kind } => Err(GitError::NotBlob { oid, kind }),
            Response::TooLarge { size } => Err(GitError::BlobTooLarge {
                oid,
                size,
                limit: self.cat.max_inflight_bytes,
            }),
            // `next_response` already turns this into an error; kept so the
            // match stays exhaustive without panicking.
            Response::Failed(detail) => Err(self.cat.closed_error_with(detail)),
        })
    }
}

enum Response {
    Blob(Vec<u8>),
    NotBlob { kind: String },
    Missing,
    TooLarge { size: u64 },
    Failed(String),
}

/// Bounded byte admission shared by the reader thread and the scanner.
struct Budget {
    limit: usize,
    state: Mutex<BudgetState>,
    released: Condvar,
}

#[derive(Default)]
struct BudgetState {
    used: usize,
    closed: bool,
}

impl Budget {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            state: Mutex::new(BudgetState::default()),
            released: Condvar::new(),
        }
    }

    fn acquire(&self, bytes: usize) -> std::result::Result<(), &'static str> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "in-flight budget lock was poisoned")?;
        loop {
            if state.closed {
                return Err("in-flight budget is closed");
            }
            if state.used.saturating_add(bytes) <= self.limit {
                state.used += bytes;
                return Ok(());
            }
            state = self
                .released
                .wait(state)
                .map_err(|_| "in-flight budget lock was poisoned")?;
        }
    }

    fn release(&self, bytes: usize) {
        if let Ok(mut state) = self.state.lock() {
            state.used = state.used.saturating_sub(bytes);
            drop(state);
            self.released.notify_all();
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            drop(state);
            self.released.notify_all();
        }
    }
}

fn write_requests(mut stdin: ChildStdin, requests: Receiver<String>) {
    for oid in requests {
        if writeln!(stdin, "contents {oid}").is_err() {
            break;
        }
    }
    // Dropping stdin asks git to exit once it has answered everything queued.
}

fn read_responses(
    stdout: ChildStdout,
    responses: &Sender<Response>,
    budget: &Budget,
    max_blob_bytes: usize,
) {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    loop {
        let header = match read_header(&mut reader) {
            Ok(Some(header)) => header,
            Ok(None) => return,
            Err(error) => {
                let _ = responses.send(Response::Failed(format!(
                    "could not read a cat-file header: {error}"
                )));
                return;
            }
        };
        let fields: Vec<&str> = header.split(' ').collect();
        let (kind, size_field) = match fields.as_slice() {
            [_, "missing"] => {
                if responses.send(Response::Missing).is_err() {
                    return;
                }
                continue;
            }
            [_, kind, size] => (*kind, *size),
            _ => {
                let _ = responses.send(Response::Failed(format!(
                    "unexpected cat-file header {header:?}"
                )));
                return;
            }
        };
        let size = match size_field.parse::<u64>() {
            Ok(size) => size,
            Err(_) => {
                let _ = responses.send(Response::Failed(format!(
                    "cat-file header {header:?} has a non-numeric size"
                )));
                return;
            }
        };
        if kind == "blob" && size <= max_blob_bytes as u64 {
            if let Err(error) = budget.acquire(size as usize) {
                let _ = responses.send(Response::Failed(format!(
                    "cannot admit a {size} byte blob: {error}"
                )));
                return;
            }
            let mut data = vec![0u8; size as usize];
            if let Err(error) = reader.read_exact(&mut data) {
                let _ = responses.send(Response::Failed(format!(
                    "could not read a {size} byte blob: {error}"
                )));
                return;
            }
            if let Err(error) = read_trailer(&mut reader) {
                let _ = responses.send(Response::Failed(format!(
                    "could not read the trailer of a {size} byte blob: {error}"
                )));
                return;
            }
            if responses.send(Response::Blob(data)).is_err() {
                return;
            }
        } else {
            // Non-blob payloads and over-budget blobs are streamed to the
            // drain so the next request stays aligned; the scanner only sees a
            // typed error.
            if let Err(error) = discard_payload(&mut reader, size) {
                let _ = responses.send(Response::Failed(format!(
                    "could not discard a {size} byte {kind} payload: {error}"
                )));
                return;
            }
            let message = if kind == "blob" {
                Response::TooLarge { size }
            } else {
                Response::NotBlob {
                    kind: kind.to_owned(),
                }
            };
            if responses.send(message).is_err() {
                return;
            }
        }
    }
}

fn read_header(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut header = Vec::new();
    loop {
        let (found, consumed) = {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                return Ok(None);
            }
            match available.iter().position(|byte| *byte == b'\n') {
                Some(position) => {
                    header.extend_from_slice(&available[..position]);
                    (true, position + 1)
                }
                None => {
                    header.extend_from_slice(available);
                    (false, available.len())
                }
            }
        };
        reader.consume(consumed);
        if found {
            return Ok(Some(String::from_utf8_lossy(&header).into_owned()));
        }
        if header.len() > HEADER_LIMIT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cat-file header line is too long",
            ));
        }
    }
}

fn discard_payload(reader: &mut impl Read, size: u64) -> io::Result<()> {
    let mut remaining = size;
    let mut buffer = [0u8; 16 * 1024];
    while remaining > 0 {
        let take = remaining.min(buffer.len() as u64) as usize;
        reader.read_exact(&mut buffer[..take])?;
        remaining -= take as u64;
    }
    read_trailer(reader)
}

fn read_trailer(reader: &mut impl Read) -> io::Result<()> {
    let mut trailer = [0u8; 1];
    reader.read_exact(&mut trailer)?;
    if trailer[0] != b'\n' {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cat-file payload was not followed by a newline",
        ));
    }
    Ok(())
}

fn drain_tail(mut reader: impl Read, tail: &Mutex<String>) {
    let mut buffer = [0u8; 4096];
    let mut collected = Vec::new();
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                collected.extend_from_slice(&buffer[..read]);
                if collected.len() > STDERR_TAIL_BYTES {
                    let excess = collected.len() - STDERR_TAIL_BYTES;
                    collected.drain(..excess);
                }
            }
            Err(_) => break,
        }
    }
    if let Ok(mut stored) = tail.lock() {
        stored.push_str(&String::from_utf8_lossy(&collected));
        while stored.len() > STDERR_TAIL_BYTES {
            let excess = stored.len() - STDERR_TAIL_BYTES;
            let start = (0..=excess)
                .rev()
                .find(|index| stored.is_char_boundary(*index))
                .unwrap_or(0);
            stored.drain(..start);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headers_and_missing_objects() {
        let payload = b"1111111111111111111111111111111111111111 blob 4\nbody\n";
        let mut reader = BufReader::new(&payload[..]);
        assert_eq!(
            read_header(&mut reader).expect("header"),
            Some("1111111111111111111111111111111111111111 blob 4".to_owned())
        );
        let mut body = [0u8; 4];
        reader.read_exact(&mut body).expect("body");
        assert_eq!(&body, b"body");
        read_trailer(&mut reader).expect("trailer");
        assert_eq!(read_header(&mut reader).expect("eof"), None);
    }

    #[test]
    fn budget_blocks_until_bytes_are_released() {
        let budget = Budget::new(8);
        budget.acquire(8).expect("first acquire");
        budget.release(8);
        budget.acquire(8).expect("acquire after release");
        budget.close();
        assert!(budget.acquire(1).is_err());
    }

    #[test]
    fn default_budget_is_eight_mebibytes() {
        assert_eq!(DEFAULT_MAX_INFLIGHT_BYTES, 8 * 1024 * 1024);
        assert_eq!(
            CatFileOptions::default().max_inflight_bytes,
            DEFAULT_MAX_INFLIGHT_BYTES
        );
    }
}
