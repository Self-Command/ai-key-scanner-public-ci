//! Panel crate: the axum HTTP API and its PostgreSQL persistence.
//!
//! The HTTP layer is split by concern:
//!
//! * [`app`] — configuration, shared state, router, health and the CSRF/host
//!   guard;
//! * [`auth`] — Argon2 login, signed session cookies and the login throttle;
//! * [`runs`] — the runs API, downloads and the scan-process launcher;
//! * [`sse`] — the realtime broker and both SSE streams;
//! * [`store`] — the persistence traits and their PostgreSQL implementation;
//! * [`memory`] — a complete in-memory store for tests;
//! * [`dashboard`], [`findings`], [`repositories`], [`keywords`], [`meta`],
//!   [`settings`], [`audit`], [`schedule`], [`validations`], [`revalidation`] —
//!   the 0.3.0 API surface (Task 5.5-5.7);
//! * [`ingest`] — incremental `events.jsonl` ingest and `partial` classification
//!   (Task 5.4);
//! * [`import`] — the 0.3.0 SQLite to PostgreSQL importer (Task 5.2);
//! * [`crypto`] — Fernet re-encryption and key masking.
//!
//! [`app::build_router`] is the seam used by the integration tests; the tests
//! never start a scan and never require PostgreSQL (`SPEC.md` 14).  Schema and
//! pool access live in [`db`]; the schema itself is the append-only SQL under
//! `crates/akc-panel/migrations`.

#![forbid(unsafe_code)]
// The findings payload is a 42-field object plus source_info; the json!#[allow(clippy::all)]
// expansion needs a deeper macro recursion budget than the default 128.
#![recursion_limit = "512"]

pub mod app;
pub mod audit;
pub mod auth;
pub mod crypto;
pub mod dashboard;
pub mod db;
pub mod evidence;
pub mod findings;
pub mod import;
pub mod ingest;
pub mod keyword_feedback;
pub mod keywords;
pub mod memory;
pub mod meta;
pub mod pipeline;
pub mod repositories;
pub mod revalidation;
pub mod runs;
pub mod schedule;
pub mod settings;
pub mod sse;
pub mod store;
pub mod validations;

pub use app::{
    ApiError, ApiJson, ApiQuery, ApiResult, AppState, PanelConfig, StoreSet, build_router, serve,
};
pub use auth::{CurrentUser, PanelSession, SessionManager};
pub use memory::MemoryStore;
pub use runs::{LaunchContext, LaunchError, Launched, RunLauncher, RunView, ScanRequest};
pub use sse::{Message, Realtime};
pub use store::{AuditStore, AuthStore, PanelStore, PostgresStore, RunStore};
