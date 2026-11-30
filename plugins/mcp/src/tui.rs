//! rebuildup.mcp diagnostics TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui-v1.md; native Rust
//! port of `tui.ts` + `tui-support.ts` + `tui-views.ts` for #332).
//!
//! Two entry modes, both argv-only (no shell):
//!
//!   `mcp tui open`  `open` action helper: pins the origin context and
//!                   calls `plugin.pane.open` (placement "tab"), then
//!                   exits promptly.
//!   `mcp tui main`  pane entrypoint (`[[panes]] id="main"`): the
//!                   read-only diagnostics browser.
//!
//! Scope (issue #248): DIAGNOSTICS ONLY. The stdio MCP server is never
//! screen-ified (ADR-0025/0033) — no `serve`, no tool invocation, no
//! mutations. Every read goes through the plugin's own `capability`
//! document (in-process `cli::capability_payload`, ADR-0036 pattern —
//! same contract document MCP clients read through `herdr_capability`).
//! Non-TTY stdin degrades to a plain-text capability summary.

use std::io::{self, IsTerminal, Write};
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Terminal;
use serde_json::{json, Map, Value};

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::text::{clip, wrap_text};

use crate::cli;
use crate::model::PLUGIN_ID;

const PLUGIN_VERSION: &str = "0.7.0";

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
    /// Origin cwd — display only.
    origin_cwd: Option<String>,
    /// Session name when the socket maps to a named session.
    session: Option<String>,
}

fn env_str(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn jstr(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Tolerant parse of `HERDR_PLUGIN_CONTEXT_JSON` (never fails).
fn parse_plugin_context() -> Map<String, Value> {
    let Some(raw) = env_str("HERDR_PLUGIN_CONTEXT_JSON") else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// Resolve the pinned launch target. Precedence per field: explicit
/// `HERDR_TUI_*` env pins → `HERDR_PLUGIN_CONTEXT_JSON` origin fields →
/// None. `HERDR_PANE_ID` is deliberately ignored: it identifies the UI
/// pane itself (surface identity), which is never a target.
fn resolve_pinned_target() -> PinnedTarget {
    let context = parse_plugin_context();
    let focused_pane = context
        .get("focused_pane")
        .and_then(|v| v.as_object())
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
        .and_then(|t| t.session);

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
        parts.push(format!("session {}", s));
    }
    if let Some(w) = &target.workspace_id {
        parts.push(format!("ws {}", w));
    }
    if let Some(p) = &target.origin_pane_id {
        parts.push(format!("pane {}", p));
    }
    if let Some(c) = &target.origin_cwd {
        parts.push(format!("cwd {}", c));
    }
    if parts.is_empty() {
        "no pinned target".to_string()
    } else {
        parts.join(" · ")
    }
}

// --- pane opening (open action → plugin.pane.open) ---------------------------

/// Params for `plugin.pane.open` (ADR-0031 verified shape). Placement is
/// `tab` per the tui-v1 placement policy.
fn build_pane_open_params(target: &PinnedTarget) -> Value {
    let mut env = Map::new();
    if let Some(v) = &target.workspace_id {
        env.insert("HERDR_TUI_WORKSPACE_ID".into(), json!(v));
    }
    if let Some(v) = &target.tab_id {
        env.insert("HERDR_TUI_TAB_ID".into(), json!(v));
    }
    if let Some(v) = &target.origin_pane_id {
        env.insert("HERDR_TUI_PANE_ID".into(), json!(v));
    }
    if let Some(v) = &target.origin_cwd {
        env.insert("HERDR_TUI_CWD".into(), json!(v));
    }
    let mut params = Map::new();
    params.insert("plugin_id".into(), json!(PLUGIN_ID));
    params.insert("entrypoint".into(), json!("main"));
    params.insert("placement".into(), json!("tab"));
    params.insert("env".into(), Value::Object(env));
    if let Some(w) = &target.workspace_id {
        params.insert("workspace_id".into(), json!(w));
    }
    Value::Object(params)
}

/// Open the mcp diagnostics pane through the documented socket API.
/// `plugin.pane.open` is a herdr-state mutation: target resolution runs
/// with `mutation: true` so an implicit default-session fallback fails
/// closed (`target_required`).
/// `(kind, message)` pair matching TS `runOpen`'s `err.code`/`err.message`
/// extraction: RPC errors keep the upstream code with the `"code: message"`
/// display as the message; transport failures surface a stable kind (TS
/// leaks the Node errno code — a runtime-specific transport diagnostic).
fn open_mcp_pane(params: &Value) -> Result<Value, (String, String)> {
    let target = resolve_target(&ResolveTargetOptions {
        session: None,
        socket_path: None,
        mutation: true,
    })
    .map_err(|e| (e.code.as_str().to_string(), e.message.clone()))?;
    socket::request(
        &target.socket_path,
        "plugin.pane.open",
        params.clone(),
        10_000,
    )
    .map_err(|e| match e {
        socket::ClientError::Rpc(r) => (r.code.clone(), format!("{}: {}", r.code, r.message)),
        socket::ClientError::Io(m) => ("TRANSPORT".to_string(), m),
        socket::ClientError::Timeout(m)
        | socket::ClientError::Closed(m)
        | socket::ClientError::Malformed(m) => ("pane_open_failed".to_string(), m),
    })
}

// --- capability payload → view formatting (pure) ------------------------------

fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(|v| v.as_object())
}

fn as_array_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_object()).collect())
        .unwrap_or_default()
}

