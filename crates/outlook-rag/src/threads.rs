//! Bounded extractive thread documents and original-mail chronological evidence; no model API.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::database;
use crate::error::{AppError, Result};
use crate::features;
use crate::pyjson;
use crate::settings::Config;
use crate::text;

pub const INSTANT: &str = "coalesce(julianday(received),0)";
pub const SUMMARY_ROWS: usize = 12;
pub const SUMMARY_CHARS: usize = 6000;
pub const CONTEXT_CHARS: usize = 12000;

pub type ThreadOwner = (String, String, String);

pub fn initialize(sql: &Connection) -> Result<()> {
    sql.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS thread_documents(
          key TEXT PRIMARY KEY,store_id TEXT,conversation_id TEXT,anchor_mail_id TEXT,
          member_count INTEGER,search_text TEXT,sources TEXT,fingerprint TEXT);
        CREATE VIRTUAL TABLE IF NOT EXISTS thread_lexical USING fts5(thread_key UNINDEXED,terms);
        CREATE INDEX IF NOT EXISTS emails_received_instant ON emails({INSTANT},id);
        CREATE INDEX IF NOT EXISTS emails_conversation_instant ON emails(store_id,conversation_id,{INSTANT},id);"
    ))?;
    let has_email: Option<i64> = sql
        .query_row("SELECT 1 FROM emails LIMIT 1", [], |r| r.get(0))
        .ok();
    let complete = if has_email.is_some() { "0" } else { "1" };
    sql.execute(
        "INSERT OR IGNORE INTO state VALUES ('thread_index_complete', ?)",
        [complete],
    )?;
    Ok(())
}

pub fn available(sql: &Connection) -> bool {
    sql.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name IN ('thread_documents','thread_lexical')",
        [],
        |r| r.get::<_, i64>(0),
    )
    .unwrap_or(0)
        == 2
}

pub fn identity(mail_id: &str, store_id: &str, conversation_id: &str) -> ThreadOwner {
    (
        store_id.to_string(),
        conversation_id.to_string(),
        if conversation_id.is_empty() {
            mail_id.to_string()
        } else {
            String::new()
        },
    )
}

pub fn key(owner: &ThreadOwner) -> String {
    let val = json!([owner.0, owner.1, owner.2]);
    pyjson::sha256_hex(&pyjson::dumps(&val, false, false))
}

pub fn condition(owner: &ThreadOwner) -> (&'static str, Vec<String>) {
    if !owner.1.is_empty() {
        (
            "store_id=? AND conversation_id=?",
            vec![owner.0.clone(), owner.1.clone()],
        )
    } else {
        ("id=?", vec![owner.2.clone()])
    }
}

pub fn previous(sql: &Connection, mail_ids: &[String]) -> Result<BTreeSet<ThreadOwner>> {
    let mut owners = BTreeSet::new();
    if mail_ids.is_empty() {
        return Ok(owners);
    }
    for chunk in mail_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let query = format!(
            "SELECT id, store_id, coalesce(conversation_id,'') FROM emails WHERE id IN ({placeholders})"
        );
        let mut stmt = sql.prepare(&query)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let store: String = row.get(1)?;
            let conv: String = row.get(2)?;
            owners.insert(identity(&id, &store, &conv));
        }
    }
    Ok(owners)
}

#[derive(Clone)]
struct ExcerptRow {
    id: String,
    subject: String,
    sender: String,
    received: String,
    body: String,
}

fn fetch_excerpt_rows(sql: &Connection, query: &str, params: &[rusqlite::types::Value]) -> Result<Vec<ExcerptRow>> {
    let mut stmt = sql.prepare(query)?;
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        out.push(ExcerptRow {
            id: r.get(0)?,
            subject: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            sender: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            received: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            body: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        });
    }
    Ok(out)
}

