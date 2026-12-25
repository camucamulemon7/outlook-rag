//! Configuration parsing, validation, credentials (env + Windows DPAPI), and index identity.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::coverage;
use crate::error::{AppError, Result};
use crate::paths;
use crate::pyjson;

pub const QUERY_INSTRUCTION: &str =
    "Retrieve email passages relevant to the user's question, including paraphrases and related concepts.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FolderSelection {
    Auto(String), // "auto"
    List(Vec<String>),
}

impl FolderSelection {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto(s) if s == "auto")
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Auto(_) => Value::String("auto".to_string()),
            Self::List(list) => Value::Array(list.iter().map(|s| Value::String(s.clone())).collect()),
        }
    }

    pub fn as_slice(&self) -> Option<&[String]> {
        match self {
            Self::List(v) => Some(v.as_slice()),
            Self::Auto(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub embedding_url: String,
    pub model: String,
    pub dimensions: Option<usize>,
    pub storage_dimensions: Option<usize>,
    pub embedding_request_dimensions: usize,
    pub data_dir: String,
    pub data_root: Option<String>,
    pub mcp_tool_profile: String,
    pub mcp_tool_timeout_seconds: f64,
    pub key_file: String,
    pub api_key_env: String,
    pub folders: FolderSelection,
    pub since_days: u32,
    pub exclude_system_folders: bool,
    pub excluded_folders: Vec<String>,
    pub embedding_batch_size: usize,
    pub embedding_concurrent_requests: usize,
    pub embedding_max_batch_chars: usize,
    pub embedding_encoding_format: String,
    pub sync_batch_emails: usize,
    pub sync_prefetch_emails: usize,
    pub sync_max_emails: usize,
    pub sync_max_total_emails: usize,
    pub sync_max_seconds: f64,
    pub sync_max_scanned: usize,
    pub sync_retry_limit: usize,
    pub worker_timeout_seconds: Option<u64>,
    pub query_cache_size: usize,
    pub search_candidates: usize,
    pub rrf_k: usize,
    pub semantic_weight: f64,
    pub lexical_weight: f64,
    pub search_mode: String,
    pub search_nprobes: Option<usize>,
    pub search_ef: Option<usize>,
    pub ann_num_partitions: Option<usize>,
    pub search_exact: bool,
    pub index_attachments: bool,
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    pub text_cleaning_version: u8,
    pub warmup_on_start: bool,
    pub query_instruction: Option<String>,
    pub query_prefix: Option<String>,
    pub document_prefix: Option<String>,
    pub model_revision: Option<String>,
    // Internal placement metadata (never written to job snapshots)
    pub automatic_data_dir: bool,
    pub explicit_data_root: bool,
    pub index_location_file: Option<String>,
    pub selected_data_dir: Option<String>,
    pub index_roots: Vec<String>,
    // Optional progress scoping overrides (used internally by sync_job_status)
    pub progress_since_days: Option<u32>,
    pub progress_totals: HashMap<String, Option<u64>>,
}

impl Default for Config {
    fn default() -> Self {
        let local_root = paths::local_root();
        Self {
            embedding_url: "http://localhost:8080/api/v1/embeddings".to_string(),
            model: String::new(),
            dimensions: None,
            storage_dimensions: None,
            embedding_request_dimensions: 0,
            data_dir: paths::default_root().join("pending").to_string_lossy().into_owned(),
            data_root: None,
            mcp_tool_profile: "standard".to_string(),
            mcp_tool_timeout_seconds: 30.0,
            key_file: local_root
                .join("outlook-rag")
                .join("api-key.dpapi")
                .to_string_lossy()
                .into_owned(),
            api_key_env: "OUTLOOK_RAG_API_KEY".to_string(),
            folders: FolderSelection::Auto("auto".to_string()),
            since_days: 0,
            exclude_system_folders: true,
            excluded_folders: Vec::new(),
            embedding_batch_size: 8,
            embedding_concurrent_requests: 2,
            embedding_max_batch_chars: 24000,
            embedding_encoding_format: "float".to_string(),
            sync_batch_emails: 16,
            sync_prefetch_emails: 16,
            sync_max_emails: 200,
            sync_max_total_emails: 200,
            sync_max_seconds: 30.0,
            sync_max_scanned: 2000,
            sync_retry_limit: 10,
            worker_timeout_seconds: None,
            query_cache_size: 256,
            search_candidates: 100,
            rrf_k: 60,
            semantic_weight: 1.0,
            lexical_weight: 1.0,
            search_mode: "hybrid".to_string(),
            search_nprobes: None,
            search_ef: None,
            ann_num_partitions: None,
            search_exact: false,
            index_attachments: false,
            chunk_size: 1600,
            chunk_overlap: 200,
            text_cleaning_version: 2,
            warmup_on_start: true,
            query_instruction: None,
            query_prefix: None,
            document_prefix: None,
            model_revision: None,
            automatic_data_dir: true,
            explicit_data_root: false,
            index_location_file: None,
            selected_data_dir: None,
            index_roots: Vec::new(),
            progress_since_days: None,
            progress_totals: HashMap::new(),
        }
    }
}

impl Config {
    /// Effective query instruction (defaults to Qwen3 retrieval instruction when model contains `qwen3-embedding`).
    pub fn effective_query_instruction(&self) -> &str {
        if let Some(ref instr) = self.query_instruction {
            instr.as_str()
        } else if self.model.to_lowercase().contains("qwen3-embedding") {
            QUERY_INSTRUCTION
        } else {
            ""
        }
    }

    /// Stored vector dimension (matches Python `settings.vector_dimensions`).
    pub fn vector_dimensions(&self) -> Result<usize> {
        let dims = self
            .dimensions
            .ok_or_else(|| AppError::value("Configuration requires dimensions."))?;
        let storage = self.storage_dimensions.unwrap_or(dims);
        if storage < 1 || storage > dims {
            return Err(AppError::value(
                "storage_dimensions must be 1..dimensions. Reduction requires an MRL-compatible model.",
            ));
        }
        Ok(storage)
    }

    /// Canonical index identity JSON matching Python `settings.index_identity` byte-for-byte.
    pub fn index_identity(&self) -> Result<String> {
        let mut obj = Map::new();
        obj.insert("model".to_string(), Value::String(self.model.clone()));
        obj.insert(
            "dimensions".to_string(),
            match self.dimensions {
                Some(d) => json!(d),
                None => Value::Null,
            },
        );
        obj.insert(
            "instruction".to_string(),
            Value::String(self.effective_query_instruction().to_string()),
        );
        obj.insert(
            "chunk_version".to_string(),
            json!(self.text_cleaning_version),
        );
        if let Some(dims) = self.dimensions {
            let vdims = self.vector_dimensions()?;
            if vdims != dims {
                obj.insert("storage_dimensions".to_string(), json!(vdims));
            }
        }
        if let Some(ref qp) = self.query_prefix {
            obj.insert("query_prefix".to_string(), Value::String(qp.clone()));
        }
        if let Some(ref dp) = self.document_prefix {
            obj.insert("document_prefix".to_string(), Value::String(dp.clone()));
        }
        if self.chunk_size != 1600 {
            obj.insert("chunk_size".to_string(), json!(self.chunk_size));
        }
        if self.chunk_overlap != 200 {
            obj.insert("chunk_overlap".to_string(), json!(self.chunk_overlap));
        }
        if let Some(ref rev) = self.model_revision
            && !rev.is_empty()
        {
            obj.insert("model_revision".to_string(), Value::String(rev.clone()));
        }
        if self.index_attachments {
            obj.insert("attachment_extraction_version".to_string(), json!(1));
        }
        Ok(pyjson::dumps(&Value::Object(obj), true, true))
    }

    /// Serialize credential-free snapshot for `<data_dir>/jobs/<job_id>.config.json`.
    pub fn to_job_snapshot(&self) -> Value {
        let mut map = Map::new();
        map.insert("embedding_url".into(), json!(self.embedding_url));
        map.insert("model".into(), json!(self.model));
        if let Some(d) = self.dimensions {
            map.insert("dimensions".into(), json!(d));
        }
        if let Some(sd) = self.storage_dimensions {
            map.insert("storage_dimensions".into(), json!(sd));
        }
        if self.embedding_request_dimensions > 0 {
            map.insert(
                "embedding_request_dimensions".into(),
                json!(self.embedding_request_dimensions),
            );
        }
        map.insert("data_dir".into(), json!(self.data_dir));
        if let Some(ref dr) = self.data_root {
            map.insert("data_root".into(), json!(dr));
        }
        map.insert("mcp_tool_profile".into(), json!(self.mcp_tool_profile));
        map.insert(
            "mcp_tool_timeout_seconds".into(),
            json!(self.mcp_tool_timeout_seconds),
        );
        map.insert("key_file".into(), json!(self.key_file));
        map.insert("api_key_env".into(), json!(self.api_key_env));
        map.insert("folders".into(), self.folders.to_json());
        map.insert("since_days".into(), json!(self.since_days));
        map.insert(
            "exclude_system_folders".into(),
            json!(self.exclude_system_folders),
        );
        map.insert("excluded_folders".into(), json!(self.excluded_folders));
        map.insert(
            "embedding_batch_size".into(),
            json!(self.embedding_batch_size),
        );
        map.insert(
            "embedding_concurrent_requests".into(),
            json!(self.embedding_concurrent_requests),
        );
        map.insert(
            "embedding_max_batch_chars".into(),
            json!(self.embedding_max_batch_chars),
        );
        map.insert(
            "embedding_encoding_format".into(),
            json!(self.embedding_encoding_format),
        );
        map.insert("sync_batch_emails".into(), json!(self.sync_batch_emails));
        map.insert(
            "sync_prefetch_emails".into(),
            json!(self.sync_prefetch_emails),
        );
        map.insert("sync_max_emails".into(), json!(self.sync_max_emails));
        map.insert(
            "sync_max_total_emails".into(),
            json!(self.sync_max_total_emails),
        );
        map.insert("sync_max_seconds".into(), json!(self.sync_max_seconds));
        map.insert("sync_max_scanned".into(), json!(self.sync_max_scanned));
        map.insert("sync_retry_limit".into(), json!(self.sync_retry_limit));
        if let Some(wt) = self.worker_timeout_seconds {
            map.insert("worker_timeout_seconds".into(), json!(wt));
        }
        map.insert("query_cache_size".into(), json!(self.query_cache_size));
        map.insert("search_candidates".into(), json!(self.search_candidates));
        map.insert("rrf_k".into(), json!(self.rrf_k));
        map.insert("semantic_weight".into(), json!(self.semantic_weight));
        map.insert("lexical_weight".into(), json!(self.lexical_weight));
        map.insert("search_mode".into(), json!(self.search_mode));
        if let Some(np) = self.search_nprobes {
            map.insert("search_nprobes".into(), json!(np));
        }
        if let Some(ef) = self.search_ef {
            map.insert("search_ef".into(), json!(ef));
        }
        if let Some(ann) = self.ann_num_partitions {
            map.insert("ann_num_partitions".into(), json!(ann));
        }
        map.insert("search_exact".into(), json!(self.search_exact));
        map.insert("index_attachments".into(), json!(self.index_attachments));
        map.insert("chunk_size".into(), json!(self.chunk_size));
        map.insert("chunk_overlap".into(), json!(self.chunk_overlap));
        map.insert(
            "text_cleaning_version".into(),
            json!(self.text_cleaning_version),
        );
        map.insert("warmup_on_start".into(), json!(self.warmup_on_start));
        if let Some(ref qi) = self.query_instruction {
            map.insert("query_instruction".into(), json!(qi));
        }
        if let Some(ref qp) = self.query_prefix {
            map.insert("query_prefix".into(), json!(qp));
        }
        if let Some(ref dp) = self.document_prefix {
            map.insert("document_prefix".into(), json!(dp));
        }
        if let Some(ref mr) = self.model_revision {
            map.insert("model_revision".into(), json!(mr));
        }
        Value::Object(map)
    }

    /// Apply Qwen3-Embedding default storage & request dimensions after dimensions become known.
    pub fn apply_qwen_defaults(&mut self) {
        if let Some(dims) = self.dimensions
            && self.model.to_lowercase().contains("qwen3-embedding")
        {
            if self.storage_dimensions.is_none() {
                self.storage_dimensions = Some(dims.min(1024));
            }
            if self.embedding_request_dimensions == 0 {
                self.embedding_request_dimensions = self.storage_dimensions.unwrap_or(dims);
            }
        }
    }
}

pub fn parse_bool(value: &Value) -> Result<bool> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                match i {
                    1 => Ok(true),
                    0 => Ok(false),
                    _ => Err(AppError::value(
                        "Expected a boolean (true/false/yes/no/1/0)",
                    )),
                }
            } else {
                Err(AppError::value(
                    "Expected a boolean (true/false/yes/no/1/0)",
                ))
            }
        }
        Value::String(s) => match s.trim().to_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => Ok(true),
            "false" | "no" | "0" | "off" => Ok(false),
            _ => Err(AppError::value(
                "Expected a boolean (true/false/yes/no/1/0)",
            )),
        },
        _ => Err(AppError::value(
            "Expected a boolean (true/false/yes/no/1/0)",
        )),
    }
}

