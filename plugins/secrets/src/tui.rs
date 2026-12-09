//! rebuildup.secrets interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033 + ADR-0027 secret boundary, issue #247; native
//! Rust port for #327).
//!
//! Modes:
//!   `secrets tui open`  `open` action helper: pins the origin context
//!                       and calls `plugin.pane.open` (placement "tab"),
//!                       then exits promptly.
//!   `secrets tui main`  pane entrypoint (`[[panes]] id="main"`): the
//!                       interactive bindings browser (list/select,
//!                       metadata-only resolve preview, explicit
//!                       run/inject).
//!
//! Unlike the TS implementation (which spawned `src/cli.ts` per op),
//! JSON commands run the CLI cores IN-PROCESS via `cli::run_args` —
//! same argv → same payload/failure, no self-respawn (ADR-0036 pattern,
//! same as the controls/machines ports). `run` is the documented
//! exception: it inherits stdio, so the TUI restores the terminal,
//! spawns the `secrets run …` subprocess, waits, then respawns
//! `secrets tui main` — identical hand-off to the TS `runExternal`.
//!
//! SECRET BOUNDARY (ADR-0027, normative here):
//! - binding selection passes NAMES only (`--binding <name>`); secret
//!   values never appear in argv, render, logs, or scrollback;
//! - `resolve`/`config`/`capability` payloads are metadata-only by
//!   contract — the view model below whitelists fields defensively so a
//!   future payload regression cannot leak a value into the UI;
//! - resolved values flow only into the wrapped child's environment
//!   (`run`) or herdr surface-create `env` params (`inject`).

use std::io::{self, IsTerminal, Write};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::{json, Map, Value};
use unicode_width::UnicodeWidthStr;

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::console::{
    console_bands, context_strip, footer_text as console_footer_text,
    group_header as console_group_header, render_list_row, resize_hint, Badge, KeyHint, ListRow,
    RowAction,
};
use hoxay_tui::elements::{button, dialog_header, pad_row, ButtonKind, HitId, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell::{self, DialogWidth};
use hoxay_tui::text::{clip, ellipsize, pad_end, pad_start, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli::{self, CliFailure};
use crate::model::PLUGIN_ID;

// --- pinned target identity -------------------------------------------------

/// Origin context captured at launch. Fields are `None` when unknown —
/// the UI must render that honestly rather than guess "current" focus.
#[derive(Clone, Default)]
struct PinnedTarget {
    /// Workspace the UI was launched from (pane placement target).
    workspace_id: Option<String>,
    tab_id: Option<String>,
    /// Origin focused pane at launch — context identity, NOT the UI pane.
    origin_pane_id: Option<String>,
    /// Origin cwd — a display hint only, never auto-applied.
    origin_cwd: Option<String>,
    /// Session name when the socket maps to a named session.
    session: Option<String>,
}

fn env_str(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn jstr(v: Option<&Value>) -> Option<String> {
    v.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Tolerant parse of `HERDR_PLUGIN_CONTEXT_JSON` (never fails).
fn parse_plugin_context() -> Map<String, Value> {
    let Some(raw) = env_str("HERDR_PLUGIN_CONTEXT_JSON") else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

/// Resolve the pinned launch target. Precedence per field:
/// explicit `HERDR_TUI_*` env pins (set by the `open` action) →
/// `HERDR_PLUGIN_CONTEXT_JSON` origin fields → None.
///
/// `HERDR_PANE_ID` is deliberately ignored: it identifies the UI pane
/// itself (surface identity), which is never a mutation target.
fn resolve_pinned_target() -> PinnedTarget {
    let context = parse_plugin_context();
    let focused_pane = context
        .get("focused_pane")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let workspace_id =
        env_str("HERDR_TUI_WORKSPACE_ID").or_else(|| jstr(context.get("workspace_id")));
    let tab_id = env_str("HERDR_TUI_TAB_ID").or_else(|| jstr(context.get("tab_id")));
    let origin_pane_id = env_str("HERDR_TUI_PANE_ID")
        .or_else(|| jstr(context.get("focused_pane_id")))
        .or_else(|| jstr(focused_pane.get("pane_id")))
        .or_else(|| jstr(focused_pane.get("id")));
    let origin_cwd = env_str("HERDR_TUI_CWD")
        .or_else(|| jstr(focused_pane.get("cwd")))
        .or_else(|| jstr(context.get("cwd")))
        .or_else(|| jstr(context.get("workspace_cwd")));

    let session = resolve_target(&ResolveTargetOptions::default())
        .ok()
        .and_then(|r| r.session);
    // Target-resolution conflicts surface honestly through the CLI
    // cores anyway; the TUI only needs display values here.

    PinnedTarget {
        workspace_id,
        tab_id,
        origin_pane_id,
        origin_cwd,
        session,
    }
}

/// One-line human description of the pinned target for the status line.
fn format_target_label(target: &PinnedTarget) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(s) = &target.session {
        parts.push(format!("session {s}"));
    }
    if let Some(w) = &target.workspace_id {
        parts.push(format!("ws {w}"));
    }
    if let Some(p) = &target.origin_pane_id {
        parts.push(format!("pane {p}"));
    }
    if let Some(c) = &target.origin_cwd {
        parts.push(format!("cwd {c}"));
    }
    if parts.is_empty() {
        "no pinned target".to_string()
    } else {
        parts.join(" · ")
    }
}

// --- payload → view formatting (pure, ported from tui-support.ts) --------------

fn as_array_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

fn fmt_value(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "unknown".to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "yes".to_string()
            } else {
                "no".to_string()
            }
        }
        Some(other) => other
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| other.to_string()),
    }
}

/// Declared binding metadata — the ONLY shape the TUI renders for a
/// binding. Whitelisted fields; anything else in the payload (including
/// any accidental value-shaped key) is dropped by construction.
#[derive(Clone)]
struct BindingView {
    name: String,
    env: String,
    ref_: String,
    project_id: Option<String>,
    /// Error text when the binding failed config validation.
    invalid_reason: Option<String>,
}

/// Parse the `config`/`capability` bindings arrays into BindingView.
/// `invalid` entries (from `invalid_bindings`) mark matching names.
fn parse_bindings(bindings: Option<&Value>, invalid_bindings: Option<&Value>) -> Vec<BindingView> {
    let mut invalid: Vec<(String, String, Option<String>, Option<String>)> = Vec::new();
    for entry in as_array_records(invalid_bindings) {
        if let Some(name) = entry.get("name").and_then(Value::as_str) {
            let error = entry
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("invalid")
                .to_string();
            let env = entry.get("env").and_then(Value::as_str).map(str::to_string);
            let ref_ = entry.get("ref").and_then(Value::as_str).map(str::to_string);
            invalid.push((name.to_string(), error, env, ref_));
        }
    }
    let mut out: Vec<BindingView> = Vec::new();
    for raw in as_array_records(bindings) {
        let Some(name) = raw.get("name").and_then(Value::as_str) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        out.push(BindingView {
            name: name.to_string(),
            env: raw
                .get("env")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
            ref_: raw
                .get("ref")
                .and_then(Value::as_str)
                .unwrap_or("?")
                .to_string(),
            project_id: raw
                .get("projectId")
                .and_then(Value::as_str)
                .map(str::to_string),
            invalid_reason: invalid
                .iter()
                .find(|(n, _, _, _)| n == name)
                .map(|(_, e, _, _)| e.clone()),
        });
    }
    // Invalid declarations that have no usable name still surface honestly.
    for (name, error, env, ref_) in &invalid {
        if !out.iter().any(|b| &b.name == name) {
            out.push(BindingView {
                name: name.clone(),
                env: env.clone().unwrap_or_else(|| "?".to_string()),
                ref_: ref_.clone().unwrap_or_else(|| "?".to_string()),
                project_id: None,
                invalid_reason: Some(error.clone()),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Select-list row data for one declared binding (metadata only).
#[derive(Clone)]
struct BindingItem {
    label: String,
    detail: String,
}

/// Short classified label for an invalid-binding badge (§3.13.1:
/// `✗ invalid ref` / `✗ reserved` style). The full validation sentence
/// stays in the config warnings and the capability view — the badge
/// only needs to classify, never truncate mid-sentence.
fn invalid_badge_label(reason: &str) -> &'static str {
    let r = reason.to_lowercase();
    if r.contains("reserved") {
        "reserved"
    } else if r.contains("duplicate") {
        "duplicate"
    } else if r.contains("reference") || r.contains("infisical") {
        "invalid ref"
    } else if r.contains("env name") {
        "invalid env"
    } else if r.contains("binding name") {
        "invalid name"
    } else {
        "invalid"
    }
}

fn binding_select_item(binding: &BindingView) -> BindingItem {
    let disabled = binding.invalid_reason.is_some();
    let mut detail_lines = vec![format!("ref: {}", binding.ref_)];
    if let Some(pid) = &binding.project_id {
        detail_lines.push(format!("project: {pid}"));
    }
    detail_lines.push("value: never displayed (ADR-0027)".to_string());
    if disabled {
        detail_lines.push(format!(
            "INVALID: {}",
            binding
                .invalid_reason
                .clone()
                .unwrap_or_else(|| "invalid".to_string())
        ));
    }
    BindingItem {
        label: format!("{} → {}", binding.name, binding.env),
        detail: detail_lines.join("\n"),
    }
}

/// Format a `resolve` payload — METADATA ONLY by contract. Every field
/// is whitelisted; a `value`/`env`/`secret`-shaped key in the payload
/// can never reach the rendered lines (ADR-0027; regression-tested).
fn format_resolve_payload(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "resolve — ok: {}",
        if payload.get("ok").and_then(Value::as_bool) == Some(true) {
            "yes"
        } else {
            "no"
        }
    ));
    let reports = as_array_records(payload.get("bindings"));
    if reports.is_empty() {
        lines.push("(no binding reports)".to_string());
    }
    for r in reports {
        let name = fmt_value(r.get("name"));
        let env = fmt_value(r.get("env"));
        let ref_ = fmt_value(r.get("ref"));
        let status = fmt_value(r.get("status"));
        let detail = r.get("detail").and_then(Value::as_str);
        lines.push(format!(
            "{name} → {env} [{status}]{}",
            detail.map(|d| format!(" — {d}")).unwrap_or_default()
        ));
        lines.push(format!("  ref: {ref_}"));
    }
    lines.push(String::new());
    lines.push("metadata only — secret values are never emitted (ADR-0027 §3).".to_string());
    lines
}

/// Format an `inject` result — env NAMES only, never values.
fn format_inject_result(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(injected) = payload.get("injected").and_then(Value::as_object) else {
        lines.push("inject returned no result payload".to_string());
        return lines;
    };
    lines.push(format!("surface: {}", fmt_value(injected.get("surface"))));
    if let Some(p) = injected.get("pane_id").and_then(Value::as_str) {
        lines.push(format!("pane: {p}"));
    }
    if let Some(t) = injected.get("tab_id").and_then(Value::as_str) {
        lines.push(format!("tab: {t}"));
    }
    if let Some(w) = injected.get("workspace_id").and_then(Value::as_str) {
        lines.push(format!("workspace: {w}"));
    }
    let env_names: Vec<&str> = injected
        .get("env_names")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    lines.push(format!(
        "env injected ({}): {}",
        env_names.len(),
        env_names.join(", ")
    ));
    lines.push("values were passed to surface creation only — never displayed.".to_string());
    lines
}

/// Format the `capability` payload for an info detail view.
fn format_capability_payload(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!("contract: {}", fmt_value(payload.get("contract"))));
    lines.push(format!(
        "plugin: {} v{}",
        fmt_value(payload.get("plugin")),
        fmt_value(payload.get("version"))
    ));
    if let Some(provider) = payload.get("provider").and_then(Value::as_object) {
        lines.push(format!(
            "provider: {} @ {}",
            fmt_value(provider.get("name")),
            fmt_value(provider.get("domain"))
        ));
        if let Some(cli) = provider.get("cli").and_then(Value::as_object) {
            let available = cli.get("available").and_then(Value::as_bool) == Some(true);
            let cli_text = if available {
                let version = cli.get("version").and_then(Value::as_str);
                format!(
                    "available{}",
                    version.map(|v| format!(" ({v})")).unwrap_or_default()
                )
            } else {
                let detail = cli.get("detail").and_then(Value::as_str);
                format!(
                    "unavailable{}",
                    detail.map(|d| format!(" — {d}")).unwrap_or_default()
                )
            };
            lines.push(format!("cli: {} — {}", fmt_value(cli.get("bin")), cli_text));
        }
        if let Some(reachability) = provider.get("reachability").and_then(Value::as_object) {
            let detail = reachability.get("detail").and_then(Value::as_str);
            lines.push(format!(
                "reachability: {}{}",
                fmt_value(reachability.get("status")),
                detail.map(|d| format!(" — {d}")).unwrap_or_default()
            ));
        }
    }
    if let Some(cmds) = payload.get("mutation_commands").and_then(Value::as_array) {
        let names: Vec<String> = cmds
            .iter()
            .filter_map(|c| c.as_str().map(str::to_string))
            .collect();
        lines.push(format!("mutation_commands: {}", names.join(", ")));
    }
    for key in ["warnings", "config_warnings"] {
        if let Some(arr) = payload.get(key).and_then(Value::as_array) {
            for w in arr.iter().filter_map(Value::as_str) {
                lines.push(format!(
                    "{}: {}",
                    if key == "warnings" {
                        "warning"
                    } else {
                        "config warning"
                    },
                    w
                ));
            }
        }
    }
    if let Some(arr) = payload.get("invalid_bindings").and_then(Value::as_array) {
        for entry in arr.iter().filter_map(Value::as_object) {
            lines.push(format!(
                "invalid binding {}: {}",
                fmt_value(entry.get("name")),
                fmt_value(entry.get("error"))
            ));
        }
    }
    lines
}

/// Subset of the `capability` payload the TUI consults (tui-v1 §5.4).
#[derive(Clone, Default)]
struct CapabilityDoc {
    read_only: bool,
    mutation_commands: Vec<String>,
}

fn capability_doc(payload: &Value) -> CapabilityDoc {
    CapabilityDoc {
        read_only: payload.get("read_only").and_then(Value::as_bool) == Some(true),
        mutation_commands: payload
            .get("mutation_commands")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|c| c.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

struct MutationGate {
    allowed: bool,
    reason: Option<String>,
}

/// Fail-closed gate: a missing capability document disables ALL
/// mutations (honest unsupported, contract item 9/4). `command` is the
/// CLI command path exactly as listed in `mutation_commands`.
fn mutation_allowed(capability: Option<&CapabilityDoc>, command: &str) -> MutationGate {
    let Some(cap) = capability else {
        return MutationGate {
            allowed: false,
            reason: Some(
                "capability document unavailable — mutations disabled (fail closed)".to_string(),
            ),
        };
    };
    if cap.read_only {
        return MutationGate {
            allowed: false,
            reason: Some("plugin reports read_only".to_string()),
        };
    }
    if !cap.mutation_commands.iter().any(|c| c == command) {
        return MutationGate {
            allowed: false,
            reason: Some(format!("\"{command}\" is not in mutation_commands")),
        };
    }
    MutationGate {
        allowed: true,
        reason: None,
    }
}

/// Error text for status lines: kind + message, never a stack.
fn cli_error_line(err: &CliFailure) -> String {
    match &err.kind {
        Some(kind) => format!("{}: {}", kind, err.message),
        None => err.message.clone(),
    }
}

// --- command-line splitting (run flow) -----------------------------------------

/// Minimal quote-aware command splitter for the `run` flow. No shell is
/// involved — the result is an argv array. Supports single/double
/// quotes and backslash escapes; an unterminated quote is an error,
/// never silently repaired.
fn split_command_line(input: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = input.chars().collect();
    let mut argv: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut quote: Option<char> = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if quote == Some('"') {
            if ch == '\\' && i + 1 < chars.len() {
                current.push(chars[i + 1]);
                i += 2;
                continue;
            }
            if ch == '"' {
                quote = None;
                i += 1;
                continue;
            }
            current.push(ch);
            i += 1;
            continue;
        }
        if quote == Some('\'') {
            if ch == '\'' {
                quote = None;
                i += 1;
                continue;
            }
            current.push(ch);
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            has_token = true;
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            current.push(chars[i + 1]);
            has_token = true;
            i += 2;
            continue;
        }
        if ch.is_whitespace() {
            if has_token || !current.is_empty() {
                argv.push(std::mem::take(&mut current));
                has_token = false;
            }
            i += 1;
            continue;
        }
        current.push(ch);
        has_token = true;
        i += 1;
    }
    if let Some(q) = quote {
        return Err(format!("unterminated {q} quote"));
    }
    if has_token || !current.is_empty() {
        argv.push(current);
    }
    Ok(argv)
}

// --- `open` action helper -------------------------------------------------------

fn run_open() -> i32 {
    let target = resolve_pinned_target();
    let mut env = Map::new();
    if let Some(w) = &target.workspace_id {
        env.insert("HERDR_TUI_WORKSPACE_ID".into(), json!(w));
    }
    if let Some(t) = &target.tab_id {
        env.insert("HERDR_TUI_TAB_ID".into(), json!(t));
    }
    if let Some(p) = &target.origin_pane_id {
        env.insert("HERDR_TUI_PANE_ID".into(), json!(p));
    }
    if let Some(c) = &target.origin_cwd {
        env.insert("HERDR_TUI_CWD".into(), json!(c));
    }
    let mut params = json!({
        "plugin_id": PLUGIN_ID,
        "entrypoint": "main",
        "placement": "tab",
        "env": env,
    });
    if let Some(w) = &target.workspace_id {
        params["workspace_id"] = json!(w);
    }
    // plugin.pane.open is a herdr-state mutation: fail closed on implicit
    // default-session fallback.
    let resolved = match resolve_target(&ResolveTargetOptions {
        mutation: true,
        ..Default::default()
    }) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": false,
                    "error": {"kind": e.code.as_str(), "message": e.message}
                }))
                .unwrap_or_default()
            );
            return 1;
        }
    };
    match socket::request(&resolved.socket_path, "plugin.pane.open", params, 10_000) {
        Ok(result) => {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": true,
                    "plugin": PLUGIN_ID,
                    "pane": result
                }))
                .unwrap_or_default()
            );
            0
        }
        Err(e) => {
            // Preserve the upstream RPC error code when present (TS
            // `err.code` passthrough); transport-level failures keep the
            // generic `pane_open_failed` kind.
            let (kind, message) = match &e {
                socket::ClientError::Rpc(rpc) => (rpc.code.clone(), rpc.message.clone()),
                other => ("pane_open_failed".to_string(), other.to_string()),
            };
            eprintln!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": false,
                    "error": {"kind": kind, "message": message}
                }))
                .unwrap_or_default()
            );
            1
        }
    }
}

