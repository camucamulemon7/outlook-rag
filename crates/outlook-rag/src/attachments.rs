//! Opt-in attachment capture, provenance tracking, and isolated pure-Rust parsing
//! (TXT/CSV/MD, PDF via lopdf, DOCX/XLSX/PPTX via zip + quick-xml).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use quick_xml::Reader;
use quick_xml::events::Event;
use rusqlite::{Connection, params_from_iter};
use serde_json::{Value, json};
use zip::ZipArchive;

use crate::error::{AppError, Result};
use crate::indexing::ExtractedAttachment;
use crate::process_guard;
use crate::pyjson;

pub const SUPPORTED_EXTENSIONS: &[&str] = &[".txt", ".csv", ".md", ".pdf", ".docx", ".xlsx", ".pptx"];
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
pub const MAX_OFFICE_UNCOMPRESSED: u64 = 20 * 1024 * 1024;
pub const MAX_ZIP_ENTRIES: usize = 1000;
pub const MAX_PDF_PAGES: usize = 50;
pub const MAX_TEXT_CHARS: usize = 100_000;
pub const MAX_ATTACHMENTS_PER_MAIL: usize = 10;
pub const MAX_WORKER_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;

pub fn initialize(sql: &Connection) -> Result<()> {
    sql.execute_batch(
        "CREATE TABLE IF NOT EXISTS chunk_sources(chunk_id TEXT PRIMARY KEY,attachment_name TEXT);
        CREATE TRIGGER IF NOT EXISTS remove_chunk_sources AFTER DELETE ON chunks
          BEGIN DELETE FROM chunk_sources WHERE chunk_id=OLD.id; END;
        CREATE TABLE IF NOT EXISTS attachment_reports(email_id TEXT PRIMARY KEY,report TEXT);
        CREATE TRIGGER IF NOT EXISTS remove_attachment_reports AFTER DELETE ON emails
          BEGIN DELETE FROM attachment_reports WHERE email_id=OLD.id; END;",
    )?;
    Ok(())
}

pub fn sources(sql: &Connection, ids: &[String]) -> Result<HashMap<String, String>> {
    let mut result = HashMap::new();
    let exists = sql
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE name='chunk_sources'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    if !exists || ids.is_empty() {
        return Ok(result);
    }
    for batch in ids.chunks(500) {
        let placeholders = vec!["?"; batch.len()].join(",");
        let q = format!(
            "SELECT chunk_id, attachment_name FROM chunk_sources WHERE chunk_id IN ({placeholders})"
        );
        let mut stmt = sql.prepare(&q)?;
        let mut rows = stmt.query(params_from_iter(batch.iter()))?;
        while let Some(r) = rows.next()? {
            result.insert(r.get(0)?, r.get(1)?);
        }
    }
    Ok(result)
}

pub fn is_supported_extension(filename: &str) -> Option<String> {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))?;
    if SUPPORTED_EXTENSIONS.contains(&ext.as_str()) {
        Some(ext)
    } else {
        None
    }
}

