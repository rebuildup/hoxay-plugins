//! rebuildup.mcp diagnostics TUI — `herdr-plugins.tui/v1` entry contract
//! (ADR-0031/0033) + `herdr-plugins.tui-surfaces/v2` console IA
//! (ADR-0039, program #392; native Rust port for #332, v2 rewrite #446).
//!
//! Two entry modes, both argv-only (no shell):
//!
//!   `mcp tui open`  `open` action helper: pins the origin context and
//!                   calls `plugin.pane.open` (placement "tab"), then
//!                   exits promptly.
//!   `mcp tui main`  pane entrypoint (`[[panes]] id="main"`): the
//!                   read-only diagnostics browser.
//!
//! Surface IA (tui-surfaces/v2 §3): a sectioned operations console —
//! action chips mirroring the hoxay GUI `McpSurface` header (Refresh)
//! plus document views, a selected-item summary row, and scrollable
//! tool/plugin rows with click hit regions. Item detail, overview,
//! contract reference and the raw capability JSON are bordered
//! `expanded` overlays over the console; help is an `overlay` modal.
//! Pointer support is click+wheel; every pointer op has a keyboard
//! equivalent. See docs/research/mcp/tui-v2-446.md for the IA mapping.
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
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::{json, Map, Value};

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::console::{
    console_bands, context_strip, fit_hint_text as fit_console_hint_text,
    group_header as console_group_header, render_list_row, resize_hint, Badge, ListRow, RowAction,
};
use hoxay_tui::elements::{dialog_footer, dialog_header, HitId, HitMap};
use hoxay_tui::safety::{bound_text, sanitize_display};
use hoxay_tui::shell::{self, DialogWidth};
use hoxay_tui::text::{clip, ellipsize, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli;
use crate::model::PLUGIN_ID;

/// Hit ids recorded during render for mouse dispatch
/// (tui-surfaces/v2 §5). Item rows use `HIT_ITEM_BASE + position`.
const HIT_KIND: HitId = 1;
const HIT_OVERVIEW: HitId = 2;
const HIT_REFERENCE: HitId = 3;
const HIT_RAW: HitId = 4;
const HIT_REFRESH: HitId = 5;
const HIT_ITEM_BASE: HitId = 100;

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

/// One selectable row of the console list: a declared MCP tool or a
/// plugin-availability entry. Carries the summary line and everything
/// the `expanded` detail needs, pre-rendered as bounded lines.
struct Item {
    kind: ItemKind,
    /// Searchable/displayed name (tool name or plugin id).
    name: String,
    /// Right-aligned status tag (implemented / available / unavailable…).
    status: String,
    /// One-line console summary of the item's key facts.
    summary: String,
    /// `expanded` view title.
    detail_title: String,
    /// `expanded` view body lines.
    detail_lines: Vec<String>,
    /// §3.15.1 grouping: tools split on the declared `read_only`
    /// metadata; plugins always rank last.
    read_only: bool,
}

impl Item {
    /// Console group rank: read-only tools, mutations, plugins.
    fn group_rank(&self) -> u8 {
        match self.kind {
            ItemKind::Tool if self.read_only => 0,
            ItemKind::Tool => 1,
            ItemKind::Plugin => 2,
        }
    }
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
    // §3.15.1 row anatomy: the group header already carries kind
    // (read-only/mutation), common status and the access floor, and
    // the negotiated level is global — repeating them on every row is
    // group-common noise. The row keeps only the per-tool `backs
    // onto` fact; exceptional status surfaces as a badge.
    let summary = format!("backs onto {}", tool.backs_onto);
    Item {
        kind: ItemKind::Tool,
        name: tool.name.clone(),
        status: tool.status.clone(),
        summary,
        detail_title: format!("tool {}", tool.name),
        detail_lines: format_tool_lines(tool, negotiated),
        read_only: tool.read_only,
    }
}

fn plugin_item(plugin: &PluginRow) -> Item {
    let status = if plugin.available {
        "available".to_string()
    } else {
        "unavailable".to_string()
    };
    let resolved = if plugin.available {
        format!(
            "resolved via {}",
            plugin.resolved_via.as_deref().unwrap_or("unknown")
        )
    } else {
        format!(
            "unavailable — {}",
            plugin.error.as_deref().unwrap_or("unknown")
        )
    };
    let summary = format!("contract {} · {}", plugin.contract, resolved);
    Item {
        kind: ItemKind::Plugin,
        name: plugin.plugin.clone(),
        status,
        summary,
        detail_title: format!("plugin {}", plugin.plugin),
        detail_lines: format_plugin_lines(plugin),
        read_only: false,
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
    // §3.15.1: groups derive from real access metadata — read-only
    // tools, mutations, plugins; stable within each group.
    items.sort_by_key(Item::group_rank);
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
    /// v2 console: chips + summary row + scrollable item rows.
    Main,
    /// `expanded` full-body view: item detail, overview, contract
    /// reference, or raw capability JSON. `kind` is the canvas tag.
    Expanded {
        kind: &'static str,
        title: String,
        lines: Vec<String>,
    },
    /// `overlay` modal: generated keymap help.
    Help,
}

/// List kind filter cycled by `f` (tui-surfaces/v1 §4 scope cycling,
/// same idea as the inbox scope key).
#[derive(Clone, Copy, PartialEq, Eq)]
enum KindFilter {
    All,
    Tools,
    Plugins,
}

impl KindFilter {
    fn label(self) -> &'static str {
        match self {
            KindFilter::All => "all",
            KindFilter::Tools => "tools",
            KindFilter::Plugins => "plugins",
        }
    }
}

/// Which capability document an `expanded` overlay shows.
enum DocumentKind {
    Overview,
    Reference,
    Raw,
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
    /// Hit regions recorded during the last render (mouse dispatch).
    hits: HitMap,
    /// Scroll offset for `expanded` views.
    expanded_scroll: usize,
    /// Async capability reload channel.
    capability_rx: Option<mpsc::Receiver<Result<Value, String>>>,
    quit: bool,
    theme: Theme,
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
            hits: HitMap::new(),
            expanded_scroll: 0,
            capability_rx: None,
            quit: false,
            theme: Theme::for_terminal(),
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

    /// Open one of the capability document views as an `expanded`
    /// canvas. No-ops until the payload is ready (honest empty state).
    fn open_document(&mut self, kind: &'static str, title: &str, doc: DocumentKind) {
        if !matches!(self.phase, Phase::Ready) {
            return;
        }
        let Some(p) = &self.payload else {
            return;
        };
        let lines = match doc {
            DocumentKind::Overview => format_overview_lines(p),
            DocumentKind::Reference => format_reference_lines(p),
            DocumentKind::Raw => vec![serde_json::to_string_pretty(p).unwrap_or_default()],
        };
        self.push_expanded(kind, title, lines);
    }

    fn push_expanded(&mut self, kind: &'static str, title: &str, lines: Vec<String>) {
        self.screen = Screen::Expanded {
            kind,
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
        self.push_expanded("detail", &title, lines);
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
            KeyCode::Char('f') => self.cycle_kind_filter(),
            KeyCode::Char('r') | KeyCode::Char('R') => self.start_capability_load(),
            KeyCode::Enter => {
                if matches!(self.phase, Phase::Ready) {
                    self.open_item_detail();
                }
            }
            KeyCode::Char('o') => self.open_document(
                "overview",
                "session & capability summary",
                DocumentKind::Overview,
            ),
            KeyCode::Char('i') => self.open_document(
                "reference",
                "error model & upstream gaps",
                DocumentKind::Reference,
            ),
            KeyCode::Char('v') => {
                self.open_document("raw", "capability document (JSON)", DocumentKind::Raw)
            }
            KeyCode::Char('?') | KeyCode::Char('h') => self.screen = Screen::Help,
            // Esc quits at the console top level (tui-surfaces/v2 §4);
            // q quits too.
            KeyCode::Esc => return false,
            KeyCode::Char('q') => return false,
            _ => {}
        }
        true
    }

    /// Mouse handling (tui-surfaces/v2 §5): clicks dispatch through the
    /// hit regions recorded during the last render; the wheel scrolls
    /// the `expanded` overlay or moves the console selection. Every
    /// pointer op has a keyboard equivalent.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.wheel_scroll(1),
            MouseEventKind::ScrollUp => self.wheel_scroll(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(mouse.column, mouse.row) else {
                    return;
                };
                self.dispatch_hit(id);
            }
            _ => {}
        }
    }

    fn wheel_scroll(&mut self, delta: isize) {
        match self.screen {
            Screen::Expanded { .. } => {
                if delta < 0 {
                    self.expanded_scroll =
                        self.expanded_scroll.saturating_sub(delta.unsigned_abs());
                } else {
                    self.expanded_scroll += delta as usize;
                }
            }
            Screen::Main => self.move_cursor(delta),
            // Help is modal — the wheel must not move the hidden
            // console selection underneath it.
            Screen::Help => {}
        }
    }

    /// Dispatch a console hit id recorded during render.
    fn dispatch_hit(&mut self, id: HitId) {
        if id == HIT_REFRESH {
            self.start_capability_load();
            return;
        }
        if id == HIT_KIND {
            self.cycle_kind_filter();
            return;
        }
        if id == HIT_OVERVIEW {
            self.open_document(
                "overview",
                "session & capability summary",
                DocumentKind::Overview,
            );
            return;
        }
        if id == HIT_REFERENCE {
            self.open_document(
                "reference",
                "error model & upstream gaps",
                DocumentKind::Reference,
            );
            return;
        }
        if id == HIT_RAW {
            self.open_document("raw", "capability document (JSON)", DocumentKind::Raw);
            return;
        }
        if id >= HIT_ITEM_BASE {
            let pos = (id - HIT_ITEM_BASE) as usize;
            if pos < self.filtered().len() {
                self.cursor = pos;
                self.clamp_cursor();
            }
        }
    }

    fn cycle_kind_filter(&mut self) {
        self.kind_filter = match self.kind_filter {
            KindFilter::All => KindFilter::Tools,
            KindFilter::Tools => KindFilter::Plugins,
            KindFilter::Plugins => KindFilter::All,
        };
        self.cursor = 0;
        self.scroll_top = 0;
        self.clamp_cursor();
    }
}