// --- plain-text fallback (non-TTY stdin) ---------------------------------------

/// Plain-text fallback for non-TTY stdin (pipes/CI): honest, read-only,
/// metadata only — binding names/env/ref, never values.
fn render_plain_list() -> i32 {
    match cli::run_args(&["config".to_string()]) {
        Ok(payload) => {
            let config = payload.get("config").cloned().unwrap_or(Value::Null);
            let bindings = parse_bindings(config.get("bindings"), payload.get("invalid_bindings"));
            if bindings.is_empty() {
                println!("secrets: no bindings declared");
            }
            for b in &bindings {
                let item = binding_select_item(b);
                println!("{}", sanitize_display(&item.label));
                for line in item.detail.lines() {
                    println!("\t{}", sanitize_display(line));
                }
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: secrets <cmd>"
            );
            0
        }
        Err(err) => {
            eprintln!("secrets tui: {}", err.message);
            1
        }
    }
}

// --- select-list model (port of packages/tui SelectList semantics) ------------

#[derive(Clone)]
struct SelectItem<T> {
    value: T,
    label: String,
    detail: String,
    disabled: bool,
}

/// Optional group-header spec for `render_rows` (§3.13.1): rank per
/// item plus a header-line composer `(rank, count, width, theme)`.
type GroupSpec<'a, T> = (
    &'a dyn Fn(&SelectItem<T>) -> u8,
    &'a dyn Fn(u8, usize, u16, &Theme) -> Line<'static>,
);

struct SelectList<T: Clone> {
    items: Vec<SelectItem<T>>,
    /// Cursor is an index into `items`; movement operates on the
    /// filtered view, wrapping, skipping disabled rows.
    cursor: usize,
    scroll_top: usize,
    /// `/` filter draft; `filter_active` while editing.
    filter_active: bool,
    filter_draft: String,
    committed_filter: String,
    empty_text: String,
}

impl<T: Clone> SelectList<T> {
    fn new(empty_text: &str) -> Self {
        SelectList {
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            empty_text: empty_text.to_string(),
        }
    }

    fn set_items(&mut self, items: Vec<SelectItem<T>>) {
        self.items = items;
        self.clamp_cursor();
    }

    fn filter_query(&self) -> String {
        if self.filter_active {
            self.filter_draft.clone()
        } else {
            self.committed_filter.clone()
        }
    }

    /// Case-insensitive AND-of-terms substring filter over
    /// "label detail" (port of `filterItems`).
    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.filter_query().trim().to_lowercase();
        if q.is_empty() {
            return (0..self.items.len()).collect();
        }
        let terms: Vec<&str> = q.split_whitespace().collect();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                let hay = format!("{} {}", c.label.to_lowercase(), c.detail.to_lowercase());
                terms.iter().all(|t| hay.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn filtered_position(&self) -> usize {
        let f = self.filtered_indices();
        f.iter().position(|&r| r == self.cursor).unwrap_or(0)
    }

    fn move_cursor(&mut self, delta: isize) {
        let f = self.filtered_indices();
        if f.is_empty() {
            return;
        }
        let n = f.len() as isize;
        let mut pos = (self.filtered_position() as isize).rem_euclid(n);
        for _ in 0..f.len() {
            pos = (pos + delta).rem_euclid(n);
            if !self.items[f[pos as usize]].disabled {
                break;
            }
        }
        self.cursor = f[pos as usize];
    }

    fn clamp_cursor(&mut self) {
        let f = self.filtered_indices();
        if f.is_empty() {
            self.cursor = 0;
            self.scroll_top = 0;
            return;
        }
        if !f.contains(&self.cursor) || self.items[self.cursor].disabled {
            self.cursor = f
                .iter()
                .copied()
                .find(|&i| !self.items[i].disabled)
                .unwrap_or(f[0]);
        }
        let pos = self.filtered_position();
        if pos >= f.len() {
            self.cursor = f[f.len() - 1];
        }
    }

    fn selected(&self) -> Option<&SelectItem<T>> {
        self.items.get(self.cursor)
    }

    /// Handle a key inside the list.
    fn handle_key(&mut self, ev: &KeyEvent) -> ListKeyResult {
        if ev.kind != KeyEventKind::Press {
            return ListKeyResult::Ignored;
        }
        if self.filter_active {
            match ev.code {
                KeyCode::Char(c) if !ev.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_draft.push(c);
                    self.cursor = 0;
                    self.clamp_after_filter_edit();
                    return ListKeyResult::Consumed;
                }
                KeyCode::Backspace => {
                    self.filter_draft.pop();
                    self.clamp_after_filter_edit();
                    return ListKeyResult::Consumed;
                }
                KeyCode::Enter => {
                    self.committed_filter = self.filter_draft.clone();
                    self.filter_active = false;
                    self.clamp_cursor();
                    return ListKeyResult::Consumed;
                }
                KeyCode::Esc => {
                    self.filter_active = false;
                    self.filter_draft.clear();
                    self.clamp_cursor();
                    return ListKeyResult::Consumed;
                }
                _ => return ListKeyResult::Consumed,
            }
        }
        match ev.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if ev.code == KeyCode::Char('k')
                    && (ev.modifiers.contains(KeyModifiers::CONTROL)
                        || ev.modifiers.contains(KeyModifiers::ALT))
                {
                    return ListKeyResult::Ignored;
                }
                self.move_cursor(-1);
                ListKeyResult::Consumed
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if ev.code == KeyCode::Char('j')
                    && (ev.modifiers.contains(KeyModifiers::CONTROL)
                        || ev.modifiers.contains(KeyModifiers::ALT))
                {
                    return ListKeyResult::Ignored;
                }
                self.move_cursor(1);
                ListKeyResult::Consumed
            }
            KeyCode::PageUp => {
                for _ in 0..10 {
                    self.move_cursor(-1);
                }
                ListKeyResult::Consumed
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                for _ in 0..10 {
                    self.move_cursor(1);
                }
                ListKeyResult::Consumed
            }
            KeyCode::Home => {
                let f = self.filtered_indices();
                if let Some(&first) = f.first() {
                    self.cursor = first;
                }
                ListKeyResult::Consumed
            }
            KeyCode::End => {
                let f = self.filtered_indices();
                if let Some(&last) = f.last() {
                    self.cursor = last;
                }
                ListKeyResult::Consumed
            }
            KeyCode::Char('/') => {
                self.filter_active = true;
                self.filter_draft = self.committed_filter.clone();
                ListKeyResult::Consumed
            }
            KeyCode::Enter => {
                if self.selected().map(|i| i.disabled).unwrap_or(false) {
                    ListKeyResult::Ignored
                } else {
                    ListKeyResult::OpenDetail
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => ListKeyResult::Cancel,
            _ => ListKeyResult::Ignored,
        }
    }

    fn clamp_after_filter_edit(&mut self) {
        self.cursor = 0;
        self.clamp_cursor();
    }

