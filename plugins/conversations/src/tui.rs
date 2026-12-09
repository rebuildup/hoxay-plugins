//! rebuildup.conversations interactive TUI (contract `herdr-plugins.tui/v1`,
//! ADR-0031/0032/0033/0038, program #228 ticket #244, panel rollout #401).
//! Rust port of `plugins/conversations/src/tui.ts` (retired; git history
//! preserves it).
//!
//! Surfaces the read contract (`sessions` / `history` / `search` /
//! `show`) as a browsable terminal UI plus an explicit, confirm-gated
//! `index` re-run. All data flows through this plugin's own domain
//! command cores (`cli::run_domain`) — the same public surface agents
//! and external clients use; the TUI never reads state files or PTY
//! text directly and never respawns itself.
//!
//! Safety contract highlights:
//! - opening performs reads only; `index` runs only via `i` + confirm
//!   (mutation_commands gating from `capability`)
//! - untrusted transcript text is rendered through hoxay-tui's
//!   sanitizer (no CSI/OSC injection)
//! - honest empty/missing/unavailable states; non-TTY gets a plain notice
//!
//! Entrypoints (herdr-plugin.toml):
//!   `conversations tui main`   — pane entrypoint (the UI)
//!   `conversations tui --open` — action: opens the `main` pane via
//!                                `plugin.pane.open` (HERDR_BIN_PATH)
//!                                and returns promptly

use std::collections::HashSet;
use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Terminal;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

// Shared safety helpers (ADR-0036): every untrusted string that can
// reach the renderer goes through `sanitize_display` first.
use hoxay_tui::console::{
    console_bands, context_strip, fit_hint_text as fit_console_hint_text, render_list_row,
    resize_hint, Badge, ListRow, RowAction,
};
use hoxay_tui::elements::{button, dialog_footer, dialog_header, ButtonKind, HitMap};
use hoxay_tui::safety::{bound_text, sanitize_display};
use hoxay_tui::shell;
use hoxay_tui::text::{ellipsize, wrap_text};
use hoxay_tui::theme::Theme;

const PLUGIN_ID: &str = "rebuildup.conversations";
const ENTRYPOINT_ID: &str = "main";
const HERDR_BIN: &str = "herdr";

// --- CLI bridge -----------------------------------------------------------------

/// Result of one in-process domain invocation (mirrors TS `CliResult`).
struct CliResult {
    ok: bool,
    data: Option<Value>,
    error: Option<String>,
}

/// Run one domain command in-process — the same `cmd_*` cores the CLI
/// dispatches to. No self-respawn: reads share this process's view of
/// state and the pinned herdr session/socket targeting from the pane
/// environment. `index` is reachable only behind the confirm gate.
fn run_cli(args: &[String]) -> CliResult {
    match crate::cli::run_domain(args) {
        Ok(payload) => CliResult {
            ok: true,
            data: Some(payload),
            error: None,
        },
        Err(e) => CliResult {
            ok: false,
            data: None,
            error: Some(e.message),
        },
    }
}

// --- payload → view models -------------------------------------------------------

#[derive(Clone)]
struct SessionEntry {
    key: String,
    /// Human session title when the provider reports one (§3.7.1).
    title: Option<String>,
    provider: String,
    session_id: String,
    status: String,
    error: Option<String>,
    stale: bool,
    stale_reason: Option<String>,
    event_count: f64,
    turn_count: f64,
    last_event_at: Option<String>,
    cwd: Option<String>,
    transcript_present: bool,
}

