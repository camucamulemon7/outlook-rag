//! Idempotent mail/chunk publication, embedding cache reuse, concurrent HTTP batching,
//! interleaved Sudachi tokenization, and failure tracking.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use chrono::Utc;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::TryStreamExt;
use lancedb::Table;
use lancedb::arrow::arrow_array::StringArray;
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use reqwest::Client;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};

use crate::database;
use crate::embeddings::{self, RequestBudget};
use crate::error::{AppError, Result};
use crate::mail_metadata::{self, MailMeta};
use crate::pyjson;
use crate::settings::Config;
use crate::storage::{self, ChunkVectorRow, VectorMetadata};
use crate::text;
use crate::threads;

#[derive(Debug, Clone, Default)]
pub struct ExtractedAttachment {
    pub name: String,
    pub text: String,
}

#[derive(Debug, Clone, Default)]
pub struct MailRecord {
    pub id: String,
    pub entry_id: String,
    pub store_id: String,
    pub folder: String,
    pub subject: String,
    pub sender: String,
    pub recipients: String,
    pub received: String,
    pub modified: String,
    pub body: String,
    pub conversation_id: String,
    pub meta: MailMeta,
    pub attachments: Vec<ExtractedAttachment>,
    pub attachment_errors: Vec<Value>,
}

#[derive(Debug, Clone, Default)]
pub struct UpsertStats {
    pub embedded_chunks: usize,
    pub cache_hits: usize,
    pub unchanged_content: usize,
    pub embedding_requests: usize,
    pub sanitized_emails: usize,
    pub prepare_ms: u64,
    pub embedding_ms: u64,
    pub tokenize_ms: u64,
    pub cache_write_ms: u64,
    pub vector_write_ms: u64,
    pub sql_write_ms: u64,
    pub threads_updated: usize,
    pub thread_update_ms: u64,
}

impl UpsertStats {
    pub fn merge_into_map(&self, map: &mut serde_json::Map<String, Value>) {
        let pairs: [(&str, u64); 13] = [
            ("embedded_chunks", self.embedded_chunks as u64),
            ("cache_hits", self.cache_hits as u64),
            ("unchanged_content", self.unchanged_content as u64),
            ("embedding_requests", self.embedding_requests as u64),
            ("sanitized_emails", self.sanitized_emails as u64),
            ("prepare_ms", self.prepare_ms),
            ("embedding_ms", self.embedding_ms),
            ("tokenize_ms", self.tokenize_ms),
            ("cache_write_ms", self.cache_write_ms),
            ("vector_write_ms", self.vector_write_ms),
            ("sql_write_ms", self.sql_write_ms),
            ("threads_updated", self.threads_updated as u64),
            ("thread_update_ms", self.thread_update_ms),
        ];
        for (k, v) in pairs {
            let prev = map.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
            map.insert(k.to_string(), json!(prev + v));
        }
    }

    pub fn to_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        self.merge_into_map(&mut m);
        Value::Object(m)
    }
}

