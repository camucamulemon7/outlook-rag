//! Owned, bounded helper subprocess pool (`outlook-rag _tool-worker`) for MCP tool isolation,
//! plus tool execution dispatch for all 15 MCP tools.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader as TokioBufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command as TokioCommand};
use tokio::sync::{Mutex, Semaphore};

use crate::coverage;
use crate::embeddings;
use crate::error::{AppError, Result};
use crate::features;
use crate::jobs;
use crate::maintenance;
use crate::outlook;
use crate::process_guard::{self, JobGuard};
use crate::search::{self, SearchParams};
use crate::settings::{self, FolderSelection};
use crate::sync::{self, SyncOptions};
use crate::sync_planning;

pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_HELPERS: usize = 4;
const IDLE_TTL: Duration = Duration::from_secs(300);

struct HelperProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: TokioBufReader<ChildStdout>,
    used_at: Instant,
    job: Option<JobGuard>,
}

impl HelperProcess {
    async fn stop(mut self) {
        self.job.take(); // Drops Windows Job Object -> kills child + descendants immediately
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }
}

/// Reusable pool of up to 4 isolated `_tool-worker` processes owned by Windows Job Objects.
pub struct ToolPool {
    limiter: Arc<Semaphore>,
    idle: Arc<Mutex<Vec<HelperProcess>>>,
}

impl Default for ToolPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolPool {
    pub fn new() -> Self {
        Self {
            limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_HELPERS)),
            idle: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub async fn close_all(&self) {
        let helpers: Vec<HelperProcess> = {
            let mut guard = self.idle.lock().await;
            std::mem::take(&mut *guard)
        };
        for h in helpers {
            h.stop().await;
        }
    }

    async fn spawn_helper(&self) -> Result<HelperProcess> {
        let exe = std::env::current_exe()?;
        let job = process_guard::create_kill_on_close_job()?;
        let mut cmd = TokioCommand::new(exe);
        cmd.arg("_tool-worker")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if !job.name.is_empty() {
            cmd.env(process_guard::JOB_ENV, &job.name);
        }
        let mut child = cmd.spawn()?;
        if let Some(pid) = child.id() {
            let _ = process_guard::attach_pid(&job, pid);
        }
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AppError::Other("Helper stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::Other("Helper stdout unavailable".into()))?;
        Ok(HelperProcess {
            child,
            stdin,
            stdout: TokioBufReader::new(stdout),
            used_at: Instant::now(),
            job: Some(job),
        })
    }

    async fn acquire_helper(&self) -> Result<HelperProcess> {
        loop {
            let candidate = {
                let mut guard = self.idle.lock().await;
                guard.pop()
            };
            match candidate {
                Some(mut h) => {
                    let exited = h.child.try_wait().ok().flatten().is_some();
                    if !exited && h.used_at.elapsed() < IDLE_TTL {
                        return Ok(h);
                    }
                    h.stop().await;
                }
                None => return self.spawn_helper().await,
            }
        }
    }

    /// Execute one MCP tool call inside a bounded isolated helper subprocess.
    pub async fn call(
        &self,
        name: &str,
        arguments: Value,
        timeout_secs: f64,
    ) -> std::result::Result<Value, String> {
        let deadline = Duration::from_secs_f64(timeout_secs.clamp(1.0, 300.0));
        let fut = async {
            let _permit = self
                .limiter
                .acquire()
                .await
                .map_err(|_| format!("{name} helper pool closed."))?;
            let mut helper = self.acquire_helper().await.map_err(|e| {
                format!(
                    "{name} helper stopped unexpectedly ({}). This MCP connection remains usable; retry the operation or inspect index_status.",
                    e.error_type()
                )
            })?;

            let req_bytes = serde_json::to_vec(&json!({
                "name": name,
                "arguments": arguments,
                "timeout": timeout_secs,
            }))
            .map_err(|e| format!("Failed to encode helper request: {e}"))?;
            if req_bytes.len() + 1 > MAX_FRAME_BYTES {
                helper.stop().await;
                return Err("MCP operation exceeds the helper message size limit.".into());
            }

            let io_res: std::result::Result<String, std::io::Error> = async {
                helper.stdin.write_all(&req_bytes).await?;
                helper.stdin.write_all(b"\n").await?;
                helper.stdin.flush().await?;
                let mut line = String::new();
                let n = helper.stdout.read_line(&mut line).await?;
                if n == 0 || line.len() > MAX_FRAME_BYTES || !line.ends_with('\n') {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "Invalid helper frame",
                    ));
                }
                Ok(line)
            }
            .await;

            match io_res {
                Ok(line) => {
                    let parsed: std::result::Result<Value, _> = serde_json::from_str(&line);
                    match parsed {
                        Ok(val) if val.get("ok").and_then(|v| v.as_bool()).is_some() => {
                            let ok = val["ok"].as_bool().unwrap();
                            let body = if ok {
                                val.get("result")
                            } else {
                                val.get("error")
                            };
                            if let Some(payload) = body
                                && payload.is_object()
                            {
                                helper.used_at = Instant::now();
                                self.idle.lock().await.push(helper);
                                if ok {
                                    Ok(payload.clone())
                                } else {
                                    Err(serde_json::to_string(payload).unwrap_or_default())
                                }
                            } else {
                                helper.stop().await;
                                Err(format!(
                                    "{name} helper stopped unexpectedly (ValueError). This MCP connection remains usable; retry the operation or inspect index_status."
                                ))
                            }
                        }
                        _ => {
                            helper.stop().await;
                            Err(format!(
                                "{name} helper stopped unexpectedly (ValueError). This MCP connection remains usable; retry the operation or inspect index_status."
                            ))
                        }
                    }
                }
                Err(_) => {
                    helper.stop().await;
                    Err(format!(
                        "{name} helper stopped unexpectedly (EndOfStream). This MCP connection remains usable; retry the operation or inspect index_status."
                    ))
                }
            }
        };