fn fmt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "unknown".to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "yes".to_string()
            } else {
                "no".to_string()
            }
        }
        Some(other) => match other.as_str() {
            Some(s) => s.to_string(),
            None => other.to_string(),
        },
    }
}

// --- access levels ------------------------------------------------------------

/// Contract order: read-only < supervised < full (mcp-v1 "Access levels").
const ACCESS_ORDER: [&str; 3] = ["read-only", "supervised", "full"];

fn access_rank(level: &str) -> Option<usize> {
    ACCESS_ORDER.iter().position(|l| *l == level)
}

/// Deterministic availability of a tool at an access level, derived from
/// the tool's declared `access` floor. Returns None when either side is
/// unparseable so callers render `unknown` instead of guessing.
fn tool_available_at(tool_access: Option<&Value>, level: Option<&Value>) -> Option<bool> {
    let tool_access = tool_access?.as_str()?;
    let level = level?.as_str()?;
    let tool_rank = access_rank(tool_access)?;
    let level_rank = access_rank(level)?;
    Some(level_rank >= tool_rank)
}

// --- capability payload rows ---------------------------------------------------

/// One row of the capability `tools[]` table.
#[derive(Clone)]
struct ToolRow {
    name: String,
    access: String,
    read_only: bool,
    status: String,
    backs_onto: String,
}

fn as_tools(value: Option<&Value>) -> Vec<ToolRow> {
    as_array_records(value)
        .into_iter()
        .map(|t| ToolRow {
            name: jstr(t.get("name")).unwrap_or_else(|| "?".to_string()),
            access: jstr(t.get("access")).unwrap_or_else(|| "unknown".to_string()),
            read_only: t.get("read_only") == Some(&json!(true)),
            status: jstr(t.get("status")).unwrap_or_else(|| "unknown".to_string()),
            backs_onto: jstr(t.get("backs_onto")).unwrap_or_else(|| "unknown".to_string()),
        })
        .filter(|t| t.name != "?")
        .collect()
}

fn tool_select_item(tool: &ToolRow) -> SelectItem<ToolRow> {
    let kind = if tool.read_only { "read" } else { "mutation" };
    let denied = if tool.status != "implemented" {
        Some(format!("status {}", tool.status))
    } else {
        None
    };
    let mut detail = format!(
        "{} · {} · {}\n{}",
        tool.access, kind, tool.status, tool.backs_onto
    );
    if let Some(d) = denied {
        detail.push('\n');
        detail.push_str(&d);
    }
    SelectItem {
        value: tool.clone(),
        label: tool.name.clone(),
        detail,
    }
}

