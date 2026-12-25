//! Conservative plain-text cleaning (v1/v2/v3), Unicode-char chunking,
//! exact identifier extraction, and Sudachi.rs v0.7 Japanese morphological analysis.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use sudachi::analysis::Mode;
use sudachi::analysis::stateless_tokenizer::StatelessTokenizer;
use sudachi::analysis::Tokenize;
use sudachi::config::ConfigBuilder;
use sudachi::dic::dictionary::JapaneseDictionary;
use url::Url;

use crate::error::{AppError, Result};
use crate::paths;

// ---------------------------------------------------------------------------
// Lazy Sudachi.rs v0.7.0 Tokenizer (zero startup cost until first lexical call)
// ---------------------------------------------------------------------------

static TOKENIZER: OnceLock<std::result::Result<StatelessTokenizer<Arc<JapaneseDictionary>>, String>> =
    OnceLock::new();

/// Locate `system.dic` (SudachiDict-core V1 format) without requiring Python/uv.
pub fn find_sudachi_dict() -> Option<PathBuf> {
    // 1. Explicit environment variable override
    if let Ok(env_path) = std::env::var("OUTLOOK_RAG_SUDACHI_DICT")
        && !env_path.is_empty()
    {
        let p = PathBuf::from(env_path);
        if p.is_file() {
            return Some(p);
        }
        let nested = p.join("system.dic");
        if nested.is_file() {
            return Some(nested);
        }
    }

    // 2. Next to the executable (release bundle layout: outlook-rag.exe + resources/system.dic)
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [
            dir.join("resources").join("system.dic"),
            dir.join("sudachi").join("system.dic"),
            dir.join("system.dic"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 3. User-local AppData cache (%LOCALAPPDATA%\outlook-rag\sudachi\system.dic)
    let local_dic = paths::local_root()
        .join("outlook-rag")
        .join("sudachi")
        .join("system.dic");
    if local_dic.is_file() {
        return Some(local_dic);
    }

    // 4. Current working directory / dev workspace fallback (including existing Python .venv if present)
    if let Ok(cwd) = std::env::current_dir() {
        let mut cursor: Option<&Path> = Some(cwd.as_path());
        for _ in 0..4 {
            if let Some(dir) = cursor {
                for rel in [
                    "resources/system.dic",
                    ".venv/Lib/site-packages/sudachidict_core/resources/system.dic",
                    ".venv/lib/python3.12/site-packages/sudachidict_core/resources/system.dic",
                    ".venv/lib/python3.13/site-packages/sudachidict_core/resources/system.dic",
                    ".venv/lib/python3.11/site-packages/sudachidict_core/resources/system.dic",
                ] {
                    let p = dir.join(rel);
                    if p.is_file() {
                        return Some(p);
                    }
                }
                cursor = dir.parent();
            }
        }
    }

    None
}

fn get_tokenizer() -> Result<&'static StatelessTokenizer<Arc<JapaneseDictionary>>> {
    let res = TOKENIZER.get_or_init(|| {
        let dict_path = find_sudachi_dict().ok_or_else(|| {
            "Sudachi system dictionary (system.dic) not found. Place system.dic in <exe_dir>/resources/system.dic, %LOCALAPPDATA%\\outlook-rag\\sudachi\\system.dic, or set OUTLOOK_RAG_SUDACHI_DICT.".to_string()
        })?;
        let config = ConfigBuilder::from_embedded()
            .map_err(|e| format!("Failed to load embedded Sudachi config: {e}"))?
            .system_dict(&dict_path)
            .push_embedded()
            .build();
        let dict = JapaneseDictionary::from_cfg(&config)
            .map_err(|e| format!("Failed to load Sudachi dictionary {}: {e}", dict_path.display()))?;
        Ok(StatelessTokenizer::new(Arc::new(dict)))
    });
    match res {
        Ok(tok) => Ok(tok),
        Err(msg) => Err(AppError::Other(msg.clone())),
    }
}

const SKIP_POS: &[&str] = &["補助記号", "空白", "助詞", "助動詞"];

/// Tokenize text using Sudachi Mode A, lowercased normalized forms, excluding particles/aux/symbols/whitespace.
/// Matches Python `text.tokens` output identically.
pub fn tokens(text: &str) -> Result<String> {
    if text.is_empty() {
        return Ok(String::new());
    }
    let tokenizer = get_tokenizer()?;
    let morphemes = tokenizer
        .tokenize(text, Mode::A, false)
        .map_err(|e| AppError::Other(format!("Sudachi tokenization failed: {e}")))?;
    let mut words = Vec::with_capacity(morphemes.len());
    for m in morphemes.iter() {
        let pos0 = m.part_of_speech().first().map(String::as_str).unwrap_or("");
        if !SKIP_POS.contains(&pos0) {
            words.push(m.normalized_form().to_lowercase());
        }
    }
    Ok(words.join(" "))
}

/// Rust strings are valid UTF-8 (no lone surrogates). Provided for API parity.
pub fn safe_text(value: &str) -> String {
    value.to_string()
}

/// Convert UTF-16 slice (e.g. from Windows COM BSTR) combining valid surrogate pairs
/// and replacing only invalid lone surrogates with U+FFFD.
pub fn safe_utf16(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

// ---------------------------------------------------------------------------
// Identifier extraction (matches Python `storage.IDENTIFIER` regex identically)
// Pattern: (?<![A-Za-z0-9_-])[A-Za-z][A-Za-z0-9]{1,15}[-_][A-Za-z0-9]{2,16}(?![A-Za-z0-9_-])
// ---------------------------------------------------------------------------

#[inline]
fn is_id_boundary_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

pub fn identifiers(text: &str) -> BTreeSet<String> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut found = BTreeSet::new();
    let mut i = 0;

    while i < len {
        // Must start at a non-boundary-char position with an ASCII letter
        if bytes[i].is_ascii_alphabetic() && (i == 0 || !is_id_boundary_char(bytes[i - 1])) {
            // Find end of contiguous ASCII alphanumeric/underscore/hyphen token
            let start = i;
            // Prefix: [A-Za-z][A-Za-z0-9]{1,15} -> total 2..=16 chars
            let mut j = i + 1;
            while j < len && bytes[j].is_ascii_alphanumeric() {
                j += 1;
            }
            let prefix_len = j - start;
            if (2..=16).contains(&prefix_len)
                && j < len
                && (bytes[j] == b'-' || bytes[j] == b'_')
            {
                let sep = j;
                let mut k = sep + 1;
                while k < len && bytes[k].is_ascii_alphanumeric() {
                    k += 1;
                }
                let suffix_len = k - (sep + 1);
                if (2..=16).contains(&suffix_len) && (k == len || !is_id_boundary_char(bytes[k])) {
                    found.insert(text[start..k].to_ascii_lowercase());
                    i = k;
                    continue;
                }
            }
            // Skip past the entire contiguous id-boundary run so interior letters can't match
            let mut skip = j;
            while skip < len && is_id_boundary_char(bytes[skip]) {
                skip += 1;
            }
            i = skip;
        } else {
            i += 1;
        }
    }
    found
}

// ---------------------------------------------------------------------------
// Text cleaning (v1 / v2 / v3) — exact parity with Python `text.clean_body`
// ---------------------------------------------------------------------------

struct CleanRegexes {
    orig_or_wrote: Regex,
    from_header: Regex,
    sent_header: Regex,
    subject_header: Regex,
    invisible: Regex,
    unsubscribe: Regex,
    image_url: Regex,
    any_url: Regex,
    triple_nl: Regex,
    v3_header: Regex,
    v3_quote: Regex,
    v3_fwd_subject: Regex,
    para_split: Regex,
    sentence_boundary: Regex,
}

fn clean_regexes() -> &'static CleanRegexes {
    static RE: OnceLock<CleanRegexes> = OnceLock::new();
    RE.get_or_init(|| CleanRegexes {
        orig_or_wrote: Regex::new(r"(?i)^\s*(?:-{3,}\s*Original Message\s*-{3,}|On .{5,200}wrote:)").unwrap(),
        from_header: Regex::new(r"(?i)^\s*(?:From|差出人)\s*[:：]").unwrap(),
        sent_header: Regex::new(r"(?im)^\s*(?:Sent|送信日時|送信日)\s*[:：]").unwrap(),
        subject_header: Regex::new(r"(?im)^\s*(?:Subject|件名)\s*[:：]").unwrap(),
        invisible: Regex::new("[\u{00ad}\u{034f}\u{200b}\u{200c}\u{200e}\u{200f}\u{2060}\u{feff}]").unwrap(),
        unsubscribe: Regex::new(r"(?i)^\s*(?:配信停止(?:はこちら|をご希望|のお手続き)|購読解除(?:はこちら|のお手続き)|unsubscribe\b)").unwrap(),
        image_url: Regex::new(r"(?i)^\s*<?https?://\S+\.(?:png|gif|jpe?g|webp)(?:\?[^\s>]*)?>?\s*$").unwrap(),
        any_url: Regex::new(r"https?://[^\s<>]+").unwrap(),
        triple_nl: Regex::new(r"\n{3,}").unwrap(),
        v3_header: Regex::new(r"(?i)^\s*(?:From|To|Cc|Sent|Date|Subject|差出人|宛先|送信日時|件名)\s*[:：]").unwrap(),
        v3_quote: Regex::new(r"(?m)^\s*> ?").unwrap(),
        v3_fwd_subject: Regex::new(r"(?i)^\s*(?:fw|fwd|転送)\s*[:：]").unwrap(),
        para_split: Regex::new(r"\n\s*\n").unwrap(),
        sentence_boundary: Regex::new(r"[。！？!?]|[.]\s|\n|\s+").unwrap(),
    })
}