fn str_field(v: Option<&Value>) -> Option<String> {
    v.and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn num_field(v: Option<&Value>) -> f64 {
    v.and_then(|n| n.as_f64()).unwrap_or(0.0)
}

/// `sessions` command payload → selectable entries (order preserved).
fn session_entries(payload: &Value) -> Vec<SessionEntry> {
    let mut out = Vec::new();
    let Some(list) = payload.get("sessions").and_then(|v| v.as_array()) else {
        return out;
    };
    for raw in list {
        let Some(s) = raw.as_object() else { continue };
        let get = |k: &str| s.get(k);
        let Some(key) = str_field(get("key")) else {
            continue;
        };
        let identity_cwd = get("identity")
            .and_then(|i| i.get("cwd"))
            .and_then(|c| c.as_str())
            .map(|c| c.to_string());
        out.push(SessionEntry {
            key,
            title: str_field(get("title")).or_else(|| str_field(get("label"))),
            provider: str_field(get("provider")).unwrap_or_else(|| "unknown".to_string()),
            session_id: str_field(get("session_id"))
                .unwrap_or_else(|| str_field(get("key")).unwrap_or_default()),
            status: str_field(get("status")).unwrap_or_else(|| "unknown".to_string()),
            error: str_field(get("error")),
            stale: get("stale").and_then(|v| v.as_bool()) == Some(true),
            stale_reason: str_field(get("stale_reason")),
            event_count: num_field(get("event_count")),
            turn_count: num_field(get("turn_count")),
            last_event_at: str_field(get("last_event_at")),
            cwd: str_field(get("cwd")).or(identity_cwd),
            transcript_present: get("transcript_present")
                .and_then(|v| v.as_bool())
                .unwrap_or(true),
        });
    }
    out
}

/// One row in a paged event browser (history or search result).
#[derive(Clone)]
struct EventRow {
    session_key: String,
    event: Value,
}

struct EventPage {
    rows: Vec<EventRow>,
    next_cursor: Option<String>,
    has_more: bool,
    /// Honest caveats (malformed lines, duplicates, selector notes).
    notes: Vec<String>,
}

fn event_from_json(raw: Option<&Value>) -> Option<Value> {
    raw.filter(|e| e.get("type").and_then(|t| t.as_str()).is_some())
        .cloned()
}

/// `history` command payload → EventPage.
fn history_page(payload: &Value) -> EventPage {
    let mut notes: Vec<String> = Vec::new();
    let page = payload.get("page").cloned().unwrap_or(Value::Null);
    let malformed = num_field(page.get("malformed_lines"));
    let dups = num_field(page.get("duplicates_skipped"));
    if malformed > 0.0 {
        notes.push(format!("{} malformed line(s) skipped", malformed as u64));
    }
    if dups > 0.0 {
        notes.push(format!("{} duplicate event(s) skipped", dups as u64));
    }
    if let Some(note) = str_field(payload.get("selector_note")) {
        notes.push(format!("note: {}", note));
    }
    if let Some(hint) = str_field(payload.get("hint")) {
        notes.push(hint);
    }
    let session_key =
        str_field(payload.get("session").and_then(|s| s.get("key"))).unwrap_or_default();
    if let Some(err) = str_field(payload.get("session").and_then(|s| s.get("error"))) {
        notes.push(format!("session: {}", err));
    }
    let rows = payload
        .get("events")
        .and_then(|v| v.as_array())
        .map(|events| {
            events
                .iter()
                .filter_map(|e| event_from_json(Some(e)))
                .map(|event| EventRow {
                    session_key: session_key.clone(),
                    event,
                })
                .collect()
        })
        .unwrap_or_default();
    EventPage {
        rows,
        next_cursor: str_field(page.get("next_cursor")),
        has_more: page.get("has_more").and_then(|v| v.as_bool()) == Some(true),
        notes,
    }
}

/// `search` command payload → EventPage (next_cursor is opaque).
fn search_page(payload: &Value) -> EventPage {
    let mut notes: Vec<String> = Vec::new();
    let page = payload.get("page").cloned().unwrap_or(Value::Null);
    let malformed = num_field(page.get("malformed_lines"));
    let dups = num_field(page.get("duplicates_skipped"));
    let restarted = page
        .get("restarted_sessions")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if malformed > 0.0 {
        notes.push(format!("{} malformed line(s) skipped", malformed as u64));
    }
    if dups > 0.0 {
        notes.push(format!("{} duplicate event(s) skipped", dups as u64));
    }
    if restarted > 0 {
        notes.push(format!("{} session(s) restarted during scan", restarted));
    }
    if let Some(note) = str_field(payload.get("selector_note")) {
        notes.push(format!("note: {}", note));
    }
    if let Some(hint) = str_field(payload.get("hint")) {
        notes.push(hint);
    }
    let rows = payload
        .get("results")
        .and_then(|v| v.as_array())
        .map(|results| {
            results
                .iter()
                .filter_map(|r| {
                    let event = event_from_json(r.get("event"))?;
                    Some(EventRow {
                        session_key: str_field(r.get("session_key")).unwrap_or_default(),
                        event,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let has_more = page.get("has_more").and_then(|v| v.as_bool()) == Some(true);
    EventPage {
        rows,
        next_cursor: if has_more {
            str_field(page.get("next_cursor"))
        } else {
            None
        },
        has_more,
        notes,
    }
}

// --- formatting -------------------------------------------------------------------

/// `clip` equivalent: truncate to a display-cell budget, appending `…`.
fn clip(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= width {
        return text.to_string();
    }
    if width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

fn ts_short(ts: Option<&str>) -> String {
    let Some(ts) = ts else {
        return "----".to_string();
    };
    // ISO-8601 → "MM-DD HH:MM" (fixed-shape provider data).
    let b = ts.as_bytes();
    if b.len() >= 16
        && b[4] == b'-'
        && b[7] == b'-'
        && (b[10] == b'T' || b[10] == b' ')
        && b[13] == b':'
    {
        return format!(
            "{}-{} {}:{}",
            &ts[5..7],
            &ts[8..10],
            &ts[11..13],
            &ts[14..16]
        );
    }
    bound_text(ts, 16)
}

fn event_field_str<'a>(event: &'a Value, key: &str) -> Option<&'a str> {
    event.get(key).and_then(|v| v.as_str())
}

fn event_preview(event: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(t) = event_field_str(event, "text") {
        if !t.is_empty() {
            parts.push(t.to_string());
        }
    }
    if let Some(t) = event_field_str(event, "tool_name") {
        parts.push(format!("[tool:{}]", t));
    }
    if let Some(t) = event_field_str(event, "subtype") {
        parts.push(format!("[{}]", t));
    }
    if let Some(t) = event_field_str(event, "model") {
        parts.push(format!("<{}>", t));
    }
    if event.get("is_error").and_then(|v| v.as_bool()) == Some(true) {
        parts.push("(error)".to_string());
    }
    let joined = parts.join(" ");
    let joined: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if joined.is_empty() {
        event_field_str(event, "event_id").unwrap_or("").to_string()
    } else {
        joined
    }
}

/// Detail lines for one event (read-only inspection; sanitized at render).
fn event_detail_lines(row: &EventRow) -> Vec<String> {
    let e = &row.event;
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "type:        {}",
        event_field_str(e, "type").unwrap_or("")
    ));
    lines.push(format!(
        "event_id:    {}",
        event_field_str(e, "event_id").unwrap_or("")
    ));
    if !row.session_key.is_empty() {
        lines.push(format!("session:     {}", row.session_key));
    }
    if let Some(t) = e.get("turn_index").filter(|v| !v.is_null()) {
        lines.push(format!("turn:        {}", t));
    }
    let ts = event_field_str(e, "timestamp").unwrap_or("(none)");
    lines.push(format!("timestamp:   {}", ts));
    if e.get("sidechain").and_then(|v| v.as_bool()) == Some(true) {
        lines.push("sidechain:   true".to_string());
    }
    if let Some(m) = event_field_str(e, "model") {
        lines.push(format!("model:       {}", m));
    }
    if let Some(v) = event_field_str(e, "tool_use_id") {
        lines.push(format!("tool_use_id: {}", v));
    }
    if let Some(v) = event_field_str(e, "tool_name") {
        lines.push(format!("tool_name:   {}", v));
    }
    if let Some(v) = e.get("is_error").filter(|v| !v.is_null()) {
        lines.push(format!("is_error:    {}", v));
    }
    if let Some(v) = event_field_str(e, "subtype") {
        lines.push(format!("subtype:     {}", v));
    }
    if let Some(u) = e.get("usage").filter(|v| v.is_object()) {
        let g = |k: &str| num_field(u.get(k));
        let mut line = format!(
            "usage:       in={} out={} cache_read={} cache_write={}",
            g("input_tokens") as u64,
            g("output_tokens") as u64,
            g("cache_read_input_tokens") as u64,
            g("cache_creation_input_tokens") as u64,
        );
        if u.get("thinking_tokens").is_some() {
            line.push_str(&format!(" thinking={}", g("thinking_tokens") as u64));
        }
        lines.push(line);
    }
    if let Some(c) = e.get("cost_usd").filter(|v| !v.is_null()) {
        lines.push(format!("cost_usd:    {}", c));
    }
    if let Some(text) = event_field_str(e, "text") {
        if !text.is_empty() {
            lines.push(String::new());
            lines.push("text:".to_string());
            lines.push(bound_text(text, 8000));
            if e.get("text_truncated").and_then(|v| v.as_bool()) == Some(true) {
                lines.push("(truncated)".to_string());
            }
        }
    }
    if let Some(tool_input) = e.get("tool_input").filter(|v| !v.is_null()) {
        let rendered =
            serde_json::to_string_pretty(tool_input).unwrap_or_else(|_| tool_input.to_string());
        lines.push(String::new());
        lines.push("tool_input:".to_string());
        lines.push(bound_text(&rendered, 4000));
        if e.get("input_truncated").and_then(|v| v.as_bool()) == Some(true) {
            lines.push("(truncated)".to_string());
        }
    }
    lines
}

fn short_id(id: &str) -> String {
    if id.chars().count() > 12 {
        let prefix: String = id.chars().take(8).collect();
        format!("{}…", prefix)
    } else {
        id.to_string()
    }
}

// --- paged event browser ---------------------------------------------------------

/// Which domain command feeds this event browser.
enum Loader {
    /// `history --session-id KEY --limit 200 [--cursor C]`
    History { session_key: String },
    /// `search QUERY --limit 200 [--cursor C]`
    Search { query: String },
}

impl Loader {
    fn args(&self, cursor: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = match self {
            Loader::History { session_key } => vec![
                "history".to_string(),
                "--session-id".to_string(),
                session_key.clone(),
                "--limit".to_string(),
                "200".to_string(),
            ],
            Loader::Search { query } => vec![
                "search".to_string(),
                query.clone(),
                "--limit".to_string(),
                "200".to_string(),
            ],
        };
        if let Some(c) = cursor {
            args.push("--cursor".to_string());
            args.push(c.to_string());
        }
        args
    }
}

/// Scrollable, paged event list shared by `history` (per session) and
/// `search` (cross-session). Read-only; `n`/`p` page through opaque
/// cursors, `enter` opens a sanitized detail view.
struct EventList {
    title: String,
    empty_text: String,
    loader: Loader,
    /// Cursor stack: index 0 is the first page (no cursor).
    cursors: Vec<Option<String>>,
    pos: usize,
    rows: Vec<EventRow>,
    notes: Vec<String>,
    has_more: bool,
    next_cursor: Option<String>,
    error: Option<String>,
    scroll: usize,
    /// Fixed session-meta lines rendered under the canvas header —
    /// counters/paths live here (detail), not on the console row.
    meta: Vec<String>,
}

impl EventList {
    fn new(title: String, empty_text: String, loader: Loader) -> Self {
        let mut list = EventList {
            title,
            empty_text,
            loader,
            cursors: vec![None],
            pos: 0,
            rows: Vec::new(),
            notes: Vec::new(),
            has_more: false,
            next_cursor: None,
            error: None,
            scroll: 0,
            meta: Vec::new(),
        };
        list.refresh();
        list
    }

    /// (Re)load the current page.
    fn refresh(&mut self) {
        self.error = None;
        let cursor = self.cursors.get(self.pos).cloned().flatten();
        let res = run_cli(&self.loader.args(cursor.as_deref()));
        match res {
            CliResult {
                ok: true,
                data: Some(payload),
                ..
            } => {
                let page = match &self.loader {
                    Loader::History { .. } => history_page(&payload),
                    Loader::Search { .. } => search_page(&payload),
                };
                self.rows = page.rows;
                self.notes = page.notes;
                self.has_more = page.has_more;
                self.next_cursor = page.next_cursor;
                self.scroll = 0;
            }
            other => {
                self.error = Some(other.error.unwrap_or_else(|| "load failed".to_string()));
                self.rows = Vec::new();
                self.notes = Vec::new();
                self.has_more = false;
                self.next_cursor = None;
            }
        }
    }

    fn goto(&mut self, delta: isize) {
        let next = self.pos as isize + delta;
        if next < 0 || next as usize >= self.cursors.len() {
            return;
        }
        self.pos = next as usize;
        self.refresh();
    }

    fn next_page(&mut self) {
        if !self.has_more {
            return;
        }
        let Some(cursor) = self.next_cursor.clone() else {
            return;
        };
        self.cursors.truncate(self.pos + 1);
        self.cursors.push(Some(cursor));
        self.pos += 1;
        self.refresh();
    }
}

// --- app state --------------------------------------------------------------------

#[derive(Clone, PartialEq)]
enum ViewState {
    Loading,
    Error(String),
    Ready,
}

enum Screen {
    /// Session console (tui-surfaces/v2 §3 — always rendered).
    Sessions,
    /// Paged event browser (history or search) — `expanded` overlay.
    Events(EventList),
    /// Scrollable read-only detail — `expanded` overlay.
    Detail {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    /// Search query input — modal overlay.
    Prompt {
        draft: String,
    },
    /// Confirm-gated `index` re-run — modal overlay.
    ConfirmIndex,
    Help,
}

// Hit ids (tui-surfaces/v2 §5): header chips, console session rows,
// events-overlay rows, modal buttons.
const HIT_SEARCH: u32 = 1;
const HIT_INDEX: u32 = 2;
const HIT_REFRESH: u32 = 3;
/// `HIT_ITEM_BASE + filtered position` — console session rows.
const HIT_ITEM_BASE: u32 = 100;
/// `HIT_EVENTS_ITEM_BASE + absolute row index` — events overlay rows.
const HIT_EVENTS_ITEM_BASE: u32 = 4_000;
const HIT_MODAL_YES: u32 = 9_000;
const HIT_MODAL_NO: u32 = 9_001;

struct App {
    screen: Screen,
    // sessions state
    entries: Vec<SessionEntry>,
    state: ViewState,
    cursor: usize,
    scroll_top: usize,
    filter_mode: bool,
    filter_draft: String,
    query: String,
    notice: String,
    caps_ok: bool,
    mutation_commands: HashSet<String>,
    caps_error: Option<String>,
    /// Hit regions recorded during the last frame (tui-surfaces/v2 §5).
    hits: HitMap,
    theme: Theme,
}

impl App {
    fn new() -> Self {
        App {
            screen: Screen::Sessions,
            entries: Vec::new(),
            state: ViewState::Loading,
            cursor: 0,
            scroll_top: 0,
            filter_mode: false,
            filter_draft: String::new(),
            query: String::new(),
            notice: String::new(),
            caps_ok: false,
            mutation_commands: HashSet::new(),
            caps_error: None,
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        }
    }

    fn filtered(&self) -> Vec<&SessionEntry> {
        self.entries
            .iter()
            .filter(|e| session_matches(e, &self.query))
            .collect()
    }

    fn clamp_cursor(&mut self) {
        let n = self.filtered().len();
        if self.cursor >= n {
            self.cursor = n.saturating_sub(1);
        }
    }

    fn current(&self) -> Option<&SessionEntry> {
        self.filtered().get(self.cursor).copied()
    }

    /// Boot: capability gate + sessions load (reads only).
    fn boot(&mut self) {
        let caps = run_cli(&["capability".to_string()]);
        match caps {
            CliResult {
                ok: true,
                data: Some(data),
                ..
            } => {
                let cmds = data
                    .get("mutation_commands")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.as_str().map(|s| s.to_string()))
                            .collect::<HashSet<_>>()
                    })
                    .unwrap_or_default();
                self.caps_ok = true;
                self.mutation_commands = cmds;
                self.caps_error = None;
            }
            other => {
                self.caps_ok = false;
                self.caps_error = Some(
                    other
                        .error
                        .unwrap_or_else(|| "capability unavailable".to_string()),
                );
            }
        }
        self.reload();
    }

    fn reload(&mut self) {
        self.notice = String::new();
        let res = run_cli(&["sessions".to_string()]);
        match res {
            CliResult {
                ok: true,
                data: Some(data),
                ..
            } => {
                self.entries = session_entries(&data);
                self.state = ViewState::Ready;
                self.clamp_cursor();
            }
            other => {
                self.state =
                    ViewState::Error(other.error.unwrap_or_else(|| "sessions failed".to_string()));
            }
        }
    }

    fn open_session(&mut self, entry: &SessionEntry) {
        let key = entry.key.clone();
        let mut list = EventList::new(
            format!("history — {}", session_label(entry)),
            format!("no events for {} (status: {})", key, entry.status),
            Loader::History {
                session_key: key.clone(),
            },
        );
        // §3.7.1: counters/transcript/cwd live in the detail canvas,
        // not on the console row.
        list.meta = vec![
            format!("session: {}", key),
            session_detail(entry),
        ];
        self.screen = Screen::Events(list);
    }

    fn search(&mut self) {
        self.screen = Screen::Prompt {
            draft: String::new(),
        };
    }

    fn submit_search(&mut self, query: String) {
        let q = query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.screen = Screen::Events(EventList::new(
            format!("search — \"{}\"", q),
            format!("no matches for \"{}\"", q),
            Loader::Search { query: q },
        ));
    }

    /// `i` — capability-gated, confirm-gated `index` re-run.
    fn reindex(&mut self) {
        if !self.caps_ok {
            self.notice = format!(
                "reindex unavailable: capability check failed ({})",
                self.caps_error
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string())
            );
            return;
        }
        if !self.mutation_commands.contains("index") {
            self.notice = "reindex unavailable: 'index' not in mutation_commands".to_string();
            return;
        }
        self.screen = Screen::ConfirmIndex;
    }

    fn run_index(&mut self) {
        self.notice = "indexing…".to_string();
        let res = run_cli(&["index".to_string()]);
        match res {
            CliResult {
                ok: true,
                data: Some(data),
                ..
            } => {
                let indexed = num_field(data.get("sessions_indexed")) as u64;
                let appended = num_field(data.get("events_appended")) as u64;
                let skipped = data
                    .get("skipped")
                    .and_then(|v| v.as_array())
                    .map(|a| a.len())
                    .unwrap_or(0);
                self.notice = format!(
                    "indexed {} session(s), {} event(s) appended, {} skipped",
                    indexed, appended, skipped
                );
            }
            other => {
                self.notice = format!(
                    "index failed: {}",
                    other.error.unwrap_or_else(|| "unknown".to_string())
                );
            }
        }
        self.reload();
    }

    /// Wheel-style cursor move on the sessions console.
    fn nudge_sessions(&mut self, delta: isize) {
        let n = self.filtered().len();
        if n == 0 {
            return;
        }
        let next = self.cursor as isize + delta;
        self.cursor = next.clamp(0, n as isize - 1) as usize;
    }

    // --- mouse + hit dispatch (tui-surfaces/v2 §5) -------------------------------

    /// Mouse handling: wheel scrolls the top overlay (or the console
    /// cursor when it is on top); click dispatches the topmost hit
    /// region recorded during the last frame. Modal regions sit above
    /// everything, so clicks while a modal is open only reach modal
    /// hit ids — the console beneath is click-through-safe.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if matches!(
                    self.screen,
                    Screen::Prompt { .. } | Screen::ConfirmIndex | Screen::Help
                ) {
                    return;
                }
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match &mut self.screen {
                    Screen::Detail { scroll, .. } => {
                        *scroll = (*scroll as isize + delta).max(0) as usize;
                    }
                    Screen::Events(list) => {
                        list.scroll = (list.scroll as isize + delta).max(0) as usize;
                    }
                    Screen::Sessions => self.nudge_sessions(delta),
                    _ => {}
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                if matches!(
                    self.screen,
                    Screen::Prompt { .. } | Screen::ConfirmIndex | Screen::Help
                ) {
                    if id >= HIT_MODAL_YES {
                        self.dispatch_modal_hit(id);
                    }
                    return;
                }
                self.dispatch_hit(id);
            }
            _ => {}
        }
    }

    /// Dispatch a console/overlay hit id (mouse click).
    fn dispatch_hit(&mut self, id: u32) {
        match id {
            HIT_SEARCH => self.search(),
            HIT_INDEX => self.reindex(),
            HIT_REFRESH => self.reload(),
            _ if (HIT_ITEM_BASE..HIT_EVENTS_ITEM_BASE).contains(&id) => {
                let pos = (id - HIT_ITEM_BASE) as usize;
                let n = self.filtered().len();
                if n > 0 {
                    self.cursor = pos.min(n - 1);
                }
            }
            _ if (HIT_EVENTS_ITEM_BASE..HIT_MODAL_YES).contains(&id) => {
                if let Screen::Events(list) = &mut self.screen {
                    list.scroll = (id - HIT_EVENTS_ITEM_BASE) as usize;
                }
            }
            _ => {}
        }
    }

    /// Dispatch a modal hit id: confirm buttons only.
    fn dispatch_modal_hit(&mut self, id: u32) {
        if !matches!(self.screen, Screen::ConfirmIndex) {
            return;
        }
        match id {
            HIT_MODAL_YES => {
                self.screen = Screen::Sessions;
                self.run_index();
            }
            HIT_MODAL_NO => {
                self.screen = Screen::Sessions;
                self.notice = "cancelled".to_string();
            }
            _ => {}
        }
    }

    // --- key handling ---------------------------------------------------------

    /// Returns true when the key was consumed (app keeps running).
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != event::KeyEventKind::Press {
            return true;
        }
        if matches!(self.screen, Screen::Events(_)) {
            return self.handle_events_key(key);
        }
        match &mut self.screen {
            Screen::Sessions => self.handle_sessions_key(key),
            Screen::Events(_) => true, // handled before the match
            Screen::Detail { scroll, lines, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                    self.screen = Screen::Sessions;
                    true
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *scroll = (*scroll + 1).min(lines.len().saturating_sub(1));
                    true
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *scroll = scroll.saturating_sub(1);
                    true
                }
                KeyCode::PageDown | KeyCode::Char(' ') => {
                    *scroll = (*scroll + 10).min(lines.len().saturating_sub(1));
                    true
                }
                KeyCode::PageUp => {
                    *scroll = scroll.saturating_sub(10);
                    true
                }
                KeyCode::Home => {
                    *scroll = 0;
                    true
                }
                KeyCode::End => {
                    *scroll = lines.len().saturating_sub(1);
                    true
                }
                _ => false,
            },
            Screen::Prompt { draft } => match key.code {
                KeyCode::Esc => {
                    self.screen = Screen::Sessions;
                    true
                }
                KeyCode::Enter => {
                    let q = draft.clone();
                    self.screen = Screen::Sessions;
                    self.submit_search(q);
                    true
                }
                KeyCode::Backspace => {
                    draft.pop();
                    true
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    draft.push(c);
                    true
                }
                _ => true,
            },
            Screen::ConfirmIndex => match key.code {
                KeyCode::Esc => {
                    self.screen = Screen::Sessions;
                    self.notice = "cancelled".to_string();
                    true
                }
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.screen = Screen::Sessions;
                    self.run_index();
                    true
                }
                _ => true, // swallow other keys while confirming
            },
            Screen::Help => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter | KeyCode::Char('?') => {
                    self.screen = Screen::Sessions;
                    true
                }
                _ => false,
            },
        }
    }

    fn handle_sessions_key(&mut self, key: KeyEvent) -> bool {
        // Filter draft mode gets first refusal.
        if self.filter_mode {
            match key.code {
                KeyCode::Esc => {
                    self.filter_mode = false;
                    self.filter_draft.clear();
                }
                KeyCode::Enter => {
                    self.query = self.filter_draft.clone();
                    self.filter_mode = false;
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

        let list = self.filtered();
        let n = list.len();
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => false, // quit
            KeyCode::Char('?') => {
                self.screen = Screen::Help;
                true
            }
            KeyCode::Char('/') => {
                self.filter_mode = true;
                self.filter_draft.clear();
                true
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if n > 0 {
                    self.cursor = (self.cursor + 1).min(n - 1);
                }
                true
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                true
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if n > 0 {
                    self.cursor = (self.cursor + 10).min(n - 1);
                }
                true
            }
            KeyCode::PageUp => {
                self.cursor = self.cursor.saturating_sub(10);
                true
            }
            KeyCode::Home => {
                self.cursor = 0;
                true
            }
            KeyCode::End => {
                if n > 0 {
                    self.cursor = n - 1;
                }
                true
            }
            KeyCode::Enter => {
                if let Some(entry) = self.current() {
                    let entry = entry.clone();
                    self.open_session(&entry);
                }
                true
            }
            KeyCode::Char('s') => {
                self.search();
                true
            }
            KeyCode::Char('i') => {
                self.reindex();
                true
            }
            KeyCode::Char('r') => {
                self.reload();
                true
            }
            _ => true, // swallow unbound keys on the main screen
        }
    }

    fn handle_events_key(&mut self, key: KeyEvent) -> bool {
        // What to do after releasing the `self.screen` borrow.
        enum Act {
            Back,
            Detail(EventRow),
            None,
        }
        let mut act = Act::None;
        {
            let Screen::Events(list) = &mut self.screen else {
                return true;
            };
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => act = Act::Back,
                KeyCode::Char('j') | KeyCode::Down => list.scroll += 1,
                KeyCode::Char('k') | KeyCode::Up => {
                    list.scroll = list.scroll.saturating_sub(1);
                }
                KeyCode::PageUp => list.scroll = list.scroll.saturating_sub(10),
                KeyCode::PageDown | KeyCode::Char(' ') => list.scroll += 10,
                KeyCode::Home => list.scroll = 0,
                KeyCode::End => list.scroll = usize::MAX / 2,
                KeyCode::Enter => {
                    if let Some(row) = list.rows.get(list.scroll) {
                        act = Act::Detail(row.clone());
                    }
                }
                KeyCode::Char('n') => list.next_page(),
                KeyCode::Char('p') => list.goto(-1),
                KeyCode::Char('r') => list.refresh(),
                _ => {}
            }
        }
        match act {
            Act::Back => self.screen = Screen::Sessions,
            Act::Detail(row) => {
                self.screen = Screen::Detail {
                    title: format!(
                        "{} · {}",
                        event_field_str(&row.event, "type").unwrap_or(""),
                        event_field_str(&row.event, "event_id").unwrap_or("")
                    ),
                    lines: event_detail_lines(&row),
                    scroll: 0,
                };
            }
            Act::None => {}
        }
        true
    }
}