fn parse_int_bound(name: &str, value: &Value, low: i64, high: i64) -> Result<i64> {
    let raw = match value {
        Value::Bool(_) => return Err(AppError::value(format!("{name} must be an integer in {low}..{high}"))),
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| AppError::value(format!("{name} must be an integer in {low}..{high}")))?,
        Value::String(s) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| AppError::value(format!("{name} must be an integer in {low}..{high}")))?,
        _ => return Err(AppError::value(format!("{name} must be an integer in {low}..{high}"))),
    };
    if raw < low || raw > high {
        return Err(AppError::value(format!(
            "{name} must be an integer in {low}..{high}"
        )));
    }
    Ok(raw)
}

fn parse_float_bound(name: &str, value: &Value, low: f64, high: f64) -> Result<f64> {
    let raw = match value {
        Value::Bool(_) => {
            return Err(AppError::value(format!(
                "{name} must be a finite number in {low}..{high}"
            )));
        }
        Value::Number(n) => n.as_f64().ok_or_else(|| {
            AppError::value(format!("{name} must be a finite number in {low}..{high}"))
        })?,
        Value::String(s) => s.trim().parse::<f64>().map_err(|_| {
            AppError::value(format!("{name} must be a finite number in {low}..{high}"))
        })?,
        _ => {
            return Err(AppError::value(format!(
                "{name} must be a finite number in {low}..{high}"
            )));
        }
    };
    if !raw.is_finite() || raw < low || raw > high {
        return Err(AppError::value(format!(
            "{name} must be a finite number in {low}..{high}"
        )));
    }
    Ok(raw)
}

