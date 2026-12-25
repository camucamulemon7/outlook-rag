//! Stable index placement; Outlook is consulted only before a new sync.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::database::acquire_file_lock;
use crate::error::{AppError, Result};
use crate::jobs;
use crate::outlook::OutlookBackend;
use crate::pyjson;
use crate::settings::Config;

pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE")
            && !p.is_empty()
        {
            return PathBuf::from(p);
        }
    }
    if let Ok(p) = std::env::var("HOME")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    PathBuf::from(".")
}

pub fn local_root() -> PathBuf {
    if let Ok(val) = std::env::var("LOCALAPPDATA")
        && !val.is_empty()
    {
        return PathBuf::from(val);
    }
    home_dir().join("AppData").join("Local")
}

pub fn default_root() -> PathBuf {
    home_dir()
        .join("Documents")
        .join("Outlookファイル")
        .join("outlook-rag")
}

pub fn fallback_root() -> PathBuf {
    local_root().join("outlook-rag").join("indexes")
}

/// Detect OneDrive paths so users are warned without silently relocating indexes.
pub fn warnings(cfg: &Config) -> Vec<String> {
    let dir = std::fs::canonicalize(&cfg.data_dir).unwrap_or_else(|_| PathBuf::from(&cfg.data_dir));
    let dir_str = strip_verbatim(&dir);
    for env_name in ["OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        if let Ok(val) = std::env::var(env_name)
            && !val.is_empty()
        {
            let od = std::fs::canonicalize(&val).unwrap_or_else(|_| PathBuf::from(&val));
            let od_str = strip_verbatim(&od);
            if path_is_relative_to_ci(&dir_str, &od_str) {
                return vec![
                    "Index is inside OneDrive: email text and vectors may be cloud-synced. Choose a local DATA_ROOT for new indexes or use backup/restore to relocate this index.".to_string(),
                ];
            }
        }
    }
    for comp in dir.components() {
        let part = comp.as_os_str().to_string_lossy().to_lowercase();
        if part == "onedrive" || part.starts_with("onedrive - ") {
            return vec![
                "Index path appears to be inside OneDrive. Check folder synchronization before indexing email.".to_string(),
            ];
        }
    }
    Vec::new()
}

fn strip_verbatim(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

fn path_is_relative_to_ci(path: &str, base: &str) -> bool {
    #[cfg(windows)]
    {
        let p = path.replace('/', "\\").to_lowercase();
        let b = base.replace('/', "\\").trim_end_matches('\\').to_lowercase();
        p == b || p.starts_with(&format!("{b}\\"))
    }
    #[cfg(not(windows))]
    {
        let b = base.trim_end_matches('/');
        path == b || path.starts_with(&format!("{b}/"))
    }
}

pub fn remembered_root(path: &Path) -> Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    let read = || -> Result<PathBuf> {
        let text = std::fs::read_to_string(path)?;
        let val: Value = serde_json::from_str(&text)?;
        let version = val.get("version").and_then(|v| v.as_i64());
        let root_str = val.get("index_root").and_then(|v| v.as_str());
        match (version, root_str) {
            (Some(1), Some(r)) => {
                let root = PathBuf::from(r);
                if !root.is_absolute() {
                    return Err(AppError::value("Invalid location"));
                }
                Ok(root)
            }
            _ => Err(AppError::value("Invalid location")),
        }
    };
    read().map(Some).map_err(|_| {
        AppError::value(
            "Cannot read saved index location; repair the location file or set OUTLOOK_RAG_DATA_ROOT.",
        )
    })
}

/// Match Python `os.path.normcase(str(config_path))` on Windows vs POSIX.
fn normcase(path: &Path) -> String {
    let s = strip_verbatim(path);
    #[cfg(windows)]
    {
        s.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s
    }
}

pub fn configure(cfg: &mut Config, config_path: &Path, from_file: bool) -> Result<Vec<PathBuf>> {
    if let Some(ref root) = cfg.data_root {
        cfg.explicit_data_root = true;
        return Ok(vec![PathBuf::from(root)]);
    }
    let scope = if from_file {
        normcase(config_path)
    } else {
        "environment".to_string()
    };
    let digest = &pyjson::sha256_hex(&scope)[..16];
    let location = local_root()
        .join("outlook-rag")
        .join("locations")
        .join(format!("{digest}.json"));
    cfg.index_location_file = Some(location.to_string_lossy().into_owned());
    if let Some(root) = remembered_root(&location)? {
        Ok(vec![root])
    } else {
        Ok(vec![
            fallback_root(),
            default_root(),
            local_root().join("outlook-rag"),
        ])
    }
}

