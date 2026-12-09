//! Input boundary for rebuildup.textgen (Issue #107 / ADR boundary
//! rules) — native Rust port of `input.ts`.
//!
//! A task input is a strict allowlist of named fields. Unknown keys
//! are rejected, required fields must be non-empty strings, every
//! string is length-capped, and a credential-pattern scan fails closed
//! before any bytes reach a provider. Secret material is never sent
//! to a generator: the scan reports field paths and pattern names
//! only — never the matched value.

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use crate::model::{Result, TaskSpec, TextgenError};

#[derive(Debug, Clone, Copy)]
pub struct TextgenLimits {
    pub max_input_chars: u64,
}

pub const DEFAULT_LIMITS: TextgenLimits = TextgenLimits {
    max_input_chars: 200_000,
};

///
/// High-confidence credential patterns. Deliberately narrow: diffs
/// and conventions legitimately contain the words "token"/"key", so
/// only shapes that are almost certainly live secrets trigger the
/// guard.
fn secret_patterns() -> &'static [(&'static str, Regex)] {
    static PATTERNS: OnceLock<Vec<(&'static str, Regex)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            (
                "pem_private_key",
                Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----").unwrap(),
            ),
            (
                "openai_style_key",
                Regex::new(r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}\b").unwrap(),
            ),
            (
                "github_token",
                Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b").unwrap(),
            ),
            (
                "github_pat",
                Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{20,}\b").unwrap(),
            ),
            (
                "slack_token",
                Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{10,}\b").unwrap(),
            ),
            (
                "aws_access_key_id",
                Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").unwrap(),
            ),
            (
                "google_api_key",
                Regex::new(r"\bAIza[0-9A-Za-z_-]{35}\b").unwrap(),
            ),
            (
                "jwt",
                Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
                    .unwrap(),
            ),
            (
                "bearer_token",
                Regex::new(r"\bBearer\s+[A-Za-z0-9._~+/=-]{20,}\b").unwrap(),
            ),
        ]
    })
    .as_slice()
}

/// JS `String(value).length` — UTF-16 code units, matching the TS
/// implementation's length accounting.
pub fn js_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// JS number → JSON value: integral floats serialize without a
/// decimal part, matching `JSON.stringify`/`String(n)` semantics.
pub fn js_num_value(n: f64) -> Value {
    if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
        Value::from(n as i64)
    } else {
        serde_json::json!(n)
    }
}

/// JS `String(v)` for the normalized value domain (string | number).
pub fn js_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else {
                // JS String(1.5) === "1.5"; integral floats print
                // without a decimal point.
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 && f.abs() < 9.0e15 {
                    format!("{}", f as i64)
                } else {
                    format!("{f}")
                }
            }
        }
        _ => String::new(),
    }
}

fn detail(pairs: &[(&str, Value)]) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    m
}

