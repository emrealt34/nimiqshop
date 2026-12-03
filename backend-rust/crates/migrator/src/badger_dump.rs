//! Streaming JSONL BadgerDB dump reader and UTF-8 / control-character repair (`L-02`).
//!
//! Supports both lossless base64-encoded BadgerDB exports:
//! `{"key":"...","value_b64":"..."}` (and optional `"key_b64":"..."`)
//! as well as human-readable JSON exports:
//! `{"key":"...","value":{...}}`.

use std::io::BufRead;

use base64::engine::general_purpose::STANDARD as BASE64_STD;
use base64::Engine;
use serde::Deserialize;
use serde_json::Value;
use thiserror::Error;

/// Errors returned while parsing a BadgerDB JSONL dump.
#[derive(Debug, Error)]
pub enum DumpError {
    #[error("I/O error reading BadgerDB dump at line {line}: {source}")]
    Io {
        line: usize,
        #[source]
        source: std::io::Error,
    },
    #[error("malformed JSONL record at line {line}: {message}")]
    MalformedLine { line: usize, message: String },
    #[error("invalid base64 payload at line {line} for key '{key}': {message}")]
    InvalidBase64 {
        line: usize,
        key: String,
        message: String,
    },
    #[error("missing both 'value_b64' and 'value' at line {line} for key '{key}'")]
    MissingValue { line: usize, key: String },
}

/// Raw JSONL line envelope emitted by `export-badger-to-jsonl.go` or test fixtures.
#[derive(Debug, Deserialize)]
struct RawDumpLine {
    #[serde(default)]
    key: Option<String>,
    #[serde(default)]
    key_b64: Option<String>,
    #[serde(default)]
    value_b64: Option<String>,
    #[serde(default)]
    value: Option<Value>,
}

/// A single parsed and UTF-8-repaired BadgerDB key/value record.
#[derive(Debug, Clone)]
pub struct BadgerRecord {
    pub line_number: usize,
    pub key: String,
    /// Raw UTF-8-repaired string representation of the BadgerDB value.
    pub raw_text: String,
    /// Parsed JSON value (if the BadgerDB value was valid JSON after repair), with all
    /// nested strings sanitized against control characters.
    pub json_value: Option<Value>,
    /// Number of UTF-8 / control-character repairs performed on this record.
    pub repaired_utf8_fields: u64,
}

/// Result of sanitizing a byte slice or string (`L-02` fix).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizeResult {
    pub text: String,
    pub repaired: bool,
}

/// Repairs invalid UTF-8 byte sequences (e.g., byte-sliced multi-byte Turkish or emoji
/// strings from the old Go backend) using `String::from_utf8_lossy` and strips unsafe
/// ASCII C0/DEL control characters (preserving `\n`, `\r`, and `\t`).
pub fn repair_utf8_bytes(bytes: &[u8]) -> SanitizeResult {
    let mut repaired = false;
    let lossy = match std::str::from_utf8(bytes) {
        Ok(valid) => valid.to_string(),
        Err(_) => {
            repaired = true;
            String::from_utf8_lossy(bytes).into_owned()
        }
    };

    let cleaned = strip_control_chars(&lossy);
    if cleaned.repaired {
        repaired = true;
    }

    SanitizeResult {
        text: cleaned.text,
        repaired,
    }
}

/// Strips unsafe control characters (`0x00..=0x08`, `0x0B`, `0x0C`, `0x0E..=0x1F`, `0x7F`,
/// and C1 control range `U+0080..=U+009F`) while preserving `\n`, `\r`, `\t`, and all
/// valid printable Unicode characters.
pub fn strip_control_chars(input: &str) -> SanitizeResult {
    let mut out = String::with_capacity(input.len());
    let mut repaired = false;

    for ch in input.chars() {
        let code = ch as u32;
        let is_bad_ctrl = (code <= 0x08)
            || code == 0x0B
            || code == 0x0C
            || (0x0E..=0x1F).contains(&code)
            || code == 0x7F
            || (0x80..=0x9F).contains(&code);

        if is_bad_ctrl {
            repaired = true;
        } else {
            out.push(ch);
        }
    }

    SanitizeResult {
        text: out,
        repaired,
    }
}

/// Recursively sanitizes all string values inside a `serde_json::Value` against unsafe
/// control characters. Returns the number of strings repaired.
pub fn sanitize_json_value(value: &mut Value) -> u64 {
    match value {
        Value::String(s) => {
            let res = strip_control_chars(s);
            if res.repaired {
                *s = res.text;
                1
            } else {
                0
            }
        }
        Value::Array(items) => items.iter_mut().map(sanitize_json_value).sum(),
        Value::Object(map) => {
            let mut count = 0;
            for (_, v) in map.iter_mut() {
                count += sanitize_json_value(v);
            }
            count
        }
        _ => 0,
    }
}