    /// Render the list into styled lines for `width`×`height`.
    fn render(&mut self, theme: &Theme, width: usize, height: usize) -> Vec<Line<'static>> {
        self.render_impl(theme, width, height, true).0
    }

    /// List-only render for the `primary` panel — no inline detail
    /// column (the `context` panel carries it). Returns
    /// `(lines, scroll_top, chrome_rows, item_rows)` where the last
    /// three describe the item-row hit-test geometry.
    fn render_panel(
        &mut self,
        theme: &Theme,
        width: usize,
        height: usize,
    ) -> (Vec<Line<'static>>, usize, usize, usize) {
        self.render_impl(theme, width, height, false)
    }

    /// Wheel-style cursor move (clamped through the filtered,
    /// non-disabled walk — same rules as j/k).
    fn nudge(&mut self, delta: isize) {
        self.move_cursor(delta);
    }

    /// Compose body rows only (tui-visual-v2 §2.3): the caller owns the
    /// row anatomy via `make_row`; this owns cursor scroll-window
    /// tracking. Returns `(lines, hits)` where `hits` maps each visible
    /// item's filtered position to its body row — group headers consume
    /// rows but are never hit targets.
    fn render_rows(
        &mut self,
        width: u16,
        height: usize,
        theme: &Theme,
        make_row: impl Fn(&SelectItem<T>, bool, &Theme) -> ListRow,
        groups: Option<GroupSpec<'_, T>>,
    ) -> (Vec<Line<'static>>, Vec<(usize, u16)>) {
        let f = self.filtered_indices();
        let list_len = f.len();
        let visible = height.max(1);
        let pos = self.filtered_position();

        if let Some((group_of, header)) = groups {
            // Plan rows: group headers + items; scroll/cursor operate in
            // plan-row units (§3.13.1 invalid/reserved before valid).
            let mut counts = [0usize; 8];
            for &ri in &f {
                let r = (group_of(&self.items[ri]) as usize).min(7);
                counts[r] += 1;
            }
            enum Ent {
                Group(u8),
                Item { row_idx: usize, fpos: usize },
            }
            let mut plan: Vec<Ent> = Vec::new();
            let mut plan_index_of_pos = vec![0usize; list_len];
            let mut current = u8::MAX;
            for (p, &ri) in f.iter().enumerate() {
                let r = group_of(&self.items[ri]);
                if r != current {
                    plan.push(Ent::Group(r));
                    current = r;
                }
                plan_index_of_pos[p] = plan.len();
                plan.push(Ent::Item {
                    row_idx: ri,
                    fpos: p,
                });
            }
            if list_len > 0 {
                let cplan = plan_index_of_pos[pos.min(list_len - 1)];
                if cplan < self.scroll_top {
                    self.scroll_top = cplan;
                }
                if cplan >= self.scroll_top + visible {
                    self.scroll_top = cplan + 1 - visible;
                }
                if plan.len() > visible {
                    self.scroll_top = self.scroll_top.min(plan.len() - visible);
                }
            } else {
                self.scroll_top = 0;
            }

            let mut rows: Vec<Line<'static>> = Vec::new();
            let mut hits: Vec<(usize, u16)> = Vec::new();
            if list_len == 0 {
                rows.push(Line::from(Span::styled(
                    format!("  {}", self.empty_text),
                    theme.muted,
                )));
            } else {
                for (view_pos, ent) in plan.iter().skip(self.scroll_top).take(visible).enumerate() {
                    match ent {
                        Ent::Group(r) => {
                            let count = counts[(*r as usize).min(7)];
                            rows.push(header(*r, count, width, theme));
                        }
                        Ent::Item { row_idx, fpos } => {
                            let item = &self.items[*row_idx];
                            let is_sel = *row_idx == self.cursor;
                            let mut row = make_row(item, is_sel, theme);
                            row.selected = is_sel;
                            rows.push(render_list_row(&row, width, theme).line);
                            hits.push((*fpos, view_pos as u16));
                        }
                    }
                }
            }
            while rows.len() < height {
                rows.push(Line::from(""));
            }
            rows.truncate(height);
            return (rows, hits);
        }

        if pos < self.scroll_top {
            self.scroll_top = pos;
        }
        if pos >= self.scroll_top + visible {
            self.scroll_top = pos + 1 - visible;
        }
        if list_len > visible {
            self.scroll_top = self.scroll_top.min(list_len.saturating_sub(visible));
        }

        let mut rows: Vec<Line<'static>> = Vec::new();
        let mut hits: Vec<(usize, u16)> = Vec::new();
        if list_len == 0 {
            rows.push(Line::from(Span::styled(
                format!("  {}", self.empty_text),
                theme.muted,
            )));
        } else {
            for i in 0..visible.min(list_len.saturating_sub(self.scroll_top)) {
                let row_idx = f[self.scroll_top + i];
                let item = &self.items[row_idx];
                let is_sel = row_idx == self.cursor;
                let mut row = make_row(item, is_sel, theme);
                row.selected = is_sel;
                rows.push(render_list_row(&row, width, theme).line);
                hits.push((self.scroll_top + i, i as u16));
            }
        }
        while rows.len() < height {
            rows.push(Line::from(""));
        }
        rows.truncate(height);
        (rows, hits)
    }

    /// Select the item at filtered position `pos` (mouse click).
    fn select_filtered_position(&mut self, pos: usize) {
        let f = self.filtered_indices();
        if let Some(&idx) = f.get(pos) {
            self.cursor = idx;
        }
    }

    /// Filtered item count for the panel border title.
    fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    /// Render the list into styled lines for `width`×`height`;
    /// `show_detail` enables the inline detail column used by the
    /// legacy two-pane list (and the select modal).
    fn render_impl(
        &mut self,
        theme: &Theme,
        width: usize,
        height: usize,
        show_detail: bool,
    ) -> (Vec<Line<'static>>, usize, usize, usize) {
        let f = self.filtered_indices();
        let list_len = f.len();
        // `use_detail` is the inline detail column used by the select
        // modal — the highlighted item shows its detail even when
        // disabled.
        let sel_item = self
            .filtered_indices()
            .iter()
            .position(|&r| r == self.cursor)
            .and_then(|p| f.get(p))
            .and_then(|&i| self.items.get(i));
        let use_detail =
            show_detail && width >= 60 && sel_item.map(|i| !i.detail.is_empty()).unwrap_or(false);
        let list_w = if use_detail { width * 55 / 100 } else { width };
        let detail_w = width.saturating_sub(list_w + 1);
        let chrome = usize::from(self.filter_active || !self.committed_filter.is_empty())
            + usize::from(list_len > 0);
        let visible = height.saturating_sub(chrome + 1).max(1);

        let pos = self.filtered_position();
        if pos < self.scroll_top {
            self.scroll_top = pos;
        }
        if pos >= self.scroll_top + visible {
            self.scroll_top = pos + 1 - visible;
        }
        self.scroll_top = self.scroll_top.min(list_len.saturating_sub(visible));

        let mut rows: Vec<Line<'static>> = Vec::new();
        if self.filter_active || !self.committed_filter.is_empty() {
            let q = self.filter_query();
            let mut spans = vec![
                Span::styled("/", theme.primary),
                Span::styled(
                    clip(&sanitize_display(&q), list_w.saturating_sub(2)),
                    if self.filter_active {
                        theme.foreground
                    } else {
                        theme.muted
                    },
                ),
            ];
            if self.filter_active {
                spans.push(Span::styled("▏", theme.primary));
            }
            rows.push(Line::from(spans));
        }
        if list_len == 0 {
            rows.push(Line::from(Span::styled(
                format!("  {}", self.empty_text),
                theme.muted,
            )));
        } else {
            for i in 0..visible.min(list_len.saturating_sub(self.scroll_top)) {
                let row_idx = f[self.scroll_top + i];
                let item = &self.items[row_idx];
                let is_sel = row_idx == self.cursor;
                let marker_style = if is_sel { theme.primary } else { theme.muted };
                let label_style = if item.disabled {
                    theme.disabled
                } else {
                    theme.foreground
                };
                let label_w = list_w.saturating_sub(4);
                let shown = ellipsize(&sanitize_display(&item.label), label_w);
                let line = Line::from(vec![
                    Span::styled(if is_sel { "▌ " } else { "  " }, marker_style),
                    Span::styled(pad_end(&shown, label_w), label_style),
                ]);
                let bg = if is_sel {
                    theme.selected
                } else {
                    Style::default()
                };
                rows.push(pad_row(line, list_w as u16, bg));
            }
            if list_len > visible {
                let pos_text = format!("{}/{}", self.filtered_position() + 1, list_len);
                rows.push(Line::from(Span::styled(
                    pad_start(&pos_text, list_w),
                    theme.muted,
                )));
            }
        }

        let detail_lines: Vec<String> = if use_detail {
            sel_item
                .map(|i| wrap_text(&i.detail, detail_w.saturating_sub(2).max(8)))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let detail_title = if use_detail {
            sel_item
                .map(|i| clip(&sanitize_display(&i.label), detail_w))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let filter_offset = usize::from(self.filter_active || !self.committed_filter.is_empty());
        let mut out: Vec<Line<'static>> = Vec::new();
        for r in 0..height {
            let mut spans: Vec<Span<'static>> = match rows.get(r) {
                Some(base) => {
                    let base_w: usize = base
                        .spans
                        .iter()
                        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                        .sum();
                    let mut s = base.spans.clone();
                    s.push(Span::raw(" ".repeat(list_w.saturating_sub(base_w))));
                    s
                }
                None => vec![Span::raw(" ".repeat(list_w))],
            };
            if !use_detail {
                out.push(Line::from(spans));
                continue;
            }
            spans.push(Span::styled("│", theme.border));
            spans.push(Span::raw(" "));
            let detail_row_idx = r as isize - filter_offset as isize;
            let (d_text, d_style) = if detail_row_idx == 0 {
                (
                    detail_title.clone(),
                    theme.foreground.add_modifier(Modifier::BOLD),
                )
            } else if detail_row_idx > 0 {
                let idx = (detail_row_idx - 1) as usize;
                detail_lines
                    .get(idx)
                    .map(|l| {
                        (
                            clip(&sanitize_display(l), detail_w.saturating_sub(1)),
                            theme.muted,
                        )
                    })
                    .unwrap_or_else(|| (String::new(), Style::default()))
            } else {
                (String::new(), Style::default())
            };
            spans.push(Span::styled(d_text, d_style));
            out.push(Line::from(spans));
        }
        while out.len() < height {
            out.push(Line::from(""));
        }
        out.truncate(height);
        let chrome_rows = usize::from(self.filter_active || !self.committed_filter.is_empty());
        let item_rows = if list_len == 0 {
            0
        } else {
            visible.min(list_len.saturating_sub(self.scroll_top))
        };
        (out, self.scroll_top, chrome_rows, item_rows)
    }
}

enum ListKeyResult {
    Consumed,
    Ignored,
    OpenDetail,
    Cancel,
}

// --- small text helpers ---------------------------------------------------------

// --- app -------------------------------------------------------------------------

/// Read-only scroll view (binding detail, resolve/inject/capability
/// results, help).
struct ScrollView {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

/// In-progress multi-step flow state (TS closures in tui-views.ts).
#[derive(Clone, Copy, PartialEq)]
enum FlowKind {
    Resolve,
    Run,
    Inject,
    Capability,
    ConfigInit,
}

/// Accumulated inject-flow inputs (TS `args` vector equivalent).
#[derive(Default)]
struct InjectDraft {
    surface: Option<String>,
    direction: Option<String>,
    /// None = not asked yet; Some(None) = explicitly omitted (active pane);
    /// Some(Some(id)) = explicit target pane.
    target_pane: Option<Option<String>>,
    cwd: Option<String>,
}

struct Flow {
    kind: FlowKind,
    /// Binding names picked so far (pick step) / final selection.
    names: Vec<String>,
    inject: InjectDraft,
}

/// What a confirmed mutation runs.
enum ConfirmAction {
    /// `cli::run_args` argv (JSON command) — run as a task.
    Cli {
        args: Vec<String>,
        op: OpKind,
        label: String,
    },
    /// `run` hand-off: argv for the `secrets run …` subprocess.
    RunHandoff { args: Vec<String> },
    /// Answer "use the pinned origin pane" for the inject pane flow.
    UsePinnedPane { pane_id: String },
}

#[derive(Clone, Copy)]
enum OpKind {
    Load,
    Resolve,
    Inject,
    Capability,
    ConfigInit,
}

impl OpKind {
    fn label(&self) -> &'static str {
        match self {
            OpKind::Load => "load",
            OpKind::Resolve => "resolve",
            OpKind::Inject => "inject",
            OpKind::Capability => "capability",
            OpKind::ConfigInit => "config --init",
        }
    }
}