// --- rendering -------------------------------------------------------------------------

fn render(app: &mut App, frame: &mut ratatui::Frame) {
    app.hits.clear();
    let area = frame.area();
    if area.width < 4 || area.height < 6 {
        return;
    }
    // Console area + optional 1-line status strip. The strip carries
    // only transient load state — when empty the console keeps the
    // row so there is exactly one persistent footer (tui-visual-v2
    // shared acceptance: no duplicate footers).
    let status_text = match &app.phase {
        Phase::Loading => " loading capability…".to_string(),
        Phase::Ready => String::new(),
        Phase::Error(_) => " capability load failed — r retry".to_string(),
    };
    let chunks = ratatui::layout::Layout::vertical([
        ratatui::layout::Constraint::Min(0),
        ratatui::layout::Constraint::Length(if status_text.is_empty() { 0 } else { 1 }),
    ])
    .split(area);
    let console = chunks[0];
    let status_area = chunks[1];

    // Paragraph only writes its text cells — clear first so borders
    // from a previous frame cannot leave stale glyphs. Hit regions
    // are recorded only while the console is the top surface, so a
    // covering canvas/dialog can never leak clicks onto stale chips.
    match &app.screen {
        Screen::Main => {
            frame.render_widget(Clear, console);
            render_console(app, frame, console, true);
        }
        Screen::Expanded { .. } => {
            frame.render_widget(Clear, console);
            let Screen::Expanded { kind, title, lines } = &app.screen else {
                return;
            };
            let (kind, title, lines) = (*kind, title.clone(), lines.clone());
            render_view_canvas(app, frame, console, kind, &title, &lines);
        }
        Screen::Help => {
            frame.render_widget(Clear, console);
            // Console renders as the modal backdrop but records no
            // hits — the dialog owns the pointer.
            render_console(app, frame, console, false);
            render_help_overlay(app, frame, console);
        }
    }

    // Status strip: load state only (the console footer carries hints).
    let theme = app.theme.clone();
    if !status_text.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                clip(&status_text, console.width as usize),
                theme.muted,
            ))),
            status_area,
        );
    }
}

