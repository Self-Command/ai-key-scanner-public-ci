//! Incremental multi-document JSON parsing for Kingfisher's stdout.
//!
//! Kingfisher writes one or more top-level JSON objects separated by
//! whitespace; it is not a single JSON array and `serde_json::from_str` rejects
//! the stream outright. [`DocumentParser`] accepts stdout in chunks and emits
//! every complete document as soon as its bytes arrive, retaining an incomplete
//! tail for the next chunk. That is what lets a timed-out run keep the findings
//! of the documents that were already written while still refusing to claim
//! coverage for the unfinished scan.
//!
//! Coverage is deliberately *not* accumulated per document. Kingfisher repeats
//! the same counters in several shapes (a flat summary, per-repository audit
//! stats and `metadata.summary`); one scan must report the maximum, never the
//! sum (the `duplicate-coverage` fixture would otherwise become 64 blobs).

use serde_json::{Deserializer, Value};
use thiserror::Error;

/// A document stream that is not valid JSON.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    /// The stream ended in the middle of a document or contained a syntax
    /// error.
    #[error("kingfisher output is not valid JSON at byte {offset}: {message}")]
    Json {
        /// Byte offset (approximate for multi-byte input) of the failure.
        offset: usize,
        /// `serde_json`'s message.
        message: String,
    },
}

impl ParseError {
    /// Stable error code recorded by the adapter.
    pub const fn code(&self) -> &'static str {
        "KINGFISHER_INVALID_JSON"
    }
}

/// Streaming parser for whitespace-separated JSON values.
#[derive(Debug, Default)]
pub struct DocumentParser {
    buffer: Vec<u8>,
    base_offset: usize,
    documents: Vec<Value>,
}

impl DocumentParser {
    /// A parser with no buffered input.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next stdout chunk, emitting every document it completes.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Json`] on a definite syntax error. An incomplete
    /// trailing document is *not* an error until [`DocumentParser::finish`].
    pub fn push(&mut self, chunk: &[u8]) -> Result<(), ParseError> {
        self.buffer.extend_from_slice(chunk);
        self.parse_available()
    }

    /// Documents parsed so far, including ones parsed from a timed-out stream.
    pub fn documents(&self) -> &[Value] {
        &self.documents
    }

    /// Finish the stream, failing when a partial document is left over.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Json`] when the remaining bytes are not whitespace.
    pub fn finish(self) -> Result<Vec<Value>, ParseError> {
        let (documents, error) = self.finalize();
        match error {
            Some(error) => Err(error),
            None => Ok(documents),
        }
    }

    /// Finish the stream, returning both the complete documents and the error.
    ///
    /// The timed-out path uses this to salvage documents that were already
    /// written before the process was killed.
    pub fn finalize(mut self) -> (Vec<Value>, Option<ParseError>) {
        let parse_error = self.parse_available().err();
        if parse_error.is_none() {
            let start = skip_whitespace(&self.buffer, 0);
            if start < self.buffer.len() {
                return (
                    self.documents,
                    Some(ParseError::Json {
                        offset: self.base_offset + start,
                        message: "unexpected end of input".to_owned(),
                    }),
                );
            }
        }
        (self.documents, parse_error)
    }

    fn parse_available(&mut self) -> Result<(), ParseError> {
        let mut cursor = 0;
        loop {
            cursor = skip_whitespace(&self.buffer, cursor);
            if cursor >= self.buffer.len() {
                break;
            }
            let mut stream = Deserializer::from_slice(&self.buffer[cursor..]).into_iter::<Value>();
            match stream.next() {
                Some(Ok(document)) => {
                    let consumed = stream.byte_offset();
                    self.documents.push(document);
                    cursor += consumed;
                }
                Some(Err(error)) if error.is_eof() => break,
                Some(Err(error)) => {
                    return Err(ParseError::Json {
                        offset: self.base_offset + cursor + error.column(),
                        message: error.to_string(),
                    });
                }
                None => break,
            }
        }
        if cursor > 0 {
            self.buffer.drain(..cursor);
            self.base_offset += cursor;
        }
        Ok(())
    }
}

/// Parse a complete multi-document stream.
///
/// # Errors
///
/// Returns [`ParseError::Json`] for malformed or truncated output.
pub fn parse_stream(bytes: &[u8]) -> Result<Vec<Value>, ParseError> {
    let mut parser = DocumentParser::new();
    parser.push(bytes)?;
    parser.finish()
}

