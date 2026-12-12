//! `gitee-key-scan` binary: the only executable entry point of the workspace.
//!
//! The command line is parsed by clap (usage errors exit with status 2); the
//! dispatcher in [`akc_cli::commands`] owns the 0/1/2/3 exit-code contract.

#![forbid(unsafe_code)]

use std::process::ExitCode;

use akc_cli::{args, commands};
use clap::Parser;

fn main() -> ExitCode {
    init_tracing();
    let cli = args::Cli::parse();
    ExitCode::from(commands::run(cli))
}

/// Initialize `tracing`; `RUST_LOG` overrides the default `info` filter.
fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}
