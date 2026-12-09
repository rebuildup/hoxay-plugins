//! Interactive TUI surface for rebuildup.machines
//! (`herdr-plugins.tui/v1`, ADR-0031/0032/0033 + ADR-0028 read-only
//! inventory, issue #247; native port for #326; v2 console #449).
//!
//! Entry modes (argv-only, no shell):
//!
//!   machines tui open   — `open` action helper: pins the origin context
//!                         and calls `plugin.pane.open` (placement
//!                         "tab"), then exits promptly.
//!   machines tui main   — pane entrypoint (`[[panes]] id="main"`): the
//!                         interactive machines inventory (list +
//!                         on-demand probe + capability info).
//!
//! Identity: the launch context is pinned once (resolve_pinned_target)
//! and forwarded as HERDR_TUI_* env pins on `plugin.pane.open`.
//! `HERDR_PANE_ID` is the UI pane's own surface identity and is NEVER
//! used as a target. Reads go through the plugin's own domain functions
//! in-process (the Rust binary IS the CLI — same code path, same
//! contract), so CLI/TUI behavior cannot drift. Non-TTY stdin degrades
//! to a plain-text machine list — never a fake UI. The plugin is
//! READ-ONLY: machine lifecycle stays with the herdr CLI; the TUI
//! exposes no mutating affordance.

