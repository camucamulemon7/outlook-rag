//! Embedding HTTP client, retry/Retry-After/cancel budget, vector validation,
//! base64 float32 decoding, MRL dimension negotiation, and SQLite query cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use rand::RngExt;
use reqwest::Client;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use crate::error::{AppError, Result};
use crate::pyjson;
use crate::settings::{self, Config};

type DimKey = (String, String, Option<String>);
type CapKey = (String, String, usize);

#[derive(Default)]
struct EmbeddingCaches {
    dimensions: HashMap<DimKey, usize>,
    api_dimensions: HashMap<CapKey, bool>,
    encoding_base64: HashMap<DimKey, bool>,
}

static CACHES: OnceLock<Mutex<EmbeddingCaches>> = OnceLock::new();

fn caches() -> &'static Mutex<EmbeddingCaches> {
    CACHES.get_or_init(|| Mutex::new(EmbeddingCaches::default()))
}

pub fn api_dimension_status(cfg: &Config) -> Value {
    let key = (
        cfg.embedding_url.clone(),
        cfg.model.clone(),
        cfg.embedding_request_dimensions,
    );
    let guard = caches().lock().unwrap();
    match guard.api_dimensions.get(&key) {
        Some(&b) => Value::Bool(b),
        None => Value::String("unverified".to_string()),
    }
}

pub fn reset_embedding_caches() {
    if let Ok(mut guard) = caches().lock() {
        guard.dimensions.clear();
        guard.api_dimensions.clear();
        guard.encoding_base64.clear();
    }
}

pub fn build_http_client() -> Result<Client> {
    Client::builder()
        .no_proxy() // matches httpx.Client(trust_env=False)
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| AppError::HttpTransport(e.to_string()))
}

#[derive(Clone)]
pub struct RequestBudget {
    pub deadline: Instant,
    pub cancel_check: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Default for RequestBudget {
    fn default() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(120),
            cancel_check: Arc::new(|| false),
        }
    }
}

impl RequestBudget {
    pub fn with_deadline(deadline: Instant, cancel_check: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            deadline,
            cancel_check,
        }
    }

    pub fn remaining(&self) -> Result<Duration> {
        if (self.cancel_check)() {
            return Err(AppError::Cancelled);
        }
        let now = Instant::now();
        if now >= self.deadline {
            return Err(AppError::HttpTimeout(
                "Sync embedding time budget exhausted".into(),
            ));
        }
        Ok(self.deadline - now)
    }

    async fn pause(&self, seconds: f64) -> Result<()> {
        let target = Instant::now() + Duration::from_secs_f64(seconds.max(0.0));
        loop {
            let rem = self.remaining()?;
            let now = Instant::now();
            if now >= target {
                return Ok(());
            }
            let delay = (target - now).min(Duration::from_millis(100)).min(rem);
            tokio::time::sleep(delay).await;
        }
    }
}

fn retry_delay(retry_after: Option<&str>, attempt: u32) -> f64 {
    if let Some(raw) = retry_after {
        if let Ok(secs) = raw.trim().parse::<f64>()
            && secs.is_finite()
            && secs >= 0.0
        {
            return secs;
        }
        if let Ok(target) = httpdate::parse_http_date(raw.trim()) {
            let now = SystemTime::now();
            if let Ok(diff) = target.duration_since(now) {
                return diff.as_secs_f64();
            }
            return 0.0;
        }
    }
    let jitter: f64 = rand::rng().random_range(0.0..0.25);
    (1u32 << attempt) as f64 + jitter
}

async fn post_with_retries(
    client: &Client,
    url: &str,
    payload: &Value,
    key: &str,
    budget: &RequestBudget,
) -> Result<(u16, String)> {
    for attempt in 0..3u32 {
        let remaining = budget.remaining()?;
        let resp_res = client
            .post(url)
            .bearer_auth(key)
            .json(payload)
            .timeout(remaining)
            .send()
            .await;

        match resp_res {
            Err(err) => {
                if attempt == 2 {
                    if err.is_timeout() {
                        return Err(AppError::HttpTimeout(err.to_string()));
                    }
                    if err.is_connect() {
                        return Err(AppError::HttpConnect(err.to_string()));
                    }
                    return Err(AppError::HttpTransport(err.to_string()));
                }
                budget.pause(retry_delay(None, attempt)).await?;
            }
            Ok(resp) => {
                let status = resp.status().as_u16();
                let retry_hdr = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(String::from);
                if matches!(status, 429 | 502 | 503 | 504) && attempt < 2 {
                    budget.pause(retry_delay(retry_hdr.as_deref(), attempt)).await?;
                    continue;
                }
                let body = resp.text().await.map_err(|e| {
                    if e.is_timeout() {
                        AppError::HttpTimeout(e.to_string())
                    } else {
                        AppError::HttpTransport(e.to_string())
                    }
                })?;
                return Ok((status, body));
            }
        }
    }
    Err(AppError::HttpTransport("Unreachable embedding retry state".into()))
}

