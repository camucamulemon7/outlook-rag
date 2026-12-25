//! Extended message attributes compatible with the original 12-column `emails` table.

use std::collections::HashMap;

use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::error::Result;

#[derive(Debug, Clone, Default)]
pub struct MailMeta {
    pub sender_name: String,
    pub cc: String,
    pub internet_message_id: String,
    pub has_attachments: bool,
    pub categories: String,
    pub importance: i64,
}

impl MailMeta {
    pub fn to_json_map(&self) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("sender_name".into(), json!(self.sender_name));
        m.insert("cc".into(), json!(self.cc));
        m.insert("internet_message_id".into(), json!(self.internet_message_id));
        m.insert("has_attachments".into(), json!(i64::from(self.has_attachments)));
        m.insert("categories".into(), json!(self.categories));
        m.insert("importance".into(), json!(self.importance));
        m
    }
}

pub fn initialize(sql: &Connection) -> Result<()> {
    sql.execute_batch(
        "CREATE TABLE IF NOT EXISTS mail_metadata(email_id TEXT PRIMARY KEY,
          sender_name TEXT, cc TEXT, internet_message_id TEXT, has_attachments INTEGER,
          categories TEXT, importance INTEGER);
        CREATE INDEX IF NOT EXISTS mail_metadata_message_id ON mail_metadata(internet_message_id);
        CREATE TRIGGER IF NOT EXISTS remove_mail_metadata AFTER DELETE ON emails
          BEGIN DELETE FROM mail_metadata WHERE email_id=OLD.id; END;
        INSERT OR REPLACE INTO state VALUES ('mail_metadata_schema','1');",
    )?;
    Ok(())
}

pub fn available(sql: &Connection) -> bool {
    sql.query_row(
        "SELECT 1 FROM sqlite_master WHERE name='mail_metadata'",
        [],
        |_| Ok(()),
    )
    .is_ok()
}

pub fn save(sql: &Connection, mail_id: &str, meta: &MailMeta) -> Result<()> {
    sql.execute(
        "INSERT OR REPLACE INTO mail_metadata VALUES (?,?,?,?,?,?,?)",
        rusqlite::params![
            mail_id,
            meta.sender_name,
            meta.cc,
            meta.internet_message_id,
            i64::from(meta.has_attachments),
            meta.categories,
            meta.importance,
        ],
    )?;
    Ok(())
}

pub fn lookup(sql: &Connection, ids: &[String]) -> Result<HashMap<String, Map<String, Value>>> {
    let mut result = HashMap::new();
    if ids.is_empty() || !available(sql) {
        return Ok(result);
    }
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let query = format!(
            "SELECT email_id, sender_name, cc, internet_message_id, has_attachments, categories, importance FROM mail_metadata WHERE email_id IN ({placeholders})"
        );
        let mut stmt = sql.prepare(&query)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let email_id: String = row.get(0)?;
            let mut m = Map::new();
            m.insert("sender_name".into(), sql_val_to_json(row.get_ref(1)?, json!("")));
            m.insert("cc".into(), sql_val_to_json(row.get_ref(2)?, json!("")));
            m.insert("internet_message_id".into(), sql_val_to_json(row.get_ref(3)?, json!("")));
            m.insert("has_attachments".into(), sql_val_to_json(row.get_ref(4)?, json!(0)));
            m.insert("categories".into(), sql_val_to_json(row.get_ref(5)?, json!("")));
            m.insert("importance".into(), sql_val_to_json(row.get_ref(6)?, json!(1)));
            result.insert(email_id, m);
        }
    }
    Ok(result)
}

fn sql_val_to_json(val: rusqlite::types::ValueRef<'_>, default: Value) -> Value {
    match val {
        rusqlite::types::ValueRef::Null => default,
        rusqlite::types::ValueRef::Integer(i) => json!(i),
        rusqlite::types::ValueRef::Real(f) => json!(f),
        rusqlite::types::ValueRef::Text(bytes) => {
            json!(String::from_utf8_lossy(bytes))
        }
        rusqlite::types::ValueRef::Blob(_) => default,
    }
}