/// Expand `%VAR%` (Windows) and `$VAR` / `~` in paths.
pub fn expand_path_str(raw: &str, base_dir: &Path) -> String {
    let expanded_vars = expand_env_vars(raw);
    let expanded_home = if let Some(rest) = expanded_vars.strip_prefix("~/").or_else(|| expanded_vars.strip_prefix("~\\")) {
        paths::home_dir().join(rest)
    } else if expanded_vars == "~" {
        paths::home_dir()
    } else {
        PathBuf::from(expanded_vars)
    };
    let final_path = if expanded_home.is_absolute() {
        expanded_home
    } else {
        base_dir.join(expanded_home)
    };
    final_path.to_string_lossy().into_owned()
}

fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(end) = input[i + 1..].find('%')
            && end > 0
        {
            let name = &input[i + 1..i + 1 + end];
            if let Ok(val) = std::env::var(name) {
                out.push_str(&val);
                i += end + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Strip UTF-8 BOM if present (`utf-8-sig` compatibility).
pub fn read_text_utf8_sig(path: &Path) -> Result<String> {
    let content = std::fs::read_to_string(path)?;
    Ok(content.strip_prefix('\u{feff}').unwrap_or(&content).to_string())
}

/// Parse configuration from `OUTLOOK_RAG_CONFIG` and `OUTLOOK_RAG_*` env vars.
/// Does NOT probe the embedding API for dimensions (caller resolves dimensions when needed).
pub fn load_config_raw(config_override: Option<&Path>) -> Result<Config> {
    let env_path = std::env::var("OUTLOOK_RAG_CONFIG").ok().filter(|s| !s.is_empty());
    let from_file = config_override.is_some() || env_path.is_some();
    let config_path = if let Some(p) = config_override {
        resolve_config_path(p)?
    } else if let Some(ref p) = env_path {
        resolve_config_path(Path::new(p))?
    } else {
        std::env::current_dir()?.join("config.json")
    };

    let mut raw: Map<String, Value> = if from_file {
        let text = read_text_utf8_sig(&config_path)?;
        let parsed: Value = serde_json::from_str(&text)?;
        parsed
            .as_object()
            .cloned()
            .ok_or_else(|| AppError::value("Configuration must be a JSON object"))?
    } else {
        Map::new()
    };

    apply_env_overrides(&mut raw)?;
    config_from_map(&raw, &config_path, from_file)
}

fn resolve_config_path(p: &Path) -> Result<PathBuf> {
    let s = p.to_string_lossy();
    let expanded = if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        paths::home_dir().join(rest)
    } else {
        p.to_path_buf()
    };
    Ok(std::fs::canonicalize(&expanded).unwrap_or_else(|_| {
        if expanded.is_absolute() {
            expanded
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(expanded)
        }
    }))
}

fn apply_env_overrides(raw: &mut Map<String, Value>) -> Result<()> {
    let string_fields = [
        "embedding_url",
        "model",
        "data_dir",
        "data_root",
        "mcp_tool_profile",
        "key_file",
        "api_key_env",
        "query_instruction",
        "query_prefix",
        "document_prefix",
        "model_revision",
        "search_mode",
        "embedding_encoding_format",
    ];
    for field in string_fields {
        let env_name = format!("OUTLOOK_RAG_{}", field.to_uppercase());
        if let Ok(val) = std::env::var(&env_name) {
            raw.insert(field.to_string(), Value::String(val));
        }
    }

    let auto_int_fields = [
        "dimensions",
        "search_nprobes",
        "search_ef",
        "ann_num_partitions",
    ];
    for field in auto_int_fields {
        let env_name = format!("OUTLOOK_RAG_{}", field.to_uppercase());
        if let Ok(val) = std::env::var(&env_name) {
            if val.eq_ignore_ascii_case("auto") {
                raw.insert(field.to_string(), Value::Null);
            } else {
                let n: i64 = val
                    .trim()
                    .parse()
                    .map_err(|_| AppError::value(format!("Invalid setting: {field}")))?;
                raw.insert(field.to_string(), json!(n));
            }
        }
    }

    let int_fields = [
        "storage_dimensions",
        "embedding_batch_size",
        "embedding_concurrent_requests",
        "embedding_max_batch_chars",
        "embedding_request_dimensions",
        "sync_prefetch_emails",
        "sync_batch_emails",
        "sync_max_emails",
        "sync_max_total_emails",
        "text_cleaning_version",
        "chunk_size",
        "chunk_overlap",
        "sync_max_scanned",
        "sync_retry_limit",
        "worker_timeout_seconds",
        "query_cache_size",
        "search_candidates",
        "rrf_k",
    ];
    for field in int_fields {
        let env_name = format!("OUTLOOK_RAG_{}", field.to_uppercase());
        if let Ok(val) = std::env::var(&env_name) {
            let n: i64 = val
                .trim()
                .parse()
                .map_err(|_| AppError::value(format!("Invalid setting: {field}")))?;
            raw.insert(field.to_string(), json!(n));
        }
    }

    if let Ok(val) = std::env::var("OUTLOOK_RAG_SINCE_DAYS") {
        if val.eq_ignore_ascii_case("all") {
            raw.insert("since_days".to_string(), json!(0));
        } else {
            let n: i64 = val
                .trim()
                .parse()
                .map_err(|_| AppError::value("Invalid setting: since_days"))?;
            raw.insert("since_days".to_string(), json!(n));
        }
    }

    let float_fields = [
        "sync_max_seconds",
        "mcp_tool_timeout_seconds",
        "semantic_weight",
        "lexical_weight",
    ];
    for field in float_fields {
        let env_name = format!("OUTLOOK_RAG_{}", field.to_uppercase());
        if let Ok(val) = std::env::var(&env_name) {
            let f: f64 = val
                .trim()
                .parse()
                .map_err(|_| AppError::value(format!("Invalid setting: {field}")))?;
            raw.insert(field.to_string(), json!(f));
        }
    }

    let bool_fields = [
        "exclude_system_folders",
        "warmup_on_start",
        "search_exact",
        "index_attachments",
    ];
    for field in bool_fields {
        let env_name = format!("OUTLOOK_RAG_{}", field.to_uppercase());
        if let Ok(val) = std::env::var(&env_name) {
            let b = parse_bool(&Value::String(val))
                .map_err(|_| AppError::value(format!("Invalid setting: {field}")))?;
            raw.insert(field.to_string(), Value::Bool(b));
        }
    }

    if let Ok(val) = std::env::var("OUTLOOK_RAG_FOLDERS") {
        if val.eq_ignore_ascii_case("auto") {
            raw.insert("folders".to_string(), Value::String("auto".to_string()));
        } else {
            let parsed: Value = serde_json::from_str(&val)
                .map_err(|_| AppError::value("Invalid setting: folders"))?;
            raw.insert("folders".to_string(), parsed);
        }
    }

    if let Ok(val) = std::env::var("OUTLOOK_RAG_EXCLUDED_FOLDERS") {
        let parsed: Value = serde_json::from_str(&val)
            .map_err(|_| AppError::value("Invalid setting: excluded_folders"))?;
        raw.insert("excluded_folders".to_string(), parsed);
    }

    Ok(())
}

/// Build validated `Config` from a JSON object map (shared by `load_config_raw` and job snapshot parsing).
pub fn config_from_map(raw: &Map<String, Value>, config_path: &Path, from_file: bool) -> Result<Config> {
    let mut cfg = Config::default();

    // Validate string fields
    for name in [
        "model",
        "embedding_url",
        "data_dir",
        "data_root",
        "key_file",
        "api_key_env",
        "query_prefix",
        "document_prefix",
        "query_instruction",
        "model_revision",
        "mcp_tool_profile",
        "search_mode",
        "embedding_encoding_format",
    ] {
        if let Some(v) = raw.get(name)
            && !v.is_null()
            && !v.is_string()
        {
            return Err(AppError::value(format!("{name} must be a string")));
        }
    }

    if let Some(v) = raw.get("dimensions") {
        if v.is_null() || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("auto")) {
            cfg.dimensions = None;
        } else {
            cfg.dimensions = Some(parse_int_bound("dimensions", v, 1, 65536)? as usize);
        }
    }
    if let Some(v) = raw.get("storage_dimensions") {
        cfg.storage_dimensions = Some(parse_int_bound("storage_dimensions", v, 1, 65536)? as usize);
    }
    if let Some(v) = raw.get("embedding_batch_size") {
        cfg.embedding_batch_size = parse_int_bound("embedding_batch_size", v, 1, 128)? as usize;
    }
    if let Some(v) = raw.get("embedding_concurrent_requests") {
        cfg.embedding_concurrent_requests =
            parse_int_bound("embedding_concurrent_requests", v, 1, 8)? as usize;
    }
    if let Some(v) = raw.get("embedding_max_batch_chars") {
        cfg.embedding_max_batch_chars =
            parse_int_bound("embedding_max_batch_chars", v, 1600, 262144)? as usize;
    }
    if let Some(v) = raw.get("embedding_request_dimensions") {
        cfg.embedding_request_dimensions =
            parse_int_bound("embedding_request_dimensions", v, 0, 65536)? as usize;
    }
    if let Some(v) = raw.get("sync_batch_emails") {
        cfg.sync_batch_emails = parse_int_bound("sync_batch_emails", v, 1, 256)? as usize;
    }
    if let Some(v) = raw.get("sync_prefetch_emails") {
        cfg.sync_prefetch_emails = parse_int_bound("sync_prefetch_emails", v, 0, 256)? as usize;
    }
    if let Some(v) = raw.get("sync_max_emails") {
        cfg.sync_max_emails = parse_int_bound("sync_max_emails", v, 1, 2000)? as usize;
    }
    if let Some(v) = raw.get("sync_max_total_emails") {
        cfg.sync_max_total_emails =
            parse_int_bound("sync_max_total_emails", v, 1, 20000)? as usize;
    }
    if let Some(v) = raw.get("since_days") {
        if v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("all")) {
            cfg.since_days = 0;
        } else {
            cfg.since_days = parse_int_bound("since_days", v, 0, 36500)? as u32;
        }
    }
    if let Some(v) = raw.get("sync_max_scanned") {
        cfg.sync_max_scanned = parse_int_bound("sync_max_scanned", v, 1, 100000)? as usize;
    }
    if let Some(v) = raw.get("sync_retry_limit") {
        cfg.sync_retry_limit = parse_int_bound("sync_retry_limit", v, 0, 200)? as usize;
    }
    if let Some(v) = raw.get("query_cache_size") {
        cfg.query_cache_size = parse_int_bound("query_cache_size", v, 0, 10000)? as usize;
    }
    if let Some(v) = raw.get("worker_timeout_seconds") {
        cfg.worker_timeout_seconds =
            Some(parse_int_bound("worker_timeout_seconds", v, 1, 7200)? as u64);
    }
    if let Some(v) = raw.get("chunk_size") {
        cfg.chunk_size = parse_int_bound("chunk_size", v, 100, 16000)? as usize;
    }
    if let Some(v) = raw.get("chunk_overlap") {
        cfg.chunk_overlap = parse_int_bound("chunk_overlap", v, 0, 15999)? as usize;
    }
    if cfg.chunk_overlap >= cfg.chunk_size {
        return Err(AppError::value(
            "chunk_size must be 100..16000 and chunk_overlap must be smaller than chunk_size",
        ));
    }
    if let Some(v) = raw.get("search_candidates") {
        cfg.search_candidates = parse_int_bound("search_candidates", v, 10, 5000)? as usize;
    }
    if let Some(v) = raw.get("rrf_k") {
        cfg.rrf_k = parse_int_bound("rrf_k", v, 1, 1000)? as usize;
    }
    if let Some(v) = raw.get("search_nprobes") {
        if v.is_null() || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("auto")) {
            cfg.search_nprobes = None;
        } else {
            cfg.search_nprobes = Some(parse_int_bound("search_nprobes", v, 1, 65536)? as usize);
        }
    }
    if let Some(v) = raw.get("search_ef") {
        if v.is_null() || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("auto")) {
            cfg.search_ef = None;
        } else {
            cfg.search_ef = Some(parse_int_bound("search_ef", v, 1, 65536)? as usize);
        }
    }
    if let Some(v) = raw.get("ann_num_partitions") {
        if v.is_null() || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("auto")) {
            cfg.ann_num_partitions = None;
        } else {
            cfg.ann_num_partitions =
                Some(parse_int_bound("ann_num_partitions", v, 1, 4096)? as usize);
        }
    }
    if let Some(v) = raw.get("text_cleaning_version") {
        cfg.text_cleaning_version = parse_int_bound("text_cleaning_version", v, 1, 3)? as u8;
    }

    if let Some(v) = raw.get("sync_max_seconds") {
        cfg.sync_max_seconds = parse_float_bound("sync_max_seconds", v, 1.0, 3600.0)?;
    }
    if let Some(v) = raw.get("mcp_tool_timeout_seconds") {
        cfg.mcp_tool_timeout_seconds =
            parse_float_bound("mcp_tool_timeout_seconds", v, 1.0, 300.0)?;
    }
    if let Some(v) = raw.get("semantic_weight") {
        cfg.semantic_weight = parse_float_bound("semantic_weight", v, 0.0, 10.0)?;
    }
    if let Some(v) = raw.get("lexical_weight") {
        cfg.lexical_weight = parse_float_bound("lexical_weight", v, 0.0, 10.0)?;
    }
    if cfg.semantic_weight + cfg.lexical_weight == 0.0 {
        return Err(AppError::value(
            "Search weights must be finite, nonnegative, at most 10, and not both zero",
        ));
    }

    if let Some(v) = raw.get("warmup_on_start") {
        cfg.warmup_on_start = parse_bool(v).map_err(|_| AppError::value("warmup_on_start must be a boolean"))?;
    }
    if let Some(v) = raw.get("exclude_system_folders") {
        cfg.exclude_system_folders = parse_bool(v)
            .map_err(|_| AppError::value("exclude_system_folders must be a boolean"))?;
    }
    if let Some(v) = raw.get("search_exact") {
        cfg.search_exact = parse_bool(v).map_err(|_| AppError::value("search_exact must be a boolean"))?;
    }
    if let Some(v) = raw.get("index_attachments") {
        cfg.index_attachments =
            parse_bool(v).map_err(|_| AppError::value("index_attachments must be a boolean"))?;
    }

    if let Some(v) = raw.get("embedding_encoding_format").and_then(|v| v.as_str()) {
        cfg.embedding_encoding_format = v.to_string();
    }
    if cfg.embedding_encoding_format != "float" && cfg.embedding_encoding_format != "base64" {
        return Err(AppError::value(
            "embedding_encoding_format must be float or base64",
        ));
    }

    if let Some(v) = raw.get("model").and_then(|v| v.as_str()) {
        cfg.model = v.to_string();
    }
    if cfg.model.is_empty() {
        return Err(AppError::value(
            "Set OUTLOOK_RAG_MODEL to your embedding model ID.",
        ));
    }

    if let Some(v) = raw.get("embedding_url").and_then(|v| v.as_str())
        && !v.is_empty()
    {
        cfg.embedding_url = v.to_string();
    }
    if let Some(v) = raw.get("mcp_tool_profile").and_then(|v| v.as_str()) {
        cfg.mcp_tool_profile = v.to_string();
    }
    if cfg.mcp_tool_profile != "standard" && cfg.mcp_tool_profile != "full" {
        return Err(AppError::value(
            "mcp_tool_profile must be standard or full",
        ));
    }
    if let Some(v) = raw.get("search_mode").and_then(|v| v.as_str()) {
        cfg.search_mode = v.to_string();
    }
    if !matches!(
        cfg.search_mode.as_str(),
        "semantic" | "hybrid" | "lexical" | "auto" | "identifier" | "metadata" | "thread"
    ) {
        return Err(AppError::value("Invalid search_mode"));
    }

    if let Some(v) = raw.get("api_key_env").and_then(|v| v.as_str())
        && !v.is_empty()
    {
        cfg.api_key_env = v.to_string();
    }
    if let Some(v) = raw.get("query_instruction").and_then(|v| v.as_str()) {
        cfg.query_instruction = Some(v.to_string());
    }
    if let Some(v) = raw.get("query_prefix").and_then(|v| v.as_str()) {
        cfg.query_prefix = Some(v.to_string());
    }
    if let Some(v) = raw.get("document_prefix").and_then(|v| v.as_str()) {
        cfg.document_prefix = Some(v.to_string());
    }
    if let Some(v) = raw.get("model_revision").and_then(|v| v.as_str()) {
        cfg.model_revision = Some(v.to_string());
    }

    if let Some(v) = raw.get("folders") {
        cfg.folders = coverage::parse_folder_selection_value(v)?;
    }
    if let Some(v) = raw.get("excluded_folders") {
        let arr = v
            .as_array()
            .ok_or_else(|| AppError::value("excluded_folders must be an array of nonempty strings"))?;
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str().filter(|s| !s.is_empty()).ok_or_else(|| {
                AppError::value("excluded_folders must be an array of nonempty strings")
            })?;
            out.push(s.to_string());
        }
        cfg.excluded_folders = out;
    }

    let base_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    let explicit_data_dir = raw
        .get("data_dir")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    cfg.automatic_data_dir = explicit_data_dir.is_none();
    if let Some(dd) = explicit_data_dir {
        cfg.data_dir = expand_path_str(dd, base_dir);
    }
    if let Some(dr) = raw
        .get("data_root")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        cfg.data_root = Some(expand_path_str(dr, base_dir));
    }
    if let Some(kf) = raw
        .get("key_file")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        cfg.key_file = expand_path_str(kf, base_dir);
    }

    cfg.apply_qwen_defaults();
    if cfg.embedding_request_dimensions > 0
        && let Some(dims) = cfg.dimensions
    {
        let vdims = cfg.vector_dimensions()?;
        if cfg.embedding_request_dimensions < vdims || cfg.embedding_request_dimensions > dims {
            return Err(AppError::value(
                "embedding_request_dimensions must cover storage_dimensions and not exceed dimensions",
            ));
        }
    }

    if cfg.automatic_data_dir {
        let roots = paths::configure(&mut cfg, config_path, from_file)?;
        paths::select(&mut cfg, &roots)?;
    }

    Ok(cfg)
}

