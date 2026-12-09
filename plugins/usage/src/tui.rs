//! rebuildup.usage interactive TUI (contract `herdr-plugins.tui/v1`,
//! ADR-0031/0032/0033, program #228 ticket #244).
//! Rust port of `plugins/usage/src/tui.ts` (retired; git history
//! preserves it).
//!
//! Browses the read-only `usage` / `quota` / `cost` / `divergence`
//! reports with in-TUI provider and period filters. The plugin has no
//! mutation commands (`mutation_commands: []`); the only stateful knob
//! is the explicit `--refresh` cache refresh on quota/cost, which is
//! user-triggered, never implicit on open.
//!
//! All data flows through this plugin's own domain command cores
//! (`cli::run_domain`) — the same public surface agents and external
//! clients use. Quota/hub detail views redact credential-shaped keys
//! before display (ADR-0014/0015 boundary). Loads run on worker
//! threads so the UI keeps rendering honest `loading…` states.
//!
//! Entrypoints (herdr-plugin.toml):
//!   `usage tui main`    — pane entrypoint (the UI)
//!   `usage tui --open`  — action: opens the `main` pane via
//!                         `plugin.pane.open` (HERDR_BIN_PATH) and
//!                         returns promptly

use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::Value;
use unicode_width::UnicodeWidthStr;

// Shared safety helpers (ADR-0036): every untrusted string that can
// reach the renderer goes through `sanitize_display` first.
use hoxay_tui::console::{
    console_bands, context_strip, footer_text as console_footer_text, render_list_row, resize_hint,
    Badge, ConsoleBands, KeyHint, ListRow, MeterSpec, RowAction,
};
use hoxay_tui::elements::{button, dialog_header, pad_row, ButtonKind, HitId, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell::{self, DialogWidth};
use hoxay_tui::text::{ellipsize, pad_start, wrap_text};
use hoxay_tui::theme::Theme;

const PLUGIN_ID: &str = "rebuildup.usage";
const ENTRYPOINT_ID: &str = "main";
const HERDR_BIN: &str = "herdr";
/// Wall-clock bound for one report load — parity with the TS TUI's
/// 90 s SIGKILL + 120 s task deadline. The worker thread is detached
/// on expiry; only the UI state is bounded.
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);

// --- CLI bridge -----------------------------------------------------------------

/// Result of one in-process domain invocation (mirrors TS `CliResult`).
#[derive(Clone)]
struct CliResult {
    ok: bool,
    data: Option<Value>,
    error: Option<String>,
}

/// Run one domain command in-process — the same `cmd_*` cores the CLI
/// dispatches to. No self-respawn: reads share this process's view of
/// state and the pinned herdr session/socket targeting from the pane
/// environment.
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

// --- filters ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowPreset {
    All,
    H24,
    D7,
    D30,
}

const WINDOW_ORDER: [WindowPreset; 4] = [
    WindowPreset::All,
    WindowPreset::H24,
    WindowPreset::D7,
    WindowPreset::D30,
];

impl WindowPreset {
    fn label(self) -> &'static str {
        match self {
            WindowPreset::All => "all time",
            WindowPreset::H24 => "last 24h",
            WindowPreset::D7 => "last 7d",
            WindowPreset::D30 => "last 30d",
        }
    }

    fn span_ms(self) -> Option<i64> {
        match self {
            WindowPreset::All => None,
            WindowPreset::H24 => Some(24 * 3_600_000),
            WindowPreset::D7 => Some(7 * 24 * 3_600_000),
            WindowPreset::D30 => Some(30 * 24 * 3_600_000),
        }
    }
}

/// `--from <ISO>` args for a window preset (mirrors TS `windowArgs`).
fn window_args(w: WindowPreset) -> Vec<String> {
    let Some(span) = w.span_ms() else {
        return Vec::new();
    };
    let from = chrono::Utc::now() - chrono::Duration::milliseconds(span);
    vec![
        "--from".to_string(),
        from.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    ]
}

fn provider_args(provider: &str) -> Vec<String> {
    if provider.is_empty() {
        Vec::new()
    } else {
        vec!["--provider".to_string(), provider.to_string()]
    }
}

/// Provider ids observed in a report payload (for the `p` cycle).
fn providers_in_payload(payload: &Value) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut push = |id: Option<&str>| {
        if let Some(id) = id {
            if !id.is_empty() && !ids.iter().any(|x| x == id) {
                ids.push(id.to_string());
            }
        }
    };
    let breakdowns = payload.get("breakdowns");
    if let Some(rows) = breakdowns
        .and_then(|b| b.get("by_provider"))
        .and_then(|v| v.as_array())
    {
        for row in rows {
            push(row.get("key").and_then(|v| v.as_str()));
        }
    }
    if let Some(rows) = payload
        .get("coverage")
        .and_then(|c| c.get("providers"))
        .and_then(|v| v.as_array())
    {
        for row in rows {
            push(row.get("provider").and_then(|v| v.as_str()));
        }
    }
    if let Some(rows) = payload.get("providers").and_then(|v| v.as_array()) {
        for row in rows {
            push(row.get("provider").and_then(|v| v.as_str()));
        }
    }
    if let Some(rows) = payload.get("comparisons").and_then(|v| v.as_array()) {
        for row in rows {
            push(row.get("provider").and_then(|v| v.as_str()));
        }
    }
    ids.sort();
    ids
}

/// Cycle provider filter: "" (all) → each observed id → "".
fn next_provider(current: &str, ids: &[String]) -> String {
    let mut cycle: Vec<&str> = vec![""];
    cycle.extend(ids.iter().map(|s| s.as_str()));
    let i = cycle.iter().position(|p| *p == current).unwrap_or(0);
    cycle[(i + 1) % cycle.len()].to_string()
}

// --- secret redaction (ADR-0014/0015 display boundary) ----------------------------

fn secret_key_re() -> &'static regex::Regex {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new("(?i)key|token|secret|credential|authorization|password").unwrap()
    })
}