        match tokio::time::timeout(deadline, fut).await {
            Ok(res) => res,
            Err(_) => Err(format!(
                "{name} exceeded the {timeout_secs}-second MCP deadline. Its helper was stopped; this MCP connection remains usable. Check sync_index(action='status') before restarting indexing."
            )),
        }
    }
}

/// Redirect native stdout/stderr/stdin to NUL and retain a private duplicated channel
/// so native library or COM output can never corrupt helper JSON frames.
#[cfg(windows)]
fn open_private_channel() -> Result<(std::fs::File, std::fs::File)> {
    use std::os::windows::io::{FromRawHandle, IntoRawHandle};
    use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    use windows::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
    };
    use windows::Win32::System::Threading::GetCurrentProcess;

    unsafe {
        let proc = GetCurrentProcess();
        let orig_in = GetStdHandle(STD_INPUT_HANDLE)
            .map_err(|e| AppError::Other(format!("GetStdHandle(in): {e}")))?;
        let orig_out = GetStdHandle(STD_OUTPUT_HANDLE)
            .map_err(|e| AppError::Other(format!("GetStdHandle(out): {e}")))?;

        let mut dup_in = HANDLE::default();
        let mut dup_out = HANDLE::default();
        DuplicateHandle(proc, orig_in, proc, &mut dup_in, 0, false, DUPLICATE_SAME_ACCESS)
            .map_err(|e| AppError::Other(format!("DuplicateHandle(in): {e}")))?;
        DuplicateHandle(proc, orig_out, proc, &mut dup_out, 0, false, DUPLICATE_SAME_ACCESS)
            .map_err(|e| AppError::Other(format!("DuplicateHandle(out): {e}")))?;

        let nul_in = std::fs::File::open("NUL")?;
        let nul_out = std::fs::OpenOptions::new().write(true).open("NUL")?;
        let nul_err = std::fs::OpenOptions::new().write(true).open("NUL")?;
        let _ = SetStdHandle(STD_INPUT_HANDLE, HANDLE(nul_in.into_raw_handle()));
        let _ = SetStdHandle(STD_OUTPUT_HANDLE, HANDLE(nul_out.into_raw_handle()));
        let _ = SetStdHandle(STD_ERROR_HANDLE, HANDLE(nul_err.into_raw_handle()));

        Ok((
            std::fs::File::from_raw_handle(dup_in.0),
            std::fs::File::from_raw_handle(dup_out.0),
        ))
    }
}

