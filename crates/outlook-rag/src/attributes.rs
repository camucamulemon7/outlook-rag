//! Exact attribute lookup and keyset pagination without embeddings or LanceDB.

use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE;
use rusqlite::params_from_iter;
use serde_json::{Map, Value, json};

use crate::coverage;
use crate::error::{AppError, Result};
use crate::features;
use crate::mail_metadata;
use crate::pyjson;
use crate::search::sql_filter;
use crate::settings::Config;

const INSTANT: &str = "coalesce(julianday(e.received),0)";

#[allow(clippy::too_many_arguments)]
pub fn search(
    cfg: &Config,
    query: &str,
    limit: usize,
    folder: Option<&str>,
    sender: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    subject: Option<&str>,
    recipient: Option<&str>,
    cursor: Option<&str>,
    has_attachments: Option<bool>,
    deduplicate: bool,
) -> Result<Value> {
    let started = Instant::now();
    let sig_val = json!([
        query,
        folder,
        sender,
        since,
        until,
        subject,
        recipient,
        has_attachments,
        deduplicate
    ]);
    let signature = pyjson::sha256_hex(&pyjson::dumps(&sig_val, false, false));

    let page: Option<(String, f64)> = if let Some(raw_cursor) = cursor {
        let parse_cursor = || -> Result<(String, f64)> {
            if raw_cursor.len() > 1000 {
                return Err(AppError::value("Invalid cursor"));
            }
            let decoded = URL_SAFE
                .decode(raw_cursor.as_bytes())
                .map_err(|_| AppError::value("Invalid cursor"))?;
            let parsed: Value = serde_json::from_slice(&decoded)?;
            let obj = parsed
                .as_object()
                .ok_or_else(|| AppError::value("Invalid cursor"))?;
            let scope = obj
                .get("scope")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::value("Invalid cursor"))?;
            let id = obj
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::value("Invalid cursor"))?;
            let instant = obj
                .get("instant")
                .and_then(|v| v.as_f64())
                .ok_or_else(|| AppError::value("Invalid cursor"))?;
            if scope != signature
                || !pyjson::is_sha256_hex(id)
                || !instant.is_finite()
                || !(0.0..=5_373_485.0).contains(&instant)
            {
                return Err(AppError::value("Invalid cursor"));
            }
            Ok((id.to_string(), instant))
        };
        Some(parse_cursor().map_err(|_| {
            AppError::value("Invalid metadata cursor or changed search filters")
        })?)
    } else {
        None
    };

    let sql_opt = features::open_stored_sql(cfg)?;
    let extra = sql_opt.as_ref().is_some_and(mail_metadata::available);
    let (mut condition, mut params) =
        sql_filter(folder, sender, since, until, extra, recipient, has_attachments)?;

    for val in [subject, if query.is_empty() { None } else { Some(query) }] {
        if let Some(s) = val
            && !s.is_empty()
        {
            condition.push_str(" AND instr(lower(e.subject),lower(?))>0");
            params.push(rusqlite::types::Value::Text(s.to_string()));
        }
    }

    if deduplicate && extra {
        let eligible = condition.replace("e.", "d.");
        let eligible_params = params.clone();
        condition.push_str(&format!(
            " AND NOT EXISTS(SELECT 1 FROM mail_metadata m1
                JOIN mail_metadata m2 ON m2.internet_message_id=m1.internet_message_id
                JOIN emails d ON d.id=m2.email_id WHERE m1.email_id=e.id
                AND m1.internet_message_id<>'' AND {eligible}
                AND (coalesce(julianday(d.received),0)>{INSTANT}
                  OR (coalesce(julianday(d.received),0)={INSTANT} AND d.id>e.id)))"
        ));
        params.extend(eligible_params);
    }

    if let Some((ref pid, pinst)) = page {
        condition.push_str(&format!(" AND ({INSTANT}<? OR ({INSTANT}=? AND e.id<?))"));
        params.push(rusqlite::types::Value::Real(pinst));
        params.push(rusqlite::types::Value::Real(pinst));
        params.push(rusqlite::types::Value::Text(pid.clone()));
    }

    let mut fetched_rows: Vec<(Map<String, Value>, String, f64)> = Vec::new();
    if let Some(ref sql) = sql_opt {
        let mut q_params = params;
        q_params.push(rusqlite::types::Value::Integer((limit + 1) as i64));
        let q = format!(
            "SELECT e.id,e.entry_id,e.store_id,e.subject,e.sender,e.recipients,
            e.received,e.folder,e.conversation_id,substr(e.body,1,1800) snippet,
            {INSTANT} instant FROM emails e WHERE {condition}
            ORDER BY {INSTANT} DESC,e.id DESC LIMIT ?"
        );
        let mut stmt = sql.prepare(&q)?;
        let mut rows = stmt.query(params_from_iter(q_params.iter()))?;
        while let Some(r) = rows.next()? {
            let id: String = r.get(0)?;
            let instant: f64 = r.get::<_, Option<f64>>(10)?.unwrap_or(0.0);
            let mut m = Map::new();
            m.insert("mail_id".into(), json!(id));
            m.insert("entry_id".into(), json!(r.get::<_, Option<String>>(1)?.unwrap_or_default()));
            m.insert("store_id".into(), json!(r.get::<_, Option<String>>(2)?.unwrap_or_default()));
            m.insert("subject".into(), json!(r.get::<_, Option<String>>(3)?.unwrap_or_default()));
            m.insert("sender".into(), json!(r.get::<_, Option<String>>(4)?.unwrap_or_default()));
            m.insert("recipients".into(), json!(r.get::<_, Option<String>>(5)?.unwrap_or_default()));
            m.insert("received".into(), json!(r.get::<_, Option<String>>(6)?.unwrap_or_default()));
            m.insert("folder".into(), json!(r.get::<_, Option<String>>(7)?.unwrap_or_default()));
            m.insert("conversation_id".into(), json!(r.get::<_, Option<String>>(8)?.unwrap_or_default()));
            m.insert("snippet".into(), json!(r.get::<_, Option<String>>(9)?.unwrap_or_default()));
            fetched_rows.push((m, id, instant));
        }
    }

    let has_more = fetched_rows.len() > limit;
    let take_n = fetched_rows.len().min(limit);
    let page_rows = &mut fetched_rows[..take_n];

    if let Some(ref sql) = sql_opt {
        let ids: Vec<String> = page_rows.iter().map(|(_, id, _)| id.clone()).collect();
        let extras = mail_metadata::lookup(sql, &ids)?;
        for (item, id, _) in page_rows.iter_mut() {
            if let Some(ext) = extras.get(id) {
                for (k, v) in ext {
                    item.insert(k.clone(), v.clone());
                }
            }
        }
    }

    let next_cursor: Option<String> = if has_more && !page_rows.is_empty() {
        let (_, ref last_id, last_instant) = page_rows[page_rows.len() - 1];
        let cursor_json = serde_json::to_vec(&json!({
            "scope": signature,
            "id": last_id,
            "instant": last_instant,
        }))?;
        Some(URL_SAFE.encode(cursor_json))
    } else {
        None
    };

    let items: Vec<Value> = page_rows
        .iter()
        .map(|(m, _, _)| Value::Object(m.clone()))
        .collect();
    let count = items.len();

    let mut result = Map::new();
    result.insert("query".into(), json!(query));
    result.insert("items".into(), Value::Array(items));
    result.insert("count".into(), json!(count));
    result.insert("next_cursor".into(), json!(next_cursor));
    result.insert("search_mode".into(), json!("metadata"));
    result.insert("hybrid".into(), json!(false));
    result.insert("retrieval".into(), json!("sql_attributes"));
    result.insert("embedding_ms".into(), json!(0));
    result.insert("query_cache_hit".into(), json!(false));
    result.insert("source".into(), json!("local_index"));
    result.insert("elapsed_ms".into(), json!(started.elapsed().as_millis() as u64));
    result.insert("order".into(), json!("received_instant_desc_then_mail_id"));
    result.insert("metadata_prefilter".into(), json!(true));
    result.insert("deduplicate".into(), json!(deduplicate));
    result.insert(
        "freshness".into(),
        json!("As of last sync; use sync_index(action='start') to refresh."),
    );

    coverage::attach_search_result(&mut result, sql_opt.as_ref(), cfg, folder, since, until);
    if let Some(scope) = result.get_mut("search_scope").and_then(|v| v.as_object_mut()) {
        scope.insert("sender".into(), json!(sender));
        scope.insert("subject".into(), json!(subject));
        scope.insert("recipient".into(), json!(recipient));
        scope.insert(
            "literal_subject".into(),
            if query.is_empty() {
                Value::Null
            } else {
                json!(query)
            },
        );
    }

    Ok(Value::Object(result))
}