/// Deep-copy `value` dropping object keys that look like credential material.
fn redact_secrets(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(redact_secrets).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                if secret_key_re().is_match(k) {
                    continue;
                }
                out.insert(k.clone(), redact_secrets(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

// --- small formatting helpers ------------------------------------------------------

fn num(v: Option<&Value>) -> f64 {
    v.and_then(|n| n.as_f64())
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
}

fn num_or_null(v: Option<&Value>) -> Option<f64> {
    v.and_then(|n| n.as_f64()).filter(|n| n.is_finite())
}

fn jstr(v: Option<&Value>) -> Option<String> {
    v.and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn jbool(v: Option<&Value>) -> bool {
    v.and_then(|b| b.as_bool()).unwrap_or(false)
}

/// JS `toLocaleString("en-US")` equivalent: thousands-grouped integer.
fn fmt_int(n: f64) -> String {
    let n = n.round() as i64;
    let neg = n < 0;
    let digits = n.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    if neg {
        format!("-{}", grouped)
    } else {
        grouped
    }
}

fn fmt_usd(n: Option<f64>) -> String {
    match n {
        None => "—".to_string(),
        Some(v) => {
            if v < 0.01 {
                format!("${:.6}", v)
            } else {
                format!("${:.4}", v)
            }
        }
    }
}

/// Compact human unit for token-scale counts (`12.4M`, `340k`,
/// `1.2B`). `None`/non-finite renders `—` — unknown stays distinct
/// from a real zero (tui-visual-v2 §3.8.1).
fn fmt_compact(n: Option<f64>) -> String {
    let Some(n) = n else {
        return "—".to_string();
    };
    if !n.is_finite() || n < 0.0 {
        return "—".to_string();
    }
    let v = n.round();
    let (div, suffix) = if v >= 1e9 {
        (1e9, "B")
    } else if v >= 1e6 {
        (1e6, "M")
    } else if v >= 1e3 {
        (1e3, "k")
    } else {
        return fmt_int(v);
    };
    let s = format!("{:.1}", v / div);
    format!("{}{}", s.trim_end_matches(".0"), suffix)
}

fn arr(v: Option<&Value>) -> Vec<&Value> {
    v.and_then(|a| a.as_array())
        .map(|a| a.iter().collect())
        .unwrap_or_default()
}

fn rec(v: Option<&Value>) -> Option<&serde_json::Map<String, Value>> {
    v.and_then(|o| o.as_object())
}

/// Pretty JSON lines for a DetailView, bounded (mirrors `jsonLines`).
fn json_lines(value: &Value, max_lines: usize) -> Vec<String> {
    let text =
        serde_json::to_string_pretty(&redact_secrets(value)).unwrap_or_else(|_| value.to_string());
    let lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if lines.len() > max_lines {
        let mut out = lines[..max_lines].to_vec();
        out.push(format!("… {} more lines", lines.len() - max_lines));
        out
    } else {
        lines
    }
}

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

/// Word-wrap a plain line to `width` cells (mirrors `wrapPlain`).
#[cfg(test)]
fn wrap_plain(s: &str, width: usize) -> Vec<String> {
    if display_width(s) <= width {
        return vec![s.to_string()];
    }
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for w in words {
        let candidate = if cur.is_empty() {
            w.to_string()
        } else {
            format!("{} {}", cur, w)
        };
        if display_width(&candidate) <= width {
            cur = candidate;
        } else {
            if !cur.is_empty() {
                out.push(cur);
            }
            cur = w.to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    let mut final_out: Vec<String> = Vec::new();
    for l in out {
        if display_width(&l) <= width {
            final_out.push(l);
        } else {
            let mut rest = l;
            while display_width(&rest) > width {
                final_out.push(clip(&rest, width));
                // byte-slice by chars to `width` columns (ASCII-safe approximation,
                // mirroring the TS `rest.slice(width)`).
                let mut idx = 0usize;
                let mut used = 0usize;
                for (i, ch) in rest.char_indices() {
                    let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if used + w > width {
                        break;
                    }
                    used += w;
                    idx = i + ch.len_utf8();
                }
                rest = rest[idx..].to_string();
                if idx == 0 {
                    break;
                }
            }
            if !rest.is_empty() {
                final_out.push(rest);
            }
        }
    }
    if final_out.is_empty() {
        vec![String::new()]
    } else {
        final_out
    }
}

// --- report view model --------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportKind {
    Usage,
    Cost,
    Quota,
    Divergence,
}

/// One selectable row in a quota/divergence list or a `Select` screen.
#[derive(Clone)]
struct ListItem {
    label: String,
    detail: String,
    data: Value,
}

struct ReportView {
    kind: ReportKind,
    windowed: bool,
    refreshable: bool,
    provider: String,
    window: WindowPreset,
    provider_ids: Vec<String>,
    payload: Option<Value>,
    error: Option<String>,
    loading: bool,
    rx: Option<Receiver<CliResult>>,
    /// When the in-flight load started; enforces the wall-clock bound
    /// the TS version had via its 90 s SIGKILL + task deadline.
    load_started: Option<Instant>,
    scroll: usize,
    /// Selection index for list-mode views (quota / divergence).
    sel: usize,
    /// `/` filter for list-mode views.
    query: String,
    filter_mode: bool,
    items: Vec<ListItem>,
}

impl ReportView {
    fn new(kind: ReportKind) -> Self {
        let mut v = ReportView {
            kind,
            windowed: matches!(
                kind,
                ReportKind::Usage | ReportKind::Cost | ReportKind::Divergence
            ),
            refreshable: matches!(kind, ReportKind::Cost | ReportKind::Quota),
            provider: String::new(),
            window: WindowPreset::All,
            provider_ids: Vec::new(),
            payload: None,
            error: None,
            loading: false,
            rx: None,
            load_started: None,
            scroll: 0,
            sel: 0,
            query: String::new(),
            filter_mode: false,
            items: Vec::new(),
        };
        v.start_load(false);
        v
    }

    fn title(&self) -> &'static str {
        match self.kind {
            ReportKind::Usage => "usage",
            ReportKind::Cost => "cost estimate",
            ReportKind::Quota => "quota",
            ReportKind::Divergence => "quota vs measured divergence",
        }
    }

    fn command(&self) -> &'static str {
        match self.kind {
            ReportKind::Usage => "usage",
            ReportKind::Cost => "cost",
            ReportKind::Quota => "quota",
            ReportKind::Divergence => "divergence",
        }
    }

    fn list_mode(&self) -> bool {
        matches!(self.kind, ReportKind::Quota | ReportKind::Divergence)
    }

    fn args(&self, refresh: bool) -> Vec<String> {
        let mut args = vec![self.command().to_string()];
        if self.windowed {
            args.extend(window_args(self.window));
        }
        args.extend(provider_args(&self.provider));
        if refresh {
            args.push("--refresh".to_string());
        }
        args
    }

    fn start_load(&mut self, refresh: bool) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.error = None;
        self.load_started = Some(Instant::now());
        let args = self.args(refresh);
        let (tx, rx) = channel();
        self.rx = Some(rx);
        thread::spawn(move || {
            let res = run_cli(&args);
            let _ = tx.send(res);
        });
    }

    /// Non-blocking: pick up a finished load, if any. A single
    /// `try_recv` — probing with one call and re-receiving would
    /// consume the result and misreport every success as a failure.
    /// A load that outlives `LOAD_TIMEOUT` is reported as timed out;
    /// the worker thread keeps running detached and its result is
    /// discarded (Rust cannot kill a thread).
    fn poll_load(&mut self) {
        if self.loading
            && self
                .load_started
                .map(|t| t.elapsed() >= LOAD_TIMEOUT)
                .unwrap_or(false)
        {
            self.rx = None;
            self.load_started = None;
            self.loading = false;
            self.error = Some("load timed out".to_string());
            self.payload = None;
            return;
        }
        let Some(rx) = &self.rx else { return };
        match rx.try_recv() {
            Ok(res) => {
                self.rx = None;
                self.load_started = None;
                self.finish_load(res);
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                // Sender dropped without a value: treat as failure.
                self.rx = None;
                self.load_started = None;
                self.loading = false;
                self.error = Some("load failed".to_string());
                self.payload = None;
            }
        }
    }

    fn finish_load(&mut self, res: CliResult) {
        self.loading = false;
        match (res.ok, res.data) {
            (true, Some(data)) => {
                self.provider_ids = providers_in_payload(&data);
                self.items = match self.kind {
                    ReportKind::Quota => quota_items(&data),
                    ReportKind::Divergence => divergence_items(&data),
                    _ => Vec::new(),
                };
                self.payload = Some(data);
                self.error = None;
                self.sel = self
                    .sel
                    .min(self.filtered_indices().len().saturating_sub(1));
                self.scroll = 0;
            }
            _ => {
                self.error = Some(res.error.unwrap_or_else(|| "report failed".to_string()));
                self.payload = None;
            }
        }
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.query.to_lowercase();
        self.items
            .iter()
            .enumerate()
            .filter(|(_, i)| {
                q.is_empty()
                    || format!("{} {}", i.label, i.detail)
                        .to_lowercase()
                        .contains(&q)
            })
            .map(|(idx, _)| idx)
            .collect()
    }

    fn clamp_sel(&mut self) {
        let n = self.filtered_indices().len();
        if self.sel >= n {
            self.sel = n.saturating_sub(1);
        }
    }

    /// Returns true when the key was consumed.
    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != event::KeyEventKind::Press {
            return true;
        }
        if self.filter_mode {
            match key.code {
                KeyCode::Esc => {
                    self.filter_mode = false;
                    self.query.clear();
                }
                KeyCode::Enter => {
                    self.filter_mode = false;
                    self.clamp_sel();
                }
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.query.push(c);
                }
                _ => {}
            }
            return true;
        }
        if self.list_mode() {
            return self.handle_list_key(key);
        }
        match key.code {
            KeyCode::Char('r') => {
                self.start_load(false);
                true
            }
            KeyCode::Char('f') if self.refreshable => {
                self.start_load(true);
                true
            }
            KeyCode::Char('p') => {
                self.provider = next_provider(&self.provider, &self.provider_ids);
                self.start_load(false);
                true
            }
            KeyCode::Char('w') if self.windowed => {
                let i = WINDOW_ORDER
                    .iter()
                    .position(|w| *w == self.window)
                    .unwrap_or(0);
                self.window = WINDOW_ORDER[(i + 1) % WINDOW_ORDER.len()];
                self.start_load(false);
                true
            }
            KeyCode::Char('b') if matches!(self.kind, ReportKind::Usage | ReportKind::Cost) => {
                // Handled by the app (needs the screen stack for selects);
                // report "consumed" so an empty breakdown never pops.
                true
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.scroll += 1;
                true
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.scroll = self.scroll.saturating_sub(1);
                true
            }
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(10);
                true
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                self.scroll += 10;
                true
            }
            KeyCode::Home => {
                self.scroll = 0;
                true
            }
            KeyCode::End => {
                self.scroll = usize::MAX / 2;
                true
            }
            _ => false,
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> bool {
        let n = self.filtered_indices().len();
        match key.code {
            KeyCode::Esc => false, // back to the previous screen
            KeyCode::Char('r') => {
                self.start_load(false);
                true
            }
            KeyCode::Char('f') if self.refreshable => {
                self.start_load(true);
                true
            }
            KeyCode::Char('p') => {
                self.provider = next_provider(&self.provider, &self.provider_ids);
                self.start_load(false);
                true
            }
            KeyCode::Char('w') if self.windowed => {
                let i = WINDOW_ORDER
                    .iter()
                    .position(|w| *w == self.window)
                    .unwrap_or(0);
                self.window = WINDOW_ORDER[(i + 1) % WINDOW_ORDER.len()];
                self.start_load(false);
                true
            }
            KeyCode::Char('/') => {
                self.filter_mode = true;
                true
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if n > 0 {
                    self.sel = (self.sel + 1).min(n - 1);
                }
                true
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.sel = self.sel.saturating_sub(1);
                true
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if n > 0 {
                    self.sel = (self.sel + 10).min(n - 1);
                }
                true
            }
            KeyCode::PageUp => {
                self.sel = self.sel.saturating_sub(10);
                true
            }
            KeyCode::Home => {
                self.sel = 0;
                true
            }
            KeyCode::End => {
                if n > 0 {
                    self.sel = n - 1;
                }
                true
            }
            KeyCode::Enter => false, // app resolves selection → detail
            _ => true,
        }
    }
}

// --- payload → list items -----------------------------------------------------------

/// `quotaItems` from tui.ts.
fn quota_items(payload: &Value) -> Vec<ListItem> {
    let mut items = Vec::new();
    for p in arr(payload.get("providers")) {
        let provider = jstr(p.get("provider")).unwrap_or_else(|| "?".to_string());
        let status = jstr(p.get("status")).unwrap_or_else(|| "?".to_string());
        let used = window_used(p.get("windows"));
        let stale = if jbool(p.get("stale")) {
            " · STALE"
        } else {
            ""
        };
        let detail_str = jstr(p.get("detail"));
        let detail = format!(
            "{}{}{}{}",
            status,
            stale,
            if used.is_empty() {
                String::new()
            } else {
                format!(" · {}", used)
            },
            detail_str.map(|d| format!(" · {}", d)).unwrap_or_default(),
        );
        items.push(ListItem {
            label: provider,
            detail,
            data: p.clone(),
        });
    }
    for hub in arr(payload.get("hubs")) {
        let hub_id = jstr(hub.get("id")).unwrap_or_else(|| "hub".to_string());
        let accounts = arr(hub.get("accounts"));
        for acct in &accounts {
            let provider = jstr(acct.get("provider")).unwrap_or_else(|| "?".to_string());
            let status = jstr(acct.get("status")).unwrap_or_else(|| "?".to_string());
            let used = window_used(acct.get("windows"));
            let mut data = serde_json::Map::new();
            data.insert("hub".to_string(), Value::String(hub_id.clone()));
            data.insert("account".to_string(), (*acct).clone());
            items.push(ListItem {
                label: format!(
                    "{} · {}",
                    hub_id,
                    jstr(acct.get("account")).unwrap_or_else(|| "account".to_string())
                ),
                detail: format!(
                    "{}: {}{}",
                    provider,
                    status,
                    if used.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", used)
                    },
                ),
                data: Value::Object(data),
            });
        }
        if accounts.is_empty() {
            let hub_status = jstr(hub.get("status")).unwrap_or_else(|| "?".to_string());
            let hub_detail = jstr(hub.get("detail"));
            let mut data = serde_json::Map::new();
            data.insert("hub".to_string(), Value::String(hub_id.clone()));
            data.insert(
                "hub_status".to_string(),
                hub.get("status").cloned().unwrap_or(Value::Null),
            );
            data.insert(
                "detail".to_string(),
                hub.get("detail").cloned().unwrap_or(Value::Null),
            );
            items.push(ListItem {
                label: hub_id,
                detail: format!(
                    "hub status: {}{}",
                    hub_status,
                    hub_detail.map(|d| format!(" · {}", d)).unwrap_or_default(),
                ),
                data: Value::Object(data),
            });
        }
    }
    items
}

