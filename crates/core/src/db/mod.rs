//! SQLite database connection pool, migrations, and repository layer.

pub mod models;
pub mod repository;

use std::borrow::Cow;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;

use sqlx::migrate::{Migration, MigrationType, Migrator};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::error::CoreResult;

/// Builds the embedded SQLite migrator without compile-time directory canonicalization.
fn build_migrator() -> Migrator {
    let migrations = vec![Migration::new(
        1,
        Cow::Borrowed("initial"),
        MigrationType::Simple,
        Cow::Borrowed(include_str!("../../migrations/0001_initial.sql")),
        false,
    )];
    Migrator {
        migrations: Cow::Owned(migrations),
        ..Migrator::DEFAULT
    }
}

/// SQLite database handle backed by an asynchronous `sqlx::SqlitePool`.
#[derive(Debug, Clone)]
pub struct Database {
    pool: SqlitePool,
}

impl Database {
    /// Opens or creates a SQLite database file, enables WAL + foreign keys, and runs migrations.
    pub async fn connect(path: &Path) -> CoreResult<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(10));

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(options)
            .await?;

        build_migrator().run(&pool).await?;
        Ok(Self { pool })
    }

    /// Creates an isolated in-memory SQLite database (single connection) for unit tests.
    pub async fn connect_in_memory() -> CoreResult<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")?.foreign_keys(true);

        // Single connection prevents SQLite from spawning separate empty memory DBs per pool slot.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await?;

        build_migrator().run(&pool).await?;
        Ok(Self { pool })
    }

    /// Returns a reference to the underlying `SqlitePool`.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }
}