pub fn decode_vector(value: &Value) -> Result<Vec<f64>> {
    if let Some(s) = value.as_str() {
        let raw = BASE64_STD
            .decode(s)
            .map_err(|_| AppError::value("Invalid base64 embedding vector"))?;
        if raw.is_empty() || raw.len() % 4 != 0 {
            return Err(AppError::value("Invalid base64 embedding vector"));
        }
        let mut out = Vec::with_capacity(raw.len() / 4);
        for chunk in raw.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(*chunk);
            out.push(f64::from(v));
        }
        return Ok(out);
    }
    if let Some(arr) = value.as_array() {
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            if item.is_boolean() {
                return Err(AppError::value("Invalid embedding vector"));
            }
            let f = item
                .as_f64()
                .ok_or_else(|| AppError::value("Invalid embedding vector"))?;
            out.push(f);
        }
        return Ok(out);
    }
    Err(AppError::value("Invalid embedding vector"))
}

pub async fn detect_dimensions(cfg: &Config, client: Option<&Client>) -> Result<usize> {
    let key: DimKey = (
        cfg.embedding_url.clone(),
        cfg.model.clone(),
        cfg.model_revision.clone(),
    );
    if let Some(&dims) = caches().lock().unwrap().dimensions.get(&key) {
        return Ok(dims);
    }

    let owned;
    let http = match client {
        Some(c) => c,
        None => {
            owned = build_http_client()?;
            &owned
        }
    };
    let secret = settings::api_key(cfg)?;
    let payload = json!({
        "model": cfg.model,
        "input": ["Embedding dimension check"],
    });
    let budget = RequestBudget::default();
    let (status, body) = post_with_retries(http, &cfg.embedding_url, &payload, &secret, &budget).await?;
    if !(200..300).contains(&status) {
        return Err(AppError::HttpStatus { status });
    }
    let parsed: Value = serde_json::from_str(&body)?;
    let rows = parsed
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            AppError::value(
                "Embedding API did not return a valid dimension probe. Set OUTLOOK_RAG_DIMENSIONS explicitly.",
            )
        })?;
    if rows.len() != 1 {
        return Err(AppError::value(
            "Embedding API did not return a valid dimension probe. Set OUTLOOK_RAG_DIMENSIONS explicitly.",
        ));
    }
    let vec = decode_vector(rows[0].get("embedding").unwrap_or(&Value::Null))?;
    if vec.is_empty() || !vec.iter().all(|v| v.is_finite()) {
        return Err(AppError::value(
            "Embedding API did not return a valid dimension probe. Set OUTLOOK_RAG_DIMENSIONS explicitly.",
        ));
    }
    let dims = vec.len();
    caches().lock().unwrap().dimensions.insert(key, dims);
    Ok(dims)
}

