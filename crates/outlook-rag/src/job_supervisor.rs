//! Detached watchdog supervisor (`outlook-rag _job-supervisor`) outside the worker's COM/native process.
//! Enforces idle heartbeat timeouts and bounded cancellation grace periods via Windows Job Objects.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

use crate::diagnostics;
use crate::error::{AppError, Result};
use crate::jobs;
use crate::process_guard;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Receive env map from parent over Windows Named Pipe (`\\.\pipe\outlook-rag-...`) with authkey check.
#[cfg(windows)]
pub fn receive_env_from_pipe(pipe_name: &str, expected_authkey: &str) -> Result<HashMap<String, String>> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED};
    use windows::Win32::Storage::FileSystem::{PIPE_ACCESS_DUPLEX, ReadFile};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::core::PCWSTR;

    let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle = CreateNamedPipeW(
            PCWSTR(wide.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            65536,
            65536,
            15_000,
            None,
        );
        if handle.is_invalid() {
            return Err(AppError::Other("CreateNamedPipeW failed".into()));
        }

        let res = (|| -> Result<HashMap<String, String>> {
            if let Err(e) = ConnectNamedPipe(handle, None)
                && e.code() != ERROR_PIPE_CONNECTED.to_hresult()
            {
                return Err(AppError::Other(format!("ConnectNamedPipe failed: {e}")));
            }
            let mut len_buf = [0u8; 4];
            let mut read = 0u32;
            ReadFile(handle, Some(&mut len_buf), Some(&mut read), None)
                .map_err(|e| AppError::Other(format!("Pipe header read failed: {e}")))?;
            if read != 4 {
                return Err(AppError::value("Truncated pipe header"));
            }
            let total_len = u32::from_le_bytes(len_buf) as usize;
            if total_len > 4 * 1024 * 1024 {
                return Err(AppError::value("Pipe payload too large"));
            }
            let mut payload = vec![0u8; total_len];
            let mut offset = 0usize;
            while offset < total_len {
                let mut chunk_read = 0u32;
                ReadFile(
                    handle,
                    Some(&mut payload[offset..]),
                    Some(&mut chunk_read),
                    None,
                )
                .map_err(|e| AppError::Other(format!("Pipe payload read failed: {e}")))?;
                if chunk_read == 0 {
                    return Err(AppError::value("Unexpected EOF on environment pipe"));
                }
                offset += chunk_read as usize;
            }
            let parsed: Value = serde_json::from_slice(&payload)?;
            let got_key = parsed
                .get("authkey")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if got_key != expected_authkey {
                return Err(AppError::Permission("Pipe authentication failed".into()));
            }
            let env_obj = parsed
                .get("env")
                .and_then(|v| v.as_object())
                .ok_or_else(|| AppError::value("Invalid pipe env payload"))?;
            let mut env = HashMap::with_capacity(env_obj.len());
            for (k, v) in env_obj {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.to_string());
                }
            }
            let _ = std::ptr::null::<c_void>();
            Ok(env)
        })();
        let _ = CloseHandle(handle);
        res
    }
}

#[cfg(not(windows))]
pub fn receive_env_from_pipe(_pipe_name: &str, _expected_authkey: &str) -> Result<HashMap<String, String>> {
    Err(AppError::Other("Named pipe env transfer is Windows-only".into()))
}

