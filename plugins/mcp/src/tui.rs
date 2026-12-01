//! rebuildup.mcp diagnostics TUI — `herdr-plugins.tui/v1` entry contract
//! (ADR-0031/0033) + `herdr-plugins.tui-surfaces/v1` panel IA
//! (ADR-0038, program #392; native Rust port for #332, panel rewrite #409).
//!
//! Two entry modes, both argv-only (no shell):
//!
//!   `mcp tui open`  `open` action helper: pins the origin context and
//!                   calls `plugin.pane.open` (placement "tab"), then
//!                   exits promptly.
//!   `mcp tui main`  pane entrypoint (`[[panes]] id="main"`): the
//!                   read-only diagnostics browser.
//!
//! Surface IA (tui-surfaces/v1 §3): the main screen is a `primary`
//! discovery list (tools + plugin availability, unified and filterable)
//! beside a docked `context` inspector panel for the selection — a
//! right-edge `sheet` below `CONTEXT_BREAKPOINT_COLS`. Item detail,
//! overview, contract reference and the raw capability JSON are
//! `expanded` full-body views; help is an `overlay` modal. Pointer
//! support is click+wheel; every pointer op has a keyboard equivalent.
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

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Terminal;
use serde_json::{json, Map, Value};

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::safety::{bound_text, sanitize_display};
use hoxay_tui::shell;
use hoxay_tui::text::wrap_text;

use crate::cli;
use crate::model::PLUGIN_ID;

const PLUGIN_VERSION: &str = "0.7.0";

/// Declared narrow-width breakpoint and context panel width
/// (tui-surfaces/v1 §6, recorded in the coverage ledger).
const CONTEXT_BREAKPOINT_COLS: u16 = 92;
const CONTEXT_COLS: u16 = 40;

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

// --- list items (primary panel) -------------------------------------------------

/// Kind tag for the unified discovery list.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemKind {
    Tool,
    Plugin,
}

impl ItemKind {
    fn label(self) -> &'static str {
        match self {
            ItemKind::Tool => "tool",
            ItemKind::Plugin => "plugin",
        }
    }
}

/// One selectable row of the `primary` list: a declared MCP tool or a
/// plugin-availability entry. Carries everything the `context` inspector
/// and the `expanded` detail need, pre-rendered as bounded lines.
struct Item {
    kind: ItemKind,
    /// Searchable/displayed name (tool name or plugin id).
    name: String,
    /// Right-aligned status tag (implemented / available / unavailable…).
    status: String,
    /// Compact `context` panel lines for this item.
    context_lines: Vec<String>,
    /// `expanded` view title.
    detail_title: String,
    /// `expanded` view body lines.
    detail_lines: Vec<String>,
}

/// One row of the capability `tools[]` table.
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

fn tool_item(tool: &ToolRow, negotiated: Option<&Value>) -> Item {
    let kind_label = if tool.read_only { "read" } else { "mutation" };
    let mut context = vec![
        format!("kind:      {}", kind_label),
        format!("access:    {}", tool.access),
        format!("status:    {}", tool.status),
        format!("backs onto {}", tool.backs_onto),
        format!("negotiated {}", fmt(negotiated)),
    ];
    if tool.status != "implemented" {
        context.push(format!("note:      status {}", tool.status));
    }
    Item {
        kind: ItemKind::Tool,
        name: tool.name.clone(),
        status: tool.status.clone(),
        context_lines: context,
        detail_title: format!("tool {}", tool.name),
        detail_lines: format_tool_lines(tool, negotiated),
    }
}

fn plugin_item(plugin: &PluginRow) -> Item {
    let status = if plugin.available {
        "available".to_string()
    } else {
        "unavailable".to_string()
    };
    let mut context = vec![
        format!("contract: {}", plugin.contract),
        format!(
            "resolved: {}",
            if plugin.available {
                plugin.resolved_via.as_deref().unwrap_or("unknown").to_string()
            } else {
                plugin.error.as_deref().unwrap_or("unknown").to_string()
            }
        ),
    ];
    if !plugin.available {
        context.push("note: backing tools fail plugin_unavailable".to_string());
    }
    Item {
        kind: ItemKind::Plugin,
        name: plugin.plugin.clone(),
        status,
        context_lines: context,
        detail_title: format!("plugin {}", plugin.plugin),
        detail_lines: format_plugin_lines(plugin),
    }
}

