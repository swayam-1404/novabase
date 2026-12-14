//! Shared, dependency-free helpers for the NovaDB audit harness.

#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT: AtomicU64 = AtomicU64::new(1);

pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis())
}

pub fn next_id() -> u64 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Returns a unique, disposable directory below `audit/tmp`.
pub fn temp_dir(label: &str) -> PathBuf {
    let root = std::env::var_os("NOVADB_AUDIT")
        .map_or_else(|| std::env::temp_dir().join("novadb-audit"), PathBuf::from);
    let path = root
        .join("tmp")
        .join(format!("{label}-{}-{}", std::process::id(), next_id()));
    fs::create_dir_all(&path).expect("create temporary audit directory");
    path
}

pub fn escape(value: &str) -> String {
    let mut output = String::with_capacity(value.len() + 2);
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                write!(output, "\\u{:04x}", c as u32).expect("write to string");
            }
            c => output.push(c),
        }
    }
    output
}

pub fn quote(value: &str) -> String {
    format!("\"{}\"", escape(value))
}

/// Emits one machine-readable JSON object line.
pub fn emit(fields: &[(&str, String)]) {
    let body = fields
        .iter()
        .map(|(key, value)| format!("{}:{}", quote(key), value))
        .collect::<Vec<_>>()
        .join(",");
    println!("{{{body}}}");
}

pub fn json_string(value: impl AsRef<str>) -> String {
    quote(value.as_ref())
}

pub fn json_bool(value: bool) -> String {
    value.to_string()
}

pub fn json_num(value: impl std::fmt::Display) -> String {
    value.to_string()
}

pub fn summarize_error<T>(result: &Result<T, nova_core::error::NovaError>) -> String {
    match result {
        Ok(_) => "ok".to_owned(),
        Err(error) => format!("{error:?}"),
    }
}