/// v2 console (tui-visual-v1 §5.6): header `button()` chips mirroring
/// the GUI `McpSurface` header (kind filter / document views /
/// refresh), a muted selected-item summary row, a `/`-filterable
/// themed item list with `▌` + `theme.selected` rows and hit
/// regions, and a muted hint footer. `record_hits` is false when the
/// console is only a modal backdrop.
fn render_console(app: &mut App, frame: &mut ratatui::Frame, area: Rect, record_hits: bool) {
    let theme = app.theme.clone();
    let width = area.width as usize;
    if area.height < 4 {
        return;
    }
    let Some(bands) = console_bands(area) else {
        frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
        return;
    };
    let ready = matches!(app.phase, Phase::Ready);

    // --- context strip: identity · counts · notices + surface actions --
    // (tui-visual-v2 §2.1). Scope actions (`kind`) live on the scope
    // strip; document views + refresh are surface actions and shed
    // right-to-left at narrow widths.
    let target_label = sanitize_display(&format_target_label(&app.target));
    let counts = if ready {
        format!("{}/{}", app.filtered().len(), app.items.len())
    } else {
        "loading…".to_string()
    };
    let query = sanitize_display(&app.query);
    let query_part = if query.is_empty() {
        String::new()
    } else {
        format!(" · /{}", query)
    };
    let title = format!(
        " {} mcp — {} {}{}",
        if ready { "✓" } else { "…" },
        target_label,
        counts,
        query_part
    );
    let notice = if ready {
        None
    } else {
        Some("loading capability…".to_string())
    };
    let mut left: Vec<Span<'static>> = vec![Span::styled(
        ellipsize(&title, width.saturating_sub(30)),
        theme.foreground.add_modifier(Modifier::BOLD),
    )];
    if let Some(n) = notice {
        left.push(Span::styled(
            format!("  {}", sanitize_display(&n)),
            theme.warning,
        ));
    }
    let actions = vec![
        RowAction::secondary("overview", ready),
        RowAction::secondary("reference", ready),
        RowAction::secondary("raw", ready),
        RowAction::secondary("refresh", true),
    ];
    let (strip, rects) = context_strip(left, &actions, bands.context.width, &theme);
    frame.render_widget(Paragraph::new(strip), bands.context);
    let ctx_hits = [HIT_OVERVIEW, HIT_REFERENCE, HIT_RAW, HIT_REFRESH];
    for ((x, w), id) in rects.iter().zip(ctx_hits) {
        if record_hits {
            app.hits
                .push(id, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
        }
    }

    // --- scope strip: kind scope chip + inline filter field -----------
    let scope_style = if app.filter_mode || !query.is_empty() {
        theme.primary.add_modifier(Modifier::BOLD)
    } else {
        theme.muted
    };
    let kind_chip = format!(" kind:{} ", app.kind_filter.label());
    let mut scope_spans = vec![Span::styled(kind_chip.clone(), scope_style)];
    let kind_w = kind_chip.chars().count() as u16;
    if record_hits {
        app.hits
            .push(HIT_KIND, Rect::new(bands.scope.x, bands.scope.y, kind_w, 1));
    }
    // Inline filter field (R6): rendered when active, otherwise the
    // honest scope (what the list currently contains).
    if app.filter_mode {
        let draft = sanitize_display(&app.filter_draft);
        let mut field = format!(" / {}", draft);
        let budget = (bands.scope.width as usize).saturating_sub(kind_w as usize + 6);
        field.truncate(budget.max(6));
        scope_spans.push(Span::styled(format!("{field}▏"), theme.primary));
    } else if !query.is_empty() {
        scope_spans.push(Span::styled(format!(" filter: {}", query), theme.primary));
    }
    frame.render_widget(Paragraph::new(Line::from(scope_spans)), bands.scope);

    // --- body: item rows (tui-visual-v2 §2.3 row anatomy) ------------
    let body = bands.body;
    let body_h = body.height as usize;
    if body_h == 0 {
        return;
    }

    match &app.phase {
        Phase::Loading => {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "  loading capability…",
                    theme.muted,
                ))),
                body,
            );
        }
        Phase::Error(e) => {
            frame.render_widget(
                Paragraph::new(vec![
                    Line::from(Span::styled(
                        "  ✗ error: ",
                        theme.error.add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(
                        format!("  {}", sanitize_display(e)),
                        theme.error,
                    )),
                    Line::from(Span::styled("  r — retry · q — quit", theme.muted)),
                ]),
                body,
            );
        }
        Phase::Ready => {
            let list = app.filtered();
            if list.is_empty() {
                let empty = if app.items.is_empty() {
                    "no tools or plugins reported — check `herdr plugin list`"
                } else {
                    "no items match the current filter — / filter · f kind"
                };
                frame.render_widget(
                    Paragraph::new(Line::from(Span::styled(format!("  {empty}"), theme.muted))),
                    body,
                );
                return;
            }
            let n = list.len();
            // §3.15.1 plan: access-metadata groups as headers;
            // scroll/cursor operate in plan-row units.
            let mut counts = [0usize; 3];
            for &i in &list {
                counts[app.items[i].group_rank() as usize] += 1;
            }
            enum Ent {
                Group(u8),
                Item { idx: usize, pos: usize },
            }
            let mut plan: Vec<Ent> = Vec::new();
            let mut plan_index_of_pos = vec![0usize; n];
            let mut current = u8::MAX;
            for (pos, &idx) in list.iter().enumerate() {
                let r = app.items[idx].group_rank();
                if r != current {
                    plan.push(Ent::Group(r));
                    current = r;
                }
                plan_index_of_pos[pos] = plan.len();
                plan.push(Ent::Item { idx, pos });
            }
            let visible = body_h;
            if n > 0 {
                let cplan = plan_index_of_pos[app.cursor.min(n - 1)];
                if cplan < app.scroll_top {
                    app.scroll_top = cplan;
                }
                if cplan >= app.scroll_top + visible {
                    app.scroll_top = cplan + 1 - visible;
                }
                app.scroll_top = app
                    .scroll_top
                    .min(plan.len().saturating_sub(visible.max(1)));
            } else {
                app.scroll_top = 0;
            }
            let mut lines: Vec<Line> = Vec::new();
            for (i, ent) in plan.iter().skip(app.scroll_top).take(visible).enumerate() {
                match ent {
                    Ent::Group(r) => {
                        let (label, style) = match r {
                            0 => ("tools · read-only", theme.muted),
                            1 => ("tools · mutations", theme.muted),
                            _ => ("plugins", theme.muted),
                        };
                        let (line, _) = console_group_header(
                            label,
                            counts[*r as usize],
                            style,
                            None,
                            body.width,
                            &theme,
                        );
                        lines.push(line);
                    }
                    Ent::Item { idx, pos } => {
                        let item = &app.items[*idx];
                        let is_sel = *pos == app.cursor;
                        let name = sanitize_display(&item.name);
                        // §3.15.1 row anatomy: full name primary (it
                        // wins over repeated kind columns at 40 cols),
                        // short summary muted; a status badge appears
                        // only for exceptional availability — the group
                        // header already carries the common state.
                        let mut row = ListRow::new(&name);
                        row.marker = Some((
                            if is_sel { "▌ " } else { "  " }.to_string(),
                            if is_sel { theme.primary } else { theme.muted },
                        ));
                        row.metadata = sanitize_display(&item.summary);
                        let common = match item.kind {
                            ItemKind::Tool => item.status == "implemented",
                            ItemKind::Plugin => item.status == "available",
                        };
                        if !common {
                            let exceptional = item.status.starts_with("unavailable")
                                || item.status.starts_with("missing");
                            row.badges.push(Badge::new(
                                if exceptional { "✗" } else { "!" },
                                &item.status,
                                if exceptional {
                                    theme.error
                                } else {
                                    theme.warning
                                },
                                10,
                            ));
                        }
                        row.selected = is_sel;
                        let composed = render_list_row(&row, body.width, &theme);
                        lines.push(composed.line);
                        if record_hits {
                            app.hits.push(
                                HIT_ITEM_BASE + *pos as HitId,
                                Rect::new(body.x, body.y + i as u16, body.width, 1),
                            );
                        }
                    }
                }
            }
            frame.render_widget(Paragraph::new(lines), body);
        }
    }

    // --- status strip: contextual hints + scroll position -------------
    let base_hint = if app.filter_mode {
        "enter apply · esc cancel".to_string()
    } else {
        "enter detail · o/i/v views · f kind · / filter · r reload · ? help".to_string()
    };
    let shown = app.filtered().len();
    let hint_src = if shown > body_h {
        format!("{} · {}/{}", base_hint, app.cursor + 1, shown)
    } else {
        base_hint
    };
    let hint = fit_console_hint_text(&hint_src, bands.status.width.saturating_sub(2).max(10));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(format!(" {}", hint), theme.muted))),
        bands.status,
    );
}