/// Full detail lines for one tool: declared fields plus the per-level
/// availability matrix.
fn format_tool_lines(tool: &ToolRow, negotiated_level: Option<&Value>) -> Vec<String> {
    let mut lines = vec![
        format!("tool: {}", tool.name),
        format!("access floor: {}", tool.access),
        format!(
            "read-only annotation: {}",
            if tool.read_only { "yes" } else { "no" }
        ),
        format!("status: {}", tool.status),
        format!("backs onto: {}", tool.backs_onto),
        format!("negotiated access level: {}", fmt(negotiated_level)),
        String::new(),
        "availability by access level:".to_string(),
    ];
    for level in ACCESS_ORDER {
        let avail = tool_available_at(Some(&json!(tool.access)), Some(&json!(level)));
        let verdict = match avail {
            None => "unknown",
            Some(true) => "allowed",
            Some(false) => "capability_denied",
        };
        lines.push(format!("  {}: {}", level, verdict));
    }
    lines.push(String::new());
    lines.push("note: the MCP server itself is not screen-ified — this is the".to_string());
    lines.push("declared tool surface from `mcp capability`, diagnostics only.".to_string());
    lines
}

/// One row of the capability `plugins[]` availability report.
#[derive(Clone)]
struct PluginRow {
    plugin: String,
    contract: String,
    available: bool,
    resolved_via: Option<String>,
    error: Option<String>,
}

fn as_plugins(value: Option<&Value>) -> Vec<PluginRow> {
    as_array_records(value)
        .into_iter()
        .map(|p| PluginRow {
            plugin: jstr(p.get("plugin")).unwrap_or_else(|| "?".to_string()),
            contract: jstr(p.get("contract")).unwrap_or_else(|| "unknown".to_string()),
            available: p.get("available") == Some(&json!(true)),
            resolved_via: jstr(p.get("resolved_via")),
            error: jstr(p.get("error")),
        })
        .filter(|p| p.plugin != "?")
        .collect()
}

fn plugin_select_item(plugin: &PluginRow) -> SelectItem<PluginRow> {
    let label = format!(
        "{} — {}",
        plugin.plugin,
        if plugin.available {
            "available"
        } else {
            "unavailable"
        }
    );
    let detail = if plugin.available {
        format!(
            "contract: {}\nresolved via: {}",
            plugin.contract,
            plugin.resolved_via.as_deref().unwrap_or("unknown")
        )
    } else {
        format!(
            "contract: {}\nerror: {}",
            plugin.contract,
            plugin.error.as_deref().unwrap_or("unknown")
        )
    };
    SelectItem {
        value: plugin.clone(),
        label,
        detail,
    }
}

/// Detail lines for one plugin availability entry (honest error text).
fn format_plugin_lines(plugin: &PluginRow) -> Vec<String> {
    let mut lines = vec![
        format!("plugin: {}", plugin.plugin),
        format!("contract: {}", plugin.contract),
        format!("available: {}", if plugin.available { "yes" } else { "no" }),
    ];
    if plugin.available {
        lines.push(format!(
            "resolved via: {}",
            plugin.resolved_via.as_deref().unwrap_or("unknown")
        ));
    } else {
        lines.push(format!(
            "error: {}",
            plugin.error.as_deref().unwrap_or("unknown")
        ));
        lines.push(String::new());
        lines.push("an unavailable plugin makes its backing tools fail".to_string());
        lines.push("plugin_unavailable at call time — never a fabricated success.".to_string());
    }
    lines
}

// --- overview summary ------------------------------------------------------------