/// Entrypoint for `outlook-rag _tool-worker`.
pub async fn run_tool_worker() -> i32 {
    let _ = process_guard::join_job();

    #[cfg(windows)]
    let (mut reader, mut writer): (Box<dyn BufRead>, Box<dyn Write>) =
        match open_private_channel() {
            Ok((i, o)) => (Box::new(BufReader::new(i)), Box::new(o)),
            Err(_) => (
                Box::new(BufReader::new(std::io::stdin())),
                Box::new(std::io::stdout()),
            ),
        };

    #[cfg(not(windows))]
    let (mut reader, mut writer): (Box<dyn BufRead>, Box<dyn Write>) = (
        Box::new(BufReader::new(std::io::stdin())),
        Box::new(std::io::stdout()),
    );

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let response = if line.len() > MAX_FRAME_BYTES || !line.ends_with('\n') {
                    json!({"ok": false, "error": AppError::value("Invalid helper frame").diagnostic_info()})
                } else {
                    match serde_json::from_str::<Value>(&line) {
                        Ok(req) => {
                            let name = req.get("name").and_then(|v| v.as_str()).unwrap_or("");
                            let args = req
                                .get("arguments")
                                .cloned()
                                .unwrap_or_else(|| Value::Object(Map::new()));
                            let timeout = req
                                .get("timeout")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(30.0);
                            match execute_tool(name, &args, timeout).await {
                                Ok(res) => json!({"ok": true, "result": res}),
                                Err(err) => json!({"ok": false, "error": err.diagnostic_info()}),
                            }
                        }
                        Err(e) => {
                            json!({"ok": false, "error": AppError::from(e).diagnostic_info()})
                        }
                    }
                };
                let mut encoded = serde_json::to_vec(&response).unwrap_or_else(|_| {
                    br#"{"ok":false,"error":{"error_type":"ValueError","error_detail":"Failed to encode response","stack":[]}}"#.to_vec()
                });
                if encoded.len() + 1 > MAX_FRAME_BYTES {
                    encoded = serde_json::to_vec(&json!({
                        "ok": false,
                        "error": AppError::value("Helper response too large").diagnostic_info()
                    }))
                    .unwrap_or_default();
                }
                encoded.push(b'\n');
                if writer.write_all(&encoded).is_err() || writer.flush().is_err() {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    0
}

fn opt_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        _ => Err(AppError::value(format!("{key} must be a string"))),
    }
}

fn opt_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        _ => Err(AppError::value(format!("{key} must be a boolean"))),
    }
}

fn opt_i64(args: &Map<String, Value>, key: &str) -> Result<Option<i64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| AppError::value(format!("{key} must be an integer"))),
        _ => Err(AppError::value(format!("{key} must be an integer"))),
    }
}

fn opt_f64(args: &Map<String, Value>, key: &str) -> Result<Option<f64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .map(Some)
            .ok_or_else(|| AppError::value(format!("{key} must be a number"))),
        _ => Err(AppError::value(format!("{key} must be a number"))),
    }
}

fn opt_str_list(args: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| AppError::value(format!("{key} must be a list of strings")))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
        _ => Err(AppError::value(format!("{key} must be a list of strings"))),
    }
}