/// Supervise the detached `_job-worker` child process with idle heartbeat and cancellation watchdogs.
pub fn supervise(
    config_path: &Path,
    job_id: &str,
    pipe: Option<&str>,
    authkey: Option<&str>,
) -> i32 {
    let snapshot = fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    let data_dir = snapshot
        .parent()
        .and_then(|p| p.parent())
        .unwrap_or_else(|| Path::new("."));
    diagnostics::append_dir(data_dir, job_id, "bootstrap_started", Map::new());

    let run = || -> Result<i32> {
        let mut child_env: HashMap<String, String> = if let (Some(p), Some(k)) = (pipe, authkey) {
            receive_env_from_pipe(p, k)?
        } else {
            std::env::vars().collect()
        };
        child_env.insert(
            "OUTLOOK_RAG_CONFIG".into(),
            snapshot.to_string_lossy().into_owned(),
        );

        let raw = fs::read_to_string(&snapshot)?;
        let cfg_val: Value = serde_json::from_str(&raw)?;
        let sync_max = cfg_val
            .get("sync_max_seconds")
            .and_then(|v| v.as_f64())
            .unwrap_or(30.0);
        let timeout = match cfg_val.get("worker_timeout_seconds") {
            Some(v) if !v.is_null() => {
                let f = v
                    .as_f64()
                    .ok_or_else(|| AppError::value("worker_timeout_seconds must be 1..7200"))?;
                if !f.is_finite() || !(1.0..=7200.0).contains(&f) {
                    return Err(AppError::value("worker_timeout_seconds must be 1..7200"));
                }
                f
            }
            _ => 60.0f64.max(sync_max + 30.0),
        };
        let cancel_grace = 10.0f64.min(timeout);

        let jobs_dir = snapshot.parent().unwrap_or_else(|| Path::new("."));
        let record_path = jobs_dir.join(format!("{job_id}.job.json"));
        let flag_path = jobs_dir.join(format!("{job_id}.cancel"));

        let mut job_guard = Some(process_guard::create_kill_on_close_job()?);
        if let Some(ref g) = job_guard
            && !g.name.is_empty()
        {
            child_env.insert(process_guard::JOB_ENV.into(), g.name.clone());
        }

        let exe = std::env::current_exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("--config")
            .arg(&snapshot)
            .arg("_job-worker")
            .arg(job_id)
            .env_clear()
            .envs(&child_env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        let mut child = cmd.spawn()?;
        if let Some(ref g) = job_guard {
            let _ = process_guard::attach_pid(g, child.id());
        }

        let mut heartbeat = Instant::now();
        let mut last_update: Option<f64> = None;
        let mut cancelled_at: Option<Instant> = None;

        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status.code().unwrap_or(0));
            }
            let now = Instant::now();
            if let Ok(rec_raw) = fs::read_to_string(&record_path)
                && let Ok(rec_val) = serde_json::from_str::<Value>(&rec_raw)
                && let Some(upd) = rec_val.get("updated_at").and_then(|v| v.as_f64())
                && last_update != Some(upd)
            {
                last_update = Some(upd);
                heartbeat = now;
            }
            if flag_path.exists() && cancelled_at.is_none() {
                cancelled_at = Some(now);
            }

            let cancel_expired = cancelled_at
                .is_some_and(|t| now.duration_since(t).as_secs_f64() >= cancel_grace);
            let idle_expired = now.duration_since(heartbeat).as_secs_f64() >= timeout;

            if cancel_expired || idle_expired {
                // Pending user stop always finishes as cancelled even if idle deadline fired first.
                let cancelled = cancelled_at.is_some();
                job_guard.take(); // Drops Windows Job Object -> kills worker + all descendants
                let _ = child.kill();
                let _ = child.wait();

                if let Ok(rec_raw) = fs::read_to_string(&record_path)
                    && let Ok(Value::Object(mut rec)) = serde_json::from_str::<Value>(&rec_raw)
                {
                    let state = rec.get("state").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(state, "starting" | "running" | "waiting" | "interrupted") {
                        let reason = if cancelled {
                            "cancel_timeout"
                        } else {
                            "worker_timeout"
                        };
                        let final_state = if cancelled { "cancelled" } else { "failed" };
                        let ts = now_secs();
                        rec.insert("state".into(), Value::String(final_state.into()));
                        rec.insert("reason".into(), Value::String(reason.into()));
                        rec.insert("forced_stop".into(), Value::Bool(true));
                        rec.insert("updated_at".into(), json!(ts));
                        rec.insert("finished_at".into(), json!(ts));
                        if !cancelled {
                            rec.insert("error_type".into(), Value::String("TimeoutError".into()));
                            rec.insert(
                                "error_detail".into(),
                                Value::String(
                                    "Sync worker stopped responding; committed mail and checkpoints were retained. Start a new job to resume.".into(),
                                ),
                            );
                        }
                        let _ = jobs::atomic_write_json(&record_path, &Value::Object(rec));
                        let mut ev = Map::new();
                        ev.insert("state".into(), Value::String(final_state.into()));
                        ev.insert("reason".into(), Value::String(reason.into()));
                        diagnostics::append_dir(data_dir, job_id, "worker_watchdog_stopped", ev);
                    }
                }
                return Ok(if cancelled { 0 } else { 1 });
            }

            std::thread::sleep(Duration::from_millis(100));
        }
    };

    match run() {
        Ok(code) => code,
        Err(err) => {
            let info = err.diagnostic_info();
            let mut extra = Map::new();
            if let Some(obj) = info.as_object() {
                for (k, v) in obj {
                    extra.insert(k.clone(), v.clone());
                }
            }
            diagnostics::append_dir(data_dir, job_id, "bootstrap_failed", extra);
            let record_path = snapshot
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(format!("{job_id}.job.json"));
            if let Ok(rec_raw) = fs::read_to_string(&record_path)
                && let Ok(Value::Object(mut rec)) = serde_json::from_str::<Value>(&rec_raw)
            {
                let state = rec.get("state").and_then(|v| v.as_str()).unwrap_or("");
                if matches!(state, "starting" | "running" | "waiting") {
                    let ts = now_secs();
                    rec.insert("state".into(), Value::String("failed".into()));
                    rec.insert("error_type".into(), Value::String(err.error_type().into()));
                    rec.insert(
                        "error_detail".into(),
                        Value::String(err.diagnostic_detail()),
                    );
                    rec.insert("updated_at".into(), json!(ts));
                    rec.insert("finished_at".into(), json!(ts));
                    let _ = jobs::atomic_write_json(&record_path, &Value::Object(rec));
                }
            }
            1
        }
    }
}