pub async fn upsert_mails(
    mails: &[MailRecord],
    sql: &Connection,
    table: &Table,
    cfg: &Config,
    client: Option<&Client>,
    budget: Option<&RequestBudget>,
) -> Result<UpsertStats> {
    let mut stats = UpsertStats::default();
    database::pin_vectors(sql, table).await?;
    let prep_started = Instant::now();

    let mut changed: Vec<String> = Vec::new();
    let mut records: Vec<(String, String, usize, String, String)> = Vec::new(); // (cid, mid, pos, text, digest)
    let mut chunk_sources: HashMap<String, String> = HashMap::new();
    let mut metadata_changes: Vec<&MailRecord> = Vec::new();
    let mut unique: HashMap<String, String> = HashMap::new();

    for mail in mails {
        if !pyjson::is_sha256_hex(&mail.id) {
            return Err(AppError::value("Mail IDs must be SHA256 hex digests."));
        }
        let mut parts = text::chunks(
            &mail.subject,
            &mail.body,
            cfg.chunk_size,
            cfg.chunk_overlap,
            cfg.text_cleaning_version,
        )?;
        if cfg.index_attachments {
            for att in &mail.attachments {
                let offset = parts.len();
                let att_subj = format!("{} / {}", mail.subject, att.name);
                let more = text::chunks(&att_subj, &att.text, cfg.chunk_size, cfg.chunk_overlap, 1)?;
                for pos in offset..(offset + more.len()) {
                    chunk_sources.insert(format!("{}:{pos}", mail.id), att.name.clone());
                }
                parts.extend(more);
            }
        }

        let mut old_chunks: Vec<(String, String)> = Vec::new();
        {
            let mut stmt = sql.prepare("SELECT id, text FROM chunks WHERE email_id=? ORDER BY position")?;
            let mut rows = stmt.query([&mail.id])?;
            while let Some(r) = rows.next()? {
                old_chunks.push((r.get(0)?, r.get(1)?));
            }
        }
        let prev_texts: Vec<&str> = old_chunks.iter().map(|(_, t)| t.as_str()).collect();
        let parts_refs: Vec<&str> = parts.iter().map(String::as_str).collect();
        if parts_refs == prev_texts {
            let stream = table
                .query()
                .only_if(format!("email_id = '{}'", mail.id))
                .select(Select::columns(&["id"]))
                .limit(old_chunks.len() + 1)
                .execute()
                .await?;
            let batches = stream.try_collect::<Vec<_>>().await?;
            let mut present = HashSet::new();
            for batch in batches {
                if let Some(col) = batch
                    .column_by_name("id")
                    .and_then(|c| c.as_any().downcast_ref::<StringArray>())
                {
                    for i in 0..batch.num_rows() {
                        present.insert(col.value(i).to_string());
                    }
                }
            }
            let expected_ids: HashSet<String> = old_chunks.iter().map(|(id, _)| id.clone()).collect();
            if present == expected_ids {
                stats.unchanged_content += 1;
                if let Ok(old_meta) = sql.query_row(
                    "SELECT store_id, folder, coalesce(sender,''), coalesce(received,'') FROM emails WHERE id=?",
                    [&mail.id],
                    |r| {
                        Ok(VectorMetadata::from_fields(
                            &r.get::<_, String>(0)?,
                            &r.get::<_, String>(1)?,
                            &r.get::<_, String>(2)?,
                            &r.get::<_, String>(3)?,
                        ))
                    },
                ) {
                    let new_meta = VectorMetadata::from_fields(
                        &mail.store_id,
                        &mail.folder,
                        &mail.sender,
                        &mail.received,
                    );
                    if old_meta != new_meta {
                        metadata_changes.push(mail);
                    }
                }
                continue;
            }
        }

        changed.push(mail.id.clone());
        for (pos, part) in parts.into_iter().enumerate() {
            let digest = pyjson::sha256_hex(&part);
            let cid = format!("{}:{pos}", mail.id);
            unique.entry(digest.clone()).or_insert_with(|| part.clone());
            records.push((cid, mail.id.clone(), pos, part, digest));
        }
    }

    // Look up cached chunk embeddings
    let mut cached: HashMap<String, (Vec<f32>, String)> = HashMap::new();
    let digests: Vec<String> = unique.keys().cloned().collect();
    for chunk in digests.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let q = format!(
            "SELECT hash, vector, terms FROM embedding_cache WHERE hash IN ({placeholders})"
        );
        let mut stmt = sql.prepare(&q)?;
        let mut rows = stmt.query(params_from_iter(chunk.iter()))?;
        while let Some(r) = rows.next()? {
            let hash: String = r.get(0)?;
            let blob: Vec<u8> = r.get(1)?;
            let terms: String = r.get(2)?;
            if let Some(vec) = pyjson::le_bytes_to_f32s(&blob) {
                cached.insert(hash, (vec, terms));
            }
        }
    }

    let mut missing: Vec<(String, String)> = Vec::new();
    for (digest, text) in &unique {
        if !cached.contains_key(digest) {
            missing.push((digest.clone(), text.clone()));
        }
    }
    stats.cache_hits = records
        .iter()
        .filter(|(_, _, _, _, d)| cached.contains_key(d))
        .count();
    stats.prepare_ms = prep_started.elapsed().as_millis() as u64;

    // Protect completed embeddings from maintenance until mail is published
    {
        sql.execute_batch("BEGIN")?;
        let pending_res = (|| -> Result<()> {
            for mid in &changed {
                sql.execute("DELETE FROM embedding_pending WHERE email_id=?", [mid])?;
            }
            for (_, mid, _, _, digest) in &records {
                sql.execute(
                    "INSERT OR IGNORE INTO embedding_pending VALUES (?,?)",
                    rusqlite::params![mid, digest],
                )?;
            }
            Ok(())
        })();
        match pending_res {
            Ok(()) => sql.execute_batch("COMMIT")?,
            Err(e) => {
                let _ = sql.execute_batch("ROLLBACK");
                return Err(e);
            }
        }
    }

    // Build embedding batches respecting batch size & max batch chars
    if !missing.is_empty() {
        let owned_client;
        let http = match client {
            Some(c) => c,
            None => {
                owned_client = embeddings::build_http_client()?;
                &owned_client
            }
        };

        let mut batches: Vec<Vec<(String, String)>> = Vec::new();
        let mut current: Vec<(String, String)> = Vec::new();
        let mut chars = 0usize;
        for (digest, body) in &missing {
            let body_chars = pyjson::char_len(body);
            if !current.is_empty()
                && (current.len() >= cfg.embedding_batch_size
                    || chars + body_chars > cfg.embedding_max_batch_chars)
            {
                batches.push(std::mem::take(&mut current));
                chars = 0;
            }
            current.push((digest.clone(), body.clone()));
            chars += body_chars;
        }
        if !current.is_empty() {
            batches.push(current);
        }

        let embed_stage = Instant::now();
        let mut tokenize_dur = std::time::Duration::ZERO;
        let mut cache_dur = std::time::Duration::ZERO;
        let workers = cfg.embedding_concurrent_requests.max(1);
        let mut batch_iter = batches.into_iter();
        let mut in_flight = FuturesUnordered::new();

        async fn run_embed_batch(
            batch: Vec<(String, String)>,
            cfg: &Config,
            http: &Client,
            budget: Option<&RequestBudget>,
        ) -> (Vec<(String, String)>, Result<Vec<Vec<f32>>>) {
            let texts: Vec<String> = batch.iter().map(|(_, t)| t.clone()).collect();
            let res = embeddings::embed(&texts, cfg, false, Some(http), budget).await;
            (batch, res)
        }

        for _ in 0..workers {
            if let Some(batch) = batch_iter.next() {
                in_flight.push(run_embed_batch(batch, cfg, http, budget));
            }
        }

        let mut first_error: Option<AppError> = None;
        while let Some((batch, res)) = in_flight.next().await {
            match res {
                Ok(vectors) => {
                    if vectors.len() != batch.len() {
                        if first_error.is_none() {
                            first_error = Some(AppError::value(
                                "Embedding API returned an unexpected number of vectors.",
                            ));
                        }
                        continue;
                    }
                    let t_mark = Instant::now();
                    let mut entries = Vec::with_capacity(batch.len());
                    let mut tok_err = None;
                    for ((digest, body), vec) in batch.iter().zip(vectors) {
                        match text::tokens(body) {
                            Ok(terms) => {
                                let blob = pyjson::f32s_to_le_bytes(&vec);
                                cached.insert(digest.clone(), (vec, terms.clone()));
                                entries.push((digest.clone(), blob, terms));
                            }
                            Err(e) => {
                                tok_err = Some(e);
                                break;
                            }
                        }
                    }
                    tokenize_dur += t_mark.elapsed();
                    if let Some(e) = tok_err {
                        if first_error.is_none() {
                            first_error = Some(e);
                        }
                        continue;
                    }

                    let c_mark = Instant::now();
                    sql.execute_batch("BEGIN")?;
                    let c_res = (|| -> Result<()> {
                        for (digest, blob, terms) in &entries {
                            sql.execute(
                                "INSERT OR IGNORE INTO embedding_cache VALUES (?, ?, ?)",
                                rusqlite::params![digest, blob, terms],
                            )?;
                        }
                        Ok(())
                    })();
                    match c_res {
                        Ok(()) => sql.execute_batch("COMMIT")?,
                        Err(e) => {
                            let _ = sql.execute_batch("ROLLBACK");
                            if first_error.is_none() {
                                first_error = Some(e);
                            }
                            continue;
                        }
                    }
                    cache_dur += c_mark.elapsed();
                    stats.embedding_requests += 1;
                    stats.embedded_chunks += batch.len();

                    if first_error.is_none()
                        && let Some(next_batch) = batch_iter.next()
                    {
                        in_flight.push(run_embed_batch(next_batch, cfg, http, budget));
                    }
                }
                Err(e) => {
                    // Retain successes already in flight; launch no more batches.
                    if first_error.is_none() {
                        first_error = Some(e);
                    }
                }
            }
        }

        if let Some(err) = first_error {
            return Err(err);
        }

        let total_embed = embed_stage.elapsed();
        let pure_embed = total_embed.saturating_sub(tokenize_dur + cache_dur);
        stats.embedding_ms = pure_embed.as_millis() as u64;
        stats.tokenize_ms = tokenize_dur.as_millis() as u64;
        stats.cache_write_ms = cache_dur.as_millis() as u64;
    }

    // Atomic paired LanceDB + SQLite publication
    let published = database::prepare_vector_publication(sql, table).await?;
    let pub_res: Result<()> = async {
        let vec_stage = Instant::now();
        let native_metadata = storage::metadata_ready(sql, table).await?;
        if native_metadata {
            for mail in &metadata_changes {
                let meta = VectorMetadata::from_fields(
                    &mail.store_id,
                    &mail.folder,
                    &mail.sender,
                    &mail.received,
                );
                table
                    .update()
                    .only_if(format!("email_id = '{}'", mail.id))
                    .column("store_id", storage::sql_literal(&meta.store_id))
                    .column("folder", storage::sql_literal(&meta.folder))
                    .column("sender_lc", storage::sql_literal(&meta.sender_lc))
                    .column("received_date", storage::sql_literal(&meta.received_date))
                    .execute()
                    .await?;
            }
        }
        if !changed.is_empty() {
            let pred = format!(
                "email_id IN ({})",
                changed
                    .iter()
                    .map(|id| format!("'{id}'"))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            table.delete(&pred).await?;
            let mail_by_id: HashMap<&str, &MailRecord> =
                mails.iter().map(|m| (m.id.as_str(), m)).collect();
            let mut vec_rows = Vec::with_capacity(records.len());
            for (cid, mid, _, _, digest) in &records {
                let m = mail_by_id[mid.as_str()];
                vec_rows.push(ChunkVectorRow {
                    id: cid.clone(),
                    email_id: mid.clone(),
                    vector: cached[digest].0.clone(),
                    metadata: VectorMetadata::from_fields(
                        &m.store_id,
                        &m.folder,
                        &m.sender,
                        &m.received,
                    ),
                });
            }
            storage::add_rows(table, &vec_rows, cfg.vector_dimensions()?, native_metadata).await?;
        }
        stats.vector_write_ms = vec_stage.elapsed().as_millis() as u64;

        let sql_stage = Instant::now();
        sql.execute_batch("BEGIN")?;
        let tx_res = async {
            let mail_ids: Vec<String> = mails.iter().map(|m| m.id.clone()).collect();
            let mut affected_threads: BTreeSet<threads::ThreadOwner> =
                threads::previous(sql, &mail_ids)?;

            for mail_id in &changed {
                let mut old_ids = Vec::new();
                {
                    let mut stmt = sql.prepare("SELECT id FROM chunks WHERE email_id=?")?;
                    let mut rows = stmt.query([mail_id])?;
                    while let Some(r) = rows.next()? {
                        old_ids.push(r.get::<_, String>(0)?);
                    }
                }
                for cid in &old_ids {
                    sql.execute("DELETE FROM lexical WHERE chunk_id=?", [cid])?;
                    sql.execute("DELETE FROM identifiers WHERE chunk_id=?", [cid])?;
                }
                sql.execute("DELETE FROM chunks WHERE email_id=?", [mail_id])?;
            }

            for (cid, mid, pos, body, digest) in &records {
                sql.execute(
                    "INSERT INTO chunks VALUES (?, ?, ?, ?)",
                    rusqlite::params![cid, mid, *pos as i64, body],
                )?;
                if let Some(att_name) = chunk_sources.get(cid) {
                    sql.execute(
                        "INSERT OR REPLACE INTO chunk_sources VALUES (?,?)",
                        rusqlite::params![cid, att_name],
                    )?;
                }
                sql.execute(
                    "INSERT INTO lexical VALUES (?, ?)",
                    rusqlite::params![cid, &cached[digest].1],
                )?;
                for ident in text::identifiers(body) {
                    sql.execute(
                        "INSERT OR IGNORE INTO identifiers VALUES (?,?)",
                        rusqlite::params![ident, cid],
                    )?;
                }
            }

            let indexed_at = Utc::now().to_rfc3339();
            for mail in mails {
                sql.execute(
                    "INSERT OR REPLACE INTO emails VALUES (?,?,?,?,?,?,?,?,?,?,?,?)",
                    rusqlite::params![
                        &mail.id,
                        &mail.entry_id,
                        &mail.store_id,
                        &mail.folder,
                        &mail.subject,
                        &mail.sender,
                        &mail.recipients,
                        &mail.received,
                        &mail.modified,
                        &mail.body,
                        &mail.conversation_id,
                        &indexed_at,
                    ],
                )?;
                mail_metadata::save(sql, &mail.id, &mail.meta)?;
                if cfg.index_attachments {
                    let report = json!({
                        "indexed_files": mail.attachments.len(),
                        "errors": mail.attachment_errors,
                    });
                    sql.execute(
                        "INSERT OR REPLACE INTO attachment_reports VALUES (?,?)",
                        rusqlite::params![&mail.id, serde_json::to_string(&report)?],
                    )?;
                }
                sql.execute("DELETE FROM embedding_pending WHERE email_id=?", [&mail.id])?;
                affected_threads.insert(threads::identity(
                    &mail.id,
                    &mail.store_id,
                    &mail.conversation_id,
                ));
            }

            let th_stage = Instant::now();
            stats.threads_updated =
                threads::refresh(sql, &affected_threads, cfg.text_cleaning_version)?;
            stats.thread_update_ms = th_stage.elapsed().as_millis() as u64;
            database::publish_vectors(sql, table).await?;
            Ok::<(), AppError>(())
        }
        .await;
        match tx_res {
            Ok(()) => {
                sql.execute_batch("COMMIT")?;
                stats.sql_write_ms = sql_stage.elapsed().as_millis() as u64;
                Ok(())
            }
            Err(e) => {
                let _ = sql.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }
    .await;

    database::finish_vector_publication(sql, table, published, pub_res.is_ok()).await?;
    pub_res?;
    Ok(stats)
}

pub fn record_sync_failure(
    sql: &Connection,
    entry_id: &str,
    modified: &str,
    store_id: &str,
    folder: Option<&str>,
    err: &AppError,
) -> Result<()> {
    let mail_id = pyjson::sha256_hex(&format!("{store_id}:{entry_id}"));
    let prev_attempts: i64 = sql
        .query_row(
            "SELECT attempts FROM sync_failures WHERE mail_id=?",
            [&mail_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let attempts = prev_attempts + 1;
    let failed_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let shift = (attempts - 1).clamp(0, 7) as u32;
    let backoff = (30u64.saturating_mul(1u64 << shift)).min(3600) as f64;
    let next_retry = failed_at + backoff;

    sql.execute_batch("BEGIN")?;
    let res = (|| -> Result<()> {
        sql.execute(
            "INSERT OR REPLACE INTO sync_failures
            (mail_id,entry_id,store_id,folder,modified,attempts,error_type,next_retry,last_failed)
            VALUES (?,?,?,?,?,?,?,?,?)",
            rusqlite::params![
                &mail_id,
                entry_id,
                store_id,
                folder,
                modified,
                attempts,
                err.error_type(),
                next_retry,
                failed_at,
            ],
        )?;
        sql.execute(
            "INSERT OR REPLACE INTO sync_failure_details VALUES (?,?,?)",
            rusqlite::params![&mail_id, err.failure_reason(), failed_at],
        )?;
        Ok(())
    })();
    match res {
        Ok(()) => sql.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = sql.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(())
}

pub async fn remove_mail(mail_id: &str, sql: &Connection, table: &Table) -> Result<()> {
    if !pyjson::is_sha256_hex(mail_id) {
        return Err(AppError::value("Invalid mail_id"));
    }
    let published = database::prepare_vector_publication(sql, table).await?;
    let op = async {
        table.delete(&format!("email_id = '{mail_id}'")).await?;
        sql.execute_batch("BEGIN")?;
        let tx_res = async {
            let affected_threads = if threads::available(sql) {
                threads::previous(sql, &[mail_id.to_string()])?
            } else {
                BTreeSet::new()
            };
            let mut ids = Vec::new();
            {
                let mut stmt = sql.prepare("SELECT id FROM chunks WHERE email_id=?")?;
                let mut rows = stmt.query([mail_id])?;
                while let Some(r) = rows.next()? {
                    ids.push(r.get::<_, String>(0)?);
                }
            }
            for cid in &ids {
                sql.execute("DELETE FROM lexical WHERE chunk_id=?", [cid])?;
                sql.execute("DELETE FROM identifiers WHERE chunk_id=?", [cid])?;
            }
            sql.execute("DELETE FROM chunks WHERE email_id=?", [mail_id])?;
            sql.execute("DELETE FROM emails WHERE id=?", [mail_id])?;
            sql.execute("DELETE FROM embedding_pending WHERE email_id=?", [mail_id])?;
            if !affected_threads.is_empty() {
                let cleaning_ver = sql
                    .query_row(
                        "SELECT value FROM state WHERE key='embedding_identity'",
                        [],
                        |r| r.get::<_, String>(0),
                    )
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.get("chunk_version").and_then(|c| c.as_u64()))
                    .unwrap_or(2) as u8;
                threads::refresh(sql, &affected_threads, cleaning_ver)?;
            }
            database::publish_vectors(sql, table).await?;
            Ok::<(), AppError>(())
        }
        .await;
        match tx_res {
            Ok(()) => {
                sql.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(e) => {
                let _ = sql.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }
    .await;
    database::finish_vector_publication(sql, table, published, op.is_ok()).await?;
    op
}
