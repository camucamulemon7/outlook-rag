//! Canonical SQLite schema, OS file locks, and paired SQLite/LanceDB publication.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lancedb::Table;
use rusqlite::Connection;

use crate::attachments;
use crate::error::{AppError, Result};
use crate::mail_metadata;
use crate::settings::Config;
use crate::storage;
use crate::threads;

/// RAII exclusive OS file lock matching Python `filelock.FileLock`.
pub struct FileLockGuard {
    file: File,
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

/// Acquire an exclusive file lock with a polling timeout (`timeout == 0` tries once).
pub fn acquire_file_lock(path: &Path, timeout: Duration) -> Result<FileLockGuard> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;

    let deadline = Instant::now() + timeout;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(FileLockGuard { file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(AppError::Busy);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(AppError::Io(e));
            }
        }
    }
}

pub fn mutation_lock(cfg: &Config) -> Result<FileLockGuard> {
    let root = Path::new(&cfg.data_dir);
    std::fs::create_dir_all(root)?;
    acquire_file_lock(&root.join("mutation.lock"), Duration::from_secs(1))
}

pub fn reader_lock(cfg: &Config) -> Result<FileLockGuard> {
    let root = Path::new(&cfg.data_dir);
    acquire_file_lock(&root.join("reader.lock"), Duration::from_secs(30))
}

/// Pin a LanceDB `Table` handle to the exact `vector_version` recorded in SQLite.
pub async fn pin_vectors(sql: &Connection, table: &Table) -> Result<u64> {
    let raw: String = sql
        .query_row(
            "SELECT value FROM state WHERE key='vector_version'",
            [],
            |r| r.get(0),
        )
        .map_err(|_| {
            AppError::value(
                "Index publication marker missing. Run rebuild-vectors with the matching settings.",
            )
        })?;
    let version: u64 = raw.parse().map_err(|_| {
        AppError::value(
            "Index publication marker missing. Run rebuild-vectors with the matching settings.",
        )
    })?;
    table.checkout(version).await?;
    Ok(version)
}

/// Record the current LanceDB table version inside an active SQLite transaction.
pub async fn publish_vectors(sql: &Connection, table: &Table) -> Result<()> {
    let version = table.version().await?;
    sql.execute(
        "INSERT OR REPLACE INTO state VALUES ('vector_version', ?)",
        [version.to_string()],
    )?;
    Ok(())
}

/// Acquire `reader_lock`, open a SQLite read transaction, refresh table handle if rebuilt,
/// and pin the LanceDB version to match SQLite.
pub struct IndexedSnapshot<'a> {
    _lock: FileLockGuard,
    sql: &'a Connection,
    pub table: Table,
}

impl<'a> Drop for IndexedSnapshot<'a> {
    fn drop(&mut self) {
        let _ = self.sql.execute_batch("ROLLBACK");
    }
}