fn window_used(windows: Option<&Value>) -> String {
    arr(windows)
        .iter()
        .filter_map(|w| {
            let pct = w.get("used_percent").and_then(|v| v.as_f64())?;
            let label = jstr(w.get("label"))
                .or_else(|| jstr(w.get("id")))
                .unwrap_or_else(|| "window".to_string());
            Some(format!("{} {:.0}%", label, pct))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn first_quota_window(data: &Value) -> Option<&Value> {
    arr(data.get("windows")).first().copied().or_else(|| {
        data.get("account")
            .and_then(|a| arr(a.get("windows")).first().copied())
    })
}

fn quota_status(data: &Value) -> String {
    jstr(data.get("status"))
        .or_else(|| data.get("account").and_then(|a| jstr(a.get("status"))))
        .or_else(|| jstr(data.get("hub_status")))
        .unwrap_or_else(|| "?".to_string())
}

fn quota_reset_label(window: &Value) -> Option<String> {
    if let Some(raw) = jstr(window.get("resets_at")) {
        let parsed = chrono::DateTime::parse_from_rfc3339(&raw).ok()?;
        let delta = parsed.with_timezone(&chrono::Utc) - chrono::Utc::now();
        let mins = delta.num_minutes().max(0);
        return Some(if mins >= 120 {
            format!("resets {}h", (mins + 30) / 60)
        } else if mins >= 1 {
            format!("resets {}m", mins)
        } else {
            "resets now".to_string()
        });
    }
    window
        .get("reset_at")
        .and_then(|v| v.as_i64())
        .map(|epoch| {
            let delta = epoch - chrono::Utc::now().timestamp();
            if delta >= 7200 {
                format!("resets {}h", (delta + 1800) / 3600)
            } else if delta >= 60 {
                format!("resets {}m", delta / 60)
            } else {
                "resets now".to_string()
            }
        })
}

fn quota_row_model(item: &ListItem, width: u16, theme: &Theme) -> ListRow {
    let mut row = ListRow::new(&item.label);
    let status = quota_status(&item.data);
    let normalized = status.to_ascii_lowercase();
    let (glyph, style, priority) = if normalized == "ok" || normalized == "available" {
        ("✓", theme.success, 20)
    } else if normalized.contains("unsupported") || normalized.contains("unavailable") {
        ("…", theme.info, 10)
    } else if normalized.contains("expired")
        || normalized.contains("fail")
        || normalized.contains("error")
    {
        ("✗", theme.error, 0)
    } else {
        ("⚠", theme.warning, 5)
    };
    row.badges.push(Badge::new(glyph, &status, style, priority));

    if let Some(window) = first_quota_window(&item.data) {
        if let Some(percent) = window.get("used_percent").and_then(|v| v.as_f64()) {
            if width >= 56 {
                let ratio = (percent / 100.0).clamp(0.0, 1.0);
                let fill = if percent >= 90.0 {
                    theme.error
                } else if percent >= 75.0 {
                    theme.warning
                } else {
                    theme.success
                };
                row.meter = Some(MeterSpec {
                    width: if width >= 92 { 10 } else { 8 },
                    ratio,
                    fill,
                    empty: theme.muted,
                });
            }
            let mut metadata = format!(
                "{} · {:.0}%",
                jstr(window.get("label"))
                    .or_else(|| jstr(window.get("id")))
                    .unwrap_or_else(|| "window".to_string()),
                percent
            );
            if let Some(reset) = quota_reset_label(window) {
                metadata.push_str(" · ");
                metadata.push_str(&reset);
            }
            row.metadata = metadata;
        } else {
            // A reported window without a known limit gets no meter
            // and an honest "unknown" — never a zero-filled bar
            // (tui-visual-v2 §3.8.1).
            let label = jstr(window.get("label"))
                .or_else(|| jstr(window.get("id")))
                .unwrap_or_else(|| "window".to_string());
            row.metadata = format!("{} · usage unknown", label);
        }
    } else if let Some(detail) = jstr(item.data.get("detail")) {
        row.metadata = detail;
    }
    if jbool(item.data.get("stale")) {
        row.badges.push(Badge::new("⚠", "stale", theme.warning, 1));
    }
    row
}

/// `divergenceItems` from tui.ts.
fn divergence_items(payload: &Value) -> Vec<ListItem> {
    arr(payload.get("comparisons"))
        .iter()
        .map(|c| {
            let provider = jstr(c.get("provider")).unwrap_or_else(|| "?".to_string());
            let verdict = jstr(c.get("verdict")).unwrap_or_else(|| "?".to_string());
            let detail = jstr(c.get("detail"));
            let mut bits: Vec<String> = vec![verdict.clone()];
            if let Some(d) = detail {
                bits.push(d);
            }
            if let Some(quota) = rec(c.get("quota")) {
                bits.push(format!(
                    "quota:{}",
                    jstr(quota.get("status")).unwrap_or_else(|| "?".to_string())
                ));
            }
            if let Some(measured) = rec(c.get("measured")) {
                bits.push(format!(
                    "measured {} tokens",
                    fmt_compact(num_or_null(measured.get("total_tokens")))
                ));
            }
            ListItem {
                label: provider,
                detail: bits.join(" · "),
                data: (*c).clone(),
            }
        })
        .collect()
}

// --- usage / cost overview rows (tui-visual-v2 §3.8.1) ------------------------------

/// One provider's comparison stats, all token counts optional so a
/// missing field stays `—` rather than impersonating zero.
struct ProvStat {
    name: String,
    input: Option<f64>,
    output: Option<f64>,
    cache: Option<f64>,
    total: Option<f64>,
    cost: Option<f64>,
}

fn cache_tokens_for(payload: &Value, provider: &str) -> Option<f64> {
    arr(payload
        .get("cache_tokens")
        .and_then(|c| c.get("providers")))
    .iter()
    .find(|p| jstr(p.get("provider")).as_deref() == Some(provider))
    .map(|p| {
        num_or_null(p.get("cache_read_input_tokens")).unwrap_or(0.0)
            + num_or_null(p.get("cache_creation_input_tokens")).unwrap_or(0.0)
    })
}

fn prov_stats(payload: &Value) -> Vec<ProvStat> {
    arr(payload
        .get("breakdowns")
        .and_then(|b| b.get("by_provider")))
    .iter()
    .map(|r| {
        let name = jstr(r.get("key")).unwrap_or_else(|| "(none)".to_string());
        ProvStat {
            cache: cache_tokens_for(payload, &name),
            name,
            input: num_or_null(r.get("input_tokens")),
            output: num_or_null(r.get("output_tokens")),
            total: num_or_null(r.get("total_tokens")),
            cost: num_or_null(r.get("provider_reported_cost_usd")),
        }
    })
    .collect()
}

fn stat_line(label: &str, value: &str, theme: &Theme) -> BodyRow {
    BodyRow::plain(Line::from(vec![
        Span::styled(format!(" {}", label), theme.muted),
        Span::styled(format!("  {}", value), theme.foreground),
    ]))
}

/// Provider comparison block. `>=80` cols get the aligned table
/// (name, proportional bar, in/out/cache/total columns); narrower
/// widths stack label/value pairs and wrap — digits and units are
/// never cropped (tui-visual-v2 §3.8.1).
fn provider_rows(stats: &[ProvStat], width: u16, theme: &Theme) -> Vec<BodyRow> {
    let mut rows = Vec::new();
    if stats.is_empty() {
        return rows;
    }
    let max_total = stats
        .iter()
        .filter_map(|s| s.total)
        .fold(0.0f64, f64::max);
    let table = width >= 80;
    if table {
        // Column widths from the formatted values so every row aligns.
        let name_w = stats
            .iter()
            .map(|s| display_width(&s.name))
            .max()
            .unwrap_or(0)
            .max(4);
        // Shared fixed bar width per geometry (#549 R3-02): >=16 cells
        // at >=92 cols so provider bars are directly comparable.
        let bar_w = if width >= 92 { 16 } else { 10 };

        let iw = stats
            .iter()
            .map(|s| display_width(&fmt_compact(s.input)))
            .max()
            .unwrap_or(1);
        let ow = stats
            .iter()
            .map(|s| display_width(&fmt_compact(s.output)))
            .max()
            .unwrap_or(1);
        let cw = stats
            .iter()
            .map(|s| display_width(&fmt_compact(s.cache)))
            .max()
            .unwrap_or(1);
        let tw = stats
            .iter()
            .map(|s| display_width(&fmt_compact(s.total)))
            .max()
            .unwrap_or(1);
        for s in stats {
            let name = ellipsize(&sanitize_display(&s.name), name_w);
            let mut spans = vec![Span::styled(format!(" {}", name), theme.foreground)];
            let pad = name_w.saturating_sub(display_width(&name));
            spans.push(Span::raw(" ".repeat(pad + 1)));
            // Bar proportional to the largest known total; the numeric
            // total always accompanies it. Unknown stays distinct from
            // zero — an em-dash, never an empty bar that reads as 0%.
            match s.total {
                Some(t) if max_total > 0.0 => {
                    let filled =
                        ((t / max_total).clamp(0.0, 1.0) * bar_w as f64).round() as usize;
                    spans.push(Span::styled("█".repeat(filled.min(bar_w)), theme.primary));
                    spans.push(Span::styled(
                        "░".repeat(bar_w.saturating_sub(filled)),
                        theme.muted,
                    ));
                }
                Some(_) => {
                    spans.push(Span::styled("░".repeat(bar_w), theme.muted));
                }
                None => {
                    spans.push(Span::styled("—", theme.muted));
                }
            }
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                pad_start(&fmt_compact(s.total), tw),
                theme.foreground.add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw("  in "));
            spans.push(Span::styled(
                pad_start(&fmt_compact(s.input), iw),
                theme.foreground,
            ));
            spans.push(Span::raw("  out "));
            spans.push(Span::styled(
                pad_start(&fmt_compact(s.output), ow),
                theme.foreground,
            ));
            spans.push(Span::raw("  cache "));
            spans.push(Span::styled(
                pad_start(&fmt_compact(s.cache), cw),
                theme.foreground,
            ));
            if let Some(c) = s.cost {
                spans.push(Span::raw("  "));
                spans.push(Span::styled(
                    format!("cost {}", fmt_usd(Some(c))),
                    theme.muted,
                ));
            }
            rows.push(BodyRow::plain(Line::from(spans)));
        }
        return rows;
    }
    // Stacked: name + bar + total on one row, in/out/cache wrapped on
    // the next — wrap_text hard-splits only over-wide words, so a
    // number is never cut mid-value. Column widths are shared across
    // providers so bars, totals, and the stat numbers align vertically
    // (#599 review: tracks must not shift per row).
    let tw = stats
        .iter()
        .map(|s| display_width(&fmt_compact(s.total)))
        .max()
        .unwrap_or(1);
    let iw = stats
        .iter()
        .map(|s| display_width(&fmt_compact(s.input)))
        .max()
        .unwrap_or(1);
    let ow = stats
        .iter()
        .map(|s| display_width(&fmt_compact(s.output)))
        .max()
        .unwrap_or(1);
    let cw = stats
        .iter()
        .map(|s| display_width(&fmt_compact(s.cache)))
        .max()
        .unwrap_or(1);
    const STACK_BAR: usize = 8;
    let cluster_w = STACK_BAR + 1 + tw;
    for s in stats {
        let total_text = pad_start(&fmt_compact(s.total), tw);
        let name = ellipsize(
            &sanitize_display(&s.name),
            (width as usize)
                .saturating_sub(cluster_w + 2)
                .max(4),
        );
        // Right cluster: fixed-width bar + space + right-aligned
        // total — identical geometry on every provider row.
        let used = 1 + display_width(&name);
        let mut spans = vec![Span::styled(format!(" {}", name), theme.foreground)];
        spans.push(Span::raw(" ".repeat(
            (width as usize).saturating_sub(used + cluster_w),
        )));
        match s.total {
            Some(t) if max_total > 0.0 => {
                let filled =
                    ((t / max_total).clamp(0.0, 1.0) * STACK_BAR as f64).round() as usize;
                spans.push(Span::styled(
                    "█".repeat(filled.min(STACK_BAR)),
                    theme.primary,
                ));
                spans.push(Span::styled(
                    "░".repeat(STACK_BAR.saturating_sub(filled)),
                    theme.muted,
                ));
            }
            Some(_) => spans.push(Span::styled("░".repeat(STACK_BAR), theme.muted)),
            None => spans.push(Span::styled("—", theme.muted)),
        }
        spans.push(Span::styled(
            format!(" {}", total_text),
            theme.foreground.add_modifier(Modifier::BOLD),
        ));
        rows.push(BodyRow::plain(Line::from(spans)));

        let stats_text = format!(
            "in {} · out {} · cache {}",
            pad_start(&fmt_compact(s.input), iw),
            pad_start(&fmt_compact(s.output), ow),
            pad_start(&fmt_compact(s.cache), cw)
        );
        for (i, l) in wrap_text(&stats_text, (width as usize).saturating_sub(3))
            .into_iter()
            .enumerate()
        {
            rows.push(BodyRow::plain(Line::from(Span::styled(
                if i == 0 {
                    format!("   {}", l)
                } else {
                    format!("     {}", l)
                },
                theme.muted,
            ))));
        }
        if let Some(c) = s.cost {
            rows.push(stat_line("cost", &fmt_usd(Some(c)), theme));
        }
    }
    rows
}

/// Structured usage/cost overview (tui-visual-v2 §3.8.1): window +
/// provider count, total tokens, provider-reported cost (never a
/// bill), coverage counts, then the provider comparison block. Raw
/// source/debug fields (source block, excluded-event counters,
/// pricing internals) live in the `d` raw-report detail, not here.
fn usage_overview_rows(
    payload: &Value,
    kind: ReportKind,
    window_label: &str,
    width: u16,
    theme: &Theme,
) -> Vec<BodyRow> {
    let mut rows = Vec::new();
    let totals = payload.get("totals").and_then(|v| v.as_object());
    let stats = prov_stats(payload);

    rows.push(BodyRow::plain(dim_line(
        &format!(
            " {} · {} providers reporting usage",
            window_label,
            stats.len()
        ),
        theme,
    )));

    if let Some(t) = totals {
        let total_tokens = num_or_null(t.get("total_tokens"));
        let reported = num_or_null(t.get("provider_reported_cost_usd"));
        let coverage = payload.get("coverage").and_then(|v| v.as_object());
        let cov_providers = arr(coverage.and_then(|c| c.get("providers")));
        // `provider_status` is the adapter capability
        // (supported/unsupported), NOT a health "ok" — counting "ok"
        // here pinned the metric at 0/5 forever (#599 review). Missing
        // or unrecognized statuses simply don't count as supported.
        let providers_supported = cov_providers
            .iter()
            .filter(|p| {
                jstr(p.get("provider_status"))
                    .map(|s| s.eq_ignore_ascii_case("supported"))
                    .unwrap_or(false)
            })
            .count();
        let (sessions_text, providers_text) = match coverage {
            Some(c) => (
                format!(
                    "{}/{} ok",
                    fmt_int(num(c.get("sessions_ok"))),
                    fmt_int(num(c.get("sessions_total"))),
                ),
                format!("{}/{} supported", providers_supported, cov_providers.len()),
            ),
            None => ("—".to_string(), "—".to_string()),
        };
        if width >= 72 {
            rows.push(BodyRow::plain(Line::from(vec![
                Span::styled(" total tokens   ", theme.muted),
                Span::styled(
                    fmt_compact(total_tokens),
                    theme.foreground.add_modifier(Modifier::BOLD),
                ),
                Span::styled("    cost reported ", theme.muted),
                Span::styled(fmt_usd(reported), theme.foreground),
                Span::styled(" · not a bill", theme.muted),
            ])));
        } else {
            rows.push(stat_line("total tokens", &fmt_compact(total_tokens), theme));
            rows.push(BodyRow::plain(Line::from(vec![
                Span::styled(" cost reported  ", theme.muted),
                Span::styled(fmt_usd(reported), theme.foreground),
                Span::styled(" · not a bill", theme.muted),
            ])));
        }
        rows.push(stat_line("sessions", &sessions_text, theme));
        rows.push(stat_line("providers", &providers_text, theme));
    } else {
        rows.push(BodyRow::plain(dim_line("(no totals in payload)", theme)));
    }

    if !stats.is_empty() {
        // Totals/coverage above form the summary band; a rule line
        // separates it from the per-provider rows (#549 R3-02).
        rows.push(BodyRow::plain(Line::from(Span::styled(
            "─".repeat(width as usize),
            theme.border,
        ))));
        let max_total = stats.iter().filter_map(|s| s.total).fold(0.0f64, f64::max);
        let scale = if max_total > 0.0 {
            format!(" · bar = share of max {}", fmt_compact(Some(max_total)))
        } else {
            String::new()
        };
        rows.push(BodyRow::plain(Line::from(vec![
            Span::styled(
                " providers".to_string(),
                theme.muted.add_modifier(Modifier::BOLD),
            ),
            Span::styled(scale, theme.muted),
        ])));
        rows.extend(provider_rows(&stats, width, theme));
    }

    if matches!(kind, ReportKind::Cost) {
        if let Some(cost) = payload.get("cost").and_then(|v| v.as_object()) {
            let estimate = num_or_null(cost.get("estimated_cost_usd"));
            let complete = jbool(cost.get("estimate_complete"));
            let priced = fmt_int(num(cost.get("priced_models")));
            let unpriced = arr(cost.get("unpriced_models")).len();
            rows.push(BodyRow::plain(Line::from(vec![
                Span::styled(" estimated cost ", theme.muted),
                Span::styled(
                    fmt_usd(estimate),
                    theme.foreground.add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        " · {} · priced {} · unpriced {} — not a bill",
                        if complete { "complete" } else { "partial" },
                        priced,
                        unpriced
                    ),
                    theme.muted,
                ),
            ])));
            if let Some(disclaimer) = jstr(cost.get("disclaimer")) {
                for l in wrap_text(
                    &sanitize_display(&disclaimer),
                    (width as usize).saturating_sub(1),
                ) {
                    rows.push(BodyRow::plain(dim_line(&format!(" {}", l), theme)));
                }
            }
        }
    }

    // Honest notices only — payload `hint`/`warnings` stay visible;
    // debug counters and the source block moved to the `d` detail.
    if let Some(hint) = jstr(payload.get("hint")) {
        rows.push(BodyRow::plain(dim_line(&format!(" {}", hint), theme)));
    }
    for w in arr(payload.get("warnings")) {
        if let Some(w) = jstr(Some(w)) {
            rows.push(BodyRow::plain(Line::from(Span::styled(
                format!(" warning: {}", sanitize_display(&w)),
                theme.warning,
            ))));
        }
    }
    rows
}

// --- breakdown browsing (usage / cost `b` key) ----------------------------------------

const BREAKDOWN_DIMS: [&str; 6] = [
    "by_provider",
    "by_model",
    "by_host",
    "by_project",
    "by_session",
    "by_pane",
];

/// A modal select list pushed on the screen stack.
struct SelectView {
    title: String,
    items: Vec<ListItem>,
    filterable: bool,
    cursor: usize,
    query: String,
    filter_mode: bool,
    kind: SelectKind,
}

#[derive(Clone)]
enum SelectKind {
    /// Window preset picker (usage/cost/divergence).
    Window,
    /// Breakdown dimension picker (needs parent payload — found on the stack).
    Breakdowns,
    /// Rows of one breakdown dimension.
    BreakdownRows { dim: String },
}

impl SelectView {
    fn filtered(&self) -> Vec<&ListItem> {
        let q = self.query.to_lowercase();
        self.items
            .iter()
            .filter(|i| {
                q.is_empty()
                    || format!("{} {}", i.label, i.detail)
                        .to_lowercase()
                        .contains(&q)
            })
            .collect()
    }

    fn handle_key(&mut self, key: KeyEvent) -> SelectOutcome {
        if key.kind != event::KeyEventKind::Press {
            return SelectOutcome::Consumed;
        }
        if self.filter_mode {
            match key.code {
                KeyCode::Esc => {
                    self.filter_mode = false;
                    self.query.clear();
                }
                KeyCode::Enter => self.filter_mode = false,
                KeyCode::Backspace => {
                    self.query.pop();
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.query.push(c);
                }
                _ => {}
            }
            return SelectOutcome::Consumed;
        }
        let n = self.filtered().len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => SelectOutcome::Pop,
            KeyCode::Enter => {
                let n = self.filtered().len();
                let idx = self.cursor.min(n.saturating_sub(1));
                let item = self.filtered().get(idx).map(|i| (*i).clone());
                match item {
                    Some(item) => SelectOutcome::Choose(item),
                    None => SelectOutcome::Consumed,
                }
            }
            KeyCode::Char('/') if self.filterable => {
                self.filter_mode = true;
                SelectOutcome::Consumed
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if n > 0 {
                    self.cursor = (self.cursor + 1).min(n - 1);
                }
                SelectOutcome::Consumed
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.cursor = self.cursor.saturating_sub(1);
                SelectOutcome::Consumed
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if n > 0 {
                    self.cursor = (self.cursor + 10).min(n - 1);
                }
                SelectOutcome::Consumed
            }
            KeyCode::PageUp => {
                self.cursor = self.cursor.saturating_sub(10);
                SelectOutcome::Consumed
            }
            KeyCode::Home => {
                self.cursor = 0;
                SelectOutcome::Consumed
            }
            KeyCode::End => {
                if n > 0 {
                    self.cursor = n - 1;
                }
                SelectOutcome::Consumed
            }
            _ => SelectOutcome::Consumed,
        }
    }
}

