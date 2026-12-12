use akc_core::format_rfc3339;
use chrono::{TimeZone, Timelike, Utc};

fn utc() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 6, 10, 17, 42)
        .single()
        .expect("valid timestamp")
}

#[test]
fn whole_seconds_have_no_fractional_part() {
    assert_eq!(format_rfc3339(utc()), "2026-12-06T10:17:42+00:00");
}

#[test]
fn microseconds_are_always_six_digits() {
    let base = utc();
    assert_eq!(
        format_rfc3339(
            base.with_nanosecond(123_456_000)
                .expect("valid nanoseconds")
        ),
        "2026-12-06T10:17:42.123456+00:00"
    );
    assert_eq!(
        format_rfc3339(
            base.with_nanosecond(123_000_000)
                .expect("valid nanoseconds")
        ),
        "2026-12-06T10:17:42.123000+00:00"
    );
    assert_eq!(
        format_rfc3339(base.with_nanosecond(1_000).expect("valid nanoseconds")),
        "2026-12-06T10:17:42.000001+00:00"
    );
    assert_eq!(
        format_rfc3339(
            base.with_nanosecond(999_999_000)
                .expect("valid nanoseconds")
        ),
        "2026-12-06T10:17:42.999999+00:00"
    );
}

#[test]
fn sub_microsecond_precision_is_truncated_like_python() {
    // Python's isoformat() stores microseconds, so 1500 ns is 1 us.
    assert_eq!(
        format_rfc3339(utc().with_nanosecond(1_500).expect("valid nanoseconds")),
        "2026-12-06T10:17:42.000001+00:00"
    );
}

#[test]
fn does_not_emit_a_z_suffix() {
    let formatted = format_rfc3339(utc());
    assert!(formatted.ends_with("+00:00"));
    assert!(!formatted.ends_with('Z'));
}