enum Modal {
    /// Free-text prompt.
    Prompt {
        kind: PromptKind,
        draft: String,
        placeholder: String,
        label: String,
    },
    /// Option picker.
    Select {
        purpose: SelectPurpose,
        list: SelectList<String>,
        title: String,
    },
    /// Confirm-gated mutation.
    Confirm {
        title: String,
        target_lines: Vec<String>,
        consequence: String,
        danger: bool,
        confirm_label: String,
        cancel_label: String,
        focus_confirm: bool,
        action: ConfirmAction,
    },
}

#[derive(Clone)]
enum PromptKind {
    /// run flow: command line to execute with injected env.
    RunCommand,
    /// inject flow: optional cwd for the new surface.
    InjectCwd,
    /// inject flow: target pane id (empty = active pane).
    InjectPaneId,
}

#[derive(Clone)]
enum SelectPurpose {
    /// Multi-pick binding names; `picked` accumulates across re-opens.
    PickBindings { flow: FlowKind, picked: Vec<String> },
    /// inject flow: surface picker.
    InjectSurface,
    /// inject flow: pane split direction.
    InjectDirection,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Loading,
    Ready,
    Error,
}

enum TaskMsg {
    Op {
        op: OpKind,
        result: Result<Value, String>,
    },
}

// --- panel surfaces (tui-surfaces/v1, ADR-0038) -----------------------------

// --- pointer hit ids (tui-surfaces/v2 §5) -------------------------------------
//
// Console chips use ids 1..; list rows use `HIT_ITEM_BASE + filtered
// position`; modal overlay controls use the 200/300 ranges.
const HIT_RESOLVE: HitId = 1;
const HIT_RUN: HitId = 2;
const HIT_INJECT: HitId = 3;
const HIT_CAPABILITY: HitId = 4;
const HIT_INIT: HitId = 5;
const HIT_REFRESH: HitId = 6;
const HIT_ITEM_BASE: HitId = 100;
const HIT_CONFIRM_YES: HitId = 200;
const HIT_CONFIRM_NO: HitId = 201;
const HIT_SELECT_BASE: HitId = 300;

struct App {
    target: PinnedTarget,
    capability: Option<CapabilityDoc>,
    capability_payload: Option<Value>,
    bindings: Vec<BindingView>,
    list: SelectList<usize>,
    phase: Phase,
    error_text: String,
    /// Stack of read-only scroll views (detail/results/help).
    views: Vec<ScrollView>,
    /// Active modal overlay (prompt/select/confirm).
    modal: Option<Modal>,
    /// In-progress flow.
    flow: Option<Flow>,
    status_left: String,
    status_right: String,
    task_rx: Option<mpsc::Receiver<TaskMsg>>,
    task_label: String,
    /// `run` hand-off requested: argv for `secrets run …` (terminal
    /// already restored by the caller after the event loop breaks).
    handoff: Option<Vec<String>>,
    /// Config file path + warnings from the last `config` load (status
    /// meta lines, TS `metaLines`).
    config_file: Option<String>,
    warnings: Vec<String>,
    /// Pointer hit regions recorded during the last render (v2 §5).
    hits: HitMap,
    /// Semantic theme (`tui-visual-v1`) resolved at launch.
    theme: Theme,
}

impl App {
    fn new(target: PinnedTarget) -> Self {
        let mut app = App {
            target,
            capability: None,
            capability_payload: None,
            bindings: Vec::new(),
            list: SelectList::new(
                "no bindings declared — w init starter config, then edit config.json",
            ),
            phase: Phase::Loading,
            error_text: String::new(),
            views: Vec::new(),
            modal: None,
            flow: None,
            status_left: String::new(),
            status_right: String::new(),
            task_rx: None,
            task_label: String::new(),
            handoff: None,
            config_file: None,
            warnings: Vec::new(),
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        };
        app.start_op(OpKind::Load, vec!["config".to_string()], "load");
        app
    }

    fn push_view(&mut self, view: ScrollView) {
        self.views.push(view);
    }

    fn pop_view(&mut self) {
        if !self.views.is_empty() {
            self.views.pop();
        }
    }