/// Chromeless scroll canvas for `expanded` document views
/// (tui-visual-v1 §5): ` <kind> ` primary tag + bold clipped title,
/// wrapped foreground body, muted `j/k/pgup/pgdn scroll · esc back`
/// + `n/m` position footer.
fn render_view_canvas(
    app: &mut App,
    frame: &mut ratatui::Frame,
    area: Rect,
    kind: &str,
    title: &str,
    lines: &[String],
) {
    let theme = app.theme.clone();
    let width = area.width as usize;
    let height = area.height as usize;
    if width == 0 || height == 0 {
        return;
    }
    let mut wrapped: Vec<String> = Vec::new();
    for l in lines {
        // Payload-derived lines: bound + sanitize (bounded output).
        let bounded = bound_text(&sanitize_display(l), 500);
        if bounded.chars().count() <= width.saturating_sub(1).max(1) {
            wrapped.push(bounded);
        } else {
            wrapped.extend(wrap_text(&bounded, width.saturating_sub(1).max(1)));
        }
    }
    let body_h = height.saturating_sub(2).max(1);
    let max_scroll = wrapped.len().saturating_sub(body_h);
    if app.expanded_scroll > max_scroll {
        app.expanded_scroll = max_scroll;
    }
    let scroll = app.expanded_scroll;

    let mut out: Vec<Line<'static>> = Vec::new();
    let tag = format!(" {kind} ");
    let tag_w = tag.chars().count();
    let title_text = sanitize_display(&ellipsize(title, width.saturating_sub(tag_w + 2)));
    out.push(Line::from(vec![
        Span::styled(tag, theme.primary),
        Span::styled(title_text, theme.foreground.add_modifier(Modifier::BOLD)),
    ]));
    for v in wrapped.iter().skip(scroll).take(body_h) {
        out.push(Line::from(Span::styled(
            clip(&sanitize_display(v), width),
            theme.foreground,
        )));
    }
    while out.len() + 1 < height {
        out.push(Line::from(""));
    }
    let pos = if wrapped.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", scroll + 1, wrapped.len())
    };
    let pos_w = pos.chars().count();
    let hint = clip(
        " j/k/pgup/pgdn scroll · esc back ",
        width.saturating_sub(pos_w + 2),
    );
    let hint_w = hint.chars().count();
    let fgap = width.saturating_sub(hint_w + pos_w + 1);
    out.push(Line::from(vec![
        Span::styled(hint, theme.muted),
        Span::raw(" ".repeat(fgap)),
        Span::styled(pos, theme.muted),
    ]));
    out.truncate(height);
    frame.render_widget(Paragraph::new(out), area);
}