enum SelectOutcome {
    Consumed,
    Pop,
    Choose(ListItem),
}

// --- screens -------------------------------------------------------------------------

// --- screens (tui-surfaces/v2, ADR-0039) --------------------------------------
//
// The GUI usage surface is a report console: a report-kind selector, a
// filter bar (provider/from/to), quota cards with state badges, and
// report bodies with totals/breakdown tables. The TUI mirrors that as
// a single sectioned console — no docked panels:
//
//   state strip   report title + load state + [ reload ]/[ force ] chips
//   tab strip     usage | quota | cost | divergence  (GUI report selector)
//                 + provider field + window chip      (GUI FilterBar)
//   body          item rows (quota/divergence) or report lines (usage/cost)
//   status        hints
//
// Overlays: breakdown/window Select menus and the Detail expanded pager.
// Every pointer op keeps a keyboard equivalent (contract §5).

/// Report sections — the GUI report-kind selector as tabs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Section {
    Usage,
    Quota,
    Cost,
    Divergence,
}

impl Section {
    const ALL: [Section; 4] = [
        Section::Usage,
        Section::Quota,
        Section::Cost,
        Section::Divergence,
    ];

    fn label(self) -> &'static str {
        match self {
            Section::Usage => "usage",
            Section::Quota => "quota",
            Section::Cost => "cost",
            Section::Divergence => "divergence",
        }
    }

    fn kind(self) -> ReportKind {
        match self {
            Section::Usage => ReportKind::Usage,
            Section::Quota => ReportKind::Quota,
            Section::Cost => ReportKind::Cost,
            Section::Divergence => ReportKind::Divergence,
        }
    }

    fn index(self) -> usize {
        Section::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

/// Hit-id encoding for the console (topmost match wins).
const HIT_REFRESH: u32 = 1;
const HIT_FORCE: u32 = 2;
const HIT_TAB_BASE: u32 = 10; // + section index
const HIT_PROVIDER: u32 = 100;
const HIT_WINDOW: u32 = 101;
const HIT_ITEM_BASE: u32 = 1_000; // + filtered row position
const HIT_MENU_BASE: u32 = 5_000; // + select row position

enum Screen {
    /// The sectioned console (always the stack bottom).
    Surface,
    /// Menu overlay (window presets, breakdown dims/rows).
    Select(SelectView),
    /// Expanded pager (item detail / breakdown entry).
    Detail {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
}

struct App {
    screens: Vec<Screen>,
    section: Section,
    /// Lazily created report views, one per section.
    views: Vec<Option<ReportView>>,
    /// Provider filter field (GUI FilterBar provider input).
    provider: hoxay_tui::elements::FieldState,
    provider_focus: bool,
    notice: String,
    hits: HitMap,
    /// Semantic theme (`tui-visual-v1`) resolved at launch.
    theme: Theme,
}

impl App {
    fn new() -> Self {
        App {
            screens: vec![Screen::Surface],
            section: Section::Usage,
            views: vec![None, None, None, None],
            provider: hoxay_tui::elements::FieldState::empty(),
            provider_focus: false,
            notice: String::new(),
            hits: hoxay_tui::elements::HitMap::new(),
            theme: Theme::for_terminal(),
        }
    }

    fn view(&mut self) -> &mut ReportView {
        let idx = self.section.index();
        if self.views[idx].is_none() {
            self.views[idx] = Some(ReportView::new(self.section.kind()));
        }
        self.views[idx].as_mut().unwrap()
    }

    fn view_ref(&self) -> Option<&ReportView> {
        self.views[self.section.index()].as_ref()
    }

    fn set_section(&mut self, section: Section) {
        self.section = section;
        self.provider_focus = false;
        // Pre-create so the tab shows an honest loading state immediately.
        let _ = self.view();
    }

    fn poll_loads(&mut self) {
        for v in self.views.iter_mut().flatten() {
            v.poll_load();
        }
    }

    /// Commit the provider field into the active view and reload.
    fn commit_provider(&mut self) {
        let text = self.provider.text.trim().to_string();
        self.provider_focus = false;
        let view = self.view();
        if view.provider != text {
            view.provider = text;
            view.provider_ids.clear();
            view.start_load(false);
        }
    }

    fn open_window_menu(&mut self) {
        let items = WINDOW_ORDER
            .iter()
            .map(|w| ListItem {
                label: w.label().to_string(),
                detail: match w.span_ms() {
                    Some(_) => "bounded window".to_string(),
                    None => "no --from bound".to_string(),
                },
                data: serde_json::json!({ "window": w.label() }),
            })
            .collect();
        self.screens.push(Screen::Select(SelectView {
            title: "window".to_string(),
            items,
            filterable: false,
            cursor: 0,
            query: String::new(),
            filter_mode: false,
            kind: SelectKind::Window,
        }));
    }

    /// 'b' on usage/cost: breakdown-dimension menu (payload rows only).
    fn open_breakdown_menu(&mut self) {
        let dims: Vec<ListItem> = BREAKDOWN_DIMS
            .iter()
            .filter_map(|d| {
                let rows = self
                    .view_ref()?
                    .payload
                    .as_ref()?
                    .get("breakdowns")?
                    .get(*d)?
                    .as_array()?;
                if rows.is_empty() {
                    return None;
                }
                Some(ListItem {
                    label: d.to_string(),
                    detail: format!("{} rows", rows.len()),
                    data: serde_json::json!({ "dim": d }),
                })
            })
            .collect();
        if dims.is_empty() {
            self.notice = "no breakdown rows in current report".to_string();
        } else {
            self.screens.push(Screen::Select(SelectView {
                title: "breakdowns".to_string(),
                items: dims,
                filterable: true,
                cursor: 0,
                query: String::new(),
                filter_mode: false,
                kind: SelectKind::Breakdowns,
            }));
        }
    }

    fn resolve_select(&mut self, item: ListItem, kind: SelectKind) {
        match kind {
            SelectKind::Window => {
                let label = item.label.clone();
                if let Some(w) = WINDOW_ORDER.iter().find(|w| w.label() == label) {
                    let view = self.view();
                    view.window = *w;
                    view.scroll = 0;
                    view.start_load(false);
                }
            }
            SelectKind::Breakdowns => {
                let dim = item.label.clone();
                let rows = self
                    .view_ref()
                    .and_then(|v| v.payload.as_ref())
                    .and_then(|p| p.get("breakdowns"))
                    .and_then(|b| b.get(dim.as_str()))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let items = rows
                    .iter()
                    .map(|r| ListItem {
                        label: jstr(r.get("key")).unwrap_or_else(|| "(none)".to_string()),
                        detail: format!(
                            "events={} total_tokens={}",
                            fmt_int(num(r.get("events"))),
                            fmt_int(num(r.get("total_tokens"))),
                        ),
                        data: r.clone(),
                    })
                    .collect();
                self.screens.push(Screen::Select(SelectView {
                    title: dim.clone(),
                    items,
                    filterable: true,
                    cursor: 0,
                    query: String::new(),
                    filter_mode: false,
                    kind: SelectKind::BreakdownRows { dim },
                }));
            }
            SelectKind::BreakdownRows { dim } => {
                let key = jstr(item.data.get("key")).unwrap_or_else(|| "(none)".to_string());
                self.screens.push(Screen::Detail {
                    title: format!("{} — {}", dim, key),
                    lines: json_lines(&item.data, 400),
                    scroll: 0,
                });
            }
        }
    }

    // --- input ------------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != event::KeyEventKind::Press {
            return true;
        }
        self.poll_loads();
        match self.screens.last_mut() {
            Some(Screen::Select(sel)) => {
                let kind = sel.kind.clone();
                match sel.handle_key(key) {
                    SelectOutcome::Consumed => true,
                    SelectOutcome::Pop => {
                        self.screens.pop();
                        true
                    }
                    SelectOutcome::Choose(item) => {
                        self.screens.pop();
                        // Choosing a breakdown row consumes both menus —
                        // detail Esc should land on the console, not
                        // resurface the dimension picker.
                        if matches!(kind, SelectKind::BreakdownRows { .. })
                            && matches!(
                                self.screens.last(),
                                Some(Screen::Select(s))
                                    if matches!(s.kind, SelectKind::Breakdowns)
                            )
                        {
                            self.screens.pop();
                        }
                        self.resolve_select(item, kind);
                        true
                    }
                }
            }
            Some(Screen::Detail { scroll, lines, .. }) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                    self.screens.pop();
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
                    *scroll = usize::MAX / 2;
                    true
                }
                _ => true,
            },
            _ => self.handle_surface_key(key),
        }
    }

    fn handle_surface_key(&mut self, key: KeyEvent) -> bool {
        // Provider field editing has priority while focused.
        if self.provider_focus {
            match key.code {
                KeyCode::Esc => self.provider_focus = false,
                KeyCode::Enter => self.commit_provider(),
                KeyCode::Backspace => self.provider.backspace(),
                KeyCode::Delete => self.provider.delete(),
                KeyCode::Left => self.provider.move_left(),
                KeyCode::Right => self.provider.move_right(),
                KeyCode::Home => self.provider.cursor = 0,
                KeyCode::End => self.provider.cursor = self.provider.text.chars().count(),
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.provider.insert(c)
                }
                _ => {}
            }
            return true;
        }

        // Section tabs: 1-4 and Tab/Shift-Tab cycle.
        if let KeyCode::Char(c @ '1'..='4') = key.code {
            if !key.modifiers.contains(KeyModifiers::CONTROL) {
                self.set_section(Section::ALL[(c as usize) - ('1' as usize)]);
                return true;
            }
        }
        match key.code {
            KeyCode::Tab => {
                let i = (self.section.index() + 1) % Section::ALL.len();
                self.set_section(Section::ALL[i]);
                return true;
            }
            KeyCode::BackTab => {
                let i = (self.section.index() + Section::ALL.len() - 1) % Section::ALL.len();
                self.set_section(Section::ALL[i]);
                return true;
            }
            _ => {}
        }

        // Console-level keys intercepted before delegating to the view:
        // 'p' focuses the provider field (was: cycle providers), 'w'
        // opens the window preset menu (was: cycle), 'b' breakdowns.
        match key.code {
            KeyCode::Char('p') => {
                self.provider_focus = true;
                return true;
            }
            KeyCode::Char('w') if self.view_ref().map(|v| v.windowed).unwrap_or(false) => {
                self.open_window_menu();
                return true;
            }
            KeyCode::Char('b') if matches!(self.section, Section::Usage | Section::Cost) => {
                self.open_breakdown_menu();
                return true;
            }
            // `d` opens the raw report payload — source/debug fields
            // the overview deliberately does not print (tui-visual-v2
            // §3.8.1: raw fields move to detail).
            KeyCode::Char('d')
                if !self.view_ref().map(|v| v.list_mode()).unwrap_or(false) =>
            {
                if let Some(p) = self.view_ref().and_then(|v| v.payload.clone()) {
                    let title = self.view_ref().map(|v| v.title()).unwrap_or("report");
                    self.screens.push(Screen::Detail {
                        title: format!("{} — raw report", title),
                        lines: json_lines(&p, 400),
                        scroll: 0,
                    });
                }
                return true;
            }
            _ => {}
        }

        // Enter on a list-mode view opens the detail pager.
        if key.code == KeyCode::Enter {
            let open = self
                .view_ref()
                .map(|v| v.list_mode() && !v.filtered_indices().is_empty())
                .unwrap_or(false);
            if open {
                let view = self.view();
                let idx = view.filtered_indices().get(view.sel).copied();
                if let Some(idx) = idx {
                    let item = view.items[idx].clone();
                    self.screens.push(Screen::Detail {
                        title: item.label.clone(),
                        lines: json_lines(&item.data, 400),
                        scroll: 0,
                    });
                    return true;
                }
            }
        }

        // Everything else belongs to the active report view
        // (scroll/select/filter/reload keys). Esc quits at the root.
        let consumed = self.view().handle_key(key);
        consumed || key.code != KeyCode::Esc
    }

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        self.poll_loads();
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let menu_open = matches!(self.screens.last(), Some(Screen::Select(_)));
                match self.hits.hit(mouse.column, mouse.row) {
                    // While a Select dialog is open only its own rows
                    // act; any other click closes it (contract §3.1).
                    Some(id)
                        if menu_open && !(HIT_MENU_BASE..HIT_MENU_BASE + 1_000).contains(&id) =>
                    {
                        self.screens.pop();
                    }
                    Some(id) => self.dispatch_hit(id),
                    None if menu_open => {
                        self.screens.pop();
                    }
                    None => {}
                }
            }
            MouseEventKind::ScrollUp => self.scroll_wheel(-3),
            MouseEventKind::ScrollDown => self.scroll_wheel(3),
            _ => {}
        }
    }

    fn scroll_wheel(&mut self, delta: isize) {
        match self.screens.last_mut() {
            Some(Screen::Detail { scroll, lines, .. }) => {
                let max = lines.len().saturating_sub(1);
                *scroll = (*scroll as isize + delta).clamp(0, max as isize) as usize;
            }
            Some(Screen::Select(sel)) => {
                sel.cursor = (sel.cursor as isize + delta.signum())
                    .clamp(0, sel.filtered().len().saturating_sub(1) as isize)
                    as usize;
            }
            _ => {
                let view = self.view();
                if view.list_mode() {
                    let n = view.filtered_indices().len();
                    if n > 0 {
                        view.sel =
                            (view.sel as isize + delta.signum()).clamp(0, n as isize - 1) as usize;
                    }
                } else {
                    view.scroll = (view.scroll as isize + delta).max(0) as usize;
                }
            }
        }
    }

    fn dispatch_hit(&mut self, id: u32) {
        if id == HIT_REFRESH {
            self.view().start_load(false);
            return;
        }
        if id == HIT_FORCE {
            if self.view_ref().map(|v| v.refreshable).unwrap_or(false) {
                self.view().start_load(true);
            }
            return;
        }
        if (HIT_TAB_BASE..HIT_TAB_BASE + 4).contains(&id) {
            let i = (id - HIT_TAB_BASE) as usize;
            if let Some(s) = Section::ALL.get(i) {
                self.set_section(*s);
            }
            return;
        }
        match id {
            HIT_PROVIDER => self.provider_focus = true,
            HIT_WINDOW => self.open_window_menu(),
            id if (HIT_MENU_BASE..HIT_MENU_BASE + 1_000).contains(&id) => {
                // Menu row click: move cursor and choose, like Enter.
                let pos = (id - HIT_MENU_BASE) as usize;
                if let Some(Screen::Select(sel)) = self.screens.last_mut() {
                    let n = sel.filtered().len();
                    if pos < n {
                        sel.cursor = pos;
                        let item = sel.filtered()[pos].clone();
                        let kind = sel.kind.clone();
                        self.screens.pop();
                        self.resolve_select(item, kind);
                    }
                }
            }
            _ => {
                if (HIT_ITEM_BASE..HIT_ITEM_BASE + 900).contains(&id) {
                    // Item row click: select + open detail (keyboard:
                    // j/k then Enter).
                    let pos = (id - HIT_ITEM_BASE) as usize;
                    let view = self.view();
                    if let Some(idx) = view.filtered_indices().get(pos).copied() {
                        view.sel = pos;
                        let item = view.items[idx].clone();
                        self.screens.push(Screen::Detail {
                            title: item.label.clone(),
                            lines: json_lines(&item.data, 400),
                            scroll: 0,
                        });
                    }
                }
            }
        }
    }

    // --- render -----------------------------------------------------------------

    /// Body rows for the active section (text report or item list).
    fn body_rows(&mut self, width: u16, theme: &Theme) -> Vec<BodyRow> {
        let mut rows = Vec::new();
        let view = self.view();
        if view.loading && view.payload.is_none() && view.error.is_none() {
            rows.push(BodyRow::plain(dim_line("loading…", theme)));
            return rows;
        }
        if let Some(err) = &view.error {
            rows.push(BodyRow::plain(Line::from(Span::styled(
                format!("error: {}", sanitize_display(err)),
                theme.error,
            ))));
            return rows;
        }
        if view.list_mode() {
            let indices = view.filtered_indices();
            if indices.is_empty() {
                rows.push(BodyRow::plain(dim_line(
                    if view.query.is_empty() {
                        "no items"
                    } else {
                        "no items match filter"
                    },
                    theme,
                )));
                return rows;
            }
            for (pos, &idx) in indices.iter().enumerate() {
                let item = &view.items[idx];
                let cursor = pos == view.sel;
                let mut row = if matches!(view.kind, ReportKind::Quota) {
                    quota_row_model(item, width, theme)
                } else {
                    let mut row = ListRow::new(&item.label);
                    row.metadata = sanitize_display(&item.detail);
                    row
                };
                row.selected = cursor;
                row.marker = Some((
                    if cursor { "▌ " } else { "  " }.to_string(),
                    if cursor { theme.primary } else { theme.muted },
                ));
                let composed = render_list_row(&row, width, theme);
                rows.push(BodyRow {
                    line: composed.line,
                    hits: vec![(HIT_ITEM_BASE + pos as u32, 0, width)],
                });
            }
            return rows;
        }
        // Structured overview (usage / cost): summary metrics +
        // provider comparison; raw payload fields live behind `d`.
        if let Some(p) = &view.payload {
            let window_label = view.window.label();
            let kind = view.kind;
            for row in usage_overview_rows(p, kind, window_label, width, theme) {
                rows.push(row);
            }
        } else {
            rows.push(BodyRow::plain(dim_line("no data yet", theme)));
        }
        rows
    }
}