    fn binding_items(&self) -> Vec<SelectItem<usize>> {
        let mut items: Vec<SelectItem<usize>> = self
            .bindings
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let item = binding_select_item(b);
                SelectItem {
                    value: i,
                    label: item.label,
                    detail: item.detail,
                    // §3.13.1: invalid/reserved bindings group first and
                    // stay inspectable — disabled styling is applied at
                    // row render, not by making the row unselectable.
                    disabled: false,
                }
            })
            .collect();
        // Invalid/reserved before valid (§3.13.1); stable within groups.
        items.sort_by_key(|it| usize::from(self.bindings[it.value].invalid_reason.is_none()));
        items
    }

    fn refresh_list(&mut self) {
        self.list.set_items(self.binding_items());
    }

    // --- background ops ---------------------------------------------------------

    fn start_op(&mut self, op: OpKind, args: Vec<String>, label: &str) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = cli::run_args(&args).map_err(|e| cli_error_line(&e));
            let _ = tx.send(TaskMsg::Op { op, result });
        });
        self.task_rx = Some(rx);
        self.task_label = label.to_string();
    }

    fn poll_tasks(&mut self) {
        let Some(rx) = &self.task_rx else { return };
        match rx.try_recv() {
            Ok(TaskMsg::Op { op, result }) => {
                self.task_rx = None;
                match result {
                    Ok(payload) => self.handle_op_payload(op, &payload),
                    Err(e) => {
                        if matches!(op, OpKind::Load) {
                            self.phase = Phase::Error;
                            self.error_text = e;
                        } else {
                            let label = op.label();
                            self.set_status(&format!("{label} failed: {e}"), "");
                        }
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.task_rx = None;
            }
        }
    }

    fn handle_op_payload(&mut self, op: OpKind, payload: &Value) {
        match op {
            OpKind::Load => {
                let config = payload.get("config").cloned().unwrap_or(Value::Null);
                self.config_file = payload
                    .get("file")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.warnings = payload
                    .get("warnings")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                for entry in as_array_records(payload.get("invalid_bindings")) {
                    let name = entry.get("name").and_then(Value::as_str).unwrap_or("?");
                    let error = entry.get("error").and_then(Value::as_str).unwrap_or("?");
                    self.warnings
                        .push(format!("invalid binding {name}: {error}"));
                }
                self.bindings =
                    parse_bindings(config.get("bindings"), payload.get("invalid_bindings"));
                // Refresh capability doc for mutation gating.
                self.capability_payload = None;
                self.capability = None;
                self.refresh_list();
                self.phase = Phase::Ready;
                let total = self.bindings.len();
                self.set_status(
                    &if total == 0 {
                        "no bindings declared".to_string()
                    } else {
                        format!("{total} binding(s)")
                    },
                    "",
                );
                // Capability fetch is a second read (fail soft).
                self.start_op(
                    OpKind::Capability,
                    vec!["capability".to_string()],
                    "capability",
                );
            }
            OpKind::Capability => {
                // Store for gating + the `c` info view; do NOT push a view
                // on load (TS only pushes on explicit `c`).
                self.capability_payload = Some(payload.clone());
                self.capability = Some(capability_doc(payload));
                if let Some(flow) = self.flow.take() {
                    if flow.kind == FlowKind::Capability {
                        self.push_view(ScrollView {
                            title: "capability — provider & contract".to_string(),
                            lines: format_capability_payload(payload),
                            scroll: 0,
                        });
                    } else {
                        self.flow = Some(flow);
                    }
                }
            }
            OpKind::Resolve => {
                let names = self
                    .flow
                    .as_ref()
                    .map(|f| f.names.join(", "))
                    .unwrap_or_default();
                self.flow = None;
                self.push_view(ScrollView {
                    title: format!("resolve — {names}"),
                    lines: format_resolve_payload(payload),
                    scroll: 0,
                });
            }
            OpKind::Inject => {
                let surface = self
                    .flow
                    .as_ref()
                    .and_then(|f| f.inject.surface.clone())
                    .unwrap_or_else(|| "?".to_string());
                self.flow = None;
                self.push_view(ScrollView {
                    title: format!("inject — {surface}"),
                    lines: format_inject_result(payload),
                    scroll: 0,
                });
                // Surface creation may have changed nothing locally, but
                // refresh bindings defensively like the TS onChanged.
                self.start_op(OpKind::Load, vec!["config".to_string()], "load");
            }
            OpKind::ConfigInit => {
                self.flow = None;
                let file = payload.get("file").and_then(Value::as_str).unwrap_or("?");
                self.set_status(&format!("config written: {file}"), "");
                self.start_op(OpKind::Load, vec!["config".to_string()], "load");
            }
        }
    }

    fn set_status(&mut self, left: &str, right: &str) {
        self.status_left = left.to_string();
        self.status_right = right.to_string();
    }

    fn cancel_task(&mut self) {
        // In-process ops cannot be killed; the provider/CLI timeouts
        // bound them. Esc during a task is a no-op status note.
        if self.task_rx.is_some() {
            self.set_status(
                &format!(
                    "{} running (esc ignored — bounded by CLI timeout)",
                    self.task_label
                ),
                "",
            );
        }
    }

    fn gate(&mut self, command: &str) -> bool {
        let result = mutation_allowed(self.capability.as_ref(), command);
        if !result.allowed {
            self.set_status(
                &format!(
                    "mutations disabled: {}",
                    result.reason.unwrap_or_else(|| command.to_string())
                ),
                "",
            );
            return false;
        }
        true
    }

    fn binding_args(names: &[String]) -> Vec<String> {
        let mut args = Vec::new();
        for n in names {
            args.push("--binding".to_string());
            args.push(n.clone());
        }
        args
    }

    fn binding_env_names(&self, names: &[String]) -> Vec<String> {
        names
            .iter()
            .filter_map(|n| {
                self.bindings
                    .iter()
                    .find(|b| &b.name == n)
                    .map(|b| b.env.clone())
            })
            .filter(|e| e != "?")
            .collect()
    }

    /// Start a flow; `names` pre-selects bindings (detail view), else
    /// the pick step runs first.
    fn start_flow(&mut self, kind: FlowKind, names: Option<Vec<String>>) {
        match names {
            Some(n) if !n.is_empty() => self.flow_names_ready(kind, n),
            _ => {
                let valid: Vec<String> = self
                    .bindings
                    .iter()
                    .filter(|b| b.invalid_reason.is_none())
                    .map(|b| b.name.clone())
                    .collect();
                if valid.is_empty() {
                    self.set_status(
                        "no valid bindings declared — edit config.json (CLI: config --init)",
                        "",
                    );
                    return;
                }
                self.flow = Some(Flow {
                    kind,
                    names: Vec::new(),
                    inject: InjectDraft::default(),
                });
                self.open_pick_bindings();
            }
        }
    }

    fn flow_names_ready(&mut self, kind: FlowKind, names: Vec<String>) {
        match kind {
            FlowKind::Resolve => {
                let mut args = vec!["resolve".to_string()];
                args.extend(Self::binding_args(&names));
                self.start_op(OpKind::Resolve, args, "resolve");
                self.flow = Some(Flow {
                    kind,
                    names,
                    inject: InjectDraft::default(),
                });
            }
            FlowKind::Run => {
                self.flow = Some(Flow {
                    kind,
                    names,
                    inject: InjectDraft::default(),
                });
                self.modal = Some(Modal::Prompt {
                    kind: PromptKind::RunCommand,
                    draft: String::new(),
                    placeholder: "command to run with injected env (quotes allowed; no shell)"
                        .to_string(),
                    label: "run".to_string(),
                });
            }
            FlowKind::Inject => {
                self.flow = Some(Flow {
                    kind,
                    names,
                    inject: InjectDraft::default(),
                });
                self.open_inject_surface_select();
            }
            FlowKind::Capability => {
                self.flow = Some(Flow {
                    kind,
                    names,
                    inject: InjectDraft::default(),
                });
                self.start_op(
                    OpKind::Capability,
                    vec!["capability".to_string()],
                    "capability",
                );
            }
            FlowKind::ConfigInit => {
                self.flow = Some(Flow {
                    kind,
                    names,
                    inject: InjectDraft::default(),
                });
                self.open_config_init_confirm();
            }
        }
    }

    /// (Re)open the binding picker for the active flow.
    fn open_pick_bindings(&mut self) {
        let Some(flow) = &self.flow else { return };
        let kind = flow.kind;
        let picked = flow.names.clone();
        let mut items: Vec<SelectItem<String>> = self
            .bindings
            .iter()
            .filter(|b| b.invalid_reason.is_none() && !picked.contains(&b.name))
            .map(|b| SelectItem {
                value: b.name.clone(),
                label: format!("{} → {}", b.name, b.env),
                detail: format!("ref: {}", b.ref_),
                disabled: false,
            })
            .collect();
        items.push(SelectItem {
            value: "__done__".to_string(),
            label: if picked.is_empty() {
                "cancel".to_string()
            } else {
                format!("done — {} binding(s) selected", picked.len())
            },
            detail: "finish selection".to_string(),
            disabled: false,
        });
        let mut list = SelectList::new("no bindings declared");
        list.set_items(items);
        self.modal = Some(Modal::Select {
            purpose: SelectPurpose::PickBindings { flow: kind, picked },
            list,
            title: "select bindings".to_string(),
        });
    }

    fn open_inject_surface_select(&mut self) {
        let mut list = SelectList::new("");
        list.set_items(vec![
            SelectItem {
                value: "workspace".to_string(),
                label: "workspace".to_string(),
                detail: "workspace.create with env".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "tab".to_string(),
                label: "tab".to_string(),
                detail: "tab.create with env".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "pane".to_string(),
                label: "pane".to_string(),
                detail: "pane.split with env (right/down)".to_string(),
                disabled: false,
            },
        ]);
        self.modal = Some(Modal::Select {
            purpose: SelectPurpose::InjectSurface,
            list,
            title: "inject — surface".to_string(),
        });
    }

    fn open_inject_direction_select(&mut self) {
        let mut list = SelectList::new("");
        list.set_items(vec![
            SelectItem {
                value: "right".to_string(),
                label: "right".to_string(),
                detail: "split right".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "down".to_string(),
                label: "down".to_string(),
                detail: "split down".to_string(),
                disabled: false,
            },
        ]);
        self.modal = Some(Modal::Select {
            purpose: SelectPurpose::InjectDirection,
            list,
            title: "inject — split direction".to_string(),
        });
    }

    /// Confirm-gated `run` mutation.
    fn open_run_confirm(&mut self, command_argv: Vec<String>) {
        let Some(flow) = &self.flow else { return };
        let names = flow.names.clone();
        let env_names = self.binding_env_names(&names);
        let mut args = vec!["run".to_string()];
        args.extend(Self::binding_args(&names));
        args.push("--".to_string());
        args.extend(command_argv.iter().cloned());
        let target_lines = vec![
            format!("bindings: {}", names.join(", ")),
            format!(
                "env names: {}",
                if env_names.is_empty() {
                    "?".to_string()
                } else {
                    env_names.join(", ")
                }
            ),
            format!("command: {}", command_argv.join(" ")),
            format!("target: {}", format_target_label(&self.target)),
        ];
        self.modal = Some(Modal::Confirm {
            title: "Run command with injected secrets?".to_string(),
            target_lines,
            consequence: "resolves the selected bindings and runs the command with values in its environment only — values are never displayed; the TUI exits while the command runs in this pane, then reopens".to_string(),
            danger: true,
            confirm_label: "Run".to_string(),
            cancel_label: "Cancel".to_string(),
            focus_confirm: true,
            action: ConfirmAction::RunHandoff { args },
        });
    }

    /// Confirm-gated `inject` mutation.
    fn open_inject_confirm(&mut self) {
        let Some(flow) = &self.flow else { return };
        let names = flow.names.clone();
        let surface = flow
            .inject
            .surface
            .clone()
            .unwrap_or_else(|| "?".to_string());
        let cwd = flow.inject.cwd.clone().unwrap_or_default();
        let env_names = self.binding_env_names(&names);
        let mut args = vec!["inject".to_string()];
        args.extend(Self::binding_args(&names));
        args.push("--surface".to_string());
        args.push(surface.clone());
        if surface == "pane" {
            args.push("--direction".to_string());
            args.push(
                flow.inject
                    .direction
                    .clone()
                    .unwrap_or_else(|| "right".to_string()),
            );
            if let Some(Some(pane)) = &flow.inject.target_pane {
                args.push("--target-pane".to_string());
                args.push(pane.clone());
            }
        } else if surface == "tab" {
            if let Some(w) = &self.target.workspace_id {
                args.push("--workspace".to_string());
                args.push(w.clone());
            }
        }
        if !cwd.is_empty() {
            args.push("--cwd".to_string());
            args.push(cwd.clone());
        }
        let mut target_lines = vec![
            format!("bindings: {}", names.join(", ")),
            format!(
                "env names: {}",
                if env_names.is_empty() {
                    "?".to_string()
                } else {
                    env_names.join(", ")
                }
            ),
            format!(
                "surface: {}{}",
                surface,
                if cwd.is_empty() {
                    String::new()
                } else {
                    format!(" · cwd: {cwd}")
                }
            ),
            format!("target: {}", format_target_label(&self.target)),
        ];
        if surface == "pane" {
            if let Some(Some(pane)) = &flow.inject.target_pane {
                target_lines.push(format!("target pane: {pane}"));
            }
        }
        self.modal = Some(Modal::Confirm {
            title: format!("Inject secrets into a new {surface}?"),
            target_lines,
            consequence: "creates the herdr surface with resolved values in its creation env — values are never displayed or persisted by the plugin".to_string(),
            danger: true,
            confirm_label: "Inject".to_string(),
            cancel_label: "Cancel".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Cli {
                args,
                op: OpKind::Inject,
                label: "inject".to_string(),
            },
        });
    }

    /// `config --init` confirm.
    fn open_config_init_confirm(&mut self) {
        self.modal = Some(Modal::Confirm {
            title: "Write starter secrets config?".to_string(),
            target_lines: vec!["config.json under the plugin config dir".to_string()],
            consequence: "creates a template config with an empty bindings array — edit it to declare bindings; no secret values are involved".to_string(),
            danger: false,
            confirm_label: "Write config".to_string(),
            cancel_label: "Cancel".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Cli {
                args: vec!["config".to_string(), "--init".to_string()],
                op: OpKind::ConfigInit,
                label: "config --init".to_string(),
            },
        });
    }

    /// Resolve-select / surface-select / direction-select submission.
    fn resolve_select(&mut self, purpose: SelectPurpose, value: String) {
        match purpose {
            SelectPurpose::PickBindings {
                flow: kind,
                mut picked,
            } => {
                if value == "__done__" {
                    if picked.is_empty() {
                        self.set_status("no bindings selected — cancelled", "");
                        self.flow = None;
                        return;
                    }
                    self.flow_names_ready(kind, picked);
                    return;
                }
                if !picked.contains(&value) {
                    picked.push(value);
                }
                // Re-open the picker with the accumulated selection.
                if let Some(f) = self.flow.as_mut() {
                    f.names = picked.clone();
                }
                self.open_pick_bindings();
            }
            SelectPurpose::InjectSurface => {
                let Some(flow) = self.flow.as_mut() else {
                    return;
                };
                flow.inject.surface = Some(value.clone());
                if value == "pane" {
                    self.open_inject_direction_select();
                } else {
                    self.inject_after_surface();
                }
            }
            SelectPurpose::InjectDirection => {
                let Some(flow) = self.flow.as_mut() else {
                    return;
                };
                flow.inject.direction = Some(value);
                self.inject_pane_target_step();
            }
        }
    }

    /// After surface chosen (non-pane, or pane handled separately).
    fn inject_after_surface(&mut self) {
        // tab gets the pinned workspace; pane continues to target step.
        let is_pane = self
            .flow
            .as_ref()
            .and_then(|f| f.inject.surface.clone())
            .as_deref()
            == Some("pane");
        if is_pane {
            self.inject_pane_target_step();
        } else {
            self.open_inject_cwd_prompt();
        }
    }

    /// Pane target step: pinned origin pane confirm → prompt fallback.
    fn inject_pane_target_step(&mut self) {
        if let Some(pinned) = self.target.origin_pane_id.clone() {
            self.modal = Some(Modal::Confirm {
                title: "Split the pinned origin pane?".to_string(),
                target_lines: vec![format!("pane: {pinned}"), "surface: pane".to_string()],
                consequence: "creates a split pane next to the origin pane".to_string(),
                danger: false,
                confirm_label: "Use pane".to_string(),
                cancel_label: "Pick another / omit".to_string(),
                focus_confirm: true,
                action: ConfirmAction::UsePinnedPane { pane_id: pinned },
            });
        } else {
            self.open_inject_pane_prompt();
        }
    }

    fn open_inject_pane_prompt(&mut self) {
        self.modal = Some(Modal::Prompt {
            kind: PromptKind::InjectPaneId,
            draft: String::new(),
            placeholder: "target pane id (empty = active pane)".to_string(),
            label: "inject".to_string(),
        });
    }

    fn open_inject_cwd_prompt(&mut self) {
        self.modal = Some(Modal::Prompt {
            kind: PromptKind::InjectCwd,
            draft: String::new(),
            placeholder: "cwd for the new surface (optional — Enter for none)".to_string(),
            label: "inject".to_string(),
        });
    }

    // --- v2 console surface (tui-surfaces/v2, ADR-0039) ----------------------

    /// Mouse handling (tui-surfaces/v2 §5): console hit regions select
    /// rows and activate chips; the wheel scrolls the top `expanded`
    /// view or nudges the console selection. Modal overlays take their
    /// hits from `render_modal` (confirm buttons, select rows).
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                if let Some(view) = self.views.last_mut() {
                    view.scroll = (view.scroll as isize + delta).max(0) as usize;
                    return;
                }
                if self.modal.is_some() || self.task_rx.is_some() {
                    return;
                }
                self.list.nudge(delta);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                if self.modal.is_some() {
                    self.dispatch_overlay_hit(id);
                } else if self.views.is_empty() {
                    self.dispatch_hit(id);
                }
            }
            _ => {}
        }
    }

    /// Dispatch a console hit id recorded during `render_console`.
    fn dispatch_hit(&mut self, id: HitId) {
        match id {
            HIT_RESOLVE => self.start_flow(FlowKind::Resolve, None),
            HIT_RUN => {
                if self.gate("run") {
                    self.start_flow(FlowKind::Run, None);
                }
            }
            HIT_INJECT => {
                if self.gate("inject") {
                    self.start_flow(FlowKind::Inject, None);
                }
            }
            HIT_CAPABILITY => self.start_flow(FlowKind::Capability, None),
            HIT_INIT => {
                if self.gate("config") {
                    self.start_flow(FlowKind::ConfigInit, None);
                }
            }
            HIT_REFRESH => {
                self.start_op(OpKind::Load, vec!["config".to_string()], "load");
                self.set_status("refreshing bindings…", "");
            }
            _ => {
                if id >= HIT_ITEM_BASE {
                    // Rows record their FILTERED position; selection is
                    // by filtered position too.
                    self.list
                        .select_filtered_position((id - HIT_ITEM_BASE) as usize);
                }
            }
        }
    }

    /// Dispatch a modal-overlay hit id recorded by `render_modal`:
    /// confirm buttons activate directly, select rows choose the
    /// option under the pointer.
    fn dispatch_overlay_hit(&mut self, id: HitId) {
        match self.modal.take() {
            Some(Modal::Confirm { action, .. }) => {
                if id == HIT_CONFIRM_YES {
                    self.confirm_accepted(action);
                } else if id == HIT_CONFIRM_NO {
                    self.confirm_cancelled(action);
                } else {
                    // Click missed both buttons — restore the modal.
                    self.modal = Some(Modal::Confirm {
                        title: String::new(),
                        target_lines: Vec::new(),
                        consequence: String::new(),
                        danger: false,
                        confirm_label: String::new(),
                        cancel_label: String::new(),
                        focus_confirm: true,
                        action,
                    });
                }
            }
            Some(Modal::Select {
                purpose,
                list,
                title,
            }) => {
                if id >= HIT_SELECT_BASE {
                    let pos = (id - HIT_SELECT_BASE) as usize;
                    let f = list.filtered_indices();
                    if let Some(&idx) = f.get(pos) {
                        if !list.items[idx].disabled {
                            let value = list.items[idx].value.clone();
                            self.resolve_select(purpose, value);
                            return;
                        }
                    }
                }
                self.modal = Some(Modal::Select {
                    purpose,
                    list,
                    title,
                });
            }
            other => {
                self.modal = other;
            }
        }
    }

    /// v2 console (tui-visual-v2 §2.1/§3.13): four bands — context
    /// strip with identity/counts/warning notice + surface actions
    /// (resolve / run / inject / capability / init / refresh, gated
    /// mutations rendered disabled with reasons via `gate`), scope
    /// strip with the `/` filter field or the honest config scope
    /// (`config <file> · ⚠ n warnings`), body rows via `render_list_row`
    /// (binding name primary, `ENV` muted, validity badge — the raw
    /// `ref` lives in the detail view only),
    /// status strip with boundary-safe hints + scroll position.
    /// Mutations keep their v1 flows (prompt/select/confirm overlays);
    /// this surface only projects them.
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect, transient: &str) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let ready = matches!(self.phase, Phase::Ready);
        let filtering = self.list.filter_active;
        let query = self.list.filter_query();
        let width = bands.context.width;

        // --- context strip: identity · counts · notices + actions -----
        let target_label = sanitize_display(&format_target_label(&self.target));
        let count = if ready {
            format!("{} bindings", self.bindings.len())
        } else {
            "loading…".to_string()
        };
        let left: Vec<Span<'static>> = vec![Span::styled(
            format!(" secrets — {} · {} ", target_label, count),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        let actions = vec![
            RowAction::secondary("resolve", true),
            RowAction::secondary(
                "run",
                mutation_allowed(self.capability.as_ref(), "run").allowed,
            ),
            RowAction::secondary(
                "inject",
                mutation_allowed(self.capability.as_ref(), "inject").allowed,
            ),
            RowAction::secondary("capability", true),
            RowAction::secondary(
                "init",
                mutation_allowed(self.capability.as_ref(), "config").allowed,
            ),
            RowAction::secondary("refresh", true),
        ];
        let ctx_hits = [
            HIT_RESOLVE,
            HIT_RUN,
            HIT_INJECT,
            HIT_CAPABILITY,
            HIT_INIT,
            HIT_REFRESH,
        ];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits) {
            self.hits
                .push(id, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
        }

        // --- scope strip: filter field or honest config scope ---------
        let scope_line = if filtering {
            Line::from(vec![
                Span::styled(" / ", theme.primary),
                Span::styled(format!("{}▏", sanitize_display(&query)), theme.primary),
            ])
        } else if !query.is_empty() {
            Line::from(Span::styled(
                format!(" filter: {}", sanitize_display(&query)),
                theme.primary,
            ))
        } else {
            let mut spans: Vec<Span<'static>> = Vec::new();
            if let Some(f) = &self.config_file {
                let file = sanitize_display(f);
                let warn = if self.warnings.is_empty() {
                    String::new()
                } else {
                    format!(" · ⚠ {}", self.warnings.len())
                };
                let budget = (width as usize).saturating_sub(14);
                spans.push(Span::styled(
                    format!(" config {}", ellipsize(&file, budget)),
                    theme.muted,
                ));
                if !warn.is_empty() {
                    spans.push(Span::styled(warn, theme.warning));
                }
            } else {
                spans.push(Span::styled(
                    format!(" all · {}", self.bindings.len()),
                    theme.muted,
                ));
            }
            Line::from(spans)
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: binding rows ----------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        if !ready {
            let mut lines: Vec<Line<'static>> = Vec::new();
            match self.phase {
                Phase::Loading => {
                    lines.push(Line::from(Span::styled("  loading bindings…", theme.muted)))
                }
                Phase::Error => {
                    lines.push(Line::from(Span::styled(
                        "  ✗ failed to load secrets config",
                        theme.error.add_modifier(Modifier::BOLD),
                    )));
                    for l in self.error_text.lines() {
                        lines.push(Line::from(Span::styled(
                            clip(&sanitize_display(l), body.width as usize),
                            theme.error,
                        )));
                    }
                    lines.push(Line::from(Span::styled(
                        "  R — retry · esc — close",
                        theme.muted,
                    )));
                }
                Phase::Ready => {}
            }
            frame.render_widget(Paragraph::new(lines), body);
            return;
        }

        let bindings = &self.bindings;
        // §3.13.1 groups: invalid/reserved (0) before valid (1); the
        // header carries the group state so rows keep only the
        // per-binding validity badge.
        let group_of = |item: &SelectItem<usize>| -> u8 {
            if bindings
                .get(item.value)
                .map(|b| b.invalid_reason.is_some())
                .unwrap_or(false)
            {
                0
            } else {
                1
            }
        };
        let group_header = |rank: u8, count: usize, w: u16, t: &Theme| -> Line<'static> {
            let (label, style) = if rank == 0 {
                ("invalid / reserved", t.error)
            } else {
                ("valid", t.muted)
            };
            console_group_header(label, count, style, None, w, t).0
        };
        let (lines, hits) = self.list.render_rows(
            body.width,
            body_h,
            &theme,
            |item, is_sel, theme| {
                let Some(b) = bindings.get(item.value) else {
                    return ListRow::new(&item.label);
                };
                // §3.13.1 row anatomy: name primary + `ENV` muted +
                // validity badge. The raw `ref` stays in the detail
                // view — group-common-ish identifiers do not repeat
                // down the list. Invalid bindings stay visible (never
                // hidden) with the classified reason; the full reason
                // lives in warnings/capability (§2.5.3 detail).
                let mut row = ListRow::new(&b.name);
                row.marker = Some((
                    if is_sel { "▌ " } else { "  " }.to_string(),
                    if is_sel { theme.primary } else { theme.muted },
                ));
                row.metadata = b.env.clone();
                if let Some(reason) = &b.invalid_reason {
                    row.badges
                        .push(Badge::new("✗", invalid_badge_label(reason), theme.error, 0));
                } else {
                    row.badges.push(Badge::plain("✓", theme.success, 30));
                }
                row
            },
            Some((&group_of, &group_header)),
        );
        frame.render_widget(Paragraph::new(lines), body);
        for (fpos, y) in hits {
            self.hits.push(
                HIT_ITEM_BASE + fpos as HitId,
                Rect::new(body.x, body.y + y, body.width, 1),
            );
        }

        // --- status strip: hints + scroll position ----------------------
        let hints: Vec<KeyHint> = if filtering {
            vec![
                KeyHint::new("/", "filter"),
                KeyHint::new("enter", "apply"),
                KeyHint::new("esc", "cancel"),
            ]
        } else {
            vec![
                KeyHint::new("enter", "detail"),
                KeyHint::new("?", "help"),
                KeyHint::new("/", "filter"),
                KeyHint::new("r", "resolve"),
                KeyHint::new("n", "run"),
                KeyHint::new("i", "inject"),
                KeyHint::new("c", "capability"),
                KeyHint::new("w", "init"),
                KeyHint::new("R", "refresh"),
            ]
        };
        let shown = self.list.filtered_len();
        // One footer: transient op status leads, hints + scroll
        // position follow; hints alone when idle.
        let mut status = transient.to_string();
        if shown > body_h {
            let pos = format!("{}/{}", self.list.filtered_position() + 1, shown);
            status = if status.is_empty() {
                pos
            } else {
                format!("{status} · {pos}")
            };
        }
        let footer = console_footer_text(
            &status,
            &hints,
            bands.status.width.saturating_sub(1),
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {footer}"),
                theme.muted,
            ))),
            bands.status,
        );
    }

    // --- key handling ---------------------------------------------------------------

    /// Returns false to exit the TUI.
    fn handle_key(&mut self, ev: KeyEvent) -> bool {
        if self.modal.is_some() {
            return self.handle_modal_key(ev);
        }
        if !self.views.is_empty() {
            return self.handle_view_key(ev);
        }
        // Root list. While a task runs, Esc/Ctrl-C notes it; other keys
        // still reach the list.
        if self.task_rx.is_some() {
            match ev.code {
                KeyCode::Esc => {
                    self.cancel_task();
                    return true;
                }
                KeyCode::Char('c') if ev.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.cancel_task();
                    return true;
                }
                _ => {}
            }
        }
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match self.list.handle_key(&ev) {
            ListKeyResult::Consumed => true,
            ListKeyResult::Ignored => self.handle_root_extra_key(&ev),
            ListKeyResult::Cancel => false,
            ListKeyResult::OpenDetail => {
                if let Some(idx) = self.list.selected().map(|i| i.value) {
                    if let Some(binding) = self.bindings.get(idx) {
                        self.push_view(ScrollView {
                            title: format!("binding {}", binding.name),
                            lines: binding_detail_lines(binding),
                            scroll: 0,
                        });
                    }
                }
                true
            }
        }
    }

    fn handle_root_extra_key(&mut self, ev: &KeyEvent) -> bool {
        if ev.kind != KeyEventKind::Press
            || ev.modifiers.contains(KeyModifiers::CONTROL)
            || ev.modifiers.contains(KeyModifiers::ALT)
            || self.list.filter_active
        {
            return true;
        }
        match ev.code {
            KeyCode::Char('r') => {
                self.start_flow(FlowKind::Resolve, None);
                true
            }
            KeyCode::Char('n') => {
                if self.gate("run") {
                    self.start_flow(FlowKind::Run, None);
                }
                true
            }
            KeyCode::Char('i') => {
                if self.gate("inject") {
                    self.start_flow(FlowKind::Inject, None);
                }
                true
            }
            KeyCode::Char('c') => {
                self.start_flow(FlowKind::Capability, None);
                true
            }
            KeyCode::Char('w') => {
                if self.gate("config") {
                    self.start_flow(FlowKind::ConfigInit, None);
                }
                true
            }
            KeyCode::Char('R') => {
                self.start_op(OpKind::Load, vec!["config".to_string()], "load");
                self.set_status("refreshing bindings…", "");
                true
            }
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.push_view(ScrollView {
                    title: "help — keymap".to_string(),
                    lines: help_lines(),
                    scroll: 0,
                });
                true
            }
            _ => true,
        }
    }

    fn handle_view_key(&mut self, ev: KeyEvent) -> bool {
        if ev.kind != KeyEventKind::Press {
            return true;
        }
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let is_binding_detail = self
            .views
            .last()
            .map(|v| v.title.starts_with("binding "))
            .unwrap_or(false);
        match ev.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(v) = self.views.last_mut() {
                    v.scroll = v.scroll.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(v) = self.views.last_mut() {
                    v.scroll = v.scroll.saturating_add(1);
                }
            }
            KeyCode::PageUp => {
                if let Some(v) = self.views.last_mut() {
                    v.scroll = v.scroll.saturating_sub(10);
                }
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if let Some(v) = self.views.last_mut() {
                    v.scroll = v.scroll.saturating_add(10);
                }
            }
            KeyCode::Home => {
                if let Some(v) = self.views.last_mut() {
                    v.scroll = 0;
                }
            }
            KeyCode::End => {
                if let Some(v) = self.views.last_mut() {
                    v.scroll = usize::MAX / 2;
                }
            }
            KeyCode::Char('r') if is_binding_detail => {
                let name = self
                    .views
                    .last()
                    .and_then(|v| v.title.strip_prefix("binding "))
                    .unwrap_or("")
                    .to_string();
                self.start_flow(FlowKind::Resolve, Some(vec![name]));
            }
            KeyCode::Char('n') if is_binding_detail => {
                if self.gate("run") {
                    let name = self
                        .views
                        .last()
                        .and_then(|v| v.title.strip_prefix("binding "))
                        .unwrap_or("")
                        .to_string();
                    self.start_flow(FlowKind::Run, Some(vec![name]));
                }
            }
            KeyCode::Char('i') if is_binding_detail => {
                if self.gate("inject") {
                    let name = self
                        .views
                        .last()
                        .and_then(|v| v.title.strip_prefix("binding "))
                        .unwrap_or("")
                        .to_string();
                    self.start_flow(FlowKind::Inject, Some(vec![name]));
                }
            }
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.push_view(ScrollView {
                    title: "help — keymap".to_string(),
                    lines: help_lines(),
                    scroll: 0,
                });
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pop_view();
            }
            _ => {}
        }
        true
    }

    // --- modal handling --------------------------------------------------------------

    fn handle_modal_key(&mut self, ev: KeyEvent) -> bool {
        if ev.kind != KeyEventKind::Press {
            return true;
        }
        // Ctrl-C cancels the modal decision (never exits mid-flow).
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            self.modal = None;
            self.flow = None;
            return true;
        }
        match self.modal.take() {
            Some(Modal::Prompt {
                kind,
                mut draft,
                placeholder,
                label,
            }) => {
                match ev.code {
                    KeyCode::Char(c)
                        if !ev.modifiers.contains(KeyModifiers::CONTROL)
                            && !ev.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        draft.push(c);
                        self.modal = Some(Modal::Prompt {
                            kind,
                            draft,
                            placeholder,
                            label,
                        });
                    }
                    KeyCode::Backspace => {
                        draft.pop();
                        self.modal = Some(Modal::Prompt {
                            kind,
                            draft,
                            placeholder,
                            label,
                        });
                    }
                    KeyCode::Enter => {
                        self.prompt_submit(kind, draft);
                    }
                    KeyCode::Esc => {
                        self.flow = None;
                    }
                    _ => {
                        self.modal = Some(Modal::Prompt {
                            kind,
                            draft,
                            placeholder,
                            label,
                        });
                    }
                }
                true
            }
            Some(Modal::Select {
                purpose,
                mut list,
                title,
            }) => {
                match list.handle_key(&ev) {
                    ListKeyResult::Consumed => {
                        self.modal = Some(Modal::Select {
                            purpose,
                            list,
                            title,
                        });
                    }
                    ListKeyResult::Ignored => {
                        self.modal = Some(Modal::Select {
                            purpose,
                            list,
                            title,
                        });
                    }
                    ListKeyResult::OpenDetail => {
                        if let Some(item) = list.selected() {
                            let value = item.value.clone();
                            self.resolve_select(purpose, value);
                        } else {
                            self.modal = Some(Modal::Select {
                                purpose,
                                list,
                                title,
                            });
                        }
                    }
                    ListKeyResult::Cancel => {
                        // Esc keeps accumulated picks (TS picker cancel
                        // semantics): finish with what was picked.
                        match purpose {
                            SelectPurpose::PickBindings { flow: kind, picked } => {
                                if picked.is_empty() {
                                    self.set_status("no bindings selected — cancelled", "");
                                    self.flow = None;
                                } else {
                                    self.flow_names_ready(kind, picked);
                                }
                            }
                            _ => {
                                self.flow = None;
                            }
                        }
                    }
                }
                true
            }
            Some(Modal::Confirm {
                title,
                target_lines,
                consequence,
                danger,
                confirm_label,
                cancel_label,
                focus_confirm,
                action,
            }) => {
                let mut focus_confirm = focus_confirm;
                match ev.code {
                    KeyCode::Char('y') => {
                        self.confirm_accepted(action);
                    }
                    KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Char('n') => {
                        // Enter/Space activate the FOCUSED button
                        // (TS ConfirmView focusConfirm semantics).
                        if matches!(ev.code, KeyCode::Enter | KeyCode::Char(' ')) && focus_confirm {
                            self.confirm_accepted(action);
                        } else {
                            self.confirm_cancelled(action);
                        }
                    }
                    KeyCode::Esc => {
                        self.confirm_cancelled(action);
                    }
                    KeyCode::Tab | KeyCode::BackTab | KeyCode::Left | KeyCode::Right => {
                        focus_confirm = !focus_confirm;
                        self.modal = Some(Modal::Confirm {
                            title,
                            target_lines,
                            consequence,
                            danger,
                            confirm_label,
                            cancel_label,
                            focus_confirm,
                            action,
                        });
                    }
                    _ => {
                        self.modal = Some(Modal::Confirm {
                            title,
                            target_lines,
                            consequence,
                            danger,
                            confirm_label,
                            cancel_label,
                            focus_confirm,
                            action,
                        });
                    }
                }
                true
            }
            None => true,
        }
    }

    fn prompt_submit(&mut self, kind: PromptKind, draft: String) {
        match kind {
            PromptKind::RunCommand => {
                let trimmed = draft.trim().to_string();
                if trimmed.is_empty() {
                    self.set_status("empty command — cancelled", "");
                    self.flow = None;
                    return;
                }
                match split_command_line(&trimmed) {
                    Err(e) => {
                        self.set_status(&format!("command parse failed: {e}"), "");
                        // Re-open the prompt with the draft preserved.
                        self.modal = Some(Modal::Prompt {
                            kind,
                            draft,
                            placeholder:
                                "command to run with injected env (quotes allowed; no shell)"
                                    .to_string(),
                            label: "run".to_string(),
                        });
                    }
                    Ok(argv) if argv.is_empty() => {
                        self.set_status("empty command — cancelled", "");
                        self.flow = None;
                    }
                    Ok(argv) => {
                        self.open_run_confirm(argv);
                    }
                }
            }
            PromptKind::InjectCwd => {
                let cwd = draft.trim().to_string();
                if let Some(flow) = self.flow.as_mut() {
                    flow.inject.cwd = if cwd.is_empty() { None } else { Some(cwd) };
                }
                self.open_inject_confirm();
            }
            PromptKind::InjectPaneId => {
                let pane = draft.trim().to_string();
                if let Some(flow) = self.flow.as_mut() {
                    flow.inject.target_pane = Some(if pane.is_empty() { None } else { Some(pane) });
                }
                self.open_inject_cwd_prompt();
            }
        }
    }

    /// Confirm declined: `UsePinnedPane` falls through to the manual
    /// pane prompt (TS "Pick another / omit"); everything else aborts
    /// the flow.
    fn confirm_cancelled(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::UsePinnedPane { .. } => {
                self.modal = None;
                self.open_inject_pane_prompt();
            }
            _ => {
                self.modal = None;
                self.flow = None;
            }
        }
    }

    fn confirm_accepted(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Cli { args, op, label } => {
                self.start_op(op, args, &label);
                self.modal = None;
            }
            ConfirmAction::RunHandoff { args } => {
                self.handoff = Some(args);
                self.modal = None;
            }
            ConfirmAction::UsePinnedPane { pane_id } => {
                if let Some(flow) = self.flow.as_mut() {
                    flow.inject.target_pane = Some(Some(pane_id));
                }
                self.modal = None;
                self.open_inject_cwd_prompt();
            }
        }
    }

    // --- render -------------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        // Transient op status merges into the console's single status
        // band; pushed view canvases keep their own footer, so the
        // outer row exists only while a view is up AND status is
        // non-empty — exactly one footer at all times (tui-visual-v2
        // shared acceptance: no duplicate footers).
        let mut status = if self.task_rx.is_some() {
            format!(
                "{}… (esc notes; CLI timeout bounds)",
                sanitize_display(&self.task_label)
            )
        } else {
            sanitize_display(&self.status_left)
        };
        if !status.is_empty() && !self.status_right.is_empty() {
            status.push_str("  ");
            status.push_str(&sanitize_display(&self.status_right));
        }
        // Paragraph writes only its text cells — clear first so borders
        // from a previous overlay frame cannot leave stale glyphs.
        frame.render_widget(Clear, area);
        // A pushed ScrollView replaces the console with a chromeless
        // canvas (tui-visual-v1 §4.5); the active modal renders as a
        // centered `raised` dialog over the body.
        if self.modal.is_none() && !self.views.is_empty() {
            // One footer: transient op status merges into the canvas
            // footer's hint band — never a second status row (#549 R3-03).
            self.render_view(frame, area, &status);
        } else {
            self.render_console(frame, area, &status);
        }
        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
    }

    /// Chromeless scroll canvas for pushed views (tui-visual-v1 §4.5):
    /// bold title, border-colored rule, wrapped body, and a footer row
    /// carrying the key hint left and the `n/m` position right.
    fn render_view(&self, frame: &mut ratatui::Frame, area: Rect, transient: &str) {
        let Some(view) = self.views.last() else {
            return;
        };
        let width = area.width as usize;
        if width == 0 || area.height == 0 {
            return;
        }
        let theme = &self.theme;
        let is_detail = view.title.starts_with("binding ");
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(
                    " {}",
                    clip(&sanitize_display(&view.title), width.saturating_sub(1))
                ),
                theme.foreground.add_modifier(Modifier::BOLD),
            ))),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height > 1 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled("─".repeat(width), theme.border))),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        }
        let body_area = Rect::new(
            area.x,
            area.y + 2,
            area.width,
            area.height.saturating_sub(3),
        );
        let wrapped = wrap_view_lines_pub(&view.lines, width);
        let body_h = body_area.height as usize;
        let max_scroll = wrapped.len().saturating_sub(body_h);
        let scroll = view.scroll.min(max_scroll);
        let window: Vec<Line> = wrapped
            .iter()
            .skip(scroll)
            .take(body_h)
            .map(|l| {
                Line::from(Span::styled(
                    clip(&sanitize_display(l), width),
                    theme.foreground,
                ))
            })
            .collect();
        frame.render_widget(Paragraph::new(window), body_area);
        // Footer hint (TS BindingDetailView footer / generic back hint)
        // left, scroll position right.
        let hint = if is_detail {
            "? — help · r resolve · n run · i inject · esc — back"
        } else {
            "esc — back"
        };
        let hint = if transient.is_empty() {
            hint.to_string()
        } else {
            format!("{} · {}", transient.trim(), hint)
        };
        let pos = format!(
            "{}/{}",
            (scroll + 1).min(wrapped.len().max(1)),
            wrapped.len()
        );
        let pos_w = UnicodeWidthStr::width(pos.as_str());
        let hint_text = clip(&hint, width.saturating_sub(pos_w + 2));
        let pad = width.saturating_sub(UnicodeWidthStr::width(hint_text.as_str()) + pos_w);
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(hint_text, theme.muted),
                Span::raw(" ".repeat(pad)),
                Span::styled(pos, theme.muted),
            ])),
            Rect::new(
                area.x,
                area.y + area.height.saturating_sub(1),
                area.width,
                1,
            ),
        );
    }

    /// Centered `raised` dialogs (tui-visual-v1 §4.2–§4.4): prompt and
    /// confirm use content-sized Medium dialogs; the select picker is a
    /// Large dialog filled by the themed SelectList. Hit rects for
    /// select rows and confirm buttons are recorded for the pointer.
    fn render_modal(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        match self.modal.take() {
            Some(Modal::Prompt {
                kind,
                draft,
                placeholder,
                label,
            }) => {
                render_prompt_box(frame, area, &label, &draft, &placeholder, &theme);
                self.modal = Some(Modal::Prompt {
                    kind,
                    draft,
                    placeholder,
                    label,
                });
            }
            Some(Modal::Select {
                purpose,
                mut list,
                title,
            }) => {
                // Compact raised dialog sized to the filtered list
                // (header + blank + items + 2 borders).
                let want = list.filtered_len()
                    + usize::from(list.filter_active || !list.committed_filter.is_empty())
                    + 3;
                let list_h = want
                    .clamp(6, 18)
                    .min(area.height.saturating_sub(8) as usize);
                let h = (list_h as u16 + 4).min(area.height).max(4);
                let rect = shell::dialog_rect(area, DialogWidth::Large, h);
                frame.render_widget(Clear, rect);
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme.border)
                    .style(theme.raised);
                let inner = Rect::new(
                    rect.x + 1,
                    rect.y + 1,
                    rect.width.saturating_sub(2),
                    rect.height.saturating_sub(2),
                );
                let body_h = inner.height.saturating_sub(2) as usize;
                // Geometry pass (no detail column) locates item rows;
                // the display pass keeps the inline detail column —
                // both compute the same scroll window at w/h.
                let (_, top, chrome, rows) =
                    list.render_panel(&theme, inner.width as usize, body_h);
                let lines = list.render(&theme, inner.width as usize, body_h);
                let mut all: Vec<Line<'static>> = vec![
                    dialog_header(&title, "esc", &theme, inner.width),
                    Line::from(""),
                ];
                all.extend(lines);
                frame.render_widget(Paragraph::new(all).block(block), rect);
                for i in 0..rows {
                    let ry = inner.y + 2 + chrome as u16 + i as u16;
                    if ry < inner.y + inner.height {
                        self.hits.push(
                            HIT_SELECT_BASE + (top + i) as HitId,
                            Rect::new(inner.x, ry, inner.width, 1),
                        );
                    }
                }
                self.modal = Some(Modal::Select {
                    purpose,
                    list,
                    title,
                });
            }
            Some(Modal::Confirm {
                title,
                target_lines,
                consequence,
                danger,
                confirm_label,
                cancel_label,
                focus_confirm,
                action,
            }) => {
                let (yes, no) = render_confirm_box(
                    frame,
                    area,
                    &title,
                    &target_lines,
                    &consequence,
                    danger,
                    &confirm_label,
                    &cancel_label,
                    focus_confirm,
                    &theme,
                );
                self.hits.push(HIT_CONFIRM_YES, yes);
                self.hits.push(HIT_CONFIRM_NO, no);
                self.modal = Some(Modal::Confirm {
                    title,
                    target_lines,
                    consequence,
                    danger,
                    confirm_label,
                    cancel_label,
                    focus_confirm,
                    action,
                });
            }
            None => {}
        }
    }
}