// ---------------------------------------------------------------------------
// API Key loading & Windows DPAPI caching
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct KeyCacheIdentity {
    path: PathBuf,
    mtime_nanos: u128,
    size: u64,
}

static KEY_CACHE: OnceLock<Mutex<Option<(KeyCacheIdentity, String)>>> = OnceLock::new();

pub fn clear_key_cache() {
    if let Some(lock) = KEY_CACHE.get()
        && let Ok(mut guard) = lock.lock()
    {
        *guard = None;
    }
}

pub fn api_key(cfg: &Config) -> Result<String> {
    if let Ok(key) = std::env::var(&cfg.api_key_env)
        && !key.is_empty()
    {
        return Ok(key);
    }
    let path = Path::new(&cfg.key_file);
    if !path.is_file() {
        return Err(AppError::value(
            "Set OUTLOOK_RAG_API_KEY or key_file. The set-key command saves a Windows-encrypted key file.",
        ));
    }
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let meta = std::fs::metadata(&resolved)?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let identity = KeyCacheIdentity {
        path: resolved.clone(),
        mtime_nanos,
        size: meta.len(),
    };
    let cache = KEY_CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = cache
        .lock()
        .map_err(|_| AppError::Other("Key cache lock poisoned".into()))?;
    if let Some((ref cached_id, ref secret)) = *guard
        && *cached_id == identity
    {
        return Ok(secret.clone());
    }
    let encrypted = std::fs::read(&resolved)?;
    let decrypted = dpapi_unprotect(&encrypted)?;
    *guard = Some((identity, decrypted.clone()));
    Ok(decrypted)
}