struct BodyRow {
    line: Line<'static>,
    hits: Vec<(u32, u16, u16)>,
}

impl BodyRow {
    fn plain(line: Line<'static>) -> Self {
        BodyRow {
            line,
            hits: Vec::new(),
        }
    }
}

fn dim_line(text: &str, theme: &Theme) -> Line<'static> {
    Line::from(Span::styled(text.to_string(), theme.muted))
}

fn render(app: &mut App, frame: &mut ratatui::Frame) {
    app.hits.clear();
    let area = frame.area();
    app.poll_loads();

    // A pushed Detail screen replaces the whole console with a
    // chromeless canvas (tui-visual-v1 §4.5); the sectioned console
    // stays underneath a Select dialog.
    if let Some(Screen::Detail {
        title,
        lines,
        scroll,
    }) = app.screens.last()
    {
        let theme = app.theme.clone();
        render_detail_canvas(frame, area, title, lines, *scroll, &theme);
        return;
    }

    let Some(bands) = console_bands(area) else {
        frame.render_widget(Paragraph::new(resize_hint(area, &app.theme)), area);
        return;
    };

    render_console(app, frame, bands);

    // Select menus draw as a raised dialog over the console.
    if matches!(app.screens.last(), Some(Screen::Select(_))) {
        render_menu_overlay(app, frame, area);
    }
}

