//! Domain types, configuration, errors, masking and time formatting for
//! ai-key-scanner.
//!
//! This crate is IO-free: it must not depend on the network, database,
//! filesystem, process spawning or clock-related side effects beyond `chrono`.
//! The only clock read is [`events::Event::to_json_line`], which stamps an
//! event at serialization time; deterministic callers use
//! [`events::Event::to_json_line_at`].

#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod events;
pub mod fingerprint;
pub mod mask;
pub mod models;
pub mod time;

pub use config::{
    RunParams, API_HEAD_MAX_FILES, DEFAULT_KINGFISHER_BIN, DEFAULT_MAX_FILE_BYTES, DEV_PEPPER,
    GITEE_HOST, KINGFISHER_VERSION,
};
pub use error::{AppError, ErrorCode};
pub use events::{Event, FindingPayload};
pub use fingerprint::{fingerprint, resolve_pepper, FINGERPRINT_HEX_LEN};
pub use mask::mask_key;
pub use models::{
    is_dropped_status, Candidate, HeadMode, LargeRepoMode, OutputFormat, RepoInfo, RepoStatus,
    RunStatus, ScanMode, ScanStats, DROPPED_STATUSES,
};
pub use time::format_rfc3339;
