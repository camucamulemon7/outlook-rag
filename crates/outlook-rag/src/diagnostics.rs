//! Bounded worker diagnostics that never persist raw exception text, mail, or secrets.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde_json::{Map, Value};

use crate::error::{AppError, Result};
use crate::pyjson;
use crate::settings::Config;

pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

pub fn log_path_for_dir(data_dir: &Path, job_id: &str) -> Result<PathBuf> {
    if !pyjson::is_job_id(job_id) {
        return Err(AppError::value("Invalid job_id"));
    }
    Ok(data_dir.join("jobs").join(format!("{job_id}.log")))
}

pub fn log_path(cfg: &Config, job_id: &str) -> Result<PathBuf> {
    log_path_for_dir(Path::new(&cfg.data_dir), job_id)
}

pub fn append(cfg: &Config, job_id: &str, event: &str, extra: Map<String, Value>) {
    append_dir(Path::new(&cfg.data_dir), job_id, event, extra);
}

pub fn append_dir(data_dir: &Path, job_id: &str, event: &str, extra: Map<String, Value>) {
    let Ok(path) = log_path_for_dir(data_dir, job_id) else {
        return;
    };
    let mut obj = Map::new();
    obj.insert("at".to_string(), Value::String(Utc::now().to_rfc3339()));
    obj.insert("event".to_string(), Value::String(event.to_string()));
    for (k, v) in extra {
        obj.insert(k, v);
    }
    let Ok(line) = serde_json::to_string(&Value::Object(obj)) else {
        return;
    };
    let _ = (|| -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Ok(meta) = fs::metadata(&path)
            && meta.len() > MAX_LOG_BYTES
            && let Ok(mut file) = fs::File::open(&path)
        {
            let offset = -(MAX_LOG_BYTES as i64 / 2);
            if file.seek(SeekFrom::End(offset)).is_ok() {
                let mut buf = Vec::new();
                if file.read_to_end(&mut buf).is_ok() {
                    let tail = match buf.iter().position(|&b| b == b'\n') {
                        Some(pos) => &buf[pos + 1..],
                        None => &buf[..],
                    };
                    let _ = fs::write(&path, tail);
                }
            }
        }
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        writeln!(file, "{line}")?;
        Ok(())
    })();
}

pub fn recent(cfg: &Config, job_id: &str) -> Vec<String> {
    let Ok(path) = log_path(cfg, job_id) else {
        return Vec::new();
    };
    let Ok(mut file) = fs::File::open(&path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let start = meta.len().saturating_sub(65536);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let lines: Vec<String> = text.lines().map(String::from).collect();
    if lines.len() > 20 {
        lines[lines.len() - 20..].to_vec()
    } else {
        lines
    }
}

pub fn prune(cfg: &Config, active_job_id: Option<&str>, days: u64) -> usize {
    let jobs_dir = Path::new(&cfg.data_dir).join("jobs");
    let Ok(entries) = fs::read_dir(&jobs_dir) else {
        return 0;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cutoff = now.saturating_sub(days * 86400);
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("log") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        if !pyjson::is_job_id(stem) || active_job_id == Some(stem) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
            && dur.as_secs() < cutoff
            && fs::remove_file(&path).is_ok()
        {
            removed += 1;
        }
    }
    removed
}