// --- modal overlays (tui-surfaces/v1 §3 `overlay` kind) ------------------------------

/// Shared dialog chrome (tui-visual-v1 §4.3): `theme.raised` fill,
/// `theme.border` boundary, `dialog_header`/`dialog_footer`,
/// `shell::dialog_rect` width tiers. Returns the dialog rect.
#[allow(clippy::too_many_arguments)]
fn render_dialog(
    theme: &Theme,
    frame: &mut ratatui::Frame,
    body: Rect,
    width: DialogWidth,
    title: &str,
    body_lines: &[Line<'static>],
    footer_secondary: &[(&str, &str)],
    footer_primary: &[(&str, &str)],
) -> Rect {
    let inner_w = width.cols().saturating_sub(2);
    // header + blank + body + blank + footer must fit the block's
    // inner height (h - 2 borders), so h = lines + 6.
    let h = (body_lines.len() as u16 + 6).min(body.height).max(3);
    let area = shell::dialog_rect(body, width, h);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.border)
        .style(theme.raised);
    let mut lines = vec![dialog_header(title, "esc", theme, inner_w), Line::from("")];
    lines.extend(body_lines.iter().cloned());
    lines.push(Line::from(""));
    lines.push(dialog_footer(
        footer_secondary,
        footer_primary,
        theme,
        inner_w,
    ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
    area
}

/// Help dialog: generated keymap table (tui-surfaces/v1 §7 — required
/// info is wrapped, never clipped).
fn render_help_overlay(app: &App, frame: &mut ratatui::Frame, body: Rect) {
    let theme = app.theme.clone();
    const KEYMAP: &[(&str, &str)] = &[
        ("↑/k/↓/j", "move selection"),
        ("pgup/pgdn", "page"),
        ("home/end", "first / last"),
        ("/", "filter (text search)"),
        ("f", "cycle kind: all → tools → plugins"),
        ("r", "reload capability (read-only)"),
        ("enter", "item detail"),
        ("o", "overview"),
        ("i", "contract reference"),
        ("v", "raw capability JSON"),
        ("?", "help"),
        ("esc", "back (top level: quit)"),
        ("q", "quit"),
        ("mouse", "click chips/rows · wheel scrolls"),
    ];
    let inner_w = DialogWidth::Large.cols().saturating_sub(2) as usize;
    let mut text: Vec<Line<'static>> = Vec::new();
    for (keys, desc) in KEYMAP {
        text.push(Line::from(Span::styled(
            format!("  {:<16} {}", keys, desc),
            theme.foreground,
        )));
    }
    text.push(Line::from(""));
    for wrapped in wrap_text(
        "Diagnostics only — the MCP server itself is not screen-ified; this surface reads the plugin's own capability document.",
        inner_w,
    ) {
        text.push(Line::from(Span::styled(wrapped, theme.muted)));
    }
    render_dialog(
        &theme,
        frame,
        body,
        DialogWidth::Large,
        "mcp — help",
        &text,
        &[("esc", "close")],
        &[],
    );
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

#[cfg(test)]
mod tests {
    use hoxay_tui::testkit::{area_text, find_text, row_text};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;

    fn tool(name: &str, read_only: bool, status: &str) -> Item {
        Item {
            kind: ItemKind::Tool,
            name: name.to_string(),
            status: status.to_string(),
            summary: format!(
                "{} · {}",
                if read_only { "read" } else { "mutation" },
                status
            ),
            detail_title: format!("tool {name}"),
            detail_lines: vec![name.to_string()],
            read_only,
        }
    }

    fn plugin(name: &str, available: bool) -> Item {
        Item {
            kind: ItemKind::Plugin,
            name: name.to_string(),
            status: if available {
                "available".into()
            } else {
                "unavailable".into()
            },
            summary: "contract v2".to_string(),
            detail_title: format!("plugin {name}"),
            detail_lines: vec![name.to_string()],
            read_only: false,
        }
    }

    fn app_with(mut items: Vec<Item>) -> App {
        items.sort_by_key(Item::group_rank);
        App {
            target: PinnedTarget {
                workspace_id: None,
                tab_id: None,
                origin_pane_id: None,
                origin_cwd: None,
                session: Some("tui-test".to_string()),
            },
            screen: Screen::Main,
            phase: Phase::Ready,
            payload: None,
            items,
            cursor: 0,
            scroll_top: 0,
            filter_mode: false,
            filter_draft: String::new(),
            query: String::new(),
            kind_filter: KindFilter::All,
            hits: HitMap::new(),
            expanded_scroll: 0,
            capability_rx: None,
            quit: false,
            theme: Theme::for_terminal(),
        }
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(app, f)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn access_metadata_groups_in_contract_order() {
        let mut app = app_with(vec![
            plugin("rebuildup.git", true),
            tool("agent.send", false, "implemented"),
            tool("pane.list", true, "implemented"),
            plugin("rebuildup.inbox", true),
            tool("secrets.resolve", false, "implemented"),
        ]);
        let buf = render_app(&mut app, 120, 30);
        let (_, ry) = find_text(&buf, "tools · read-only (").expect("read-only group");
        let (_, my) = find_text(&buf, "tools · mutations (").expect("mutations group");
        let (_, py) = find_text(&buf, "plugins (").expect("plugins group");
        assert!(
            ry < my && my < py,
            "group order read-only<mutations<plugins"
        );
        // Common availability is not repeated per row — no status
        // badges (the header's ready ✓ is unrelated).
        let text = area_text(&buf, buf.area).join("\n");
        assert!(
            !text.contains("✓ implemented"),
            "common-state badge repeated on rows"
        );
        assert!(
            !text.contains("✓ available"),
            "common-state badge repeated on rows"
        );
    }

    #[test]
    fn exceptional_availability_keeps_badge() {
        let mut app = app_with(vec![
            tool("pane.list", true, "implemented"),
            plugin("rebuildup.broken", false),
        ]);
        let buf = render_app(&mut app, 120, 30);
        let (_, by) = find_text(&buf, "rebuildup.broken").expect("plugin row");
        let row = row_text(&buf, by, 0, 120);
        assert!(
            row.contains('✗'),
            "exceptional availability badge missing: {row}"
        );
    }

    #[test]
    fn tool_summary_omits_group_common_metadata() {
        let t = ToolRow {
            name: "pane.list".to_string(),
            access: "read-only".to_string(),
            read_only: true,
            status: "implemented".to_string(),
            backs_onto: "herdr core".to_string(),
        };
        let item = tool_item(&t, Some(&json!("full")));
        assert_eq!(item.summary, "backs onto herdr core");
        for banned in ["implemented", "access", "read-only", "negotiated"] {
            assert!(
                !item.summary.contains(banned),
                "group-common metadata in row summary: {}",
                item.summary
            );
        }
    }

    #[test]
    fn narrow_keeps_full_tool_name() {
        let mut app = app_with(vec![tool("agent.session.inspect", true, "implemented")]);
        let buf = render_app(&mut app, 40, 16);
        let text = area_text(&buf, buf.area).join("\n");
        assert!(
            text.contains("agent.session.inspect"),
            "full tool name must survive at 40 cols"
        );
    }
}