/// Build the unified `primary` list: declared tools first, then plugin
/// availability entries.
fn build_items(payload: &Value) -> Vec<Item> {
    let negotiated = payload.get("negotiated_access_level");
    let mut items: Vec<Item> = as_tools(payload.get("tools"))
        .iter()
        .map(|t| tool_item(t, negotiated))
        .collect();
    items.extend(as_plugins(payload.get("plugins")).iter().map(plugin_item));
    items
}

// --- overview summary ------------------------------------------------------------

/// Compact overview lines for the context fallback and the `expanded`
/// overview view and the non-TTY fallback.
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

// --- screens / app -----------------------------------------------------------------

/// Load phase of the capability document (read-only; polled on a
/// worker thread like the legacy implementation).
enum Phase {
    Loading,
    Ready,
    Error(String),
}

enum Screen {
    /// Panel layout: `primary` list + `context` inspector (docked or
    /// sheet).
    Main,
    /// `expanded` full-body view: item detail, overview, contract
    /// reference, or raw capability JSON.
    Expanded { title: String, lines: Vec<String> },
    /// `overlay` modal: generated keymap help.
    Help,
}

/// Panel focus within the `Main` screen (tui-surfaces/v1 §4).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    /// The `primary` discovery list owns keys and selection.
    List,
    /// The `context` inspector owns scroll keys.
    Context,
}

/// Geometry of the panels drawn in the last frame, for mouse
/// hit-testing (tui-surfaces/v1 §5). Inner rects exclude the 1-cell
/// border of each panel block.
#[derive(Clone, Copy)]
struct PanelRects {
    /// Inner content rect of the `primary` list panel.
    primary_inner: Rect,
    /// Inner content rect of the `context` panel when visible
    /// (docked, or open as a narrow-width sheet).
    context_inner: Option<Rect>,
    /// Whether the context panel is currently docked (wide layout).
    context_docked: bool,
}

/// List kind filter cycled by `f` (tui-surfaces/v1 §4 scope cycling,
/// same idea as the inbox scope key).
#[derive(Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    All,
    Tools,
    Plugins,
}

struct App {
    target: PinnedTarget,
    screen: Screen,
    phase: Phase,
    /// Loaded capability document (kept for expanded overview/reference/raw).
    payload: Option<Value>,
    /// Unified primary list built from the payload.
    items: Vec<Item>,
    cursor: usize,
    scroll_top: usize,
    /// `/` filter draft mode.
    filter_mode: bool,
    filter_draft: String,
    /// Committed `/` query.
    query: String,
    kind_filter: KindFilter,
    /// Which panel owns keyboard focus on `Screen::Main`.
    focus: Focus,
    /// Scroll offset of the `context` panel content.
    context_scroll: usize,
    /// Narrow-width mode: whether the context `sheet` is open.
    context_sheet: bool,
    /// Panel geometry of the last rendered frame (mouse hit-testing).
    panels: Option<PanelRects>,
    /// Scroll offset for `expanded` views.
    expanded_scroll: usize,
    /// Async capability reload channel.
    capability_rx: Option<mpsc::Receiver<Result<Value, String>>>,
    quit: bool,
}

impl App {
    fn new(target: PinnedTarget) -> Self {
        let mut app = App {
            target,
            screen: Screen::Main,
            phase: Phase::Loading,
            payload: None,
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_mode: false,
            filter_draft: String::new(),
            query: String::new(),
            kind_filter: KindFilter::All,
            focus: Focus::List,
            context_scroll: 0,
            context_sheet: false,
            panels: None,
            expanded_scroll: 0,
            capability_rx: None,
            quit: false,
        };
        app.start_capability_load();
        app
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
        self.phase = Phase::Loading;
    }

