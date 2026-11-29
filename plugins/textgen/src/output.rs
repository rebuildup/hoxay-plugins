//! Output validation for rebuildup.textgen (Issue #107) — native Rust
//! port of `output.ts`.
//!
//! Provider output is untrusted: it is extracted, normalized, and
//! checked against the task's output contract before it is returned.
//! Empty output, runaway length, control characters, and stray code
//! fences are rejected with structured errors — never silently
//! repaired into a different meaning.

use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

use crate::input::js_len;
use crate::model::{
    GenerationResult, OutputShape, PrContentResult, Result, TaskSpec, TextgenError,
};

/// True when the string contains C0 control chars other than \n and
/// \t, or DEL. (JS iterates UTF-16 code units; every control char is
/// a single-unit BMP code point, so char iteration is equivalent.)
fn has_control_chars(text: &str) -> bool {
    text.chars().any(|c| {
        let code = c as u32;
        if code == 0x0a || code == 0x09 {
            return false; // \n, \t are legitimate
        }
        code < 0x20 || code == 0x7f
    })
}

fn fence_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^```[A-Za-z0-9_-]*\s*\n?([\s\S]*?)\n?```\s*$").unwrap()
    })
}

fn fail(code: &str, message: impl Into<String>) -> TextgenError {
    TextgenError::simple(code, "invalid_output", message)
}

fn fail_details(
    code: &str,
    message: impl Into<String>,
    details: serde_json::Map<String, Value>,
) -> TextgenError {
    TextgenError::new(code, "invalid_output", message, details)
}

fn task_detail(spec: &TaskSpec) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("task".into(), Value::String(spec.kind.as_str().to_string()));
    m
}

/// Strip a single wrapping code fence; report whether one was
/// removed.
fn unwrap_fence(text: &str) -> (String, bool) {
    let trimmed = text.trim();
    if let Some(caps) = fence_re().captures(trimmed) {
        let inner = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        (inner.trim().to_string(), true)
    } else {
        (text.to_string(), false)
    }
}

fn check_clean(text: &str, spec: &TaskSpec, label: &str) -> Result<String> {
    if has_control_chars(text) {
        return Err(fail_details(
            "output_control_chars",
            format!("{label} contains control characters"),
            task_detail(spec),
        ));
    }
    if js_len(text) > spec.max_output_chars {
        let mut d = task_detail(spec);
        d.insert("chars".into(), Value::from(js_len(text) as u64));
        d.insert("max".into(), Value::from(spec.max_output_chars as u64));
        return Err(fail_details(
            "output_too_long",
            format!(
                "{label} exceeds maxOutputChars ({})",
                spec.max_output_chars
            ),
            d,
        ));
    }
    Ok(text.to_string())
}

/// Locate the first balanced block; returns the block text and its
/// end offset (byte offset in the input — all delimiters are ASCII).
fn extract_first_balanced_block(text: &str, opener: u8, closer: u8) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let start = bytes.iter().position(|&b| b == opener)?;
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    for i in start..bytes.len() {
        let ch = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == b'\\' {
                escaped = true;
            } else if ch == b'"' {
                in_string = false;
            }
            continue;
        }
        if ch == b'"' {
            in_string = true;
            continue;
        }
        if ch == opener {
            depth += 1;
        } else if ch == closer {
            depth -= 1;
            if depth == 0 {
                return Some((start, i + 1));
            }
        }
    }
    None
}

///
/// Escape raw `\n`/`\r`/`\t` that appear inside JSON string literals.
/// Characters outside strings (legal JSON whitespace) are untouched.
fn escape_raw_controls_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            out.push(ch);
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_string = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

///
/// Parse provider JSON output (Issue #186 / #132).
///
/// Strict `JSON.parse` runs first and is unchanged; only on its
/// failure do we apply a conservative second chance:
///
/// 1. extract the FIRST balanced `{...}`/`[...]` block, scanning with
///    string-literal and escape awareness (never guessing at missing
///    or extra structure),
/// 2. require the block to be followed by whitespace only — trailing
///    content such as a second JSON value stays an error,
/// 3. escape raw control characters (`\n`, `\r`, `\t`) that appear
///    INSIDE JSON string literals only — whitespace between tokens is
///    already legal JSON and is untouched,
/// 4. re-parse strictly.
///
/// Anything still unparseable — truncated JSON, unbalanced braces,
/// multiple top-level values, non-JSON prose — fails with the same
/// `output_invalid_json` error as before.
fn parse_json_output(text: &str, opener: u8, closer: u8, spec: &TaskSpec) -> Result<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        return Ok(v);
    }
    let block = extract_first_balanced_block(text, opener, closer);
    let invalid = || {
        fail(
            "output_invalid_json",
            format!("task {} output is not valid JSON", spec.kind.as_str()),
        )
    };
    let (start, end) = match block {
        Some(b) => b,
        None => return Err(invalid()),
    };
    if !text[end..].trim().is_empty() {
        return Err(invalid());
    }
    let candidate = escape_raw_controls_in_strings(&text[start..end]);
    serde_json::from_str::<Value>(&candidate).map_err(|_| invalid())
}