/// Centered raised confirm dialog (tui-visual-v1 §4.3): title /
/// target lines / consequence on the `theme.raised` surface, real
/// `button()` affordances for cancel/confirm. Returns absolute hit
/// rects for the two buttons.
#[allow(clippy::too_many_arguments)]
fn render_confirm_box(
    frame: &mut ratatui::Frame,
    area: Rect,
    title: &str,
    target_lines: &[String],
    consequence: &str,
    danger: bool,
    confirm_label: &str,
    cancel_label: &str,
    focus_confirm: bool,
    theme: &Theme,
) -> (Rect, Rect) {
    let inner_w = DialogWidth::Medium.cols().saturating_sub(2);
    let wrap_w = inner_w as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        sanitize_display(title),
        (if danger {
            theme.error
        } else {
            theme.foreground
        })
        .add_modifier(Modifier::BOLD),
    )));
    for t in target_lines {
        for wrapped in wrap_text(&sanitize_display(t), wrap_w) {
            lines.push(Line::from(Span::styled(wrapped, theme.foreground)));
        }
    }
    if !consequence.is_empty() {
        lines.push(Line::from(""));
        for cl in consequence.lines() {
            for wrapped in wrap_text(&sanitize_display(cl), wrap_w) {
                lines.push(Line::from(Span::styled(wrapped, theme.muted)));
            }
        }
    }
    lines.push(Line::from(""));
    // Footer row: cancel left, confirm right — real `button()` spans
    // so the hit rects match the rendered cells.
    let (no_spans, no_w) = button(
        cancel_label,
        ButtonKind::Secondary,
        true,
        !focus_confirm,
        theme,
    );
    let (yes_spans, yes_w) = button(
        confirm_label,
        ButtonKind::Primary,
        true,
        focus_confirm,
        theme,
    );
    let mut footer: Vec<Span<'static>> = no_spans;
    footer.push(Span::styled(" n esc ".to_string(), theme.muted));
    let left_w = no_w as usize + 6;
    let danger_w = if danger { 2usize } else { 0 };
    let right_w = danger_w + yes_w as usize + 2;
    let gap = (inner_w as usize).saturating_sub(left_w + right_w);
    footer.push(Span::raw(" ".repeat(gap)));
    if danger {
        footer.push(Span::styled("⚠ ".to_string(), theme.error));
    }
    footer.push(Span::styled("y ".to_string(), theme.muted));
    footer.extend(yes_spans);
    lines.push(Line::from(footer));
    // header + blank + body + footer inside the bordered block.
    let h = (lines.len() as u16 + 4).min(area.height).max(4);
    let rect = shell::dialog_rect(area, DialogWidth::Medium, h);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.border)
        .style(theme.raised);
    let inner = Rect::new(
        rect.x + 1,
        rect.y + 1,
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(2),
    );
    let mut all: Vec<Line<'static>> = vec![
        dialog_header("confirm", "esc", theme, inner.width),
        Line::from(""),
    ];
    all.extend(lines);
    frame.render_widget(Paragraph::new(all).block(block), rect);
    // The button row is the last content line inside the block.
    // Returns `(confirm, cancel)` absolute rects — confirm sits in the
    // right group (`y <confirm>`), cancel in the left (`<cancel> n esc`).
    let fy = inner.y + inner.height.saturating_sub(1);
    let fx = inner.x;
    (
        Rect::new(
            fx + inner.width.saturating_sub(right_w as u16),
            fy,
            (right_w as u16).min(inner.width),
            1,
        ),
        Rect::new(fx, fy, (left_w as u16).min(inner.width), 1),
    )
}