/// Parses a single JSONL line into a [`BadgerRecord`], returning `Ok(None)` for blank lines.
pub fn parse_dump_line(line: &str, line_number: usize) -> Result<Option<BadgerRecord>, DumpError> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let raw: RawDumpLine = serde_json::from_str(trimmed).map_err(|e| DumpError::MalformedLine {
        line: line_number,
        message: e.to_string(),
    })?;

    let mut repaired_count: u64 = 0;

    let key = if let Some(k_b64) = raw.key_b64 {
        let key_bytes = BASE64_STD
            .decode(k_b64.trim())
            .map_err(|e| DumpError::InvalidBase64 {
                line: line_number,
                key: "<key_b64>".to_string(),
                message: e.to_string(),
            })?;
        let res = repair_utf8_bytes(&key_bytes);
        if res.repaired {
            repaired_count += 1;
        }
        res.text
    } else if let Some(k) = raw.key {
        let res = strip_control_chars(&k);
        if res.repaired {
            repaired_count += 1;
        }
        res.text
    } else {
        return Err(DumpError::MalformedLine {
            line: line_number,
            message: "missing 'key' or 'key_b64'".to_string(),
        });
    };

    if let Some(val_b64) = raw.value_b64 {
        let raw_bytes =
            BASE64_STD
                .decode(val_b64.trim())
                .map_err(|e| DumpError::InvalidBase64 {
                    line: line_number,
                    key: key.clone(),
                    message: e.to_string(),
                })?;

        let repaired = repair_utf8_bytes(&raw_bytes);
        if repaired.repaired {
            repaired_count += 1;
        }

        let mut json_value = serde_json::from_str::<Value>(&repaired.text).ok();
        if let Some(ref mut v) = json_value {
            repaired_count += sanitize_json_value(v);
        }

        return Ok(Some(BadgerRecord {
            line_number,
            key,
            raw_text: repaired.text,
            json_value,
            repaired_utf8_fields: repaired_count,
        }));
    }

    if let Some(mut val) = raw.value {
        repaired_count += sanitize_json_value(&mut val);
        let raw_text = match &val {
            Value::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        return Ok(Some(BadgerRecord {
            line_number,
            key,
            raw_text,
            json_value: Some(val),
            repaired_utf8_fields: repaired_count,
        }));
    }

    Err(DumpError::MissingValue {
        line: line_number,
        key,
    })
}

/// Reads all non-empty records from a buffered JSONL BadgerDB dump reader.
pub fn read_badger_dump<R: BufRead>(reader: R) -> Result<Vec<BadgerRecord>, DumpError> {
    let mut records = Vec::new();
    for (idx, line_res) in reader.lines().enumerate() {
        let line_number = idx + 1;
        let line = line_res.map_err(|source| DumpError::Io {
            line: line_number,
            source,
        })?;
        if let Some(rec) = parse_dump_line(&line, line_number)? {
            records.push(rec);
        }
    }
    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_truncated_multibyte_utf8_and_control_chars() {
        // "İstanbul" truncated mid-UTF-8 byte sequence + embedded NUL & BEL control bytes
        let mut raw = b"{\"subject\":\"Sipari\xc5\x9f \x00\x07".to_vec();
        raw.push(0xC3); // orphaned leading UTF-8 byte from Go byte-slice truncation
        raw.extend_from_slice(b"\"}");

        let res = repair_utf8_bytes(&raw);
        assert!(res.repaired);
        assert!(res.text.contains("Sipariş "));
        assert!(res.text.contains('\u{FFFD}'));
        assert!(!res.text.contains('\0'));
        assert!(!res.text.contains('\x07'));

        let parsed: Value = serde_json::from_str(&res.text).expect("valid JSON after repair");
        assert!(parsed["subject"].as_str().unwrap().starts_with("Sipariş "));
    }

    #[test]
    fn parses_both_value_b64_and_inline_value_formats() {
        let b64 = BASE64_STD.encode(r#"{"id":"u1","nimiq_address":"NQ07 0000 0000 0000 0000 0000 0000 0000 0000"}"#);
        let line1 = format!(r#"{{"key":"user:u1","value_b64":"{b64}"}}"#);
        let line2 = r#"{"key":"env:SITE_NAME","value":{"key":"SITE_NAME","value":"NimShop"}}"#;

        let r1 = parse_dump_line(&line1, 1).unwrap().unwrap();
        assert_eq!(r1.key, "user:u1");
        assert_eq!(r1.json_value.unwrap()["id"], "u1");
        assert_eq!(r1.repaired_utf8_fields, 0);

        let r2 = parse_dump_line(line2, 2).unwrap().unwrap();
        assert_eq!(r2.key, "env:SITE_NAME");
        assert_eq!(r2.json_value.unwrap()["value"], "NimShop");
    }
}
