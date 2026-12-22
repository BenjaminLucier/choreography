//! The SQLite file: opening it, and bringing its schema up to date.

use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};

use crate::config;

/// How long a writer waits for another's lock before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Opens the board's database, creating the file when it isn't there, in WAL mode with foreign
/// keys on, and runs the migrations the binary carries.
pub(crate) async fn open(path: &Path) -> Result<SqlitePool> {
    if path == config::default_db()
        && let Some(directory) = path.parent()
    {
        create_private_dir(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        // Safe in WAL mode: a crash can lose the last commits, never corrupt the file.
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT);
    connect(options)
        .await
        .with_context(|| format!("opening the database {}", path.display()))
}

/// Opens a database that `serve` has already opened: it is not created, migrated or rebuilt.
pub(crate) async fn attach(path: &Path) -> Result<SqlitePool> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(BUSY_TIMEOUT);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .with_context(|| format!("opening the database {}", path.display()))
}

/// A directory of the user's data, for the user alone when this makes it.
pub(crate) fn create_private_dir(directory: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
}

async fn connect(options: SqliteConnectOptions) -> Result<SqlitePool> {
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await?;
    make_vacuum_incremental(&pool).await?;
    sqlx::migrate!().run(&pool).await?;
    Ok(pool)
}

/// SQLite's incremental auto-vacuum (`incremental_vacuum` after retention gives the space back,
/// so the file doesn't only grow). The mode is part of the file: it is only changed before any
/// table exists or by rebuilding the file with `vacuum`. A new file is empty and a database from
/// before this setting has tables, and the same two statements fix both: the rebuild of an empty
/// file is free, and an older file pays for it once, on the first start after the upgrade.
async fn make_vacuum_incremental(pool: &SqlitePool) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let mode = sqlx::query_scalar!(r#"pragma auto_vacuum"#)
        .fetch_one(&mut *conn)
        .await
        .context("reading the vacuum mode")?;
    if mode != Some(INCREMENTAL) {
        sqlx::query!("pragma auto_vacuum = incremental")
            .execute(&mut *conn)
            .await
            .context("setting the vacuum mode")?;
        sqlx::query!("vacuum")
            .execute(&mut *conn)
            .await
            .context("rebuilding the database for incremental vacuum")?;
    }
    Ok(())
}

/// What `pragma auto_vacuum` reads when the mode is incremental (0 is none, 1 is full).
const INCREMENTAL: i64 = 2;

#[cfg(test)]
mod tests {
    use sqlx::SqliteConnection;

    use super::{INCREMENTAL, open};

    async fn vacuum_mode(conn: &mut SqliteConnection) -> Option<i64> {
        sqlx::query_scalar!(r#"pragma auto_vacuum"#)
            .fetch_one(conn)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_new_database_vacuums_incrementally() {
        let dir = tempfile::tempdir().unwrap();
        let pool = open(&dir.path().join("board.db")).await.unwrap();
        // Every connection of the pool reads the file's own mode.
        let mut first = pool.acquire().await.unwrap();
        let mut second = pool.acquire().await.unwrap();
        assert_eq!(vacuum_mode(&mut first).await, Some(INCREMENTAL));
        assert_eq!(vacuum_mode(&mut second).await, Some(INCREMENTAL));
    }

    #[tokio::test]
    async fn a_database_made_without_it_is_rebuilt_on_open_and_keeps_its_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("board.db");
        let pool = open(&path).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        // Put the file back as one from before this setting: no auto-vacuum, with a row in it.
        sqlx::query!("pragma auto_vacuum = none")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query!("vacuum").execute(&mut *conn).await.unwrap();
        sqlx::query!(
            r#"insert into "retired_member_id" ("id", "retired_at")
               values ('m_aaaaaa', '2026-12-17T10:00:00Z')"#
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        assert_eq!(vacuum_mode(&mut conn).await, Some(0));
        drop(conn);
        pool.close().await;

        let pool = open(&path).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(vacuum_mode(&mut conn).await, Some(INCREMENTAL));
        let kept = sqlx::query_scalar!(r#"select count(*) from "retired_member_id""#)
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(kept, 1);
    }
}
