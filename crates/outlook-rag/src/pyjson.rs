//! Exact Python `json.dumps` compatibility and small cross-module utilities.
//!
//! Python's `json.dumps(..., sort_keys=True)` uses `", "` and `": "` separators
//! and `ensure_ascii=True` by default. Several persisted hashes (`embedding_identity`,
//! `index_name`, `query_cache`, `folder_identity`, `rotation_key`, `thread_documents`
//! key/fingerprint, metadata cursor signature) depend on exact byte-for-byte parity
//! with Python so existing SQLite/LanceDB indexes require zero re-embedding.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Serialize a JSON `Value` using Python's exact `json.dumps` formatting.
pub fn dumps(value: &Value, sort_keys: bool, ensure_ascii: bool) -> String {
    let mut out = String::new();
    write_value(value, sort_keys, ensure_ascii, &mut out);
    out
}

fn write_value(value: &Value, sort_keys: bool, ensure_ascii: bool, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                if f.fract() == 0.0 && f.abs() < 1e16 {
                    // Python formats `float` with `.0`, e.g. `1.0`.
                    let mut s = format!("{f}");
                    if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                        s.push_str(".0");
                    }
                    out.push_str(&s);
                } else {
                    out.push_str(&n.to_string());
                }
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_string(s, ensure_ascii, out),
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_value(item, sort_keys, ensure_ascii, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let mut entries: Vec<(&String, &Value)> = map.iter().collect();
                entries.sort_by(|a, b| a.0.cmp(b.0));
                for (idx, (k, v)) in entries.into_iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    write_string(k, ensure_ascii, out);
                    out.push_str(": ");
                    write_value(v, sort_keys, ensure_ascii, out);
                }
            } else {
                for (idx, (k, v)) in map.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(", ");
                    }
                    write_string(k, ensure_ascii, out);
                    out.push_str(": ");
                    write_value(v, sort_keys, ensure_ascii, out);
                }
            }
            out.push('}');
        }
    }
}

fn write_string(s: &str, ensure_ascii: bool, out: &mut String) {
    use std::fmt::Write;
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if ensure_ascii && (c as u32) >= 0x80 => {
                let code = c as u32;
                if code <= 0xFFFF {
                    let _ = write!(out, "\\u{code:04x}");
                } else {
                    let adj = code - 0x10000;
                    let high = 0xD800 + (adj >> 10);
                    let low = 0xDC00 + (adj & 0x3FF);
                    let _ = write!(out, "\\u{high:04x}\\u{low:04x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Lowercase hex SHA-256 of UTF-8 bytes.
pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Match SQLite's built-in `lower()`, which only folds ASCII A-Z -> a-z.
pub fn ascii_lower(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c
            }
        })
        .collect()
}

/// Truncate a string to at most `max_chars` Unicode scalar values.
pub fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

/// Return the number of Unicode scalar values (`len(s)` in Python).
pub fn char_len(text: &str) -> usize {
    text.chars().count()
}

/// Exact Python `fnmatch.fnmatchcase` matching (`*`, `?`, `[seq]`, `[!seq]`).
pub fn fnmatch_case(name: &str, pattern: &str) -> bool {
    let n: Vec<char> = name.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    fnmatch_impl(&n, &p)
}

fn fnmatch_impl(name: &[char], pat: &[char]) -> bool {
    let (mut ni, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ni: usize = 0;

    while ni < name.len() {
        if pi < pat.len() && pat[pi] == '?' {
            ni += 1;
            pi += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ni = ni;
        } else if pi < pat.len() && pat[pi] == '[' {
            if let Some((matched, next_pi)) = match_bracket(name[ni], pat, pi) {
                if matched {
                    ni += 1;
                    pi = next_pi;
                    continue;
                }
            } else if name[ni] == '[' {
                ni += 1;
                pi += 1;
                continue;
            }
            if let Some(sp) = star_pi {
                pi = sp + 1;
                star_ni += 1;
                ni = star_ni;
            } else {
                return false;
            }
        } else if pi < pat.len() && pat[pi] == name[ni] {
            ni += 1;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ni += 1;
            ni = star_ni;
        } else {
            return false;
        }
    }

    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

fn match_bracket(ch: char, pat: &[char], start: usize) -> Option<(bool, usize)> {
    let mut j = start + 1;
    if j >= pat.len() {
        return None;
    }
    let negate = if pat[j] == '!' {
        j += 1;
        true
    } else {
        false
    };
    if j < pat.len() && pat[j] == ']' {
        j += 1;
    }
    while j < pat.len() && pat[j] != ']' {
        j += 1;
    }
    if j >= pat.len() {
        return None;
    }
    let inner = &pat[(start + 1 + usize::from(negate))..j];
    let mut found = false;
    let mut k = 0;
    while k < inner.len() {
        if k + 2 < inner.len() && inner[k + 1] == '-' {
            if ch >= inner[k] && ch <= inner[k + 2] {
                found = true;
            }
            k += 3;
        } else {
            if ch == inner[k] {
                found = true;
            }
            k += 1;
        }
    }
    Some((if negate { !found } else { found }, j + 1))
}

/// Case-insensitive `fnmatch` matching Python `fnmatchcase(a.casefold(), b.casefold())`.
pub fn fnmatch_casefold(name: &str, pattern: &str) -> bool {
    fnmatch_case(&name.to_lowercase(), &pattern.to_lowercase())
}

/// Validate a 64-char lowercase hex SHA-256 mail ID.
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a 32-char lowercase hex job ID.
pub fn is_job_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Pack `f32` slice to raw little-endian bytes (matches Python `array("f", v).tobytes()`).
pub fn f32s_to_le_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for &v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

/// Unpack raw little-endian bytes to `Vec<f32>`.
pub fn le_bytes_to_f32s(bytes: &[u8]) -> Option<Vec<f32>> {
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4);
    for chunk in bytes.as_chunks::<4>().0 {
        out.push(f32::from_le_bytes(*chunk));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn python_dumps_matches_separators_and_ascii() {
        let v = json!({"b": "日本語", "a": 1, "c": [true, null, "x"]});
        assert_eq!(
            dumps(&v, true, true),
            r#"{"a": 1, "b": "\u65e5\u672c\u8a9e", "c": [true, null, "x"]}"#
        );
        assert_eq!(
            dumps(&v, true, false),
            r#"{"a": 1, "b": "日本語", "c": [true, null, "x"]}"#
        );
    }

    #[test]
    fn fnmatch_handles_wildcards_and_brackets() {
        assert!(fnmatch_casefold("Primary/Advertisements", "*/Advertisements"));
        assert!(fnmatch_casefold("Inbox/2025", "inbox/202[0-9]"));
        assert!(!fnmatch_casefold("Inbox/202a", "inbox/202[0-9]"));
        assert!(fnmatch_casefold("Inbox/202a", "inbox/202[!0-9]"));
    }
}