/// Shared execution dispatch for all 15 MCP tools (also called by CLI adapters).
pub async fn execute_tool(name: &str, arguments: &Value, timeout: f64) -> Result<Value> {
    let args = arguments
        .as_object()
        .cloned()
        .unwrap_or_default();

    match name {
        "search_emails" => {
            let query = args
                .get("query")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::value("query must be a string"))?
                .to_string();
            let limit = opt_i64(&args, "limit")?.unwrap_or(10);
            if !(1..=50).contains(&limit) {
                return Err(AppError::value(
                    "Provide a query (max 4000 characters), limit 1..50.",
                ));
            }
            let cfg = features::local_config(None)?;
            let params = SearchParams {
                query,
                limit: limit as usize,
                folder: opt_str(&args, "folder")?,
                sender: opt_str(&args, "sender")?,
                since: opt_str(&args, "since")?,
                until: opt_str(&args, "until")?,
                hybrid: opt_bool(&args, "hybrid")?.unwrap_or(true),
                group_by_thread: opt_bool(&args, "group_by_thread")?.unwrap_or(false),
                min_similarity: opt_f64(&args, "min_similarity")?,
                mode: opt_str(&args, "mode")?,
                subject: opt_str(&args, "subject")?,
                recipient: opt_str(&args, "recipient")?,
                cursor: opt_str(&args, "cursor")?,
                has_attachments: opt_bool(&args, "has_attachments")?,
                deduplicate: opt_bool(&args, "deduplicate")?.unwrap_or(true),
            };
            search::search(&cfg, params).await
        }
        "index_status" => {
            let cfg = features::local_config(None)?;
            features::status(&cfg).await
        }
        "list_outlook_sources" => {
            let cfg = features::local_config(None)?;
            let ol = outlook::connect_live_outlook()?;
            features::sources(&cfg, ol.as_ref())
        }
        "get_indexed_mail" => {
            let mail_id = opt_str(&args, "mail_id")?
                .ok_or_else(|| AppError::value("mail_id is required"))?;
            let max_chars = opt_i64(&args, "max_body_chars")?.unwrap_or(10000);
            if max_chars < 0 {
                return Err(AppError::value("max_body_chars must be 0..100000"));
            }
            let cfg = features::local_config(None)?;
            features::get_mail(&cfg, &mail_id, max_chars as usize)
        }
        "get_mail_thread" => {
            let mail_id = opt_str(&args, "mail_id")?
                .ok_or_else(|| AppError::value("mail_id is required"))?;
            let before = opt_i64(&args, "before")?.unwrap_or(3);
            let after = opt_i64(&args, "after")?.unwrap_or(3);
            let max_chars = opt_i64(&args, "max_body_chars")?.unwrap_or(2000);
            if before < 0 || after < 0 || max_chars < 0 {
                return Err(AppError::value(
                    "before/after must be 0..50 and max_body_chars 0..10000",
                ));
            }
            let cfg = features::local_config(None)?;
            features::thread(&cfg, &mail_id, before as usize, after as usize, max_chars as usize)
        }
        "sync_index" => {
            let action = opt_str(&args, "action")?.unwrap_or_else(|| "status".to_string());
            let job_id = opt_str(&args, "job_id")?;
            let folders = opt_str_list(&args, "folders")?;
            let since_days = opt_i64(&args, "since_days")?;
            let reconcile = opt_bool(&args, "reconcile")?.unwrap_or(false);
            let confirmed = opt_bool(&args, "confirmed")?.unwrap_or(false);
            if !matches!(action.as_str(), "plan" | "start" | "status" | "cancel") {
                return Err(AppError::value("action must be plan, start, status or cancel"));
            }
            if action == "plan" || action == "start" {
                if job_id.is_some() {
                    return Err(AppError::value("job_id is only for status/cancel"));
                }
                if action == "plan" {
                    let cfg = features::local_config(None)?;
                    let ol = outlook::connect_live_outlook()?;
                    return sync_planning::plan(&cfg, ol.as_ref(), folders.as_deref(), since_days);
                }
                return start_sync_job_impl(folders.as_deref(), since_days, reconcile, confirmed).await;
            }
            if folders.is_some() || since_days.is_some() || reconcile || confirmed {
                return Err(AppError::value(
                    "folders, since_days and reconcile are only for start",
                ));
            }
            if action == "status" {
                sync_job_status_impl(job_id.as_deref())
            } else {
                let cfg = features::local_config(None)?;
                jobs::cancel(&cfg, job_id.as_deref())
            }
        }
        "start_sync_job" => {
            let folders = opt_str_list(&args, "folders")?;
            let since_days = opt_i64(&args, "since_days")?;
            let reconcile = opt_bool(&args, "reconcile")?.unwrap_or(false);
            let confirmed = opt_bool(&args, "confirmed")?.unwrap_or(false);
            start_sync_job_impl(folders.as_deref(), since_days, reconcile, confirmed).await
        }
        "sync_job_status" => {
            let job_id = opt_str(&args, "job_id")?;
            sync_job_status_impl(job_id.as_deref())
        }
        "cancel_sync_job" => {
            let job_id = opt_str(&args, "job_id")?;
            let cfg = features::local_config(None)?;
            jobs::cancel(&cfg, job_id.as_deref())
        }
        "sync_emails" => {
            let mut cfg = settings::load_config_raw(None)?;
            embeddings::resolve_config_dimensions(&mut cfg, None).await?;
            let ol = outlook::connect_live_outlook()?;
            let req_max_sec = opt_f64(&args, "max_seconds")?.unwrap_or(30.0);
            let bounded_sec = req_max_sec.min((timeout - 5.0).max(1.0));
            let opts = SyncOptions {
                folders: opt_str_list(&args, "folders")?,
                max_emails: opt_i64(&args, "max_emails")?.map(|v| v as usize),
                since_days: opt_i64(&args, "since_days")?.map(|v| v as u32),
                reconcile: opt_bool(&args, "reconcile")?.unwrap_or(false),
                max_total_emails: opt_i64(&args, "max_total_emails")?.map(|v| v as usize),
                max_seconds: Some(bounded_sec),
                max_scanned: opt_i64(&args, "max_scanned")?.map(|v| v as usize),
            };
            sync::sync(&cfg, opts, ol.as_ref(), Arc::new(|| false)).await
        }
        "optimize_index" => {
            let cfg = features::local_config(None)?;
            maintenance::optimize(&cfg).await
        }
        "maintain_index" => {
            let cfg = features::local_config(None)?;
            maintenance::maintain(&cfg).await
        }
        "list_sync_failures" => {
            let limit = opt_i64(&args, "limit")?.unwrap_or(50);
            let offset = opt_i64(&args, "offset")?.unwrap_or(0);
            if limit < 0 || offset < 0 {
                return Err(AppError::value("limit must be 1..200 and offset 0..100000"));
            }
            let folder = opt_str(&args, "folder")?;
            let cfg = features::local_config(None)?;
            features::failures(&cfg, limit as usize, offset as usize, folder.as_deref())
        }
        "retry_failed_emails" => {
            let mail_ids = opt_str_list(&args, "mail_ids")?
                .ok_or_else(|| AppError::value("mail_ids is required"))?;
            let req_max_sec = opt_f64(&args, "max_seconds")?.unwrap_or(30.0);
            let bounded_sec = req_max_sec.min((timeout - 5.0).max(1.0));
            let mut cfg = settings::load_config_raw(None)?;
            embeddings::resolve_config_dimensions(&mut cfg, None).await?;
            let ol = outlook::connect_live_outlook()?;
            features::retry_failed(&cfg, ol.as_ref(), &mail_ids, bounded_sec).await
        }
        "get_sync_progress" => {
            let cfg = features::local_config(None)?;
            features::progress(&cfg)
        }
        other => Err(AppError::value(format!("Unknown MCP tool: {other}"))),
    }
}

