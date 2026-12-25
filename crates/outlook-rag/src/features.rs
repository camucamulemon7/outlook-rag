//! Failure recovery, durable scan progress, cached mail/thread reads, and index status.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, params_from_iter};
use serde_json::{Map, Value, json};

use crate::coverage::{self, TargetFolderRef};
use crate::database;
use crate::embeddings::{self, RequestBudget};
use crate::error::{AppError, Result};
use crate::indexing;
use crate::mail_metadata;
use crate::outlook::OutlookBackend;
use crate::paths;
use crate::pyjson;
use crate::readiness;
use crate::settings::{self, Config, FolderSelection};
use crate::storage;
use crate::threads;

/// Resolve a cached index and its saved dimensions locally without calling the embedding API.
pub fn local_config(config_override: Option<&Path>) -> Result<Config> {
    let raw = settings::load_config_raw(config_override)?;
    local_config_from(&raw)
}

pub fn local_config_from(cfg: &Config) -> Result<Config> {
    if cfg.dimensions.is_some() {
        return Ok(cfg.clone());
    }

    let candidates: Vec<PathBuf> = if cfg.automatic_data_dir {
        let mut out = Vec::new();
        for root_str in &cfg.index_roots {
            let root = Path::new(root_str);
            if let Ok(entries) = fs::read_dir(root) {
                let mut sub: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir() && (p.join("metadata.sqlite").is_file() || p.join("jobs").is_dir())
                    })
                    .collect();
                sub.sort_by(|a, b| {
                    let a_name = a.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let b_name = b.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let a_hex = is_hex12(a_name);
                    let b_hex = is_hex12(b_name);
                    a_hex.cmp(&b_hex).then_with(|| a_name.cmp(b_name))
                });
                out.extend(sub);
            }
        }
        out
    } else {
        vec![PathBuf::from(&cfg.data_dir)]
    };

    let mut matches: Vec<Config> = Vec::new();
    let mut damaged: Vec<(PathBuf, String)> = Vec::new();
    let mut initializing = false;

    for folder in &candidates {
        let db_path = folder.join("metadata.sqlite");
        let mut saved_identities: Vec<Value> = Vec::new();
        if db_path.is_file() {
            let read_res = (|| -> Result<Option<Value>> {
                let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
                let sql = Connection::open_with_flags(&db_path, flags)?;
                sql.busy_timeout(Duration::from_secs(5))?;
                let has_state = sql
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE name='state' AND type='table'",
                        [],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                let row: Option<String> = if has_state {
                    sql.query_row(
                        "SELECT value FROM state WHERE key='embedding_identity'",
                        [],
                        |r| r.get(0),
                    )
                    .ok()
                } else {
                    None
                };
                if row.is_none() && !readiness::metadata_initialized(&sql)? {
                    return Ok(None);
                }
                match row {
                    Some(raw_id) => Ok(Some(serde_json::from_str(&raw_id)?)),
                    None => Ok(None),
                }
            })();
            match read_res {
                Ok(Some(v)) => saved_identities.push(v),
                Ok(None) => {
                    initializing = true;
                    continue;
                }
                Err(err) => {
                    if !cfg.automatic_data_dir {
                        return Err(AppError::value(format!(
                            "Cannot read cached index settings ({}); repair the selected data directory.",
                            err.error_type()
                        )));
                    }
                    damaged.push((folder.clone(), err.error_type().to_string()));
                    continue;
                }
            }
        } else if let Ok(entries) = fs::read_dir(folder.join("jobs")) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".config.json"))
                {
                    let snap_res = (|| -> Result<Value> {
                        let raw = fs::read_to_string(&p)?;
                        let val: Value = serde_json::from_str(&raw)?;
                        let map = val
                            .as_object()
                            .ok_or_else(|| AppError::value("Invalid job snapshot"))?;
                        if !map.get("model").is_some_and(|v| v.is_string()) {
                            return Err(AppError::value("Invalid job snapshot"));
                        }
                        let snap_cfg = settings::config_from_map(map, &p, true)?;
                        let id_str = snap_cfg.index_identity()?;
                        Ok(serde_json::from_str(&id_str)?)
                    })();
                    match snap_res {
                        Ok(v) => saved_identities.push(v),
                        Err(err) => {
                            if !cfg.automatic_data_dir {
                                return Err(AppError::value(format!(
                                    "Cannot read cached index settings ({}); repair the selected data directory.",
                                    err.error_type()
                                )));
                            }
                            damaged.push((folder.clone(), err.error_type().to_string()));
                        }
                    }
                }
            }
        }

        for identity in saved_identities {
            let Some(obj) = identity.as_object() else {
                if !cfg.automatic_data_dir {
                    return Err(AppError::value(
                        "Cannot read cached index settings (ValueError); repair the selected data directory.",
                    ));
                }
                damaged.push((folder.clone(), "ValueError".into()));
                continue;
            };
            if obj.get("model").and_then(|v| v.as_str()) != Some(cfg.model.as_str()) {
                continue;
            }
            let Some(dims) = obj.get("dimensions").and_then(|v| v.as_u64()) else {
                continue;
            };
            if !(1..=65536).contains(&dims) {
                continue;
            }
            let mut candidate = cfg.clone();
            candidate.dimensions = Some(dims as usize);
            candidate.data_dir = folder.to_string_lossy().into_owned();
            candidate.apply_qwen_defaults();
            if let Ok(cand_id_str) = candidate.index_identity()
                && let Ok(cand_val) = serde_json::from_str::<Value>(&cand_id_str)
                && cand_val == identity
            {
                matches.push(candidate);
            }
        }
    }

    let unique_ids: HashSet<String> = matches
        .iter()
        .filter_map(|c| c.index_identity().ok())
        .collect();
    if unique_ids.len() > 1 {
        return Err(AppError::value(
            "Multiple cached indexes match; set OUTLOOK_RAG_DIMENSIONS or OUTLOOK_RAG_DATA_DIR to select one.",
        ));
    }
    if !matches.is_empty() {
        if cfg.automatic_data_dir {
            let root = Path::new(&cfg.data_dir)
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let prefix = Path::new(&cfg.data_dir)
                .file_name()
                .and_then(|s| s.to_str())
                .map(|n| {
                    let parts: Vec<&str> = n.rsplitn(3, '-').collect();
                    if parts.len() == 3 { parts[2] } else { n }
                })
                .unwrap_or("")
                .to_string();
            matches.sort_by_key(|cand| {
                let id_str = cand.index_identity().unwrap_or_default();
                let digest = &pyjson::sha256_hex(&id_str)[..12];
                let vdims = cand.vector_dimensions().unwrap_or(0);
                let folder = Path::new(&cand.data_dir);
                let named = root.join(format!("{prefix}-{vdims}d-{digest}"));
                let by_digest = root.join(digest);
                if folder == named {
                    0u8
                } else if folder == by_digest {
                    1u8
                } else if folder.file_name().and_then(|s| s.to_str()) == Some(digest) {
                    2u8
                } else {
                    3u8
                }
            });
        }
        return Ok(matches.remove(0));
    }

    if !cfg.automatic_data_dir
        && Path::new(&cfg.data_dir).join("metadata.sqlite").is_file()
        && !initializing
    {
        return Err(AppError::value(
            "Cached index settings do not match the configured model or chunk settings.",
        ));
    }
    if !damaged.is_empty() {
        return Err(AppError::value(
            "No usable cached index matches; unreadable candidates were found. Repair the index or select a valid OUTLOOK_RAG_DATA_DIR.",
        ));
    }
    Ok(cfg.clone())
}