pub fn clean_body(body: &str, version: u8) -> Result<String> {
    let re = clean_regexes();
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    if version == 3 {
        let cleaned = clean_body(&normalized, 2)?;
        let has_significant = cleaned
            .lines()
            .any(|line| !line.trim().is_empty() && !re.v3_header.is_match(line));
        if has_significant {
            return Ok(cleaned);
        }
        return Ok(re.v3_quote.replace_all(&normalized, "").trim().to_string());
    }
    if version != 1 && version != 2 {
        return Err(AppError::value("text_cleaning_version must be 1, 2 or 3"));
    }

    let source: Vec<&str> = splitlines_py(&normalized);
    let mut lines: Vec<String> = Vec::new();
    for (position, &raw_line) in source.iter().enumerate() {
        let mut line = raw_line.to_string();
        if re.orig_or_wrote.is_match(&line) {
            break;
        }
        if version == 2 {
            if lines.iter().any(|prev| !prev.trim().is_empty()) && re.from_header.is_match(&line) {
                let end = (position + 8).min(source.len());
                let header = source[position..end].join("\n");
                if re.sent_header.is_match(&header) && re.subject_header.is_match(&header) {
                    break;
                }
            }
            if line == "-- " && !lines.is_empty() {
                let rest = source[position..].join("\n");
                if rest.chars().count() <= 800 {
                    break;
                }
            }
            if re.invisible.is_match(&line) {
                line = re.invisible.replace_all(&line, "").into_owned();
            }
            if re.unsubscribe.is_match(&line) {
                continue;
            }
            if re.image_url.is_match(&line) {
                continue;
            }
            if re.any_url.is_match(&line) {
                line = re
                    .any_url
                    .replace_all(&line, |caps: &regex::Captures| {
                        let value = &caps[0];
                        if value.chars().count() <= 160 {
                            return value.to_string();
                        }
                        if let Ok(parsed) = Url::parse(value)
                            && let Some(host) = parsed.host_str()
                        {
                            let netloc = match parsed.port() {
                                Some(port) => format!("{host}:{port}"),
                                None => host.to_string(),
                            };
                            return format!("{}://{netloc}/", parsed.scheme());
                        }
                        value.to_string()
                    })
                    .into_owned();
            }
        }
        if !line.trim_start().starts_with('>') {
            lines.push(line.trim_end().to_string());
        }
    }
    let joined = lines.join("\n");
    Ok(re.triple_nl.replace_all(&joined, "\n\n").trim().to_string())
}

