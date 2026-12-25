//! Read-only first-use index readiness checks; never creates files or opens LanceDB.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use crate::error::{AppError, Result};
use crate::settings::Config;

pub fn metadata_initialized(sql: &Connection) -> Result<bool> {
    let mut stmt = sql.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let tables: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<_, _>>()?;

    let identity: Option<String> = if tables.contains("state") {
        sql.query_row(
            "SELECT value FROM state WHERE key='embedding_identity'",
            [],
            |row| row.get(0),
        )
        .ok()
    } else {
        None
    };

    if let Some(ref raw) = identity {
        let parsed: Value = serde_json::from_str(raw).map_err(|_| {
            AppError::value("Invalid cached embedding identity; repair the selected index.")
        })?;
        if !parsed.is_object() {
            return Err(AppError::value(
                "Invalid cached embedding identity; repair the selected index.",
            ));
        }
    }

    if tables.contains("state")
        && tables.contains("emails")
        && tables.contains("chunks")
        && identity.is_some()
    {
        return Ok(true);
    }

    if tables.contains("emails") {
        let has_email: Option<i64> = sql
            .query_row("SELECT 1 FROM emails LIMIT 1", [], |row| row.get(0))
            .ok();
        if has_email.is_some() {
            return Err(AppError::value(
                "Populated index metadata is incomplete; repair or restore the selected index.",
            ));
        }
    }

    Ok(false)
}

pub fn inspect(cfg: &Config) -> Result<Value> {
    let path = Path::new(&cfg.data_dir).join("metadata.sqlite");
    let state = if path.is_file() {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let sql = Connection::open_with_flags(&path, flags)?;
        let _ = sql.busy_timeout(std::time::Duration::from_secs(1));
        if !metadata_initialized(&sql)? {
            "initializing"
        } else {
            let has_email: Option<i64> = sql
                .query_row("SELECT 1 FROM emails LIMIT 1", [], |row| row.get(0))
                .ok();
            if has_email.is_some() {
                return Ok(json!({"state": "ready"}));
            }
            if Path::new(&cfg.data_dir).join("vectors").is_dir() {
                "empty"
            } else {
                "initializing"
            }
        }
    } else {
        "not_initialized"
    };

    let note = if state == "initializing" {
        "Index is being initialized; inspect sync_index(action='status') and retry after initialization."
    } else {
        "Index empty: use sync_index(action='start') with the embedding API available first."
    };

    Ok(json!({
        "state": state,
        "emails": 0,
        "chunks": 0,
        "note": note,
        "data_dir": cfg.data_dir,
    }))
}