fn render_console(app: &mut App, frame: &mut ratatui::Frame, bands: ConsoleBands) {
    let body = bands.body;
    let width = bands.context.width;
    let theme = app.theme.clone();
    // Context strip (tui-visual-v2 §3.8.1): `usage — <section>` + load
    // state/notice left, `reload`/`force` actions right-aligned through
    // `context_strip`. `force` stays visible but disabled on reports
    // without --refresh support (§3.8.1: disabled with reason, never
    // hidden into a different affordance).
    let view_title = app.view_ref().map(|v| v.title()).unwrap_or("usage");
    let state = match app.view_ref() {
        Some(v) if v.loading => "loading…".to_string(),
        Some(v) if v.error.is_some() => format!("error: {}", v.error.as_deref().unwrap_or("")),
        Some(v) if v.list_mode() => format!("{} items", v.filtered_indices().len()),
        Some(_) => String::new(),
        None => String::new(),
    };
    let refreshable = app.view_ref().map(|v| v.refreshable).unwrap_or(false);
    let mut left: Vec<Span<'static>> = vec![
        Span::styled(
            format!(" {} — {} ", view_title, app.section.label()),
            theme.foreground.add_modifier(Modifier::BOLD),
        ),
        Span::styled(state, theme.muted),
    ];
    if !app.notice.is_empty() {
        left.push(Span::styled(
            format!("  {}", sanitize_display(&app.notice)),
            theme.warning,
        ));
    }
    let actions = vec![
        RowAction::secondary("reload", true),
        RowAction::secondary("force", refreshable),
    ];
    let ctx_hits = [HIT_REFRESH, HIT_FORCE];
    let (strip, rects) = context_strip(left, &actions, bands.context.width, &theme);
    frame.render_widget(Paragraph::new(strip), bands.context);
    for ((x, w), hit) in rects.iter().zip(ctx_hits.iter()) {
        app.hits
            .push(*hit, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
    }

    // Scope strip: section tabs + provider field + window chip.
    let scope = bands.scope;
    let y = scope.y;
    let mut spans: Vec<Span> = Vec::new();
    let mut x = scope.x;
    // Reserve room for the provider field + window chip on the right so
    // tabs never collide with them at narrow widths.
    // Below 56 cols the provider/window cluster is hidden entirely —
    // tabs keep the full strip (fields remain keyboard-editable).
    let show_cluster = width >= 56;
    let right_reserve = if !show_cluster {
        0
    } else if app.view_ref().map(|v| v.windowed).unwrap_or(true) {
        34
    } else {
        12
    };
    let tab_limit = scope.x + width.saturating_sub(right_reserve);
    for (i, s) in Section::ALL.iter().enumerate() {
        let label = s.label();
        let active = *s == app.section;
        let w = label.len() as u16 + 2;
        if x + w > tab_limit {
            break;
        }
        let text = format!(" {} ", label);
        spans.push(Span::styled(
            text,
            if active { theme.primary } else { theme.muted },
        ));
        app.hits
            .push(HIT_TAB_BASE + i as u32, Rect::new(x, y, w, 1));
        x += w;
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect::new(scope.x, y, width, 1),
    );

    // Right side: provider field + window chip.
    let provider_display = if app.provider.text.is_empty() && !app.provider_focus {
        "(all)".to_string()
    } else {
        app.provider.text.clone()
    };
    let field_text = format!(" provider: {}", provider_display);
    let field_w =
        UnicodeWidthStr::width(field_text.as_str()) as u16 + u16::from(app.provider_focus);
    let windowed = app.view_ref().map(|v| v.windowed).unwrap_or(false);
    let (win_spans, win_w) = if windowed {
        let label = app
            .view_ref()
            .map(|v| v.window.label().to_string())
            .unwrap_or_default();
        button(&label, ButtonKind::Secondary, true, false, &theme)
    } else {
        (Vec::new(), 0)
    };
    let cluster_w = field_w + if windowed { win_w + 2 } else { 0 };
    if show_cluster && cluster_w + 8 < width {
        let rx = scope.x + width - cluster_w - 1;
        let mut line_spans = vec![
            Span::styled(" provider: ", theme.muted),
            Span::styled(
                provider_display,
                if app.provider_focus {
                    theme.foreground
                } else {
                    theme.muted
                },
            ),
        ];
        if app.provider_focus {
            line_spans.push(Span::styled("▏", theme.primary));
        }
        frame.render_widget(
            Paragraph::new(Line::from(line_spans)),
            Rect::new(rx, y, field_w, 1),
        );
        app.hits
            .push(HIT_PROVIDER, Rect::new(rx, y, 30.min(width / 3), 1));
        if windowed {
            let wx = rx + field_w + 2;
            frame.render_widget(
                Paragraph::new(Line::from(win_spans)),
                Rect::new(wx, y, win_w, 1),
            );
            app.hits.push(HIT_WINDOW, Rect::new(wx, y, win_w, 1));
        }
    }

    // Body rows with scroll.
    let rows = app.body_rows(body.width, &theme);
    let visible = body.height as usize;
    // Scroll position: list-mode uses view.sel tracking; text mode uses
    // view.scroll. Compute a unified top.
    let (top, _total) = body_scroll_state(app, &rows, visible);
    for (i, row) in rows.iter().skip(top).take(visible).enumerate() {
        let ry = body.y + i as u16;
        for (hit, hx, hw) in &row.hits {
            app.hits.push(*hit, Rect::new(body.x + hx, ry, *hw, 1));
        }
        frame.render_widget(
            Paragraph::new(row.line.clone()),
            Rect::new(body.x, ry, body.width, 1),
        );
    }

    // Status line. Report views scroll rather than select, so they do
    // not advertise `enter detail`.
    let list_mode = app.view_ref().map(|v| v.list_mode()).unwrap_or(false);
    let hints: Vec<KeyHint> = if list_mode {
        vec![
            KeyHint::new("1-4", "sections"),
            KeyHint::new("tab", "cycle"),
            KeyHint::new("p", "provider"),
            KeyHint::new("w", "window"),
            KeyHint::new("b", "breakdowns"),
            KeyHint::new("r", "reload"),
            KeyHint::new("j/k", "move"),
            KeyHint::new("enter", "detail"),
        ]
    } else {
        vec![
            KeyHint::new("1-4", "sections"),
            KeyHint::new("tab", "cycle"),
            KeyHint::new("p", "provider"),
            KeyHint::new("w", "window"),
            KeyHint::new("b", "breakdowns"),
            KeyHint::new("d", "raw"),
            KeyHint::new("r", "reload"),
            KeyHint::new("j/k", "scroll"),
        ]
    };
    let footer = console_footer_text("", &hints, width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {footer}"),
            theme.muted,
        ))),
        Rect::new(bands.status.x, bands.status.y, bands.status.width, 1),
    );
}

/// Unified scroll top for the body: list-mode tracks `sel`, text mode
/// tracks `scroll`.
fn body_scroll_state(app: &mut App, rows: &[BodyRow], visible: usize) -> (usize, usize) {
    let view = app.view();
    if view.list_mode() {
        let top = view.sel.saturating_sub(visible.saturating_sub(1));
        (top.min(rows.len().saturating_sub(1)), rows.len())
    } else {
        (
            view.scroll.min(rows.len().saturating_sub(visible.max(1))),
            rows.len(),
        )
    }
}