const RESERVED_WIN_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Windows-safe `<model>-<dimensions>d-<settings-id>` folder name matching Python `paths.index_name`.
pub fn index_name(cfg: &Config) -> Result<(String, String)> {
    let identity = cfg.index_identity()?;
    let digest = pyjson::sha256_hex(&identity)[..12].to_string();
    let replaced: String = cfg
        .model
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (c as u32) <= 0x1F
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = replaced.trim_matches([' ', '.']);
    let truncated = pyjson::truncate_chars(trimmed, 80).trim_end_matches([' ', '.']);
    let mut model = if truncated.is_empty() {
        "model".to_string()
    } else {
        truncated.to_string()
    };
    let stem = model.split('.').next().unwrap_or("").to_uppercase();
    if RESERVED_WIN_NAMES.contains(&stem.as_str()) {
        model = format!("model_{model}");
    }
    let dims = match cfg.dimensions {
        Some(_) => cfg.vector_dimensions()?.to_string(),
        None => "auto".to_string(),
    };
    Ok((format!("{model}-{dims}d-{digest}"), digest))
}

pub fn has_index(folder: &Path) -> bool {
    if folder.join("metadata.sqlite").is_file() {
        return true;
    }
    let jobs_dir = folder.join("jobs");
    if let Ok(entries) = std::fs::read_dir(&jobs_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.ends_with(".config.json")
            {
                return true;
            }
        }
    }
    false
}

pub fn select(cfg: &mut Config, roots: &[PathBuf]) -> Result<()> {
    let (name, digest) = index_name(cfg)?;
    let mut candidates = Vec::with_capacity(roots.len() * 2);
    for root in roots {
        candidates.push(root.join(&name));
        candidates.push(root.join(&digest));
    }
    let chosen = candidates
        .iter()
        .find(|p| has_index(p))
        .or_else(|| candidates.first())
        .cloned()
        .ok_or_else(|| AppError::value("No candidate index roots available"))?;
    let directory = chosen.to_string_lossy().into_owned();
    cfg.data_dir = directory.clone();
    cfg.selected_data_dir = Some(directory);
    cfg.index_roots = roots
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    Ok(())
}

/// Choose index location once before creating a new DB; never moves an existing DB.
pub fn prepare(cfg: &mut Config, outlook: &dyn OutlookBackend) -> Result<()> {
    if !cfg.automatic_data_dir || cfg.explicit_data_root {
        return Ok(());
    }
    if cfg.selected_data_dir.as_deref() != Some(cfg.data_dir.as_str()) {
        return Ok(());
    }
    let location = PathBuf::from(
        cfg.index_location_file
            .as_deref()
            .ok_or_else(|| AppError::value("Index location file not configured"))?,
    );
    if let Some(parent) = location.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock_path = PathBuf::from(format!("{}.lock", location.to_string_lossy()));
    let _guard = acquire_file_lock(&lock_path, std::time::Duration::from_secs(30))?;

    let saved = remembered_root(&location)?;
    let roots = match &saved {
        Some(r) => vec![r.clone()],
        None => vec![
            fallback_root(),
            default_root(),
            local_root().join("outlook-rag"),
        ],
    };
    let mut probe = cfg.clone();
    select(&mut probe, &roots)?;

    let root = if has_index(Path::new(&probe.data_dir)) {
        Path::new(&probe.data_dir)
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| AppError::value("Invalid index directory"))?
    } else if let Some(ref s) = saved {
        s.clone()
    } else {
        let parents = connected_pst_directories(outlook)?;
        if parents.len() > 1 {
            return Err(AppError::value(
                "Connected PSTs are in multiple directories. Set OUTLOOK_RAG_DATA_ROOT to one directory (for example D:\\Mail\\outlook-rag), then retry. No index was created.",
            ));
        }
        if let Some(first) = parents.first() {
            first.join("outlook-rag")
        } else {
            fallback_root()
        }
    };

    std::fs::create_dir_all(&root)?;
    if saved.as_ref() != Some(&root) {
        jobs::atomic_write_json(
            &location,
            &json!({"version": 1, "index_root": root.to_string_lossy()}),
        )?;
    }
    select(cfg, &[root])?;
    Ok(())
}

pub fn connected_pst_directories(outlook: &dyn OutlookBackend) -> Result<Vec<PathBuf>> {
    let raw_paths = outlook.connected_pst_paths()?;
    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for raw in raw_paths {
        if raw.to_lowercase().ends_with(".pst") {
            let p = PathBuf::from(&raw);
            if !p.is_absolute() {
                return Err(AppError::value(
                    "Outlook returned a relative PST path; set OUTLOOK_RAG_DATA_ROOT.",
                ));
            }
            if let Some(parent) = p.parent() {
                let pb = parent.to_path_buf();
                if seen.insert(pb.clone()) {
                    dirs.push(pb);
                }
            }
        }
    }
    Ok(dirs)
}
