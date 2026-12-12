//! The run event ledger: append-only `events.jsonl` under the run directory.
//!
//! Every scanner lifecycle step is recorded as one JSON object per line using
//! the frozen 0.3.0 vocabulary from [`akc_core::events::Event`]. The ledger is
//! flushed after every line so the panel can ingest the file incrementally by
//! seeking to the last offset it processed (design section 3.3).
//!
//! The file is truncated when the run starts, matching 0.3.0's
//! `open("w", encoding="utf-8")` writer: one directory always belongs to one
//! run.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use akc_core::events::Event;
use akc_core::format_rfc3339;
use chrono::Utc;
use serde_json::Value;

/// File name of the event ledger inside a run directory.
pub const EVENTS_FILE: &str = "events.jsonl";

/// Append-only writer for `events.jsonl`.
///
/// The ledger owns the file, counts the lines it wrote and exposes both so the
/// pipeline can report `pipeline_done.events` without re-reading the file.
pub struct EventLedger {
    path: PathBuf,
    writer: BufWriter<File>,
    count: u64,
}

impl std::fmt::Debug for EventLedger {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventLedger")
            .field("path", &self.path)
            .field("count", &self.count)
            .finish_non_exhaustive()
    }
}

impl EventLedger {
    /// Create (or truncate) `<out_dir>/events.jsonl`.
    ///
    /// Missing parent directories are created.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the directory cannot be created or the file
    /// cannot be opened for writing.
    pub fn create(out_dir: &Path) -> io::Result<Self> {
        fs::create_dir_all(out_dir)?;
        let path = out_dir.join(EVENTS_FILE);
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        Ok(Self {
            path,
            writer: BufWriter::new(file),
            count: 0,
        })
    }

    /// Append one event and flush it so readers see the line immediately.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the line cannot be written.
    pub fn emit(&mut self, event: &Event) -> io::Result<()> {
        let line = event.to_json_line();
        let mut line = line;
        line.push('\n');
        self.write_line(&line)
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        self.writer.write_all(line.as_bytes())?;
        self.writer.flush()?;
        self.count += 1;
        Ok(())
    }

    /// Number of lines written so far.
    pub fn count(&self) -> u64 {
        self.count
    }

    /// Absolute path of the ledger.
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }
}

/// Thread-safe, cloneable handle to the run's event ledger.
///
/// The discovery producer and every scan worker emit into the same ledger.
/// Serializing writes through one mutex keeps each event line intact while
/// allowing scans and discovery to overlap.
#[derive(Clone, Debug)]
pub struct EventSink {
    inner: Arc<Mutex<EventLedger>>,
}

impl EventSink {
    /// Create the ledger behind this handle.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the directory or file cannot be created.
    pub fn create(out_dir: &Path) -> io::Result<Self> {
        Ok(Self {
            inner: Arc::new(Mutex::new(EventLedger::create(out_dir)?)),
        })
    }

    /// Append and flush one event.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the line cannot be written.
    pub fn emit(&self, event: &Event) -> io::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .emit(event)
    }

    /// Append one already-shaped JSON event.
    ///
    /// Lifecycle events that extend the frozen vocabulary use this entry point
    /// so they still share the same mutex, flush and line-count guarantees as
    /// [`EventSink::emit`].
    ///
    /// # Errors
    ///
    /// Returns an I/O or serialization error when the line cannot be written.
    pub fn emit_value(&self, value: &Value) -> io::Result<()> {
        let mut line =
            serde_json::to_string(value).map_err(|error| io::Error::other(error.to_string()))?;
        line.push('\n');
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_line(&line)
    }

    /// Append one `discovery_progress` event.
    ///
    /// # Errors
    ///
    /// Returns an I/O or serialization error when the line cannot be written.
    pub fn emit_discovery_progress(&self, progress: &Value) -> io::Result<()> {
        let mut payload = progress.as_object().cloned().unwrap_or_default();
        payload.insert(
            "event".to_owned(),
            Value::String("discovery_progress".to_owned()),
        );
        payload.insert("ts".to_owned(), Value::String(format_rfc3339(Utc::now())));
        let mut line = serde_json::to_string(&Value::Object(payload))
            .map_err(|error| io::Error::other(error.to_string()))?;
        line.push('\n');
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write_line(&line)
    }

    /// Number of lines written so far.
    pub fn count(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .count()
    }

    /// Absolute path of the ledger.
    pub fn path(&self) -> PathBuf {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .path()
            .to_path_buf()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use akc_core::events::Event;
    use serde_json::Value;

    #[test]
    fn create_truncates_and_count_starts_at_zero() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join(EVENTS_FILE), "stale\n").expect("seed");
        let ledger = EventLedger::create(dir.path()).expect("create ledger");
        assert_eq!(ledger.count(), 0);
        let text = std::fs::read_to_string(ledger.path()).expect("read ledger");
        assert!(text.is_empty(), "a new run must truncate the ledger");
    }

    #[test]
    fn emit_writes_one_flushed_json_line_per_event() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut ledger = EventLedger::create(dir.path()).expect("create ledger");
        ledger
            .emit(&Event::DiscoveryError {
                error: "boom".to_owned(),
            })
            .expect("emit");
        ledger
            .emit(&Event::DiscoveryError {
                error: "again".to_owned(),
            })
            .expect("emit");
        assert_eq!(ledger.count(), 2);

        let text = std::fs::read_to_string(ledger.path()).expect("read ledger");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let value: Value = serde_json::from_str(line).expect("json line");
            assert_eq!(value["event"], "discovery_error");
            assert!(value["ts"].as_str().is_some_and(|ts| !ts.is_empty()));
        }
    }
}