pub fn refresh(sql: &Connection, affected: &BTreeSet<ThreadOwner>, cleaning_version: u8) -> Result<usize> {
    let mut updated = 0usize;
    for owner in affected {
        let (predicate, raw_params) = condition(owner);
        let thread_key = key(owner);
        let count: i64 = sql.query_row(
            &format!("SELECT count(*) FROM emails WHERE {predicate}"),
            params_from_iter(raw_params.iter()),
            |r| r.get(0),
        )?;
        let old: Option<(String, i64)> = sql
            .query_row(
                "SELECT fingerprint, rowid FROM thread_documents WHERE key=?",
                [&thread_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();

        if count == 0 {
            if let Some((_, old_rowid)) = old {
                sql.execute("DELETE FROM thread_lexical WHERE rowid=?", [old_rowid])?;
                sql.execute("DELETE FROM thread_documents WHERE key=?", [&thread_key])?;
                updated += 1;
            }
            continue;
        }

        let columns = "id,subject,sender,received,substr(body,1,4000) body";
        let sql_params: Vec<rusqlite::types::Value> = raw_params
            .iter()
            .cloned()
            .map(rusqlite::types::Value::Text)
            .collect();
        let first = fetch_excerpt_rows(
            sql,
            &format!("SELECT {columns} FROM emails WHERE {predicate} ORDER BY {INSTANT},id LIMIT 2"),
            &sql_params,
        )?;
        let mut recent_params = sql_params.clone();
        recent_params.push(rusqlite::types::Value::Integer(SUMMARY_ROWS as i64));
        let recent = fetch_excerpt_rows(
            sql,
            &format!("SELECT {columns} FROM emails WHERE {predicate} ORDER BY {INSTANT} DESC,id DESC LIMIT ?"),
            &recent_params,
        )?;
        if recent.is_empty() {
            continue;
        }

        // Preserve insertion order: [recent[0], *first, *reversed(recent)] deduplicated by id
        let mut ordered: Vec<ExcerptRow> = Vec::new();
        let mut seen = HashMap::<String, usize>::new();
        let mut push_row = |r: &ExcerptRow| {
            if let Some(&idx) = seen.get(&r.id) {
                ordered[idx] = r.clone();
            } else {
                seen.insert(r.id.clone(), ordered.len());
                ordered.push(r.clone());
            }
        };
        push_row(&recent[0]);
        for r in &first {
            push_row(r);
        }
        for r in recent.iter().rev() {
            push_row(r);
        }

        let mut excerpts: Vec<String> = Vec::new();
        let mut sources: Vec<String> = Vec::new();
        let mut budget = SUMMARY_CHARS;
        for row in &ordered {
            let separator = if excerpts.is_empty() { 0 } else { 2 };
            if budget <= separator {
                break;
            }
            let cleaned = text::clean_body(&row.body, cleaning_version)?;
            let excerpt = pyjson::truncate_chars(&cleaned, 300);
            let full_part = format!(
                "[{}] {} {} {}\n{}",
                row.id, row.received, row.sender, row.subject, excerpt
            );
            let kept = pyjson::truncate_chars(&full_part, budget - separator);
            if !kept.is_empty() {
                let kept_len = pyjson::char_len(kept);
                excerpts.push(kept.to_string());
                sources.push(row.id.clone());
                budget = budget.saturating_sub(kept_len + separator);
            }
        }
        let document = excerpts.join("\n\n");
        let anchor = recent[0].id.clone();
        let fp_val = json!([count, anchor, document, sources]);
        let fingerprint = pyjson::sha256_hex(&pyjson::dumps(&fp_val, false, true));

        if let Some((ref old_fp, _)) = old
            && old_fp == &fingerprint
        {
            continue;
        }
        if let Some((_, old_rowid)) = old {
            sql.execute("DELETE FROM thread_lexical WHERE rowid=?", [old_rowid])?;
        }
        let sources_json = pyjson::dumps(&json!(sources), false, true);
        sql.execute(
            "INSERT OR REPLACE INTO thread_documents VALUES (?,?,?,?,?,?,?,?)",
            rusqlite::params![
                &thread_key,
                &owner.0,
                &owner.1,
                &anchor,
                count,
                &document,
                &sources_json,
                &fingerprint,
            ],
        )?;
        let rowid: i64 = sql.query_row(
            "SELECT rowid FROM thread_documents WHERE key=?",
            [&thread_key],
            |r| r.get(0),
        )?;
        let tokenized = text::tokens(&document)?;
        sql.execute(
            "INSERT INTO thread_lexical(rowid,thread_key,terms) VALUES (?,?,?)",
            rusqlite::params![rowid, &thread_key, &tokenized],
        )?;
        updated += 1;
    }
    Ok(updated)
}

pub fn candidates(sql: &Connection, expression: &str, count: usize) -> Result<Vec<String>> {
    if expression.is_empty() || !available(sql) {
        return Ok(Vec::new());
    }
    let mut stmt = sql.prepare(
        "SELECT c.id FROM thread_lexical l
        JOIN thread_documents d ON d.rowid=l.rowid
        JOIN chunks c ON c.email_id=d.anchor_mail_id AND c.position=0
        WHERE thread_lexical MATCH ? AND l.rank MATCH 'bm25()'
        ORDER BY l.rank LIMIT ?",
    )?;
    let rows = stmt
        .query_map(rusqlite::params![expression, count as i64], |r| r.get(0))?
        .collect::<std::result::Result<Vec<String>, _>>()?;
    Ok(rows)
}

pub fn status(sql: &Connection) -> Value {
    if !available(sql) {
        return json!({
            "state": "missing",
            "representation": "bounded_original_excerpts",
            "model_api_required": false,
        });
    }
    let flag: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='thread_index_complete'",
            [],
            |r| r.get(0),
        )
        .ok();
    let state = if flag.as_deref() == Some("1") {
        "complete"
    } else {
        "partial"
    };
    json!({
        "state": state,
        "representation": "bounded_original_excerpts",
        "model_api_required": false,
    })
}

#[derive(Clone)]
struct ContextRow {
    id: String,
    entry_id: String,
    store_id: String,
    subject: String,
    sender: String,
    received: String,
    folder: String,
    conversation_id: String,
    body: String,
    body_length: usize,
    instant: f64,
}

fn query_context_row(
    sql: &Connection,
    query: &str,
    params: &[rusqlite::types::Value],
) -> Result<Option<ContextRow>> {
    let mut stmt = sql.prepare(query)?;
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    if let Some(r) = rows.next()? {
        Ok(Some(ContextRow {
            id: r.get(0)?,
            entry_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            store_id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            subject: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            sender: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            received: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            folder: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
            conversation_id: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
            body: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
            body_length: r.get::<_, Option<i64>>(9)?.unwrap_or(0).max(0) as usize,
            instant: r.get::<_, Option<f64>>(10)?.unwrap_or(0.0),
        }))
    } else {
        Ok(None)
    }
}

/// Attach focus, earliest, latest, and immediate neighbors in UTC chronology within a 12,000-char global budget.
pub fn contexts(
    sql: &Connection,
    items: &mut [Map<String, Value>],
    scope: &str,
    params: &[rusqlite::types::Value],
) -> Result<Value> {
    let mut budget = CONTEXT_CHARS;
    let mut total_sources = 0usize;
    let columns = "e.id,e.entry_id,e.store_id,e.subject,e.sender,e.received,e.folder,e.conversation_id,substr(e.body,1,1200) body,length(e.body) body_length,coalesce(julianday(e.received),0) instant";

    for item in items.iter_mut() {
        let mail_id = item
            .get("mail_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let store = item
            .get("store_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let cid = item
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let (owner_pred, owner_params): (&str, Vec<rusqlite::types::Value>) = if !cid.is_empty() {
            (
                "e.store_id=? AND e.conversation_id=?",
                vec![
                    rusqlite::types::Value::Text(store.clone()),
                    rusqlite::types::Value::Text(cid.clone()),
                ],
            )
        } else {
            (
                "e.id=?",
                vec![rusqlite::types::Value::Text(mail_id.clone())],
            )
        };
        let predicate = format!("{owner_pred} AND {scope}");

        let mut focus_params = vec![rusqlite::types::Value::Text(mail_id.clone())];
        focus_params.extend_from_slice(params);
        let focus = query_context_row(
            sql,
            &format!("SELECT {columns} FROM emails e WHERE e.id=? AND {scope}"),
            &focus_params,
        )?;
        let Some(focus) = focus else {
            item.insert(
                "thread_context".into(),
                json!({"items": [], "count": 0, "truncated": true}),
            );
            continue;
        };

        let mut scoped_params = owner_params.clone();
        scoped_params.extend_from_slice(params);

        let recent = query_context_row(
            sql,
            &format!("SELECT {columns} FROM emails e WHERE {predicate} ORDER BY coalesce(julianday(e.received),0) DESC,e.id DESC LIMIT 1"),
            &scoped_params,
        )?;
        let earliest = query_context_row(
            sql,
            &format!("SELECT {columns} FROM emails e WHERE {predicate} ORDER BY coalesce(julianday(e.received),0),e.id LIMIT 1"),
            &scoped_params,
        )?;

        let mut ordered: Vec<ContextRow> = Vec::new();
        let mut seen = HashMap::<String, usize>::new();
        let mut push = |r: ContextRow| {
            if let Some(&idx) = seen.get(&r.id) {
                ordered[idx] = r;
            } else {
                seen.insert(r.id.clone(), ordered.len());
                ordered.push(r);
            }
        };
        push(focus.clone());
        let recent_id = recent.as_ref().map(|r| r.id.clone());
        let earliest_id = earliest.as_ref().map(|r| r.id.clone());
        if let Some(r) = recent {
            push(r);
        }
        if let Some(e) = earliest {
            push(e);
        }

        for (op, order) in [("<", "DESC"), (">", "ASC")] {
            let mut n_params = scoped_params.clone();
            n_params.push(rusqlite::types::Value::Real(focus.instant));
            n_params.push(rusqlite::types::Value::Text(focus.id.clone()));
            if let Some(neighbor) = query_context_row(
                sql,
                &format!(
                    "SELECT {columns} FROM emails e WHERE {predicate}
                    AND (coalesce(julianday(e.received),0),e.id){op}(?,?)
                    ORDER BY coalesce(julianday(e.received),0) {order},e.id {order} LIMIT 1"
                ),
                &n_params,
            )? {
                push(neighbor);
            }
        }

        let mut evidence_with_key: Vec<(f64, String, Value)> = Vec::new();
        let mut any_body_truncated = false;
        for row in ordered {
            let keep = budget.min(1200);
            if keep == 0 {
                continue;
            }
            let body_kept = pyjson::truncate_chars(&row.body, keep).to_string();
            let body_truncated = row.body_length > keep;
            if body_truncated {
                any_body_truncated = true;
            }
            let is_latest = recent_id.as_deref() == Some(row.id.as_str());
            let role = if row.id == mail_id {
                "focus"
            } else if is_latest {
                "latest"
            } else if earliest_id.as_deref() == Some(row.id.as_str()) {
                "first"
            } else {
                "neighbor"
            };
            let kept_len = pyjson::char_len(&body_kept);
            budget = budget.saturating_sub(kept_len);
            let val = json!({
                "mail_id": row.id,
                "entry_id": row.entry_id,
                "store_id": row.store_id,
                "subject": row.subject,
                "sender": row.sender,
                "received": row.received,
                "folder": row.folder,
                "conversation_id": row.conversation_id,
                "body": body_kept,
                "body_truncated": body_truncated,
                "is_latest_scoped": is_latest,
                "role": role,
            });
            evidence_with_key.push((row.instant, row.id, val));
        }

        evidence_with_key.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.1.cmp(&b.1))
        });
        let evidence: Vec<Value> = evidence_with_key.into_iter().map(|(_, _, v)| v).collect();
        total_sources += evidence.len();

        let total: i64 = sql.query_row(
            &format!("SELECT count(*) FROM emails e WHERE {predicate}"),
            params_from_iter(scoped_params.iter()),
            |r| r.get(0),
        )?;
        let total_usize = total.max(0) as usize;
        item.insert(
            "thread_context".into(),
            json!({
                "items": evidence,
                "count": evidence.len(),
                "scoped_thread_mail_count": total_usize,
                "truncated": total_usize > evidence.len() || any_body_truncated,
                "chronological": true,
                "source": "original_cached_mail",
                "summary_is_generated": false,
            }),
        );
        item.insert("thread_mail_count".into(), json!(total_usize));
    }

    Ok(json!({
        "added_sources": total_sources,
        "body_chars": CONTEXT_CHARS - budget,
        "body_limit": CONTEXT_CHARS,
    }))
}

