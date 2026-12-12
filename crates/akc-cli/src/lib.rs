//! The `gitee-key-scan` command-line application.
//!
//! The crate is split by responsibility:
//!
//! * [`args`] — the clap surface and the mapping onto [`akc_core::RunParams`];
//! * [`commands`] — subcommand dispatch, exit codes and terminal output;
//! * [`pipeline`] — the end-to-end HEAD pipeline (discovery, scan, state);
//! * [`events`] — the append-only `events.jsonl` ledger;
//! * [`report`] — the run artifacts (`candidates.csv`, `report.*`, `summary.json`);
//! * [`canary`] — the synthetic-repository self-check.
//!
//! The binary entry point in `src/main.rs` only parses the command line and
//! maps the returned exit code, so every behavior here is testable from
//! integration tests without spawning a process.

#![forbid(unsafe_code)]

pub mod args;
pub mod canary;
pub mod commands;
pub mod events;
pub mod pipeline;
pub mod report;

pub use pipeline::{
    DiscoveryPlan, PipelineConfig, PipelineError, PipelineOutcome, SearchBackend, run_discovery,
    run_head_pipeline, run_manual_pipeline, run_pipeline,
};