fn is_hex12(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Open `metadata.sqlite` read-only if it exists and is initialized with a matching identity.
pub fn open_stored_sql(cfg: &Config) -> Result<Option<Connection>> {
    let path = Path::new(&cfg.data_dir).join("metadata.sqlite");
    if !path.is_file() {
        return Ok(None);
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let sql = Connection::open_with_flags(&path, flags)?;
    sql.busy_timeout(Duration::from_secs(5))?;
    if !readiness::metadata_initialized(&sql)? {
        return Ok(None);
    }
    let saved_raw: Option<String> = sql
        .query_row(
            "SELECT value FROM state WHERE key='embedding_identity'",
            [],
            |r| r.get(0),
        )
        .ok();
    let saved_val: Option<Value> = match saved_raw {
        Some(raw) => Some(serde_json::from_str(&raw).map_err(|_| {
            AppError::value(
                "Cannot read cached index settings (ValueError); repair the selected data directory.",
            )
        })?),
        None => None,
    };
    let expected_val: Value = serde_json::from_str(&cfg.index_identity()?)?;
    if saved_val.as_ref() != Some(&expected_val) {
        return Err(AppError::value(
            "Cached index settings do not match; select the matching model, dimensions and chunk settings.",
        ));
    }
    Ok(Some(sql))
}

pub fn failures(cfg: &Config, limit: usize, offset: usize, folder: Option<&str>) -> Result<Value> {
    if !(1..=200).contains(&limit) || offset > 100_000 {
        return Err(AppError::value("limit must be 1..200 and offset 0..100000"));
    }
    let Some(sql) = open_stored_sql(cfg)? else {
        return Ok(json!({
            "items": [],
            "count": 0,
            "total": 0,
            "offset": offset,
            "next_offset": Value::Null,
        }));
    };

    let (where_sql, base_params): (&str, Vec<rusqlite::types::Value>) = match folder {
        Some(f) => ("WHERE f.folder=?", vec![rusqlite::types::Value::Text(f.to_string())]),
        None => ("", Vec::new()),
    };
    let total: usize = sql.query_row(
        &format!("SELECT count(*) FROM sync_failures f {where_sql}"),
        params_from_iter(base_params.iter()),
        |r| r.get::<_, i64>(0),
    )? as usize;

    let detailed = sql
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name='sync_failure_details' AND type='table'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    let details_join = if detailed {
        "LEFT JOIN sync_failure_details d ON d.mail_id=f.mail_id AND d.last_failed=f.last_failed"
    } else {
        ""
    };
    let details_col = if detailed {
        "d.error_detail"
    } else {
        "NULL AS error_detail"
    };

    let mut q_params = base_params;
    q_params.push(rusqlite::types::Value::Integer(limit as i64));
    q_params.push(rusqlite::types::Value::Integer(offset as i64));

    let q = format!(
        "SELECT f.mail_id, f.entry_id, f.store_id, f.folder, f.modified, f.attempts,
         f.error_type, f.next_retry, f.last_failed, e.subject, {details_col}
         FROM sync_failures f LEFT JOIN emails e ON e.id=f.mail_id {details_join}
         {where_sql} ORDER BY f.last_failed DESC, f.mail_id LIMIT ? OFFSET ?"
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let mut stmt = sql.prepare(&q)?;
    let mut rows = stmt.query(params_from_iter(q_params.iter()))?;
    let mut items = Vec::new();
    while let Some(r) = rows.next()? {
        let next_retry: f64 = r.get::<_, Option<f64>>(7)?.unwrap_or(0.0);
        let last_failed: f64 = r.get::<_, Option<f64>>(8)?.unwrap_or(0.0);
        let detail = r
            .get::<_, Option<String>>(10)?
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "No detailed cause recorded; retry to refresh the cause.".into());
        items.push(json!({
            "mail_id": r.get::<_, String>(0)?,
            "entry_id": r.get::<_, Option<String>>(1)?,
            "store_id": r.get::<_, Option<String>>(2)?,
            "folder": r.get::<_, Option<String>>(3)?,
            "modified": r.get::<_, Option<String>>(4)?,
            "attempts": r.get::<_, i64>(5)?,
            "error_type": r.get::<_, Option<String>>(6)?,
            "next_retry": epoch_to_rfc3339(next_retry),
            "last_failed": epoch_to_rfc3339(last_failed),
            "subject": r.get::<_, Option<String>>(9)?,
            "error_detail": detail,
            "retry_due": next_retry <= now,
        }));
    }

    let count = items.len();
    let next_offset = if offset + count < total {
        Some(offset + count)
    } else {
        None
    };

    Ok(json!({
        "items": items,
        "count": count,
        "total": total,
        "offset": offset,
        "next_offset": next_offset,
    }))
}

fn epoch_to_rfc3339(ts: f64) -> String {
    let secs = ts.trunc() as i64;
    let nanos = ((ts.fract().abs()) * 1e9) as u32;
    DateTime::<Utc>::from_timestamp(secs, nanos)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_default()
}

pub async fn retry_failed(
    cfg: &Config,
    outlook_backend: &dyn OutlookBackend,
    mail_ids: &[String],
    max_seconds: f64,
) -> Result<Value> {
    if mail_ids.is_empty()
        || mail_ids.len() > 100
        || mail_ids.iter().any(|id| !pyjson::is_sha256_hex(id))
    {
        return Err(AppError::value(
            "Provide 1..100 SHA256 mail IDs from list_sync_failures.",
        ));
    }
    if !max_seconds.is_finite() || !(1.0..=3600.0).contains(&max_seconds) {
        return Err(AppError::value("max_seconds must be 1..3600"));
    }

    let mut seen = HashSet::new();
    let requested: Vec<String> = mail_ids
        .iter()
        .filter(|id| seen.insert((*id).clone()))
        .cloned()
        .collect();

    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(max_seconds);
    let cancel_fn: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(|| false);
    let budget = RequestBudget::with_deadline(deadline, cancel_fn.clone());

    let _mlock = match database::mutation_lock(cfg) {
        Ok(g) => g,
        Err(AppError::Busy) => {
            return Ok(json!({
                "state": "busy",
                "items": [],
                "pending_mail_ids": requested,
                "note": "Another sync owns this index; no retry state was changed.",
            }));
        }
        Err(e) => return Err(e),
    };

    let (sql, table) = database::open_store(cfg).await?;
    let placeholders = vec!["?"; requested.len()].join(",");
    let q = format!(
        "SELECT mail_id, entry_id, store_id, coalesce(folder,''), coalesce(modified,'')
         FROM sync_failures WHERE mail_id IN ({placeholders})"
    );
    let mut rows_map: HashMap<String, (String, String, String, String)> = HashMap::new();
    {
        let mut stmt = sql.prepare(&q)?;
        let mut rows = stmt.query(params_from_iter(requested.iter()))?;
        while let Some(r) = rows.next()? {
            rows_map.insert(r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
        }
    }

    let missing: Vec<String> = requested
        .iter()
        .filter(|id| !rows_map.contains_key(*id))
        .cloned()
        .collect();
    let selected: Vec<String> = requested
        .iter()
        .filter(|id| rows_map.contains_key(*id))
        .cloned()
        .collect();

    let http = embeddings::build_http_client()?;
    let mut results: Vec<Value> = Vec::new();
    let mut pending: Vec<String> = Vec::new();

    for (pos, mid) in selected.iter().enumerate() {
        if Instant::now() >= deadline {
            pending = selected[pos..].to_vec();
            break;
        }
        let (entry_id, store_id, folder, old_mod) = &rows_map[mid];
        let mail = match outlook_backend.read_mail_fresh_dates(
            entry_id,
            store_id,
            folder,
            cfg.index_attachments,
            deadline,
            cancel_fn.as_ref(),
        ) {
            Ok(m) => m,
            Err(err) => {
                indexing::record_sync_failure(&sql, entry_id, old_mod, store_id, Some(folder), &err)?;
                results.push(json!({
                    "mail_id": mid,
                    "state": "failed",
                    "error_type": err.error_type(),
                    "error_detail": err.failure_reason(),
                }));
                continue;
            }
        };

        match indexing::upsert_mails(
            std::slice::from_ref(&mail),
            &sql,
            &table,
            cfg,
            Some(&http),
            Some(&budget),
        )
        .await
        {
            Ok(_) => {
                sql.execute(
                    "DELETE FROM sync_failures WHERE mail_id IN (?,?)",
                    rusqlite::params![mid, &mail.id],
                )?;
                results.push(json!({
                    "mail_id": mid,
                    "indexed_mail_id": mail.id,
                    "state": "recovered",
                }));
            }
            Err(err) => {
                indexing::record_sync_failure(
                    &sql,
                    &mail.entry_id,
                    &mail.modified,
                    store_id,
                    Some(folder),
                    &err,
                )?;
                results.push(json!({
                    "mail_id": mid,
                    "state": "failed",
                    "error_type": err.error_type(),
                    "error_detail": err.failure_reason(),
                }));
                if !err.is_permanent_mail_error() {
                    pending = selected[pos + 1..].to_vec();
                    break;
                }
            }
        }
    }

    let recovered = results
        .iter()
        .filter(|r| r.get("state").and_then(|v| v.as_str()) == Some("recovered"))
        .count();
    let failed = results
        .iter()
        .filter(|r| r.get("state").and_then(|v| v.as_str()) == Some("failed"))
        .count();
    let state = if !pending.is_empty() {
        "incomplete"
    } else if failed > 0 {
        "completed_with_errors"
    } else {
        "completed"
    };

    Ok(json!({
        "state": state,
        "items": results,
        "recovered": recovered,
        "failed": failed,
        "pending_mail_ids": pending,
        "not_found_mail_ids": missing,
        "elapsed_ms": started.elapsed().as_millis() as u64,
    }))
}

pub fn folder_progress(sql: &Connection, cfg: &Config) -> Result<Vec<Value>> {
    let mut counts: HashMap<String, u64> = HashMap::new();
    {
        let mut stmt = sql.prepare("SELECT folder, count(*) FROM emails GROUP BY folder")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            counts.insert(r.get(0)?, r.get::<_, i64>(1)?.max(0) as u64);
        }
    }
    let mut failed: HashMap<String, u64> = HashMap::new();
    {
        let mut stmt = sql.prepare("SELECT folder, count(*) FROM sync_failures GROUP BY folder")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            if let Ok(Some(f)) = r.get::<_, Option<String>>(0) {
                failed.insert(f, r.get::<_, i64>(1)?.max(0) as u64);
            }
        }
    }

    let mut latest: HashMap<String, Map<String, Value>> = HashMap::new();
    {
        let mut stmt = sql.prepare("SELECT value FROM state WHERE key LIKE 'sync:%'")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let Ok(raw) = r.get::<_, String>(0) else {
                continue;
            };
            let Ok(Value::Object(val)) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let Some(name) = val
                .get("folder")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            if let Some(target_days) = cfg.progress_since_days {
                let cp_days = val.get("since_days").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                if cp_days != target_days {
                    continue;
                }
            }
            let ts = val
                .get("progress_updated_at")
                .or_else(|| val.get("last_run"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let prev_ts = latest
                .get(name)
                .and_then(|p| p.get("progress_updated_at").or_else(|| p.get("last_run")))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if ts >= prev_ts {
                latest.insert(name.to_string(), val);
            }
        }
    }

    let inv: Map<String, Value> = sql
        .query_row(
            "SELECT value FROM state WHERE key='folder_inventory'",
            [],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let mut totals: HashMap<String, Option<u64>> = HashMap::new();
    let inv_days = inv.get("since_days").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    if cfg.progress_since_days.is_none_or(|d| d == inv_days)
        && let Some(f_arr) = inv.get("folders").and_then(|v| v.as_array())
    {
        for f in f_arr {
            if let Some(name) = f.get("folder").and_then(|v| v.as_str()) {
                let est = f.get("source_items_estimate").and_then(|v| v.as_u64());
                totals.insert(name.to_string(), est);
            }
        }
    }
    for (k, &v) in &cfg.progress_totals {
        totals.insert(k.clone(), v);
    }

    let mut names: BTreeSet<String> = BTreeSet::new();
    names.extend(counts.keys().cloned());
    names.extend(failed.keys().cloned());
    names.extend(latest.keys().cloned());
    names.extend(totals.keys().cloned());
    if let FolderSelection::List(ref explicit) = cfg.folders {
        names = explicit.iter().cloned().collect();
    }

    let mut output = Vec::with_capacity(names.len());
    for name in names {
        let val = latest.get(&name);
        let complete = val
            .and_then(|v| v.get("complete"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let known = val
            .and_then(|v| v.get("progress_known"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let processed: Option<u64> = if known {
            Some(
                val.and_then(|v| v.get("processed_rows"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            )
        } else {
            None
        };
        let mut total: Option<u64> = if let Some(v) = val {
            v.get("source_items_estimate").and_then(|x| x.as_u64())
        } else {
            totals.get(&name).copied().flatten()
        };
        if total.is_none()
            && let Some(&override_total) = cfg.progress_totals.get(&name)
        {
            total = override_total;
        }
        let seconds = val
            .and_then(|v| v.get("processing_seconds"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let rate: Option<f64> = match processed {
            Some(p) if seconds > 0.0 && seconds.is_finite() => Some(p as f64 / seconds),
            _ => None,
        };
        let remaining: Option<u64> = if complete {
            Some(0)
        } else if let (Some(t), Some(p)) = (total, processed) {
            Some(t.saturating_sub(p))
        } else if val.is_none() {
            total
        } else {
            None
        };
        let eta: Option<f64> = if complete {
            Some(0.0)
        } else if let (Some(rem), Some(r)) = (remaining, rate)
            && r > 0.0
        {
            Some(rem as f64 / r)
        } else {
            None
        };
        let percent: Option<f64> = if complete {
            Some(100.0)
        } else if let (Some(p), Some(t)) = (processed, total)
            && t > 0
        {
            Some((100.0 * p as f64 / t as f64).min(100.0))
        } else {
            None
        };

        let state_str = if complete {
            "scan_complete"
        } else if val.is_some() {
            "scanning"
        } else {
            "not_started"
        };

        let since_days_val = val
            .and_then(|v| v.get("since_days"))
            .cloned()
            .or_else(|| inv.get("since_days").cloned())
            .unwrap_or(Value::Null);
        let updated_at = val
            .and_then(|v| v.get("progress_updated_at").or_else(|| v.get("last_run")))
            .cloned()
            .unwrap_or(Value::Null);

        output.push(json!({
            "folder": name,
            "since_days": since_days_val,
            "state": state_str,
            "indexed_emails": counts.get(&name).copied().unwrap_or(0),
            "failed_emails": failed.get(&name).copied().unwrap_or(0),
            "source_items_estimate": total,
            "processed_items": processed,
            "remaining_items_estimate": remaining,
            "scan_progress_percent": percent.map(|p| (p * 100.0).round() / 100.0),
            "items_per_second": rate.map(|r| (r * 1000.0).round() / 1000.0),
            "processing_seconds": seconds,
            "eta_seconds_estimate": eta.map(|e| (e * 10.0).round() / 10.0),
            "updated_at": updated_at,
            "estimate_basis": "Committed metadata rows; source Items.Count may include non-mail. Completion means scan complete, not all failures recovered.",
        }));
    }
    Ok(output)
}

pub fn progress(cfg: &Config) -> Result<Value> {
    let folders = match open_stored_sql(cfg)? {
        Some(sql) => folder_progress(&sql, cfg)?,
        None => Vec::new(),
    };
    Ok(json!({
        "folders": folders,
        "source": "saved_sync_checkpoints",
        "live_outlook_access": false,
    }))
}

pub fn thread(
    cfg: &Config,
    mail_id: &str,
    before: usize,
    after: usize,
    max_body_chars: usize,
) -> Result<Value> {
    if !pyjson::is_sha256_hex(mail_id) {
        return Err(AppError::value("Invalid mail_id"));
    }
    if before > 50 || after > 50 || max_body_chars > 10_000 {
        return Err(AppError::value(
            "before/after must be 0..50 and max_body_chars 0..10000",
        ));
    }
    let Some(sql) = open_stored_sql(cfg)? else {
        return Err(AppError::value("Indexed mail not found."));
    };

    let instant = "coalesce(julianday(received),0)";
    let columns = format!(
        "id,entry_id,store_id,folder,subject,sender,recipients,received,modified,conversation_id,substr(coalesce(body,''),1,?) AS body,length(coalesce(body,'')) AS body_length,{instant} AS instant"
    );

    #[derive(Clone)]
    struct RowData {
        id: String,
        entry_id: String,
        store_id: String,
        folder: String,
        subject: String,
        sender: String,
        recipients: String,
        received: String,
        modified: String,
        conversation_id: String,
        body: String,
        body_length: usize,
        instant: f64,
    }

    let read_rows = |q: &str, p: &[rusqlite::types::Value]| -> Result<Vec<RowData>> {
        let mut stmt = sql.prepare(q)?;
        let mut rows = stmt.query(params_from_iter(p.iter()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(RowData {
                id: r.get(0)?,
                entry_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                store_id: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                folder: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                subject: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                sender: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                recipients: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                received: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                modified: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
                conversation_id: r.get::<_, Option<String>>(9)?.unwrap_or_default(),
                body: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
                body_length: r.get::<_, Option<i64>>(11)?.unwrap_or(0).max(0) as usize,
                instant: r.get::<_, Option<f64>>(12)?.unwrap_or(0.0),
            });
        }
        Ok(out)
    };

    let anchor_rows = read_rows(
        &format!("SELECT {columns} FROM emails WHERE id=?"),
        &[
            rusqlite::types::Value::Integer(max_body_chars as i64),
            rusqlite::types::Value::Text(mail_id.to_string()),
        ],
    )?;
    let Some(anchor) = anchor_rows.into_iter().next() else {
        return Err(AppError::value("Indexed mail not found."));
    };

    let (previous, following, previous_total, following_total) = if !anchor.conversation_id.is_empty()
    {
        let base = vec![
            rusqlite::types::Value::Text(anchor.store_id.clone()),
            rusqlite::types::Value::Text(anchor.conversation_id.clone()),
            rusqlite::types::Value::Real(anchor.instant),
            rusqlite::types::Value::Text(mail_id.to_string()),
        ];
        let prev_where = format!("store_id=? AND conversation_id=? AND ({instant},id)<(?,?)");
        let next_where = format!("store_id=? AND conversation_id=? AND ({instant},id)>(?,?)");

        let mut p_args = vec![rusqlite::types::Value::Integer(max_body_chars as i64)];
        p_args.extend_from_slice(&base);
        p_args.push(rusqlite::types::Value::Integer(before as i64));
        let prev = read_rows(
            &format!("SELECT {columns} FROM emails WHERE {prev_where} ORDER BY {instant} DESC,id DESC LIMIT ?"),
            &p_args,
        )?;

        let mut n_args = vec![rusqlite::types::Value::Integer(max_body_chars as i64)];
        n_args.extend_from_slice(&base);
        n_args.push(rusqlite::types::Value::Integer(after as i64));
        let next = read_rows(
            &format!("SELECT {columns} FROM emails WHERE {next_where} ORDER BY {instant},id LIMIT ?"),
            &n_args,
        )?;

        let prev_total: usize = sql.query_row(
            &format!("SELECT count(*) FROM emails WHERE {prev_where}"),
            params_from_iter(base.iter()),
            |r| r.get::<_, i64>(0),
        )? as usize;
        let next_total: usize = sql.query_row(
            &format!("SELECT count(*) FROM emails WHERE {next_where}"),
            params_from_iter(base.iter()),
            |r| r.get::<_, i64>(0),
        )? as usize;
        (prev, next, prev_total, next_total)
    } else {
        (Vec::new(), Vec::new(), 0, 0)
    };

    let focus_budget = max_body_chars.min(anchor.body_length);
    let mut budget = 60_000usize.saturating_sub(focus_budget);
    let mut combined: Vec<RowData> = Vec::with_capacity(previous.len() + 1 + following.len());
    combined.extend(previous.iter().rev().cloned());
    combined.push(anchor.clone());
    combined.extend(following.iter().cloned());

    let mut items = Vec::with_capacity(combined.len());
    for row in combined {
        let is_focus = row.id == mail_id;
        let keep = if is_focus {
            focus_budget
        } else {
            max_body_chars.min(budget)
        };
        let body_kept = pyjson::truncate_chars(&row.body, keep).to_string();
        let body_truncated = row.body_length > keep;
        if !is_focus {
            budget = budget.saturating_sub(pyjson::char_len(&body_kept));
        }
        let pos = if is_focus {
            "focus"
        } else if (row.instant < anchor.instant)
            || ((row.instant - anchor.instant).abs() < 1e-12 && row.id.as_str() < mail_id)
        {
            "previous"
        } else {
            "next"
        };
        items.push(json!({
            "mail_id": row.id,
            "entry_id": row.entry_id,
            "store_id": row.store_id,
            "folder": row.folder,
            "subject": row.subject,
            "sender": row.sender,
            "recipients": row.recipients,
            "received": row.received,
            "modified": row.modified,
            "conversation_id": row.conversation_id,
            "body": body_kept,
            "body_truncated": body_truncated,
            "position": pos,
        }));
    }

    Ok(json!({
        "mail_id": mail_id,
        "conversation_id": anchor.conversation_id,
        "store_id": anchor.store_id,
        "items": items,
        "count": items.len(),
        "thread_mail_count": previous_total + 1 + following_total,
        "source": "local_index",
        "missing_conversation_id": anchor.conversation_id.is_empty(),
        "total_body_limit": 60000,
        "has_more_previous": previous_total > previous.len(),
        "has_more_next": following_total > following.len(),
    }))
}

pub fn sources(cfg: &Config, outlook_backend: &dyn OutlookBackend) -> Result<Value> {
    let disc = outlook_backend.discover_sources(cfg)?;
    let mut report = disc
        .report_json
        .as_object()
        .cloned()
        .unwrap_or_default();
    let target_refs: Vec<TargetFolderRef> = disc
        .targets
        .iter()
        .map(|f| TargetFolderRef {
            path: f.path.clone(),
            store_id: f.store_id.clone(),
            entry_id: f.entry_id.clone(),
        })
        .collect();
    let sql_opt = open_stored_sql(cfg)?;
    coverage::live_coverage(&mut report, &target_refs, sql_opt.as_ref(), cfg);
    Ok(Value::Object(report))
}

pub async fn status(cfg_in: &Config) -> Result<Value> {
    let cfg = local_config_from(cfg_in)?;
    let initial = readiness::inspect(&cfg)?;
    if initial.get("state").and_then(|v| v.as_str()) != Some("ready") {
        let sql_opt = open_stored_sql(&cfg)?;
        let mut m = initial.as_object().cloned().unwrap_or_default();
        m.insert("model".into(), json!(cfg.model));
        m.insert("dimensions".into(), json!(cfg.dimensions));
        m.insert(
            "search_coverage".into(),
            coverage::index_coverage(sql_opt.as_ref(), &cfg),
        );
        m.insert("folder_progress".into(), json!([]));
        m.insert("folders".into(), json!([]));
        return Ok(Value::Object(m));
    }

    let (sql, table) = storage::open_index(&cfg, false).await?;
    let snap = database::begin_indexed_snapshot(&sql, &table, &cfg).await?;

    let mut all_folders_cfg = cfg.clone();
    all_folders_cfg.folders = FolderSelection::Auto("auto".into());
    let fp = folder_progress(&sql, &all_folders_cfg)?;
    let sc = coverage::index_coverage(Some(&sql), &cfg);

    let emails: i64 = sql.query_row("SELECT count(*) FROM emails", [], |r| r.get(0))?;
    let chunks: i64 = sql.query_row("SELECT count(*) FROM chunks", [], |r| r.get(0))?;
    let cached_embeddings: i64 =
        sql.query_row("SELECT count(*) FROM embedding_cache", [], |r| r.get(0))?;
    let cached_queries: i64 =
        sql.query_row("SELECT count(*) FROM query_cache", [], |r| r.get(0))?;
    let failed_emails: i64 =
        sql.query_row("SELECT count(*) FROM sync_failures", [], |r| r.get(0))?;

    let vec_rows = snap.table.count_rows(None).await?;
    let vec_indices: Vec<String> = snap
        .table
        .list_indices()
        .await?
        .into_iter()
        .map(|idx| format!("{idx:?}"))
        .collect();
    let vec_cov = storage::vector_status(&snap.table).await?;
    let vec_meta_ready = storage::metadata_ready(&sql, &snap.table).await?;
    let th_status = threads::status(&sql);

    let mut folders_summary = Vec::new();
    {
        let mut stmt = sql.prepare(
            "SELECT folder, count(*) AS emails, max(indexed_at) AS last_indexed FROM emails GROUP BY folder",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            folders_summary.push(json!({
                "folder": r.get::<_, String>(0)?,
                "emails": r.get::<_, i64>(1)?,
                "last_indexed": r.get::<_, Option<String>>(2)?,
            }));
        }
    }

    let mut sync_windows = Vec::new();
    {
        let mut stmt = sql.prepare("SELECT value FROM state WHERE key LIKE 'sync:%'")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let Ok(raw) = r.get::<_, String>(0) else {
                continue;
            };
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                let keep = match &cfg.folders {
                    FolderSelection::Auto(_) => true,
                    FolderSelection::List(list) => val
                        .get("folder")
                        .and_then(|v| v.as_str())
                        .is_some_and(|f| list.iter().any(|x| x == f)),
                };
                if keep {
                    sync_windows.push(val);
                }
            }
        }
    }

    let needs_rescan = sql
        .query_row(
            "SELECT value FROM state WHERE key='outlook_dates_need_rescan' AND value='1'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false)
        || sql
            .query_row(
                "SELECT 1 FROM state WHERE key='outlook_date_schema'",
                [],
                |_| Ok(true),
            )
            .is_err();

    Ok(json!({
        "state": "ready",
        "folder_progress": fp,
        "search_coverage": sc,
        "model": cfg.model,
        "dimensions": cfg.dimensions,
        "storage_dimensions": cfg.vector_dimensions()?,
        "text_cleaning_version": cfg.text_cleaning_version,
        "index_attachments": cfg.index_attachments,
        "emails": emails,
        "chunks": chunks,
        "cached_embeddings": cached_embeddings,
        "cached_queries": cached_queries,
        "failed_emails": failed_emails,
        "sync_max_seconds": cfg.sync_max_seconds,
        "sync_max_scanned": cfg.sync_max_scanned,
        "embedding_request_dimensions": cfg.embedding_request_dimensions,
        "api_dimension_reduction": embeddings::api_dimension_status(&cfg),
        "embedding_batch_size": cfg.embedding_batch_size,
        "embedding_concurrent_requests": cfg.embedding_concurrent_requests,
        "sync_batch_emails": cfg.sync_batch_emails,
        "sync_prefetch_emails": cfg.sync_prefetch_emails,
        "vector_rows": vec_rows,
        "vector_indexes": vec_indices,
        "vector_coverage": vec_cov,
        "vector_metadata_filters": vec_meta_ready,
        "thread_index": th_status,
        "folders": folders_summary,
        "sync_windows": sync_windows,
        "date_validation": if needs_rescan { "rescan_required" } else { "source_timezone_normalized" },
        "data_dir": cfg.data_dir,
        "warnings": paths::warnings(&cfg),
    }))
}

pub fn get_mail(cfg: &Config, mail_id: &str, max_body_chars: usize) -> Result<Value> {
    if max_body_chars > 100_000 {
        return Err(AppError::value("max_body_chars must be 0..100000"));
    }
    let Some(sql) = open_stored_sql(cfg)? else {
        return Err(AppError::value("Indexed mail not found."));
    };

    let row = sql
        .query_row(
            "SELECT id, entry_id, store_id, folder, subject, sender, recipients, received, modified, body, conversation_id, indexed_at FROM emails WHERE id=?",
            [mail_id],
            |r| {
                let mut m = Map::new();
                m.insert("id".into(), json!(r.get::<_, String>(0)?));
                m.insert("entry_id".into(), json!(r.get::<_, Option<String>>(1)?.unwrap_or_default()));
                m.insert("store_id".into(), json!(r.get::<_, Option<String>>(2)?.unwrap_or_default()));
                m.insert("folder".into(), json!(r.get::<_, Option<String>>(3)?.unwrap_or_default()));
                m.insert("subject".into(), json!(r.get::<_, Option<String>>(4)?.unwrap_or_default()));
                m.insert("sender".into(), json!(r.get::<_, Option<String>>(5)?.unwrap_or_default()));
                m.insert("recipients".into(), json!(r.get::<_, Option<String>>(6)?.unwrap_or_default()));
                m.insert("received".into(), json!(r.get::<_, Option<String>>(7)?.unwrap_or_default()));
                m.insert("modified".into(), json!(r.get::<_, Option<String>>(8)?.unwrap_or_default()));
                m.insert("body".into(), json!(r.get::<_, Option<String>>(9)?.unwrap_or_default()));
                m.insert("conversation_id".into(), json!(r.get::<_, Option<String>>(10)?.unwrap_or_default()));
                m.insert("indexed_at".into(), json!(r.get::<_, Option<String>>(11)?.unwrap_or_default()));
                Ok(m)
            },
        )
        .map_err(|_| AppError::value("Indexed mail not found."))?;

    let mut result = row;
    let extras = mail_metadata::lookup(&sql, &[mail_id.to_string()])?;
    if let Some(ext) = extras.get(mail_id) {
        for (k, v) in ext {
            result.insert(k.clone(), v.clone());
        }
    }
    let has_att_reports = sql
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name='attachment_reports'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if has_att_reports
        && let Ok(raw_report) = sql.query_row(
            "SELECT report FROM attachment_reports WHERE email_id=?",
            [mail_id],
            |r| r.get::<_, String>(0),
        )
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw_report)
    {
        result.insert("attachment_indexing".into(), parsed);
    }

    let full_body = result
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let truncated = pyjson::char_len(&full_body) > max_body_chars;
    result.insert("body_truncated".into(), json!(truncated));
    result.insert(
        "body".into(),
        json!(pyjson::truncate_chars(&full_body, max_body_chars)),
    );
    result.insert("source".into(), json!("local_index"));
    Ok(Value::Object(result))
}