use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Terminal;
use serde_json::{json, Map, Value};
use unicode_width::UnicodeWidthStr;

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::console::{
    console_bands, context_strip, footer_text as console_footer_text, render_list_row, resize_hint,
    Badge, KeyHint, ListRow, RowAction,
};
use hoxay_tui::elements::{HitId, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::text::{clip, ellipsize, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli;
use crate::model::PLUGIN_ID;
use crate::remote::{self, HerdrTarget, RemoteError};

const TASK_TIMEOUT_MS: u64 = 300_000;

/// Hit ids recorded during render for mouse dispatch
/// (tui-surfaces/v2 §5). List rows use `HIT_ITEM_BASE + filtered pos`.
const HIT_INFO: HitId = 1;
const HIT_PROBE: HitId = 2;
const HIT_PROBE_ALL: HitId = 3;
const HIT_REFRESH: HitId = 4;
const HIT_ITEM_BASE: HitId = 100;

// --- pinned target identity -------------------------------------------------

/// Origin context captured at launch. Fields are `None` when unknown —
/// the UI must render that honestly rather than guess "current" focus.
#[derive(Debug, Clone, Default)]
struct PinnedTarget {
    /// Workspace the UI was launched from (pane placement target).
    workspace_id: Option<String>,
    tab_id: Option<String>,
    /// Origin focused pane at launch — context identity, NOT the UI pane.
    origin_pane_id: Option<String>,
    /// Origin cwd — a display hint only, never auto-applied.
    origin_cwd: Option<String>,
    /// Resolved herdr socket the UI talks to (display/diagnostics).
    /// Retained for parity with the TS PinnedTarget; the label formatter
    /// does not render it.
    #[allow(dead_code)]
    socket_path: Option<String>,
    /// Session name when the socket maps to a named session.
    session: Option<String>,
}

fn env_str(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn jstr(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// Tolerant parse of `HERDR_PLUGIN_CONTEXT_JSON` (never fails).
fn parse_plugin_context() -> Map<String, Value> {
    std::env::var("HERDR_PLUGIN_CONTEXT_JSON")
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Resolve the pinned launch target. Precedence per field:
/// explicit `HERDR_TUI_*` env pins (set by the `open` action) →
/// `HERDR_PLUGIN_CONTEXT_JSON` origin fields → null.
///
/// `HERDR_PANE_ID` is deliberately ignored: it identifies the UI pane
/// itself (surface identity), which is never a mutation target.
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

    let mut socket_path = None;
    let mut session = None;
    if let Ok(resolved) = resolve_target(&ResolveTargetOptions::default()) {
        socket_path = Some(resolved.socket_path.clone());
        session = resolved.session.clone();
    }

    PinnedTarget {
        workspace_id,
        tab_id,
        origin_pane_id,
        origin_cwd,
        socket_path,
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

// --- payload → view model (tolerant parse, port of tui-support helpers) -----

#[derive(Debug, Clone)]
struct MachineView {
    id: String,
    label: String,
    target: String,
    session: String,
    enabled: bool,
    selected: Option<bool>,
}

#[derive(Debug, Clone)]
struct ProbeView {
    state: String,
    probed_at: String,
    reachable: Option<bool>,
    server_version: Option<String>,
    protocol: Option<f64>,
    plugin_surface: String,
    plugin_surface_error: Option<String>,
    error_kind: Option<String>,
    error: Option<String>,
    plugins: Option<Vec<RemotePluginLite>>,
}

#[derive(Debug, Clone)]
struct RemotePluginLite {
    id: String,
    name: Option<String>,
    version: Option<String>,
}

#[derive(Debug, Clone)]
struct MachineItem {
    machine: MachineView,
    last_probe: Option<ProbeView>,
}

fn as_record(v: &Value) -> Option<&Map<String, Value>> {
    v.as_object()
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
        Some(other) => match other.as_str() {
            Some(s) => s.to_string(),
            None => other.to_string(),
        },
    }
}

/// Tolerant parse of one `list` item; `None` when malformed (never
/// fabricated). Port of `asMachineItem`.
fn as_machine_item(value: &Value) -> Option<MachineItem> {
    let v = as_record(value)?;
    let m = as_record(v.get("machine")?)?;
    let id = m.get("id")?.as_str()?;
    if id.is_empty() {
        return None;
    }
    let machine = MachineView {
        id: id.to_string(),
        label: m
            .get("label")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| id.to_string()),
        target: fmt_value(m.get("target")),
        session: fmt_value(m.get("session")),
        enabled: m.get("enabled").and_then(|v| v.as_bool()) != Some(false),
        selected: m.get("selected").and_then(|v| v.as_bool()),
    };
    let last_probe = as_record(v.get("last_probe")?).and_then(|p| {
        let state = p.get("state")?.as_str()?;
        Some(ProbeView {
            state: state.to_string(),
            probed_at: fmt_value(p.get("probed_at")),
            reachable: p.get("reachable").and_then(|v| v.as_bool()),
            server_version: p
                .get("server_version")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            protocol: p.get("protocol").and_then(|v| v.as_f64()),
            plugin_surface: fmt_value(p.get("plugin_surface")),
            plugin_surface_error: p
                .get("plugin_surface_error")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            error_kind: p
                .get("error_kind")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            error: p
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            plugins: p.get("plugins").and_then(|v| v.as_array()).map(|arr| {
                arr.iter()
                    .filter_map(|pl| {
                        let r = pl.as_object()?;
                        let id = r.get("id")?.as_str()?;
                        Some(RemotePluginLite {
                            id: id.to_string(),
                            name: r
                                .get("name")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            version: r
                                .get("version")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                        })
                    })
                    .collect()
            }),
        })
    });
    Some(MachineItem {
        machine,
        last_probe,
    })
}

fn as_machine_items(value: Option<&Value>) -> Vec<MachineItem> {
    value
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(as_machine_item).collect())
        .unwrap_or_default()
}

/// Select-list label + multi-line detail for one machine (port of
/// `machineSelectItem`).
fn machine_select_text(item: &MachineItem) -> (String, String) {
    let m = &item.machine;
    // §3.14.1 row anatomy: name primary, health + probe badges, the
    // endpoint/target as muted secondary when space permits. Machine
    // IDs and session live in the detail canvas only.
    let label = m.label.clone();
    (label, m.target.clone())
}

/// First 8 hex chars of a machine id — enough to disambiguate, honest
/// about being a truncated identifier.
fn short_machine_id(id: &str) -> String {
    let chars: String = id.chars().take(8).collect();
    if id.chars().count() > 8 {
        format!("{chars}…")
    } else {
        chars
    }
}

/// Right-side badges for one machine row (§2.4): enabled/disabled tag,
/// probe state as glyph+label, `selected` as the current marker.
fn machine_badges(item: &MachineItem, theme: &Theme) -> Vec<Badge> {
    let m = &item.machine;
    let mut out = Vec::new();
    // §3.14.1: derived health leads (lowest priority number = sheds
    // last). Health and the raw probe state are one fact — a failed
    // probe IS the degraded health — so they render as a single
    // concise badge instead of a `healthy` + `probe ok` pair.
    if !m.enabled {
        out.push(Badge::new("○", "disabled", theme.disabled, 0));
    } else {
        match item.last_probe.as_ref().map(|p| p.state.as_str()) {
            Some("ok") => out.push(Badge::new("✓", "healthy", theme.success, 0)),
            Some("skipped") => out.push(Badge::new("?", "skipped", theme.muted, 0)),
            // Never probed: the `never probed` badge below carries the
            // state — no separate `unknown` health tag.
            None => {}
            Some(state) => {
                // `degraded` is derived from this probe state — one
                // badge carries both facts concisely.
                out.push(Badge::new("▲", state, theme.warning, 0))
            }
        }
    }
    if m.selected == Some(true) {
        out.push(Badge::new("●", "current", theme.current, 10));
    }
    match &item.last_probe {
        None => {
            out.push(Badge::plain("never probed", theme.muted, 40));
        }
        // Disabled machines keep their raw probe state as secondary
        // detail (unless the probe itself was disabled — §2.2 forbids
        // encoding one fact twice). Enabled machines already merged
        // probe state into the health badge above.
        Some(p) if !m.enabled && p.state != "disabled" => out.push(Badge::new(
            if p.state == "skipped" { "—" } else { "✗" },
            &p.state,
            if p.state == "skipped" {
                theme.muted
            } else {
                theme.error
            },
            30,
        )),
        _ => {}
    }
    out
}

/// Header + last-probe lines for the machine detail view (port of
/// `machineHeaderLines`).
fn machine_header_lines(item: &MachineItem) -> Vec<String> {
    let m = &item.machine;
    // §3.14.2: the canvas header already carries `detail <label>`; the
    // body opens with one meta line (full id lives here — detail views
    // are where IDs belong), then the probe block.
    let mut meta = format!(
        "id {} · target {} · session {} · {}",
        m.id,
        m.target,
        m.session,
        if m.enabled { "enabled" } else { "disabled" }
    );
    if m.selected == Some(true) {
        meta.push_str(" · selected");
    }
    let mut lines = vec![meta];
    match &item.last_probe {
        None => lines.push("last probe: never probed".to_string()),
        Some(p) => {
            lines.push(format!("last probe ({}):", p.probed_at));
            lines.push(format!(
                "  state: {} · reachable: {}",
                p.state,
                match p.reachable {
                    Some(true) => "true".to_string(),
                    Some(false) => "false".to_string(),
                    None => "unknown".to_string(),
                }
            ));
            lines.push(format!(
                "  server: {} · protocol: {}",
                p.server_version
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                p.protocol
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ));
            lines.push(format!("  plugin surface: {}", p.plugin_surface));
            if let Some(e) = &p.plugin_surface_error {
                lines.push(format!("  surface error: {e}"));
            }
            if p.error_kind.is_some() || p.error.is_some() {
                lines.push(format!(
                    "  error: {}{}",
                    p.error_kind.clone().unwrap_or_else(|| "?".to_string()),
                    p.error
                        .as_ref()
                        .map(|e| format!(" — {e}"))
                        .unwrap_or_default()
                ));
            }
            if let Some(plugins) = &p.plugins {
                lines.push(format!("  remote plugins ({}):", plugins.len()));
                for pl in plugins {
                    lines.push(format!(
                        "    {}{}{}",
                        pl.id,
                        pl.name
                            .as_ref()
                            .map(|n| format!(" ({n})"))
                            .unwrap_or_default(),
                        pl.version
                            .as_ref()
                            .map(|v| format!(" v{v}"))
                            .unwrap_or_default()
                    ));
                }
            }
        }
    }
    lines
}

/// Format a `probe` result payload into detail lines (port of
/// `formatProbePayload`).
fn format_probe_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let results = payload
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if results.is_empty() {
        lines.push("(no probe results)".to_string());
        return lines;
    }
    for r in &results {
        let rec = as_record(r).cloned().unwrap_or_default();
        let get = |k: &str| -> String { fmt_value(rec.get(k)) };
        let id = get("machine_id");
        lines.push(format!(
            "probe {id} — {} (at {})",
            get("state"),
            get("probed_at")
        ));
        lines.push(format!(
            "  reachable: {} · server {} · protocol {}",
            fmt_opt_bool(rec.get("reachable")),
            get("server_version"),
            get("protocol")
        ));
        lines.push(format!("  plugin surface: {}", get("plugin_surface")));
        if let Some(e) = rec.get("plugin_surface_error").and_then(|v| v.as_str()) {
            lines.push(format!("  surface error: {e}"));
        }
        if let Some(ek) = rec.get("error_kind") {
            if !ek.is_null() {
                lines.push(format!(
                    "  error: {}{}",
                    get("error_kind"),
                    rec.get("error")
                        .and_then(|v| v.as_str())
                        .map(|e| format!(" — {e}"))
                        .unwrap_or_default()
                ));
            }
        }
        match rec.get("plugins") {
            Some(Value::Array(plugins)) if !plugins.is_empty() => {
                lines.push(format!("  remote plugins ({}):", plugins.len()));
                for pl in plugins {
                    let pr = pl.as_object().cloned().unwrap_or_default();
                    let pid = pr.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                    let pname = pr.get("name").and_then(|v| v.as_str());
                    let pver = pr.get("version").and_then(|v| v.as_str());
                    lines.push(format!(
                        "    {pid}{}{}",
                        pname.map(|n| format!(" ({n})")).unwrap_or_default(),
                        pver.map(|v| format!(" v{v}")).unwrap_or_default()
                    ));
                }
            }
            Some(Value::Array(_)) => lines.push("  remote plugins: none reported".to_string()),
            _ => {}
        }
    }
    lines
}

fn fmt_opt_bool(v: Option<&Value>) -> String {
    match v {
        Some(Value::Bool(true)) => "true".to_string(),
        Some(Value::Bool(false)) => "false".to_string(),
        _ => "unknown".to_string(),
    }
}

/// Format the `capability` payload for an info detail view (port of
/// `formatCapabilityPayload`).
fn format_capability_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let rec = as_record(payload).cloned().unwrap_or_default();
    let get = |k: &str| -> String { fmt_value(rec.get(k)) };
    lines.push(format!(
        "contract: {} ({})",
        get("contract"),
        get("contract_status")
    ));
    lines.push(format!("plugin: {} v{}", get("plugin"), get("version")));
    lines.push(format!("read_only: {}", get("read_only")));
    if let Some(Value::Array(states)) = rec.get("probe_states") {
        let names: Vec<&str> = states.iter().filter_map(|v| v.as_str()).collect();
        lines.push(format!("probe states: {}", names.join(", ")));
    }
    if let Some(Value::Array(surfaces)) = rec.get("plugin_surfaces") {
        let names: Vec<&str> = surfaces.iter().filter_map(|v| v.as_str()).collect();
        lines.push(format!("plugin surfaces: {}", names.join(", ")));
    }
    if let Some(t) = rec.get("transport").and_then(|v| v.as_str()) {
        lines.push(format!("transport: {t}"));
    }
    if let Some(Value::Array(notes)) = rec.get("notes") {
        lines.push("notes:".to_string());
        for n in notes {
            if let Some(s) = n.as_str() {
                lines.push(format!("  - {s}"));
            }
        }
    }
    lines
}

// --- error text -----------------------------------------------------------------

fn error_line(err: &RemoteError) -> String {
    format!("{}: {}", err.kind, err.message)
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

/// Plain-text fallback for non-TTY stdin (pipes/CI): honest, read-only.
fn render_plain_list() -> i32 {
    match cli::list_payload_for_tui(&HerdrTarget::default()) {
        Ok(payload) => {
            let machines = payload
                .get("machines")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if machines.is_empty() {
                println!("machines: no saved machines");
            }
            for raw in &machines {
                let rec = raw.as_object().cloned().unwrap_or_default();
                let m = rec
                    .get("machine")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                let probe = rec.get("last_probe").and_then(|v| v.as_object());
                let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("?");
                let label = m.get("label").and_then(|v| v.as_str()).unwrap_or(id);
                let target = m.get("target").and_then(|v| v.as_str()).unwrap_or("?");
                let enabled = m.get("enabled").and_then(|v| v.as_bool()) != Some(false);
                let probe_state = probe
                    .and_then(|p| p.get("state"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("never");
                // Remote-sourced fields are sanitized even on the plain
                // fallback path (tui-v1 §5 item 8).
                println!(
                    "{} ({})\ttarget={}\tenabled={}\tprobe={}",
                    sanitize_display(label),
                    sanitize_display(id),
                    sanitize_display(target),
                    enabled,
                    sanitize_display(probe_state)
                );
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: machines <cmd>"
            );
            0
        }
        Err(err) => {
            eprintln!("machines tui: {}", err.message);
            1
        }
    }
}

// --- select-list model (port of packages/tui SelectList semantics) ------------

struct SelectList {
    /// (label, detail, badges, item index into `items`)
    rows: Vec<(String, String, Vec<Badge>, usize)>,
    cursor: usize,
    scroll_top: usize,
    /// `/` filter draft; `filter_active` while editing.
    filter_active: bool,
    filter_draft: String,
    committed_filter: String,
    empty_text: String,
}

impl SelectList {
    fn new(empty_text: &str) -> Self {
        SelectList {
            rows: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            empty_text: empty_text.to_string(),
        }
    }

    fn set_items(&mut self, items: &[MachineItem], theme: &Theme) {
        self.rows = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let (label, detail) = machine_select_text(item);
                (label, detail, machine_badges(item, theme), i)
            })
            .collect();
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
            return (0..self.rows.len()).collect();
        }
        let terms: Vec<&str> = q.split_whitespace().collect();
        self.rows
            .iter()
            .enumerate()
            .filter(|(_, (label, detail, _, _))| {
                let hay = format!("{label} {detail}").to_lowercase();
                terms.iter().all(|t| hay.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Cursor is an index into `rows`; movement operates on the
    /// filtered view, wrapping (port of `move`).
    fn filtered_position(&self) -> usize {
        let f = self.filtered_indices();
        f.iter().position(|&r| r == self.cursor).unwrap_or(0)
    }

    fn move_cursor(&mut self, delta: isize) {
        let f = self.filtered_indices();
        if f.is_empty() {
            return;
        }
        let pos = self.filtered_position();
        let n = f.len() as isize;
        let next = (pos as isize + delta).rem_euclid(n) as usize;
        self.cursor = f[next];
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

    fn selected_item_index(&self) -> Option<usize> {
        let f = self.filtered_indices();
        f.iter()
            .position(|&r| r == self.cursor)
            .and_then(|pos| self.rows.get(f[pos]).map(|(_, _, _, i)| *i))
    }

    /// Handle a key inside the list; returns true when consumed.
    /// Returns an enum action for the host screen.
    fn handle_key(&mut self, ev: &KeyEvent) -> ListKeyResult {
        if ev.kind != KeyEventKind::Press {
            return ListKeyResult::Ignored;
        }
        if self.filter_active {
            match ev.code {
                KeyCode::Char(c) if !ev.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.filter_draft.push(c);
                    self.cursor = self.rows.first().map(|_| 0).unwrap_or(0);
                    // cursor reset semantics: TS sets cursor=0 which is
                    // the first ROW index; our cursor indexes rows too.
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
            KeyCode::Enter => ListKeyResult::OpenDetail,
            KeyCode::Esc | KeyCode::Char('q') => ListKeyResult::Cancel,
            _ => ListKeyResult::Ignored,
        }
    }

    fn clamp_after_filter_edit(&mut self) {
        // TS resets cursor=0 on every draft edit (first row), then
        // clamps into the filtered view.
        self.cursor = self.rows.first().map(|_| 0).unwrap_or(0);
        self.clamp_cursor();
    }

    /// `/` filter draft is being edited — every key is swallowed.
    fn is_filtering(&self) -> bool {
        self.filter_active
    }

    /// Wheel-style cursor move (same rules as j/k; wraps).
    fn nudge(&mut self, delta: isize) {
        self.move_cursor(delta);
    }

    /// Select the item at filtered position `pos` (mouse click).
    fn select_filtered_position(&mut self, pos: usize) {
        let f = self.filtered_indices();
        if let Some(&idx) = f.get(pos) {
            self.cursor = idx;
        }
    }

    /// Filtered item count for the header.
    fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    /// Compose body rows only (tui-visual-v2 §2.3). The filter field
    /// and scroll position belong to the scope/status strips, not the
    /// body, so this returns raw item lines + the visible window.
    fn render_rows(
        &mut self,
        width: u16,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, usize, usize) {
        let f = self.filtered_indices();
        let list_len = f.len();
        let visible = height;
        // Scroll window follows cursor.
        let pos = self.filtered_position();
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
        if list_len == 0 {
            rows.push(Line::from(Span::styled(
                format!("  {}", self.empty_text),
                theme.muted,
            )));
        } else {
            for i in 0..visible.min(list_len.saturating_sub(self.scroll_top)) {
                let row_idx = f[self.scroll_top + i];
                let (label, detail, badges, _) = &self.rows[row_idx];
                let is_sel = row_idx == self.cursor;
                let mut row = ListRow::new(label);
                row.marker = Some((
                    if is_sel { "▌ " } else { "  " }.to_string(),
                    if is_sel { theme.primary } else { theme.muted },
                ));
                row.metadata = detail.clone();
                row.badges = badges.clone();
                row.selected = is_sel;
                let composed = render_list_row(&row, width, theme);
                rows.push(composed.line);
            }
        }
        while rows.len() < height {
            rows.push(Line::from(""));
        }
        rows.truncate(height);
        let item_rows = if list_len == 0 {
            0
        } else {
            visible.min(list_len.saturating_sub(self.scroll_top))
        };
        (rows, self.scroll_top, item_rows)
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

enum View {
    /// Machine detail (read-only scroll). `machine_id` backs the `p`
    /// probe-this-machine affordance.
    Detail {
        title: String,
        machine_id: String,
        lines: Vec<String>,
        scroll: usize,
    },
    /// Capability info detail.
    Info { lines: Vec<String>, scroll: usize },
    /// `?`/`h` help — generated from MACHINES_TUI_KEYMAP (tui-v1 §6:
    /// help comes from the same keymap table, no drift).
    Help { lines: Vec<String>, scroll: usize },
    /// Probe result detail.
    ProbeResult {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
}

/// One row of the in-TUI keymap/help table (tui-v1 §6 reserved keys:
/// `q`/`Esc` back, `?`/`h` help, `Ctrl-C` cancel-then-exit, `/` filter).
struct KeyBinding {
    keys: &'static [&'static str],
    description: &'static str,
}

/// Single source for dispatch docs + `?` help.
const MACHINES_TUI_KEYMAP: &[KeyBinding] = &[
    KeyBinding {
        keys: &["↑", "k", "↓", "j"],
        description: "move selection",
    },
    KeyBinding {
        keys: &["pgup", "pgdn"],
        description: "page",
    },
    KeyBinding {
        keys: &["home", "end"],
        description: "first / last",
    },
    KeyBinding {
        keys: &["/"],
        description: "filter machines",
    },
    KeyBinding {
        keys: &["enter"],
        description: "machine detail",
    },
    KeyBinding {
        keys: &["p"],
        description: "probe selected machine (slow SSH; esc cancels)",
    },
    KeyBinding {
        keys: &["a"],
        description: "probe all machines (slow SSH; esc cancels)",
    },
    KeyBinding {
        keys: &["i"],
        description: "capability / contract info",
    },
    KeyBinding {
        keys: &["R"],
        description: "refresh list (read-only)",
    },
    KeyBinding {
        keys: &["?", "h"],
        description: "this help",
    },
    KeyBinding {
        keys: &["q", "esc"],
        description: "back / close",
    },
    KeyBinding {
        keys: &["ctrl-c"],
        description: "cancel running probe",
    },
];

/// Help-view lines rendered from the keymap table (no drift).
fn help_lines() -> Vec<String> {
    let mut lines = vec!["machines — read-only saved-machine inventory (v2 console)".to_string()];
    lines.push(String::new());
    for kb in MACHINES_TUI_KEYMAP {
        lines.push(format!("  {:<22} {}", kb.keys.join("/"), kb.description));
    }
    lines.push(String::new());
    lines.push(
        "Read-only: machine lifecycle stays with `herdr machine …`; probes go through the SavedSshApiBridge."
            .to_string(),
    );
    lines
}

struct MachinesApp {
    target: PinnedTarget,
    capability: Option<Value>,
    items: Vec<MachineItem>,
    list: SelectList,
    phase: Phase,
    error_text: String,
    views: Vec<View>,
    status_left: String,
    status_right: String,
    /// Semantic theme resolved once at startup (tui-visual-v1).
    theme: Theme,
    /// Background task channel: list reload or probe.
    task_rx: Option<mpsc::Receiver<TaskMsg>>,
    task_cancel: Option<Arc<AtomicBool>>,
    task_started: Option<Instant>,
    task_label: String,
    /// Hit regions recorded during the last render (mouse dispatch).
    hits: HitMap,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Loading,
    Ready,
    Error,
}

enum TaskMsg {
    List(Result<Vec<MachineItem>, String>),
    Probe(Result<Value, String>),
}

impl MachinesApp {
    fn new(target: PinnedTarget, capability: Option<Value>) -> Self {
        let mut app = MachinesApp {
            target,
            capability,
            items: Vec::new(),
            list: SelectList::new("no saved machines — add via `herdr machine add` (CLI)"),
            phase: Phase::Loading,
            error_text: String::new(),
            views: Vec::new(),
            status_left: String::new(),
            status_right: String::new(),
            task_rx: None,
            task_cancel: None,
            task_started: None,
            task_label: String::new(),
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        };
        app.start_list_load();
        app
    }

    fn push_view(&mut self, view: View) {
        self.views.push(view);
    }

    fn pop_view(&mut self) {
        self.views.pop();
    }

    fn herdr_target(&self) -> HerdrTarget {
        // The TUI pins identity via HERDR_TUI_* env for pane.open; the
        // domain functions take explicit --socket/--session-equivalent
        // targets only. Ambient HERDR_SOCKET_PATH/HERDR_SESSION are
        // stripped for herdr CLI children by design (remote.rs), so the
        // pinned display values are NOT forwarded — matching the TS
        // `runMachinesCli(["list"])` path which passes no target flags.
        HerdrTarget::default()
    }

    fn start_list_load(&mut self) {
        let (tx, rx) = mpsc::channel();
        let target = self.herdr_target();
        std::thread::spawn(move || {
            let result = cli::list_payload_for_tui(&target)
                .map(|payload| as_machine_items(payload.get("machines")));
            let _ = tx.send(TaskMsg::List(result.map_err(|e| error_line(&e))));
        });
        self.task_rx = Some(rx);
        self.task_cancel = None;
        self.task_started = Some(Instant::now());
        self.task_label = "loading machines".to_string();
        self.phase = Phase::Loading;
    }

    fn start_probe(&mut self, selector: &str) {
        if self.task_rx.is_some() {
            self.set_status(&format!("{selector}: a task is already running"), "");
            return;
        }
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let target = self.herdr_target();
        let sel = selector.to_string();
        let sel2 = sel.clone();
        let cancel2 = cancel.clone();
        std::thread::spawn(move || {
            let result = run_probe_domain(&sel2, &target, Some(cancel2));
            let _ = tx.send(TaskMsg::Probe(result));
        });
        self.task_rx = Some(rx);
        self.task_cancel = Some(cancel);
        self.task_started = Some(Instant::now());
        self.task_label = if sel == "--all" {
            "probe all machines".to_string()
        } else {
            format!("probe {sel}")
        };
    }

    fn poll_tasks(&mut self) {
        // Task timeout → cooperative cancel (tui-v1 TaskRunner semantics).
        if let (Some(started), Some(cancel)) = (self.task_started, self.task_cancel.clone()) {
            if started.elapsed() > Duration::from_millis(TASK_TIMEOUT_MS) {
                cancel.store(true, Ordering::SeqCst);
            }
        }
        let Some(rx) = &self.task_rx else { return };
        match rx.try_recv() {
            Ok(msg) => {
                self.task_rx = None;
                self.task_cancel = None;
                self.task_started = None;
                match msg {
                    TaskMsg::List(Ok(items)) => {
                        self.items = items;
                        let theme = self.theme.clone();
                        self.list.set_items(&self.items, &theme);
                        self.phase = Phase::Ready;
                        self.error_text.clear();
                        let total = self.items.len();
                        let left = if total == 0 {
                            "no saved machines".to_string()
                        } else {
                            format!("{total} machine(s)")
                        };
                        self.set_status(&left, "");
                    }
                    TaskMsg::List(Err(e)) => {
                        self.phase = Phase::Error;
                        self.error_text = e;
                    }
                    TaskMsg::Probe(Ok(payload)) => {
                        let title = self.task_label.clone();
                        self.push_view(View::ProbeResult {
                            title,
                            lines: format_probe_payload(&payload),
                            scroll: 0,
                        });
                        // Probe recorded last-known metadata → refresh list.
                        self.start_list_load();
                    }
                    TaskMsg::Probe(Err(e)) => {
                        let label = self.task_label.clone();
                        let status = format!(
                            "{label} {}: {e}",
                            if e.starts_with("cancelled") {
                                "cancelled"
                            } else {
                                "failed"
                            },
                        );
                        self.set_status(&status, "");
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => {
                self.task_rx = None;
                self.task_cancel = None;
                self.task_started = None;
            }
        }
    }

    fn set_status(&mut self, left: &str, right: &str) {
        self.status_left = left.to_string();
        self.status_right = right.to_string();
    }

    fn cancel_task(&mut self) {
        if let Some(cancel) = &self.task_cancel {
            cancel.store(true, Ordering::SeqCst);
            self.set_status(&format!("{} cancelled", self.task_label), "");
        }
    }

    /// Mouse handling (tui-surfaces/v2 §5): clicks dispatch through the
    /// hit regions recorded during the last render; the wheel scrolls
    /// the top `expanded` overlay or nudges the console selection.
    /// Running ops ignore pointer input — every op has a key equivalent.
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
                    scroll_by(view, delta);
                    return;
                }
                if self.task_rx.is_some() {
                    return;
                }
                self.list.nudge(delta);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !self.views.is_empty() || self.task_rx.is_some() {
                    return;
                }
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                self.dispatch_hit(id);
            }
            _ => {}
        }
    }

    /// Dispatch a console hit id recorded during render.
    fn dispatch_hit(&mut self, id: HitId) {
        if id == HIT_PROBE {
            self.probe_selected();
            return;
        }
        if id == HIT_PROBE_ALL {
            self.start_probe("--all");
            return;
        }
        if id == HIT_INFO {
            self.capability_info();
            return;
        }
        if id == HIT_REFRESH {
            self.start_list_load();
            return;
        }
        if id >= HIT_ITEM_BASE {
            // Rows record their FILTERED position; SelectList selects
            // by filtered position too.
            self.list
                .select_filtered_position((id - HIT_ITEM_BASE) as usize);
        }
    }

    /// `p`/`[ probe ]`: probe the selected machine (slow SSH).
    fn probe_selected(&mut self) {
        let selected = self.list.selected_item_index();
        match selected.and_then(|i| self.items.get(i)) {
            Some(item) => self.start_probe(&item.machine.id.clone()),
            None => self.set_status("select a machine first (or use a for all)", ""),
        }
    }

    /// Top-level key dispatch. Returns true to keep running, false to
    /// exit the TUI.
    fn handle_key(&mut self, ev: KeyEvent) -> bool {
        if let Some(_view) = self.views.last() {
            return self.handle_view_key(ev);
        }
        // Root list view. While a background task runs, Esc/Ctrl-C
        // cancels it cooperatively; every other key still reaches the
        // list (navigation is harmless mid-probe).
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
        // tui-v1 §6: Ctrl-C cancels the current op; with no op running
        // it exits (same convention as the other native TUIs).
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match self.list.handle_key(&ev) {
            ListKeyResult::Consumed => true,
            ListKeyResult::Ignored => self.handle_root_extra_key(&ev),
            ListKeyResult::Cancel => false,
            ListKeyResult::OpenDetail => {
                if let Some(idx) = self.list.selected_item_index() {
                    if let Some(item) = self.items.get(idx) {
                        self.push_view(View::Detail {
                            title: format!(
                                "{} ({})",
                                item.machine.label,
                                short_machine_id(&item.machine.id)
                            ),
                            machine_id: item.machine.id.clone(),
                            lines: machine_header_lines(item),
                            scroll: 0,
                        });
                    }
                }
                true
            }
        }
    }

    /// Host-level keys the SelectList does not own (port of
    /// MachinesListView.handleKey): p probe selected, a probe all,
    /// i capability, r/R refresh.
    fn handle_root_extra_key(&mut self, ev: &KeyEvent) -> bool {
        if ev.kind != KeyEventKind::Press
            || ev.modifiers.contains(KeyModifiers::CONTROL)
            || ev.modifiers.contains(KeyModifiers::ALT)
            || self.list.filter_active
        {
            return true;
        }
        match ev.code {
            KeyCode::Char('p') => {
                self.probe_selected();
                true
            }
            KeyCode::Char('a') => {
                self.start_probe("--all");
                true
            }
            KeyCode::Char('i') => {
                self.capability_info();
                true
            }
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.show_help();
                true
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.start_list_load();
                true
            }
            _ => true,
        }
    }

    /// `?`/`h` help overlay (tui-v1 §6 reserved keys).
    fn show_help(&mut self) {
        self.push_view(View::Help {
            lines: help_lines(),
            scroll: 0,
        });
    }

    /// Capability/contract info detail (read-only diagnostics).
    fn capability_info(&mut self) {
        let payload = self
            .capability
            .clone()
            .unwrap_or_else(cli::capability_payload);
        self.push_view(View::Info {
            lines: format_capability_payload(&payload),
            scroll: 0,
        });
    }

    fn handle_view_key(&mut self, ev: KeyEvent) -> bool {
        if ev.kind != KeyEventKind::Press {
            return true;
        }
        let top = self.views.len() - 1;
        // During a probe task launched from a detail view, Esc/Ctrl-C
        // cancels the task instead of popping the view.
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
        match ev.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(v) = self.views.get_mut(top) {
                    scroll_by(v, -1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(v) = self.views.get_mut(top) {
                    scroll_by(v, 1);
                }
            }
            KeyCode::PageUp => {
                if let Some(v) = self.views.get_mut(top) {
                    scroll_by(v, -10);
                }
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if let Some(v) = self.views.get_mut(top) {
                    scroll_by(v, 10);
                }
            }
            KeyCode::Home => {
                if let Some(v) = self.views.get_mut(top) {
                    set_scroll(v, 0);
                }
            }
            KeyCode::End => {
                if let Some(v) = self.views.get_mut(top) {
                    set_scroll(v, usize::MAX);
                }
            }
            KeyCode::Char('p') => {
                // Probe this machine — only meaningful from a machine
                // Detail view; ProbeResult/Info are read-only.
                if let Some(View::Detail { machine_id, .. }) = self.views.get(top) {
                    let id = machine_id.clone();
                    self.start_probe(&id);
                }
            }
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.show_help();
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pop_view();
            }
            _ => {}
        }
        true
    }

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        // Console + 1-line status strip (tui-visual-v1 §5): the console
        // renders only while no pushed view is on top; Detail/Info/
        // Help/ProbeResult are chromeless scroll canvases. Mouse hits
        // are recorded only for the console, so a covering canvas can
        // never leak clicks onto stale console chips.
        // Transient op state merges into the console's single status
        // band; pushed view canvases keep their own footer, so the
        // outer row exists only while a view is up AND status is
        // non-empty — exactly one footer at all times (tui-visual-v2
        // shared acceptance).
        let mut status = if self.task_rx.is_some() {
            format!("{}… (esc cancel)", sanitize_display(&self.task_label))
        } else {
            sanitize_display(&self.status_left)
        };
        if !self.task_rx.is_some() && !self.status_right.is_empty() {
            status.push_str("  ");
            status.push_str(&sanitize_display(&self.status_right));
        }
        if let Some(view) = self.views.last() {
            frame.render_widget(Clear, area);
            // One footer: transient op status merges into the canvas
            // footer's hint band — never a second status row (#549 R3-03).
            self.render_view_canvas(frame, area, view, &status);
        } else {
            frame.render_widget(Clear, area);
            self.render_console(frame, area, &status);
        }
    }

    /// v2 console (tui-visual-v2 §2.1/§3.14): four bands — context
    /// strip with identity/counts + surface actions (info / probe /
    /// probe all / refresh, shedding right-to-left), scope strip with
    /// the `/` filter field or honest result scope, body rows via
    /// `render_list_row` (label primary, `id → target` muted, state +
    /// probe badges), status strip with boundary-safe hints and scroll
    /// position. Detail/capability/help/probe-result are chromeless
    /// scroll canvases (§2.5.4).
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect, transient: &str) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let busy = self.task_rx.is_some();
        let ready = matches!(self.phase, Phase::Ready);
        let has_selection = ready && self.list.selected_item_index().is_some();
        let has_machines = !self.items.is_empty();
        let width = bands.context.width;

        // --- context strip: identity · counts + surface actions --------
        let target_label = sanitize_display(&format_target_label(&self.target));
        let count = if ready {
            format!("{} machines", self.items.len())
        } else {
            "loading…".to_string()
        };
        let left = vec![Span::styled(
            format!(" machines — {} · {}", target_label, count),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        let actions = vec![
            RowAction::secondary("info", has_selection),
            RowAction::secondary("probe", has_selection && !busy),
            RowAction::secondary("probe all", ready && has_machines && !busy),
            RowAction::secondary("refresh", !busy),
        ];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        let ctx_hits = [HIT_INFO, HIT_PROBE, HIT_PROBE_ALL, HIT_REFRESH];
        for ((x, w), id) in rects.iter().zip(ctx_hits) {
            self.hits
                .push(id, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
        }

        // --- scope strip: filter field or honest scope ------------------
        let filtering = self.list.is_filtering();
        let query = self.list.filter_query();
        let scope_line = if filtering {
            Line::from(vec![
                Span::styled(" / ", theme.primary),
                Span::styled(format!("{}▏", sanitize_display(&query)), theme.primary),
            ])
        } else {
            let shown = self.list.filtered_len();
            let scope = if query.is_empty() {
                format!("all · {shown}")
            } else {
                format!("filter: {query} · {shown}")
            };
            Line::from(Span::styled(format!(" {scope}"), theme.muted))
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: machine rows -----------------------------------------
        if !ready {
            let lines = self.phase_lines(bands.body.width as usize, bands.body.height as usize);
            frame.render_widget(Paragraph::new(lines), bands.body);
            return;
        }
        let (lines, top, rows) =
            self.list
                .render_rows(bands.body.width, bands.body.height as usize, &theme);
        frame.render_widget(Paragraph::new(lines), bands.body);
        for i in 0..rows {
            self.hits.push(
                HIT_ITEM_BASE + (top + i) as HitId,
                Rect::new(bands.body.x, bands.body.y + i as u16, bands.body.width, 1),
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
                KeyHint::new("j/k", "move"),
                KeyHint::new("enter", "detail"),
                KeyHint::new("?", "help"),
                KeyHint::new("p", "probe"),
                KeyHint::new("a", "probe all"),
                KeyHint::new("i", "info"),
                KeyHint::new("/", "filter"),
                KeyHint::new("r", "refresh"),
            ]
        };
        let shown = self.list.filtered_len();
        let body_h = bands.body.height as usize;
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

    /// Non-Ready phase body lines (loading / error) for the console.
    fn phase_lines(&self, width: usize, height: usize) -> Vec<Line<'static>> {
        let theme = &self.theme;
        let mut lines = match self.phase {
            Phase::Loading => vec![Line::from(Span::styled("loading machines…", theme.muted))],
            Phase::Error => {
                let mut v = vec![Line::from(Span::styled(
                    "failed to load machines",
                    theme.error.add_modifier(Modifier::BOLD),
                ))];
                for l in self.error_text.lines() {
                    v.push(Line::from(Span::styled(
                        clip(&sanitize_display(l), width),
                        theme.error,
                    )));
                }
                v.push(Line::from(Span::styled(
                    "R — retry · Esc — close",
                    theme.muted,
                )));
                v
            }
            Phase::Ready => Vec::new(),
        };
        lines.truncate(height);
        while lines.len() < height {
            lines.push(Line::from(""));
        }
        lines
    }

    /// Chromeless scroll canvas for pushed views (tui-visual-v1 §5):
    /// ` <kind> <title> ` header, wrapped foreground body, muted
    /// `hint … n/m` footer. Detail keeps its `p` probe affordance in
    /// the hint; all views scroll with j/k/pgup/pgdn.
    fn render_view_canvas(
        &self,
        frame: &mut ratatui::Frame,
        area: Rect,
        view: &View,
        transient: &str,
    ) {
        let theme = self.theme.clone();
        let width = area.width as usize;
        let height = area.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let (kind, title, lines, scroll) = match view {
            View::Detail {
                title,
                lines,
                scroll,
                ..
            } => ("detail", title.clone(), lines.clone(), *scroll),
            View::Info { lines, scroll } => (
                "capability",
                "contract & probe taxonomy".to_string(),
                lines.clone(),
                *scroll,
            ),
            View::Help { lines, scroll } => ("help", "keymap".to_string(), lines.clone(), *scroll),
            View::ProbeResult {
                title,
                lines,
                scroll,
                ..
            } => ("probe", title.clone(), lines.clone(), *scroll),
        };
        let wrapped = wrap_view_lines(&lines, width.saturating_sub(1).max(1));
        let body_h = height.saturating_sub(2).max(1);
        let max_scroll = wrapped.len().saturating_sub(body_h);
        let scroll = scroll.min(max_scroll);

        let mut out: Vec<Line<'static>> = Vec::new();
        // Header: ` <kind> ` primary tag + bold clipped title.
        let tag = format!(" {kind} ");
        let tag_w = UnicodeWidthStr::width(tag.as_str());
        let title_text = sanitize_display(&ellipsize(&title, width.saturating_sub(tag_w + 2)));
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
        // Footer: hint left (clipped to leave room), position right.
        let pos = if wrapped.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", scroll + 1, wrapped.len())
        };
        let pos_w = UnicodeWidthStr::width(pos.as_str());
        let mut hint_text = if matches!(view, View::Detail { .. }) {
            " j/k/pgup/pgdn scroll · p probe this machine · esc back ".to_string()
        } else {
            " j/k/pgup/pgdn scroll · esc back ".to_string()
        };
        if !transient.is_empty() {
            hint_text = format!(" {} ·{}", transient.trim(), hint_text);
        }
        let hint = clip(&hint_text, width.saturating_sub(pos_w + 2));
        let hint_w = UnicodeWidthStr::width(hint.as_str());
        let fgap = width.saturating_sub(hint_w + pos_w + 1);
        out.push(Line::from(vec![
            Span::styled(hint, theme.muted),
            Span::raw(" ".repeat(fgap)),
            Span::styled(pos, theme.muted),
        ]));
        out.truncate(height);
        frame.render_widget(Paragraph::new(out), area);
    }
}

fn wrap_view_lines(lines: &[String], width: usize) -> Vec<String> {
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

fn scroll_by(view: &mut View, delta: isize) {
    let scroll = match view {
        View::Detail { scroll, .. }
        | View::Info { scroll, .. }
        | View::Help { scroll, .. }
        | View::ProbeResult { scroll, .. } => scroll,
    };
    *scroll = scroll.saturating_add_signed(delta);
}

fn set_scroll(view: &mut View, v: usize) {
    let scroll = match view {
        View::Detail { scroll, .. }
        | View::Info { scroll, .. }
        | View::Help { scroll, .. }
        | View::ProbeResult { scroll, .. } => scroll,
    };
    *scroll = if v == usize::MAX { usize::MAX / 2 } else { v };
}

/// Run the probe domain path in-process (same functions the CLI uses),
/// recording last-known metadata. Returns the `probe` command payload.
fn run_probe_domain(
    selector: &str,
    target: &HerdrTarget,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Value, String> {
    let (probes, completed) = if selector == "--all" {
        remote::probe_all_machines(Some(target), cancel).map_err(|e| error_line(&e))?
    } else {
        (
            vec![remote::probe_machine(selector, Some(target), cancel)
                .map_err(|e| error_line(&e))?],
            true,
        )
    };
    // A cancelled/partial run must not persist last-known metadata or
    // render as a successful probe (tui-v1 §5 items 7–8; the retired TS
    // path killed the CLI child, so nothing was recorded either).
    if !completed {
        return Err("cancelled: probe cancelled before completion".to_string());
    }
    let mut results = Vec::new();
    for probe in &probes {
        crate::state::record_probe(probe).map_err(|e| format!("state_error: {e}"))?;
        results.push(serde_json::to_value(probe).unwrap_or(Value::Null));
    }
    Ok(json!({
        "contract": crate::model::CONTRACT,
        "command": "probe",
        "total": results.len(),
        "results": results,
        "state_file": crate::state::state_file_path().to_string_lossy(),
        "generated_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
    }))
}

// --- entrypoint --------------------------------------------------------------------

const USAGE: &str = "usage: machines tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)\n";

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

fn run_main() -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    // Capability document for the info view (offline; fail soft — the
    // list itself reports reachability honestly).
    let capability = Some(cli::capability_payload());

    let mut app = MachinesApp::new(target.clone(), capability);

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("machines-tui: could not enable raw mode");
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
            // Raw mode + alternate screen are already active — restore
            // before exiting (same pattern as the inbox TUI).
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("machines-tui: {err}");
            return 1;
        }
    };

    let result = (|| -> io::Result<()> {
        loop {
            app.poll_tasks();
            terminal.draw(|frame| {
                let area = frame.area();
                app.render(frame, area);
            })?;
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

    match result {
        Ok(()) => {
            let _ = writeln!(io::stderr(), "machines tui exited");
            0
        }
        Err(err) => {
            eprintln!("machines-tui: {err}");
            1
        }
    }
}

/// `machines tui ...` entrypoint; returns the process exit code.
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
            socket_path: None,
            session: Some("tui-test".to_string()),
        }
    }

    fn machine(id: &str, label: &str, target: &str, enabled: bool) -> MachineItem {
        MachineItem {
            machine: MachineView {
                id: id.to_string(),
                label: label.to_string(),
                target: target.to_string(),
                session: "tui-test".to_string(),
                enabled,
                selected: None,
            },
            last_probe: None,
        }
    }

    fn probed(item: &mut MachineItem, state: &str) {
        item.last_probe = Some(ProbeView {
            state: state.to_string(),
            probed_at: "2025-01-01T00:00:00Z".to_string(),
            reachable: Some(state == "ok"),
            server_version: None,
            protocol: None,
            plugin_surface: "none".to_string(),
            plugin_surface_error: None,
            error_kind: None,
            error: None,
            plugins: None,
        });
    }

    fn app_with(items: Vec<MachineItem>) -> MachinesApp {
        let mut app = MachinesApp {
            target: target(),
            capability: None,
            items: items.clone(),
            list: SelectList::new("no saved machines"),
            phase: Phase::Ready,
            error_text: String::new(),
            views: Vec::new(),
            status_left: String::new(),
            status_right: String::new(),
            theme: Theme::for_terminal(),
            task_rx: None,
            task_cancel: None,
            task_started: None,
            task_label: String::new(),
            hits: HitMap::new(),
        };
        let theme = app.theme.clone();
        app.list.set_items(&items, &theme);
        app
    }

    fn render_app(app: &mut MachinesApp, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| app.render(f, f.area())).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn health_badge_and_endpoint_secondary() {
        let mut healthy = machine("m-aaaabbbbcccc", "Alpha", "local-mac", true);
        probed(&mut healthy, "ok");
        let mut degraded = machine("m-ddddeeeeffff", "Bravo", "build-box", true);
        probed(&mut degraded, "unreachable");
        let disabled = machine("m-111122223333", "Charlie", "old-vps", false);
        let app = app_with(vec![healthy, degraded, disabled]);
        let mut app = app;
        let buf = render_app(&mut app, 120, 30);
        let text = area_text(&buf, buf.area).join("\n");
        for needle in ["✓ healthy", "▲ unreachable", "○ disabled"] {
            assert!(text.contains(needle), "missing health badge {needle}");
        }
        // Endpoint is the muted secondary; machine ids stay in detail.
        assert!(text.contains("local-mac"), "endpoint secondary missing");
        assert!(
            !text.contains("m-aaaabbbbcccc"),
            "machine id leaked into console"
        );
    }

    #[test]
    fn narrow_keeps_name_and_health() {
        let mut degraded = machine("m-ddddeeeeffff", "Bravo Build Box", "build-box", true);
        probed(&mut degraded, "unreachable");
        let mut app = app_with(vec![degraded]);
        let buf = render_app(&mut app, 40, 16);
        let text = area_text(&buf, buf.area).join("\n");
        assert!(
            text.contains("Bravo Build Box"),
            "name starved at 40 cols:\n{text}"
        );
        assert!(text.contains("unreachable"), "health badge shed before name");
    }

    #[test]
    fn transient_status_merges_into_single_footer() {
        let mut healthy = machine("m-aaaabbbbcccc", "Alpha", "local-mac", true);
        probed(&mut healthy, "ok");
        let mut app = app_with(vec![healthy]);
        app.status_left = "probe all finished".to_string();
        let buf = render_app(&mut app, 100, 30);
        let text = area_text(&buf, buf.area).join("\n");
        // Exactly one footer: transient status leads the hint strip —
        // no second status row may appear.
        let hint_rows: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("j/k move"))
            .collect();
        assert_eq!(hint_rows.len(), 1, "duplicate footer rows:\n{text}");
        assert!(
            hint_rows[0].contains("probe all finished"),
            "transient status missing from footer: {}",
            hint_rows[0]
        );
    }

    #[test]
    fn footer_keeps_help_token_at_narrow_widths() {
        for width in [40u16, 48, 60] {
            let mut healthy = machine("m-aaaabbbbcccc", "Alpha", "local-mac", true);
            probed(&mut healthy, "ok");
            let mut app = app_with(vec![healthy]);
            let buf = render_app(&mut app, width, 24);
            let footer = row_text(&buf, 23, 0, width);
            assert!(footer.contains("? help"), "w{width}: {footer}");
            assert!(!footer.contains("p probe selected"), "w{width}: {footer}");
        }
    }

    #[test]
    fn never_probed_is_muted_not_disabled() {
        let mut app = app_with(vec![machine("m-aaaabbbbcccc", "Alpha", "local-mac", true)]);
        let buf = render_app(&mut app, 80, 24);
        let (x, y) = find_text(&buf, "never probed").expect("never probed badge");
        let style = cell_style(&buf, x, y).expect("badge cell");
        assert_ne!(style.fg, app.theme.disabled.fg);
        assert!(!style.add_modifier.contains(Modifier::DIM));
    }
}
