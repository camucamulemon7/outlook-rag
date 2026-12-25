//! Ranked vector + BM25 + identifier + thread retrieval with native LanceDB prefiltering,
//! RRF score fusion, dynamic candidate expansion, similarity gating, and contextual snippets.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use futures::TryStreamExt;
use lancedb::arrow::arrow_array::{Float32Array, RecordBatch, StringArray};
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use lancedb::{DistanceType, Table};
use regex::{Regex, RegexBuilder};
use rusqlite::{Connection, params_from_iter};
use serde_json::{Map, Value, json};

use crate::attachments;
use crate::attributes;
use crate::coverage;
use crate::database;
use crate::embeddings;
use crate::error::{AppError, Result};
use crate::features;
use crate::mail_metadata;
use crate::pyjson;
use crate::readiness;
use crate::settings::Config;
use crate::storage;
use crate::text;
use crate::threads;

pub const FILTER_BATCH: usize = 1000;

#[derive(Debug, Clone)]
pub struct SearchParams {
    pub query: String,
    pub limit: usize,
    pub folder: Option<String>,
    pub sender: Option<String>,
    pub since: Option<String>,
    pub until: Option<String>,
    pub hybrid: bool,
    pub group_by_thread: bool,
    pub min_similarity: Option<f64>,
    pub mode: Option<String>,
    pub subject: Option<String>,
    pub recipient: Option<String>,
    pub cursor: Option<String>,
    pub has_attachments: Option<bool>,
    pub deduplicate: bool,
}

impl Default for SearchParams {
    fn default() -> Self {
        Self {
            query: String::new(),
            limit: 10,
            folder: None,
            sender: None,
            since: None,
            until: None,
            hybrid: true,
            group_by_thread: false,
            min_similarity: None,
            mode: None,
            subject: None,
            recipient: None,
            cursor: None,
            has_attachments: None,
            deduplicate: true,
        }
    }
}

pub fn parse_date_iso(raw: &str) -> Result<String> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.date_naive().format("%Y-%m-%d").to_string());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.f") {
        return Ok(ndt.date().format("%Y-%m-%d").to_string());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f") {
        return Ok(ndt.date().format("%Y-%m-%d").to_string());
    }
    if let Ok(nd) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(nd.format("%Y-%m-%d").to_string());
    }
    Err(AppError::value(format!("Invalid ISO date: {raw}")))
}

pub fn id_filter(column: &str, ids: &[String]) -> Result<String> {
    let valid = match column {
        "email_id" => ids.iter().all(|v| pyjson::is_sha256_hex(v)),
        "id" => ids.iter().all(|v| {
            let Some((left, right)) = v.split_once(':') else {
                return false;
            };
            pyjson::is_sha256_hex(left)
                && !right.is_empty()
                && right.bytes().all(|b| b.is_ascii_digit())
        }),
        _ => false,
    };
    if !valid {
        return Err(AppError::value("Invalid index identifier"));
    }
    let quoted: Vec<String> = ids.iter().map(|v| format!("'{v}'")).collect();
    Ok(format!("{column} IN ({})", quoted.join(",")))
}

pub fn metadata_predicate(
    folder: Option<&str>,
    sender: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
) -> Result<Option<String>> {
    let mut clauses = Vec::new();
    if let Some(f) = folder
        && !f.is_empty()
    {
        clauses.push(format!("folder = {}", storage::sql_literal(f)));
    }
    if let Some(s) = sender
        && !s.is_empty()
    {
        clauses.push(format!(
            "strpos(sender_lc, {}) > 0",
            storage::sql_literal(&pyjson::ascii_lower(s))
        ));
    }
    if let Some(s) = since
        && !s.is_empty()
    {
        let d = parse_date_iso(s)?;
        clauses.push(format!("received_date >= {}", storage::sql_literal(&d)));
    }
    if let Some(u) = until
        && !u.is_empty()
    {
        let d = parse_date_iso(u)?;
        clauses.push(format!("received_date <= {}", storage::sql_literal(&d)));
    }
    if clauses.is_empty() {
        Ok(None)
    } else {
        Ok(Some(clauses.join(" AND ")))
    }
}

