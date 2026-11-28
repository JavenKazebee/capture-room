//! The node's SQLite database. Every instance has the same schema
//! (`node/migrations/`), controller or not. Recording sessions copy in the
//! names and formats they used, so history survives renames and deletes.
//!
//! One submodule per group of tables, all re-exported here, so callers just
//! use `db::`. The `*_SELECT` column lists are spliced into queries with
//! `format!`, which sqlx only accepts wrapped in `AssertSqlSafe`. That holds
//! because they are constants: every value from outside still goes through
//! `.bind()`.

use anyhow::{Context, Result};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqliteSynchronous},
    SqlitePool,
};
use std::path::Path;
use std::time::Duration;
use tracing::info;

mod benchmarks;
mod config;
mod nodes;
mod playout;
mod presets;
mod replay;
mod schedules;
mod sessions;
mod sources;

pub use benchmarks::*;
pub use config::*;
pub use nodes::*;
pub use playout::*;
pub use presets::*;
pub use replay::*;
pub use schedules::*;
pub use sessions::*;
pub use sources::*;

fn connect_options(db_path: &Path) -> SqliteConnectOptions {
    // By filename: `from_str` would parse the path as a URL, percent-decoding
    // it and cutting it at `?`.
    SqliteConnectOptions::new()
        .filename(db_path)
        // Preset outputs cascade-delete with their preset.
        .foreign_keys(true)
        // The service, the CLI and the app opened from the desktop all open
        // this file: readers don't block the writer, and a busy one waits.
        .journal_mode(SqliteJournalMode::Wal)
        // Under WAL this still never corrupts the file; a power cut can only
        // lose the last commits, and saves an fsync per commit.
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(5))
}

/// Open this node's database, creating and migrating it as needed.
pub async fn init(db_path: &Path) -> Result<SqlitePool> {
    let pool = SqlitePool::connect_with(connect_options(db_path).create_if_missing(true))
        .await
        .context("open sqlite")?;

    let migrator = sqlx::migrate!("./migrations");
    refuse_changed_migrations(&pool, &migrator, db_path).await?;
    migrator.run(&pool).await.context("run migrations")?;

    info!(path = %db_path.display(), "database ready");
    Ok(pool)
}

/// Open another process's database (the installed service's, from the CLI or
/// the app opened from the desktop) as it is: its node migrates it, maybe
/// right now, and another build's migrations would leave it one that node
/// can't open.
pub async fn open_existing(db_path: &Path) -> Result<SqlitePool> {
    SqlitePool::connect_with(connect_options(db_path))
        .await
        .with_context(|| format!("open {}", db_path.display()))
}

/// sqlx refuses a database with an applied migration that has since changed
/// or gone, with "previously applied but has been modified" (or "is
/// missing"); say what it is and what to do instead. `0001_schema.sql` was
/// rewritten for 0.2, so 0.1 databases have another migration 1. The next
/// release's migration is edited until it ships, so a development build's
/// database can have another (or older, since folded) one.
async fn refuse_changed_migrations(
    pool: &SqlitePool,
    migrator: &sqlx::migrate::Migrator,
    db_path: &Path,
) -> Result<()> {
    let applied: Vec<(i64, Vec<u8>)> =
        match sqlx::query_as("SELECT version, checksum FROM _sqlx_migrations")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => rows,
            // A new database: no migrations table yet.
            Err(_) => return Ok(()),
        };
    for (version, checksum) in applied {
        let same = migrator
            .iter()
            .any(|m| m.version == version && *m.checksum == checksum);
        if same {
            continue;
        }
        let from = if version == 1 {
            "Capture Room 0.1 or a development build before 0.2"
        } else {
            "a development build"
        };
        anyhow::bail!(
            "{} is from {from}, which this version can't upgrade: move it aside or \
             delete it, and the node starts with a new database",
            db_path.display()
        );
    }
    Ok(())
}

/// Run a `DELETE ... WHERE <key> = ?` for `id`: whether it removed a row.
async fn delete_one(pool: &SqlitePool, sql: &'static str, id: &str) -> Result<bool> {
    let res = sqlx::query(sql).bind(id).execute(pool).await?;
    Ok(res.rows_affected() > 0)
}

/// A new, migrated database in the temp dir, named for the test.
#[cfg(test)]
async fn fresh(name: &str) -> (SqlitePool, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("capture-room-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    (init(&path).await.unwrap(), path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn refuses_a_database_from_before_the_baseline() {
        let path = std::env::temp_dir().join(format!("capture-room-old-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = init(&path).await.unwrap();
        pool.close().await;
        // Opening it again is fine.
        let pool = init(&path).await.unwrap();

        // 0.1's 0001_schema.sql had another checksum.
        sqlx::query("UPDATE _sqlx_migrations SET checksum = x'00' WHERE version = 1")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let err = init(&path).await.unwrap_err().to_string();
        assert!(err.contains("Capture Room 0.1"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    /// The next release's migration is edited until it ships, and older ones
    /// were folded into it: a development build's database has a migration
    /// this build doesn't.
    #[tokio::test]
    async fn refuses_a_development_database() {
        let path = std::env::temp_dir().join(format!("capture-room-dev-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let pool = init(&path).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
             VALUES (99, 'folded', TRUE, x'00', 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;
        let err = init(&path).await.unwrap_err().to_string();
        assert!(err.contains("a development build"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn open_existing_neither_creates_nor_migrates() {
        let path =
            std::env::temp_dir().join(format!("capture-room-other-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(open_existing(&path).await.is_err());
        assert!(!path.exists());

        let pool = init(&path).await.unwrap();
        // As if it were from a build with none of this one's migrations.
        sqlx::query("DELETE FROM _sqlx_migrations")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let pool = open_existing(&path).await.unwrap();
        let applied: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(applied, 0);
        pool.close().await;
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn opens_the_path_as_given_in_wal_mode() {
        let dir = std::env::temp_dir().join(format!("capture-room-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // A URL parser would decode `%41` and cut at `#` or `?`; Windows
        // forbids `?` in file names.
        let name = if cfg!(windows) {
            "a%41b#c.db"
        } else {
            "a%41b#c?mode=ro.db"
        };
        let pool = init(&dir.join(name)).await.unwrap();
        let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(mode, "wal");
        pool.close().await;
        // SQLite removes `-wal` and `-shm` only if the last connection to
        // close sees no other open, and the pool closes its connections
        // concurrently.
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|f| !f.ends_with("-wal") && !f.ends_with("-shm"))
            .collect();
        assert_eq!(files, [name]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