/// Resolve `cfg.dimensions` (probing API if unset) and apply Qwen defaults.
pub async fn resolve_config_dimensions(cfg: &mut Config, client: Option<&Client>) -> Result<()> {
    if cfg.dimensions.is_none() {
        let dims = detect_dimensions(cfg, client).await?;
        cfg.dimensions = Some(dims);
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
    if cfg.automatic_data_dir && !cfg.index_roots.is_empty() {
        let roots: Vec<std::path::PathBuf> = cfg
            .index_roots
            .iter()
            .map(std::path::PathBuf::from)
            .collect();
        crate::paths::select(cfg, &roots)?;
    }
    Ok(())
}

pub async fn embed(
    texts: &[String],
    cfg: &Config,
    query: bool,
    client: Option<&Client>,
    budget: Option<&RequestBudget>,
) -> Result<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Ok(Vec::new());
    }
    let owned;
    let http = match client {
        Some(c) => c,
        None => {
            owned = build_http_client()?;
            &owned
        }
    };
    let default_budget = RequestBudget::default();
    let active_budget = budget.unwrap_or(&default_budget);

    let formatted: Vec<String> = if query && cfg.query_prefix.is_some() {
        let prefix = cfg.query_prefix.as_deref().unwrap_or("");
        texts.iter().map(|t| format!("{prefix}{t}")).collect()
    } else if query && !cfg.effective_query_instruction().is_empty() {
        let instr = cfg.effective_query_instruction();
        texts
            .iter()
            .map(|t| format!("Instruct: {instr}\nQuery: {t}"))
            .collect()
    } else if !query
        && cfg
            .document_prefix
            .as_deref()
            .is_some_and(|p| !p.is_empty())
    {
        let prefix = cfg.document_prefix.as_deref().unwrap_or("");
        texts.iter().map(|t| format!("{prefix}{t}")).collect()
    } else {
        texts.to_vec()
    };

    let cap_key: CapKey = (
        cfg.embedding_url.clone(),
        cfg.model.clone(),
        cfg.embedding_request_dimensions,
    );
    let enc_key: DimKey = (
        cfg.embedding_url.clone(),
        cfg.model.clone(),
        cfg.model_revision.clone(),
    );

    let (mut requested, encoded) = {
        let guard = caches().lock().unwrap();
        let req = if guard.api_dimensions.get(&cap_key) == Some(&false) {
            0
        } else {
            cfg.embedding_request_dimensions
        };
        let enc = cfg.embedding_encoding_format == "base64"
            && guard.encoding_base64.get(&enc_key) != Some(&false);
        (req, enc)
    };

    let mut payload_map = Map::new();
    payload_map.insert("model".into(), Value::String(cfg.model.clone()));
    payload_map.insert("input".into(), json!(formatted));
    if requested > 0 {
        payload_map.insert("dimensions".into(), json!(requested));
    }
    if encoded {
        payload_map.insert("encoding_format".into(), Value::String("base64".into()));
    }

    let secret = settings::api_key(cfg)?;
    let (mut status, mut body) = post_with_retries(
        http,
        &cfg.embedding_url,
        &Value::Object(payload_map.clone()),
        &secret,
        active_budget,
    )
    .await?;

    if encoded && (status == 400 || status == 422) {
        payload_map.insert("encoding_format".into(), Value::String("float".into()));
        (status, body) = post_with_retries(
            http,
            &cfg.embedding_url,
            &Value::Object(payload_map.clone()),
            &secret,
            active_budget,
        )
        .await?;
        if (200..300).contains(&status) {
            caches().lock().unwrap().encoding_base64.insert(enc_key, false);
        }
    }

    if requested > 0 && (status == 400 || status == 422) {
        payload_map.remove("dimensions");
        (status, body) = post_with_retries(
            http,
            &cfg.embedding_url,
            &Value::Object(payload_map),
            &secret,
            active_budget,
        )
        .await?;
        if (200..300).contains(&status) {
            caches().lock().unwrap().api_dimensions.insert(cap_key.clone(), false);
            requested = 0;
        }
    }

    if !(200..300).contains(&status) {
        return Err(AppError::HttpStatus { status });
    }

    let parsed: Value = serde_json::from_str(&body)?;
    let data = parsed
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| {
            AppError::value("Embedding API returned an unexpected number or ordering of vectors.")
        })?;

    let mut indexed_rows: Vec<(usize, &Value)> = Vec::with_capacity(data.len());
    for row in data {
        let idx = row
            .get("index")
            .and_then(|v| v.as_u64())
            .ok_or_else(|| {
                AppError::value("Embedding API returned an unexpected number or ordering of vectors.")
            })? as usize;
        indexed_rows.push((idx, row));
    }
    indexed_rows.sort_by_key(|(idx, _)| *idx);
    if indexed_rows.len() != formatted.len()
        || indexed_rows
            .iter()
            .enumerate()
            .any(|(expected, (actual, _))| *actual != expected)
    {
        return Err(AppError::value(
            "Embedding API returned an unexpected number or ordering of vectors.",
        ));
    }

    let native_dim = cfg
        .dimensions
        .ok_or_else(|| AppError::value("Configuration requires dimensions."))?;
    let target_dim = cfg.vector_dimensions()?;

    let mut result = Vec::with_capacity(indexed_rows.len());
    let mut all_matched_requested = true;

    for (_, row) in indexed_rows {
        let raw_vec = decode_vector(row.get("embedding").unwrap_or(&Value::Null))?;
        let dim = raw_vec.len();
        let valid_dim = dim == native_dim || (requested > 0 && dim == requested);
        if !valid_dim {
            return Err(AppError::value(
                "Embedding dimensions or values do not match the index configuration.",
            ));
        }
        if requested > 0 && dim != requested {
            all_matched_requested = false;
        }
        if !raw_vec.iter().all(|v| v.is_finite()) {
            return Err(AppError::value(
                "Embedding dimensions or values do not match the index configuration.",
            ));
        }
        let truncated = &raw_vec[..target_dim];
        let norm_sq: f64 = truncated.iter().map(|v| v * v).sum();
        let norm = norm_sq.sqrt();
        if norm == 0.0 {
            return Err(AppError::value("Embedding API returned a zero vector."));
        }
        if !norm.is_finite() {
            return Err(AppError::value(
                "Embedding dimensions or values do not match the index configuration.",
            ));
        }
        let normalized: Vec<f32> = truncated.iter().map(|v| (v / norm) as f32).collect();
        result.push(normalized);
    }

    if requested > 0 {
        caches()
            .lock()
            .unwrap()
            .api_dimensions
            .insert(cap_key, all_matched_requested);
    }

    Ok(result)
}