    fn poll_capability(&mut self) {
        let Some(rx) = &self.capability_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(result) => {
                self.capability_rx = None;
                match result {
                    Ok(doc) => {
                        self.items = build_items(&doc);
                        self.payload = Some(doc);
                        self.phase = Phase::Ready;
                        self.cursor = 0;
                        self.scroll_top = 0;
                        self.clamp_cursor();
                    }
                    Err(e) => {
                        self.phase = Phase::Error(e);
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.capability_rx = None;
            }
        }
    }

    /// Indices of items matching the committed query + kind filter.
    fn filtered(&self) -> Vec<usize> {
        let q = self.query.trim().to_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| match self.kind_filter {
                KindFilter::All => true,
                KindFilter::Tools => it.kind == ItemKind::Tool,
                KindFilter::Plugins => it.kind == ItemKind::Plugin,
            })
            .filter(|(_, it)| {
                if q.is_empty() {
                    return true;
                }
                let hay = format!("{} {}", it.name.to_lowercase(), it.status.to_lowercase());
                q.split_whitespace().all(|t| hay.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn current(&self) -> Option<&Item> {
        self.filtered()
            .get(self.cursor.min(self.filtered().len().saturating_sub(1)))
            .and_then(|&i| self.items.get(i))
    }

    fn clamp_cursor(&mut self) {
        let n = self.filtered().len();
        if n == 0 {
            self.cursor = 0;
            self.scroll_top = 0;
            return;
        }
        if self.cursor >= n {
            self.cursor = n - 1;
        }
        if self.cursor < self.scroll_top {
            self.scroll_top = self.cursor;
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        let n = self.filtered().len();
        if n == 0 {
            return;
        }
        let next = (self.cursor as isize + delta).rem_euclid(n as isize);
        self.cursor = next as usize;
        self.clamp_cursor();
    }

    /// `context` panel lines: the selected item's inspector card, or a
    /// compact overview when the list is empty/unselected.
    fn context_lines(&self) -> Vec<String> {
        if let Some(item) = self.current() {
            let mut lines = vec![
                format!("{}: {}", item.kind.label(), item.name),
                format!("status: {}", item.status),
                String::new(),
            ];
            lines.extend(item.context_lines.iter().cloned());
            lines.push(String::new());
            lines.push("enter — expanded detail".to_string());
            return lines;
        }
        match &self.payload {
            Some(p) if matches!(self.phase, Phase::Ready) => {
                let mut lines = vec!["overview".to_string(), String::new()];
                lines.extend(format_overview_lines(p));
                lines.push(String::new());
                lines.push("o — expanded overview · i — reference · v — raw".to_string());
                lines
            }
            _ => vec!["no selection".to_string()],
        }
    }

    fn toggle_focus(&mut self) {
        // Narrow layouts have no docked context: Tab opens/closes the
        // sheet instead of moving focus (tui-surfaces/v1 §6).
        if self.panels.map(|p| !p.context_docked).unwrap_or(true) {
            self.context_sheet = !self.context_sheet;
            self.focus = if self.context_sheet {
                Focus::Context
            } else {
                Focus::List
            };
            return;
        }
        self.focus = match self.focus {
            Focus::List => Focus::Context,
            Focus::Context => Focus::List,
        };
    }

    fn push_expanded(&mut self, title: &str, lines: Vec<String>) {
        self.screen = Screen::Expanded {
            title: title.to_string(),
            lines,
        };
        self.expanded_scroll = 0;
    }

    fn open_item_detail(&mut self) {
        let Some((title, lines)) = self
            .current()
            .map(|i| (i.detail_title.clone(), i.detail_lines.clone()))
        else {
            return;
        };
        self.push_expanded(&title, lines);
    }

    // --- key handling ----------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != KeyEventKind::Press {
            return true;
        }
        if matches!(self.screen, Screen::Main) {
            return self.handle_main_key(key);
        }
        if matches!(self.screen, Screen::Expanded { .. }) {
            return self.handle_expanded_key(key);
        }
        // Screen::Help is modal: esc/q/?/h closes it; other keys are
        // swallowed so they cannot leak into the surface.
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Char('h') => {
                self.screen = Screen::Main;
            }
            _ => {}
        }
        true
    }

    fn handle_expanded_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.expanded_scroll = self.expanded_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.expanded_scroll += 1;
            }
            KeyCode::PageUp => {
                self.expanded_scroll = self.expanded_scroll.saturating_sub(10);
            }
            KeyCode::PageDown => {
                self.expanded_scroll += 10;
            }
            KeyCode::Home => {
                self.expanded_scroll = 0;
            }
            KeyCode::End => {
                self.expanded_scroll = usize::MAX;
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.screen = Screen::Main;
                self.expanded_scroll = 0;
            }
            _ => {}
        }
        true
    }

    fn handle_main_key(&mut self, key: KeyEvent) -> bool {
        // Filter draft mode.
        if self.filter_mode {
            match key.code {
                KeyCode::Esc => {
                    self.filter_mode = false;
                    self.filter_draft.clear();
                }
                KeyCode::Enter => {
                    self.query = self.filter_draft.clone();
                    self.filter_mode = false;
                    self.cursor = 0;
                    self.scroll_top = 0;
                    self.clamp_cursor();
                }
                KeyCode::Backspace => {
                    self.filter_draft.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_draft.push(c);
                }
                _ => {}
            }
            return true;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        // Panel focus cycling (tui-surfaces/v1 §4).
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_focus();
                return true;
            }
            _ => {}
        }
        // Context panel owns scroll keys while focused (§4).
        if self.focus == Focus::Context {
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.context_scroll = self.context_scroll.saturating_sub(1);
                    return true;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.context_scroll += 1;
                    return true;
                }
                KeyCode::PageUp => {
                    self.context_scroll = self.context_scroll.saturating_sub(10);
                    return true;
                }
                KeyCode::PageDown => {
                    self.context_scroll += 10;
                    return true;
                }
                KeyCode::Home => {
                    self.context_scroll = 0;
                    return true;
                }
                KeyCode::End => {
                    self.context_scroll = usize::MAX;
                    return true;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::PageUp => {
                for _ in 0..10 {
                    self.move_cursor(-1);
                }
            }
            KeyCode::PageDown => {
                for _ in 0..10 {
                    self.move_cursor(1);
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => {
                self.cursor = self.filtered().len().saturating_sub(1);
            }
            KeyCode::Char('/') => {
                self.filter_mode = true;
                self.filter_draft = self.query.clone();
            }
            KeyCode::Char('f') => {
                self.kind_filter = match self.kind_filter {
                    KindFilter::All => KindFilter::Tools,
                    KindFilter::Tools => KindFilter::Plugins,
                    KindFilter::Plugins => KindFilter::All,
                };
                self.cursor = 0;
                self.scroll_top = 0;
                self.clamp_cursor();
            }
            KeyCode::Char('r') | KeyCode::Char('R') => self.start_capability_load(),
            KeyCode::Enter => {
                if matches!(self.phase, Phase::Ready) {
                    self.open_item_detail();
                }
            }
            KeyCode::Char('o') if matches!(self.phase, Phase::Ready) => {
                if let Some(p) = &self.payload {
                    let lines = format_overview_lines(p);
                    self.push_expanded("overview", lines);
                }
            }
            KeyCode::Char('i') if matches!(self.phase, Phase::Ready) => {
                if let Some(p) = &self.payload {
                    let lines = format_reference_lines(p);
                    self.push_expanded("contract reference", lines);
                }
            }
            KeyCode::Char('v') if matches!(self.phase, Phase::Ready) => {
                if let Some(p) = &self.payload {
                    let text = serde_json::to_string_pretty(p).unwrap_or_default();
                    self.push_expanded("capability (raw JSON)", vec![text]);
                }
            }
            KeyCode::Char('?') | KeyCode::Char('h') => self.screen = Screen::Help,
            // Esc steps back one level (sheet → list focus → quit);
            // q quits from the top level (tui-surfaces/v1 §4).
            KeyCode::Esc => {
                if self.context_sheet {
                    self.context_sheet = false;
                    self.focus = Focus::List;
                } else if self.focus == Focus::Context {
                    self.focus = Focus::List;
                } else {
                    return false;
                }
            }
            KeyCode::Char('q') => return false,
            _ => {}
        }
        true
    }

    /// Mouse handling: click selects/focuses, wheel scrolls the focused
    /// panel. Every operation has a keyboard equivalent; hit targets come
    /// from the last rendered frame so they always match the screen.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        // Pointer ops apply to the panel surface only — expanded views
        // and the help overlay are modal and ignore the mouse.
        if !matches!(self.screen, Screen::Main) {
            return;
        }
        let Some(p) = self.panels else { return };
        let (col, row) = (mouse.column, mouse.row);
        let inside = |r: Rect| {
            col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
        };
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll_focused(1),
            MouseEventKind::ScrollUp => self.scroll_focused(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                if inside(p.primary_inner) {
                    let offset = (row - p.primary_inner.y) as usize;
                    let visible = (p.primary_inner.height as usize)
                        .saturating_sub(1)
                        .max(1);
                    if offset < visible {
                        let idx = self.scroll_top + offset;
                        if idx < self.filtered().len() {
                            self.cursor = idx;
                            self.focus = Focus::List;
                            self.clamp_cursor();
                        }
                    }
                } else if p.context_inner.map(inside).unwrap_or(false) {
                    self.focus = Focus::Context;
                }
            }
            _ => {}
        }
    }

    fn scroll_focused(&mut self, delta: isize) {
        if self.focus == Focus::Context {
            if delta < 0 {
                self.context_scroll = self
                    .context_scroll
                    .saturating_sub(delta.unsigned_abs());
            } else {
                self.context_scroll += delta as usize;
            }
            return;
        }
        let n = self.filtered().len();
        if n == 0 {
            return;
        }
        let next = (self.cursor as isize + delta).clamp(0, n as isize - 1);
        self.cursor = next as usize;
        self.clamp_cursor();
    }
}

