//! Timestamp formatting shared by API responses and `events.jsonl`.

use chrono::{DateTime, Utc};

/// Format an aware UTC timestamp exactly like Python's `datetime.isoformat()`.
///
/// 0.3.0 did not pin a timezone for JSON output: `datetime.now(timezone.utc)`
/// renders as `YYYY-MM-DDTHH:MM:SS+00:00`, and a non-zero microsecond part is
/// rendered with exactly six digits (`...T10:17:42.123000+00:00`). The
/// approved design (D23) requires byte compatibility, so:
///
/// * a whole second has no fractional part;
/// * any non-zero microsecond value always has six digits;
/// * the suffix is `+00:00` (not `Z`).
pub fn format_rfc3339(dt: DateTime<Utc>) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S");
    let micros = dt.timestamp_subsec_micros();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}