/// Extract bounded plain text from a saved attachment file (runs inside `_attachment-worker`).
pub fn extract_file(path: &Path) -> Result<String> {
    let meta = fs::metadata(path)?;
    let size = meta.len();
    if size == 0 || size > MAX_FILE_BYTES {
        return Err(AppError::value("Attachment size limit"));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();

    match ext.as_str() {
        ".txt" | ".csv" | ".md" => extract_text(path),
        ".pdf" => extract_pdf(path),
        ".docx" | ".xlsx" | ".pptx" => extract_office(path, &ext),
        _ => Err(AppError::value("Unsupported attachment format")),
    }
}

fn extract_text(path: &Path) -> Result<String> {
    let raw = fs::read(path)?;
    if raw.starts_with(&[0xFF, 0xFE]) {
        let (decoded, _, had_errors) = encoding_rs::UTF_16LE.decode(&raw[2..]);
        if !had_errors {
            return Ok(pyjson::truncate_chars(&decoded, MAX_TEXT_CHARS).to_string());
        }
        return Err(AppError::value("Unsupported text encoding"));
    }
    if raw.starts_with(&[0xFE, 0xFF]) {
        let (decoded, _, had_errors) = encoding_rs::UTF_16BE.decode(&raw[2..]);
        if !had_errors {
            return Ok(pyjson::truncate_chars(&decoded, MAX_TEXT_CHARS).to_string());
        }
        return Err(AppError::value("Unsupported text encoding"));
    }
    if let Ok(utf8) = std::str::from_utf8(&raw) {
        let stripped = utf8.strip_prefix('\u{feff}').unwrap_or(utf8);
        return Ok(pyjson::truncate_chars(stripped, MAX_TEXT_CHARS).to_string());
    }
    let (decoded, _, had_errors) = encoding_rs::SHIFT_JIS.decode(&raw);
    if !had_errors {
        return Ok(pyjson::truncate_chars(&decoded, MAX_TEXT_CHARS).to_string());
    }
    Err(AppError::value("Unsupported text encoding"))
}

fn extract_pdf(path: &Path) -> Result<String> {
    let doc = lopdf::Document::load(path)
        .map_err(|_| AppError::value("Invalid or unreadable PDF attachment"))?;
    let pages = doc.get_pages();
    let mut parts: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    for (&page_num, _) in pages.iter().take(MAX_PDF_PAGES) {
        let text = doc.extract_text(&[page_num]).unwrap_or_default();
        let remaining = MAX_TEXT_CHARS.saturating_sub(total_chars);
        let kept = pyjson::truncate_chars(&text, remaining).to_string();
        total_chars += pyjson::char_len(&kept);
        parts.push(kept);
        if total_chars >= MAX_TEXT_CHARS {
            break;
        }
    }
    let joined = parts.join("\n");
    Ok(pyjson::truncate_chars(&joined, MAX_TEXT_CHARS).to_string())
}

fn extract_office(path: &Path, ext: &str) -> Result<String> {
    let file = File::open(path)?;
    let mut archive = ZipArchive::new(file)
        .map_err(|_| AppError::value("Invalid Office ZIP attachment"))?;
    if archive.len() > MAX_ZIP_ENTRIES {
        return Err(AppError::value("Office expansion limit"));
    }

    let mut total_uncompressed: u64 = 0;
    let mut names: Vec<String> = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive
            .by_index_raw(i)
            .map_err(|_| AppError::value("Invalid Office ZIP entry"))?;
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        if total_uncompressed > MAX_OFFICE_UNCOMPRESSED {
            return Err(AppError::value("Office expansion limit"));
        }
        let entry_name = entry
            .name()
            .map_err(|_| AppError::value("Invalid Office ZIP entry name"))?
            .into_owned();
        names.push(entry_name);
    }
    names.sort();

    let prefixes: &[&str] = match ext {
        ".docx" => &["word/document.xml", "word/header", "word/footer"],
        ".xlsx" => &["xl/sharedStrings.xml", "xl/worksheets/"],
        ".pptx" => &["ppt/slides/slide", "ppt/notesSlides/notesSlide"],
        _ => return Err(AppError::value("Unsupported attachment format")),
    };

    let mut parts: Vec<String> = Vec::new();
    let mut total_chars = 0usize;
    let mut actual_read_total: u64 = 0;

    for name in &names {
        if !name.ends_with(".xml") || !prefixes.iter().any(|p| name.starts_with(p)) {
            continue;
        }
        let mut entry = archive
            .by_name(name)
            .map_err(|_| AppError::value("Failed to read Office XML entry"))?;
        let mut xml_bytes = Vec::new();
        let remaining_bytes = MAX_OFFICE_UNCOMPRESSED.saturating_sub(actual_read_total) + 1;
        entry
            .by_ref()
            .take(remaining_bytes)
            .read_to_end(&mut xml_bytes)?;
        actual_read_total = actual_read_total.saturating_add(xml_bytes.len() as u64);
        if actual_read_total > MAX_OFFICE_UNCOMPRESSED {
            return Err(AppError::value("Office expansion limit"));
        }

        let mut reader = Reader::from_reader(xml_bytes.as_slice());
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        let mut inside_text_tag = false;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(ref e)) => {
                    let local = e.local_name();
                    let tag = local.as_ref();
                    inside_text_tag = tag == "t" || tag == "v";
                }
                Ok(Event::End(_)) => {
                    inside_text_tag = false;
                }
                Ok(Event::Text(e)) if inside_text_tag => {
                    let raw_str: &str = e.as_ref();
                    let unescaped = quick_xml::escape::unescape(raw_str)
                        .unwrap_or(std::borrow::Cow::Borrowed(raw_str));
                    if !unescaped.is_empty() {
                        let rem = MAX_TEXT_CHARS.saturating_sub(total_chars);
                        let kept = pyjson::truncate_chars(&unescaped, rem).to_string();
                        total_chars += pyjson::char_len(&kept);
                        parts.push(kept);
                        if total_chars >= MAX_TEXT_CHARS {
                            let joined = parts.join("\n");
                            return Ok(pyjson::truncate_chars(&joined, MAX_TEXT_CHARS).to_string());
                        }
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => return Err(AppError::value("Malformed Office XML")),
                _ => {}
            }
            buf.clear();
        }
    }

    let joined = parts.join("\n");
    Ok(pyjson::truncate_chars(&joined, MAX_TEXT_CHARS).to_string())
}

