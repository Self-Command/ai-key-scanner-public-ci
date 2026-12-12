use akc_core::{AppError, ErrorCode};

#[test]
fn error_codes_have_stable_upper_snake_strings() {
    let cases = [
        (ErrorCode::TokenMissing, "TOKEN_MISSING"),
        (ErrorCode::ApiRateLimited, "API_RATE_LIMITED"),
        (ErrorCode::CloneFailed, "CLONE_FAILED"),
        (ErrorCode::ScanTimeout, "SCAN_TIMEOUT"),
        (ErrorCode::KingfisherMissing, "KINGFISHER_MISSING"),
        (ErrorCode::KingfisherTimeout, "KINGFISHER_TIMEOUT"),
        (ErrorCode::KingfisherInvalidJson, "KINGFISHER_INVALID_JSON"),
        (ErrorCode::DbBusy, "DB_BUSY"),
        (ErrorCode::Internal, "INTERNAL"),
    ];
    assert_eq!(cases.len(), ErrorCode::ALL.len());
    for (index, (code, expected)) in cases.into_iter().enumerate() {
        assert_eq!(ErrorCode::ALL[index], code);
        assert_eq!(code.as_str(), expected);
        assert_eq!(code.to_string(), expected);
        assert_eq!(
            serde_json::to_string(&code).expect("error code serializes"),
            format!("\"{expected}\"")
        );
        let parsed: ErrorCode =
            serde_json::from_str(&format!("\"{expected}\"")).expect("error code parses");
        assert_eq!(parsed, code);
    }
}

#[test]
fn only_rate_limits_and_timeouts_are_retryable() {
    for code in ErrorCode::ALL {
        let expected = matches!(
            code,
            ErrorCode::ApiRateLimited | ErrorCode::ScanTimeout | ErrorCode::KingfisherTimeout
        );
        assert_eq!(code.is_retryable(), expected, "retry policy for {code}");
    }
}

#[test]
fn app_error_displays_code_and_message_without_leaking_a_source() {
    let error = AppError::new(ErrorCode::CloneFailed, "clone exited with status 128");
    assert_eq!(error.code, ErrorCode::CloneFailed);
    assert_eq!(error.code.as_str(), "CLONE_FAILED");
    assert_eq!(error.message, "clone exited with status 128");
    assert_eq!(
        error.to_string(),
        "CLONE_FAILED: clone exited with status 128"
    );
    assert!(!error.is_retryable());
    assert!(error.source.is_none());
}

#[test]
fn app_error_can_wrap_a_source() {
    let source = std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out");
    let error = AppError::new(ErrorCode::ScanTimeout, "scan budget exhausted").with_source(source);
    assert!(error.is_retryable());
    assert!(error.source.is_some());
    assert_eq!(
        std::error::Error::source(&error).map(ToString::to_string),
        Some("timed out".to_owned())
    );
}

#[test]
fn internal_is_a_convenience_constructor() {
    let error = AppError::internal("unexpected state");
    assert_eq!(error.code, ErrorCode::Internal);
    assert_eq!(error.to_string(), "INTERNAL: unexpected state");
}