pub async fn start_sync_job_impl(
    folders: Option<&[String]>,
    since_days: Option<i64>,
    reconcile: bool,
    confirmed: bool,
) -> Result<Value> {
    let local_cfg = features::local_config(None)?;
    let ol = outlook::connect_live_outlook()?;
    let preview = sync_planning::plan(&local_cfg, ol.as_ref(), folders, since_days)?;
    if !confirmed || since_days.is_none() {
        return Ok(preview);
    }
    let mut cfg = settings::load_config_raw(None)?;
    embeddings::resolve_config_dimensions(&mut cfg, None).await?;

    let selection_val = preview.get("selection").cloned().unwrap_or(json!("auto"));
    let selection = coverage::parse_folder_selection_value(&selection_val)?;
    let approved_folders: Vec<String> = match &selection {
        FolderSelection::Auto(_) => vec!["auto".to_string()],
        FolderSelection::List(list) => list.clone(),
    };
    let preflight = preview
        .get("previews")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .cloned();

    let mut result = jobs::start(
        &cfg,
        ol.as_ref(),
        Some(&approved_folders),
        since_days,
        reconcile,
        preflight,
    )?;

    if let Some(obj) = result.as_object_mut() {
        obj.insert("scope_matches_request".into(), Value::Bool(true));
        if obj.get("reused_existing_job").and_then(|v| v.as_bool()) == Some(true) {
            let scope_known = obj
                .get("scope_known")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let old = obj.get("options").and_then(|v| v.as_object());
            let matches = scope_known
                && old.is_some_and(|o| {
                    let old_f = o
                        .get("folders")
                        .and_then(|v| coverage::parse_folder_selection_value(v).ok());
                    let old_days = o.get("since_days").and_then(|v| v.as_i64());
                    let old_rec = o
                        .get("reconcile")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    old_f.as_ref() == Some(&selection)
                        && old_days == since_days
                        && old_rec == reconcile
                });
            obj.insert("scope_matches_request".into(), Value::Bool(matches));
            if !matches {
                obj.insert(
                    "scope_warning".into(),
                    Value::String(
                        "The existing job retains its original scope; the requested period was NOT applied. Report this and discuss stopping it before starting the requested scope.".into(),
                    ),
                );
            }
        }
    }
    Ok(result)
}

