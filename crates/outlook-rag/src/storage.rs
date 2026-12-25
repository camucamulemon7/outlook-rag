//! Local index access, LanceDB schema/operations, doctor, rebuild-vectors, backup and restore.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::TryStreamExt;
use lancedb::arrow::arrow_array::{
    Array, FixedSizeListArray, Float32Array, RecordBatch, RecordBatchIterator, StringArray,
    types::Float32Type,
};
use lancedb::arrow::arrow_schema::{DataType, Field, Schema, SchemaRef};
use lancedb::index::Index;
use lancedb::index::scalar::BTreeIndexBuilder;
use lancedb::index::vector::IvfHnswFlatIndexBuilder;
use lancedb::query::{ExecutableQuery, QueryBase, Select};
use lancedb::{DistanceType, Table};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OpenFlags, params_from_iter};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::database;
use crate::error::{AppError, Result};
use crate::features;
use crate::pyjson;
use crate::settings::Config;
use crate::text;
use crate::threads;

pub const METADATA_COLUMNS: &[&str] = &["folder", "received_date", "sender_lc", "store_id"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VectorMetadata {
    pub store_id: String,
    pub folder: String,
    pub sender_lc: String,
    pub received_date: String,
}

impl VectorMetadata {
    pub fn from_fields(store_id: &str, folder: &str, sender: &str, received: &str) -> Self {
        Self {
            store_id: store_id.to_string(),
            folder: folder.to_string(),
            sender_lc: pyjson::ascii_lower(sender),
            received_date: pyjson::truncate_chars(received, 10).to_string(),
        }
    }
}

/// Arrow schema matching Python `storage.schema(dimensions)` identically:
/// `id`, `email_id`, `vector: FixedSizeList(Float32, dims)`, `folder`, `received_date`, `sender_lc`, `store_id`.
pub fn arrow_schema(dimensions: usize) -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, true),
        Field::new("email_id", DataType::Utf8, true),
        Field::new(
            "vector",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                dimensions as i32,
            ),
            true,
        ),
        Field::new("folder", DataType::Utf8, true),
        Field::new("received_date", DataType::Utf8, true),
        Field::new("sender_lc", DataType::Utf8, true),
        Field::new("store_id", DataType::Utf8, true),
    ]))
}

/// Legacy Arrow schema without metadata columns (used when writing to legacy Lance tables).
pub fn legacy_arrow_schema(dimensions: usize) -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Utf8, true),
        Field::new("email_id", DataType::Utf8, true),
        Field::new(
            "vector",
            DataType::FixedSizeList(
                Arc::new(Field::new("item", DataType::Float32, true)),
                dimensions as i32,
            ),
            true,
        ),
    ]))
}

#[derive(Debug, Clone)]
pub struct ChunkVectorRow {
    pub id: String,
    pub email_id: String,
    pub vector: Vec<f32>,
    pub metadata: VectorMetadata,
}

pub fn build_record_batch(
    rows: &[ChunkVectorRow],
    dimensions: usize,
    include_metadata: bool,
) -> Result<RecordBatch> {
    let schema = if include_metadata {
        arrow_schema(dimensions)
    } else {
        legacy_arrow_schema(dimensions)
    };
    let ids = Arc::new(StringArray::from(
        rows.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
    ));
    let email_ids = Arc::new(StringArray::from(
        rows.iter().map(|r| r.email_id.as_str()).collect::<Vec<_>>(),
    ));
    let vectors = Arc::new(
        FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
            rows.iter()
                .map(|r| Some(r.vector.iter().copied().map(Some).collect::<Vec<_>>())),
            dimensions as i32,
        ),
    );
    let columns: Vec<Arc<dyn Array>> = if include_metadata {
        let folders = Arc::new(StringArray::from(
            rows.iter()
                .map(|r| r.metadata.folder.as_str())
                .collect::<Vec<_>>(),
        ));
        let received_dates = Arc::new(StringArray::from(
            rows.iter()
                .map(|r| r.metadata.received_date.as_str())
                .collect::<Vec<_>>(),
        ));
        let sender_lcs = Arc::new(StringArray::from(
            rows.iter()
                .map(|r| r.metadata.sender_lc.as_str())
                .collect::<Vec<_>>(),
        ));
        let store_ids = Arc::new(StringArray::from(
            rows.iter()
                .map(|r| r.metadata.store_id.as_str())
                .collect::<Vec<_>>(),
        ));
        vec![
            ids,
            email_ids,
            vectors,
            folders,
            received_dates,
            sender_lcs,
            store_ids,
        ]
    } else {
        vec![ids, email_ids, vectors]
    };

    RecordBatch::try_new(schema, columns)
        .map_err(|e| AppError::Lance(format!("Failed to build Arrow RecordBatch: {e}")))
}