///
/// Validate a raw JSON payload against the task's input contract.
/// Returns a normalized record containing only allowed fields.
pub fn validate_task_input(
    spec: &TaskSpec,
    raw: &Value,
    limits: TextgenLimits,
) -> Result<IndexMap<String, Value>> {
    let obj = match raw.as_object() {
        Some(o) => o,
        None => {
            return Err(TextgenError::simple(
                "input_invalid",
                "bad_request",
                "task input must be a JSON object",
            ));
        }
    };

    let mut unknown: Vec<&str> = obj
        .keys()
        .filter(|k| !spec.input_fields.contains(&k.as_str()))
        .map(|k| k.as_str())
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        let mut allowed: Vec<&str> = spec.input_fields.to_vec();
        allowed.sort();
        return Err(TextgenError::new(
            "input_unknown_field",
            "bad_request",
            format!("input contains fields not allowed for task {}", spec.kind.as_str()),
            detail(&[
                (
                    "fields",
                    Value::Array(unknown.iter().map(|f| json_str(f)).collect()),
                ),
                (
                    "allowed",
                    Value::Array(allowed.iter().map(|f| json_str(f)).collect()),
                ),
            ]),
        ));
    }

    let mut normalized: IndexMap<String, Value> = IndexMap::new();
    for (key, value) in obj {
        if value.is_null() {
            continue;
        }
        match value {
            Value::String(_) => {
                normalized.insert(key.clone(), value.clone());
            }
            Value::Number(n) if key == "candidates" => {
                let v = n.as_f64().unwrap_or(0.0).floor();
                normalized.insert(key.clone(), json_num(v));
            }
            _ => {
                return Err(TextgenError::new(
                    "input_invalid",
                    "bad_request",
                    format!(
                        "input field \"{key}\" must be a string{}",
                        if key == "candidates" { " or number" } else { "" }
                    ),
                    detail(&[("field", json_str(key))]),
                ));
            }
        }
    }

    for key in spec.required_input {
        let ok = matches!(normalized.get(*key), Some(Value::String(s)) if !s.trim().is_empty());
        if !ok {
            return Err(TextgenError::new(
                "input_missing_field",
                "bad_request",
                format!(
                    "task {} requires non-empty input field \"{key}\"",
                    spec.kind.as_str()
                ),
                detail(&[("field", json_str(key))]),
            ));
        }
    }

    // Optional fields may be omitted but must be non-empty when
    // present.
    for key in spec.input_fields {
        if spec.required_input.contains(key) {
            continue;
        }
        if let Some(Value::String(s)) = normalized.get(*key) {
            if s.trim().is_empty() {
                normalized.shift_remove(*key);
            }
        }
    }

    // Total payload cap before the secret scan (bounds scan cost too).
    let total_chars: u64 = normalized
        .values()
        .map(|v| js_len(&js_string(v)) as u64)
        .sum();
    if total_chars > limits.max_input_chars {
        return Err(TextgenError::new(
            "input_too_large",
            "bad_request",
            format!(
                "task input exceeds maxInputChars ({})",
                limits.max_input_chars
            ),
            detail(&[
                ("chars", json!(total_chars)),
                ("max", json!(limits.max_input_chars)),
            ]),
        ));
    }

    // Credential guard: fail closed, report locations only.
    let mut fields: Vec<String> = Vec::new();
    let mut patterns: Vec<String> = Vec::new();
    for (key, value) in &normalized {
        let text = js_string(value);
        for (name, re) in secret_patterns() {
            if re.is_match(&text) {
                if !fields.contains(key) {
                    fields.push(key.clone());
                }
                if !patterns.iter().any(|p| p == name) {
                    patterns.push((*name).to_string());
                }
            }
        }
    }
    if !fields.is_empty() {
        fields.sort();
        patterns.sort();
        return Err(TextgenError::new(
            "input_secret_detected",
            "policy",
            "input contains credential-shaped material; refusing to send it to a generator",
            detail(&[
                (
                    "fields",
                    Value::Array(fields.iter().map(|f| json_str(f)).collect()),
                ),
                (
                    "patterns",
                    Value::Array(patterns.iter().map(|p| json_str(p)).collect()),
                ),
            ]),
        ));
    }

    Ok(normalized)
}

fn json_str(s: &str) -> Value {
    Value::String(s.to_string())
}

fn json_num(v: f64) -> Value {
    if v.fract() == 0.0 && v.abs() < 9.0e15 {
        serde_json::Number::from(v as i64).into()
    } else {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// Parse a JSON payload from text; structured error on failure.
pub fn parse_input_json(text: &str, spec: &TaskSpec) -> Result<Value> {
    if text.trim().is_empty() {
        return Err(TextgenError::new(
            "input_required",
            "bad_request",
            format!(
                "task {} requires a JSON input payload on stdin or --input",
                spec.kind.as_str()
            ),
            Map::new(),
        ));
    }
    serde_json::from_str::<Value>(text).map_err(|e| {
        TextgenError::new(
            "input_invalid",
            "bad_request",
            format!("input is not valid JSON: {e}"),
            Map::new(),
        )
    })
}