// --- render -----------------------------------------------------------------------

const KEYMAP: &[(&str, &str)] = &[
    ("↑↓/jk", "move / scroll"),
    ("pgup/pgdn/space", "page"),
    ("enter", "history / detail"),
    ("/", "filter sessions"),
    ("s", "search all sessions"),
    ("i", "reindex (confirm)"),
    ("n/p", "next/prev page (events)"),
    ("r", "reload"),
    ("?", "help"),
    ("esc/q", "back / quit"),
];

fn render(app: &mut App, frame: &mut ratatui::Frame) {
    let area = frame.area();
    app.hits.clear();
    let theme = app.theme.clone();
    // Base surfaces: the sessions console owns the full area under
    // tui-visual-v2 (its status band is the last row); event canvases
    // keep the chromeless canvas + status strip split. Modals
    // (prompt/confirm/help) float over the sessions console.
    let modal = matches!(
        app.screen,
        Screen::Prompt { .. } | Screen::ConfirmIndex | Screen::Help
    );
    let console_surface = matches!(app.screen, Screen::Sessions) || modal;
    if console_surface {
        app.render_console(frame, area);
        if modal {
            app.render_modal(frame, area);
        }
        return;
    }
    let chunks = ratatui::layout::Layout::vertical([
        ratatui::layout::Constraint::Min(1),
        ratatui::layout::Constraint::Length(1),
    ])
    .split(area);
    match &mut app.screen {
        Screen::Events(list) => {
            frame.render_widget(Clear, chunks[0]);
            render_events_canvas(&theme, &mut app.hits, frame, chunks[0], list);
        }
        Screen::Detail {
            title,
            lines,
            scroll,
        } => {
            frame.render_widget(Clear, chunks[0]);
            render_detail_canvas(&theme, frame, chunks[0], title, lines, *scroll);
        }
        _ => unreachable!("console surfaces returned early"),
    }

    // Footer — per-top-screen hint plus notice/capability status.
    let mut hint = match &app.screen {
        Screen::Sessions if app.filter_mode => format!(
            " filter: /{}█ — enter apply · esc cancel",
            sanitize_display(&app.filter_draft)
        ),
        Screen::Prompt { .. } => String::new(),
        Screen::ConfirmIndex => String::new(),
        Screen::Help => String::new(),
        // Canvas surfaces carry their own hint/position footer; the
        // strip surfaces status/notice only.
        Screen::Events(_) | Screen::Detail { .. } => {
            let status = if app.notice.is_empty() {
                app.caps_error.clone().unwrap_or_default()
            } else {
                app.notice.clone()
            };
            sanitize_display(&status)
        }
        Screen::Sessions => {
            let status = if app.notice.is_empty() {
                app.caps_error.clone().unwrap_or_default()
            } else {
                app.notice.clone()
            };
            let status = sanitize_display(&status);
            let keys =
                "j/k move · enter open · / filter · s search · i reindex · r reload · ? help · q quit";
            if status.is_empty() {
                keys.to_string()
            } else {
                format!("{} · {}", status, keys)
            }
        }
    };
    if hint.is_empty() && matches!(app.screen, Screen::Sessions) && !app.query.is_empty() {
        hint = format!(
            " filter: /{} · enter history · s search · i reindex",
            app.query
        );
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, theme.muted))),
        chunks[1],
    );
}

