//! Streaming writer for the 22-column `candidates.csv` artifact.
//!
//! The field list is the verbatim 0.3.0 `report.CSV_FIELDS` tuple. Columns are
//! always written in this order; the caller may not customize them, because the
//! panel import and the `validate --input` reader treat the file positionally.

use std::borrow::Cow;
use std::io::{self, Write};

use akc_core::mask_key;
use akc_core::models::Candidate;

use crate::MaskPlan;

/// The fixed CSV header, in the exact 0.3.0 order.
pub const CSV_FIELDS: [&str; 22] = [
    "repo",
    "repo_source",
    "provider",
    "key_type",
    "status",
    "reasons",
    "raw_key",
    "fingerprint",
    "path",
    "line",
    "line_text",
    "scope",
    "blob_oid",
    "confidence",
    "match_reason",
    "is_canary",
    "validation_status",
    "validation_method",
    "quota_status",
    "quota_kind",
    "quota_raw",
    "discovery_query",
];

/// UTF-8 byte-order mark written by 0.3.0's `encoding="utf-8-sig"` output.
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// Write `candidates.csv` to `writer`.
///
/// The header is always written, even for an empty candidate list. The file is
/// byte-compatible with 0.3.0's `utf-8-sig` writer: it opens with a UTF-8 BOM
/// and every header/row line ends with CRLF. Values are escaped with
/// RFC 4180-style rules: a field containing `,`, `"`, `\r` or `\n` is quoted and
/// embedded quotes are doubled. `reasons` is joined with `;` and `is_canary` is
/// rendered as Python's `True`/`False`.
///
/// With `masked = true`, `raw_key` is replaced by [`akc_core::mask_key`] and
/// every occurrence of every candidate key in `line_text` is replaced by its
/// mask, longest key first. With `masked = false` nothing is retained and each
/// row is serialized as it is pulled from the iterator.
pub fn write_csv<'a, W, I>(writer: &mut W, rows: I, masked: bool) -> io::Result<()>
where
    W: Write + ?Sized,
    I: IntoIterator<Item = &'a Candidate>,
{
    if masked {
        // Longest-key-first masking needs every key, so the single-pass
        // iterator is walked once up front. Only references are retained.
        let rows: Vec<&Candidate> = rows.into_iter().collect();
        let plan = MaskPlan::new(&rows);
        write_bom(writer)?;
        write_header(writer)?;
        for candidate in rows {
            write_row(writer, candidate, true, &plan)?;
        }
    } else {
        let plan = MaskPlan::default();
        write_bom(writer)?;
        write_header(writer)?;
        for candidate in rows {
            write_row(writer, candidate, false, &plan)?;
        }
    }
    Ok(())
}

/// Write the single UTF-8 BOM that prefixes the CSV artifact.
fn write_bom<W: Write + ?Sized>(writer: &mut W) -> io::Result<()> {
    writer.write_all(&UTF8_BOM)
}

fn write_header<W: Write + ?Sized>(writer: &mut W) -> io::Result<()> {
    for (index, field) in CSV_FIELDS.iter().enumerate() {
        if index > 0 {
            writer.write_all(b",")?;
        }
        writer.write_all(field.as_bytes())?;
    }
    writer.write_all(b"\r\n")
}

fn write_row<W: Write + ?Sized>(
    writer: &mut W,
    candidate: &Candidate,
    masked: bool,
    plan: &MaskPlan,
) -> io::Result<()> {
    let raw_key: Cow<'_, str> = if masked {
        Cow::Owned(mask_key(&candidate.raw_key))
    } else {
        Cow::Borrowed(candidate.raw_key.as_str())
    };
    let line_text: Cow<'_, str> = if masked {
        plan.mask_line(&candidate.line_text)
    } else {
        Cow::Borrowed(candidate.line_text.as_str())
    };
    let reasons = candidate.reasons.join(";");
    let line = candidate.line.to_string();
    let confidence = crate::format_confidence(candidate.confidence);
    let is_canary = if candidate.is_canary { "True" } else { "False" };

    let fields: [&str; 22] = [
        candidate.repo.as_str(),
        candidate.repo_source.as_str(),
        candidate.provider.as_str(),
        candidate.key_type.as_str(),
        candidate.status.as_str(),
        reasons.as_str(),
        raw_key.as_ref(),
        candidate.fingerprint.as_str(),
        candidate.path.as_str(),
        line.as_str(),
        line_text.as_ref(),
        candidate.scope.as_str(),
        candidate.blob_oid.as_str(),
        confidence.as_str(),
        candidate.match_reason.as_str(),
        is_canary,
        candidate.validation_status.as_str(),
        candidate.validation_method.as_str(),
        candidate.quota_status.as_str(),
        candidate.quota_kind.as_str(),
        candidate.quota_raw.as_str(),
        candidate.discovery_query.as_str(),
    ];

    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            writer.write_all(b",")?;
        }
        write_field(writer, field)?;
    }
    writer.write_all(b"\r\n")
}

/// Write one CSV field, quoting it only when the CSV grammar requires it.
fn write_field<W: Write + ?Sized>(writer: &mut W, field: &str) -> io::Result<()> {
    let needs_quotes = field
        .bytes()
        .any(|byte| matches!(byte, b',' | b'"' | b'\n' | b'\r'));
    if !needs_quotes {
        return writer.write_all(field.as_bytes());
    }

    writer.write_all(b"\"")?;
    let bytes = field.as_bytes();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'"' {
            writer.write_all(&bytes[start..index])?;
            writer.write_all(b"\"\"")?;
            start = index + 1;
        }
    }
    writer.write_all(&bytes[start..])?;
    writer.write_all(b"\"")
}
