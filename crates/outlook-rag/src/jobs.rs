//! Detached, checkpointed bulk sync jobs with WMI + Named Pipe credential transfer on Windows.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(windows)]
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags, params_from_iter};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::coverage;
use crate::database::acquire_file_lock;
use crate::diagnostics;
use crate::error::{AppError, Result};
use crate::outlook::OutlookBackend;
use crate::paths;
use crate::pyjson;
use crate::settings::{self, Config, FolderSelection};
use crate::sync::{self, SyncOptions};

pub const ACTIVE_STATES: &[&str] = &["starting", "running", "waiting"];
const ALL_STATES: &[&str] = &[
    "starting",
    "running",
    "waiting",
    "completed",
    "completed_with_errors",
    "cancelled",
    "failed",
    "blocked",
    "interrupted",
];

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub fn jobs_root(cfg: &Config) -> Result<PathBuf> {
    let dir = Path::new(&cfg.data_dir).join("jobs");
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn job_paths(cfg: &Config, job_id: &str) -> Result<(PathBuf, PathBuf)> {
    if !pyjson::is_job_id(job_id) {
        return Err(AppError::value("Invalid job_id"));
    }
    let dir = jobs_root(cfg)?;
    Ok((
        dir.join(format!("{job_id}.job.json")),
        dir.join(format!("{job_id}.cancel")),
    ))
}

pub fn atomic_write_json(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_name = format!(
        "{}.{}.tmp",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        Uuid::new_v4().simple()
    );
    let tmp = path.with_file_name(tmp_name);
    let text = serde_json::to_string(value)?;
    fs::write(&tmp, text)?;
    let res = fs::rename(&tmp, path);
    if res.is_err() {
        // On Windows, rename fails if target exists; remove/replace fallback.
        let _ = fs::remove_file(path);
        let retry = fs::rename(&tmp, path);
        if retry.is_err() {
            let _ = fs::remove_file(&tmp);
            retry?;
        }
    }
    Ok(())
}

pub fn read_record(path: &Path) -> Option<Map<String, Value>> {
    let raw = fs::read_to_string(path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let obj = val.as_object()?;
    let job_id = obj.get("job_id")?.as_str()?;
    if !pyjson::is_job_id(job_id) {
        return None;
    }
    if path.file_name()?.to_str()? != format!("{job_id}.job.json") {
        return None;
    }
    let state = obj.get("state")?.as_str()?;
    if !ALL_STATES.contains(&state) {
        return None;
    }
    for k in ["created_at", "updated_at"] {
        let f = obj.get(k)?.as_f64()?;
        if !f.is_finite() {
            return None;
        }
    }
    if let Some(fin) = obj.get("finished_at")
        && !fin.is_null()
    {
        let f = fin.as_f64()?;
        if !f.is_finite() {
            return None;
        }
    }
    Some(obj.clone())
}

pub fn load_job(
    cfg: &Config,
    job_id: Option<&str>,
) -> Result<Option<(PathBuf, Map<String, Value>)>> {
    match job_id {
        None => {
            let dir = Path::new(&cfg.data_dir).join("jobs");
            let Ok(entries) = fs::read_dir(&dir) else {
                return Ok(None);
            };
            let mut records: Vec<(PathBuf, Map<String, Value>)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .is_some_and(|n| n.ends_with(".job.json"))
                    && let Some(rec) = read_record(&path)
                {
                    records.push((path, rec));
                }
            }
            if records.is_empty() {
                return Ok(None);
            }
            records.sort_by(|a, b| {
                let ca = a.1.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let cb = b.1.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
                ca.partial_cmp(&cb)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.0.file_name().cmp(&b.0.file_name()))
            });
            Ok(records.pop())
        }
        Some(jid) => {
            let (path, _) = job_paths(cfg, jid)?;
            if !path.is_file() {
                return Err(AppError::value("Sync job not found"));
            }
            let rec = read_record(&path)
                .ok_or_else(|| AppError::value("Sync job record is invalid"))?;
            Ok(Some((path, rec)))
        }
    }
}