impl App {
    /// v2 console (tui-visual-v2 §2.1/§3.7.1): four bands — context
    /// strip with session count + surface actions (search / index /
    /// refresh; index capability-gated, shedding right-to-left), scope
    /// strip with the `/` filter field, committed filter, transient
    /// notice, or the selected session's detail line, body rows via
    /// `render_list_row` (session label primary, `agent · status ·
    /// events · last · cwd` muted, `⚠` transcript/stale badges),
    /// status strip with boundary-safe hints, notice, and scroll
    /// position. Event browser/detail stay chromeless canvases
    /// (§3.7.2/§3.7.3); prompt/confirm/help are §2.5.3 modal overlays.
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let width = bands.context.width;
        let ready = matches!(self.state, ViewState::Ready);

        // --- context strip: identity + surface actions -----------------
        let n_sessions = if ready { self.filtered().len() } else { 0 };
        let count = if ready {
            format!(
                "{} session{}",
                n_sessions,
                if n_sessions == 1 { "" } else { "s" }
            )
        } else {
            "loading…".to_string()
        };
        let left = vec![Span::styled(
            format!(" conversations — {} ", count),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        let index_ok = self.caps_ok && self.mutation_commands.contains("index");
        let actions = vec![
            RowAction::secondary("search", true),
            RowAction::secondary("index", index_ok),
            RowAction::secondary("refresh", true),
        ];
        let ctx_hits = [HIT_SEARCH, HIT_INDEX, HIT_REFRESH];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits) {
            self.hits
                .push(id, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
        }

        // --- scope strip: filter field or honest scope -----------------
        let scope_line = if self.filter_mode {
            Line::from(vec![
                Span::styled(" / ", theme.primary),
                Span::styled(
                    format!("{}▏", sanitize_display(&self.filter_draft)),
                    theme.primary,
                ),
            ])
        } else if !self.query.is_empty() {
            Line::from(Span::styled(
                format!(" filter: /{}", sanitize_display(&self.query)),
                theme.primary,
            ))
        } else {
            let status = if self.notice.is_empty() {
                self.caps_error.clone().unwrap_or_default()
            } else {
                self.notice.clone()
            };
            let status = sanitize_display(&status);
            if !status.is_empty() {
                Line::from(Span::styled(
                    format!(" {}", ellipsize(&status, width as usize - 1)),
                    theme.warning,
                ))
            } else {
                // §3.7.1: no selected-row echo — the scope band carries
                // scope state only.
                let summary = if self.entries.is_empty() {
                    " no indexed sessions — i reindex · s search".to_string()
                } else {
                    format!(" all · {}", self.filtered().len())
                };
                Line::from(Span::styled(
                    format!(" {}", ellipsize(&summary, width as usize - 1)),
                    theme.muted,
                ))
            }
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: session rows -----------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        if !ready {
            let lines = match &self.state {
                ViewState::Loading => vec![Line::from(Span::styled(
                    "  loading…",
                    theme.muted,
                ))],
                ViewState::Error(e) => vec![
                    Line::from(vec![
                        Span::styled("  error: ", theme.error),
                        Span::styled(sanitize_display(e), theme.foreground),
                    ]),
                    Line::from(Span::styled("  r — retry · q — quit", theme.muted)),
                ],
                ViewState::Ready => Vec::new(),
            };
            frame.render_widget(Paragraph::new(lines), body);
            return;
        }

        let list: Vec<&SessionEntry> = self
            .entries
            .iter()
            .filter(|e| session_matches(e, &self.query))
            .collect();
        let n = list.len();
        if n == 0 {
            return; // scope strip already explains the empty state
        }
        let visible = body_h;
        if self.cursor < self.scroll_top {
            self.scroll_top = self.cursor;
        }
        if self.cursor >= self.scroll_top + visible {
            self.scroll_top = self.cursor + 1 - visible;
        }
        self.scroll_top = self.scroll_top.min(n.saturating_sub(visible));
        let rows = visible.min(n.saturating_sub(self.scroll_top));
        for i in 0..rows {
            let pos = self.scroll_top + i;
            let entry = list[pos];
            let is_sel = pos == self.cursor;
            // §3.7.1 / #549 R3-03 row anatomy: title (or project·
            // provider fallback) primary. When the primary is the
            // untitled fallback it already carries project+provider,
            // so metadata keeps only `status · age` — timestamp and
            // exception badges distinguish same-project rows; counters
            // and paths live in the events-canvas meta block.
            let titled = entry
                .title
                .as_deref()
                .is_some_and(|t| !t.is_empty());
            let mut row = ListRow::new(&session_label(entry));
            row.marker = Some((
                if is_sel { "▌ " } else { "  " }.to_string(),
                if is_sel { theme.primary } else { theme.muted },
            ));
            let meta = if titled {
                let mut m = format!(
                    "{} · {} · {}",
                    entry.provider,
                    entry.status,
                    age_label(entry.last_event_at.as_deref())
                );
                if let Some(project) = project_label(entry) {
                    m.push_str(&format!(" · {}", sanitize_display(&project)));
                }
                m
            } else {
                format!(
                    "{} · {}",
                    entry.status,
                    age_label(entry.last_event_at.as_deref())
                )
            };
            row.metadata = meta;
            if entry.stale {
                row.badges.push(Badge::new("!", "stale", theme.warning, 10));
            }
            if entry.error.is_some() {
                row.badges.push(Badge::new("✗", "error", theme.error, 0));
            }
            if !entry.transcript_present {
                row.badges
                    .push(Badge::new("⚠", "no transcript", theme.warning, 0));
            }
            row.selected = is_sel;
            let composed = render_list_row(&row, body.width, &theme);
            self.hits.push(
                HIT_ITEM_BASE + pos as u32,
                Rect::new(body.x, body.y + i as u16, body.width, 1),
            );
            frame.render_widget(
                Paragraph::new(composed.line),
                Rect::new(body.x, body.y + i as u16, body.width, 1),
            );
        }

        // --- status strip: hints + scroll position ----------------------
        let status = if self.notice.is_empty() {
            self.caps_error.clone().unwrap_or_default()
        } else {
            self.notice.clone()
        };
        let status = sanitize_display(&status);
        let keys = "j/k move · enter open · / filter · s search · i reindex · r reload · ? help · q quit";
        let hint_src = if status.is_empty() {
            keys.to_string()
        } else {
            format!("{} · {}", status, keys)
        };
        let pos = if n > visible {
            format!(" {}/{} ", self.cursor + 1, n)
        } else {
            String::new()
        };
        let hint_budget = (body.width as usize).saturating_sub(pos.len() + 1);
        let fitted = fit_console_hint_text(&hint_src, hint_budget.max(10) as u16);
        let mut fspans = vec![Span::styled(format!(" {}", fitted), theme.muted)];
        if !pos.is_empty() {
            let used: usize = fspans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let gap = (body.width as usize).saturating_sub(used + pos.len());
            fspans.push(Span::raw(" ".repeat(gap)));
            fspans.push(Span::styled(pos, theme.muted));
        }
        frame.render_widget(
            Paragraph::new(Line::from(fspans)),
            bands.status,
        );
    }

    /// Modal overlays (tui-visual-v1 §4.3): shared dialog chrome —
    /// `theme.raised` fill, `theme.border` boundary, `dialog_header` /
    /// footer bands, `shell::dialog_rect` width tiers. The confirm
    /// dialog paints real `button()` spans whose hit rects match.
    fn render_modal(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        match &self.screen {
            Screen::Prompt { draft } => {
                let spans = if draft.is_empty() {
                    vec![
                        Span::styled("  > ".to_string(), theme.muted),
                        Span::styled("search all indexed sessions▏".to_string(), theme.muted),
                    ]
                } else {
                    vec![
                        Span::styled("  > ".to_string(), theme.muted),
                        Span::styled(sanitize_display(draft), theme.foreground),
                        Span::styled("▏".to_string(), theme.primary),
                    ]
                };
                let lines = vec![
                    Line::from(spans),
                    Line::from(Span::styled(
                        "substring over text/tool/model fields",
                        theme.muted,
                    )),
                ];
                render_dialog(
                    &theme,
                    frame,
                    area,
                    shell::DialogWidth::Medium,
                    "search",
                    &lines,
                    &[("esc", "cancel")],
                    &[("enter", "submit")],
                );
            }
            Screen::ConfirmIndex => {
                let mut lines: Vec<Line> = Vec::new();
                lines.push(Line::from(Span::styled(
                    "Reindex conversations",
                    theme.foreground.add_modifier(Modifier::BOLD),
                )));
                lines.push(Line::from(""));
                for cl in [
                    "scope: every agent pane transcript visible to herdr in this session",
                    "writes: <stateDir>/events/*.jsonl + state.json (opencode logs are rewritten)",
                    "",
                    "Re-scans provider transcripts and rewrites normalized event logs.",
                    "This is the plugin's only mutation; it never touches PTY or agent state.",
                ] {
                    for wrapped in wrap_text(cl, 54) {
                        lines.push(Line::from(Span::styled(wrapped, theme.foreground)));
                    }
                }
                let dialog = render_dialog(
                    &theme,
                    frame,
                    area,
                    shell::DialogWidth::Medium,
                    "confirm — reindex",
                    &lines,
                    &[],
                    &[],
                );
                // Footer buttons are real `button()` spans so hit
                // regions match the rendered cells.
                let inner = dialog_inner(dialog);
                let inner_w = inner.width as usize;
                let (no_spans, no_w) = button("cancel", ButtonKind::Secondary, true, true, &theme);
                let (yes_spans, yes_w) =
                    button("reindex", ButtonKind::Primary, true, false, &theme);
                let mut footer: Vec<Span> = no_spans;
                footer.push(Span::styled(" n esc ".to_string(), theme.muted));
                let left_w = no_w as usize + 6;
                let right_w = yes_w as usize + 2;
                let gap = inner_w.saturating_sub(left_w + right_w);
                footer.push(Span::raw(" ".repeat(gap)));
                footer.push(Span::styled("y ".to_string(), theme.muted));
                footer.extend(yes_spans);
                let fy = inner.y + inner.height.saturating_sub(1);
                self.hits.push(
                    HIT_MODAL_NO,
                    Rect::new(inner.x, fy, (left_w as u16).min(inner.width), 1),
                );
                self.hits.push(
                    HIT_MODAL_YES,
                    Rect::new(
                        inner.x + inner.width.saturating_sub(right_w as u16),
                        fy,
                        (right_w as u16).min(inner.width),
                        1,
                    ),
                );
                frame.render_widget(
                    Paragraph::new(Line::from(footer)).style(theme.raised),
                    Rect::new(inner.x, fy, inner.width, 1),
                );
            }
            Screen::Help => {
                let mut lines: Vec<Line> = vec![
                    Line::from(Span::styled(
                        "conversations TUI keymap",
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                ];
                for (keys, desc) in KEYMAP {
                    lines.push(Line::from(vec![
                        Span::styled(format!("  {:<18}", keys), theme.muted),
                        Span::styled(*desc, theme.foreground),
                    ]));
                }
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    "Reads go through the conversations CLI contract; `index` is the only mutation and is confirm-gated.",
                    theme.muted,
                )));
                render_dialog(
                    &theme,
                    frame,
                    area,
                    shell::DialogWidth::Medium,
                    "help",
                    &lines,
                    &[("esc", "close"), ("?", "close")],
                    &[],
                );
            }
            _ => {}
        }
    }
}

/// Chromeless scroll canvas for the paged event browser (history /
/// search; tui-visual-v1 §5): themed header with page position,
/// windowed event rows, muted footer with `n/total` position. Item
/// rows keep `HIT_EVENTS_ITEM_BASE + absolute index` hit regions.
fn render_events_canvas(
    theme: &Theme,
    hits: &mut HitMap,
    frame: &mut ratatui::Frame,
    area: Rect,
    list: &mut EventList,
) {
    let width = area.width as usize;
    let height = area.height as usize;
    if height == 0 {
        return;
    }
    let header = Line::from(vec![
        Span::styled(" events ".to_string(), theme.primary),
        Span::styled(
            format!(
                "{} — page {}/{}",
                sanitize_display(&ellipsize(&list.title, width.saturating_sub(24))),
                list.pos + 1,
                list.cursors.len().max(1)
            ),
            theme.foreground.add_modifier(Modifier::BOLD),
        ),
    ]);
    let meta_h = list.meta.len().min(height.saturating_sub(3));
    let body_h = height.saturating_sub(2 + meta_h).max(1);
    let (body, top, rendered) = event_lines(list, theme, width, body_h);
    // Footer: hint left (clipped to leave room), position right.
    let pos = if list.rows.is_empty() {
        "0/0".to_string()
    } else {
        format!(
            "{}/{}",
            list.scroll.min(list.rows.len().saturating_sub(1)) + 1,
            list.rows.len()
        )
    };
    let pos_w = UnicodeWidthStr::width(pos.as_str());
    let hint = clip(
        " ↑↓/jk scroll · enter detail · n/p page · r reload · esc back ",
        width.saturating_sub(pos_w + 2),
    );
    let hint_w = UnicodeWidthStr::width(hint.as_str());
    let gap = width.saturating_sub(hint_w + pos_w + 1);
    let mut lines = vec![header];
    for m in list.meta.iter().take(meta_h) {
        lines.push(Line::from(Span::styled(format!(" {}", m), theme.muted)));
    }
    lines.extend(body);
    while lines.len() + 1 < height {
        lines.push(Line::from(""));
    }
    lines.push(Line::from(vec![
        Span::styled(hint, theme.muted),
        Span::raw(" ".repeat(gap)),
        Span::styled(pos, theme.muted),
    ]));
    lines.truncate(height.max(1));
    // Clickable rows: item rows are emitted first in the non-error
    // path, directly under the header (canvas line 1).
    for i in 0..rendered {
        let idx = top + i;
        hits.push(
            HIT_EVENTS_ITEM_BASE + idx as u32,
            Rect::new(area.x, area.y + 1 + meta_h as u16 + i as u16, area.width, 1),
        );
    }
    frame.render_widget(Paragraph::new(lines), area);
}

/// Chromeless scroll canvas for the read-only event detail
/// (tui-visual-v1 §5): themed ` event ` header, sanitized wrapped body,
/// muted `n/total` footer. `scroll` is the bottom-anchored line index
/// (same semantics as the retired bordered overlay).
fn render_detail_canvas(
    theme: &Theme,
    frame: &mut ratatui::Frame,
    area: Rect,
    title: &str,
    lines: &[String],
    scroll: usize,
) {
    let width = area.width as usize;
    let height = area.height as usize;
    if height == 0 {
        return;
    }
    let header = Line::from(vec![
        Span::styled(" event ".to_string(), theme.primary),
        Span::styled(
            sanitize_display(&ellipsize(title, width.saturating_sub(24))),
            theme.foreground.add_modifier(Modifier::BOLD),
        ),
    ]);
    let body_h = height.saturating_sub(2).max(1);
    let mut wrapped: Vec<String> = Vec::new();
    for l in lines {
        wrapped.extend(wrap_text(
            &sanitize_display(l),
            width.saturating_sub(1).max(1),
        ));
    }
    // Bottom-anchored window identical to the old overlay: `scroll`
    // is the index of the last visible line.
    let start = scroll.saturating_sub(body_h.saturating_sub(1));
    let end = (start + body_h).min(wrapped.len());
    let start = start.min(end);
    let mut out: Vec<Line> = vec![header];
    for l in wrapped.iter().skip(start).take(end - start) {
        out.push(Line::from(Span::styled(l.clone(), theme.foreground)));
    }
    while out.len() + 1 < height {
        out.push(Line::from(""));
    }
    let pos = if wrapped.is_empty() {
        "0/0".to_string()
    } else {
        format!(
            "{}/{}",
            scroll.min(wrapped.len().saturating_sub(1)) + 1,
            wrapped.len()
        )
    };
    let pos_w = UnicodeWidthStr::width(pos.as_str());
    let hint = clip(
        " ↑↓/jk scroll · pgup/pgdn page · esc back ",
        width.saturating_sub(pos_w + 2),
    );
    let hint_w = UnicodeWidthStr::width(hint.as_str());
    let gap = width.saturating_sub(hint_w + pos_w + 1);
    out.push(Line::from(vec![
        Span::styled(hint, theme.muted),
        Span::raw(" ".repeat(gap)),
        Span::styled(pos, theme.muted),
    ]));
    out.truncate(height.max(1));
    frame.render_widget(Paragraph::new(out), area);
}

/// §3.7.1 row primary: session title when available; otherwise a
/// meaningful project/provider fallback — the unique session id stays
/// in the detail canvas, never the primary.
fn session_label(entry: &SessionEntry) -> String {
    if let Some(title) = entry.title.as_deref().filter(|t| !t.is_empty()) {
        return title.to_string();
    }
    if let Some(project) = project_label(entry) {
        return format!("{project} · {}", entry.provider);
    }
    entry.provider.clone()
}

/// Relative local age for `last_event_at` ("5m", "2h", "3d"); falls
/// back to the short timestamp when unparseable — never fabricated.
fn age_label(ts: Option<&str>) -> String {
    let Some(ts) = ts else { return "----".to_string() };
    let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts) else {
        return ts_short(Some(ts));
    };
    let secs = (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds().max(0);
    if secs < 90 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

/// Project label: basename of the session cwd, when known.
fn project_label(entry: &SessionEntry) -> Option<String> {
    entry
        .cwd
        .as_deref()
        .and_then(|c| std::path::Path::new(c).file_name())
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_string)
}

fn session_detail(entry: &SessionEntry) -> String {
    // The unique session identity lives here — the row primary uses
    // title/project fallbacks only (§3.7.1).
    let mut d = format!(
        "id: {}:{} · {} · {} events · {} turns · last {} · {}",
        entry.provider,
        short_id(&entry.session_id),
        entry.status,
        entry.event_count as u64,
        entry.turn_count as u64,
        ts_short(entry.last_event_at.as_deref()),
        entry.cwd.clone().unwrap_or_else(|| "(no cwd)".to_string())
    );
    if entry.stale {
        d.push_str(" · STALE");
        if let Some(reason) = &entry.stale_reason {
            d.push_str(&format!(" ({})", reason));
        }
    }
    if let Some(err) = &entry.error {
        d.push_str(&format!(" · error: {}", err));
    }
    if !entry.transcript_present {
        d.push_str(" · transcript missing");
    }
    d
}

/// Case-insensitive substring filter over label+detail.
fn session_matches(entry: &SessionEntry, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    let q = query.to_lowercase();
    format!("{} {}", session_label(entry), session_detail(entry))
        .to_lowercase()
        .contains(&q)
}

/// Event-browser rows for the canvas: `(lines, scroll_top, item_rows)`
/// where `scroll_top` is the absolute index of the first rendered row
/// and `item_rows` counts selectable rows for mouse hit-testing.
/// Item rows are emitted first, so item `i` sits at output line `i`.
fn event_lines(
    list: &mut EventList,
    theme: &Theme,
    width: usize,
    height: usize,
) -> (Vec<Line<'static>>, usize, usize) {
    let mut out: Vec<Line> = Vec::new();

    if let Some(err) = &list.error {
        out.push(Line::from(vec![
            Span::styled("  error: ".to_string(), theme.error),
            Span::styled(
                clip(&sanitize_display(err), width.saturating_sub(10)),
                theme.foreground,
            ),
        ]));
        out.push(Line::from(Span::styled(
            "  r — retry".to_string(),
            theme.muted,
        )));
        return (out, list.scroll, 0);
    }
    if list.rows.is_empty() {
        // empty_text embeds session keys/status or the raw search query —
        // untrusted/provider-derived, sanitize before render.
        out.push(Line::from(Span::styled(
            format!("  {}", sanitize_display(&list.empty_text)),
            theme.muted,
        )));
        for n in list.notes.iter().take(3) {
            out.push(Line::from(Span::styled(
                format!("  {}", clip(&sanitize_display(n), width.saturating_sub(4))),
                theme.muted,
            )));
        }
        return (out, list.scroll, 0);
    }

    let body_h = height.saturating_sub(out.len() + 2).max(1);
    let max_scroll = list.rows.len().saturating_sub(body_h);
    list.scroll = list.scroll.min(max_scroll);
    let top = list.scroll;
    let mut rendered = 0usize;
    for row in list.rows.iter().skip(list.scroll).take(body_h) {
        rendered += 1;
        let e = &row.event;
        let event_type = event_field_str(e, "type").unwrap_or("");
        let badge = format!("[{}]", event_type);
        let badge = format!("{:<18}", badge);
        let turn = e
            .get("turn_index")
            .filter(|v| !v.is_null())
            .map(|v| format!("t{}", v))
            .unwrap_or_else(|| "-".to_string());
        let turn = format!("{:<5}", turn);
        let ts = ts_short(event_field_str(e, "timestamp"));
        let left = format!("{} {} {:<11} ", badge, turn, ts);
        let preview = clip(
            &event_preview(e),
            width.saturating_sub(display_width(&left) + 4).max(10),
        );
        out.push(Line::from(vec![
            Span::styled("  ".to_string(), theme.muted),
            Span::styled(sanitize_display(&left), theme.muted),
            Span::styled(sanitize_display(&preview), theme.foreground),
        ]));
    }
    let note_budget = height.saturating_sub(out.len() + 2);
    for n in list.notes.iter().take(note_budget) {
        out.push(Line::from(Span::styled(
            format!("  {}", clip(&sanitize_display(n), width.saturating_sub(4))),
            theme.muted,
        )));
    }
    (out, top, rendered)
}

/// Raised dialog surface (tui-visual-v1 §4.3): `theme.raised` fill,
/// `theme.border` boundary, `dialog_header` title row,
/// `dialog_footer` action band. Returns the dialog rect so callers
/// can place hit regions.
#[allow(clippy::too_many_arguments)]
fn render_dialog(
    theme: &Theme,
    frame: &mut ratatui::Frame,
    body: Rect,
    width: shell::DialogWidth,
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
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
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
    frame.render_widget(ratatui::widgets::Paragraph::new(lines).block(block), area);
    area
}

/// Inner content rect of a dialog returned by [`render_dialog`].
fn dialog_inner(area: Rect) -> Rect {
    Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}
// --- entrypoint --------------------------------------------------------------------

/// argv for `plugin.pane.open` (exported for tests).
pub fn pane_open_args() -> Vec<String> {
    vec![
        "plugin".to_string(),
        "pane".to_string(),
        "open".to_string(),
        "--plugin".to_string(),
        PLUGIN_ID.to_string(),
        "--entrypoint".to_string(),
        ENTRYPOINT_ID.to_string(),
        "--placement".to_string(),
        "tab".to_string(),
    ]
}

/// `--open` action: ask herdr to open the `main` pane, then exit promptly.
fn open_pane() -> i32 {
    let bin = std::env::var("HERDR_BIN_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| HERDR_BIN.to_string());
    let result = Command::new(&bin)
        .args(pane_open_args())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    match result {
        Ok(out) if out.status.success() => 0,
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = if stderr.trim().is_empty() {
                format!("exit {}", out.status.code().unwrap_or(-1))
            } else {
                stderr.trim().to_string()
            };
            eprintln!(
                "conversations: failed to open TUI pane (herdr {}): {}",
                bin, detail
            );
            1
        }
        Err(e) => {
            eprintln!(
                "conversations: failed to open TUI pane (herdr {}): {}",
                bin, e
            );
            1
        }
    }
}

const NON_TTY_NOTICE: [&str; 2] = [
    "rebuildup.conversations TUI requires an interactive terminal.",
    "CLI equivalent: conversations <capability|index|refresh|sessions|history|search|show|usage>",
];

fn tui_main(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--open") {
        return open_pane();
    }