fn validate_text(spec: &TaskSpec, raw: &str) -> Result<GenerationResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(fail(
            "output_empty",
            format!("task {} produced empty output", spec.kind.as_str()),
        ));
    }
    let (text, unwrapped) = unwrap_fence(trimmed);
    if text.trim().is_empty() {
        return Err(fail(
            "output_empty",
            format!("task {} produced empty output", spec.kind.as_str()),
        ));
    }
    // A single wrapping fence is a common model habit and is
    // normalized; interior fences mean the model emitted structure we
    // did not ask for.
    if !unwrapped && text.contains("```") {
        return Err(fail_details(
            "output_unexpected_fence",
            format!("task {} output contains a code fence", spec.kind.as_str()),
            task_detail(spec),
        ));
    }
    Ok(GenerationResult::Text(check_clean(
        text.trim(),
        spec,
        "output",
    )?))
}

fn validate_text_list(
    spec: &TaskSpec,
    raw: &str,
    requested: usize,
) -> Result<GenerationResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(fail(
            "output_empty",
            format!("task {} produced empty output", spec.kind.as_str()),
        ));
    }

    let mut candidates: Vec<String>;
    if trimmed.starts_with('[') {
        let parsed = parse_json_output(trimmed, b'[', b']', spec)?;
        let arr = match parsed.as_array() {
            Some(a)
                if a.iter()
                    .all(|v| matches!(v, Value::String(_))) =>
            {
                a.clone()
            }
            _ => {
                return Err(fail(
                    "output_invalid_json",
                    format!(
                        "task {} list output must be a JSON string array",
                        spec.kind.as_str()
                    ),
                ));
            }
        };
        candidates = arr
            .iter()
            .map(|v| v.as_str().unwrap_or("").trim().to_string())
            .collect();
    } else {
        // Plain-text convention: candidates separated by a line
        // containing only "---" (mirrors the prompt instruction).
        let sep = separator_re();
        candidates = sep
            .split(trimmed)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .collect();
    }

    if candidates.is_empty() {
        return Err(fail(
            "output_empty",
            format!("task {} produced no candidates", spec.kind.as_str()),
        ));
    }
    let cap = spec.max_list_items.min(requested.max(1));
    candidates.truncate(cap);
    let mut out = Vec::with_capacity(candidates.len());
    for (i, c) in candidates.iter().enumerate() {
        if c.contains("```") {
            let mut d = task_detail(spec);
            d.insert("index".into(), Value::from(i as u64));
            return Err(fail_details(
                "output_unexpected_fence",
                format!("candidate {} contains a code fence", i + 1),
                d,
            ));
        }
        out.push(check_clean(c, spec, &format!("candidate {}", i + 1))?);
    }
    Ok(GenerationResult::TextList(out))
}

fn separator_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\s*---\s*\n").unwrap())
}

fn validate_pr_content(spec: &TaskSpec, raw: &str) -> Result<GenerationResult> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(fail(
            "output_empty",
            format!("task {} produced empty output", spec.kind.as_str()),
        ));
    }

    let (unfenced_text, _) = unwrap_fence(trimmed);
    let candidate = unfenced_text.trim().to_string();

    let mut title: Option<String> = None;
    let mut body: Option<String> = None;

    if candidate.starts_with('{') {
        let parsed = parse_json_output(&candidate, b'{', b'}', spec)?;
        let obj = parsed.as_object().cloned().unwrap_or_default();
        let t = obj.get("title").and_then(|v| v.as_str());
        let b = obj.get("body").and_then(|v| v.as_str());
        match (t, b) {
            (Some(t), Some(b)) => {
                title = Some(t.trim().to_string());
                body = Some(b.trim().to_string());
            }
            _ => {
                return Err(fail(
                    "output_invalid_json",
                    format!(
                        "task {} PR content needs {{title, body}} strings",
                        spec.kind.as_str()
                    ),
                ));
            }
        }
    }
    if title.is_none() || body.is_none() {
        // Fallback: first non-empty line is the title, remainder is
        // the body. Only used when the provider ignored the JSON
        // instruction; the shape is still validated identically.
        let lines: Vec<&str> = candidate.split('\n').collect();
        let first_idx = lines.iter().position(|l| !l.trim().is_empty());
        let idx = match first_idx {
            Some(i) => i,
            None => {
                return Err(fail(
                    "output_empty",
                    format!("task {} produced empty output", spec.kind.as_str()),
                ));
            }
        };
        let mut t = lines[idx].trim().to_string();
        let mut b = lines[idx + 1..].join("\n");
        b = b.trim().to_string();
        if t.starts_with('#') {
            // TS: title.replace(/^#+\s*/, "") — strip ALL leading #s
            // and following whitespace.
            let mut s = t.as_str();
            while s.starts_with('#') {
                s = &s[1..];
            }
            t = s.trim_start().to_string();
        }
        title = Some(t);
        body = Some(b);
    }

    let title = title.unwrap();
    let body = body.unwrap();
    if title.is_empty() || body.is_empty() {
        return Err(fail(
            "output_empty",
            format!(
                "task {} produced an empty title or body",
                spec.kind.as_str()
            ),
        ));
    }
    if js_len(&title) > 300 {
        return Err(fail(
            "output_too_long",
            "PR title exceeds 300 chars",
        ));
    }
    if has_control_chars(&title) || has_control_chars(&body) {
        return Err(fail_details(
            "output_control_chars",
            "PR content contains control characters",
            task_detail(spec),
        ));
    }
    if js_len(&body) > spec.max_output_chars {
        let mut d = task_detail(spec);
        d.insert("chars".into(), Value::from(js_len(&body) as u64));
        d.insert("max".into(), Value::from(spec.max_output_chars as u64));
        return Err(fail_details(
            "output_too_long",
            format!(
                "PR body exceeds maxOutputChars ({})",
                spec.max_output_chars
            ),
            d,
        ));
    }
    Ok(GenerationResult::PrContent(PrContentResult { title, body }))
}