#[cfg(windows)]
pub fn dpapi_protect(secret: &str) -> Result<Vec<u8>> {
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptProtectData};
    use windows::core::PCWSTR;

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: secret.len() as u32,
        pbData: secret.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB::default();
    let desc: Vec<u16> = "Outlook RAG embedding API\0".encode_utf16().collect();
    unsafe {
        CryptProtectData(
            &data_in,
            PCWSTR(desc.as_ptr()),
            None,
            None,
            None,
            0,
            &mut data_out,
        )
        .map_err(|e| AppError::Other(format!("DPAPI protect failed: {e}")))?;
        let slice = std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize);
        let result = slice.to_vec();
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(
            data_out.pbData as *mut core::ffi::c_void,
        )));
        Ok(result)
    }
}

#[cfg(not(windows))]
pub fn dpapi_protect(_secret: &str) -> Result<Vec<u8>> {
    Err(AppError::value(
        "Windows DPAPI encryption is only available on Windows.",
    ))
}

#[cfg(windows)]
pub fn dpapi_unprotect(bytes: &[u8]) -> Result<String> {
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CryptUnprotectData};

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &data_in,
            None,
            None,
            None,
            None,
            0,
            &mut data_out,
        )
        .map_err(|e| AppError::value(format!("DPAPI unprotect failed: {e}")))?;
        let slice = std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize);
        let result = String::from_utf8(slice.to_vec())
            .map_err(|_| AppError::value("Decrypted API key is not valid UTF-8"))?;
        let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(
            data_out.pbData as *mut core::ffi::c_void,
        )));
        Ok(result)
    }
}