/// Centered raised single-line prompt dialog (tui-visual-v1 §4.4):
/// label row, `draft▏` input line (placeholder muted when empty),
/// key-hint footer.
fn render_prompt_box(
    frame: &mut ratatui::Frame,
    area: Rect,
    label: &str,
    draft: &str,
    placeholder: &str,
    theme: &Theme,
) {
    let inner_w = DialogWidth::Medium.cols().saturating_sub(2);
    let input_budget = inner_w as usize;
    let input_line: Line<'static> = if draft.is_empty() && !placeholder.is_empty() {
        Line::from(vec![
            Span::styled("▏".to_string(), theme.primary),
            Span::styled(
                clip(
                    &sanitize_display(placeholder),
                    input_budget.saturating_sub(1),
                ),
                theme.muted,
            ),
        ])
    } else {
        Line::from(vec![Span::styled(
            clip(&sanitize_display(&format!("{draft}▏")), input_budget),
            theme.foreground,
        )])
    };
    let lines = vec![
        input_line,
        Line::from(""),
        Line::from(Span::styled(
            "enter submit · esc cancel".to_string(),
            theme.muted,
        )),
    ];
    let h = (lines.len() as u16 + 4).min(area.height).max(4);
    let rect = shell::dialog_rect(area, DialogWidth::Medium, h);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.border)
        .style(theme.raised);
    let mut all: Vec<Line<'static>> =
        vec![dialog_header(label, "esc", theme, inner_w), Line::from("")];
    all.extend(lines);
    frame.render_widget(Paragraph::new(all).block(block), rect);
}

