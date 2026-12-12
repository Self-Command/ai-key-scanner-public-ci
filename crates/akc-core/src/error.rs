//! Stable, machine-readable errors shared by every crate.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Stable error codes emitted by the scanner and the panel API.
///
/// The string form is part of the operational contract: it is written to logs
/// and to `events.jsonl`, so it must never change even when user-facing text
/// does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    /// No Gitee token is available for an operation that requires one.
    #[serde(rename = "TOKEN_MISSING")]
    TokenMissing,
    /// Gitee answered with a rate-limit response after retries were exhausted.
    #[serde(rename = "API_RATE_LIMITED")]
    ApiRateLimited,
    /// A repository could not be cloned or fetched.
    #[serde(rename = "CLONE_FAILED")]
    CloneFailed,
    /// The scanner's own wall-clock budget expired.
    #[serde(rename = "SCAN_TIMEOUT")]
    ScanTimeout,
    /// The configured Kingfisher executable is missing or not runnable.
    #[serde(rename = "KINGFISHER_MISSING")]
    KingfisherMissing,
    /// Kingfisher exceeded its timeout and was killed.
    #[serde(rename = "KINGFISHER_TIMEOUT")]
    KingfisherTimeout,
    /// Kingfisher produced output that is not valid JSON.
    #[serde(rename = "KINGFISHER_INVALID_JSON")]
    KingfisherInvalidJson,
    /// The state database or panel database was busy after retries.
    #[serde(rename = "DB_BUSY")]
    DbBusy,
    /// Anything that does not have a more specific, stable code.
    #[serde(rename = "INTERNAL")]
    Internal,
}

impl ErrorCode {
    /// All known codes, in a stable declaration order.
    pub const ALL: [ErrorCode; 9] = [
        ErrorCode::TokenMissing,
        ErrorCode::ApiRateLimited,
        ErrorCode::CloneFailed,
        ErrorCode::ScanTimeout,
        ErrorCode::KingfisherMissing,
        ErrorCode::KingfisherTimeout,
        ErrorCode::KingfisherInvalidJson,
        ErrorCode::DbBusy,
        ErrorCode::Internal,
    ];

    /// The stable UPPER_SNAKE string for this code.
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::TokenMissing => "TOKEN_MISSING",
            ErrorCode::ApiRateLimited => "API_RATE_LIMITED",
            ErrorCode::CloneFailed => "CLONE_FAILED",
            ErrorCode::ScanTimeout => "SCAN_TIMEOUT",
            ErrorCode::KingfisherMissing => "KINGFISHER_MISSING",
            ErrorCode::KingfisherTimeout => "KINGFISHER_TIMEOUT",
            ErrorCode::KingfisherInvalidJson => "KINGFISHER_INVALID_JSON",
            ErrorCode::DbBusy => "DB_BUSY",
            ErrorCode::Internal => "INTERNAL",
        }
    }

    /// Whether the operation may be retried once with backoff.
    ///
    /// The retry policy is deliberately narrow (SPEC §5): rate limits and
    /// timeouts are retried, everything else is surfaced immediately.
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            ErrorCode::ApiRateLimited | ErrorCode::ScanTimeout | ErrorCode::KingfisherTimeout
        )
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error type used across crate boundaries.
///
/// The code is stable; `message` is user-facing and may change. The optional
/// source is boxed so that the error remains cheap to move and can wrap
/// `std::io::Error`, `serde_json::Error`, etc. without a cycle.
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct AppError {
    /// Stable machine-readable code.
    pub code: ErrorCode,
    /// Human-readable context. Must never contain a raw key, token or header.
    pub message: String,
    /// Underlying cause, when one exists.
    #[source]
    pub source: Option<Box<dyn std::error::Error + Send + Sync + 'static>>,
}

impl AppError {
    /// Build an error without an underlying cause.
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            source: None,
        }
    }

    /// Build an [`ErrorCode::Internal`] error.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Internal, message)
    }

    /// Attach an underlying cause.
    #[must_use]
    pub fn with_source(mut self, source: impl std::error::Error + Send + Sync + 'static) -> Self {
        self.source = Some(Box::new(source));
        self
    }

    /// Whether this error is covered by the single-retry policy.
    pub const fn is_retryable(&self) -> bool {
        self.code.is_retryable()
    }
}