pub fn read_owner(cfg: &Config) -> Map<String, Value> {
    let path = Path::new(&cfg.data_dir)
        .join("jobs")
        .join("worker.owner.json");
    fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn worker_running(cfg: &Config) -> bool {
    let lock_path = Path::new(&cfg.data_dir).join("jobs").join("worker.lock");
    if !lock_path.exists() {
        return false;
    }
    acquire_file_lock(&lock_path, Duration::ZERO).is_err()
}

pub fn prune_records(cfg: &Config, keep: usize, days: u64) -> usize {
    let Ok(dir) = jobs_root(cfg) else {
        return 0;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return 0;
    };
    let mut records: Vec<(PathBuf, Map<String, Value>)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.ends_with(".job.json"))
            && let Some(rec) = read_record(&path)
        {
            records.push((path, rec));
        }
    }
    records.sort_by(|a, b| {
        let ca = a.1.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let cb = b.1.get("created_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        cb.partial_cmp(&ca)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.0.file_name().cmp(&a.0.file_name()))
    });

    let owner_jid = if worker_running(cfg) {
        read_owner(cfg)
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(String::from)
    } else {
        None
    };

    let now = now_secs();
    let cutoff = now - (days as f64) * 86400.0;
    let mut removed = 0usize;
    let mut terminals = 0usize;
    for (pos, (path, rec)) in records.into_iter().enumerate() {
        let jid = rec.get("job_id").and_then(|v| v.as_str()).unwrap_or("");
        let state = rec.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let updated = rec.get("updated_at").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let starting = state == "starting" && (now - updated) < 60.0;
        if starting || owner_jid.as_deref() == Some(jid) {
            continue;
        }
        terminals += 1;
        if pos == 0 || (terminals <= keep && updated >= cutoff) {
            continue;
        }
        for suffix in [".config.json", ".cancel", ".log"] {
            let _ = fs::remove_file(dir.join(format!("{jid}{suffix}")));
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn job_coverage(cfg: &Config) -> Value {
    let mut emails = 0i64;
    let mut chunks = 0i64;
    let mut cached_embeddings = 0i64;
    let mut failed_emails = 0i64;
    let path = Path::new(&cfg.data_dir).join("metadata.sqlite");
    if path.is_file() {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        if let Ok(sql) = Connection::open_with_flags(&path, flags) {
            let _ = sql.busy_timeout(Duration::from_secs(5));
            for (slot, tbl) in [
                (&mut emails, "emails"),
                (&mut chunks, "chunks"),
                (&mut cached_embeddings, "embedding_cache"),
                (&mut failed_emails, "sync_failures"),
            ] {
                let exists = sql
                    .query_row(
                        "SELECT 1 FROM sqlite_master WHERE name=?",
                        [tbl],
                        |_| Ok(true),
                    )
                    .unwrap_or(false);
                if exists {
                    *slot = sql
                        .query_row(&format!("SELECT count(*) FROM {tbl}"), [], |r| r.get(0))
                        .unwrap_or(0);
                }
            }
        }
    }
    json!({
        "emails": emails,
        "chunks": chunks,
        "cached_embeddings": cached_embeddings,
        "failed_emails": failed_emails,
    })
}

pub fn resolved_options(
    cfg_folders: &FolderSelection,
    cfg_since_days: u32,
    folders: Option<&[String]>,
    since_days: Option<i64>,
    reconcile: bool,
) -> Result<Value> {
    let selection = match folders {
        Some(list) => coverage::folder_selection_from_slice(list)?,
        None => cfg_folders.clone(),
    };
    let days = match since_days {
        Some(d) => {
            if !(0..=36500).contains(&d) {
                return Err(AppError::value("since_days must be 0..36500"));
            }
            d as u32
        }
        None => cfg_since_days,
    };
    let folders_arr = match selection {
        FolderSelection::Auto(_) => vec!["auto".to_string()],
        FolderSelection::List(list) => list,
    };
    Ok(json!({
        "folders": folders_arr,
        "since_days": days,
        "reconcile": reconcile,
    }))
}

pub fn status(cfg: &Config, job_id: Option<&str>) -> Result<Value> {
    let Some((_, first_rec)) = load_job(cfg, job_id)? else {
        return Ok(json!({"state": "not_started"}));
    };
    let jid = first_rec
        .get("job_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let running = worker_running(cfg);
    let owner = if running {
        read_owner(cfg)
    } else {
        Map::new()
    };
    let owns_worker = running && owner.get("job_id").and_then(|v| v.as_str()) == Some(jid.as_str());

    let (_, mut record) = load_job(cfg, Some(&jid))?
        .ok_or_else(|| AppError::value("Sync job disappeared while reading status"))?;

    let state = record
        .get("state")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let updated_at = record
        .get("updated_at")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    if ACTIVE_STATES.contains(&state.as_str())
        && !owns_worker
        && (state != "starting" || (now_secs() - updated_at) > 60.0)
    {
        record.insert("state".into(), Value::String("interrupted".into()));
        record.insert("reason".into(), Value::String("worker_exited".into()));
    }

    let (_, cancel_path) = job_paths(cfg, &jid)?;
    if let Some(opts) = record.get("options").and_then(|v| v.as_object()).cloned() {
        let resolve_scope = || -> Result<Value> {
            let need_snap = opts.get("folders").is_none_or(|v| v.is_null())
                || opts.get("since_days").is_none_or(|v| v.is_null());
            let mut orig_folders = FolderSelection::Auto("auto".into());
            let mut orig_days = 0u32;
            if need_snap {
                let snap_path = jobs_root(cfg)?.join(format!("{jid}.config.json"));
                let raw = fs::read_to_string(&snap_path)?;
                let snap: Value = serde_json::from_str(&raw)?;
                let snap_obj = snap
                    .as_object()
                    .ok_or_else(|| AppError::value("Invalid job snapshot"))?;
                if let Some(f) = snap_obj.get("folders") {
                    orig_folders = coverage::parse_folder_selection_value(f)?;
                }
                if let Some(d) = snap_obj.get("since_days") {
                    if d.as_str().is_some_and(|s| s.eq_ignore_ascii_case("all")) {
                        orig_days = 0;
                    } else if let Some(n) = d.as_u64() {
                        orig_days = n as u32;
                    }
                }
            }
            let f_opt: Option<Vec<String>> = match opts.get("folders") {
                Some(Value::Array(arr)) => {
                    let mut v = Vec::new();
                    for item in arr {
                        v.push(
                            item.as_str()
                                .ok_or_else(|| AppError::value("Invalid folders"))?
                                .to_string(),
                        );
                    }
                    Some(v)
                }
                Some(Value::String(s)) if s == "auto" => Some(vec!["auto".to_string()]),
                None | Some(Value::Null) => None,
                _ => return Err(AppError::value("Invalid folders")),
            };
            let d_opt = opts.get("since_days").and_then(|v| v.as_i64());
            let rec_flag = opts
                .get("reconcile")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            resolved_options(&orig_folders, orig_days, f_opt.as_deref(), d_opt, rec_flag)
        };
        match resolve_scope() {
            Ok(resolved) => {
                record.insert("options".into(), resolved);
                record.insert("scope_known".into(), Value::Bool(true));
            }
            Err(_) => {
                record.insert("scope_known".into(), Value::Bool(false));
                record.insert(
                    "scope_warning".into(),
                    Value::String(
                        "Original job scope is unavailable; current configuration must not be used to infer it.".into(),
                    ),
                );
            }
        }
    }

    for hidden in ["known", "complete", "known_sources", "complete_sources"] {
        record.remove(hidden);
    }
    let created_at = record
        .get("created_at")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    let end_ts = record
        .get("finished_at")
        .and_then(|v| v.as_f64())
        .unwrap_or_else(now_secs);
    record.insert(
        "elapsed_ms".into(),
        json!(((end_ts - created_at) * 1000.0).round() as i64),
    );
    record.insert("cancel_requested".into(), Value::Bool(cancel_path.exists()));
    record.insert("coverage".into(), job_coverage(cfg));
    let log_p = diagnostics::log_path(cfg, &jid)?;
    let log_abs = fs::canonicalize(&log_p).unwrap_or(log_p);
    record.insert(
        "log_path".into(),
        Value::String(log_abs.to_string_lossy().into_owned()),
    );
    record.insert("recent_logs".into(), json!(diagnostics::recent(cfg, &jid)));

    Ok(Value::Object(record))
}

pub fn start(
    cfg_in: &Config,
    outlook_backend: &dyn OutlookBackend,
    folders: Option<&[String]>,
    since_days: Option<i64>,
    reconcile: bool,
    preflight: Option<Value>,
) -> Result<Value> {
    let options = resolved_options(&cfg_in.folders, cfg_in.since_days, folders, since_days, reconcile)?;
    let mut cfg = cfg_in.clone();
    paths::prepare(&mut cfg, outlook_backend)?;

    let start_lock = jobs_root(&cfg)?.join("start.lock");
    let _guard = acquire_file_lock(&start_lock, Duration::from_secs(1))?;

    let old = load_job(&cfg, None)?;
    let existing_starting = old.as_ref().is_some_and(|(_, r)| {
        r.get("state").and_then(|v| v.as_str()) == Some("starting")
            && (now_secs() - r.get("updated_at").and_then(|v| v.as_f64()).unwrap_or(0.0)) < 60.0
    });
    if worker_running(&cfg) || existing_starting {
        let mut st = status(&cfg, None)?;
        if let Some(obj) = st.as_object_mut() {
            obj.insert("reused_existing_job".into(), Value::Bool(true));
        }
        return Ok(st);
    }

    prune_records(&cfg, 20, 14);
    let job_id = Uuid::new_v4().simple().to_string();
    let (record_path, _) = job_paths(&cfg, &job_id)?;
    let snapshot_path = jobs_root(&cfg)?.join(format!("{job_id}.config.json"));
    atomic_write_json(&snapshot_path, &cfg.to_job_snapshot())?;

    let now = now_secs();
    let log_p = diagnostics::log_path(&cfg, &job_id)?;
    let mut record = Map::new();
    record.insert("job_id".into(), Value::String(job_id.clone()));
    record.insert("state".into(), Value::String("starting".into()));
    record.insert("created_at".into(), json!(now));
    record.insert("updated_at".into(), json!(now));
    record.insert("options".into(), options);
    record.insert("cycles".into(), json!(0));
    record.insert("indexed_total".into(), json!(0));
    record.insert("scanned_total".into(), json!(0));
    record.insert("retried_total".into(), json!(0));
    record.insert("known".into(), json!([]));
    record.insert("complete".into(), json!([]));
    record.insert("known_folders".into(), json!(0));
    record.insert("completed_folders".into(), json!(0));
    if let Some(pf) = preflight {
        record.insert("preflight".into(), pf);
    }
    record.insert(
        "log_path".into(),
        Value::String(log_p.to_string_lossy().into_owned()),
    );
    atomic_write_json(&record_path, &Value::Object(record.clone()))?;
    diagnostics::append(&cfg, &job_id, "launch_requested", Map::new());

    let key_env = &cfg.api_key_env;
    let mut worker_env: HashMap<String, String> = std::env::vars()
        .filter(|(k, _)| !k.starts_with("OUTLOOK_RAG_") || k == key_env)
        .collect();
    let snap_abs = fs::canonicalize(&snapshot_path).unwrap_or(snapshot_path);
    worker_env.insert(
        "OUTLOOK_RAG_CONFIG".into(),
        snap_abs.to_string_lossy().into_owned(),
    );

    if let Err(err) = launch_detached_supervisor(&snap_abs, &job_id, &worker_env) {
        let info = err.diagnostic_info();
        let mut extra = Map::new();
        if let Some(obj) = info.as_object() {
            for (k, v) in obj {
                extra.insert(k.clone(), v.clone());
            }
        }
        diagnostics::append(&cfg, &job_id, "launch_failed", extra);
        record.insert("state".into(), Value::String("failed".into()));
        record.insert("error_type".into(), Value::String(err.error_type().into()));
        record.insert(
            "error_detail".into(),
            Value::String(err.diagnostic_detail()),
        );
        record.insert("finished_at".into(), json!(now_secs()));
        let _ = atomic_write_json(&record_path, &Value::Object(record));
        return Err(err);
    }

    let mut st = status(&cfg, Some(&job_id))?;
    if let Some(obj) = st.as_object_mut() {
        obj.insert("reused_existing_job".into(), Value::Bool(false));
    }
    Ok(st)
}

pub fn cancel(cfg: &Config, job_id: Option<&str>) -> Result<Value> {
    let Some((_, record)) = load_job(cfg, job_id)? else {
        return Ok(json!({"state": "not_started"}));
    };
    let jid = record
        .get("job_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let state = record.get("state").and_then(|v| v.as_str()).unwrap_or("");
    if ACTIVE_STATES.contains(&state) {
        let (_, flag) = job_paths(cfg, &jid)?;
        let _ = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&flag);
    }
    status(cfg, Some(&jid))
}

fn scoped_failures(cfg: &Config, known: &BTreeSet<String>) -> i64 {
    let path = Path::new(&cfg.data_dir).join("metadata.sqlite");
    if !path.is_file() || known.is_empty() {
        return 0;
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(sql) = Connection::open_with_flags(&path, flags) else {
        return 0;
    };
    let _ = sql.busy_timeout(Duration::from_secs(5));
    let folders: Vec<&String> = known.iter().collect();
    let placeholders = vec!["?"; folders.len()].join(",");
    let q = format!("SELECT count(*) FROM sync_failures WHERE folder IN ({placeholders})");
    sql.query_row(&q, params_from_iter(folders.iter()), |r| r.get(0))
        .unwrap_or(0)
}

/// Run the background sync worker loop (invoked by `outlook-rag _job-worker <job_id>`).
pub async fn run_worker(job_id: &str, cfg: &Config, outlook_backend: &dyn OutlookBackend) -> Result<()> {
    let (record_path, flag_path) = job_paths(cfg, job_id)?;
    let (_, mut record) = load_job(cfg, Some(job_id))?
        .ok_or_else(|| AppError::value("Sync job not found"))?;

    let worker_lock_path = jobs_root(cfg)?.join("worker.lock");
    let _wlock = match acquire_file_lock(&worker_lock_path, Duration::from_secs(3)) {
        Ok(guard) => guard,
        Err(AppError::Busy) => {
            if read_owner(cfg).get("job_id").and_then(|v| v.as_str()) == Some(job_id) {
                return Ok(());
            }
            let err = AppError::Busy;
            record_worker_failure(cfg, job_id, &record_path, &mut record, &err);
            return Err(err);
        }
        Err(err) => {
            record_worker_failure(cfg, job_id, &record_path, &mut record, &err);
            return Err(err);
        }
    };

    let run_res: Result<()> = async {
        atomic_write_json(
            &jobs_root(cfg)?.join("worker.owner.json"),
            &json!({"job_id": job_id}),
        )?;
        let _ = settings::api_key(cfg)?;
        let pid = std::process::id();
        record.insert("state".into(), Value::String("running".into()));
        record.insert("pid".into(), json!(pid));
        record.insert("updated_at".into(), json!(now_secs()));
        atomic_write_json(&record_path, &Value::Object(record.clone()))?;

        let mut start_ev = Map::new();
        start_ev.insert("pid".into(), json!(pid));
        diagnostics::append(cfg, job_id, "worker_started", start_ev);

        let mut known: BTreeSet<String> = record
            .get("known")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mut complete: BTreeSet<String> = record
            .get("complete")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let mut known_sources: BTreeMap<String, String> = record
            .get("known_sources")
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        let mut complete_sources: BTreeSet<String> = record
            .get("complete_sources")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        let opts_obj = record
            .get("options")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let sync_opts = SyncOptions {
            folders: opts_obj.get("folders").and_then(|v| v.as_array()).map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            }),
            since_days: opts_obj
                .get("since_days")
                .and_then(|v| v.as_u64())
                .map(|n| n as u32),
            reconcile: opts_obj
                .get("reconcile")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            ..Default::default()
        };

        let mut stalls = 0usize;
        let mut outages = 0usize;
        let flag_clone = flag_path.clone();
        let cancel_fn: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || flag_clone.exists());

        loop {
            if flag_path.exists() {
                record.insert("state".into(), Value::String("cancelled".into()));
                break;
            }
            let before = job_coverage(cfg);
            let result = match sync::sync(cfg, sync_opts.clone(), outlook_backend, cancel_fn.clone()).await {
                Ok(r) => r,
                Err(AppError::Busy) => {
                    record.insert("state".into(), Value::String("waiting".into()));
                    record.insert("reason".into(), Value::String("index_busy".into()));
                    record.insert("updated_at".into(), json!(now_secs()));
                    atomic_write_json(&record_path, &Value::Object(record.clone()))?;
                    for _ in 0..10 {
                        if flag_path.exists() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    continue;
                }
                Err(err) => return Err(err),
            };

            let cycles = record.get("cycles").and_then(|v| v.as_u64()).unwrap_or(0) + 1;
            record.insert("state".into(), Value::String("running".into()));
            record.insert("updated_at".into(), json!(now_secs()));
            record.insert("cycles".into(), json!(cycles));
            record.remove("reason");

            for (field, src) in [
                ("indexed_total", "indexed_total"),
                ("scanned_total", "scanned_total"),
                ("retried_total", "retried"),
            ] {
                let prev = record.get(field).and_then(|v| v.as_u64()).unwrap_or(0);
                let add = result.get(src).and_then(|v| v.as_u64()).unwrap_or(0);
                record.insert(field.into(), json!(prev + add));
            }

            let mut missing: Vec<Value> = Vec::new();
            let sources_done;
            if let Some(tfs) = result.get("target_folders").and_then(|v| v.as_array()) {
                let mut current: BTreeMap<String, String> = BTreeMap::new();
                for tf in tfs {
                    if let (Some(fid), Some(fname)) = (
                        tf.get("folder_id").and_then(|v| v.as_str()),
                        tf.get("folder").and_then(|v| v.as_str()),
                    ) {
                        current.insert(fid.to_string(), fname.to_string());
                    }
                }
                for (fid, name) in &known_sources {
                    if !current.contains_key(fid) && !complete_sources.contains(fid) {
                        missing.push(json!({"folder_id": fid, "folder": name}));
                    }
                }
                for (fid, name) in current {
                    known_sources.insert(fid, name);
                }
                if let Some(f_arr) = result.get("folders").and_then(|v| v.as_array()) {
                    for f in f_arr {
                        if let Some(fid) = f.get("folder_id").and_then(|v| v.as_str()) {
                            if f.get("window_complete").and_then(|v| v.as_bool()) == Some(true) {
                                complete_sources.insert(fid.to_string());
                            } else {
                                complete_sources.remove(fid);
                            }
                        }
                    }
                }
                known = known_sources.values().cloned().collect();
                complete = complete_sources
                    .iter()
                    .filter_map(|fid| known_sources.get(fid).cloned())
                    .collect();
                record.insert("known_sources".into(), json!(known_sources));
                record.insert(
                    "complete_sources".into(),
                    json!(complete_sources.iter().collect::<Vec<_>>()),
                );
                sources_done = known_sources.keys().all(|k| complete_sources.contains(k));
                record.insert("known_folders".into(), json!(known_sources.len()));
                record.insert("completed_folders".into(), json!(complete_sources.len()));
            } else {
                if let Some(f_arr) = result.get("folders").and_then(|v| v.as_array()) {
                    for f in f_arr {
                        if let Some(fname) = f.get("folder").and_then(|v| v.as_str()) {
                            known.insert(fname.to_string());
                            if f.get("window_complete").and_then(|v| v.as_bool()) == Some(true) {
                                complete.insert(fname.to_string());
                            } else {
                                complete.remove(fname);
                            }
                        }
                    }
                }
                if let Some(pf) = result.get("pending_folders").and_then(|v| v.as_array()) {
                    for p in pf {
                        if let Some(s) = p.as_str() {
                            known.insert(s.to_string());
                        }
                    }
                }
                sources_done = known.is_subset(&complete);
                record.insert("known_folders".into(), json!(known.len()));
                record.insert("completed_folders".into(), json!(complete.len()));
            }

            let disc_errs = result
                .get("discovery_errors")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len);
            let fld_errs = result
                .get("folder_errors")
                .and_then(|v| v.as_array())
                .map_or(0, Vec::len)
                + missing.len();
            let stop_r = result.get("stop_reason").and_then(|v| v.as_str());

            record.insert("known".into(), json!(known.iter().collect::<Vec<_>>()));
            record.insert("complete".into(), json!(complete.iter().collect::<Vec<_>>()));
            record.insert(
                "last_cycle_ms".into(),
                result.get("elapsed_ms").cloned().unwrap_or(Value::Null),
            );
            record.insert(
                "stop_reason".into(),
                result.get("stop_reason").cloned().unwrap_or(Value::Null),
            );
            record.insert("discovery_errors".into(), json!(disc_errs));
            record.insert("folder_errors".into(), json!(fld_errs));
            record.insert("missing_folders".into(), json!(missing));

            let failed = scoped_failures(cfg, &known);
            record.insert("failed_emails".into(), json!(failed));

            if flag_path.exists() || stop_r == Some("cancelled") {
                record.insert("state".into(), Value::String("cancelled".into()));
            } else if !missing.is_empty() {
                record.insert(
                    "state".into(),
                    Value::String("completed_with_errors".into()),
                );
                record.insert("reason".into(), Value::String("folder_unavailable".into()));
            } else if sources_done {
                let final_state = if failed > 0 || disc_errs > 0 || fld_errs > 0 {
                    "completed_with_errors"
                } else {
                    "completed"
                };
                record.insert("state".into(), Value::String(final_state.into()));
            } else if disc_errs > 0 || fld_errs > 0 {
                record.insert(
                    "state".into(),
                    Value::String("completed_with_errors".into()),
                );
                record.insert("reason".into(), Value::String("folder_scan_error".into()));
            } else {
                let after = job_coverage(cfg);
                let scanned_now = result
                    .get("scanned_total")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                let progressed = scanned_now > 0 || after != before;
                stalls = if progressed { 0 } else { stalls + 1 };
                outages = if stop_r == Some("embedding_unavailable") {
                    outages + 1
                } else {
                    0
                };
                if outages >= 3 || stalls >= 3 {
                    record.insert("state".into(), Value::String("blocked".into()));
                    record.insert(
                        "reason".into(),
                        Value::String(if outages >= 3 {
                            "embedding_unavailable".into()
                        } else {
                            "no_progress".into()
                        }),
                    );
                }
            }

            atomic_write_json(&record_path, &Value::Object(record.clone()))?;
            let mut cyc_ev = Map::new();
            cyc_ev.insert("state".into(), record["state"].clone());
            cyc_ev.insert("cycles".into(), record["cycles"].clone());
            cyc_ev.insert("indexed_total".into(), record["indexed_total"].clone());
            cyc_ev.insert("scanned_total".into(), record["scanned_total"].clone());
            cyc_ev.insert("failed_emails".into(), json!(failed));
            cyc_ev.insert(
                "stop_reason".into(),
                record.get("stop_reason").cloned().unwrap_or(Value::Null),
            );
            diagnostics::append(cfg, job_id, "cycle_completed", cyc_ev);

            let cur_state = record.get("state").and_then(|v| v.as_str()).unwrap_or("");
            if !ACTIVE_STATES.contains(&cur_state) {
                break;
            }
            if stop_r == Some("embedding_unavailable") {
                for _ in 0..(10 * outages) {
                    if flag_path.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }

        let fin = now_secs();
        record.insert("updated_at".into(), json!(fin));
        record.insert("finished_at".into(), json!(fin));
        atomic_write_json(&record_path, &Value::Object(record.clone()))?;
        let mut fin_ev = Map::new();
        fin_ev.insert("state".into(), record["state"].clone());
        fin_ev.insert(
            "reason".into(),
            record.get("reason").cloned().unwrap_or(Value::Null),
        );
        diagnostics::append(cfg, job_id, "worker_finished", fin_ev);
        Ok(())
    }
    .await;

    if let Err(err) = run_res {
        record_worker_failure(cfg, job_id, &record_path, &mut record, &err);
        return Err(err);
    }
    Ok(())
}

fn record_worker_failure(
    cfg: &Config,
    job_id: &str,
    record_path: &Path,
    record: &mut Map<String, Value>,
    err: &AppError,
) {
    let info = err.diagnostic_info();
    let mut extra = Map::new();
    if let Some(obj) = info.as_object() {
        for (k, v) in obj {
            extra.insert(k.clone(), v.clone());
        }
    }
    diagnostics::append(cfg, job_id, "worker_failed", extra);
    let now = now_secs();
    record.insert("state".into(), Value::String("failed".into()));
    record.insert("error_type".into(), Value::String(err.error_type().into()));
    record.insert(
        "error_detail".into(),
        Value::String(err.diagnostic_detail()),
    );
    record.insert("updated_at".into(), json!(now));
    record.insert("finished_at".into(), json!(now));
    let _ = atomic_write_json(record_path, &Value::Object(record.clone()));
}

pub fn prune_logs(cfg: &Config) -> usize {
    let active_jid = if worker_running(cfg) {
        read_owner(cfg)
            .get("job_id")
            .and_then(|v| v.as_str())
            .map(String::from)
    } else {
        None
    };
    prune_records(cfg, 20, 14);
    diagnostics::prune(cfg, active_jid.as_deref(), 14)
}

// ---------------------------------------------------------------------------
// Detached Supervisor Launcher (Windows WMI + Named Pipe env transfer; POSIX setsid)
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(windows)]
fn launch_detached_supervisor(
    snapshot_path: &Path,
    job_id: &str,
    env: &HashMap<String, String>,
) -> Result<()> {
    use std::io::Write;
    use rand::RngExt;

    let exe = std::env::current_exe()?;
    let pipe_name = format!(r"\\.\pipe\outlook-rag-{}", Uuid::new_v4().simple());
    let mut key_bytes = [0u8; 32];
    rand::rng().fill(&mut key_bytes);
    let authkey = hex::encode(key_bytes);

    let args = [
        exe.to_string_lossy().into_owned(),
        "_job-supervisor".to_string(),
        "--pipe".to_string(),
        pipe_name.clone(),
        "--authkey".to_string(),
        authkey.clone(),
        "--config".to_string(),
        snapshot_path.to_string_lossy().into_owned(),
        job_id.to_string(),
    ];
    let cmdline = args
        .iter()
        .map(|a| quote_win_arg(a))
        .collect::<Vec<_>>()
        .join(" ");

    // Launch via WMI Win32_Process.Create so the supervisor does not inherit MCP's Job Object.
    crate::outlook::win_com::wmi_launch_process(&cmdline)?;

    // Connect to the supervisor's named pipe and send authenticated env payload in memory.
    let payload = json!({
        "authkey": authkey,
        "env": env,
    });
    let payload_bytes = serde_json::to_vec(&payload)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match fs::OpenOptions::new().read(true).write(true).open(&pipe_name) {
            Ok(mut pipe) => {
                let len = (payload_bytes.len() as u32).to_le_bytes();
                pipe.write_all(&len)?;
                pipe.write_all(&payload_bytes)?;
                pipe.flush()?;
                return Ok(());
            }
            Err(_) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(_) => {
                return Err(AppError::Timeout("Background worker did not start".into()));
            }
        }
    }
}

#[cfg(not(windows))]
fn launch_detached_supervisor(
    snapshot_path: &Path,
    job_id: &str,
    env: &HashMap<String, String>,
) -> Result<()> {
    use std::process::{Command, Stdio};
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(exe);
    cmd.arg("_job-supervisor")
        .arg("--config")
        .arg(snapshot_path)
        .arg(job_id)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _child = cmd.spawn()?;
    Ok(())
}
