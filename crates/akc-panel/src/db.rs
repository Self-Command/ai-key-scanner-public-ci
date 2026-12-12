//! PostgreSQL 16 connection pool and migrations for the panel.
//!
//! The panel owns a dedicated PostgreSQL database (`DESIGN.md` 6.2,
//! `SPEC.md` 9.2).  [`Db::connect`] builds the required pool (16 connections,
//! 10 s acquire timeout) and [`Db::migrate`] applies the append-only SQL in
//! `crates/akc-panel/migrations`.
//!
//! Migrations are embedded at compile time, so a deployed binary never depends
//! on the source tree at runtime.  The bookkeeping table is sqlx's own
//! `_sqlx_migrations`; it is not one of the 13 business tables.

use std::time::Duration;

use sqlx::migrate::{MigrateError, Migrator};
use sqlx::postgres::{PgPool, PgPoolOptions};
use thiserror::Error;
use tracing::info;

/// Connections kept in the panel pool (`SPEC.md` 9.2).
pub const MAX_CONNECTIONS: u32 = 16;

/// How long a caller waits for a pool connection (`SPEC.md` 9.2).
pub const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

/// Every migration in `crates/akc-panel/migrations`, embedded at compile time.
///
/// The directory is append-only: add `NNNN_description.sql`, never edit a
/// migration that has been released.
pub static MIGRATIONS: Migrator = sqlx::migrate!("./migrations");

/// Errors returned while opening or migrating the panel database.
#[derive(Debug, Error)]
pub enum DbError {
    /// No database URL was supplied (configuration mistake, not a DB failure).
    #[error("panel database URL is empty")]
    EmptyUrl,

    /// Connecting to PostgreSQL or running a query failed.
    #[error(transparent)]
    Database(#[from] sqlx::Error),

    /// A migration failed, or the database is at an incompatible version.
    #[error(transparent)]
    Migration(#[from] MigrateError),
}

/// A connected panel database.
///
/// Cloning a [`Db`] clones the underlying pool handle; it does not open new
/// connections.
#[derive(Debug, Clone)]
pub struct Db {
    pool: PgPool,
}

impl Db {
    /// Open a pool to `url` using the panel defaults.
    ///
    /// This only connects; call [`Db::migrate`] to create/upgrade the schema.
    pub async fn connect(url: &str) -> Result<Self, DbError> {
        if url.trim().is_empty() {
            return Err(DbError::EmptyUrl);
        }

        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect(url)
            .await?;

        info!(
            max_connections = MAX_CONNECTIONS,
            acquire_timeout_secs = ACQUIRE_TIMEOUT.as_secs(),
            "connected to panel database"
        );

        Ok(Self { pool })
    }

    /// The underlying connection pool.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Apply every pending migration in [`MIGRATIONS`].
    ///
    /// Idempotent: already-applied versions are recorded in `_sqlx_migrations`
    /// and skipped.  This corresponds to the `akc-panel migrate` command.
    pub async fn migrate(&self) -> Result<(), DbError> {
        MIGRATIONS.run(&self.pool).await?;

        info!(
            migrations = MIGRATIONS.iter().count(),
            "panel database migrations applied"
        );

        Ok(())
    }

    /// Close the pool, waiting for checked-out connections to be returned.
    pub async fn close(self) {
        self.pool.close().await;
    }
}