/// Compact overview lines for the root view and the non-TTY fallback.
fn format_overview_lines(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let surfaces = as_record(payload.get("surfaces"));
    let surface_text = ["read", "mutation", "events"]
        .iter()
        .map(|k| format!("{} {}", k, fmt(surfaces.and_then(|s| s.get(*k)))))
        .collect::<Vec<_>>()
        .join(" · ");
    lines.push(format!(
        "contract: {} ({})",
        fmt(payload.get("contract")),
        fmt(payload.get("contract_status"))
    ));
    lines.push(format!(
        "plugin: {} v{}",
        fmt(payload.get("plugin")),
        fmt(payload.get("version"))
    ));
    lines.push(format!("surfaces: {}", surface_text));

    let session = as_record(payload.get("session"));
    let resolution = as_record(payload.get("session_resolution"));
    let session_text = if session.and_then(|s| s.get("reachable")) == Some(&json!(true)) {
        match session
            .and_then(|s| s.get("session_name"))
            .and_then(|v| v.as_str())
        {
            Some(name) => format!("reachable (session {})", name),
            None => "reachable".to_string(),
        }
    } else {
        match session
            .and_then(|s| s.get("error"))
            .and_then(|v| v.as_str())
        {
            Some(err) => format!("unreachable — {}", err),
            None => "unreachable".to_string(),
        }
    };
    lines.push(format!("session: {}", session_text));
    lines.push(format!("socket: {}", fmt(payload.get("socket"))));
    let resolved_via = fmt(resolution.and_then(|r| r.get("resolved_via")));
    let session_flag = resolution
        .and_then(|r| r.get("session_name_flag"))
        .and_then(|v| v.as_str())
        .map(|s| format!(" (--session {})", s))
        .unwrap_or_default();
    lines.push(format!("resolved via: {}{}", resolved_via, session_flag));

    let access = as_record(payload.get("access_levels"));
    let levels: Vec<String> = access
        .and_then(|a| a.get("levels"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    lines.push(format!(
        "access levels: {} (default {})",
        if levels.is_empty() {
            "unknown".to_string()
        } else {
            levels.join(" < ")
        },
        fmt(access.and_then(|a| a.get("default")))
    ));
    lines.push(format!(
        "negotiated: {}",
        fmt(payload.get("negotiated_access_level"))
    ));

    let tools = as_tools(payload.get("tools"));
    let plugins = as_plugins(payload.get("plugins"));
    let unavailable: Vec<&PluginRow> = plugins.iter().filter(|p| !p.available).collect();
    let implemented = tools.iter().filter(|t| t.status == "implemented").count();
    lines.push(format!(
        "tools: {} declared ({} implemented)",
        tools.len(),
        implemented
    ));
    lines.push(format!(
        "plugins: {} available / {} unavailable",
        plugins.len() - unavailable.len(),
        unavailable.len()
    ));
    for p in unavailable {
        lines.push(format!(
            "  unavailable: {} — {}",
            p.plugin,
            p.error.as_deref().unwrap_or("unknown")
        ));
    }

    let remote = as_record(payload.get("remote"));
    let tracking = remote
        .and_then(|r| r.get("tracking"))
        .and_then(|v| v.as_str())
        .map(|s| format!(" ({})", s))
        .unwrap_or_default();
    lines.push(format!(
        "remote: {}{}",
        fmt(remote.and_then(|r| r.get("status"))),
        tracking
    ));
    lines.push(format!("state: {}", fmt(payload.get("state"))));
    lines.push(format!("config dir: {}", fmt(payload.get("config_dir"))));
    lines
}

/// Contract-reference lines: error model, upstream gaps, session
/// resolution rule, remote note.
fn format_reference_lines(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let resolution = as_record(payload.get("session_resolution"));
    if let Some(rule) = resolution
        .and_then(|r| r.get("rule"))
        .and_then(|v| v.as_str())
    {
        lines.push("session resolution:".to_string());
        lines.push(format!("  {}", rule));
    }

    let codes: Vec<String> = payload
        .get("error_codes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    lines.push(String::new());
    lines.push("error codes:".to_string());
    if codes.is_empty() {
        lines.push("  (none reported)".to_string());
    } else {
        for c in codes {
            lines.push(format!("  {}", c));
        }
    }

    let gaps = as_array_records(payload.get("upstream_gaps"));
    lines.push(String::new());
    lines.push("upstream gaps:".to_string());
    if gaps.is_empty() {
        lines.push("  (none reported)".to_string());
    }
    for gap in gaps {
        lines.push(format!(
            "  {} — {}",
            fmt(gap.get("id")),
            fmt(gap.get("summary"))
        ));
        lines.push(format!(
            "    v1: {} · tracking: {}",
            fmt(gap.get("v1")),
            fmt(gap.get("tracking"))
        ));
    }

    let remote = as_record(payload.get("remote"));
    if let Some(note) = remote.and_then(|r| r.get("note")).and_then(|v| v.as_str()) {
        lines.push(String::new());
        lines.push("remote:".to_string());
        lines.push(format!("  {}", note));
    }
    lines.push(String::new());
    lines.push("surface note:".to_string());
    lines.push("  diagnostics only — `serve` and tool invocation".to_string());
    lines.push("  stay on the stdio MCP path (ADR-0025/0033).".to_string());
    lines
}

// --- select list + detail views -------------------------------------------------

#[derive(Clone)]
struct SelectItem<T: Clone> {
    value: T,
    label: String,
    detail: String,
}

struct SelectList<T: Clone> {
    items: Vec<SelectItem<T>>,
    cursor: usize,
    scroll_top: usize,
    filter_active: bool,
    filter_draft: String,
    committed_filter: String,
    empty_text: String,
}

enum ListKey {
    Ignored,
    Select,
    Cancel,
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
        let pos = ((self.filtered_position() as isize) + delta).rem_euclid(n);
        self.cursor = f[pos as usize];
    }

    fn clamp_cursor(&mut self) {
        let f = self.filtered_indices();
        if f.is_empty() {
            self.cursor = 0;
            self.scroll_top = 0;
            return;
        }
        if !f.contains(&self.cursor) {
            self.cursor = f[0];
        }
        let pos = self.filtered_position();
        if pos >= f.len() {
            self.cursor = f[f.len() - 1];
        }
    }

    fn selected(&self) -> Option<&SelectItem<T>> {
        self.items.get(self.cursor)
    }

    fn handle_key(&mut self, ev: &KeyEvent) -> ListKey {
        if ev.kind != KeyEventKind::Press {
            return ListKey::Ignored;
        }
        if self.filter_active {
            match ev.code {
                KeyCode::Char(c) if !ev.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_draft.push(c);
                    self.cursor = 0;
                    self.clamp_cursor();
                    return ListKey::Ignored;
                }
                KeyCode::Backspace => {
                    self.filter_draft.pop();
                    self.clamp_cursor();
                    return ListKey::Ignored;
                }
                KeyCode::Enter => {
                    self.committed_filter = self.filter_draft.clone();
                    self.filter_active = false;
                    self.clamp_cursor();
                    return ListKey::Ignored;
                }
                KeyCode::Esc => {
                    self.filter_active = false;
                    self.filter_draft.clear();
                    self.clamp_cursor();
                    return ListKey::Ignored;
                }
                _ => return ListKey::Ignored,
            }
        }
        match ev.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_cursor(-1);
                ListKey::Ignored
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_cursor(1);
                ListKey::Ignored
            }
            KeyCode::PageUp => {
                self.move_cursor(-10);
                ListKey::Ignored
            }
            KeyCode::PageDown => {
                self.move_cursor(10);
                ListKey::Ignored
            }
            KeyCode::Enter => ListKey::Select,
            KeyCode::Char('q') | KeyCode::Esc => ListKey::Cancel,
            KeyCode::Char('/') => {
                self.filter_active = true;
                self.filter_draft = self.committed_filter.clone();
                ListKey::Ignored
            }
            _ => ListKey::Ignored,
        }
    }

    fn render(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        let filtered = self.filtered_indices();
        let mut lines: Vec<Line> = Vec::new();
        // Header: filter state.
        let filter_text = if self.filter_active {
            format!("/{}", self.filter_draft)
        } else if !self.committed_filter.is_empty() {
            format!("filter: {}", self.committed_filter)
        } else {
            String::new()
        };
        if !filter_text.is_empty() {
            lines.push(Line::from(Span::styled(
                clip(&filter_text, width),
                Style::default().add_modifier(Modifier::DIM),
            )));
        }
        let body_h = height.saturating_sub(lines.len() + 1).max(1);
        if filtered.is_empty() {
            lines.push(Line::from(Span::styled(
                clip(&self.empty_text, width),
                Style::default().add_modifier(Modifier::DIM),
            )));
        } else {
            // Keep cursor visible.
            let pos = self.filtered_position();
            if pos < self.scroll_top {
                self.scroll_top = pos;
            }
            if pos >= self.scroll_top + body_h {
                self.scroll_top = pos + 1 - body_h;
            }
            for &idx in filtered.iter().skip(self.scroll_top).take(body_h) {
                let item = &self.items[idx];
                let selected = idx == self.cursor;
                let marker = if selected { "▸ " } else { "  " };
                let style = if selected {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(
                    clip(&format!("{}{}", marker, item.label), width),
                    style,
                )));
                if !item.detail.is_empty() {
                    for dline in item.detail.lines() {
                        lines.push(Line::from(Span::styled(
                            clip(&format!("    {}", dline), width),
                            Style::default().add_modifier(Modifier::DIM),
                        )));
                    }
                }
            }
        }
        while lines.len() + 1 < height {
            lines.push(Line::from(""));
        }
        lines.push(Line::from(Span::styled(
            clip("↑/k ↓/j move · / filter · enter select · esc/q back", width),
            Style::default().add_modifier(Modifier::DIM),
        )));
        lines.truncate(height);
        lines
    }
}