fn render_menu_overlay(app: &mut App, frame: &mut ratatui::Frame, area: Rect) {
    let theme = app.theme.clone();
    let Some(Screen::Select(sel)) = app.screens.last() else {
        return;
    };
    let title = sel.title.clone();
    let filterable = sel.filterable;
    let query = sel.query.clone();
    let filter_mode = sel.filter_mode;
    let cursor = sel.cursor;
    let filtered: Vec<ListItem> = sel.filtered().into_iter().cloned().collect();

    // Compact raised dialog sized to the filtered list (header +
    // blank + optional filter line + items + 2 borders).
    let want = filtered.len() + usize::from(filterable) + 3;
    let list_h = want
        .clamp(6, 18)
        .min(area.height.saturating_sub(8) as usize);
    let h = (list_h as u16 + 4).min(area.height).max(4);
    let rect = shell::dialog_rect(area, DialogWidth::Large, h);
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
    let visible = body_h.saturating_sub(usize::from(filterable));
    let scroll_top = cursor.saturating_sub(visible.saturating_sub(1));

    let mut all: Vec<Line<'static>> = vec![
        dialog_header(&sanitize_display(&title), "esc", &theme, inner.width),
        Line::from(""),
    ];
    if filterable {
        let q = if filter_mode {
            format!("/{}▏", sanitize_display(&query))
        } else if query.is_empty() {
            "/ filter".to_string()
        } else {
            format!("/ {}", sanitize_display(&query))
        };
        all.push(Line::from(vec![
            Span::styled("/", theme.primary),
            Span::styled(
                clip(&q[1..], inner.width as usize),
                if filter_mode {
                    theme.foreground
                } else {
                    theme.muted
                },
            ),
        ]));
    }
    for (i, item) in filtered.iter().enumerate().skip(scroll_top).take(visible) {
        let active = i == cursor;
        let marker_style = if active { theme.primary } else { theme.muted };
        let label_style = if active {
            theme.foreground.add_modifier(Modifier::BOLD)
        } else {
            theme.foreground
        };
        let mut spans = vec![Span::styled(
            if active { "▌ " } else { "  " }.to_string(),
            marker_style,
        )];
        spans.push(Span::styled(
            ellipsize(&item.label, (inner.width as usize).saturating_sub(30)),
            label_style,
        ));
        if !item.detail.is_empty() {
            spans.push(Span::styled(
                format!("  {}", ellipsize(&item.detail, 40)),
                theme.muted,
            ));
        }
        let line = Line::from(spans);
        let line = if active {
            pad_row(line, inner.width, theme.selected)
        } else {
            line
        };
        all.push(line);
        // Item rows sit below header + blank + optional filter line.
        let chrome = 2 + usize::from(filterable);
        let ry = inner.y + chrome as u16 + (i - scroll_top) as u16;
        if ry < inner.y + inner.height {
            app.hits.push(
                HIT_MENU_BASE + i as HitId,
                Rect::new(inner.x, ry, inner.width, 1),
            );
        }
    }
    if filtered.is_empty() {
        all.push(Line::from(Span::styled("(empty)", theme.muted)));
    }
    while all.len() < body_h + 2 {
        all.push(Line::from(""));
    }
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(all).block(block), rect);
}

/// Chromeless scroll canvas for the Detail screen (tui-visual-v1
/// §4.5): bold title, `─` rule, wrapped body lines, muted footer with
/// key hint left and `n/m` position right.
fn render_detail_canvas(
    frame: &mut ratatui::Frame,
    area: Rect,
    title: &str,
    lines: &[String],
    scroll: usize,
    theme: &Theme,
) {
    let width = area.width as usize;
    if width == 0 || area.height < 4 {
        return;
    }
    let title_text = clip(&sanitize_display(title), width.saturating_sub(13));
    let title_w = 1 + UnicodeWidthStr::width(title_text.as_str());
    let gap = width.saturating_sub(title_w + 9);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!(" {title_text}"),
                theme.foreground.add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(gap)),
            Span::styled("esc close", theme.muted),
        ])),
        Rect::new(area.x, area.y, area.width, 1),
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled("─".repeat(width), theme.border))),
        Rect::new(area.x, area.y + 1, area.width, 1),
    );
    let body_area = Rect::new(
        area.x,
        area.y + 2,
        area.width,
        area.height.saturating_sub(3),
    );
    let height = body_area.height as usize;
    if height == 0 {
        return;
    }
    let max_scroll = lines.len().saturating_sub(height);
    let top = scroll.min(max_scroll);
    let mut out: Vec<Line<'static>> = Vec::new();
    for l in lines.iter().skip(top).take(height.saturating_sub(1)) {
        out.push(Line::from(Span::styled(
            clip(&sanitize_display(l), width),
            theme.foreground,
        )));
    }
    while out.len() + 1 < height {
        out.push(Line::from(""));
    }
    let pos = if lines.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", (top + 1).min(lines.len()), lines.len())
    };
    let hint = "j/k scroll · esc close";
    let hint_w = UnicodeWidthStr::width(hint);
    let gap = width.saturating_sub(hint_w + 1 + pos.len());
    out.push(Line::from(vec![
        Span::styled(format!(" {hint}"), theme.muted),
        Span::raw(" ".repeat(gap)),
        Span::styled(pos, theme.muted),
    ]));
    frame.render_widget(Paragraph::new(out), body_area);
}

// --- entrypoint ------------------------------------------------------------------------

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
            eprintln!("usage: failed to open TUI pane (herdr {}): {}", bin, detail);
            1
        }
        Err(e) => {
            eprintln!("usage: failed to open TUI pane (herdr {}): {}", bin, e);
            1
        }
    }
}

const NON_TTY_NOTICE: [&str; 2] = [
    "rebuildup.usage TUI requires an interactive terminal.",
    "CLI equivalent: usage <capability|usage|quota|cost|divergence>",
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

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("usage tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);
    let _ = crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture);

    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("usage tui failed: {}", err);
            return 1;
        }
    };
    // NOTE: no terminal.clear() here — ratatui's clear() queries the
    // cursor position (ESC[6n) and blocks ~2s on terminals that never
    // answer DSR. EnterAlternateScreen already gives a blank screen,
    // and the first draw repaints fully.

    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| render(&mut app, frame))?;
            if event::poll(Duration::from_millis(50))? {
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

    let _ = terminal.show_cursor();
    let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableMouseCapture);
    crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen).ok();
    crossterm::terminal::disable_raw_mode().ok();

    match result {
        Ok(()) => {
            let _ = writeln!(io::stderr(), "usage TUI closed");
            0
        }
        Err(err) => {
            eprintln!("usage tui failed: {}", err);
            1
        }
    }
}

