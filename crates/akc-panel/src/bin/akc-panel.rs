//! `akc-panel` binary: serve, migrate, create-admin and the legacy importer.
//!
//! `DESIGN.md` 6.2 names `akc-panel migrate` as the schema command; the same
//! binary serves the API (`akc-panel serve`, `0.0.0.0:8000`), bootstraps the
//! first login (`akc-panel create-admin`) and imports a 0.3.0 SQLite panel
//! database (`akc-panel import-legacy`).

use std::path::PathBuf;

use akc_panel::app::PanelConfig;
use akc_panel::db::Db;
use akc_panel::import::{ImportOptions, import_legacy};
use clap::{Parser, Subcommand};

/// Panel API, schema and import commands.
#[derive(Debug, Parser)]
#[command(name = "akc-panel", version, about = "Gitee Key Scanner panel API")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve the panel API (default `0.0.0.0:8000`).
    Serve,
    /// Apply the embedded PostgreSQL migrations and exit.
    Migrate,
    /// Create or update the panel login.
    CreateAdmin {
        /// Login name (0.3.0 default `admin`).
        #[arg(long, default_value = "admin")]
        username: String,
    },
    /// Import a 0.3.0 SQLite panel database into PostgreSQL.
    ImportLegacy {
        /// Path of the 0.3.0 `panel.db`.
        #[arg(long)]
        source: PathBuf,
        /// 0.3.0 `secret_key`; defaults to `PANEL_OLD_SECRET_KEY`.
        #[arg(long)]
        old_secret: Option<String>,
        /// Current `secret_key`; defaults to the panel environment.
        #[arg(long)]
        new_secret: Option<String>,
    },
    /// Re-run the candidate policy on findings already stored in PostgreSQL.
    Reclassify {
        /// Only this run id; omitted means every finding.
        #[arg(long)]
        run_id: Option<String>,
    },
}

fn env_first(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

fn database_url() -> String {
    env_first(&[
        "AKC_PANEL_DATABASE_URL",
        "PANEL_DATABASE_URL",
        "DATABASE_URL",
    ])
    .unwrap_or_default()
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();
    match run(cli.command).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(command: Command) -> Result<(), Box<dyn std::error::Error>> {
    match command {
        Command::Serve => {
            akc_panel::app::serve().await?;
        }
        Command::Migrate => {
            let config = PanelConfig::from_env()?;
            let db = Db::connect(&database_url()).await?;
            db.migrate().await?;
            tracing::info!(runs_dir = %config.runs_dir.display(), "panel schema is current");
        }
        Command::CreateAdmin { username } => {
            let password = env_first(&["AKC_PANEL_ADMIN_PASSWORD", "PANEL_ADMIN_PASSWORD"])
                .ok_or("PANEL_ADMIN_PASSWORD (or AKC_PANEL_ADMIN_PASSWORD) is required")?;
            let hash = akc_panel::auth::hash_password(&password)
                .map_err(|error| format!("failed to hash the password: {error}"))?;
            let db = Db::connect(&database_url()).await?;
            akc_panel::pipeline::bootstrap::upsert_admin(db.pool(), &username, &hash).await?;
            println!("admin user '{username}' is ready");
        }
        Command::ImportLegacy {
            source,
            old_secret,
            new_secret,
        } => {
            let old_secret = old_secret
                .or_else(|| env_first(&["AKC_PANEL_OLD_SECRET_KEY", "PANEL_OLD_SECRET_KEY"]))
                .ok_or("the old secret key is required (--old-secret or PANEL_OLD_SECRET_KEY)")?;
            let new_secret = new_secret
                .or_else(|| env_first(&["AKC_PANEL_SECRET_KEY", "PANEL_SECRET_KEY"]))
                .ok_or("the current secret key is required (--new-secret or PANEL_SECRET_KEY)")?;
            let db = Db::connect(&database_url()).await?;
            db.migrate().await?;
            let report = import_legacy(
                &ImportOptions {
                    source,
                    old_secret,
                    new_secret,
                },
                db.pool(),
            )
            .await?;
            for table in &report.tables {
                println!(
                    "{:<18} imported={:<6} skipped={:<6} errors={}",
                    table.table, table.imported, table.skipped, table.errors
                );
            }
            println!(
                "total imported={} skipped={} errors={}",
                report.imported(),
                report.skipped(),
                report.errors()
            );
        }
        Command::Reclassify { run_id } => {
            let secret = env_first(&["AKC_PANEL_SECRET_KEY", "PANEL_SECRET_KEY"])
                .ok_or("PANEL_SECRET_KEY is required to decrypt findings")?;
            let db = Db::connect(&database_url()).await?;
            let changed = akc_panel::ingest::reclassify_findings(
                db.pool(),
                &akc_panel::crypto::Sealer::new(&secret),
                run_id.as_deref(),
            )
            .await?;
            println!("reclassified findings={changed}");
        }
    }
    Ok(())
}