pub fn sql_filter(
    folder: Option<&str>,
    sender: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    extra: bool,
    recipient: Option<&str>,
    has_attachments: Option<bool>,
) -> Result<(String, Vec<rusqlite::types::Value>)> {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();

    if let Some(f) = folder
        && !f.is_empty()
    {
        let pattern = if f.ends_with('/') {
            format!("{f}*")
        } else {
            f.to_string()
        };
        if pattern.chars().any(|c| matches!(c, '*' | '?' | '[')) {
            clauses.push("lower(e.folder) GLOB lower(?)".into());
        } else {
            clauses.push("e.folder=?".into());
        }
        params.push(rusqlite::types::Value::Text(pattern));
    }

    if let Some(s) = sender
        && !s.is_empty()
    {
        if extra {
            clauses.push(
                "(instr(lower(e.sender), lower(?)) > 0 OR EXISTS(SELECT 1 FROM mail_metadata m WHERE m.email_id=e.id AND instr(lower(m.sender_name),lower(?))>0))".into(),
            );
            params.push(rusqlite::types::Value::Text(s.to_string()));
            params.push(rusqlite::types::Value::Text(s.to_string()));
        } else {
            clauses.push("(instr(lower(e.sender), lower(?)) > 0)".into());
            params.push(rusqlite::types::Value::Text(s.to_string()));
        }
    }

    if let Some(r) = recipient
        && !r.is_empty()
    {
        if extra {
            clauses.push(
                "(instr(lower(e.recipients),lower(?))>0 OR EXISTS(SELECT 1 FROM mail_metadata m WHERE m.email_id=e.id AND instr(lower(m.cc),lower(?))>0))".into(),
            );
            params.push(rusqlite::types::Value::Text(r.to_string()));
            params.push(rusqlite::types::Value::Text(r.to_string()));
        } else {
            clauses.push("(instr(lower(e.recipients),lower(?))>0)".into());
            params.push(rusqlite::types::Value::Text(r.to_string()));
        }
    }

    if let Some(ha) = has_attachments {
        if extra {
            clauses.push(
                "EXISTS(SELECT 1 FROM mail_metadata m WHERE m.email_id=e.id AND m.has_attachments=?)"
                    .into(),
            );
            params.push(rusqlite::types::Value::Integer(i64::from(ha)));
        } else {
            clauses.push("0=1".into());
        }
    }

    for (val, op) in [(since, ">="), (until, "<=")] {
        if let Some(raw) = val
            && !raw.is_empty()
        {
            let iso = parse_date_iso(raw)?;
            clauses.push(format!("substr(e.received,1,10){op}?"));
            params.push(rusqlite::types::Value::Text(iso));
        }
    }

    if clauses.is_empty() {
        Ok(("1=1".into(), params))
    } else {
        Ok((clauses.join(" AND "), params))
    }
}

pub fn resolve_mode(query: &str, mode: &str) -> Result<(String, Option<String>)> {
    if !matches!(
        mode,
        "semantic" | "hybrid" | "lexical" | "auto" | "identifier" | "metadata" | "thread"
    ) {
        return Err(AppError::value(
            "mode must be semantic, hybrid, lexical, auto, identifier, metadata or thread",
        ));
    }
    let ids = text::identifiers(query);
    if mode == "identifier" && ids.len() != 1 {
        return Err(AppError::value(
            "identifier mode requires exactly one literal identifier (e.g. INV-1047)",
        ));
    }
    let selected = if mode == "auto" {
        static NEG_RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
        let neg = NEG_RE.get_or_init(|| {
            Regex::new(
                r"(?i)\b(?:not|except|without|excluding)\b|以外|除く|除外|ではない|じゃない|含まない|含まれない",
            )
            .unwrap()
        });
        if ids.len() == 1 && !neg.is_match(query) {
            "identifier"
        } else {
            "semantic"
        }
    } else {
        mode
    };
    let ident = if selected == "identifier" {
        ids.into_iter().next()
    } else {
        None
    };
    Ok((selected.to_string(), ident))
}