pub fn rebuild(cfg: &Config) -> Result<Value> {
    let started = Instant::now();
    let _mlock = database::mutation_lock(cfg)?;
    let source = features::open_stored_sql(cfg)?
        .ok_or_else(|| AppError::value("Index not initialized"))?;

    let mut sql = Connection::open(Path::new(&cfg.data_dir).join("metadata.sqlite"))?;
    sql.busy_timeout(Duration::from_secs(5))?;
    initialize(&sql)?;

    let mut owners: Vec<ThreadOwner> = Vec::new();
    {
        let mut stmt = source.prepare(
            "SELECT store_id, coalesce(conversation_id,'') conversation_id,
             CASE WHEN coalesce(conversation_id,'')='' THEN id ELSE '' END id
             FROM emails
             GROUP BY store_id, conversation_id, CASE WHEN coalesce(conversation_id,'')='' THEN id ELSE '' END",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let store: String = r.get(0)?;
            let conv: String = r.get(1)?;
            let id: String = r.get(2)?;
            owners.push((store, conv, id));
        }
    }

    let tx = sql.transaction()?;
    tx.execute("DELETE FROM thread_documents", [])?;
    tx.execute("DELETE FROM thread_lexical", [])?;
    let mut updated = 0usize;
    for chunk in owners.chunks(200) {
        let batch: BTreeSet<ThreadOwner> = chunk.iter().cloned().collect();
        updated += refresh(&tx, &batch, cfg.text_cleaning_version)?;
    }
    tx.execute(
        "INSERT OR REPLACE INTO state VALUES ('thread_index_complete','1')",
        [],
    )?;
    tx.commit()?;

    Ok(json!({
        "threads": updated,
        "embedding_requests": 0,
        "summary_model_requests": 0,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}