pub async fn add_rows(
    table: &Table,
    rows: &[ChunkVectorRow],
    dimensions: usize,
    include_metadata: bool,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let batch = build_record_batch(rows, dimensions, include_metadata)?;
    let schema = batch.schema();
    let reader: Box<dyn lancedb::arrow::arrow_array::RecordBatchReader + Send> =
        Box::new(RecordBatchIterator::new(vec![Ok(batch)].into_iter(), schema));
    table.add(reader).execute().await?;
    Ok(())
}

pub fn sql_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub fn table_name(sql: &Connection) -> Result<String> {
    let name: String = sql
        .query_row(
            "SELECT value FROM state WHERE key='vector_table'",
            [],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "mail_chunks".to_string());
    if name != "mail_chunks" {
        let rest = name
            .strip_prefix("mail_chunks_")
            .filter(|s| pyjson::is_job_id(s));
        if rest.is_none() {
            return Err(AppError::value("Invalid published vector table"));
        }
    }
    Ok(name)
}

pub async fn current_table(sql: &Connection, cfg: &Config) -> Result<Table> {
    let path = Path::new(&cfg.data_dir).join("vectors");
    if !path.is_dir() {
        return Err(AppError::value(
            "Vector index missing; run rebuild-vectors from the embedding cache.",
        ));
    }
    let db = lancedb::connect(path.to_string_lossy().as_ref())
        .execute()
        .await?;
    let name = table_name(sql)?;
    Ok(db.open_table(&name).execute().await?)
}

/// Open an initialized index without DDL, WAL changes, or identity writes.
pub async fn open_index(cfg: &Config, writable: bool) -> Result<(Connection, Table)> {
    let path = Path::new(&cfg.data_dir).join("metadata.sqlite");
    if !path.is_file() {
        return Err(AppError::value(
            "Index not initialized. Use sync_index(action='start') first.",
        ));
    }
    let flags = if writable {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let sql = Connection::open_with_flags(&path, flags)?;
    sql.busy_timeout(Duration::from_secs(5))?;

    let identity: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='embedding_identity'",
            [],
            |r| r.get(0),
        )
        .ok();
    let expected = cfg.index_identity()?;
    if identity.as_deref() != Some(expected.as_str()) {
        return Err(AppError::value(
            "Index configuration changed. Select the matching data_dir and settings.",
        ));
    }

    let table = {
        let _rlock = database::reader_lock(cfg)?;
        sql.execute_batch("BEGIN")?;
        let res = async {
            let tbl = current_table(&sql, cfg).await?;
            database::pin_vectors(&sql, &tbl).await?;
            Ok::<Table, AppError>(tbl)
        }
        .await;
        let _ = sql.execute_batch("ROLLBACK");
        res?
    };

    Ok((sql, table))
}

pub async fn metadata_ready(sql: &Connection, table: &Table) -> Result<bool> {
    let flag: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='vector_metadata'",
            [],
            |r| r.get(0),
        )
        .ok();
    if flag.as_deref() != Some("1") {
        return Ok(false);
    }
    let schema = table.schema().await?;
    let names: HashSet<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
    Ok(METADATA_COLUMNS.iter().all(|c| names.contains(c)))
}