fn identifier_candidates(
    sql: &Connection,
    identifier: &str,
    condition: &str,
    params: &[rusqlite::types::Value],
    count: usize,
) -> Result<Vec<String>> {
    let ready: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='identifiers_ready'",
            [],
            |r| r.get(0),
        )
        .ok();
    if ready.as_deref() == Some("1") {
        let mut q_params = vec![rusqlite::types::Value::Text(identifier.to_string())];
        q_params.extend_from_slice(params);
        q_params.push(rusqlite::types::Value::Integer(count as i64));
        let q = format!(
            "SELECT c.id FROM identifiers i JOIN chunks c ON c.id=i.chunk_id
             JOIN emails e ON e.id=c.email_id WHERE i.identifier=? AND {condition}
             ORDER BY e.received DESC,c.id LIMIT ?"
        );
        let mut stmt = sql.prepare(&q)?;
        let rows = stmt
            .query_map(params_from_iter(q_params.iter()), |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        return Ok(rows);
    }

    // Legacy index fallback without read-path migration
    let q = format!(
        "SELECT c.id, c.text FROM chunks c JOIN emails e ON e.id=c.email_id
         WHERE {condition} ORDER BY e.received DESC,c.id"
    );
    let mut stmt = sql.prepare(&q)?;
    let mut rows = stmt.query(params_from_iter(params.iter()))?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let cid: String = r.get(0)?;
        let body: String = r.get(1)?;
        if text::identifiers(&body).contains(identifier) {
            out.push(cid);
            if out.len() == count {
                break;
            }
        }
    }
    Ok(out)
}

async fn vector_candidates(
    table: &Table,
    vector: &[f32],
    count: usize,
    allowed: Option<&[String]>,
    predicate: Option<&str>,
    cfg: &Config,
) -> Result<Vec<(String, f64)>> {
    let groups: Vec<Option<&[String]>> = match allowed {
        None => vec![None],
        Some(ids) => ids.chunks(FILTER_BATCH).map(Some).collect(),
    };
    let mut best: Vec<(String, f64)> = Vec::new();

    for group in groups {
        let mut req = table
            .vector_search(vector.to_vec())?
            .distance_type(DistanceType::Cosine)
            .limit(count)
            .select(Select::columns(&["id", "_distance"]));

        if let Some(ids) = group {
            req = req.only_if(id_filter("email_id", ids)?);
        } else if let Some(pred) = predicate {
            req = req.only_if(pred);
        }

        if cfg.search_exact {
            req = req.bypass_vector_index();
        } else {
            if let Some(nprobes) = cfg.search_nprobes {
                req = req.nprobes(nprobes)?;
            }
            if let Some(ef) = cfg.search_ef {
                req = req.ef(count.max(ef));
            }
        }

        let stream = req.execute().await?;
        let batches: Vec<RecordBatch> = stream.try_collect().await?;
        for batch in batches {
            let id_col = batch
                .column_by_name("id")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            let dist_col = batch
                .column_by_name("_distance")
                .and_then(|c| c.as_any().downcast_ref::<Float32Array>());
            if let (Some(id_col), Some(dist_col)) = (id_col, dist_col) {
                for i in 0..batch.num_rows() {
                    best.push((id_col.value(i).to_string(), f64::from(dist_col.value(i))));
                }
            }
        }

        best.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        best.truncate(count);
    }
    Ok(best)
}

/// Plain-text Unicode-safe window centered around the first query/term match.
pub fn contextual_snippet(body: &str, query: &str, terms: &[String], size: usize) -> String {
    let chars: Vec<char> = body.chars().collect();
    if chars.len() <= size {
        return body.to_string();
    }
    let mut phrases: Vec<&str> = Vec::with_capacity(terms.len() + 1);
    let trimmed_q = query.trim();
    if !trimmed_q.is_empty() {
        phrases.push(trimmed_q);
    }
    for t in terms {
        let tt = t.trim();
        if !tt.is_empty() {
            phrases.push(tt);
        }
    }

    let mut earliest_byte: Option<usize> = None;
    for phrase in phrases {
        if let Ok(re) = RegexBuilder::new(&regex::escape(phrase))
            .case_insensitive(true)
            .build()
            && let Some(m) = re.find(body)
        {
            earliest_byte = Some(match earliest_byte {
                Some(prev) => prev.min(m.start()),
                None => m.start(),
            });
        }
    }

    let Some(byte_pos) = earliest_byte else {
        return chars[..size].iter().collect();
    };
    let char_pos = body[..byte_pos].chars().count();
    let start = char_pos.saturating_sub(size / 3).min(chars.len() - size);
    let end = start + size;
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    out.extend(&chars[start..end]);
    if end < chars.len() {
        out.push('…');
    }
    out
}

#[derive(Clone)]
struct ChunkMailRow {
    chunk_id: String,
    snippet: String,
    id: String,
    entry_id: String,
    store_id: String,
    subject: String,
    sender: String,
    received: String,
    folder: String,
    conversation_id: String,
}