pub fn sync_job_status_impl(job_id: Option<&str>) -> Result<Value> {
    let cfg = features::local_config(None)?;
    let mut result = jobs::status(&cfg, job_id)?;
    let Some(obj) = result.as_object_mut() else {
        return Ok(result);
    };
    if obj.get("scope_known").and_then(|v| v.as_bool()) == Some(false) {
        obj.insert("folder_progress".into(), json!([]));
        obj.insert("time_estimate".into(), sync_planning::estimate(&[], None, None));
        return Ok(result);
    }
    let mut scope_cfg = cfg.clone();
    if let Some(opts) = obj.get("options").and_then(|v| v.as_object()) {
        if let Some(f) = opts.get("folders")
            && !f.is_null()
            && let Ok(sel) = coverage::parse_folder_selection_value(f)
        {
            scope_cfg.folders = sel;
        }
        if let Some(days) = opts.get("since_days").and_then(|v| v.as_u64()) {
            scope_cfg.progress_since_days = Some(days as u32);
        } else {
            scope_cfg.progress_since_days = Some(cfg.since_days);
        }
    } else {
        scope_cfg.progress_since_days = Some(cfg.since_days);
    }
    let mut preflight_totals: HashMap<String, Option<u64>> = HashMap::new();
    if let Some(counts) = obj
        .get("preflight")
        .and_then(|p| p.get("folder_counts"))
        .and_then(|v| v.as_array())
    {
        for row in counts {
            if let Some(fname) = row.get("folder").and_then(|v| v.as_str()) {
                let est = row.get("source_items_estimate").and_then(|v| v.as_u64());
                preflight_totals.insert(fname.to_string(), est);
            }
        }
    }
    scope_cfg.progress_totals = preflight_totals;

    let fp = features::progress(&scope_cfg)?
        .get("folders")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let eta = sync_planning::estimate(&fp, None, None);
    obj.insert("folder_progress".into(), Value::Array(fp));
    obj.insert("time_estimate".into(), eta);
    Ok(result)
}