/// `usage tui [main|--open]` entrypoint; returns the exit code.
pub fn run(args: &[String]) -> i32 {
    tui_main(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hoxay_tui::testkit::{area_text, find_text, row_text};
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn usage_payload() -> Value {
        json!({
            "totals": {
                "events": 11, "sessions_with_usage": 2,
                "input_tokens": 12400000, "output_tokens": 340000,
                "cache_read_input_tokens": 80000000,
                "cache_creation_input_tokens": 8000000,
                "total_tokens": 100400000,
                "provider_reported_cost_usd": 3.18,
                "provider_reported_cost_events": 8,
                "excluded_untimestamped_events": 1,
                "duplicate_events_skipped": 0,
                "events_without_event_id": 2
            },
            "coverage": {
                "sessions_total": 5, "sessions_ok": 4,
                "sessions_with_issues": 1, "sessions_stale": 0,
                "sessions_events_missing": 0,
                "providers": [
                    {"provider": "claude", "provider_status": "supported"},
                    {"provider": "codex", "provider_status": "supported"},
                    {"provider": "opencode", "provider_status": "unsupported"}
                ]
            },
            "breakdowns": {"by_provider": [
                {"key": "claude", "events": 6, "input_tokens": 9000000,
                 "output_tokens": 300000, "total_tokens": 90000000,
                 "provider_reported_cost_usd": 3.10},
                {"key": "codex", "events": 4, "input_tokens": 3400000,
                 "output_tokens": 40000, "total_tokens": 10400000,
                 "provider_reported_cost_usd": 0.08},
                {"key": "mystery", "events": 1, "input_tokens": null,
                 "output_tokens": null, "total_tokens": null,
                 "provider_reported_cost_usd": null}
            ]},
            "cache_tokens": {"providers": [
                {"provider": "claude", "status": "ok",
                 "cache_read_input_tokens": 80000000,
                 "cache_creation_input_tokens": 8000000}
            ]},
            "source": {"plugin": "usage", "resolved_via": "socket",
                       "pages": 1, "complete": true},
            "hint": "some hint"
        })
    }

    fn app_with_payload(payload: Value) -> App {
        let mut app = App::new();
        app.views[Section::Usage.index()] = Some(ReportView {
            kind: ReportKind::Usage,
            windowed: true,
            refreshable: false,
            provider: String::new(),
            window: WindowPreset::All,
            provider_ids: Vec::new(),
            payload: Some(payload),
            error: None,
            loading: false,
            rx: None,
            load_started: None,
            scroll: 0,
            sel: 0,
            query: String::new(),
            filter_mode: false,
            items: Vec::new(),
        });
        app
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(app, f)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn overview_wide_shows_metrics_bars_and_columns() {
        let mut app = app_with_payload(usage_payload());
        let buf = render_app(&mut app, 120, 30);
        let joined = area_text(&buf, buf.area).join("\n");
        assert!(joined.contains("total tokens"), "{joined}");
        assert!(joined.contains("100.4M"), "compact total: {joined}");
        assert!(joined.contains("cost reported"), "{joined}");
        assert!(joined.contains("not a bill"), "{joined}");
        assert!(joined.contains("4/5 ok"), "{joined}");
        assert!(joined.contains("2/3 supported"), "{joined}");
        assert!(joined.contains("providers reporting usage"), "{joined}");
        // Provider rows: names, aligned columns, proportional bars.
        let (_, cy) = find_text(&buf, "claude").unwrap();
        let crow = row_text(&buf, cy, 0, 120);
        assert!(crow.contains("in ") && crow.contains("out ") && crow.contains("cache "));
        assert!(crow.contains("90M"), "claude total: {crow}");
        assert!(crow.contains('█'), "bar missing: {crow}");
        let (_, dy) = find_text(&buf, "codex").unwrap();
        let drow = row_text(&buf, dy, 0, 120);
        assert!(drow.contains("10.4M"), "codex total: {drow}");
        // Unknown totals stay '—', never zero.
        let (_, my) = find_text(&buf, "mystery").unwrap();
        let mrow = row_text(&buf, my, 0, 120);
        assert!(mrow.contains('—'), "unknown must be distinct: {mrow}");
        // Raw source/debug fields are not console text.
        assert!(!joined.contains("source:"), "{joined}");
        assert!(!joined.contains("excluded"), "{joined}");
        assert!(!joined.contains("estimate_complete"), "{joined}");
    }

    #[test]
    fn coverage_splits_semantic_fields_at_narrow_width() {
        let mut app = app_with_payload(usage_payload());
        let buf = render_app(&mut app, 48, 30);
        let joined = area_text(&buf, buf.area).join("\n");
        assert!(joined.contains("4/5 ok"), "{joined}");
        assert!(joined.contains("2/3 supported"), "{joined}");
    }

    /// #549 R3-02: provider bars share one fixed geometry per width —
    /// same start column and same cell count on every row — and the
    /// scale is stated explicitly. Asserted on rendered cells, not
    /// glyph counts in source.
    #[test]
    fn provider_bars_share_fixed_geometry_and_explicit_scale() {
        let mut app = app_with_payload(usage_payload());
        let buf = render_app(&mut app, 120, 30);
        let joined = area_text(&buf, buf.area).join("\n");
        assert!(joined.contains("bar = share of max"), "{joined}");

        // (row y, expected filled cells) for the two known providers.
        let mut geometries = Vec::new();
        for name in ["claude", "codex"] {
            let (_, y) = find_text(&buf, name).unwrap();
            let mut start = None;
            let mut filled = 0usize;
            let mut total = 0usize;
            for x in 0..120u16 {
                let sym = buf[(x, y)].symbol();
                if sym == "█" || sym == "░" {
                    if start.is_none() {
                        start = Some(x);
                    }
                    total += 1;
                    if sym == "█" {
                        filled += 1;
                    }
                } else if start.is_some() && total > 0 {
                    break;
                }
            }
            geometries.push((name, start.unwrap(), total, filled, y));
        }
        let (n0, s0, t0, f0, _) = geometries[0];
        let (n1, s1, t1, f1, _) = geometries[1];
        assert_eq!(s0, s1, "{n0}/{n1} bar start columns differ");
        assert_eq!(t0, t1, "{n0}/{n1} bar widths differ");
        assert_eq!(t0, 16, "{n0} bar must be 16 cells at 120 cols");
        // claude 90M vs codex 10.4M of max 90M -> ~16 vs ~2 filled.
        assert!(f0 > f1, "{n0} should fill more than {n1}: {f0} vs {f1}");
        assert!(f1 >= 1, "{n1} proportional fill missing");

        // Unknown provider renders an em-dash, not a bar.
        let (_, my) = find_text(&buf, "mystery").unwrap();
        let mut has_bar = false;
        for x in 0..120u16 {
            let sym = buf[(x, my)].symbol();
            if sym == "█" || sym == "░" {
                has_bar = true;
            }
        }
        assert!(!has_bar, "unknown provider must not render a bar");
    }

    /// #549 R3-03: stacked (narrow) provider bars share one fixed
    /// geometry too — same start column and cell count on every row,
    /// so meters cannot render unequal by accident.
    #[test]
    fn stacked_provider_bars_share_geometry() {
        let mut app = app_with_payload(usage_payload());
        let buf = render_app(&mut app, 60, 30);
        let mut starts = Vec::new();
        let mut widths = Vec::new();
        for name in ["claude", "codex"] {
            let (_, y) = find_text(&buf, name).unwrap();
            let mut start = None;
            let mut total = 0usize;
            for x in 0..60u16 {
                let sym = buf[(x, y)].symbol();
                if sym == "█" || sym == "░" {
                    if start.is_none() {
                        start = Some(x);
                    }
                    total += 1;
                } else if start.is_some() {
                    break;
                }
            }
            starts.push(start.expect("bar missing"));
            widths.push(total);
        }
        assert_eq!(starts[0], starts[1], "stacked bar start columns differ");
        assert_eq!(widths[0], widths[1], "stacked bar widths differ");
        assert_eq!(widths[0], 8, "stacked bar is the compact 8-cell meter");
    }

    #[test]
    fn overview_narrow_stacks_without_cropping_digits() {
        let mut app = app_with_payload(usage_payload());
        let buf = render_app(&mut app, 40, 30);
        let joined = area_text(&buf, buf.area).join("\n");
        assert!(joined.contains("100.4M"), "total cropped: {joined}");
        assert!(joined.contains("cost reported"), "{joined}");
        // Stacked provider rows keep full values with units; the
        // shared column widths right-align the numbers.
        assert!(joined.contains("in   9M"), "{joined}");
        assert!(joined.contains("out 300k"), "{joined}");
        assert!(joined.contains("cache 88M"), "{joined}");
        assert!(joined.contains("10.4M"), "{joined}");
    }

    #[test]
    fn overview_stacked_bars_and_columns_align_across_providers() {
        // #599 review: tracks must share one width/scale and numeric
        // columns must not shift per provider row.
        let mut app = app_with_payload(usage_payload());
        let buf = render_app(&mut app, 60, 30);
        let bar_x = |name: &str| -> (usize, usize) {
            let (_bx, by) = find_text(&buf, name).unwrap();
            let row = row_text(&buf, by, 0, 60);
            let bar = row.find('█').or_else(|| row.find('░')).expect("bar");
            // total is the last token on the row
            let total = row.split_whitespace().last().unwrap().to_string();
            let tx = row.rfind(&total).unwrap();
            (bar, tx + total.len())
        };
        let (cb, ce) = bar_x("claude");
        let (db, de) = bar_x("codex");
        assert_eq!(cb, db, "bar start x differs: claude={cb} codex={db}");
        assert_eq!(ce, de, "total end x differs: claude={ce} codex={de}");
        // Stat numbers share column widths: claude's 2-cell "9M" is
        // padded to codex's 4-cell "3.4M" column.
        let joined = area_text(&buf, buf.area).join("\n");
        assert!(joined.contains("in   9M"), "{joined}");
        assert!(joined.contains("in 3.4M"), "{joined}");
    }

    #[test]
    fn fmt_compact_units_and_unknown() {
        assert_eq!(fmt_compact(Some(100_400_000.0)), "100.4M");
        assert_eq!(fmt_compact(Some(340_000.0)), "340k");
        assert_eq!(fmt_compact(Some(88_000_000.0)), "88M");
        assert_eq!(fmt_compact(Some(500.0)), "500");
        assert_eq!(fmt_compact(None), "—");
        assert_eq!(fmt_compact(Some(f64::NAN)), "—");
    }

    #[test]
    fn pane_open_args_opens_main_as_tab() {
        let args = pane_open_args();
        assert!(args.iter().any(|a| a == "rebuildup.usage"));
        let ep = args.iter().position(|a| a == "--entrypoint").unwrap();
        assert_eq!(args[ep + 1], "main");
        let pl = args.iter().position(|a| a == "--placement").unwrap();
        assert_eq!(args[pl + 1], "tab");
    }

    #[test]
    fn window_and_provider_args() {
        assert!(window_args(WindowPreset::All).is_empty());
        for w in [WindowPreset::H24, WindowPreset::D7, WindowPreset::D30] {
            let args = window_args(w);
            assert_eq!(args.len(), 2);
            assert_eq!(args[0], "--from");
            // ISO-8601 with Z suffix, parseable by chrono.
            assert!(args[1].ends_with('Z'));
            assert!(chrono::DateTime::parse_from_rfc3339(&args[1]).is_ok());
        }
        assert!(provider_args("").is_empty());
        assert_eq!(provider_args("claude"), vec!["--provider", "claude"]);
        assert_eq!(WindowPreset::All.label(), "all time");
        assert_eq!(WindowPreset::D7.label(), "last 7d");
    }

    #[test]
    fn providers_in_payload_collects_and_sorts_ids() {
        let ids = providers_in_payload(&json!({
            "breakdowns": {"by_provider": [{"key": "claude"}, {"key": "codex"}]},
            "coverage": {"providers": [{"provider": "opencode"}]},
            "providers": [{"provider": "claude"}],
            "comparisons": [{"provider": "codex"}],
        }));
        assert_eq!(ids, vec!["claude", "codex", "opencode"]);
        assert!(providers_in_payload(&Value::Null).is_empty());
    }

    #[test]
    fn next_provider_cycles_all_ids_all() {
        let ids = vec!["claude".to_string(), "codex".to_string()];
        assert_eq!(next_provider("", &ids), "claude");
        assert_eq!(next_provider("claude", &ids), "codex");
        assert_eq!(next_provider("codex", &ids), "");
        assert_eq!(next_provider("claude", &[]), "");
    }

    #[test]
    fn redact_secrets_drops_credential_keys_recursively() {
        let out = redact_secrets(&json!({
            "provider": "claude",
            "api_key": "sk-secret",
            "nested": {"access_token": "t", "plan": "pro"},
            "list": [{"password": "p", "ok": 1}],
        }));
        let o = out.as_object().unwrap();
        assert_eq!(o.get("provider").unwrap(), &json!("claude"));
        assert!(!o.contains_key("api_key"));
        let nested = o.get("nested").unwrap().as_object().unwrap();
        assert!(!nested.contains_key("access_token"));
        assert_eq!(nested.get("plan").unwrap(), &json!("pro"));
        let list = o.get("list").unwrap().as_array().unwrap();
        let first = list[0].as_object().unwrap();
        assert!(!first.contains_key("password"));
        assert_eq!(first.get("ok").unwrap(), &json!(1));
    }

    #[test]
    fn json_lines_applies_redaction_and_bounds() {
        let lines = json_lines(&json!({"token": "x", "keep": 1}), 400);
        let joined = lines.join("\n");
        assert!(!joined.contains("\"token\""));
        assert!(joined.contains("\"keep\": 1"));
        let many: Vec<Value> = (0..500).map(|i| json!(i)).collect();
        let bounded = json_lines(&json!({"items": many}), 10);
        assert!(bounded.len() <= 11);
        assert!(bounded.last().unwrap().contains("more lines"));
    }

    #[test]
    fn quota_items_maps_providers_and_hub_accounts() {
        let items = quota_items(&json!({
            "providers": [
                {"provider": "claude", "status": "ok", "stale": true, "detail": null,
                 "windows": [{"id": "five_hour", "label": "5h", "used_percent": 42.4}]},
                {"provider": "opencode", "status": "unsupported", "windows": []},
            ],
            "hubs": [
                {"id": "hub1", "accounts": [
                    {"account": "a1", "provider": "claude", "status": "ok", "windows": []},
                ]},
                {"id": "hub2", "accounts": []},
            ],
        }));
        assert_eq!(items.len(), 4);
        assert_eq!(items[0].label, "claude");
        assert!(items[0].detail.contains("42%"));
        assert!(items[0].detail.contains("STALE"));
        assert!(items[1].detail.contains("unsupported"));
        assert_eq!(items[2].label, "hub1 · a1");
        assert_eq!(items[3].label, "hub2");
        assert!(items[3].detail.contains("hub status"));
    }

    #[test]
    fn divergence_items_maps_comparisons_with_both_sides() {
        let items = divergence_items(&json!({
            "comparisons": [{
                "provider": "claude",
                "verdict": "different_units",
                "detail": null,
                "quota": {"status": "ok"},
                "measured": {"total_tokens": 1234},
            }],
        }));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].label, "claude");
        assert!(items[0].detail.contains("different_units"));
        assert!(items[0].detail.contains("measured 1.2k tokens"));
    }

    #[test]
    fn wrap_plain_wraps_long_lines_keeps_short() {
        assert_eq!(wrap_plain("short", 20), vec!["short".to_string()]);
        let wrapped = wrap_plain("aaa bbb ccc ddd eee fff ggg", 10);
        assert!(wrapped.len() > 1);
        for l in &wrapped {
            assert!(display_width(l) <= 10, "line too wide: {:?}", l);
        }
    }

    #[test]
    fn poll_load_times_out_a_stalled_load() {
        // A load older than LOAD_TIMEOUT reports an honest timeout and
        // clears the loading state; the detached worker's late result
        // is discarded (rx dropped).
        let mut view = ReportView {
            kind: ReportKind::Usage,
            windowed: true,
            refreshable: false,
            provider: String::new(),
            window: WindowPreset::All,
            provider_ids: Vec::new(),
            payload: None,
            error: None,
            loading: true,
            rx: None,
            load_started: Some(Instant::now() - LOAD_TIMEOUT - Duration::from_secs(1)),
            scroll: 0,
            sel: 0,
            query: String::new(),
            filter_mode: false,
            items: Vec::new(),
        };
        view.poll_load();
        assert!(!view.loading);
        assert_eq!(view.error.as_deref(), Some("load timed out"));
        assert!(view.payload.is_none());
    }

    #[test]
    fn poll_load_keeps_waiting_within_the_deadline() {
        let mut view = ReportView {
            kind: ReportKind::Usage,
            windowed: true,
            refreshable: false,
            provider: String::new(),
            window: WindowPreset::All,
            provider_ids: Vec::new(),
            payload: None,
            error: None,
            loading: true,
            rx: None,
            load_started: Some(Instant::now()),
            scroll: 0,
            sel: 0,
            query: String::new(),
            filter_mode: false,
            items: Vec::new(),
        };
        view.poll_load();
        assert!(view.loading);
        assert!(view.error.is_none());
    }
}