/// Look up or compute the query embedding vector using SQLite `query_cache`.
pub async fn cached_query_vector(
    query: &str,
    sql: &Connection,
    cfg: &Config,
) -> Result<(Vec<f32>, bool)> {
    let identity = cfg.index_identity()?;
    let key = pyjson::sha256_hex(&format!("{identity}\n{query}"));
    let size = cfg.query_cache_size;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    if size > 0
        && let Ok(blob) = sql.query_row(
            "SELECT vector FROM query_cache WHERE hash=?",
            [&key],
            |row| row.get::<_, Vec<u8>>(0),
        )
        && let Some(values) = pyjson::le_bytes_to_f32s(&blob)
    {
        let _ = cache_query_write(
            sql,
            "UPDATE query_cache SET last_used=? WHERE hash=?",
            rusqlite::params![now, key],
            None,
        );
        return Ok((values, true));
    }

    let vectors = embed(&[query.to_string()], cfg, true, None, None).await?;
    let vector = vectors
        .into_iter()
        .next()
        .ok_or_else(|| AppError::value("Embedding API returned no vector"))?;
    if size > 0 {
        let blob = pyjson::f32s_to_le_bytes(&vector);
        let _ = cache_query_write(
            sql,
            "INSERT OR REPLACE INTO query_cache VALUES (?,?,?)",
            rusqlite::params![key, blob, now],
            Some(size),
        );
    }
    Ok((vector, false))
}

/// Best-effort cache write: never waits for the sync writer on a search (`busy_timeout=0`).
pub fn cache_query_write<P: rusqlite::Params>(
    sql: &Connection,
    statement: &str,
    params: P,
    size_limit: Option<usize>,
) -> Result<()> {
    let prev_timeout: i64 = sql
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap_or(5000);
    let _ = sql.execute_batch("PRAGMA busy_timeout=0");
    let res = (|| -> std::result::Result<(), rusqlite::Error> {
        sql.execute_batch("BEGIN")?;
        let inner = (|| -> std::result::Result<(), rusqlite::Error> {
            sql.execute(statement, params)?;
            if let Some(limit) = size_limit {
                sql.execute(
                    "DELETE FROM query_cache WHERE hash NOT IN (SELECT hash FROM query_cache ORDER BY last_used DESC LIMIT ?)",
                    [limit as i64],
                )?;
            }
            Ok(())
        })();
        match inner {
            Ok(()) => sql.execute_batch("COMMIT"),
            Err(e) => {
                let _ = sql.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    })();
    let _ = sql.execute_batch(&format!("PRAGMA busy_timeout={prev_timeout}"));
    match res {
        Ok(()) => Ok(()),
        Err(e) => {
            let msg = e.to_string().to_lowercase();
            if msg.contains("locked") || msg.contains("busy") || msg.contains("readonly") {
                Ok(())
            } else {
                Err(e.into())
            }
        }
    }
}