/// Parse the largest complete prefix of a stream.
///
/// Returns the documents that were complete before the failure plus the parse
/// error, if any. This is the timeout path: a truncated final document is an
/// expected consequence of killing the scanner.
pub fn parse_prefix(bytes: &[u8]) -> (Vec<Value>, Option<ParseError>) {
    let mut parser = DocumentParser::new();
    if let Err(error) = parser.push(bytes) {
        return (parser.documents, Some(error));
    }
    parser.finalize()
}

/// Coverage counters reported by one complete scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct HistoryCoverage {
    /// Number of blobs Kingfisher scanned.
    pub blobs_scanned: u64,
    /// Number of bytes Kingfisher scanned.
    pub bytes_scanned: u64,
}

/// Take the maximum coverage across every document and every reported shape.
pub fn coverage_from_documents(documents: &[Value]) -> HistoryCoverage {
    HistoryCoverage {
        blobs_scanned: documents
            .iter()
            .map(|document| coverage_stat(document, "blobs_scanned"))
            .max()
            .unwrap_or(0),
        bytes_scanned: documents
            .iter()
            .map(|document| coverage_stat(document, "bytes_scanned"))
            .max()
            .unwrap_or(0),
    }
}

/// The largest value of one coverage counter in a single document.
pub fn coverage_stat(document: &Value, field: &str) -> u64 {
    let mut maximum = numeric(document.get(field));
    if let Some(repositories) = document
        .get("audit")
        .and_then(|audit| audit.get("repositories"))
        .and_then(Value::as_array)
    {
        for repository in repositories {
            maximum = maximum.max(
                repository
                    .get("stats")
                    .and_then(|stats| stats.get(field))
                    .map_or(0, |value| numeric(Some(value))),
            );
        }
    }
    if let Some(summary) = document
        .get("metadata")
        .and_then(|metadata| metadata.get("summary"))
    {
        maximum = maximum.max(numeric(summary.get(field)));
    }
    maximum
}

fn numeric(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse::<u64>().unwrap_or(0),
        _ => 0,
    }
}

fn skip_whitespace(buffer: &[u8], from: usize) -> usize {
    let mut cursor = from;
    while cursor < buffer.len() && buffer[cursor].is_ascii_whitespace() {
        cursor += 1;
    }
    cursor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_two_whitespace_separated_documents() {
        let documents = parse_stream(b"{\"a\": 1}\n{\"a\": 2}\r\n").expect("valid stream");
        assert_eq!(documents.len(), 2);
        assert_eq!(documents[0]["a"], 1);
        assert_eq!(documents[1]["a"], 2);
    }

    #[test]
    fn emits_documents_as_chunks_arrive() {
        let mut parser = DocumentParser::new();
        parser.push(b"{\"findings\": []}").expect("first document");
        assert_eq!(parser.documents().len(), 1);
        parser
            .push(b"\n{\"find")
            .expect("incomplete second document");
        assert_eq!(parser.documents().len(), 1);
        parser
            .push(b"ings\": [1]}")
            .expect("second document completes");
        assert_eq!(parser.documents().len(), 2);
        let documents = parser.finish().expect("stream is complete");
        assert_eq!(documents.len(), 2);
    }

    #[test]
    fn incomplete_stream_is_an_error() {
        let error = parse_stream(br#"{"findings": [{"rule": {"id": "x"#).expect_err("truncated");
        assert_eq!(error.code(), "KINGFISHER_INVALID_JSON");
    }

    #[test]
    fn empty_stdout_is_an_empty_stream() {
        assert!(parse_stream(b"  \n\t ")
            .expect("whitespace only")
            .is_empty());
    }

    #[test]
    fn coverage_takes_the_maximum_not_the_sum() {
        let first = serde_json::json!({"blobs_scanned": 32, "bytes_scanned": 8192});
        let second = serde_json::json!({
            "metadata": {"summary": {"blobs_scanned": 32, "bytes_scanned": 8192}}
        });
        let coverage = coverage_from_documents(&[first, second]);
        assert_eq!(coverage.blobs_scanned, 32);
        assert_eq!(coverage.bytes_scanned, 8192);
    }

    #[test]
    fn coverage_reads_all_three_shapes() {
        let audit = serde_json::json!({
            "audit": {"repositories": [{"stats": {"blobs_scanned": 7, "bytes_scanned": 70}}]}
        });
        assert_eq!(coverage_stat(&audit, "blobs_scanned"), 7);
        assert_eq!(coverage_stat(&audit, "bytes_scanned"), 70);

        let flat = serde_json::json!({"blobs_scanned": "11"});
        assert_eq!(coverage_stat(&flat, "blobs_scanned"), 11);
    }
}
