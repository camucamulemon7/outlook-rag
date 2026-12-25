//! Bounded Outlook synchronization with folder rotation, resumable checkpoints,
//! due-failure retry, folder rename tracking, metadata backfill, and reconcile deletion.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, FixedOffset, Local};
use serde_json::{Map, Value, json};

use crate::coverage::{self, TargetFolderRef};
use crate::database;
use crate::embeddings::{self, RequestBudget};
use crate::error::{AppError, Result};
use crate::indexing::{self, MailRecord};
use crate::mail_metadata;
use crate::outlook::{self, FolderDescriptor, MetadataRow, OutlookBackend};
use crate::paths;
use crate::pyjson;
use crate::settings::{Config, FolderSelection};
use crate::storage;

#[derive(Debug, Clone, Default)]
pub struct SyncOptions {
    pub folders: Option<Vec<String>>,
    pub max_emails: Option<usize>,
    pub since_days: Option<u32>,
    pub reconcile: bool,
    pub max_total_emails: Option<usize>,
    pub max_seconds: Option<f64>,
    pub max_scanned: Option<usize>,
}

pub async fn sync(
    cfg_in: &Config,
    opts: SyncOptions,
    outlook_backend: &dyn OutlookBackend,
    cancel_check: Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<Value> {
    let mut cfg = cfg_in.clone();
    let selection = match opts.folders {
        Some(ref list) => coverage::folder_selection_from_slice(list)?,
        None => cfg.folders.clone(),
    };
    let max_emails = opts.max_emails.unwrap_or(cfg.sync_max_emails);
    let max_total_emails = opts.max_total_emails.unwrap_or(cfg.sync_max_total_emails);
    let max_seconds = opts.max_seconds.unwrap_or(cfg.sync_max_seconds);
    let max_scanned = opts.max_scanned.unwrap_or(cfg.sync_max_scanned);
    let since_days = opts.since_days.unwrap_or(cfg.since_days);

    if !(1..=2000).contains(&max_emails) || !(1..=20000).contains(&max_total_emails) {
        return Err(AppError::value("Invalid email limits"));
    }
    if !max_seconds.is_finite()
        || !(1.0..=3600.0).contains(&max_seconds)
        || !(1..=100000).contains(&max_scanned)
    {
        return Err(AppError::value("Invalid time or scan limits"));
    }
    if since_days > 36500 {
        return Err(AppError::value(
            "since_days must be 0 (all time), 'all', or 1..36500",
        ));
    }

    paths::prepare(&mut cfg, outlook_backend)?;
    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(max_seconds);
    let budget = RequestBudget::with_deadline(deadline, cancel_check.clone());

    let mut reports: Vec<Value> = Vec::new();
    let mut pending_folders: Vec<String> = Vec::new();
    let mut discovery_errors: Vec<Value> = Vec::new();
    let mut folder_errors: Vec<Value> = Vec::new();
    let mut indexed_total = 0usize;
    let mut scanned_total = 0usize;
    let mut attempted_total = 0usize;
    let mut retried = 0usize;
    let mut failed_total = 0usize;
    let mut stop_reason: Option<String> = None;

    let _mlock = database::mutation_lock(&cfg)?;
    let http = embeddings::build_http_client()?;
    let (sql, table) = database::open_store(&cfg).await?;
    let alias_session = outlook_backend.session_key();

    let (discovery_json, mut targets): (Option<Value>, Vec<FolderDescriptor>) = match &selection {
        FolderSelection::Auto(_) => {
            let disc = outlook_backend.discover_sources(&cfg)?;
            if let Some(errs) = disc.report_json.get("errors").and_then(|v| v.as_array()) {
                discovery_errors = errs.clone();
            }
            (Some(disc.report_json), disc.targets)
        }
        FolderSelection::List(names) => {
            let mut resolved = Vec::with_capacity(names.len());
            for name in names {
                resolved.push(outlook_backend.resolve_folder(name)?);
            }
            (None, resolved)
        }
    };

    let target_folders: Vec<Value> = targets
        .iter()
        .map(|f| {
            json!({
                "folder": f.path,
                "folder_id": outlook::folder_identity(&f.store_id, &f.entry_id),
            })
        })
        .collect();

    let target_refs: Vec<TargetFolderRef> = targets
        .iter()
        .map(|f| TargetFolderRef {
            path: f.path.clone(),
            store_id: f.store_id.clone(),
            entry_id: f.entry_id.clone(),
        })
        .collect();
    let inv = coverage::inventory(discovery_json.as_ref(), &target_refs, &selection, since_days);
    sql.execute(
        "INSERT OR REPLACE INTO state VALUES ('folder_inventory', ?)",
        [serde_json::to_string(&inv)?],
    )?;

    // Fair folder rotation across bounded calls
    let rot_payload = json!([selection.to_json(), since_days, opts.reconcile]);
    let rotation_key = format!(
        "rotation:{}",
        pyjson::sha256_hex(&pyjson::dumps(&rot_payload, true, true))
    );
    if let Ok(saved_rot) = sql.query_row(
        "SELECT value FROM state WHERE key=?",
        [&rotation_key],
        |r| r.get::<_, String>(0),
    ) && let Some(pos) = targets
        .iter()
        .position(|f| format!("{}:{}", f.store_id, f.entry_id) == saved_rot)
    {
        targets.rotate_left(pos);
    }

    let allowed_folders: HashSet<String> = targets.iter().map(|f| f.path.clone()).collect();

    // 1. Retry bounded number of due failures before scanning
    if !allowed_folders.is_empty() && cfg.sync_retry_limit > 0 {
        let mut sorted_folders: Vec<String> = allowed_folders.iter().cloned().collect();
        sorted_folders.sort();
        let placeholders = vec!["?"; sorted_folders.len()].join(",");
        let q = format!(
            "SELECT mail_id, entry_id, store_id, folder, coalesce(modified,'')
             FROM sync_failures WHERE next_retry<=? AND folder IN ({placeholders})
             ORDER BY next_retry LIMIT ?"
        );
        let now_ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let mut params: Vec<rusqlite::types::Value> = vec![rusqlite::types::Value::Real(now_ts)];
        for f in &sorted_folders {
            params.push(rusqlite::types::Value::Text(f.clone()));
        }
        params.push(rusqlite::types::Value::Integer(cfg.sync_retry_limit as i64));

        let mut due: Vec<(String, String, String, String, String)> = Vec::new();
        {
            let mut stmt = sql.prepare(&q)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(params.iter()))?;
            while let Some(r) = rows.next()? {
                due.push((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?));
            }
        }

        for (old_mail_id, entry_id, store_id, folder_name, old_modified) in due {
            if cancel_check() {
                stop_reason = Some("cancelled".into());
                break;
            }
            if Instant::now() >= deadline || attempted_total >= max_total_emails {
                break;
            }
            attempted_total += 1;
            retried += 1;
            let mail = match outlook_backend.read_mail_fresh_dates(
                &entry_id,
                &store_id,
                &folder_name,
                cfg.index_attachments,
                deadline,
                cancel_check.as_ref(),
            ) {
                Ok(m) => m,
                Err(err) => {
                    indexing::record_sync_failure(
                        &sql,
                        &entry_id,
                        &old_modified,
                        &store_id,
                        Some(&folder_name),
                        &err,
                    )?;
                    failed_total += 1;
                    continue;
                }
            };
            match indexing::upsert_mails(
                std::slice::from_ref(&mail),
                &sql,
                &table,
                &cfg,
                Some(&http),
                Some(&budget),
            )
            .await
            {
                Ok(_) => {
                    sql.execute(
                        "DELETE FROM sync_failures WHERE mail_id IN (?,?)",
                        rusqlite::params![&mail.id, &old_mail_id],
                    )?;
                    indexed_total += 1;
                }
                Err(err) => {
                    if err.is_http_or_cancel() && !err.is_permanent_mail_error() {
                        stop_reason = Some(if matches!(err, AppError::Cancelled) {
                            "cancelled".into()
                        } else if Instant::now() >= deadline {
                            "time_limit".into()
                        } else {
                            "embedding_unavailable".into()
                        });
                        break;
                    }
                    if !err.is_permanent_mail_error() {
                        return Err(err);
                    }
                    indexing::record_sync_failure(
                        &sql,
                        &mail.entry_id,
                        &mail.modified,
                        &store_id,
                        Some(&folder_name),
                        &err,
                    )?;
                    failed_total += 1;
                }
            }
        }
    }

    // 2. Scan folders with resumable checkpoints
    for (target_pos, folder) in targets.iter().enumerate() {
        if cancel_check() {
            stop_reason = Some("cancelled".into());
        }
        if stop_reason.is_some()
            || attempted_total >= max_total_emails
            || scanned_total >= max_scanned
            || Instant::now() >= deadline
        {
            if stop_reason.is_none() {
                stop_reason = Some(if attempted_total >= max_total_emails {
                    "email_limit".into()
                } else if scanned_total >= max_scanned {
                    "scan_limit".into()
                } else {
                    "time_limit".into()
                });
            }
            pending_folders = targets[target_pos..]
                .iter()
                .map(|f| f.path.clone())
                .collect();
            break;
        }

        let store_id = &folder.store_id;
        let folder_name = &folder.path;
        let state_key = coverage::state_key(store_id, &folder.entry_id, since_days);
        let checkpoint: Map<String, Value> = sql
            .query_row("SELECT value FROM state WHERE key=?", [&state_key], |r| {
                r.get::<_, String>(0)
            })
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();

        // Handle renamed folder paths without losing checkpoints
        if let Some(old_name) = checkpoint.get("folder").and_then(|v| v.as_str())
            && old_name != folder_name
        {
            storage::update_folder(&sql, &table, folder_name, None, Some(store_id), Some(old_name))
                .await?;
            sql.execute(
                "UPDATE sync_failures SET folder=? WHERE store_id=? AND folder=?",
                rusqlite::params![folder_name, store_id, old_name],
            )?;
        }

        let cp_complete = checkpoint
            .get("complete")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let mut continuing = !cp_complete && checkpoint.contains_key("scan_mode");
        let mut mode = if continuing {
            checkpoint
                .get("scan_mode")
                .and_then(|v| v.as_str())
                .unwrap_or("backfill")
                .to_string()
        } else if opts.reconcile {
            "reconcile".to_string()
        } else if checkpoint.get("complete").and_then(|v| v.as_bool()) == Some(true) {
            "incremental".to_string()
        } else {
            "backfill".to_string()
        };
        if continuing && opts.reconcile != (mode == "reconcile") {
            continuing = false;
            mode = if opts.reconcile {
                "reconcile".to_string()
            } else {
                "backfill".to_string()
            };
        }

        let now_dt: DateTime<FixedOffset> = Local::now().into();
        let now_iso = now_dt.to_rfc3339();
        let scan_started = if continuing {
            checkpoint
                .get("scan_started")
                .and_then(|v| v.as_str())
                .unwrap_or(&now_iso)
                .to_string()
        } else if mode == "backfill" {
            checkpoint
                .get("backfill_started")
                .and_then(|v| v.as_str())
                .unwrap_or(&now_iso)
                .to_string()
        } else {
            now_iso.clone()
        };
        let scan_from: Option<String> = if continuing {
            checkpoint
                .get("scan_from")
                .and_then(|v| v.as_str())
                .map(String::from)
        } else if mode == "incremental" {
            checkpoint
                .get("watermark")
                .and_then(|v| v.as_str())
                .map(String::from)
        } else {
            None
        };
        let mut cursor: Option<String> =
            if continuing || (mode == "backfill" && !opts.reconcile) {
                checkpoint
                    .get("cursor_received")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            } else {
                None
            };
        let mut cursor_ids: HashSet<String> = if cursor.is_some() {
            checkpoint
                .get("cursor_ids")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            HashSet::new()
        };

        let cutoff = if since_days > 0 {
            Some(now_dt - chrono::Duration::days(i64::from(since_days)))
        } else {
            None
        };
        let mut filters: Vec<String> = Vec::new();
        if let Some(c) = cutoff {
            filters.push(format!("[ReceivedTime] >= '{}'", outlook::date_literal(c)?));
        }
        if mode == "incremental"
            && let Some(ref sf) = scan_from
            && let Ok(parsed) = DateTime::parse_from_rfc3339(sf)
        {
            let mod_dt = parsed - chrono::Duration::minutes(5);
            filters.push(format!(
                "[LastModificationTime] >= '{}'",
                outlook::date_literal(mod_dt)?
            ));
        }
        if let Some(ref cur) = cursor
            && let Ok(parsed) = DateTime::parse_from_rfc3339(cur)
        {
            let bound = parsed + chrono::Duration::minutes(1);
            filters.push(format!(
                "[ReceivedTime] <= '{}'",
                outlook::date_literal(bound)?
            ));
        }
        if mode == "reconcile" && !continuing {
            sql.execute("DELETE FROM sync_seen WHERE scan_key=?", [&state_key])?;
        }

        let mut indexed = 0usize;
        let mut skipped = 0usize;
        let mut scanned = 0usize;
        let mut failed = 0usize;
        let mut attempted = 0usize;
        let mut overlap = 0usize;
        let mut reconcile_uncertain = if continuing {
            checkpoint
                .get("reconcile_uncertain")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        } else {
            false
        };
        let mut complete = true;
        let mut batch_stats: Map<String, Value> = Map::new();
        let mut pending: Vec<(MailRecord, MetadataRow)> = Vec::new();
        let mut metadata_source: Option<String> = None;
        let progress_started = Instant::now();
        let processed_base = if continuing {
            checkpoint
                .get("processed_rows")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
        } else {
            0
        };
        let processing_base = if continuing {
            checkpoint
                .get("processing_seconds")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
        } else {
            0.0
        };
        let progress_known = if continuing && cursor.is_some() {
            checkpoint
                .get("progress_known")
                .and_then(|v| v.as_bool())
                .unwrap_or_else(|| checkpoint.contains_key("processed_rows"))
        } else {
            cursor.is_none()
        };
        let mut advanced_rows = 0u64;
        let source_count = folder
            .item_count
            .or_else(|| outlook_backend.folder_item_count(folder));

        let save_state = |done: bool,
                          cursor_val: &Option<String>,
                          cursor_ids_val: &HashSet<String>,
                          reconcile_uncertain_val: bool,
                          advanced_val: u64|
         -> Result<()> {
            let mut sorted_cids: Vec<String> = cursor_ids_val.iter().cloned().collect();
            sorted_cids.sort();
            let watermark = if done {
                Value::String(scan_started.clone())
            } else {
                checkpoint
                    .get("watermark")
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            let est = if since_days == 0 && (mode == "backfill" || mode == "reconcile") {
                source_count.map(|c| json!(c)).unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let val = json!({
                "complete": done,
                "watermark": watermark,
                "last_run": now_iso,
                "folder": folder_name,
                "since_days": since_days,
                "scan_mode": mode,
                "scan_started": scan_started,
                "scan_from": scan_from,
                "cursor_received": if done { Value::Null } else { json!(cursor_val) },
                "cursor_ids": if done { json!([]) } else { json!(sorted_cids) },
                "reconcile_uncertain": reconcile_uncertain_val,
                "processed_rows": processed_base + advanced_val,
                "processing_seconds": processing_base + progress_started.elapsed().as_secs_f64(),
                "progress_known": progress_known,
                "source_items_estimate": est,
                "progress_updated_at": Local::now().to_rfc3339(),
            });
            sql.execute(
                "INSERT OR REPLACE INTO state VALUES (?, ?)",
                rusqlite::params![&state_key, serde_json::to_string(&val)?],
            )?;
            Ok(())
        };

        let advance = |row: &MetadataRow,
                       cursor_ref: &mut Option<String>,
                       cursor_ids_ref: &mut HashSet<String>,
                       advanced_ref: &mut u64|
         -> Result<()> {
            *advanced_ref += 1;
            if cursor_ref.as_deref() != Some(row.received.as_str()) {
                *cursor_ref = Some(row.received.clone());
                cursor_ids_ref.clear();
            }
            cursor_ids_ref.insert(row.cursor_id.clone());
            if mode == "reconcile" {
                let mid = pyjson::sha256_hex(&format!("{store_id}:{}", row.entry_id));
                sql.execute(
                    "INSERT OR IGNORE INTO sync_seen VALUES (?,?)",
                    rusqlite::params![&state_key, &mid],
                )?;
            }
            Ok(())
        };

        // Stream metadata lazily from Outlook (GetTable GetArray(64) or Items)
        let rows_res = outlook_backend.scan_metadata(folder, &filters);
        let metadata_rows: Box<dyn Iterator<Item = Result<MetadataRow>>> = match rows_res {
            Ok(iter) => iter,
            Err(err) => {
                complete = false;
                folder_errors.push(json!({
                    "folder": folder_name,
                    "error_type": err.error_type(),
                }));
                Box::new(std::iter::empty())
            }
        };

        let mut scan_aborted_http = false;
        let mut scan_aborted_com = false;
        for row_res in metadata_rows {
            let mut row = match row_res {
                Ok(r) => r,
                Err(err) => {
                    complete = false;
                    folder_errors.push(json!({
                        "folder": folder_name,
                        "error_type": err.error_type(),
                    }));
                    break;
                }
            };
            metadata_source = Some(row.source.clone());
            if cancel_check() {
                complete = false;
                stop_reason = Some("cancelled".into());
                break;
            }
            if Instant::now() >= deadline {
                complete = false;
                stop_reason = Some("time_limit".into());
                break;
            }

            if let Some(ref cur) = cursor
                && !row.received.is_empty()
                && let (Some(cur_ts), Some(row_ts)) = (
                    outlook::parse_iso_timestamp(cur),
                    outlook::parse_iso_timestamp(&row.received),
                )
                && (row_ts > cur_ts
                    || ((row_ts - cur_ts).abs() < 1e-6 && cursor_ids.contains(&row.cursor_id)))
            {
                overlap += 1;
                continue;
            }

            if scanned_total >= max_scanned
                || attempted_total >= max_total_emails
                || attempted >= max_emails
            {
                complete = false;
                if scanned_total >= max_scanned {
                    stop_reason = Some("scan_limit".into());
                } else if attempted_total >= max_total_emails {
                    stop_reason = Some("email_limit".into());
                }
                break;
            }

            scanned += 1;
            scanned_total += 1;

            if !row.is_mail {
                flush_pending(
                    &mut pending,
                    &sql,
                    &table,
                    &cfg,
                    &http,
                    &budget,
                    store_id,
                    folder_name,
                    &mut indexed,
                    &mut indexed_total,
                    &mut failed,
                    &mut failed_total,
                    &mut batch_stats,
                    &mut cursor,
                    &mut cursor_ids,
                    &mut advanced_rows,
                    &advance,
                    &save_state,
                    reconcile_uncertain,
                )
                .await?;
                advance(&row, &mut cursor, &mut cursor_ids, &mut advanced_rows)?;
                continue;
            }

            if let Err(err) = outlook::resolve_canonical_metadata(
                outlook_backend,
                &mut row,
                store_id,
                &sql,
                &alias_session,
            ) {
                flush_pending(
                    &mut pending,
                    &sql,
                    &table,
                    &cfg,
                    &http,
                    &budget,
                    store_id,
                    folder_name,
                    &mut indexed,
                    &mut indexed_total,
                    &mut failed,
                    &mut failed_total,
                    &mut batch_stats,
                    &mut cursor,
                    &mut cursor_ids,
                    &mut advanced_rows,
                    &advance,
                    &save_state,
                    reconcile_uncertain,
                )
                .await?;
                attempted += 1;
                attempted_total += 1;
                indexing::record_sync_failure(
                    &sql,
                    &row.entry_id,
                    &row.modified,
                    store_id,
                    Some(folder_name),
                    &err,
                )?;
                failed += 1;
                failed_total += 1;
                reconcile_uncertain = true;
                advance(&row, &mut cursor, &mut cursor_ids, &mut advanced_rows)?;
                continue;
            }

            let mail_id = pyjson::sha256_hex(&format!("{store_id}:{}", row.entry_id));
            let prev_mod: Option<String> = sql
                .query_row("SELECT coalesce(modified,'') FROM emails WHERE id=?", [&mail_id], |r| {
                    r.get(0)
                })
                .ok();
            let fail_mod: Option<String> = sql
                .query_row(
                    "SELECT coalesce(modified,'') FROM sync_failures WHERE mail_id=?",
                    [&mail_id],
                    |r| r.get(0),
                )
                .ok();

            let unchanged = prev_mod
                .as_deref()
                .is_some_and(|pm| outlook::same_modified(pm, &row.modified))
                || fail_mod
                    .as_deref()
                    .is_some_and(|fm| outlook::same_modified(fm, &row.modified));
            if unchanged {
                flush_pending(
                    &mut pending,
                    &sql,
                    &table,
                    &cfg,
                    &http,
                    &budget,
                    store_id,
                    folder_name,
                    &mut indexed,
                    &mut indexed_total,
                    &mut failed,
                    &mut failed_total,
                    &mut batch_stats,
                    &mut cursor,
                    &mut cursor_ids,
                    &mut advanced_rows,
                    &advance,
                    &save_state,
                    reconcile_uncertain,
                )
                .await?;
                if prev_mod.is_some() {
                    storage::update_folder(&sql, &table, folder_name, Some(&mail_id), None, None)
                        .await?;
                    storage::update_dates(&sql, &table, &mail_id, &row.received, &row.modified, &cfg)
                        .await?;
                    let has_meta = sql
                        .query_row(
                            "SELECT 1 FROM mail_metadata WHERE email_id=?",
                            [&mail_id],
                            |_| Ok(true),
                        )
                        .unwrap_or(false);
                    if !has_meta
                        && let Ok(meta) =
                            outlook_backend.read_mail_metadata_only(&row.entry_id, store_id)
                    {
                        mail_metadata::save(&sql, &mail_id, &meta)?;
                    }
                }
                skipped += 1;
                advance(&row, &mut cursor, &mut cursor_ids, &mut advanced_rows)?;
                continue;
            }

            attempted += 1;
            attempted_total += 1;
            let mail = match outlook_backend.read_mail(
                &row.entry_id,
                store_id,
                folder_name,
                &row.received,
                &row.modified,
                cfg.index_attachments,
                deadline,
                cancel_check.as_ref(),
            ) {
                Ok(m) => m,
                Err(err) => {
                    if let Err(flush_err) = flush_pending(
                        &mut pending,
                        &sql,
                        &table,
                        &cfg,
                        &http,
                        &budget,
                        store_id,
                        folder_name,
                        &mut indexed,
                        &mut indexed_total,
                        &mut failed,
                        &mut failed_total,
                        &mut batch_stats,
                        &mut cursor,
                        &mut cursor_ids,
                        &mut advanced_rows,
                        &advance,
                        &save_state,
                        reconcile_uncertain,
                    )
                    .await
                    {
                        if flush_err.is_http_or_cancel() {
                            complete = false;
                            stop_reason = Some(http_stop_reason(&flush_err, deadline));
                            pending.clear();
                            scan_aborted_http = true;
                            break;
                        }
                        return Err(flush_err);
                    }
                    indexing::record_sync_failure(
                        &sql,
                        &row.entry_id,
                        &row.modified,
                        store_id,
                        Some(folder_name),
                        &err,
                    )?;
                    failed += 1;
                    failed_total += 1;
                    advance(&row, &mut cursor, &mut cursor_ids, &mut advanced_rows)?;
                    continue;
                }
            };

            pending.push((mail, row));
            if pending.len() >= cfg.sync_batch_emails {
                match flush_pending(
                    &mut pending,
                    &sql,
                    &table,
                    &cfg,
                    &http,
                    &budget,
                    store_id,
                    folder_name,
                    &mut indexed,
                    &mut indexed_total,
                    &mut failed,
                    &mut failed_total,
                    &mut batch_stats,
                    &mut cursor,
                    &mut cursor_ids,
                    &mut advanced_rows,
                    &advance,
                    &save_state,
                    reconcile_uncertain,
                )
                .await
                {
                    Ok(()) => {}
                    Err(err) if err.is_http_or_cancel() => {
                        complete = false;
                        stop_reason = Some(http_stop_reason(&err, deadline));
                        pending.clear();
                        scan_aborted_http = true;
                        break;
                    }
                    Err(err @ AppError::Com { .. }) => {
                        complete = false;
                        folder_errors.push(json!({
                            "folder": folder_name,
                            "error_type": err.error_type(),
                        }));
                        scan_aborted_com = true;
                        break;
                    }
                    Err(err) => return Err(err),
                }
            }
        }

        if !scan_aborted_http && !scan_aborted_com && !pending.is_empty() {
            match flush_pending(
                &mut pending,
                &sql,
                &table,
                &cfg,
                &http,
                &budget,
                store_id,
                folder_name,
                &mut indexed,
                &mut indexed_total,
                &mut failed,
                &mut failed_total,
                &mut batch_stats,
                &mut cursor,
                &mut cursor_ids,
                &mut advanced_rows,
                &advance,
                &save_state,
                reconcile_uncertain,
            )
            .await
            {
                Ok(()) => {}
                Err(err) if err.is_http_or_cancel() => {
                    complete = false;
                    stop_reason = Some(http_stop_reason(&err, deadline));
                    pending.clear();
                }
                Err(err) => return Err(err),
            }
        }

        batch_stats.entry("prefetched_rows").or_insert(json!(0));
        batch_stats.entry("prefetch_peak_rows").or_insert(json!(0));
        batch_stats.entry("prefetch_read_ms").or_insert(json!(0));

        // Reconcile deletion after a complete, error-free scan
        let mut removed = 0usize;
        if complete && mode == "reconcile" && !reconcile_uncertain {
            let mut candidates: Vec<(String, String)> = Vec::new();
            {
                let mut stmt = sql.prepare(
                    "SELECT id, coalesce(received,'') FROM emails
                     WHERE store_id=? AND folder=?
                     AND id NOT IN (SELECT mail_id FROM sync_seen WHERE scan_key=?)",
                )?;
                let mut rows = stmt.query(rusqlite::params![store_id, folder_name, &state_key])?;
                while let Some(r) = rows.next()? {
                    candidates.push((r.get(0)?, r.get(1)?));
                }
            }
            for (cid, rec) in candidates {
                if let Some(c) = cutoff
                    && let Some(rec_ts) = outlook::parse_iso_timestamp(&rec)
                    && rec_ts < c.timestamp() as f64
                {
                    continue;
                }
                indexing::remove_mail(&cid, &sql, &table).await?;
                removed += 1;
            }
            if cutoff.is_none() {
                sql.execute(
                    "DELETE FROM sync_failures WHERE store_id=? AND folder=?
                     AND mail_id NOT IN (SELECT mail_id FROM sync_seen WHERE scan_key=?)",
                    rusqlite::params![store_id, folder_name, &state_key],
                )?;
            }
            sql.execute("DELETE FROM sync_seen WHERE scan_key=?", [&state_key])?;
        }

        save_state(
            complete,
            &cursor,
            &cursor_ids,
            reconcile_uncertain,
            advanced_rows,
        )?;
        reports.push(json!({
            "folder": folder_name,
            "folder_id": outlook::folder_identity(store_id, &folder.entry_id),
            "indexed": indexed,
            "unchanged": skipped,
            "scanned": scanned,
            "cursor_overlap_rows": overlap,
            "failed": failed,
            "window_complete": complete,
            "incremental": mode == "incremental",
            "removed_local": removed,
            "reconcile_skipped": complete && mode == "reconcile" && reconcile_uncertain,
            "metadata_source": metadata_source,
            "batch_stats": Value::Object(batch_stats),
        }));

        if !targets.is_empty() {
            let next_f = &targets[(target_pos + 1) % targets.len()];
            sql.execute(
                "INSERT OR REPLACE INTO state VALUES (?, ?)",
                rusqlite::params![&rotation_key, format!("{}:{}", next_f.store_id, next_f.entry_id)],
            )?;
        }
    }

    if pending_folders.is_empty() && !targets.is_empty() && stop_reason.is_some() {
        pending_folders = targets
            .iter()
            .skip(reports.len())
            .map(|f| f.path.clone())
            .collect();
    }

    let all_complete = reports
        .iter()
        .all(|r| r.get("window_complete").and_then(|v| v.as_bool()) == Some(true));
    if selection.is_auto()
        && since_days == 0
        && stop_reason.is_none()
        && discovery_errors.is_empty()
        && folder_errors.is_empty()
        && failed_total == 0
        && reports.len() == targets.len()
        && all_complete
    {
        let connected: HashSet<(String, String)> = targets
            .iter()
            .map(|f| (f.store_id.clone(), f.path.clone()))
            .collect();
        let mut cached_pairs: HashSet<(String, String)> = HashSet::new();
        {
            let mut stmt = sql.prepare("SELECT DISTINCT store_id, folder FROM emails")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                cached_pairs.insert((r.get(0)?, r.get(1)?));
            }
        }
        if cached_pairs.is_subset(&connected) {
            sql.execute(
                "INSERT OR REPLACE INTO state VALUES ('outlook_dates_need_rescan','0')",
                [],
            )?;
        }
    }

    Ok(json!({
        "folders": reports,
        "indexed_total": indexed_total,
        "attempted_total": attempted_total,
        "scanned_total": scanned_total,
        "failed_total": failed_total,
        "retried": retried,
        "pending_folders": pending_folders,
        "target_folders": target_folders,
        "discovery_errors": discovery_errors,
        "folder_errors": folder_errors,
        "stop_reason": stop_reason,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "note": "Repeat incomplete windows and pending folders. Time limits are cooperative; in-flight Outlook/API calls may exceed the budget. Failed emails are retained for retry.",
    }))
}

fn http_stop_reason(err: &AppError, deadline: Instant) -> String {
    if matches!(err, AppError::Cancelled) {
        "cancelled".into()
    } else if Instant::now() >= deadline {
        "time_limit".into()
    } else {
        "embedding_unavailable".into()
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_pending<F, S>(
    pending: &mut Vec<(MailRecord, MetadataRow)>,
    sql: &rusqlite::Connection,
    table: &lancedb::Table,
    cfg: &Config,
    http: &reqwest::Client,
    budget: &RequestBudget,
    store_id: &str,
    folder_name: &str,
    indexed: &mut usize,
    indexed_total: &mut usize,
    failed: &mut usize,
    failed_total: &mut usize,
    batch_stats: &mut Map<String, Value>,
    cursor: &mut Option<String>,
    cursor_ids: &mut HashSet<String>,
    advanced_rows: &mut u64,
    advance: &F,
    save_state: &S,
    reconcile_uncertain: bool,
) -> Result<()>
where
    F: Fn(&MetadataRow, &mut Option<String>, &mut HashSet<String>, &mut u64) -> Result<()>,
    S: Fn(bool, &Option<String>, &HashSet<String>, bool, u64) -> Result<()>,
{
    if pending.is_empty() {
        return Ok(());
    }
    let mails: Vec<MailRecord> = pending.iter().map(|(m, _)| m.clone()).collect();
    match indexing::upsert_mails(&mails, sql, table, cfg, Some(http), Some(budget)).await {
        Ok(stats) => {
            *indexed += pending.len();
            *indexed_total += pending.len();
            stats.merge_into_map(batch_stats);
            for (mail, row) in pending.iter() {
                sql.execute("DELETE FROM sync_failures WHERE mail_id=?", [&mail.id])?;
                advance(row, cursor, cursor_ids, advanced_rows)?;
            }
        }
        Err(err) => {
            if !err.is_permanent_mail_error() {
                return Err(err);
            }
            // Isolate malformed single items without hiding provider outages
            for (mail, row) in pending.iter() {
                match indexing::upsert_mails(
                    std::slice::from_ref(mail),
                    sql,
                    table,
                    cfg,
                    Some(http),
                    Some(budget),
                )
                .await
                {
                    Ok(stats) => {
                        *indexed += 1;
                        *indexed_total += 1;
                        stats.merge_into_map(batch_stats);
                        sql.execute("DELETE FROM sync_failures WHERE mail_id=?", [&mail.id])?;
                    }
                    Err(single_err) => {
                        if !single_err.is_permanent_mail_error() {
                            return Err(single_err);
                        }
                        indexing::record_sync_failure(
                            sql,
                            &row.entry_id,
                            &row.modified,
                            store_id,
                            Some(folder_name),
                            &single_err,
                        )?;
                        *failed += 1;
                        *failed_total += 1;
                    }
                }
                advance(row, cursor, cursor_ids, advanced_rows)?;
            }
        }
    }
    pending.clear();
    save_state(false, cursor, cursor_ids, reconcile_uncertain, *advanced_rows)?;
    Ok(())
}
