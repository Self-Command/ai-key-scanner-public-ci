//! Stable error taxonomy for the Gitee access layer.
//!
//! Status codes are classified once, in [`GiteeError`], so that callers never
//! have to remember Gitee's quirks:
//!
//! | Response | Variant | Retried by the client |
//! |---|---|---|
//! | HTTP 401 | [`GiteeError::Auth`] | no |
//! | HTTP 403 without a rate-limit hint | [`GiteeError::Auth`] | no |
//! | HTTP 403 with `Retry-After` or a rate-limit body | [`GiteeError::RateLimited`] | yes |
//! | HTTP 429 | [`GiteeError::RateLimited`] | yes |
//! | HTTP 5xx | [`GiteeError::Status`] | yes |
//! | other non-2xx | [`GiteeError::Status`] | no |
//! | transport/timeout | [`GiteeError::Http`] | yes |
//! | malformed JSON/shape | [`GiteeError::Parse`] | no |
//! | missing token | [`GiteeError::TokenMissing`] | no |
//! | invalid local argument | [`GiteeError::InvalidArgument`] | no |

use std::time::Duration;

use thiserror::Error;

/// Errors returned by [`crate::GiteeClient`].
///
/// Every variant carries enough context to decide whether the whole
/// repository should be retried at a higher layer. Raw tokens are never part
/// of a message.
#[derive(Debug, Error)]
pub enum GiteeError {
    /// The request could not be completed at the transport level.
    ///
    /// This covers DNS failures, connection resets and request timeouts.
    #[error("gitee request failed: {0}")]
    Http(#[from] reqwest::Error),

    /// A helper process (the widget `curl` transport) could not be run.
    #[error("gitee curl transport failed: {0}")]
    Transport(String),

    /// Gitee answered with a non-success status that is neither an
    /// authentication failure nor a rate limit.
    #[error("gitee returned HTTP {status}: {body}")]
    Status {
        /// HTTP status code.
        status: u16,
        /// Truncated and token-redacted response body.
        body: String,
    },

    /// Gitee rejected the credentials (401, or a 403 without rate-limit hints).
    #[error("gitee authentication failed with HTTP {status}: {body}")]
    Auth {
        /// HTTP status code.
        status: u16,
        /// Truncated and token-redacted response body.
        body: String,
    },

    /// Gitee rate-limited the client and the retry budget is exhausted.
    #[error("gitee rate limited the client with HTTP {status} after {attempts} attempt(s)")]
    RateLimited {
        /// HTTP status code, normally 429 (403 when it carried
        /// `Retry-After`).
        status: u16,
        /// Last observed `Retry-After` value, when the server sent one.
        retry_after: Option<Duration>,
        /// Number of attempts made, including the first one.
        attempts: u32,
    },

    /// The response body was not the JSON shape the endpoint promises.
    #[error("gitee response parse error: {0}")]
    Parse(String),

    /// An operation that requires credentials was attempted without a token.
    #[error("gitee token missing: set GITEE_TOKEN or [gitee].token")]
    TokenMissing,

    /// A local argument was invalid (for example a malformed `owner/repo`).
    ///
    /// No request is sent for this variant.
    #[error("invalid gitee request argument: {0}")]
    InvalidArgument(String),
}

impl GiteeError {
    /// Whether a higher layer may retry the operation when it also sees this
    /// error.
    ///
    /// The client already retries transient failures internally; this reports
    /// the category, not whether another attempt is guaranteed to help. A
    /// request-builder error is a local bug and is never retryable.
    pub fn is_retryable(&self) -> bool {
        match self {
            GiteeError::Http(error) => !error.is_builder(),
            GiteeError::RateLimited { .. } => true,
            GiteeError::Transport(_) => false,
            _ => false,
        }
    }
}