// --- rendering -------------------------------------------------------------------------

fn render(app: &mut App, frame: &mut ratatui::Frame) {
    let area = frame.area();
    let [header, body, status] = shell::bands(area, 1, 1);

    // Header — surface title + pinned target + counts + focus tag.
    // Target fields are env/context-derived: sanitized.
    let target_label = sanitize_display(&format_target_label(&app.target));
    let counts = match app.phase {
        Phase::Ready => format!("{}/{}", app.filtered().len(), app.items.len()),
        _ => String::new(),
    };
    let query = sanitize_display(&app.query);
    let query_part = if query.is_empty() {
        String::new()
    } else {
        format!(" · /{}", query)
    };
    let kind_tag = match app.kind_filter {
        KindFilter::All => "",
        KindFilter::Tools => " · tools",
        KindFilter::Plugins => " · plugins",
    };
    let focus_tag = match app.screen {
        Screen::Main if app.focus == Focus::Context || app.context_sheet => " · ctx",
        _ => "",
    };
    let header_text = format!(
        " MCP diagnostics v{} — {}{} {}{}{}",
        PLUGIN_VERSION, target_label, query_part, counts, kind_tag, focus_tag
    );
    frame.render_widget(
        Paragraph::new(header_text).style(Style::default().add_modifier(Modifier::BOLD)),
        header,
    );

    // Body: expanded views take the whole region; the main screen
    // renders primary+context and floats the help overlay on top
    // (tui-surfaces/v1 §2–§3 — overlays never replace the body).
    if matches!(app.screen, Screen::Expanded { .. }) {
        render_expanded(app, frame, body);
    } else {
        render_panels(app, frame, body);
        if matches!(app.screen, Screen::Help) {
            render_help_overlay(frame, body);
        }
    }

    // Status band — filter draft, load state, key hints.
    let hint = if app.filter_mode {
        format!(
            " filter: /{}█ — enter apply · esc cancel",
            sanitize_display(&app.filter_draft)
        )
    } else {
        let state = match &app.phase {
            Phase::Loading => "loading capability…",
            Phase::Ready => "",
            Phase::Error(_) => "capability load failed — r retry",
        };
        format!(
            " {} · enter detail · o/i/v views · ? help · q quit",
            sanitize_display(state)
        )
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().add_modifier(Modifier::DIM)),
        status,
    );
}