pub async fn begin_indexed_snapshot<'a>(
    sql: &'a Connection,
    table: &Table,
    cfg: &Config,
) -> Result<IndexedSnapshot<'a>> {
    let lock = reader_lock(cfg)?;
    sql.execute_batch("BEGIN")?;
    let res: Result<Table> = async {
        let expected_name = storage::table_name(sql)?;
        let active_table = if table.name() != expected_name {
            storage::current_table(sql, cfg).await?
        } else {
            table.clone()
        };
        pin_vectors(sql, &active_table).await?;
        Ok(active_table)
    }
    .await;
    match res {
        Ok(active_table) => Ok(IndexedSnapshot {
            _lock: lock,
            sql,
            table: active_table,
        }),
        Err(e) => {
            let _ = sql.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

/// Serialized writer wrapper: recover uncommitted LanceDB versions before mutating,
/// and restore checkout on error.
pub async fn prepare_vector_publication(sql: &Connection, table: &Table) -> Result<u64> {
    let published = pin_vectors(sql, table).await?;
    table.checkout_latest().await?;
    let latest = table.version().await?;
    if latest != published {
        table.checkout(published).await?;
        table.restore().await?;
    }
    Ok(published)
}

pub async fn finish_vector_publication(
    sql: &Connection,
    table: &Table,
    published: u64,
    ok: bool,
) -> Result<()> {
    if ok {
        pin_vectors(sql, table).await?;
    } else {
        let _ = table.checkout(published).await;
    }
    Ok(())
}

/// Open (and initialize if needed) SQLite + LanceDB store matching Python `database.open_store`.
pub async fn open_store(cfg: &Config) -> Result<(Connection, Table)> {
    let root = PathBuf::from(&cfg.data_dir);
    std::fs::create_dir_all(&root)?;
    let sql = Connection::open(root.join("metadata.sqlite"))?;
    sql.busy_timeout(Duration::from_secs(30))?;
    let table = initialize_store(cfg, &sql, &root).await?;
    Ok((sql, table))
}

async fn initialize_store(cfg: &Config, sql: &Connection, root: &Path) -> Result<Table> {
    sql.execute_batch("PRAGMA journal_mode=WAL;")?;
    sql.execute_batch(
        "CREATE TABLE IF NOT EXISTS emails (
          id TEXT PRIMARY KEY, entry_id TEXT NOT NULL, store_id TEXT NOT NULL,
          folder TEXT NOT NULL, subject TEXT, sender TEXT, recipients TEXT,
          received TEXT, modified TEXT, body TEXT, conversation_id TEXT, indexed_at TEXT);
        CREATE INDEX IF NOT EXISTS emails_folder ON emails(folder);
        CREATE TABLE IF NOT EXISTS chunks (id TEXT PRIMARY KEY, email_id TEXT NOT NULL, position INTEGER, text TEXT);
        CREATE INDEX IF NOT EXISTS chunks_email_position ON chunks(email_id, position);
        CREATE TABLE IF NOT EXISTS identifiers(identifier TEXT,chunk_id TEXT,PRIMARY KEY(identifier,chunk_id));
        CREATE INDEX IF NOT EXISTS identifiers_chunk ON identifiers(chunk_id);
        CREATE INDEX IF NOT EXISTS emails_received_date ON emails(substr(received,1,10));
        CREATE VIRTUAL TABLE IF NOT EXISTS lexical USING fts5(chunk_id UNINDEXED, terms);
        CREATE TABLE IF NOT EXISTS state (key TEXT PRIMARY KEY, value TEXT);
        CREATE TABLE IF NOT EXISTS embedding_cache (hash TEXT PRIMARY KEY, vector BLOB NOT NULL, terms TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS embedding_pending (email_id TEXT, hash TEXT, PRIMARY KEY(email_id, hash));
        CREATE TABLE IF NOT EXISTS query_cache (hash TEXT PRIMARY KEY, vector BLOB NOT NULL, last_used REAL NOT NULL);
        CREATE TABLE IF NOT EXISTS sync_seen (scan_key TEXT, mail_id TEXT, PRIMARY KEY(scan_key, mail_id));
        CREATE TABLE IF NOT EXISTS sync_failures (mail_id TEXT PRIMARY KEY, entry_id TEXT, store_id TEXT,
          folder TEXT, modified TEXT, attempts INTEGER NOT NULL, error_type TEXT, next_retry REAL, last_failed REAL);
        CREATE TABLE IF NOT EXISTS entry_aliases (session TEXT, store_id TEXT, short_id TEXT, received TEXT,
          canonical_id TEXT, last_used REAL, PRIMARY KEY(session,store_id,short_id,received));
        CREATE TABLE IF NOT EXISTS sync_failure_details (mail_id TEXT PRIMARY KEY,error_detail TEXT,last_failed REAL);
        CREATE TRIGGER IF NOT EXISTS remove_sync_failure_details AFTER DELETE ON sync_failures
            BEGIN DELETE FROM sync_failure_details WHERE mail_id=OLD.mail_id; END;
        CREATE INDEX IF NOT EXISTS emails_conversation_order ON emails(store_id,conversation_id,received,id);",
    )?;

    threads::initialize(sql)?;
    mail_metadata::initialize(sql)?;
    attachments::initialize(sql)?;

    let date_schema: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='outlook_date_schema'",
            [],
            |r| r.get(0),
        )
        .ok();
    if date_schema.is_none() {
        let has_email: Option<i64> = sql
            .query_row("SELECT 1 FROM emails LIMIT 1", [], |r| r.get(0))
            .ok();
        if has_email.is_some() {
            sql.execute("DELETE FROM state WHERE key LIKE 'sync:%'", [])?;
            sql.execute("DELETE FROM sync_seen", [])?;
            sql.execute(
                "INSERT OR REPLACE INTO state VALUES ('outlook_dates_need_rescan','1')",
                [],
            )?;
        }
        sql.execute("INSERT INTO state VALUES ('outlook_date_schema','2')", [])?;
    }

    let identity = cfg.index_identity()?;
    let previous: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='embedding_identity'",
            [],
            |r| r.get(0),
        )
        .ok();
    if let Some(prev) = previous
        && prev != identity
    {
        return Err(AppError::value(
            "Index configuration changed. Use a new data_dir and re-index.",
        ));
    }
    sql.execute(
        "INSERT OR IGNORE INTO state VALUES ('embedding_identity', ?)",
        [&identity],
    )?;

    let vectors_dir = root.join("vectors");
    std::fs::create_dir_all(&vectors_dir)?;
    let db = lancedb::connect(vectors_dir.to_string_lossy().as_ref())
        .execute()
        .await?;
    let tbl_name = storage::table_name(sql)?;
    let table = match db.open_table(&tbl_name).execute().await {
        Ok(t) => t,
        Err(lancedb::Error::TableNotFound { .. }) => {
            let schema = storage::arrow_schema(cfg.vector_dimensions()?);
            let created = db.create_empty_table(&tbl_name, schema).execute().await?;
            let has_chunks: Option<i64> = sql
                .query_row("SELECT 1 FROM chunks LIMIT 1", [], |r| r.get(0))
                .ok();
            if has_chunks.is_none() {
                sql.execute(
                    "INSERT OR REPLACE INTO state VALUES ('vector_metadata', '1')",
                    [],
                )?;
                sql.execute(
                    "INSERT OR REPLACE INTO state VALUES ('identifiers_ready', '1')",
                    [],
                )?;
            }
            created
        }
        Err(e) => return Err(e.into()),
    };

    let _rlock = reader_lock(cfg)?;
    let version = table.version().await?;
    sql.execute(
        "INSERT OR IGNORE INTO state VALUES ('vector_version', ?)",
        [version.to_string()],
    )?;
    pin_vectors(sql, &table).await?;
    Ok(table)
}