/// Scrollable detail view (DetailView port).
struct DetailScreen {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

impl DetailScreen {
    fn new(title: &str, lines: Vec<String>) -> Self {
        DetailScreen {
            title: title.to_string(),
            lines,
            scroll: 0,
        }
    }

    fn handle_key(&mut self, ev: &KeyEvent) -> bool {
        if ev.kind != KeyEventKind::Press {
            return false;
        }
        match ev.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = self.scroll.saturating_sub(1);
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll += 1;
                true
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                true
            }
            KeyCode::PageDown => {
                self.scroll += 10;
                true
            }
            KeyCode::Esc | KeyCode::Char('q') => true, // handled by app as pop
            _ => false,
        }
    }

    fn render(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        render_scroll_body(
            &self.title,
            &self.lines,
            &mut self.scroll,
            width,
            height,
            "↑/k ↓/j scroll · esc/q back",
        )
    }
}

/// Shared scrollable-body renderer (ScrollableTextView port): title,
/// dim rule, wrapped source lines, position footer.
fn render_scroll_body(
    title: &str,
    source_lines: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    footer_hint: &str,
) -> Vec<Line<'static>> {
    let body_h = height
        .saturating_sub(if title.is_empty() { 1 } else { 3 })
        .max(1);
    let wrapped = wrap_all(source_lines, width.saturating_sub(2).max(1));
    let max_scroll = wrapped.len().saturating_sub(body_h);
    *scroll = (*scroll).min(max_scroll);
    let view: Vec<String> = wrapped.iter().skip(*scroll).take(body_h).cloned().collect();
    let mut lines: Vec<Line> = Vec::new();
    if !title.is_empty() {
        lines.push(Line::from(Span::styled(
            clip(title, width),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    for v in &view {
        lines.push(Line::from(clip(v, width)));
    }
    while lines.len() + 1 < height {
        lines.push(Line::from(""));
    }
    let pos = if wrapped.is_empty() {
        "0/0".to_string()
    } else {
        format!(
            "{}/{}",
            (*scroll).min(wrapped.len().saturating_sub(1)) + 1,
            wrapped.len()
        )
    };
    lines.push(Line::from(Span::styled(
        clip(&format!("{} · {}", pos, footer_hint), width),
        Style::default().add_modifier(Modifier::DIM),
    )));
    lines.truncate(height);
    lines
}

fn wrap_all(source_lines: &[String], width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for l in source_lines {
        for w in wrap_text(l, width) {
            out.push(w);
        }
    }
    out
}

// --- screens ---------------------------------------------------------------------

enum Phase {
    Loading,
    Ready,
    Error(String),
}

enum Screen {
    Overview {
        phase: Phase,
        payload: Option<Value>,
        error_text: String,
    },
    Tools(SelectList<ToolRow>, Value),
    Plugins(SelectList<PluginRow>),
    Detail(DetailScreen),
}

struct App {
    screens: Vec<Screen>,
    capability_rx: Option<mpsc::Receiver<Result<Value, String>>>,
    quit: bool,
}

impl App {
    fn new() -> Self {
        App {
            screens: vec![Screen::Overview {
                phase: Phase::Loading,
                payload: None,
                error_text: String::new(),
            }],
            capability_rx: None,
            quit: false,
        }
    }

    fn top(&self) -> &Screen {
        self.screens.last().expect("at least one screen")
    }

    fn top_mut(&mut self) -> &mut Screen {
        self.screens.last_mut().expect("at least one screen")
    }

    fn push(&mut self, screen: Screen) {
        self.screens.push(screen);
    }

    fn pop(&mut self) {
        if self.screens.len() > 1 {
            self.screens.pop();
        }
    }

    /// Kick a capability reload on a worker thread (read-only; the
    /// result is adopted only if still the latest request).
    fn start_capability_load(&mut self) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(cli::capability_payload)
                .map_err(|_| "capability load panicked".to_string());
            let _ = tx.send(result);
        });
        self.capability_rx = Some(rx);
        if let Screen::Overview { phase, .. } = self.top_mut() {
            *phase = Phase::Loading;
        }
    }

    fn poll_capability(&mut self) {
        let Some(rx) = &self.capability_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.capability_rx = None;
                if let Screen::Overview {
                    phase,
                    payload,
                    error_text,
                } = self.top_mut()
                {
                    match result {
                        Ok(doc) => {
                            *payload = Some(doc);
                            *phase = Phase::Ready;
                            *error_text = String::new();
                        }
                        Err(e) => {
                            *phase = Phase::Error(e);
                            *error_text = String::new();
                        }
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.capability_rx = None;
            }
        }
    }

    fn open_tools(&mut self) {
        let payload = match self.top() {
            Screen::Overview {
                payload: Some(p), ..
            } => p.clone(),
            _ => return,
        };
        let tools = as_tools(payload.get("tools"));
        let mut list = SelectList::new("no tools reported by capability");
        list.set_items(tools.iter().map(tool_select_item).collect());
        self.push(Screen::Tools(list, payload));
    }

    fn open_plugins(&mut self) {
        let payload = match self.top() {
            Screen::Overview {
                payload: Some(p), ..
            } => p.clone(),
            _ => return,
        };
        let plugins = as_plugins(payload.get("plugins"));
        let mut list = SelectList::new("no plugin availability reported");
        list.set_items(plugins.iter().map(plugin_select_item).collect());
        self.push(Screen::Plugins(list));
    }

    fn push_detail(&mut self, title: &str, lines: Vec<String>) {
        self.push(Screen::Detail(DetailScreen::new(title, lines)));
    }

    fn handle_key(&mut self, ev: &KeyEvent) {
        if ev.kind != KeyEventKind::Press {
            return;
        }
        match self.top_mut() {
            Screen::Overview {
                phase,
                payload,
                error_text,
            } => {
                if ev.modifiers.contains(KeyModifiers::CONTROL)
                    || ev.modifiers.contains(KeyModifiers::ALT)
                {
                    return;
                }
                match ev.code {
                    KeyCode::Char('t') if matches!(phase, Phase::Ready) => self.open_tools(),
                    KeyCode::Char('p') if matches!(phase, Phase::Ready) => self.open_plugins(),
                    KeyCode::Char('i') if matches!(phase, Phase::Ready) => {
                        if let Some(p) = payload {
                            let lines = format_reference_lines(p);
                            self.push_detail("contract reference", lines);
                        }
                    }
                    KeyCode::Char('j') if matches!(phase, Phase::Ready) => {
                        if let Some(p) = payload {
                            let text = serde_json::to_string_pretty(p).unwrap_or_default();
                            self.push_detail("capability (raw JSON)", vec![text]);
                        }
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') => self.start_capability_load(),
                    KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
                    _ => {
                        let _ = error_text;
                    }
                }
            }
            Screen::Tools(list, payload) => match list.handle_key(ev) {
                ListKey::Select => {
                    if let Some(item) = list.selected() {
                        let tool = item.value.clone();
                        let lines =
                            format_tool_lines(&tool, payload.get("negotiated_access_level"));
                        self.push_detail(&format!("tool {}", tool.name), lines);
                    }
                }
                ListKey::Cancel => self.pop(),
                _ => {}
            },
            Screen::Plugins(list) => match list.handle_key(ev) {
                ListKey::Select => {
                    if let Some(item) = list.selected() {
                        let plugin = item.value.clone();
                        let lines = format_plugin_lines(&plugin);
                        self.push_detail(&format!("plugin {}", plugin.plugin), lines);
                    }
                }
                ListKey::Cancel => self.pop(),
                _ => {}
            },
            Screen::Detail(detail) => {
                let was_cancel = matches!(ev.code, KeyCode::Esc | KeyCode::Char('q'))
                    && ev.kind == KeyEventKind::Press;
                detail.handle_key(ev);
                if was_cancel {
                    self.pop();
                }
            }
        }
    }

    fn render(&mut self, area: Rect) -> Vec<Line<'static>> {
        let width = area.width as usize;
        let height = area.height as usize;
        match self.top_mut() {
            Screen::Overview {
                phase,
                payload,
                error_text,
            } => {
                let mut lines: Vec<Line> = Vec::new();
                match phase {
                    Phase::Loading => {
                        lines.push(Line::from(Span::styled(
                            "loading mcp capability…",
                            Style::default().add_modifier(Modifier::DIM),
                        )));
                    }
                    Phase::Error(e) => {
                        lines.push(Line::from(Span::styled(
                            "failed to load capability document",
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        )));
                        for l in e.lines() {
                            lines.push(Line::from(Span::styled(
                                clip(l, width),
                                Style::default().fg(Color::Red),
                            )));
                        }
                        lines.push(Line::from(Span::styled(
                            "r — retry · q — close",
                            Style::default().add_modifier(Modifier::DIM),
                        )));
                    }
                    Phase::Ready => {
                        if let Some(p) = payload {
                            for l in format_overview_lines(p) {
                                lines.push(Line::from(clip(&sanitize_display(&l), width)));
                            }
                            lines.push(Line::from(""));
                            lines.push(Line::from(Span::styled(
                                "t — tools · p — plugins · i — reference · j — raw · r — refresh · ? — help",
                                Style::default().add_modifier(Modifier::DIM),
                            )));
                        }
                    }
                }
                let _ = error_text;
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                lines.truncate(height);
                lines
            }
            Screen::Tools(list, _) => list.render(width, height),
            Screen::Plugins(list) => list.render(width, height),
            Screen::Detail(detail) => detail.render(width, height),
        }
    }
}