/// `expanded` view (tui-surfaces/v1 §3): a full-body reference screen
/// with an origin breadcrumb and an explicit way back.
fn render_expanded(app: &mut App, frame: &mut ratatui::Frame, body: Rect) {
    let Screen::Expanded { title, lines } = &app.screen else {
        return;
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" expanded — {} ", sanitize_display(title)));
    let inner = block.inner(body);
    frame.render_widget(block, body);
    let visible = inner.height as usize;

    let mut text = vec![
        Line::from(format!("◂ {}", sanitize_display(title)))
            .style(Style::default().add_modifier(Modifier::DIM)),
        Line::from(""),
    ];
    for l in lines {
        // Payload-derived lines: bound + sanitize (bounded output).
        for wrapped in wrap_text(&bound_text(&sanitize_display(l), 500), inner.width as usize) {
            text.push(Line::from(wrapped));
        }
    }
    text.push(Line::from(""));
    text.push(Line::from(Span::styled(
        "esc/q/enter — back · j/k scroll",
        Style::default().add_modifier(Modifier::DIM),
    )));
    let max_scroll = text.len().saturating_sub(visible);
    if app.expanded_scroll > max_scroll {
        app.expanded_scroll = max_scroll;
    }
    frame.render_widget(
        Paragraph::new(text)
            .scroll((app.expanded_scroll as u16, 0))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

/// Body region: `primary` discovery list plus `context` inspector —
/// docked when wide, an on-demand sheet when narrow (tui-surfaces/v1
/// §3/§6). Records panel geometry for mouse hit-testing.
fn render_panels(app: &mut App, frame: &mut ratatui::Frame, body: Rect) {
    let layout = shell::context_layout(body, CONTEXT_BREAKPOINT_COLS, CONTEXT_COLS);
    let mut panels = PanelRects {
        primary_inner: body,
        context_inner: None,
        context_docked: false,
    };
    match layout {
        shell::PanelLayout::Docked { primary, context } => {
            panels.context_docked = true;
            panels.primary_inner = render_primary(app, frame, primary);
            panels.context_inner = Some(render_context(app, frame, context));
        }
        shell::PanelLayout::Narrow { primary } => {
            panels.primary_inner = render_primary(app, frame, primary);
            if app.context_sheet {
                match shell::sheet_rect(body, CONTEXT_COLS) {
                    Some(sheet) => {
                        frame.render_widget(Clear, sheet);
                        panels.context_inner = Some(render_context(app, frame, sheet));
                    }
                    None => {
                        // Too small for a sheet — close it honestly.
                        app.context_sheet = false;
                        app.focus = Focus::List;
                    }
                }
            }
        }
    }
    // Reset scroll state that outlived its panel.
    if app.focus == Focus::Context && panels.context_inner.is_none() {
        app.focus = Focus::List;
        app.context_sheet = false;
    }
    app.panels = Some(panels);
}

/// `primary` panel: bordered block whose border style marks focus.
/// Returns the inner content rect (for mouse hit-testing).
fn render_primary(app: &mut App, frame: &mut ratatui::Frame, area: Rect) -> Rect {
    let focused = app.focus == Focus::List && !app.context_sheet;
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    let n = app.filtered().len();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(format!(" items — {} ", n));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    render_list_body(app, frame, inner);
    inner
}

/// `context` panel: bordered block showing the selected item's inspector
/// card (or the overview summary when the list is empty). Scrollable via
/// `app.context_scroll`. Returns the inner content rect.
fn render_context(app: &mut App, frame: &mut ratatui::Frame, area: Rect) -> Rect {
    let focused = app.focus == Focus::Context;
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    let title_label = app
        .current()
        .map(|i| sanitize_display(&i.name))
        .unwrap_or_else(|| "overview".to_string());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(format!(" context — {} ", title_label));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = app.context_lines();
    // Reserve the last inner row for the scroll-position hint whenever
    // the panel could scroll.
    let visible = (inner.height as usize).saturating_sub(1).max(1);
    let max_scroll = lines.len().saturating_sub(visible);
    if app.context_scroll > max_scroll {
        app.context_scroll = max_scroll;
    }
    let body: Vec<Line> = lines
        .iter()
        .map(|l| Line::from(sanitize_display(l)))
        .collect();
    let para_area = if max_scroll > 0 && inner.height > 1 {
        Rect {
            height: inner.height - 1,
            ..inner
        }
    } else {
        inner
    };
    frame.render_widget(
        Paragraph::new(body).scroll((app.context_scroll as u16, 0)),
        para_area,
    );
    if max_scroll > 0 {
        let hint = format!(" {}/{} ", app.context_scroll + 1, max_scroll + 1);
        frame.render_widget(
            Paragraph::new(hint).style(Style::default().add_modifier(Modifier::DIM)),
            Rect {
                x: inner.x,
                y: inner.y + inner.height.saturating_sub(1),
                width: inner.width,
                height: 1,
            },
        );
    }
    inner
}

/// List body inside the `primary` panel's inner rect.
fn render_list_body(app: &mut App, frame: &mut ratatui::Frame, area: Rect) {
    match &app.phase {
        Phase::Loading => {
            frame.render_widget(Paragraph::new("  loading capability…"), area);
        }
        Phase::Error(e) => {
            let text = vec![
                Line::from(Span::styled(
                    "  error: ",
                    Style::default()
                        .add_modifier(Modifier::BOLD)
                        .fg(Color::Red),
                )),
                Line::from(format!("  {}", sanitize_display(e))),
                Line::from("  r — retry · q — quit"),
            ];
            frame.render_widget(Paragraph::new(text), area);
        }
        Phase::Ready => {
            let list = app.filtered();
            if list.is_empty() {
                let msg = if app.items.is_empty() {
                    "  no tools or plugins reported by capability"
                } else {
                    "  no items match the current filter"
                };
                frame.render_widget(
                    Paragraph::new(vec![
                        Line::from(Span::styled(
                            "  (empty)",
                            Style::default().add_modifier(Modifier::DIM),
                        )),
                        Line::from(msg),
                    ]),
                    area,
                );
                return;
            }
            // Scroll window: reserve 1 line for the position indicator.
            let visible = (area.height as usize).saturating_sub(1).max(1);
            let n = list.len();
            if app.cursor >= n {
                app.cursor = n - 1;
            }
            if app.cursor < app.scroll_top {
                app.scroll_top = app.cursor;
            }
            if app.cursor >= app.scroll_top + visible {
                app.scroll_top = app.cursor + 1 - visible;
            }
            app.scroll_top = app.scroll_top.min(n.saturating_sub(visible));
            let mut lines: Vec<Line> = Vec::new();
            for i in 0..visible.min(n.saturating_sub(app.scroll_top)) {
                let idx = list[app.scroll_top + i];
                let item = &app.items[idx];
                let is_sel = app.scroll_top + i == app.cursor;
                let prefix = if is_sel { "❯ " } else { "  " };
                let sel_style = if is_sel {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let kind = item.kind.label();
                let name = sanitize_display(&item.name);
                let status = sanitize_display(&item.status);
                let status_w = status.chars().count();
                let used = prefix.chars().count() + kind.len() + 2 + name.chars().count() + 2;
                let mut spans = vec![
                    Span::styled(prefix, sel_style),
                    Span::styled(
                        format!("{} ", kind),
                        Style::default().add_modifier(Modifier::DIM),
                    ),
                    Span::styled(name, sel_style),
                ];
                let w = area.width as usize;
                if used + status_w < w {
                    let pad = w.saturating_sub(used + status_w);
                    spans.push(Span::raw(" ".repeat(pad)));
                    spans.push(Span::styled(
                        status,
                        Style::default().add_modifier(Modifier::DIM),
                    ));
                }
                lines.push(Line::from(spans));
            }
            if n > visible {
                lines.push(Line::from(Span::styled(
                    format!("  {}/{}", app.cursor + 1, n),
                    Style::default().add_modifier(Modifier::DIM),
                )));
            }
            frame.render_widget(Paragraph::new(lines), area);
        }
    }
}

// --- modal overlays (tui-surfaces/v1 §3 `overlay` kind) ------------------------------

/// Centered modal shell: clears the target rect and draws a bordered
/// block. Returns the inner content rect for the caller's lines.
fn overlay_shell(
    frame: &mut ratatui::Frame,
    body: Rect,
    width: u16,
    height: u16,
    title: &str,
) -> Rect {
    let rect = shell::overlay_rect(body, width, height);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(sanitize_display(title));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    inner
}

/// Help overlay: generated keymap table (tui-surfaces/v1 §7 — required
/// info is wrapped, never clipped).
fn render_help_overlay(frame: &mut ratatui::Frame, body: Rect) {
    const KEYMAP: &[(&str, &str)] = &[
        ("tab", "focus list ↔ context (narrow: open/close context sheet)"),
        ("↑/k/↓/j", "move selection (context panel: scroll)"),
        ("pgup/pgdn", "page"),
        ("home/end", "first / last"),
        ("/", "filter (text search)"),
        ("f", "cycle kind: all → tools → plugins"),
        ("r", "reload capability (read-only)"),
        ("enter", "item detail (expanded)"),
        ("o", "overview (expanded)"),
        ("i", "contract reference (expanded)"),
        ("v", "raw capability JSON (expanded)"),
        ("?", "help"),
        ("esc", "back / close sheet / unfocus (top level: quit)"),
        ("q", "quit"),
        ("mouse", "click selects/focuses · wheel scrolls focused panel"),
    ];
    let mut text = vec![
        Line::from(Span::styled(
            "MCP diagnostics keymap",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
    ];
    for (keys, desc) in KEYMAP {
        text.push(Line::from(format!("  {:<16} {}", keys, desc)));
    }
    text.push(Line::from(""));
    for wrapped in wrap_text(
        "Diagnostics only — the MCP server itself is not screen-ified; this surface reads the plugin's own capability document.",
        74,
    ) {
        text.push(Line::from(wrapped));
    }
    let height = (text.len() as u16 + 2).clamp(8, body.height);
    let inner = overlay_shell(frame, body, 78, height, "mcp — help");
    frame.render_widget(Paragraph::new(text), inner);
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

    let mut app = App::new(target);

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("mcp tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture
    );

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(
                io::stdout(),
                crossterm::terminal::LeaveAlternateScreen,
                crossterm::event::DisableMouseCapture
            );
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("mcp tui: {}", e);
            return 1;
        }
    };
    // NOTE: no terminal.clear() — ratatui-core's clear() queries the
    // cursor position (ESC[6n) and blocks ~2s on terminals that never
    // answer DSR. EnterAlternateScreen already gives a blank screen.

    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| render(&mut app, frame))?;
            app.poll_capability();
            if app.quit {
                break;
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) if app.handle_key(key) => {}
                    Event::Key(_) => break,
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture
    )
    .ok();
    crossterm::terminal::disable_raw_mode().ok();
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