///
/// Validate raw provider text against the task output contract and
/// return the typed result. `requested_candidates` comes from task
/// input (`candidates`) and only affects list truncation.
pub fn validate_generated_output(
    spec: &TaskSpec,
    raw: &str,
    requested_candidates: usize,
) -> Result<GenerationResult> {
    match spec.output {
        OutputShape::Text => validate_text(spec, raw),
        OutputShape::TextList => validate_text_list(spec, raw, requested_candidates),
        OutputShape::PrContent => validate_pr_content(spec, raw),
    }
}

// --- marked-result extraction -------------------------------------------------

fn marker_prefix_class() -> &'static str {
    // `[ \t>*•\-–—]` — the exact TS MARKER_PREFIX class.
    " \\t>*•\\-–—"
}

fn result_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"(?:^|\n)[{}]*<<<TEXTGEN_RESULT>>>[ \t]*\r?\n",
            marker_prefix_class()
        ))
        .unwrap()
    })
}

fn end_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(&format!(
            r"\r?\n?[{}]*<<<TEXTGEN_END>>>[ \t]*(?:\n|$)",
            marker_prefix_class()
        ))
        .unwrap()
    })
}

/// Strip the common leading indentation shared by non-empty lines.
fn dedent_block(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    // JS counts UTF-16 units; every whitespace char is BMP so char
    // count == UTF-16 count for the indent prefix.
    let indent_of = |line: &str| line.chars().take_while(|c| c.is_whitespace()).count();
    let mut min = usize::MAX;
    for line in &lines {
        if line.trim().is_empty() {
            continue;
        }
        let indent = indent_of(line);
        if indent < min {
            min = indent;
        }
    }
    if min == usize::MAX || min == 0 {
        return text.to_string();
    }
    lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                ""
            } else {
                match line.char_indices().nth(min) {
                    Some((byte_idx, _)) => &line[byte_idx..],
                    None => "",
                }
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

///
/// Extract the marked region from agent-pane terminal text. The
/// agent prompt instructs the model to wrap its answer in TEXTGEN
/// markers on their own lines; scrollback noise (prompt echo, TUI
/// chrome, and the model *quoting* the marker instruction inline) is
/// discarded by requiring line-anchored markers and taking the LAST
/// marker block. Returns None when markers are absent — callers
/// decide whether an unmarked fallback is acceptable (never for v1:
/// agents must comply or the generation fails honestly).
pub fn extract_marked_result(text: &str) -> Option<String> {
    // Mirrors MARKER_BLOCK_RE with `g`: non-overlapping matches,
    // LAST block wins. RESULT is line-anchored; END is unanchored but
    // must be followed by \n or EOS.
    let result_re = result_marker_re();
    let end_re = end_marker_re();
    let mut search_from = 0usize;
    let mut result: Option<String> = None;
    loop {
        let m = match result_re.find_at(text, search_from) {
            Some(m) => m,
            None => return result,
        };
        let content_start = m.end();
        let e = match end_re.find_at(text, content_start) {
            Some(e) => e,
            // No END marker after this RESULT: no later RESULT can
            // match either (END search is forward-only), so the watch
            // ends with the blocks collected so far.
            None => return result,
        };
        // JS lookahead `(?=\n|$)` does not consume the trailing \n;
        // resume just before it so a following RESULT anchored by that
        // newline still matches.
        let consumed_newline = e.as_str().ends_with('\n');
        let resume = if consumed_newline {
            e.end().saturating_sub(1)
        } else {
            e.end()
        };
        result = Some(dedent_block(&text[content_start..e.start()]));
        search_from = resume;
    }
}