    // Non-TTY stdin → honest plain notice, exit 0 (mirrors TS main()).
    if !io::stdin().is_terminal() {
        for line in NON_TTY_NOTICE {
            println!("{}", line);
        }
        return 0;
    }

    let mut app = App::new();
    app.boot();

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("conversations tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("conversations tui failed: {}", err);
            return 1;
        }
    };
    let _ = crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture);
    // NOTE: no terminal.clear() here — ratatui's clear() queries the
    // cursor position (ESC[6n) and blocks ~2s on terminals that never
    // answer DSR. EnterAlternateScreen already gives a blank screen,
    // and the first draw repaints fully.

    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| render(&mut app, frame))?;
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => {
                        if !app.handle_key(key) {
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

    let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableMouseCapture);
    let _ = terminal.show_cursor();
    crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen).ok();
    crossterm::terminal::disable_raw_mode().ok();

    match result {
        Ok(()) => {
            let _ = writeln!(io::stderr(), "conversations TUI closed");
            0
        }
        Err(err) => {
            eprintln!("conversations tui failed: {}", err);
            1
        }
    }
}

/// `conversations tui [main|--open]` entrypoint; returns the exit code.
pub fn run(args: &[String]) -> i32 {
    tui_main(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(title: Option<&str>, stale: bool) -> SessionEntry {
        SessionEntry {
            key: "claude:s1".to_string(),
            title: title.map(str::to_string),
            provider: "claude".to_string(),
            session_id: "sess-abcdef123456".to_string(),
            status: "active".to_string(),
            error: None,
            stale,
            stale_reason: stale.then(|| "pane gone".to_string()),
            event_count: 42.0,
            turn_count: 7.0,
            last_event_at: Some("2025-01-01T00:00:00Z".to_string()),
            cwd: Some("/repos/hoxay-plugins".to_string()),
            transcript_present: true,
        }
    }

    #[test]
    fn label_prefers_title_then_project_provider() {
        assert_eq!(session_label(&entry(Some("Fix flaky test"), false)), "Fix flaky test");
        // Untitled: meaningful project/provider fallback — the unique
        // session id never appears in the row primary (§3.7.1).
        let fallback = session_label(&entry(None, false));
        assert_eq!(fallback, "hoxay-plugins · claude", "{fallback}");
        assert!(!fallback.contains("sess-abcdef123456"), "{fallback}");
        // No cwd → provider alone; still no raw session id.
        let mut no_cwd = entry(None, false);
        no_cwd.cwd = None;
        assert_eq!(session_label(&no_cwd), "claude");
    }

    #[test]
    fn detail_carries_counters_path_and_stale() {
        let d = session_detail(&entry(Some("t"), true));
        assert!(d.contains("id: claude:"), "unique id stays in detail: {d}");
        assert!(d.contains("42 events"), "{d}");
        assert!(d.contains("7 turns"), "{d}");
        assert!(d.contains("hoxay-plugins"), "{d}");
        assert!(d.contains("STALE"), "{d}");
        assert!(d.contains("pane gone"), "{d}");
        let fresh = session_detail(&entry(None, false));
        assert!(!fresh.contains("STALE"), "{fresh}");
    }

    #[test]
    fn age_label_is_relative() {
        let now = chrono::Utc::now();
        let recent = (now - chrono::Duration::minutes(5))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        assert_eq!(age_label(Some(recent.as_str())), "5m");
        assert_eq!(age_label(None), "----");
    }
}