/// Spawn isolated `_attachment-worker` subprocess with sanitized environment (no API keys),
/// 1 GiB memory limit, and bounded timeout.
pub fn run_isolated_worker(path: &Path, timeout_secs: f64) -> Result<String> {
    let exe = std::env::current_exe()?;
    let mut cmd = Command::new(&exe);
    cmd.arg("_attachment-worker")
        .arg(path)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for allowed in [
        "PATH",
        "SYSTEMROOT",
        "WINDIR",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
        "LANG",
        "LC_ALL",
    ] {
        if let Ok(val) = std::env::var(allowed) {
            cmd.env(allowed, val);
        }
    }

    let mut child = cmd.spawn()?;
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs.max(0.1));

    loop {
        if let Some(rss) = process_guard::process_rss_bytes(pid)
            && rss > MAX_WORKER_MEMORY_BYTES
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(AppError::Other("Attachment parser memory limit".into()));
        }
        if let Some(status) = child.try_wait()? {
            let output = child.wait_with_output()?;
            if !status.success() {
                return Err(AppError::value("Attachment parser failed"));
            }
            let parsed: Value = serde_json::from_slice(&output.stdout)?;
            let text = parsed
                .get("text")
                .and_then(|v| v.as_str())
                .ok_or_else(|| AppError::value("Attachment text limit"))?;
            if pyjson::char_len(text) > MAX_TEXT_CHARS {
                return Err(AppError::value("Attachment text limit"));
            }
            return Ok(text.to_string());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(AppError::Timeout("Attachment parser timed out".into()));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Entrypoint for `outlook-rag _attachment-worker <file_path>`.
pub fn run_worker_main(file_path: &Path) -> i32 {
    let _guard = process_guard::constrain_memory_1gib().ok();
    match extract_file(file_path) {
        Ok(text) => {
            println!("{}", json!({"text": text}));
            0
        }
        Err(err) => {
            println!("{}", json!({"error_type": err.error_type()}));
            1
        }
    }
}

/// Extract attachments saved to temporary files via a callback `(idx_1based, target_path) -> Result<()>`.
pub fn process_saved_attachments<F>(
    entries: &[(String, u64)],
    total_count: usize,
    deadline: Instant,
    cancel_check: &dyn Fn() -> bool,
    mut save_fn: F,
) -> (Vec<ExtractedAttachment>, Vec<Value>)
where
    F: FnMut(usize, &Path) -> Result<()>,
{
    let mut found = Vec::new();
    let mut errors = Vec::new();
    let Ok(temp_dir) = tempfile::Builder::new()
        .prefix("outlook-rag-attachment-")
        .tempdir()
    else {
        errors.push(json!({"error_type": "OSError"}));
        return (found, errors);
    };

    for (idx, (raw_name, size)) in entries.iter().take(MAX_ATTACHMENTS_PER_MAIL).enumerate() {
        if cancel_check() {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            errors.push(json!({"error_type": "TimeBudget"}));
            break;
        }
        let remaining = (deadline - now).as_secs_f64().min(10.0);
        let name = pyjson::truncate_chars(raw_name, 255).to_string();
        let Some(ext) = is_supported_extension(&name) else {
            continue;
        };
        if *size == 0 || *size > MAX_FILE_BYTES {
            errors.push(json!({"attachment_name": name, "error_type": "ValueError"}));
            continue;
        }
        let target = temp_dir.path().join(format!("{}{ext}", idx + 1));
        let res = save_fn(idx + 1, &target).and_then(|()| run_isolated_worker(&target, remaining));
        let cleanup = if target.exists() {
            fs::remove_file(&target)
        } else {
            Ok(())
        };
        if cleanup.is_err() {
            errors.push(json!({"attachment_name": name, "error_type": "TemporaryFileCleanup"}));
        }
        match res {
            Ok(text) => {
                if !text.trim().is_empty() {
                    found.push(ExtractedAttachment { name, text });
                }
            }
            Err(err) => {
                errors.push(json!({"attachment_name": name, "error_type": err.error_type()}));
            }
        }
    }

    if total_count > MAX_ATTACHMENTS_PER_MAIL {
        errors.push(json!({
            "error_type": "AttachmentCountLimit",
            "omitted": total_count - MAX_ATTACHMENTS_PER_MAIL,
        }));
    }
    (found, errors)
}