pub async fn vector_status(table: &Table) -> Result<Value> {
    let indices = table.list_indices().await?;
    let vector_idx = indices
        .iter()
        .find(|idx| idx.columns.iter().any(|c| c == "vector"));
    if let Some(idx) = vector_idx
        && let Ok(Some(stats)) = table.index_stats(&idx.name).await
    {
        return Ok(json!({
            "search": "ann",
            "indexed_rows": stats.num_indexed_rows,
            "unindexed_rows": stats.num_unindexed_rows,
            "index_type": format!("{:?}", stats.index_type),
        }));
    }
    let rows = table.count_rows(None).await?;
    Ok(json!({
        "search": "exact",
        "indexed_rows": 0,
        "unindexed_rows": rows,
        "index_type": Value::Null,
    }))
}

pub async fn update_folder(
    sql: &Connection,
    table: &Table,
    folder: &str,
    mail_id: Option<&str>,
    store_id: Option<&str>,
    old_folder: Option<&str>,
) -> Result<()> {
    let needs_update: Option<i64> = if let Some(mid) = mail_id {
        sql.query_row(
            "SELECT 1 FROM emails WHERE id=? AND folder<>? LIMIT 1",
            rusqlite::params![mid, folder],
            |r| r.get(0),
        )
        .ok()
    } else {
        sql.query_row(
            "SELECT 1 FROM emails WHERE store_id=? AND folder=? AND folder<>? LIMIT 1",
            rusqlite::params![store_id.unwrap_or(""), old_folder.unwrap_or(""), folder],
            |r| r.get(0),
        )
        .ok()
    };
    if needs_update.is_none() {
        return Ok(());
    }

    let published = database::prepare_vector_publication(sql, table).await?;
    let op = async {
        if metadata_ready(sql, table).await? {
            let predicate = if let Some(mid) = mail_id {
                format!("email_id={}", sql_literal(mid))
            } else {
                format!(
                    "store_id={} AND folder={}",
                    sql_literal(store_id.unwrap_or("")),
                    sql_literal(old_folder.unwrap_or(""))
                )
            };
            table
                .update()
                .only_if(predicate)
                .column("folder", sql_literal(folder))
                .execute()
                .await?;
        }
        sql.execute_batch("BEGIN")?;
        let sql_res = async {
            if let Some(mid) = mail_id {
                sql.execute("UPDATE emails SET folder=? WHERE id=?", rusqlite::params![folder, mid])?;
            } else {
                sql.execute(
                    "UPDATE emails SET folder=? WHERE store_id=? AND folder=?",
                    rusqlite::params![folder, store_id.unwrap_or(""), old_folder.unwrap_or("")],
                )?;
            }
            database::publish_vectors(sql, table).await?;
            Ok::<(), AppError>(())
        }
        .await;
        match sql_res {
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

pub async fn update_dates(
    sql: &Connection,
    table: &Table,
    mail_id: &str,
    received: &str,
    modified: &str,
    cfg: &Config,
) -> Result<()> {
    let previous: Option<(String, String)> = sql
        .query_row(
            "SELECT coalesce(received,''), coalesce(modified,'') FROM emails WHERE id=?",
            [mail_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let Some((prev_rec, prev_mod)) = previous else {
        return Ok(());
    };
    if prev_rec == received && prev_mod == modified {
        return Ok(());
    }

    let published = database::prepare_vector_publication(sql, table).await?;
    let op = async {
        if metadata_ready(sql, table).await? {
            let rec_date = pyjson::truncate_chars(received, 10);
            table
                .update()
                .only_if(format!("email_id={}", sql_literal(mail_id)))
                .column("received_date", sql_literal(rec_date))
                .execute()
                .await?;
        }
        sql.execute_batch("BEGIN")?;
        let sql_res = async {
            let affected = threads::previous(sql, &[mail_id.to_string()])?;
            sql.execute(
                "UPDATE emails SET received=?, modified=? WHERE id=?",
                rusqlite::params![received, modified, mail_id],
            )?;
            threads::refresh(sql, &affected, cfg.text_cleaning_version)?;
            database::publish_vectors(sql, table).await?;
            Ok::<(), AppError>(())
        }
        .await;
        match sql_res {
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

struct CachedChunkInfo {
    id: String,
    email_id: String,
    text: String,
    metadata: VectorMetadata,
}

fn load_cached_vector_batches(
    sql: &Connection,
    dimensions: usize,
) -> Result<Vec<Vec<ChunkVectorRow>>> {
    let mut stmt = sql.prepare(
        "SELECT c.id, c.email_id, c.text, e.store_id, e.folder, coalesce(e.sender,''), coalesce(e.received,'')
         FROM chunks c JOIN emails e ON e.id=c.email_id ORDER BY c.id",
    )?;
    let mut rows = stmt.query([])?;
    let mut all_chunks = Vec::new();
    while let Some(r) = rows.next()? {
        let store_id: String = r.get(3)?;
        let folder: String = r.get(4)?;
        let sender: String = r.get(5)?;
        let received: String = r.get(6)?;
        all_chunks.push(CachedChunkInfo {
            id: r.get(0)?,
            email_id: r.get(1)?,
            text: r.get(2)?,
            metadata: VectorMetadata::from_fields(&store_id, &folder, &sender, &received),
        });
    }

    let mut batches = Vec::new();
    for chunk in all_chunks.chunks(500) {
        let digests: Vec<String> = chunk
            .iter()
            .map(|c| pyjson::sha256_hex(&c.text))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let placeholders = vec!["?"; digests.len()].join(",");
        let q = format!("SELECT hash, vector FROM embedding_cache WHERE hash IN ({placeholders})");
        let mut cstmt = sql.prepare(&q)?;
        let mut crows = cstmt.query(params_from_iter(digests.iter()))?;
        let mut values: HashMap<String, Vec<u8>> = HashMap::new();
        while let Some(r) = crows.next()? {
            values.insert(r.get(0)?, r.get(1)?);
        }

        let mut decoded: HashMap<String, Vec<f32>> = HashMap::new();
        for digest in &digests {
            let blob = values.get(digest).ok_or_else(|| {
                AppError::value(
                    "Embedding cache incomplete; published vectors were not changed. Re-sync missing content.",
                )
            })?;
            if blob.len() != dimensions * 4 {
                return Err(AppError::value(
                    "Embedding cache incomplete; published vectors were not changed. Re-sync missing content.",
                ));
            }
            let vec = pyjson::le_bytes_to_f32s(blob).ok_or_else(|| {
                AppError::value(
                    "Embedding cache contains an invalid vector; published vectors were not changed.",
                )
            })?;
            if !vec.iter().all(|v| v.is_finite()) || !vec.iter().any(|&v| v != 0.0) {
                return Err(AppError::value(
                    "Embedding cache contains an invalid vector; published vectors were not changed.",
                ));
            }
            decoded.insert(digest.clone(), vec);
        }

        let mut out = Vec::with_capacity(chunk.len());
        for c in chunk {
            let digest = pyjson::sha256_hex(&c.text);
            out.push(ChunkVectorRow {
                id: c.id.clone(),
                email_id: c.email_id.clone(),
                vector: decoded[&digest].clone(),
                metadata: c.metadata.clone(),
            });
        }
        batches.push(out);
    }
    Ok(batches)
}

/// Rebuild a new LanceDB generation + BTree/IVF-HNSW-Flat + lexical + identifiers from `embedding_cache`.
pub async fn rebuild_vectors(cfg: &Config) -> Result<Value> {
    let _mlock = database::mutation_lock(cfg)?;
    let source = features::open_stored_sql(cfg)?
        .ok_or_else(|| AppError::value("Index not initialized"))?;
    let root = Path::new(&cfg.data_dir);
    let vectors_dir = root.join("vectors");
    fs::create_dir_all(&vectors_dir)?;
    let db = lancedb::connect(vectors_dir.to_string_lossy().as_ref())
        .execute()
        .await?;
    let name = format!("mail_chunks_{}", Uuid::new_v4().simple());
    let dims = cfg.vector_dimensions()?;
    let table = db
        .create_empty_table(&name, arrow_schema(dims))
        .execute()
        .await?;

    let mut published = false;
    let res: Result<Value> = async {
        let expected: usize =
            source.query_row("SELECT count(*) FROM chunks", [], |r| r.get::<_, i64>(0))? as usize;
        let batches = load_cached_vector_batches(&source, dims)?;
        for batch in &batches {
            add_rows(&table, batch, dims, true).await?;
        }
        if table.count_rows(None).await? != expected {
            return Err(AppError::value(
                "Orphan chunks found; vector generation was not published.",
            ));
        }
        for column in ["folder", "received_date"] {
            table
                .create_index(&[column], Index::BTree(BTreeIndexBuilder::default()))
                .execute()
                .await?;
        }
        if expected >= 256 {
            let partitions = (expected / 256).clamp(1, 64) as u32;
            table
                .create_index(
                    &["vector"],
                    Index::IvfHnswFlat(
                        IvfHnswFlatIndexBuilder::default()
                            .distance_type(DistanceType::Cosine)
                            .num_partitions(partitions),
                    ),
                )
                .execute()
                .await?;
        }

        let version = table.version().await?;
        let _rlock = database::reader_lock(cfg)?;
        let mut sql = Connection::open(root.join("metadata.sqlite"))?;
        sql.busy_timeout(Duration::from_secs(5))?;
        let tx = sql.transaction()?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS identifiers(identifier TEXT,chunk_id TEXT,PRIMARY KEY(identifier,chunk_id));
             CREATE INDEX IF NOT EXISTS identifiers_chunk ON identifiers(chunk_id);
             DELETE FROM identifiers;
             DELETE FROM lexical;",
        )?;

        let mut cstmt = source.prepare("SELECT id, text FROM chunks")?;
        let mut crows = cstmt.query([])?;
        let mut chunk_pairs: Vec<(String, String)> = Vec::new();
        while let Some(r) = crows.next()? {
            chunk_pairs.push((r.get(0)?, r.get(1)?));
        }
        for batch in chunk_pairs.chunks(500) {
            for (cid, body) in batch {
                for ident in text::identifiers(body) {
                    tx.execute(
                        "INSERT OR IGNORE INTO identifiers VALUES (?,?)",
                        rusqlite::params![ident, cid],
                    )?;
                }
            }
            let digests: Vec<String> = batch
                .iter()
                .map(|(_, t)| pyjson::sha256_hex(t))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let placeholders = vec!["?"; digests.len()].join(",");
            let q =
                format!("SELECT hash, terms FROM embedding_cache WHERE hash IN ({placeholders})");
            let mut tstmt = source.prepare(&q)?;
            let mut trows = tstmt.query(params_from_iter(digests.iter()))?;
            let mut terms: HashMap<String, String> = HashMap::new();
            while let Some(r) = trows.next()? {
                terms.insert(r.get(0)?, r.get(1)?);
            }
            for (cid, body) in batch {
                let d = pyjson::sha256_hex(body);
                let tm = terms.get(&d).ok_or_else(|| {
                    AppError::value("Embedding cache incomplete; lexical rebuild aborted.")
                })?;
                tx.execute(
                    "INSERT INTO lexical VALUES (?,?)",
                    rusqlite::params![cid, tm],
                )?;
            }
        }
        for (k, v) in [
            ("vector_table", name.as_str()),
            ("vector_version", &version.to_string()),
            ("vector_metadata", "1"),
            ("identifiers_ready", "1"),
        ] {
            tx.execute(
                "INSERT OR REPLACE INTO state VALUES (?,?)",
                rusqlite::params![k, v],
            )?;
        }
        tx.commit()?;
        published = true;

        Ok(json!({
            "rebuilt": true,
            "rows": expected,
            "embedding_requests": 0,
            "metadata_filters": true,
            "note": "Previous generations remain until CLI maintain; keep a backup of SQLite and vectors together.",
        }))
    }
    .await;

    if !published && table_name(&source).ok().as_deref() != Some(name.as_str()) {
        let _ = db.drop_table(&name, &[]).await;
    }
    res
}

/// Inspect a consistent SQLite + LanceDB publication without mutating either database.
pub async fn doctor(cfg: &Config) -> Result<Value> {
    let opened = open_index(cfg, false).await;
    let (sql, table) = match opened {
        Ok(pair) => pair,
        Err(_) => {
            let source = features::open_stored_sql(cfg)?;
            let Some(source) = source else {
                return Ok(json!({
                    "healthy": false,
                    "problems": ["index_missing"],
                    "cached_rebuild_available": false,
                    "embedding_requests": 0,
                }));
            };
            let dims = cfg.vector_dimensions()?;
            let complete = load_cached_vector_batches(&source, dims).is_ok();
            let chunks: i64 =
                source.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))?;
            return Ok(json!({
                "healthy": false,
                "problems": ["vector_publication_unavailable"],
                "chunks": chunks,
                "cached_rebuild_available": complete,
                "embedding_requests": 0,
            }));
        }
    };

    let snap = database::begin_indexed_snapshot(&sql, &table, cfg).await?;
    let mut problems: Vec<String> = Vec::new();
    let integrity: String = sql.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        problems.push("sqlite_integrity".into());
    }
    let chunks: usize =
        sql.query_row("SELECT count(*) FROM chunks", [], |r| r.get::<_, i64>(0))? as usize;
    let rows = snap.table.count_rows(None).await?;
    if chunks != rows {
        problems.push("vector_count".into());
    }

    let dims = cfg.vector_dimensions()?;
    let schema = snap.table.schema().await?;
    let vec_dim_ok = schema
        .field_with_name("vector")
        .ok()
        .is_some_and(|f| matches!(f.data_type(), DataType::FixedSizeList(_, n) if *n == dims as i32));
    if !vec_dim_ok {
        problems.push("vector_dimensions".into());
    }

    let native = metadata_ready(&sql, &snap.table).await?;
    let columns: Vec<&str> = if native {
        vec!["id", "email_id", "folder", "received_date", "sender_lc", "store_id"]
    } else {
        vec!["id", "email_id"]
    };

    let mut vector_map: HashMap<String, String> = HashMap::with_capacity(rows);
    let mut metadata_mismatch = false;
    let stream = snap
        .table
        .query()
        .select(Select::columns(&columns))
        .execute()
        .await?;
    let batches: Vec<RecordBatch> = stream.try_collect().await?;
    for batch in &batches {
        let id_col = batch
            .column_by_name("id")
            .and_then(|c| c.as_any().downcast_ref::<StringArray>());
        let eid_col = batch
            .column_by_name("email_id")
            .and_then(|c| c.as_any().downcast_ref::<StringArray>());
        let (Some(id_col), Some(eid_col)) = (id_col, eid_col) else {
            continue;
        };
        let mut batch_eids: HashSet<String> = HashSet::new();
        for i in 0..batch.num_rows() {
            let cid = id_col.value(i).to_string();
            let eid = eid_col.value(i).to_string();
            vector_map.insert(cid, eid.clone());
            if native {
                batch_eids.insert(eid);
            }
        }
        if native && !batch_eids.is_empty() {
            let eids_vec: Vec<String> = batch_eids.into_iter().collect();
            let mut mail_meta: HashMap<String, VectorMetadata> = HashMap::new();
            for group in eids_vec.chunks(500) {
                let placeholders = vec!["?"; group.len()].join(",");
                let q = format!(
                    "SELECT id, store_id, folder, coalesce(sender,''), coalesce(received,'') FROM emails WHERE id IN ({placeholders})"
                );
                let mut mstmt = sql.prepare(&q)?;
                let mut mrows = mstmt.query(params_from_iter(group.iter()))?;
                while let Some(r) = mrows.next()? {
                    let id: String = r.get(0)?;
                    let sid: String = r.get(1)?;
                    let fld: String = r.get(2)?;
                    let snd: String = r.get(3)?;
                    let rec: String = r.get(4)?;
                    mail_meta.insert(id, VectorMetadata::from_fields(&sid, &fld, &snd, &rec));
                }
            }
            let f_col = batch
                .column_by_name("folder")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            let r_col = batch
                .column_by_name("received_date")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            let s_col = batch
                .column_by_name("sender_lc")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            let st_col = batch
                .column_by_name("store_id")
                .and_then(|c| c.as_any().downcast_ref::<StringArray>());
            if let (Some(f_col), Some(r_col), Some(s_col), Some(st_col)) = (f_col, r_col, s_col, st_col) {
                for i in 0..batch.num_rows() {
                    let eid = eid_col.value(i);
                    let actual = VectorMetadata {
                        store_id: st_col.value(i).to_string(),
                        folder: f_col.value(i).to_string(),
                        sender_lc: s_col.value(i).to_string(),
                        received_date: r_col.value(i).to_string(),
                    };
                    if mail_meta.get(eid) != Some(&actual) {
                        metadata_mismatch = true;
                    }
                }
            }
        }
    }
    if metadata_mismatch {
        problems.push("vector_metadata".into());
    }

    let mut vector_ids_bad = false;
    {
        let mut cstmt = sql.prepare("SELECT id, email_id FROM chunks")?;
        let mut crows = cstmt.query([])?;
        while let Some(r) = crows.next()? {
            let cid: String = r.get(0)?;
            let eid: String = r.get(1)?;
            if vector_map.get(&cid).map(String::as_str) != Some(eid.as_str()) {
                vector_ids_bad = true;
                break;
            }
        }
    }
    if vector_ids_bad {
        problems.push("vector_ids".into());
    }

    let has_orphans: Option<i64> = sql
        .query_row(
            "SELECT 1 FROM chunks c LEFT JOIN emails e ON c.email_id=e.id WHERE e.id IS NULL LIMIT 1",
            [],
            |r| r.get(0),
        )
        .ok();
    if has_orphans.is_some() {
        problems.push("orphan_chunks".into());
    }

    let lexical_count: usize =
        sql.query_row("SELECT count(*) FROM lexical", [], |r| r.get::<_, i64>(0))? as usize;
    let mut lex_ids: HashSet<String> = HashSet::with_capacity(lexical_count);
    {
        let mut lstmt = sql.prepare("SELECT chunk_id FROM lexical")?;
        let mut lrows = lstmt.query([])?;
        while let Some(r) = lrows.next()? {
            lex_ids.insert(r.get(0)?);
        }
    }
    let mut lex_missing = lexical_count != chunks;
    if !lex_missing {
        let mut cstmt = sql.prepare("SELECT id FROM chunks")?;
        let mut crows = cstmt.query([])?;
        while let Some(r) = crows.next()? {
            let cid: String = r.get(0)?;
            if !lex_ids.contains(&cid) {
                lex_missing = true;
                break;
            }
        }
    }
    if lex_missing {
        problems.push("lexical_index".into());
    }

    let mut cache_complete = !problems.iter().any(|p| p == "orphan_chunks");
    if load_cached_vector_batches(&sql, dims).is_err() {
        cache_complete = false;
        problems.push("embedding_cache".into());
    }

    let emails: i64 = sql.query_row("SELECT count(*) FROM emails", [], |r| r.get(0))?;
    Ok(json!({
        "healthy": problems.is_empty(),
        "problems": problems,
        "emails": emails,
        "chunks": chunks,
        "vector_rows": rows,
        "cached_rebuild_available": cache_complete,
        "metadata_filters": native,
        "live_outlook_access": false,
        "embedding_requests": 0,
    }))
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &dst_path)?;
        } else {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}

/// Pair SQLite's Online Backup API with its pinned LanceDB generation.
pub async fn backup_index(cfg: &Config, destination: &str) -> Result<Value> {
    let target = resolve_path(destination);
    let root = resolve_path(&cfg.data_dir);
    if target == root || target.starts_with(&root) {
        return Err(AppError::value("Backup destination must be outside data_dir"));
    }
    let _mlock = database::mutation_lock(cfg)?;
    let (sql, table) = open_index(cfg, false).await?;
    if target.exists() {
        return Err(AppError::value("Backup destination already exists"));
    }
    fs::create_dir_all(&target)?;

    let res: Result<Value> = async {
        let _snap = database::begin_indexed_snapshot(&sql, &table, cfg).await?;
        {
            let mut dest_conn = Connection::open(target.join("metadata.sqlite"))?;
            let backup = Backup::new(&sql, &mut dest_conn)?;
            backup.run_to_completion(100, Duration::from_millis(10), None)?;
        }
        let name = table_name(&sql)?;
        let src_lance = root.join("vectors").join(format!("{name}.lance"));
        let dst_lance = target.join("vectors").join(format!("{name}.lance"));
        copy_dir_recursive(&src_lance, &dst_lance)?;
        Ok(json!({
            "backed_up": true,
            "destination": target.to_string_lossy(),
            "embedding_requests": 0,
        }))
    }
    .await;

    if res.is_err() {
        let _ = fs::remove_dir_all(&target);
    }
    res
}

/// Restore a paired backup into a brand-new directory and verify integrity via `doctor()`.
pub async fn restore_index(cfg: &Config, source: &str, destination: &str) -> Result<Value> {
    let origin = resolve_path(source);
    let target = resolve_path(destination);
    if target == origin || target.starts_with(&origin) {
        return Err(AppError::value(
            "Restore destination must be outside the backup directory",
        ));
    }
    if target.exists() {
        return Err(AppError::value("Restore destination already exists"));
    }
    if !origin.join("metadata.sqlite").is_file() || !origin.join("vectors").is_dir() {
        return Err(AppError::value("Backup requires metadata.sqlite and vectors"));
    }

    let mut restored_cfg = cfg.clone();
    if restored_cfg.dimensions.is_none() {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let sql = Connection::open_with_flags(origin.join("metadata.sqlite"), flags)?;
        let raw_id: String = sql.query_row(
            "SELECT value FROM state WHERE key='embedding_identity'",
            [],
            |r| r.get(0),
        )?;
        let parsed: Value = serde_json::from_str(&raw_id)?;
        let dims = parsed
            .get("dimensions")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| AppError::value("Invalid backup embedding identity"))?
            as usize;
        restored_cfg.dimensions = Some(dims);
        restored_cfg.apply_qwen_defaults();
    }

    fs::create_dir_all(&target)?;
    let res: Result<Value> = async {
        fs::copy(origin.join("metadata.sqlite"), target.join("metadata.sqlite"))?;
        copy_dir_recursive(&origin.join("vectors"), &target.join("vectors"))?;
        restored_cfg.data_dir = target.to_string_lossy().into_owned();
        let report = doctor(&restored_cfg).await?;
        if report.get("healthy").and_then(|v| v.as_bool()) != Some(true) {
            return Err(AppError::value("Restored index failed integrity checks"));
        }
        Ok(json!({
            "restored": true,
            "data_dir": target.to_string_lossy(),
            "chunks": report.get("chunks").cloned().unwrap_or(json!(0)),
            "embedding_requests": 0,
        }))
    }
    .await;

    if res.is_err() {
        let _ = fs::remove_dir_all(&target);
    }
    res
}

fn resolve_path(p: &str) -> PathBuf {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        fs::canonicalize(&pb).unwrap_or(pb)
    } else {
        let joined = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(pb);
        fs::canonicalize(&joined).unwrap_or(joined)
    }
}

/// Extract a vector column (`FixedSizeList<Float32>`) from a RecordBatch row.
pub fn extract_vector_from_batch(batch: &RecordBatch, col_name: &str, row_idx: usize) -> Option<Vec<f32>> {
    let col = batch.column_by_name(col_name)?;
    let fsl = col.as_any().downcast_ref::<FixedSizeListArray>()?;
    let val = fsl.value(row_idx);
    let floats = val.as_any().downcast_ref::<Float32Array>()?;
    Some(floats.values().to_vec())
}