#[cfg(not(windows))]
pub fn dpapi_unprotect(_bytes: &[u8]) -> Result<String> {
    Err(AppError::value(
        "Windows DPAPI decryption is only available on Windows.",
    ))
}

/// Lightweight MCP transport options (reads ONLY profile & timeout; never fails handshake).
pub fn transport_options(config_override: Option<&Path>) -> (String, f64) {
    let parse = || -> Result<(String, f64)> {
        let mut cfg_map = Map::new();
        let env_path = std::env::var("OUTLOOK_RAG_CONFIG").ok().filter(|s| !s.is_empty());
        let path_opt = config_override
            .map(PathBuf::from)
            .or_else(|| env_path.map(PathBuf::from));
        if let Some(p) = path_opt {
            let text = read_text_utf8_sig(&resolve_config_path(&p)?)?;
            let parsed: Value = serde_json::from_str(&text)?;
            cfg_map = parsed
                .as_object()
                .cloned()
                .ok_or_else(|| AppError::value("Configuration must be an object"))?;
        }
        let profile = std::env::var("OUTLOOK_RAG_MCP_TOOL_PROFILE")
            .ok()
            .or_else(|| {
                cfg_map
                    .get("mcp_tool_profile")
                    .and_then(|v| v.as_str())
                    .map(String::from)
            })
            .unwrap_or_else(|| "standard".to_string());
        let timeout = if let Ok(raw) = std::env::var("OUTLOOK_RAG_MCP_TOOL_TIMEOUT_SECONDS") {
            raw.trim()
                .parse::<f64>()
                .map_err(|_| AppError::value("Invalid timeout"))?
        } else if let Some(v) = cfg_map.get("mcp_tool_timeout_seconds") {
            parse_float_bound("mcp_tool_timeout_seconds", v, 1.0, 300.0)?
        } else {
            30.0
        };
        if (profile != "standard" && profile != "full")
            || !timeout.is_finite()
            || !(1.0..=300.0).contains(&timeout)
        {
            return Err(AppError::value("Invalid transport settings"));
        }
        Ok((profile, timeout))
    };
    parse().unwrap_or_else(|_| ("standard".to_string(), 30.0))
}
