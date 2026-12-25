//! Local vector ANN index optimization and cache/version compaction maintenance.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use lancedb::DistanceType;
use lancedb::index::Index;
use lancedb::index::vector::IvfHnswFlatIndexBuilder;
use lancedb::table::CompactionOptions;
use serde_json::{Value, json};

use crate::database;
use crate::error::{AppError, Result};
use crate::features;
use crate::jobs;
use crate::pyjson;
use crate::settings::Config;
use crate::storage;

pub async fn optimize(cfg_in: &Config) -> Result<Value> {
    let cfg = features::local_config_from(cfg_in)?;
    let _mlock = database::mutation_lock(&cfg)?;
    let (sql, table) = storage::open_index(&cfg, true).await?;
    let count = table.count_rows(None).await?;
    if count < 256 {
        return Ok(json!({
            "indexed": false,
            "rows": count,
            "note": "Small index uses exact vector search; ANN enabled from 256 chunks.",
        }));
    }

    let max_parts = (count / 256).min(4096);
    let partitions = cfg
        .ann_num_partitions
        .unwrap_or_else(|| (count / 256).clamp(1, 64));
    if partitions < 1 || partitions > max_parts {
        return Err(AppError::value(
            "ann_num_partitions requires at least 256 chunks per partition (maximum 4096)",
        ));
    }

    let published = database::prepare_vector_publication(&sql, &table).await?;
    let op: Result<()> = async {
        table
            .create_index(
                &["vector"],
                Index::IvfHnswFlat(
                    IvfHnswFlatIndexBuilder::default()
                        .distance_type(DistanceType::Cosine)
                        .num_partitions(partitions as u32),
                ),
            )
            .execute()
            .await?;
        sql.execute_batch("BEGIN")?;
        let pub_res = database::publish_vectors(&sql, &table).await;
        match pub_res {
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
    database::finish_vector_publication(&sql, &table, published, op.is_ok()).await?;
    op?;

    let indexes: Vec<String> = table
        .list_indices()
        .await?
        .into_iter()
        .map(|i| format!("{i:?}"))
        .collect();
    Ok(json!({
        "indexed": true,
        "rows": count,
        "partitions": partitions,
        "indexes": indexes,
    }))
}

pub async fn maintain(cfg_in: &Config) -> Result<Value> {
    let cfg = features::local_config_from(cfg_in)?;
    let _mlock = database::mutation_lock(&cfg)?;
    let (sql, table) = storage::open_index(&cfg, true).await?;

    sql.execute_batch("CREATE TEMP TABLE IF NOT EXISTS active_hashes(hash TEXT PRIMARY KEY); DELETE FROM active_hashes;")?;
    {
        let mut stmt = sql.prepare("SELECT text FROM chunks")?;
        let mut rows = stmt.query([])?;
        let mut batch = Vec::with_capacity(1000);
        while let Some(r) = rows.next()? {
            let txt: String = r.get(0)?;
            batch.push(pyjson::sha256_hex(&txt));
            if batch.len() >= 1000 {
                sql.execute_batch("BEGIN")?;
                for h in batch.drain(..) {
                    sql.execute("INSERT OR IGNORE INTO active_hashes VALUES (?)", [&h])?;
                }
                sql.execute_batch("COMMIT")?;
            }
        }
        if !batch.is_empty() {
            sql.execute_batch("BEGIN")?;
            for h in batch {
                sql.execute("INSERT OR IGNORE INTO active_hashes VALUES (?)", [&h])?;
            }
            sql.execute_batch("COMMIT")?;
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let cutoff = now - 7.0 * 86400.0;

    sql.execute_batch("BEGIN")?;
    let (removed, removed_aliases) = match (|| -> Result<(usize, usize)> {
        sql.execute(
            "INSERT OR IGNORE INTO active_hashes SELECT hash FROM embedding_pending",
            [],
        )?;
        let rem = sql.execute(
            "DELETE FROM embedding_cache WHERE hash NOT IN (SELECT hash FROM active_hashes)",
            [],
        )?;
        let rem_alias = sql.execute("DELETE FROM entry_aliases WHERE last_used < ?", [cutoff])?;
        sql.execute(
            "DELETE FROM query_cache WHERE hash NOT IN (SELECT hash FROM query_cache ORDER BY last_used DESC LIMIT ?)",
            [cfg.query_cache_size as i64],
        )?;
        Ok((rem, rem_alias))
    })() {
        Ok(counts) => {
            sql.execute_batch("COMMIT")?;
            counts
        }
        Err(e) => {
            let _ = sql.execute_batch("ROLLBACK");
            return Err(e);
        }
    };

    let _ = sql.execute_batch("PRAGMA wal_checkpoint(PASSIVE)");

    let opt_str = {
        let _rlock = database::reader_lock(&cfg)?;
        let published = database::pin_vectors(&sql, &table).await?;
        let tag_name = "outlook-rag-published";
        let mut tags = table.tags().await?;
        let existing = tags.list().await?;
        if existing.contains_key(tag_name) {
            tags.update(tag_name, published).await?;
        } else {
            tags.create(tag_name, published).await?;
        }

        let pub_ver = database::prepare_vector_publication(&sql, &table).await?;
        let opt_res: Result<String> = async {
            let stats = table
                .optimize_full(
                    CompactionOptions::default(),
                    Some(chrono::Duration::days(7)),
                    None,
                    Some(false),
                )
                .await?;
            sql.execute_batch("BEGIN")?;
            match database::publish_vectors(&sql, &table).await {
                Ok(()) => sql.execute_batch("COMMIT")?,
                Err(e) => {
                    let _ = sql.execute_batch("ROLLBACK");
                    return Err(e);
                }
            }
            Ok(format!("{stats:?}"))
        }
        .await;
        database::finish_vector_publication(&sql, &table, pub_ver, opt_res.is_ok()).await?;
        let summary = opt_res?;

        let vectors_dir = Path::new(&cfg.data_dir).join("vectors");
        let db = lancedb::connect(vectors_dir.to_string_lossy().as_ref())
            .execute()
            .await?;
        let current = storage::table_name(&sql)?;
        let all_tables = db.table_names().execute().await?;
        for name in all_tables {
            if name != current && is_managed_table_name(&name) {
                let _ = db.drop_table(&name, &[]).await;
            }
        }
        summary
    };

    let removed_logs = jobs::prune_logs(&cfg);
    Ok(json!({
        "removed_worker_logs": removed_logs,
        "removed_cached_embeddings": removed,
        "removed_entry_aliases": removed_aliases,
        "vector_maintenance": opt_str,
        "retention_days": 7,
    }))
}

fn is_managed_table_name(name: &str) -> bool {
    if name == "mail_chunks" {
        return true;
    }
    name.strip_prefix("mail_chunks_")
        .is_some_and(pyjson::is_job_id)
}