/// Match Python `str.splitlines()` on already-LF-normalized text.
fn splitlines_py(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let trimmed = s.strip_suffix('\n').unwrap_or(s);
    trimmed.split('\n').collect()
}

/// Chunk email subject + body identically to Python `text.chunks` (Unicode scalar offsets!).
pub fn chunks(
    subject: &str,
    body: &str,
    size: usize,
    overlap: usize,
    cleaning_version: u8,
) -> Result<Vec<String>> {
    let re = clean_regexes();
    let text = if cleaning_version == 3 && re.v3_fwd_subject.is_match(subject) {
        let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
        re.v3_quote.replace_all(&normalized, "").trim().to_string()
    } else {
        clean_body(body, cleaning_version)?
    };
    if text.is_empty() {
        return Ok(vec![format!("Subject: {subject}")]);
    }
    if cleaning_version == 3 {
        return Ok(paragraph_chunks(&text, size, overlap)
            .into_iter()
            .map(|part| format!("Subject: {subject}\n\n{part}"))
            .collect());
    }

    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    let mut output = Vec::new();
    let mut start = 0usize;
    while start < total {
        let mut end = (start + size).min(total);
        if end < total {
            let half = start + size / 2;
            if let Some(rel) = chars[half..end].iter().rposition(|&c| c == '\n') {
                let boundary = half + rel;
                if boundary > start {
                    end = boundary;
                }
            }
        }
        let slice: String = chars[start..end].iter().collect();
        output.push(format!("Subject: {subject}\n\n{slice}"));
        if end == total {
            break;
        }
        start = (start + 1).max(end.saturating_sub(overlap));
    }
    Ok(output)
}