fn wrap_view_lines_pub(lines: &[String], width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for l in lines {
        if UnicodeWidthStr::width(l.as_str()) <= width.max(1) {
            out.push(l.clone());
        } else {
            out.extend(wrap_text(l, width.max(1)));
        }
    }
    out
}

fn binding_detail_lines(b: &BindingView) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "binding {}{}",
        b.name,
        if b.invalid_reason.is_some() {
            " — INVALID"
        } else {
            ""
        }
    ));
    lines.push(format!("env name: {}", b.env));
    lines.push(format!("ref: {}", b.ref_));
    if let Some(pid) = &b.project_id {
        lines.push(format!("project: {pid}"));
    }
    if let Some(reason) = &b.invalid_reason {
        lines.push(format!("invalid: {reason}"));
    }
    lines.push(String::new());
    lines.push("secret values are NEVER displayed, logged, or placed in argv".to_string());
    lines.push("(ADR-0027). Only the name/env/ref metadata above is rendered.".to_string());
    lines.push(String::new());
    lines.push("r resolve preview · n run w/ env · i inject into surface".to_string());
    lines
}

fn help_lines() -> Vec<String> {
    vec![
        "secrets — secret bindings browser (ADR-0027: values never displayed)".to_string(),
        String::new(),
        "  header chips     resolve · run · inject · capability · init · refresh (clickable)"
            .to_string(),
        "  ↑/k ↓/j        move · click row selects".to_string(),
        "  /              filter".to_string(),
        "  enter          binding detail".to_string(),
        "  r              resolve preview (metadata only)".to_string(),
        "  n              run command w/ env (confirm)".to_string(),
        "  i              inject into new surface (confirm)".to_string(),
        "  c              capability / provider info".to_string(),
        "  w              init starter config (confirm)".to_string(),
        "  R              refresh".to_string(),
        "  ?/h            help".to_string(),
        "  esc/q          back / close".to_string(),
        String::new(),
        "Secret values are never rendered — binding names only (ADR-0027).".to_string(),
    ]
}

// --- entrypoint --------------------------------------------------------------------

const USAGE: &str = "usage: secrets tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)\n";

fn tui_main(args: &[String]) -> i32 {
    let command = args.first().map(|s| s.as_str()).unwrap_or("main");
    match command {
        "open" => run_open(),
        "main" => run_main(),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            0
        }
        other => {
            eprintln!("unknown tui command: {other}");
            2
        }
    }
}

/// `run` hand-off (ADR-0027): leave the TUI so the terminal is restored,
/// run `secrets run --binding … -- <cmd>` with inherited stdio (values →
/// child env only), then respawn `secrets tui main` and wait for it.
fn run_handoff(args: &[String]) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(_) => return 1,
    };
    let run_status = Command::new(&exe)
        .args(args)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status();
    let _ = writeln!(io::stdout());
    match run_status {
        Ok(status) => {
            if let Some(code) = status.code() {
                if code != 0 {
                    eprintln!("secrets run: exited {code}");
                }
            }
        }
        Err(err) => {
            eprintln!("secrets run: spawn failed: {err}");
            return 1;
        }
    }
    // Respawn the TUI so the user lands back on the bindings browser.
    match Command::new(&exe)
        .args(["tui", "main"])
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .status()
    {
        Ok(status) => status.code().unwrap_or(0),
        Err(_) => 1,
    }
}

fn run_main() -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    let mut app = App::new(target);

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("secrets-tui: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::terminal::EnterAlternateScreen,
        EnableMouseCapture
    );
    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(err) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("secrets-tui: {err}");
            return 1;
        }
    };

    let mut handoff: Option<Vec<String>> = None;
    let result = (|| -> io::Result<()> {
        loop {
            app.poll_tasks();
            terminal.draw(|frame| {
                let area = frame.area();
                app.render(frame, area);
            })?;
            if let Some(args) = app.handoff.take() {
                handoff = Some(args);
                break;
            }
            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Press && !app.handle_key(key) {
                            break;
                        }
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = terminal.show_cursor();
    crossterm::execute!(io::stdout(), DisableMouseCapture).ok();
    crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen).ok();
    crossterm::terminal::disable_raw_mode().ok();

    if let Err(err) = result {
        eprintln!("secrets-tui: {err}");
        return 1;
    }
    if let Some(args) = handoff {
        return run_handoff(&args);
    }
    let _ = writeln!(io::stderr(), "secrets tui exited");
    0
}

/// `secrets tui ...` entrypoint; returns the process exit code.
pub fn run(args: &[String]) -> i32 {
    tui_main(args)
}

#[cfg(test)]
mod tests {
    use hoxay_tui::testkit::{area_text, cell_style, find_text, row_text};
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;
    use ratatui::Terminal;

    use super::*;

    fn target() -> PinnedTarget {
        PinnedTarget {
            workspace_id: None,
            tab_id: None,
            origin_pane_id: None,
            origin_cwd: None,
            session: Some("tui-test".to_string()),
        }
    }

    fn binding(name: &str, env: &str, invalid: bool) -> BindingView {
        BindingView {
            name: name.to_string(),
            env: env.to_string(),
            ref_: format!("op://prod/{name}"),
            project_id: None,
            invalid_reason: invalid.then(|| "reserved env name".to_string()),
        }
    }

    fn app_with(bindings: Vec<BindingView>) -> App {
        let mut app = App {
            target: target(),
            capability: None,
            capability_payload: None,
            bindings,
            list: SelectList::new("no bindings"),
            phase: Phase::Ready,
            error_text: String::new(),
            views: Vec::new(),
            modal: None,
            flow: None,
            status_left: String::new(),
            status_right: String::new(),
            task_rx: None,
            task_label: String::new(),
            handoff: None,
            config_file: None,
            warnings: Vec::new(),
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        };
        app.refresh_list();
        app
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f, f.area())).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn invalid_reserved_group_before_valid() {
        let mut app = app_with(vec![
            binding("stripe-key", "STRIPE_KEY", false),
            binding("herdr-env", "HERDR_X", true),
            binding("db-pass", "DB_PASS", false),
        ]);
        let buf = render_app(&mut app, 100, 30);
        let (hx, _) = find_text(&buf, "invalid / reserved (").expect("invalid group header");
        let (_, vy) = find_text(&buf, "valid (").expect("valid group header");
        let (_, iy) = find_text(&buf, "invalid / reserved (").unwrap();
        assert!(iy < vy, "invalid group must precede valid group");
        // The invalid binding row carries the classified badge.
        let (_, by) = find_text(&buf, "herdr-env").expect("invalid binding row");
        let row = row_text(&buf, by, 0, 100);
        assert!(row.contains('✗'), "invalid badge missing: {row}");
        // Valid rows keep the plain validity marker.
        let (_, sy) = find_text(&buf, "stripe-key").expect("valid binding row");
        let srow = row_text(&buf, sy, 0, 100);
        assert!(srow.contains('✓'), "valid badge missing: {srow}");
        let _ = hx;
    }

    #[test]
    fn list_omits_raw_ref_and_keeps_single_footer() {
        let mut app = app_with(vec![
            binding("stripe-key", "STRIPE_KEY", false),
            binding("herdr-env", "HERDR_X", true),
        ]);
        app.status_left = "resolve finished".to_string();
        let buf = render_app(&mut app, 100, 30);
        let text = area_text(&buf, buf.area).join("\n");
        assert!(
            !text.contains("op://"),
            "raw secret ref leaked into console:\n{text}"
        );
        // Transient status merges into the one status band — the hint
        // text must appear exactly once, on the same row as status.
        let hint_rows: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("enter detail"))
            .collect();
        assert_eq!(hint_rows.len(), 1, "duplicate footer rows:\n{text}");
        assert!(
            hint_rows[0].contains("resolve finished"),
            "transient status missing from footer: {}",
            hint_rows[0]
        );
    }

    #[test]
    fn invalid_binding_is_selectable() {
        let app = app_with(vec![
            binding("stripe-key", "STRIPE_KEY", false),
            binding("herdr-env", "HERDR_X", true),
        ]);
        // The cursor lands on the invalid row (grouped first, never
        // buried, still inspectable — not skipped as disabled).
        let sel = app.list.selected().expect("selection");
        assert_eq!(sel.label, "herdr-env → HERDR_X");
    }

    #[test]
    fn footer_keeps_help_token_at_narrow_widths() {
        for width in [40u16, 48, 60] {
            let mut app = app_with(vec![binding("stripe-key", "STRIPE_KEY", false)]);
            let buf = render_app(&mut app, width, 24);
            let footer = row_text(&buf, 23, 0, width);
            assert!(footer.contains("? help"), "w{width}: {footer}");
        }
    }

    #[test]
    fn invalid_binding_name_stays_readable() {
        let mut app = app_with(vec![
            binding("stripe-key", "STRIPE_KEY", false),
            binding("herdr-env", "HERDR_X", true),
        ]);
        let buf = render_app(&mut app, 80, 24);
        let (x, y) = find_text(&buf, "herdr-env").expect("invalid binding name");
        let row = row_text(&buf, y, 0, 80);
        assert!(row.contains("herdr-env"), "{row}");
        let style = cell_style(&buf, x, y).expect("name cell");
        assert!(!style.add_modifier.contains(Modifier::DIM), "{style:?}");
        assert_ne!(style.fg, app.theme.disabled.fg);
    }
}