// --- entry points -------------------------------------------------------------------

fn run_open() -> i32 {
    let target = resolve_pinned_target();
    let params = build_pane_open_params(&target);
    match open_mcp_pane(&params) {
        Ok(result) => {
            println!(
                "{}",
                json!({"ok": true, "plugin": PLUGIN_ID, "pane": result})
            );
            0
        }
        Err((kind, message)) => {
            eprintln!(
                "{}",
                json!({"ok": false, "error": {"kind": kind, "message": message}})
            );
            1
        }
    }
}

/// Plain-text fallback for non-TTY stdin (pipes/CI): honest, read-only.
fn render_plain_summary() -> i32 {
    match std::panic::catch_unwind(cli::capability_payload) {
        Ok(payload) => {
            for line in format_overview_lines(&payload) {
                println!("{}", line);
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; diagnostics only — the MCP server itself is not screen-ified"
            );
            0
        }
        Err(_) => {
            eprintln!("mcp tui: capability load failed");
            1
        }
    }
}

fn tui_main(_args: &[String]) -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_summary();
    }

    let mut app = App::new();
    app.start_capability_load();

    let title = format!(
        "MCP diagnostics v{} — {}",
        PLUGIN_VERSION,
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("mcp tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("mcp tui: {}", e);
            return 1;
        }
    };
    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|f| {
                let lines = app.render(f.area());
                let text = lines
                    .iter()
                    .map(|l| {
                        l.spans
                            .iter()
                            .map(|s| s.content.as_ref())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                f.render_widget(Paragraph::new(text), f.area());
            })?;
            app.poll_capability();
            if app.quit {
                break;
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => app.handle_key(&key),
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    crossterm::terminal::disable_raw_mode().ok();
    let _ = writeln!(io::stdout(), "{}", title);
    let _ = writeln!(io::stdout(), "mcp diagnostics tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("mcp tui: {}", e);
            1
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let command = args.first().map(|s| s.as_str()).unwrap_or("main");
    match command {
        "open" => run_open(),
        "main" => tui_main(args),
        "help" | "--help" | "-h" => {
            println!(
                "usage: mcp tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the diagnostics TUI\n  main — interactive pane entrypoint (default); diagnostics only, read-only"
            );
            0
        }
        other => {
            eprintln!("unknown tui command: {}", other);
            2
        }
    }
}