/// Exact Python `text.paragraph_chunks` (Unicode scalar counts).
pub fn paragraph_chunks(text: &str, size: usize, overlap: usize) -> Vec<String> {
    let re = clean_regexes();
    let mut atoms: Vec<String> = Vec::new();
    for paragraph in re.para_split.split(text) {
        let char_offsets: Vec<usize> = paragraph
            .char_indices()
            .map(|(b, _)| b)
            .chain(std::iter::once(paragraph.len()))
            .collect();
        let total = char_offsets.len() - 1;
        let mut start = 0usize;
        while start < total {
            let mut end = (start + size).min(total);
            if end < total {
                let half = start + size / 2;
                let window = &paragraph[char_offsets[half]..char_offsets[end]];
                if let Some(last) = re.sentence_boundary.find_iter(window).last() {
                    let boundary_byte = char_offsets[half] + last.end();
                    let boundary_char = paragraph[..boundary_byte].chars().count();
                    end = boundary_char;
                }
            }
            atoms.push(paragraph[char_offsets[start]..char_offsets[end]].to_string());
            start = end;
        }
    }

    let mut output: Vec<String> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for atom in atoms {
        if !current.is_empty() {
            let candidate_len = joined_char_len(&current, Some(&atom));
            if candidate_len > size {
                output.push(current.join("\n\n"));
                let mut suffix: Vec<String> = Vec::new();
                for block in current.iter().rev() {
                    let mut test = vec![block.clone()];
                    test.extend(suffix.iter().cloned());
                    if joined_char_len(&test, None) > overlap {
                        break;
                    }
                    suffix.insert(0, block.clone());
                }
                current = if joined_char_len(&suffix, Some(&atom)) <= size {
                    suffix
                } else {
                    Vec::new()
                };
            }
        }
        current.push(atom);
    }
    if !current.is_empty() {
        output.push(current.join("\n\n"));
    }
    output
}

fn joined_char_len(blocks: &[String], extra: Option<&str>) -> usize {
    let count = blocks.len() + usize::from(extra.is_some());
    if count == 0 {
        return 0;
    }
    let sep = (count - 1) * 2;
    let body: usize = blocks.iter().map(|b| b.chars().count()).sum::<usize>()
        + extra.map_or(0, |e| e.chars().count());
    body + sep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifier_extraction_matches_python_rules() {
        let ids = identifiers("Check HT-5639, INV_1047, not HN-56390x-1 or x-12 or A-12");
        assert!(ids.contains("ht-5639"));
        assert!(ids.contains("inv_1047"));
        assert!(!ids.contains("hn-56390x"));
        assert!(!ids.contains("x-12"));
        assert!(!ids.contains("a-12"));
    }

    #[test]
    fn clean_body_v2_and_v3_behave_conservatively() {
        let body = "承認しました。\n\nFrom: Alice\nSent: 2026-10-01\nSubject: Re: PCIe\nOld quote";
        assert_eq!(clean_body(body, 2).unwrap(), "承認しました。");
        let quote_only = "> 承認事項: PCIe Gen7";
        assert_eq!(clean_body(quote_only, 2).unwrap(), "");
        assert_eq!(clean_body(quote_only, 3).unwrap(), "承認事項: PCIe Gen7");
    }
}