pub async fn search(cfg_in: &Config, params: SearchParams) -> Result<Value> {
    if pyjson::char_len(&params.query) > 4000 || !(1..=50).contains(&params.limit) {
        return Err(AppError::value(
            "Provide a query (max 4000 characters), limit 1..50.",
        ));
    }
    if let Some(ms) = params.min_similarity
        && (!ms.is_finite() || !(-1.0..=1.0).contains(&ms))
    {
        return Err(AppError::value("min_similarity must be finite and in -1..1"));
    }

    let started = Instant::now();
    let cfg = features::local_config_from(cfg_in)?;

    let raw_mode = params.mode.as_deref().unwrap_or(if params.hybrid {
        cfg.search_mode.as_str()
    } else {
        "semantic"
    });
    let (selected_mode, identifier) = resolve_mode(&params.query, raw_mode)?;

    if selected_mode == "metadata" {
        if params.min_similarity.is_some() || params.group_by_thread {
            return Err(AppError::value(
                "metadata mode does not use similarity or thread grouping",
            ));
        }
        let initial = readiness::inspect(&cfg)?;
        let mut res = attributes::search(
            &cfg,
            &params.query,
            params.limit,
            params.folder.as_deref(),
            params.sender.as_deref(),
            params.since.as_deref(),
            params.until.as_deref(),
            params.subject.as_deref(),
            params.recipient.as_deref(),
            params.cursor.as_deref(),
            params.has_attachments,
            params.deduplicate,
        )?;
        if initial.get("state").and_then(|v| v.as_str()) != Some("ready")
            && let (Some(dst), Some(src)) = (res.as_object_mut(), initial.as_object())
        {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        return Ok(res);
    }

    if params.query.trim().is_empty() {
        return Err(AppError::value(
            "Provide a nonempty query except in metadata mode",
        ));
    }
    if params.subject.is_some() || params.cursor.is_some() {
        return Err(AppError::value("subject and cursor require metadata mode"));
    }

    let group_by_thread = params.group_by_thread || selected_mode == "thread";

    let finish = |mut result: Map<String, Value>, sql_opt: Option<&Connection>| -> Value {
        coverage::attach_search_result(
            &mut result,
            sql_opt,
            &cfg,
            params.folder.as_deref(),
            params.since.as_deref(),
            params.until.as_deref(),
        );
        if let Some(scope) = result.get_mut("search_scope").and_then(|v| v.as_object_mut()) {
            scope.insert("sender".into(), json!(params.sender));
            scope.insert("recipient".into(), json!(params.recipient));
            scope.insert("has_attachments".into(), json!(params.has_attachments));
            scope.insert("deduplicate".into(), json!(params.deduplicate));
        }
        Value::Object(result)
    };

    let initial = readiness::inspect(&cfg)?;
    if initial.get("state").and_then(|v| v.as_str()) != Some("ready") {
        let sql_opt = features::open_stored_sql(&cfg)?;
        let mut m = initial.as_object().cloned().unwrap_or_default();
        m.insert("items".into(), json!([]));
        m.insert("count".into(), json!(0));
        return Ok(finish(m, sql_opt.as_ref()));
    }

    if !Path::new(&cfg.data_dir).join("metadata.sqlite").is_file() {
        let mut m = Map::new();
        m.insert("items".into(), json!([]));
        m.insert("count".into(), json!(0));
        m.insert(
            "note".into(),
            json!("Index empty: use sync_index(action='start') first."),
        );
        return Ok(finish(m, None));
    }

    let (sql, table) = storage::open_index(&cfg, true).await?;
    let has_email: Option<i64> = sql
        .query_row("SELECT 1 FROM emails LIMIT 1", [], |r| r.get(0))
        .ok();
    if has_email.is_none() {
        let mut m = Map::new();
        m.insert("items".into(), json!([]));
        m.insert("count".into(), json!(0));
        m.insert(
            "note".into(),
            json!("Index empty: use sync_index(action='start') first."),
        );
        return Ok(finish(m, Some(&sql)));
    }

    let extra = mail_metadata::available(&sql);
    let (condition, sql_params) = sql_filter(
        params.folder.as_deref(),
        params.sender.as_deref(),
        params.since.as_deref(),
        params.until.as_deref(),
        extra,
        params.recipient.as_deref(),
        params.has_attachments,
    )?;
    let filtered = condition != "1=1";
    if filtered {
        let exists: Option<i64> = sql
            .query_row(
                &format!("SELECT 1 FROM emails e WHERE {condition} LIMIT 1"),
                params_from_iter(sql_params.iter()),
                |r| r.get(0),
            )
            .ok();
        if exists.is_none() {
            let mut m = Map::new();
            m.insert("items".into(), json!([]));
            m.insert("count".into(), json!(0));
            m.insert("elapsed_ms".into(), json!(started.elapsed().as_millis() as u64));
            return Ok(finish(m, Some(&sql)));
        }
    }

    let semantic_weight = if selected_mode == "hybrid" || selected_mode == "thread" {
        cfg.semantic_weight
    } else if selected_mode == "semantic" {
        1.0
    } else {
        0.0
    };
    let lexical_weight = if selected_mode == "hybrid" || selected_mode == "thread" {
        cfg.lexical_weight
    } else if selected_mode == "lexical" {
        1.0
    } else {
        0.0
    };

    let emb_started = Instant::now();
    let (vector, query_cache_hit) = if semantic_weight > 0.0 || params.min_similarity.is_some() {
        embeddings::cached_query_vector(&params.query, &sql, &cfg).await?
    } else {
        (Vec::new(), false)
    };
    let embedding_ms = emb_started.elapsed().as_millis() as u64;

    let snap = database::begin_indexed_snapshot(&sql, &table, &cfg).await?;

    let name_only_matches = if let Some(ref snd) = params.sender
        && extra
    {
        sql.query_row(
            "SELECT 1 FROM mail_metadata m JOIN emails e ON e.id=m.email_id
             WHERE instr(lower(m.sender_name),lower(?))>0 AND instr(lower(e.sender),lower(?))=0 LIMIT 1",
            rusqlite::params![snd, snd],
            |_| Ok(true),
        )
        .unwrap_or(false)
    } else {
        false
    };
    let folder_is_glob = params
        .folder
        .as_deref()
        .is_some_and(|f| f.ends_with('/') || f.chars().any(|c| matches!(c, '*' | '?' | '[')));
    let complex_filters = name_only_matches
        || params.recipient.is_some()
        || params.has_attachments.is_some()
        || folder_is_glob;
    let native_filters = storage::metadata_ready(&sql, &snap.table).await? && !complex_filters;
    let predicate = if native_filters {
        metadata_predicate(
            params.folder.as_deref(),
            params.sender.as_deref(),
            params.since.as_deref(),
            params.until.as_deref(),
        )?
    } else {
        None
    };

    let allowed: Option<Vec<String>> = if filtered && !native_filters && semantic_weight > 0.0 {
        let mut stmt = sql.prepare(&format!("SELECT e.id FROM emails e WHERE {condition}"))?;
        let ids: Vec<String> = stmt
            .query_map(params_from_iter(sql_params.iter()), |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        if ids.is_empty() {
            let mut m = Map::new();
            m.insert("items".into(), json!([]));
            m.insert("count".into(), json!(0));
            m.insert("elapsed_ms".into(), json!(started.elapsed().as_millis() as u64));
            return Ok(finish(m, Some(&sql)));
        }
        Some(ids)
    } else {
        None
    };

    let terms: Vec<String> = if lexical_weight > 0.0 {
        let raw_tokens = text::tokens(&params.query)?;
        let mut seen_t = HashSet::new();
        raw_tokens
            .split_whitespace()
            .filter(|w| seen_t.insert((*w).to_string()))
            .take(24)
            .map(String::from)
            .collect()
    } else {
        Vec::new()
    };
    let expression = terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");

    let mut candidate_count = cfg.search_candidates.max(params.limit * 10);
    let candidate_cap = 5000usize;
    let search_deadline = Instant::now() + Duration::from_secs(5);
    let mut mail_rows: HashMap<String, Option<ChunkMailRow>> = HashMap::new();
    let rrf_k = cfg.rrf_k as f64;

    let mut output: Vec<Map<String, Value>>;
    let mut exhausted;
    let mut time_limited;

    loop {
        let mut parent_rows: Vec<String> = Vec::new();
        let vector_rows = if semantic_weight > 0.0 {
            vector_candidates(
                &snap.table,
                &vector,
                candidate_count,
                allowed.as_deref(),
                predicate.as_deref(),
                &cfg,
            )
            .await?
        } else {
            Vec::new()
        };

        let mut scores: HashMap<String, f64> = HashMap::new();
        let mut similarities: HashMap<String, f64> = HashMap::new();
        for (idx, (cid, dist)) in vector_rows.iter().enumerate() {
            let rank = (idx + 1) as f64;
            scores.insert(cid.clone(), semantic_weight / (rrf_k + rank));
            similarities.insert(cid.clone(), 1.0 - dist);
        }

        let mut lexical_rows: Vec<String> = Vec::new();
        if let Some(ref ident) = identifier {
            lexical_rows =
                identifier_candidates(&sql, ident, &condition, &sql_params, candidate_count)?;
            for (idx, cid) in lexical_rows.iter().enumerate() {
                let rank = (idx + 1) as f64;
                scores.insert(cid.clone(), 1.0 / (rrf_k + rank));
            }
        } else if !expression.is_empty() {
            let mut l_params = vec![rusqlite::types::Value::Text(expression.clone())];
            l_params.extend_from_slice(&sql_params);
            l_params.push(rusqlite::types::Value::Integer(candidate_count as i64));
            let q = format!(
                "SELECT l.chunk_id FROM lexical l JOIN chunks c ON c.id=l.chunk_id
                 JOIN emails e ON e.id=c.email_id WHERE lexical MATCH ? AND {condition}
                 AND l.rank MATCH 'bm25()' ORDER BY l.rank LIMIT ?"
            );
            let mut stmt = sql.prepare(&q)?;
            lexical_rows = stmt
                .query_map(params_from_iter(l_params.iter()), |r| r.get(0))?
                .collect::<std::result::Result<_, _>>()?;
            for (idx, cid) in lexical_rows.iter().enumerate() {
                let rank = (idx + 1) as f64;
                *scores.entry(cid.clone()).or_insert(0.0) += lexical_weight / (rrf_k + rank);
            }
        }

        if selected_mode == "thread" && lexical_weight > 0.0 && !filtered {
            parent_rows = threads::candidates(&sql, &expression, candidate_count)?;
            for (idx, cid) in parent_rows.iter().enumerate() {
                let rank = (idx + 1) as f64;
                *scores.entry(cid.clone()).or_insert(0.0) += lexical_weight / (rrf_k + rank);
            }
        }

        // Compute real cosine similarity for BM25-only candidates when min_similarity is set
        if params.min_similarity.is_some() {
            let missing_sim: Vec<String> = scores
                .keys()
                .filter(|cid| !similarities.contains_key(*cid))
                .cloned()
                .collect();
            let q_norm: f64 = vector.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>().sqrt();
            for chunk in missing_sim.chunks(FILTER_BATCH) {
                let cond = id_filter("id", chunk)?;
                let stream = snap
                    .table
                    .query()
                    .only_if(cond)
                    .select(Select::columns(&["id", "vector"]))
                    .limit(chunk.len())
                    .execute()
                    .await?;
                let batches: Vec<RecordBatch> = stream.try_collect().await?;
                for batch in &batches {
                    let Some(id_col) = batch
                        .column_by_name("id")
                        .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                    else {
                        continue;
                    };
                    for i in 0..batch.num_rows() {
                        if let Some(vals) = storage::extract_vector_from_batch(batch, "vector", i) {
                            let norm: f64 = vals
                                .iter()
                                .map(|&v| f64::from(v) * f64::from(v))
                                .sum::<f64>()
                                .sqrt();
                            if norm > 0.0 && q_norm > 0.0 {
                                let dot: f64 = vals
                                    .iter()
                                    .zip(vector.iter())
                                    .map(|(&a, &b)| f64::from(a) * f64::from(b))
                                    .sum();
                                similarities.insert(id_col.value(i).to_string(), dot / (norm * q_norm));
                            }
                        }
                    }
                }
            }
        }

        // Batch fetch metadata for uncached candidate chunks
        let missing_rows: Vec<String> = scores
            .keys()
            .filter(|cid| !mail_rows.contains_key(*cid))
            .cloned()
            .collect();
        for chunk in missing_rows.chunks(FILTER_BATCH) {
            for cid in chunk {
                mail_rows.insert(cid.clone(), None);
            }
            let placeholders = vec!["?"; chunk.len()].join(",");
            let q = format!(
                "SELECT c.id AS chunk_id,c.text AS snippet,
                 e.id,e.entry_id,e.store_id,e.subject,e.sender,e.received,e.folder,e.conversation_id
                 FROM chunks c JOIN emails e ON e.id=c.email_id
                 WHERE c.id IN ({placeholders}) AND {condition}"
            );
            let mut m_params: Vec<rusqlite::types::Value> = chunk
                .iter()
                .cloned()
                .map(rusqlite::types::Value::Text)
                .collect();
            m_params.extend_from_slice(&sql_params);
            let mut stmt = sql.prepare(&q)?;
            let mut rows = stmt.query(params_from_iter(m_params.iter()))?;
            while let Some(r) = rows.next()? {
                let cid: String = r.get(0)?;
                mail_rows.insert(
                    cid.clone(),
                    Some(ChunkMailRow {
                        chunk_id: cid,
                        snippet: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        id: r.get(2)?,
                        entry_id: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        store_id: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        subject: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        sender: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                        received: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                        folder: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                        conversation_id: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                    }),
                );
            }
        }

        let email_ids: Vec<String> = mail_rows
            .values()
            .filter_map(|opt| opt.as_ref().map(|r| r.id.clone()))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let extras = mail_metadata::lookup(&sql, &email_ids)?;
        let all_chunk_ids: Vec<String> = mail_rows.keys().cloned().collect();
        let source_names = attachments::sources(&sql, &all_chunk_ids)?;

        let mut ranked: Vec<(&String, f64)> = scores.iter().map(|(k, &v)| (k, v)).collect();
        ranked.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(b.0))
        });

        output = Vec::new();
        let mut seen_mails: HashSet<String> = HashSet::new();
        let mut seen_threads: HashSet<(String, String)> = HashSet::new();
        let mut seen_msg_ids: HashSet<String> = HashSet::new();

        for (cid, score) in ranked {
            if let Some(min_sim) = params.min_similarity {
                let sim = similarities.get(cid).copied().unwrap_or(-2.0);
                if sim < min_sim {
                    continue;
                }
            }
            let Some(Some(row)) = mail_rows.get(cid) else {
                continue;
            };
            if seen_mails.contains(&row.id) {
                continue;
            }
            let details = extras.get(&row.id);
            let message_id = details
                .and_then(|d| d.get("internet_message_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            if params.deduplicate
                && let Some(mid) = message_id
                && seen_msg_ids.contains(mid)
            {
                continue;
            }
            if let Some(mid) = message_id {
                seen_msg_ids.insert(mid.to_string());
            }
            seen_mails.insert(row.id.clone());

            let thread_key = (
                row.store_id.clone(),
                if row.conversation_id.is_empty() {
                    row.id.clone()
                } else {
                    row.conversation_id.clone()
                },
            );
            if group_by_thread && seen_threads.contains(&thread_key) {
                continue;
            }
            seen_threads.insert(thread_key);

            let mut item = Map::new();
            item.insert("mail_id".into(), json!(row.id));
            if let Some(att) = source_names.get(&row.chunk_id) {
                item.insert("attachment_name".into(), json!(att));
            }
            if let Some(d) = details {
                for (k, v) in d {
                    item.insert(k.clone(), v.clone());
                }
            }
            item.insert("entry_id".into(), json!(row.entry_id));
            item.insert("store_id".into(), json!(row.store_id));
            item.insert("subject".into(), json!(row.subject));
            item.insert("sender".into(), json!(row.sender));
            item.insert("received".into(), json!(row.received));
            item.insert("folder".into(), json!(row.folder));
            item.insert("conversation_id".into(), json!(row.conversation_id));
            item.insert(
                "snippet".into(),
                json!(contextual_snippet(&row.snippet, &params.query, &terms, 1800)),
            );
            item.insert("rank_score".into(), json!((score * 1_000_000.0).round() / 1_000_000.0));
            item.insert(
                "semantic_similarity".into(),
                match similarities.get(cid) {
                    Some(&s) => json!((s * 10_000.0).round() / 10_000.0),
                    None => Value::Null,
                },
            );
            if group_by_thread {
                item.insert("thread_mail_count".into(), json!(1));
            }
            output.push(item);
            if output.len() >= params.limit {
                break;
            }
        }

        exhausted = vector_rows.len() < candidate_count
            && lexical_rows.len() < candidate_count
            && parent_rows.len() < candidate_count;
        time_limited = Instant::now() >= search_deadline;

        if output.len() >= params.limit
            || exhausted
            || candidate_count >= candidate_cap
            || time_limited
        {
            break;
        }
        candidate_count = candidate_cap.min(candidate_count * 2);
    }

    // Batch thread_mail_count for non-thread grouped searches
    if group_by_thread && selected_mode != "thread" {
        let mut pairs: HashSet<(String, String)> = HashSet::new();
        for row in &output {
            let sid = row.get("store_id").and_then(|v| v.as_str()).unwrap_or("");
            let cid = row
                .get("conversation_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if !cid.is_empty() {
                pairs.insert((sid.to_string(), cid.to_string()));
            }
        }
        if !pairs.is_empty() {
            let pair_vec: Vec<(String, String)> = pairs.into_iter().collect();
            let where_sql = vec!["(store_id=? AND conversation_id=?)"; pair_vec.len()].join(" OR ");
            let mut t_params: Vec<rusqlite::types::Value> = Vec::with_capacity(pair_vec.len() * 2);
            for (s, c) in &pair_vec {
                t_params.push(rusqlite::types::Value::Text(s.clone()));
                t_params.push(rusqlite::types::Value::Text(c.clone()));
            }
            let q = format!(
                "SELECT store_id, conversation_id, count(*) FROM emails WHERE {where_sql} GROUP BY store_id, conversation_id"
            );
            let mut stmt = sql.prepare(&q)?;
            let mut rows = stmt.query(params_from_iter(t_params.iter()))?;
            let mut counts: HashMap<(String, String), i64> = HashMap::new();
            while let Some(r) = rows.next()? {
                counts.insert((r.get(0)?, r.get(1)?), r.get(2)?);
            }
            for row in &mut output {
                let sid = row.get("store_id").and_then(|v| v.as_str()).unwrap_or("");
                let cid = row
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let cnt = counts
                    .get(&(sid.to_string(), cid.to_string()))
                    .copied()
                    .unwrap_or(1);
                row.insert("thread_mail_count".into(), json!(cnt));
            }
        }
    }

    let mut result = Map::new();
    if selected_mode == "thread" {
        let ctx_started = Instant::now();
        result.insert("thread_index".into(), threads::status(&sql));
        result.insert(
            "thread_parent_search_used".into(),
            json!(lexical_weight > 0.0 && !filtered && threads::available(&sql)),
        );
        let ctx = threads::contexts(&sql, &mut output, &condition, &sql_params)?;
        result.insert("thread_context".into(), ctx);
        result.insert(
            "thread_context_ms".into(),
            json!(ctx_started.elapsed().as_millis() as u64),
        );
    }

    let count = output.len();
    result.insert("query".into(), json!(params.query));
    result.insert("count".into(), json!(count));
    result.insert(
        "items".into(),
        Value::Array(output.into_iter().map(Value::Object).collect()),
    );
    result.insert("embedding_ms".into(), json!(embedding_ms));
    result.insert("elapsed_ms".into(), json!(started.elapsed().as_millis() as u64));
    result.insert(
        "hybrid".into(),
        json!(selected_mode == "hybrid" || selected_mode == "thread"),
    );
    result.insert("search_mode".into(), json!(selected_mode));
    result.insert("deduplicate".into(), json!(params.deduplicate));
    result.insert("metadata_prefilter".into(), json!(native_filters));
    result.insert("vector_search_exact".into(), json!(cfg.search_exact));
    result.insert("search_nprobes".into(), json!(cfg.search_nprobes));
    result.insert("search_ef".into(), json!(cfg.search_ef));
    result.insert("query_cache_hit".into(), json!(query_cache_hit));
    result.insert("min_similarity".into(), json!(params.min_similarity));
    result.insert("candidate_limit".into(), json!(candidate_count));
    result.insert("candidate_cap".into(), json!(candidate_cap));
    result.insert(
        "candidate_limit_reached".into(),
        json!(count < params.limit && !exhausted && candidate_count >= candidate_cap),
    );
    result.insert(
        "candidate_time_limit_reached".into(),
        json!(count < params.limit && !exhausted && time_limited),
    );
    result.insert("grouped_by_thread".into(), json!(group_by_thread));
    result.insert("source".into(), json!("local_index"));
    result.insert(
        "freshness".into(),
        json!("As of last sync; use sync_index(action='start') to refresh."),
    );

    Ok(finish(result, Some(&sql)))
}
