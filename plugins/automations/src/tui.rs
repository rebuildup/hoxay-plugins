//! rebuildup.automations interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui/v1.md; native Rust
//! port of `tui.ts` + `tui-support.ts` + `tui-views.ts` for #329).
//!
//! Modes:
//!   `automations tui open`  `open` action helper: pins the origin
//!                           context and calls `plugin.pane.open`
//!                           (placement "tab"), then exits promptly.
//!   `automations tui main`  pane entrypoint (`[[panes]] id="main"`):
//!                           the interactive automations browser.
//!
//! Like the checkpoints port, JSON commands run the CLI cores
//! IN-PROCESS via `cli::run_args` — same argv → same payload/failure,
//! no self-respawn. Long ops (run-now, tick) run on a worker thread;
//! the CLI's own per-call socket timeouts bound the work.
//!
//! Safety contract (ADR-0033 §3 / tui-v1 §5):
//! - read-only open: `list`/`get`/`runs` only; `tick`, `reconcile`,
//!   `schedule status` and every driver mutation are explicit gated
//!   keys — never implicit on open.
//! - explicit target: every mutation names the task_id (or the OS
//!   scheduler entry / watch driver) resolved from the pinned session;
//!   the origin pane is only a destination-form hint.
//! - stale generation: `revalidate` re-reads `get <id>` before every
//!   task mutation; a vanished task aborts `stale`, a changed
//!   `updated_at` asks before applying.
//! - mutation gating: `mutationAllowed` against the `capability`
//!   document; denied ops render disabled-with-reason.
//! - irreversible confirmation: run-now, delete, enable/disable,
//!   schedule/destination/misfire changes, tick, schedule
//!   install/uninstall and watch start all confirm with exact target
//!   + consequence; Esc cancels.
//! - honest unsupported: CLI/socket/OS-scheduler failures render their
//!   real `kind: message`; `webhook` schedules render disabled
//!   (upstream gap, ADR-0026).

use std::io::{self, IsTerminal, Write};
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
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
    console_bands, context_strip, fit_hint_text as fit_console_hint_text, group_header as console_group_header,
    render_list_row, resize_hint, Badge, ListRow, RowAction,
};
use hoxay_tui::elements::{button, dialog_footer, dialog_header, pad_row, ButtonKind, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize, pad_end, pad_start, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli::{self, CliFailure};
use crate::model::{HOOK_EVENT_NAMES, PLUGIN_ID};

const PLUGIN_VERSION: &str = "0.8.0";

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
    /// Origin cwd — informational only.
    origin_cwd: Option<String>,
    /// Resolved herdr socket the UI talks to (display + watch spawn).
    socket_path: Option<String>,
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
/// explicit `HERDR_TUI_*` env pins → `HERDR_PLUGIN_CONTEXT_JSON`
/// origin fields → None. `HERDR_PANE_ID` is deliberately ignored: it
/// identifies the UI pane itself, never a mutation target.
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

    let resolved = resolve_target(&ResolveTargetOptions::default()).ok();
    let socket_path = resolved.as_ref().map(|r| r.socket_path.clone());
    let session = resolved.and_then(|r| r.session);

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

// --- payload → view formatting (pure, ported from tui-support.ts) --------------

fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn as_task(v: &Value) -> Option<Value> {
    let rec = v.as_object()?;
    if rec.get("task_id").and_then(Value::as_str).is_some()
        && rec.get("name").and_then(Value::as_str).is_some()
    {
        Some(v.clone())
    } else {
        None
    }
}

fn as_tasks(payload: &Value) -> Vec<Value> {
    payload
        .get("tasks")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(as_task).collect())
        .unwrap_or_default()
}

fn as_runs(payload: &Value) -> Vec<Value> {
    payload
        .get("runs")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|v| v.get("task_id").is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// TS `fmt`: null → "unknown", bool → yes/no, else String(v).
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
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| fmt_value(Some(x)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_string(),
    }
}

/// Parse the plugin's instant formats (RFC3339 or naive UTC
/// date-time) into a UTC timestamp; unparseable input returns None.
fn parse_instant(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(dt.with_timezone(&chrono::Utc));
    }
    for fmt in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(nd) = chrono::NaiveDateTime::parse_from_str(s, fmt) {
            return Some(nd.and_utc());
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|nd| nd.and_utc());
    }
    None
}

/// Compact relative delta for `next`/`last` row metadata (§3.6.1:
/// `in 2h`, `4m`, `1d` — never raw ISO timestamps on rows).
fn rel_delta(secs: i64) -> String {
    let s = secs.abs();
    if s < 60 {
        format!("{}s", s.max(1))
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        format!("{}h", s / 3600)
    } else if s < 86_400 * 30 {
        format!("{}d", s / 86_400)
    } else {
        format!("{}mo", s / (86_400 * 30))
    }
}

/// `next_run_at` as `in 2h` / `in 4m`; unparseable falls back to the
/// raw value tail so the row stays honest.
fn next_run_label(iso: Option<&str>) -> String {
    match iso.filter(|s| !s.is_empty()) {
        None => "no next".to_string(),
        Some(s) => match parse_instant(s) {
            Some(dt) => {
                let delta = (dt - chrono::Utc::now()).num_seconds();
                if delta <= 0 {
                    "due now".to_string()
                } else {
                    format!("in {}", rel_delta(delta))
                }
            }
            None => format!("next {}", s.chars().take(16).collect::<String>()),
        },
    }
}

/// Human absolute instant for `once` schedules: local wall time with
/// an explicit numeric zone (`2026-12-08 14:30 +09:00`). Unparseable
/// input falls back to the raw value so the row stays honest.
fn human_instant(raw: String) -> String {
    if raw.is_empty() {
        return "never".to_string();
    }
    match parse_instant(&raw) {
        Some(dt) => dt
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M %:z")
            .to_string(),
        None => raw,
    }
}

/// `last_run_at` as `1d` / `2h`; `never run` when absent.
fn last_run_label(iso: Option<&str>) -> String {
    match iso.filter(|s| !s.is_empty()) {
        None => "never run".to_string(),
        Some(s) => match parse_instant(s) {
            Some(dt) => rel_delta((chrono::Utc::now() - dt).num_seconds()),
            None => s.chars().take(16).collect(),
        },
    }
}

/// §3.6.1 schedule-first group rank: scheduled (interval/fixed_time/
/// once) → event → disabled.
fn task_group_rank(task: &Value) -> u8 {
    let enabled = task.get("enabled").and_then(Value::as_bool) == Some(true);
    if !enabled {
        return 2;
    }
    let is_event = task
        .get("schedule")
        .and_then(|s| s.get("type"))
        .and_then(Value::as_str)
        == Some("event");
    if is_event {
        1
    } else {
        0
    }
}

/// Human interval text: `every 1h` / `every 30m` / `every 45s`;
/// sub-second or odd values keep honest `ms`.
fn human_interval(ms: i64) -> String {
    if ms >= 3_600_000 && ms % 3_600_000 == 0 {
        format!("every {}h", ms / 3_600_000)
    } else if ms >= 60_000 && ms % 60_000 == 0 {
        format!("every {}m", ms / 60_000)
    } else if ms >= 1_000 && ms % 1_000 == 0 {
        format!("every {}s", ms / 1_000)
    } else {
        format!("every {ms}ms")
    }
}

/// One-line schedule summary for list/detail rendering.
fn schedule_summary(schedule: Option<&Value>) -> String {
    let Some(s) = as_record(schedule) else {
        return "unknown".to_string();
    };
    let ty = fmt_value(s.get("type"));
    match ty.as_str() {
        "interval" => {
            let ms = s.get("every_ms").and_then(Value::as_i64).unwrap_or(0);
            human_interval(ms)
        }
        "fixed_time" => {
            let time = fmt_value(s.get("time_of_day"));
            let has_weekdays = s
                .get("weekdays")
                .and_then(Value::as_array)
                .map(|w| !w.is_empty())
                .unwrap_or(false);
            let mut parts = vec![if has_weekdays {
                format!("weekdays {time}")
            } else {
                format!("every day {time}")
            }];
            if let Some(tz) = s.get("time_zone").and_then(Value::as_str) {
                if !tz.is_empty() {
                    parts.push(format!("tz {tz}"));
                }
            }
            parts.join(" · ")
        }
        "once" => format!("once {}", human_instant(fmt_value(s.get("run_at")))),
        "event" => {
            // `on` is a dotted hook name (`pane.agent_status_changed`)
            // — render it as words; the raw name stays in detail JSON.
            let on = fmt_value(s.get("on"));
            let mut parts = vec![format!("on {}", on.replace('.', " "))];
            if let Some(filter) = as_record(s.get("filter")) {
                if !filter.is_empty() {
                    parts.push(format!(
                        "filter {}",
                        serde_json::to_string(&Value::Object(filter.clone())).unwrap_or_default()
                    ));
                }
            }
            for (key, label) in [
                ("debounce_ms", "debounce"),
                ("cooldown_ms", "cooldown"),
                ("max_fires", "max"),
            ] {
                if s.get(key).map(|v| v.is_number()).unwrap_or(false) {
                    parts.push(format!("{label} {}ms", fmt_value(s.get(key))));
                }
            }
            // max_fires renders without the ms suffix in TS? No — TS pushes
            // `max ${s.max_fires}` for max_fires (no unit). Keep parity:
            parts.pop();
            if s.get("max_fires").map(|v| v.is_number()).unwrap_or(false) {
                parts.push(format!("max {}", fmt_value(s.get("max_fires"))));
            }
            parts.join(" · ")
        }
        _ => format!(
            "type {} {}",
            ty,
            serde_json::to_string(schedule.unwrap_or(&Value::Null)).unwrap_or_default()
        ),
    }
}

/// One-line destination summary for list/detail rendering.
fn destination_summary(destination: Option<&Value>) -> String {
    let Some(d) = as_record(destination) else {
        return "unknown".to_string();
    };
    let kind = fmt_value(d.get("kind"));
    match kind.as_str() {
        "pane" => format!("pane {}", fmt_value(d.get("pane_id"))),
        "launch" => {
            let surface = as_record(d.get("surface"));
            let surface_text = match surface {
                None => "?".to_string(),
                Some(s) => {
                    if s.get("new_workspace").and_then(Value::as_bool) == Some(true) {
                        "new workspace".to_string()
                    } else if let Some(ws) = s.get("workspace_id").and_then(Value::as_str) {
                        format!("ws {ws}")
                    } else if let Some(t) = s.get("tab_id").and_then(Value::as_str) {
                        format!("tab {t}")
                    } else {
                        "?".to_string()
                    }
                }
            };
            let via = d
                .get("via")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .map(|v| format!(" via {v}"))
                .unwrap_or_default();
            format!(
                "launch {} → {}{}",
                fmt_value(d.get("agent")),
                surface_text,
                via
            )
        }
        _ => format!(
            "kind {} {}",
            kind,
            serde_json::to_string(destination.unwrap_or(&Value::Null)).unwrap_or_default()
        ),
    }
}

fn task_field<'a>(task: &'a Value, key: &str) -> Option<&'a Value> {
    task.get(key)
}

/// Select-list row for one task view.
fn task_select_item(task: &Value) -> SelectItem<Value> {
    let name = fmt_value(task_field(task, "name"));
    let task_id = fmt_value(task_field(task, "task_id"));
    let enabled = task_field(task, "enabled").and_then(Value::as_bool) == Some(true);
    let missed_total = task_field(task, "missed_total")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let mut badges: Vec<String> = Vec::new();
    if !enabled {
        badges.push("disabled".to_string());
    }
    if missed_total > 0 {
        badges.push(format!("{missed_total} missed"));
    }
    let suffix = if badges.is_empty() {
        String::new()
    } else {
        format!(" [{}]", badges.join(", "))
    };
    let next = match task_field(task, "next_run_at") {
        Some(Value::String(s)) if !s.is_empty() => format!("next {s}"),
        _ => "no next run".to_string(),
    };
    let driver = as_record(task_field(task, "driver"));
    let driver_state = driver
        .and_then(|d| d.get("state"))
        .map(|v| fmt_value(Some(v)))
        .unwrap_or_else(|| "none".to_string());
    let driver_detail = driver
        .and_then(|d| d.get("detail"))
        .map(|v| fmt_value(Some(v)))
        .unwrap_or_default();
    let detail = [
        format!(
            "schedule: {}",
            schedule_summary(task_field(task, "schedule"))
        ),
        format!(
            "destination: {}",
            destination_summary(task_field(task, "destination"))
        ),
        format!("driver: {driver_state} — {driver_detail}"),
        format!(
            "{} · runs {} · misfire {}",
            next,
            fmt_value(task_field(task, "run_count")),
            fmt_value(task_field(task, "misfire"))
        ),
    ]
    .join("\n");
    SelectItem {
        value: task.clone(),
        label: format!("{name} ({task_id}){suffix}"),
        detail,
        disabled: false,
    }
}

/// §3.6.1 console row: task name primary, `task_id · schedule ·
/// next · runs` muted metadata, state badges (disabled / missed /
/// driver state).
fn task_list_row(item: &SelectItem<Value>, is_sel: bool, theme: &Theme) -> ListRow {
    let t = &item.value;
    let name = fmt_value(task_field(t, "name"));
    let task_id = fmt_value(task_field(t, "task_id"));
    let enabled = task_field(t, "enabled").and_then(Value::as_bool) == Some(true);
    // §3.6.1 row anatomy: name primary + human schedule/next/last
    // muted; ids and raw timestamps live in detail.
    let next = next_run_label(task_field(t, "next_run_at").and_then(Value::as_str));
    let last = last_run_label(task_field(t, "last_run_at").and_then(Value::as_str));
    let mut row = ListRow::new(if name.is_empty() {
        task_id.as_str()
    } else {
        name.as_str()
    });
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    row.metadata = format!(
        "{} · {} · last {}",
        schedule_summary(task_field(t, "schedule")),
        next,
        last,
    );
    if !enabled {
        // The `disabled` group header already carries the state — a
        // per-row badge would repeat it (§2.2). The dimmed primary
        // style keeps the row honest.
        row.primary_style = Some(theme.disabled);
    }
    let missed = task_field(t, "missed_total")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if missed > 0 {
        // Missed runs are attention state, not neutral metadata
        // (#549 R3-03): warning role, shed priority below disabled.
        row.badges
            .push(Badge::plain(&format!("{missed} missed"), theme.warning, 3));
    }
    let driver_state = as_record(task_field(t, "driver"))
        .and_then(|d| d.get("state"))
        .map(|v| fmt_value(Some(v)))
        .unwrap_or_else(|| "none".to_string());
    if driver_state != "none" && driver_state != "ready" {
        row.badges
            .push(Badge::plain(&driver_state, theme.muted, 6));
    }
    row
}

/// Header lines describing one task (detail view top section).
fn task_header_lines(task: &Value) -> Vec<String> {
    let enabled = task_field(task, "enabled").and_then(Value::as_bool) == Some(true);
    let missed_total = fmt_value(task_field(task, "missed_total"));
    let missed_truncated =
        task_field(task, "missed_truncated").and_then(Value::as_bool) == Some(true);
    vec![
        format!("task_id: {}", fmt_value(task_field(task, "task_id"))),
        format!("name: {}", fmt_value(task_field(task, "name"))),
        format!(
            "enabled: {} · misfire: {} · runs: {}",
            if enabled { "yes" } else { "no" },
            fmt_value(task_field(task, "misfire")),
            fmt_value(task_field(task, "run_count"))
        ),
        format!(
            "schedule: {}",
            schedule_summary(task_field(task, "schedule"))
        ),
        format!(
            "destination: {}",
            destination_summary(task_field(task, "destination"))
        ),
        {
            let driver = as_record(task_field(task, "driver"));
            format!(
                "driver: {} — {}",
                driver
                    .and_then(|d| d.get("state"))
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_else(|| "none".to_string()),
                driver
                    .and_then(|d| d.get("detail"))
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_default()
            )
        },
        format!(
            "next_run_at: {}",
            match task_field(task, "next_run_at") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                _ => "none".to_string(),
            }
        ),
        format!(
            "missed: {}{}",
            missed_total,
            if missed_truncated { " (truncated)" } else { "" }
        ),
        format!(
            "created: {} by {}",
            fmt_value(task_field(task, "created_at")),
            fmt_value(task_field(task, "created_by"))
        ),
        format!("updated: {}", fmt_value(task_field(task, "updated_at"))),
        format!(
            "enabled_at: {} · disabled_at: {}",
            fmt_value(task_field(task, "enabled_at")),
            match task_field(task, "disabled_at") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                _ => "—".to_string(),
            }
        ),
        format!(
            "last_run_at: {}",
            match task_field(task, "last_run_at") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                _ => "never".to_string(),
            }
        ),
    ]
}

/// Select-list row for one run (stored or derived-missed).
fn run_select_item(run: &Value) -> SelectItem<Value> {
    let derived = run.get("derived").and_then(Value::as_bool) == Some(true);
    let scheduled = run
        .get("scheduled_for")
        .and_then(Value::as_str)
        .unwrap_or("manual");
    let status = fmt_value(run.get("status"));
    let task_id = fmt_value(run.get("task_id"));
    let label = format!(
        "{}{} · {} · {}",
        status,
        if derived { " (derived)" } else { "" },
        task_id,
        scheduled
    );
    let mut detail = vec![
        format!(
            "run_id: {}",
            if derived {
                "(derived — not stored)".to_string()
            } else {
                fmt_value(run.get("run_id"))
            }
        ),
        format!(
            "trigger: {} · status: {}",
            fmt_value(run.get("trigger")),
            status
        ),
        format!(
            "scheduled_for: {}",
            run.get("scheduled_for")
                .map(|v| fmt_value(Some(v)))
                .unwrap_or_else(|| "n/a (manual)".to_string())
        ),
        format!(
            "created: {} · started: {} · finished: {}",
            run.get("created_at")
                .map(|v| fmt_value(Some(v)))
                .unwrap_or_else(|| "n/a".to_string()),
            run.get("started_at")
                .map(|v| fmt_value(Some(v)))
                .unwrap_or_else(|| "—".to_string()),
            run.get("finished_at")
                .map(|v| fmt_value(Some(v)))
                .unwrap_or_else(|| "—".to_string()),
        ),
    ];
    if let Some(err) = as_record(run.get("error")) {
        detail.push(format!(
            "error: {} — {}",
            fmt_value(err.get("code")),
            fmt_value(err.get("message"))
        ));
    }
    SelectItem {
        value: run.clone(),
        label,
        detail: detail.join("\n"),
        disabled: false,
    }
}

/// Detail lines for one run record (stored or derived).
fn run_detail_lines(run: &Value) -> Vec<String> {
    let derived = run.get("derived").and_then(Value::as_bool) == Some(true);
    let mut out: Vec<String> = Vec::new();
    out.push(format!(
        "run_id: {}",
        if derived {
            "(derived — not a stored record)".to_string()
        } else {
            fmt_value(run.get("run_id"))
        }
    ));
    out.push(format!("task_id: {}", fmt_value(run.get("task_id"))));
    out.push(format!(
        "trigger: {} · status: {}",
        fmt_value(run.get("trigger")),
        fmt_value(run.get("status"))
    ));
    out.push(format!(
        "scheduled_for: {}",
        run.get("scheduled_for")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_else(|| "n/a (manual trigger)".to_string())
    ));
    if derived {
        out.push(
            "derived: true — owed occurrence with no stored run; `reconcile` materializes it"
                .to_string(),
        );
    }
    out.push(format!(
        "created_at: {}",
        run.get("created_at")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_else(|| "n/a".to_string())
    ));
    out.push(format!(
        "started_at: {}",
        run.get("started_at")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_else(|| "—".to_string())
    ));
    out.push(format!(
        "finished_at: {}",
        run.get("finished_at")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_else(|| "—".to_string())
    ));
    if let Some(snapshot) = as_record(run.get("destination_snapshot")) {
        if !snapshot.is_empty() {
            out.push(format!(
                "destination_snapshot: {}",
                serde_json::to_string(&Value::Object(snapshot.clone())).unwrap_or_default()
            ));
        }
    }
    if let Some(result) = as_record(run.get("result")) {
        if !result.is_empty() {
            out.push(format!(
                "result.summary: {}",
                fmt_value(result.get("summary"))
            ));
            out.push(format!(
                "result.agent_status: {}",
                fmt_value(result.get("agent_status"))
            ));
            out.push(format!(
                "result.agent_status_at: {}",
                fmt_value(result.get("agent_status_at"))
            ));
        }
    }
    if let Some(err) = as_record(run.get("error")) {
        out.push(format!(
            "error: {} — {}",
            fmt_value(err.get("code")),
            fmt_value(err.get("message"))
        ));
    }
    out
}

/// Error text for status lines: kind + message, never a stack.
fn cli_error_line(err: &CliFailure) -> String {
    format!("{}: {}", err.kind, err.message)
}

// --- mutation gating (capability / mutation_commands) ------------------------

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
            // Preserve the upstream RPC error code when present; transport
            // failures keep the generic `pane_open_failed` kind.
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
    match cli::run_args(&["list".to_string()]) {
        Ok(out) => {
            let tasks = as_tasks(&out);
            if tasks.is_empty() {
                println!("automations: no tasks registered");
            }
            for t in &tasks {
                let enabled = t.get("enabled").and_then(Value::as_bool) == Some(true);
                let next = match t.get("next_run_at") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    _ => "-".to_string(),
                };
                println!(
                    "{}\t{}\t{}\tnext={}",
                    fmt_value(t.get("task_id")),
                    fmt_value(t.get("name")),
                    if enabled { "enabled" } else { "disabled" },
                    next
                );
            }
            println!(
                "target: {}\nhint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: automations <cmd>",
                format_target_label(&resolve_pinned_target())
            );
            0
        }
        Err(err) => {
            eprintln!("automations tui: {}", err.message);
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

/// Optional group-header spec for `render_rows` (§3.6.1): rank per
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
    filterable: bool,
}

impl<T: Clone> SelectList<T> {
    fn new(empty_text: &str, filterable: bool) -> Self {
        SelectList {
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            empty_text: empty_text.to_string(),
            filterable,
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
    /// "label detail".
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
        let mut pos = ((self.filtered_position() as isize) + delta).rem_euclid(n);
        // Skip disabled rows (webhook schedule type etc.).
        for _ in 0..n {
            if !self.items[f[pos as usize]].disabled {
                break;
            }
            pos = (pos + delta.signum()).rem_euclid(n);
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
            // Land on the first enabled row.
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

    /// Whether the `/` filter line is rendered (editing or committed).
    fn filter_line_visible(&self) -> bool {
        self.filter_active || !self.committed_filter.is_empty()
    }

    /// Number of rows in the filtered view (tui-surfaces/v1 §5 mouse
    /// hit-testing maps a clicked row back to a filtered position).
    fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    /// `scroll_top` after the last `render*` call (filtered positions).
    fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    /// Render filtered rows through the v2 `ListRow` anatomy
    /// (tui-visual-v2 §2.3). Returns styled lines, `(filtered_pos,
    /// line_index)` hit pairs for mouse dispatch, and the post-render
    /// `scroll_top`.
    fn render_rows(
        &mut self,
        width: u16,
        height: usize,
        theme: &Theme,
        make_row: impl Fn(&SelectItem<T>, bool, &Theme) -> ListRow,
        groups: Option<GroupSpec<'_, T>>,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>, usize) {
        let f = self.filtered_indices();
        let list_len = f.len();
        let visible = height.max(1);
        let pos = self.filtered_position();

        if let Some((group_of, header)) = groups {
            // Plan rows: group headers + items; scroll/cursor operate in
            // plan-row units (§3.6.1 schedule-first groups).
            let mut counts = vec![0usize; 256];
            for &ri in &f {
                let r = (group_of(&self.items[ri]) as usize).min(255);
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

            let mut lines: Vec<Line<'static>> = Vec::new();
            let mut hits: Vec<(usize, usize)> = Vec::new();
            if list_len == 0 {
                lines.push(Line::from(Span::styled(
                    format!("  {}", self.empty_text),
                    theme.muted,
                )));
            } else {
                for ent in plan.iter().skip(self.scroll_top).take(visible) {
                    match ent {
                        Ent::Group(r) => {
                            let count = counts[(*r as usize).min(255)];
                            lines.push(header(*r, count, width, theme));
                        }
                        Ent::Item { row_idx, fpos } => {
                            let item = &self.items[*row_idx];
                            let is_sel = *row_idx == self.cursor;
                            let mut row = make_row(item, is_sel, theme);
                            row.selected = is_sel;
                            hits.push((*fpos, lines.len()));
                            lines.push(render_list_row(&row, width, theme).line);
                        }
                    }
                }
            }
            while lines.len() < height {
                lines.push(Line::from(""));
            }
            lines.truncate(height);
            return (lines, hits, self.scroll_top);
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

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut hits: Vec<(usize, usize)> = Vec::new();
        if list_len == 0 {
            lines.push(Line::from(Span::styled(
                format!("  {}", self.empty_text),
                theme.muted,
            )));
        } else {
            for i in 0..visible.min(list_len.saturating_sub(self.scroll_top)) {
                let filtered_pos = self.scroll_top + i;
                let row_idx = f[filtered_pos];
                let item = &self.items[row_idx];
                let is_sel = row_idx == self.cursor;
                let mut row = make_row(item, is_sel, theme);
                row.selected = is_sel;
                hits.push((filtered_pos, lines.len()));
                lines.push(render_list_row(&row, width, theme).line);
            }
        }
        while lines.len() < height {
            lines.push(Line::from(""));
        }
        lines.truncate(height);
        (lines, hits, self.scroll_top)
    }

    /// Move the cursor to a filtered-view position (mouse click).
    fn set_cursor_filtered(&mut self, pos: usize) {
        let f = self.filtered_indices();
        if let Some(&idx) = f.get(pos) {
            self.cursor = idx;
            self.clamp_cursor();
        }
    }

    /// Wheel-style cursor move: `delta` filtered positions, clamped at
    /// both ends (no wrap).
    fn nudge_clamped(&mut self, delta: isize) {
        let f = self.filtered_indices();
        if f.is_empty() {
            return;
        }
        let n = f.len() as isize;
        let pos = (self.filtered_position() as isize + delta).clamp(0, n - 1) as usize;
        self.cursor = f[pos];
        self.clamp_cursor();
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
                    self.clamp_cursor();
                    return ListKeyResult::Consumed;
                }
                KeyCode::Backspace => {
                    self.filter_draft.pop();
                    self.clamp_cursor();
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
                if let Some(&first) = f.iter().find(|&&i| !self.items[i].disabled).or(f.first()) {
                    self.cursor = first;
                }
                ListKeyResult::Consumed
            }
            KeyCode::End => {
                let f = self.filtered_indices();
                if let Some(&last) = f
                    .iter()
                    .rev()
                    .find(|&&i| !self.items[i].disabled)
                    .or(f.last())
                {
                    self.cursor = last;
                }
                ListKeyResult::Consumed
            }
            KeyCode::Char('/') if self.filterable => {
                self.filter_active = true;
                self.filter_draft = self.committed_filter.clone();
                ListKeyResult::Consumed
            }
            KeyCode::Enter => match self.selected() {
                Some(i) if !i.disabled => ListKeyResult::OpenDetail,
                _ => ListKeyResult::Consumed,
            },
            KeyCode::Esc | KeyCode::Char('q') => ListKeyResult::Cancel,
            _ => ListKeyResult::Ignored,
        }
    }

    /// Render the list into styled lines for `width`×`height`.
    fn render(&mut self, width: usize, height: usize, theme: &Theme) -> Vec<Line<'static>> {
        self.render_impl(width, height, true, theme)
    }

    fn render_impl(
        &mut self,
        width: usize,
        height: usize,
        allow_detail: bool,
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let f = self.filtered_indices();
        let list_len = f.len();
        let use_detail = allow_detail
            && width >= 60
            && self
                .selected()
                .map(|i| !i.detail.is_empty())
                .unwrap_or(false);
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
        // Index (into `rows`) of the selected item row — its list-column
        // surface is `theme.selected`.
        let mut sel_row: Option<usize> = None;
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
                spans.push(Span::styled("▏", theme.foreground));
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
                if is_sel {
                    sel_row = Some(rows.len());
                }
                let style = if item.disabled {
                    theme.disabled
                } else {
                    theme.foreground
                };
                let label_w = list_w.saturating_sub(4);
                let shown = ellipsize(&sanitize_display(&item.label), label_w);
                rows.push(Line::from(vec![
                    Span::styled(
                        if is_sel { "▌ " } else { "  " },
                        if is_sel { theme.primary } else { theme.muted },
                    ),
                    Span::styled(pad_end(&shown, label_w), style),
                ]));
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
            self.selected()
                .map(|i| wrap_text(&i.detail, detail_w.saturating_sub(2).max(8)))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let detail_title = if use_detail {
            self.selected()
                .map(|i| clip(&sanitize_display(&i.label), detail_w))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let filter_offset = usize::from(self.filter_active || !self.committed_filter.is_empty());
        let mut out: Vec<Line<'static>> = Vec::new();
        for (r, base) in rows.iter().enumerate().take(height) {
            let bg = if Some(r) == sel_row {
                theme.selected
            } else {
                Style::default()
            };
            if !use_detail {
                out.push(pad_row(base.clone(), list_w as u16, bg));
                continue;
            }
            let mut spans = pad_row(base.clone(), list_w as u16, bg).spans;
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
        out
    }
}

enum ListKeyResult {
    Consumed,
    Ignored,
    OpenDetail,
    Cancel,
}

// --- small text helpers ---------------------------------------------------------

// --- screens ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Loading,
    Ready,
    Error,
    /// Detail-only: the task vanished between list and open.
    Missing,
}

struct TaskListScreen {
    list: SelectList<Value>,
    phase: Phase,
    error_text: String,
    tasks: Vec<Value>,
}

impl TaskListScreen {
    fn new() -> Self {
        TaskListScreen {
            list: SelectList::new("no automation tasks — n create · d drivers", true),
            phase: Phase::Loading,
            error_text: String::new(),
            tasks: Vec::new(),
        }
    }
}

struct TaskDetailScreen {
    task_id: String,
    task: Option<Value>,
    recent_runs: Vec<Value>,
    phase: Phase,
    error_text: String,
    scroll: usize,
}

impl TaskDetailScreen {
    fn new(task_id: &str) -> Self {
        TaskDetailScreen {
            task_id: task_id.to_string(),
            task: None,
            recent_runs: Vec::new(),
            phase: Phase::Loading,
            error_text: String::new(),
            scroll: 0,
        }
    }
}

struct RunsScreen {
    task_filter: Option<String>,
    list: SelectList<Value>,
    phase: Phase,
    error_text: String,
}

impl RunsScreen {
    fn new(task_filter: Option<String>) -> Self {
        RunsScreen {
            task_filter,
            list: SelectList::new("no runs recorded", true),
            phase: Phase::Loading,
            error_text: String::new(),
        }
    }
}

struct DriversScreen {
    lines: Vec<String>,
    phase: Phase,
    error_text: String,
    scroll: usize,
    last_schedule_status: Option<Value>,
}

impl DriversScreen {
    fn new() -> Self {
        DriversScreen {
            lines: Vec::new(),
            phase: Phase::Loading,
            error_text: String::new(),
            scroll: 0,
            last_schedule_status: None,
        }
    }
}

/// Read-only scroll view (run detail).
struct ScrollScreen {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

enum Screen {
    TaskList(TaskListScreen),
    TaskDetail(Box<TaskDetailScreen>),
    Runs(RunsScreen),
    Drivers(DriversScreen),
    Scroll(ScrollScreen),
}

// --- hit ids (tui-surfaces/v2 §5) ---------------------------------------------
//
// Console chips occupy the low range; list rows use base+filtered
// position; modal regions sit above everything so they win the
// topmost-hit query while an overlay is open.
const HIT_REFRESH: u32 = 1;
const HIT_RECONCILE: u32 = 2;
const HIT_NEW: u32 = 3;
const HIT_DRIVERS: u32 = 4;
const HIT_ACTIONS: u32 = 5;
/// `HIT_ITEM_BASE + filtered position` — console task rows.
const HIT_ITEM_BASE: u32 = 100;
/// `HIT_RUNS_ITEM_BASE + filtered position` — runs overlay rows.
const HIT_RUNS_ITEM_BASE: u32 = 4_000;
const HIT_MODAL_YES: u32 = 9_000;
const HIT_MODAL_NO: u32 = 9_001;
const HIT_MODAL_ITEM_BASE: u32 = 9_100;

// --- tasks ------------------------------------------------------------------------

/// What a finished CLI task should do with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Route the payload to the screen that issued the load.
    ScreenLoad,
    /// Create succeeded → status + reload the root list.
    CreateStatus,
    /// Task mutation ok → "<label> ok" + reload detail + root list.
    Mutate { label: String, task_id: String },
    /// Delete ok → status + pop detail + reload root list.
    DeleteDone { label: String },
    /// Reconcile ok → "reconcile ok — materialized N" + reload detail + root.
    ReconcileDone { task_id: String },
    /// Drivers-screen op: stores `schedule` payload when asked, sets the
    /// status text, reloads driver lines only where TS does.
    DriversOp {
        kind: DriversOpKind,
        store_schedule: bool,
        reload: bool,
    },
    /// Revalidation `get` payload for a pending mutation.
    Revalidate,
}

#[derive(Clone, Copy)]
enum DriversOpKind {
    ScheduleStatus,
    Install,
    Uninstall,
    Tick,
}

#[derive(Clone, Copy, PartialEq)]
enum TaskKind {
    /// Root task list load (`list`).
    TaskListLoad,
    /// Detail load (`get <id>` + `runs --task <id> --limit 20`).
    DetailLoad,
    /// Runs history (`runs --limit 200 [--task <id>]`).
    RunsLoad,
    /// Drivers diagnostics (`list` → derived driver lines).
    DriversLoad,
    /// Mutation/other op with TaskDone routing.
    Op,
}

struct Task {
    rx: mpsc::Receiver<Result<Value, String>>,
    kind: TaskKind,
    label: String,
    done: TaskDone,
    cancelled: bool,
}

// --- modals -----------------------------------------------------------------------

/// What runs after the stale-generation re-read passes (or the changed
/// confirm accepts): the mutation argv + result routing.
#[derive(Clone)]
struct PendingMut {
    label: String,
    args: Vec<String>,
    after: MutAfter,
    /// `updated_at` captured when the detail view loaded — a mismatch
    /// triggers the "task changed" confirm.
    opened_updated_at: Option<String>,
}

#[derive(Clone)]
enum MutAfter {
    /// "<label> ok" + reload the detail view + root list.
    Mutate { task_id: String },
    /// Status + pop the detail view + reload root (delete).
    Delete,
}

/// What a confirmed action runs.
enum ConfirmAction {
    /// Run CLI argv directly as a task.
    Run {
        args: Vec<String>,
        label: String,
        done: TaskDone,
    },
    /// Re-read `get <task_id>` first (stale-generation gate), then run.
    Revalidate(PendingMut),
    /// Spawn the detached watch driver (not a CLI task).
    StartWatch,
}

#[derive(Clone)]
enum PromptKind {
    /// Any guided-form text step (create/edit wizards own the routing).
    Wizard,
}

/// Where a `Modal::Select` pick routes on Enter/click.
#[derive(Clone)]
enum SelectRoute {
    /// Leaf of the guided create/edit wizard (`wiz_select`).
    Wizard,
    /// Console task-row actions menu; carries the task_id.
    TaskActions(String),
}

struct SelectModal {
    list: SelectList<String>,
    title: String,
    route: SelectRoute,
}

struct ConfirmModal {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    danger: bool,
    confirm_label: String,
    cancel_label: Option<String>,
    focus_confirm: bool,
    action: ConfirmAction,
}

enum Modal {
    Prompt {
        kind: PromptKind,
        draft: String,
        placeholder: String,
        label: String,
    },
    Select(SelectModal),
    Confirm(Box<ConfirmModal>),
}

// --- guided forms (ports of promptScheduleForm/promptDestinationForm/…) -----

const SCHEDULE_TYPES: [(&str, &str); 4] = [
    ("interval", "interval — every N minutes"),
    ("fixed_time", "fixed_time — daily/weekly wall-clock"),
    ("once", "once — single occurrence at an instant"),
    ("event", "event — herdr lifecycle hook"),
];

/// Schedule-form wizard state (promptScheduleForm port).
struct SchedWiz {
    step: SchedStep,
    /// Current schedule JSON for edit-mode hints.
    cur: Option<Value>,
    // accumulators
    schedule_type: String,
    interval_minutes: i64,
    time_of_day: String,
    weekdays: Option<Vec<i64>>,
    time_zone: Option<String>,
    run_at: String,
    event_on: String,
    event_filter: Option<Value>,
    debounce_ms: Option<i64>,
    cooldown_ms: Option<i64>,
    max_fires: Option<i64>,
}

#[derive(Clone, Copy, PartialEq)]
enum SchedStep {
    PickType,
    IntervalMin,
    FixedTime,
    FixedWeekdays,
    FixedTz,
    OnceAt,
    EventPick,
    EventFilter,
    EventDebounce,
    EventCooldown,
    EventMaxFires,
}

impl SchedWiz {
    fn new(cur: Option<&Value>) -> Self {
        SchedWiz {
            step: SchedStep::PickType,
            cur: cur.cloned(),
            schedule_type: String::new(),
            interval_minutes: 0,
            time_of_day: String::new(),
            weekdays: None,
            time_zone: None,
            run_at: String::new(),
            event_on: String::new(),
            event_filter: None,
            debounce_ms: None,
            cooldown_ms: None,
            max_fires: None,
        }
    }

    fn cur_type(&self) -> Option<&str> {
        self.cur
            .as_ref()
            .and_then(|c| c.get("type"))
            .and_then(Value::as_str)
    }

    fn cur_field_str(&self, key: &str) -> String {
        self.cur
            .as_ref()
            .and_then(|c| c.get(key))
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_default()
    }

    /// The finished Schedule JSON value (only valid at terminal steps).
    fn build(&self) -> Value {
        match self.schedule_type.as_str() {
            "interval" => {
                json!({"type": "interval", "every_ms": self.interval_minutes * 60_000})
            }
            "fixed_time" => {
                let mut s = Map::new();
                s.insert("type".into(), json!("fixed_time"));
                s.insert("time_of_day".into(), json!(self.time_of_day));
                if let Some(wd) = &self.weekdays {
                    s.insert("weekdays".into(), json!(wd));
                }
                if let Some(tz) = &self.time_zone {
                    s.insert("time_zone".into(), json!(tz));
                }
                Value::Object(s)
            }
            "once" => json!({"type": "once", "run_at": self.run_at}),
            "event" => {
                let mut s = Map::new();
                s.insert("type".into(), json!("event"));
                s.insert("on".into(), json!(self.event_on));
                if let Some(f) = &self.event_filter {
                    s.insert("filter".into(), f.clone());
                }
                if let Some(d) = self.debounce_ms {
                    s.insert("debounce_ms".into(), json!(d));
                }
                if let Some(c) = self.cooldown_ms {
                    s.insert("cooldown_ms".into(), json!(c));
                }
                if let Some(m) = self.max_fires {
                    s.insert("max_fires".into(), json!(m));
                }
                Value::Object(s)
            }
            _ => Value::Null,
        }
    }
}

/// Destination-form wizard state (promptDestinationForm port).
struct DestWiz {
    step: DestStep,
    /// Current destination JSON for edit-mode hints.
    cur: Option<Value>,
    pane_id: String,
    /// True once PickKind answered "pane" (pane destinations have no
    /// surface/agent/via — they complete at the pane_id prompt).
    is_pane: bool,
    surface: Option<Value>,
    agent: String,
    launch_args: Vec<String>,
    via: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum DestStep {
    PickKind,
    PaneId,
    PickSurface,
    WorkspaceId,
    TabId,
    Agent,
    LaunchArgs,
    Via,
}

impl DestWiz {
    fn new(cur: Option<&Value>) -> Self {
        DestWiz {
            step: DestStep::PickKind,
            cur: cur.cloned(),
            pane_id: String::new(),
            is_pane: false,
            surface: None,
            agent: String::new(),
            launch_args: Vec::new(),
            via: None,
        }
    }

    fn cur_kind(&self) -> Option<&str> {
        self.cur
            .as_ref()
            .and_then(|c| c.get("kind"))
            .and_then(Value::as_str)
    }

    fn build(&self) -> Value {
        match if self.is_pane { "pane" } else { "launch" } {
            "pane" => json!({"kind": "pane", "pane_id": self.pane_id}),
            _ => {
                let mut d = Map::new();
                d.insert("kind".into(), json!("launch"));
                if let Some(s) = &self.surface {
                    d.insert("surface".into(), s.clone());
                }
                d.insert("agent".into(), json!(self.agent));
                if !self.launch_args.is_empty() {
                    d.insert("launch_args".into(), json!(self.launch_args));
                }
                if let Some(v) = &self.via {
                    d.insert("via".into(), json!(v));
                }
                Value::Object(d)
            }
        }
    }
}

enum Wizard {
    /// `n` on the task list.
    Create(CreateWiz),
    /// `e` on task detail.
    Edit(EditWiz),
}

struct CreateWiz {
    step: CreateStep,
    sched: Option<SchedWiz>,
    dest: Option<DestWiz>,
    name: String,
    prompt: String,
    schedule: Option<Value>,
    destination: Option<Value>,
    misfire: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum CreateStep {
    Name,
    Prompt,
    Schedule,
    Dest,
    Misfire,
}

impl CreateWiz {
    fn new() -> Self {
        CreateWiz {
            step: CreateStep::Name,
            sched: None,
            dest: None,
            name: String::new(),
            prompt: String::new(),
            schedule: None,
            destination: None,
            misfire: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum EditField {
    Name,
    Prompt,
    Schedule,
    Destination,
    Misfire,
}

struct EditWiz {
    task_id: String,
    opened_updated_at: Option<String>,
    /// Task snapshot for form hints (name/prompt/schedule/destination).
    task: Value,
    field: Option<EditField>,
    sched: Option<SchedWiz>,
    dest: Option<DestWiz>,
}

// --- app ---------------------------------------------------------------------------

struct App {
    target: PinnedTarget,
    capability: Option<CapabilityDoc>,
    /// Screen stack; index 0 is always the task list (root).
    stack: Vec<Screen>,
    modal: Option<Modal>,
    /// Active guided form (create/edit); leaf input lives in `modal`.
    wizard: Option<Wizard>,
    /// Mutation waiting on its revalidate `get` result.
    pending_mut: Option<PendingMut>,
    status_left: String,
    status_right: String,
    task: Option<Task>,
    task_label: String,
    quit: bool,
    /// Hit regions recorded during the last frame (tui-surfaces/v2 §5).
    hits: HitMap,
    theme: Theme,
}

impl App {
    fn new(target: PinnedTarget, capability: Option<CapabilityDoc>) -> Self {
        App {
            target,
            capability,
            stack: vec![Screen::TaskList(TaskListScreen::new())],
            modal: None,
            wizard: None,
            pending_mut: None,
            status_left: String::new(),
            status_right: String::new(),
            task: None,
            task_label: String::new(),
            quit: false,
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        }
    }

    fn top(&self) -> &Screen {
        self.stack.last().expect("stack never empty")
    }

    fn top_mut(&mut self) -> &mut Screen {
        self.stack.last_mut().expect("stack never empty")
    }

    fn push(&mut self, screen: Screen) {
        self.stack.push(screen);
    }

    fn pop(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        }
    }

    fn set_status_left(&mut self, left: &str) {
        self.status_left = left.to_string();
        self.status_right.clear();
    }

    // --- task runner ---------------------------------------------------------

    /// Spawn `cli::run_args` on a worker thread. Cancellation is
    /// cooperative: the result is dropped and the status reads
    /// "cancelled"; the CLI's own socket timeouts bound the work.
    fn start_task(&mut self, kind: TaskKind, label: &str, args: Vec<String>, done: TaskDone) {
        let argv = args;
        self.start_task_closure(kind, label, done, move || {
            cli::run_args(&argv).map_err(|e| cli_error_line(&e))
        });
    }

    /// Spawn an arbitrary blocking CLI-core closure on a worker thread.
    fn start_task_closure<F>(&mut self, kind: TaskKind, label: &str, done: TaskDone, f: F)
    where
        F: FnOnce() -> Result<Value, String> + Send + 'static,
    {
        if self.task.is_some() {
            // One op at a time (TS TaskRunner queues; we refuse politely).
            self.set_status_left(&format!("busy: {} still running", self.task_label));
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        self.task = Some(Task {
            rx,
            kind,
            label: label.to_string(),
            done,
            cancelled: false,
        });
        self.task_label = label.to_string();
        self.status_right = "running…".to_string();
    }

    fn cancel_task(&mut self) {
        if let Some(task) = self.task.as_mut() {
            task.cancelled = true;
        }
    }

    fn poll_task(&mut self) {
        let Some(task) = self.task.as_mut() else {
            return;
        };
        let result = match task.rx.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("cli worker disconnected".to_string()))
            }
        };
        let Some(result) = result else {
            return;
        };
        let task = self.task.take().expect("task present");
        let label = task.label.clone();
        let done = task.done.clone();
        let kind = task.kind;
        if task.cancelled {
            self.set_status_left(&format!("{label} cancelled"));
            self.status_right.clear();
            return;
        }
        self.status_right.clear();
        match result {
            Ok(payload) => self.handle_task_payload(kind, &done, &payload),
            Err(err) => self.handle_task_error(kind, &done, &label, &err),
        }
    }

    fn handle_task_error(&mut self, kind: TaskKind, _done: &TaskDone, label: &str, err: &str) {
        match kind {
            TaskKind::TaskListLoad => {
                if let Screen::TaskList(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::DetailLoad => {
                if let Screen::TaskDetail(s) = self.top_mut() {
                    if err.starts_with("task_not_found") {
                        s.phase = Phase::Missing;
                    } else {
                        s.phase = Phase::Error;
                        s.error_text = err.to_string();
                    }
                }
            }
            TaskKind::RunsLoad => {
                if let Screen::Runs(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::DriversLoad => {
                if let Screen::Drivers(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::Op => {
                if matches!(_done, TaskDone::Revalidate) {
                    self.pending_mut = None;
                }
                self.set_status_left(&format!("{label} failed: {err}"));
            }
        }
    }

    fn handle_task_payload(&mut self, kind: TaskKind, done: &TaskDone, payload: &Value) {
        match kind {
            TaskKind::TaskListLoad => {
                if let Screen::TaskList(s) = self.top_mut() {
                    s.tasks = as_tasks(payload);
                    // §3.6.1: schedule-first groups — stable sort by
                    // rank keeps payload order inside each group.
                    let mut items: Vec<_> =
                        s.tasks.iter().map(task_select_item).collect();
                    items.sort_by_key(|it| task_group_rank(&it.value));
                    s.list.set_items(items);
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::DetailLoad => {
                if let Screen::TaskDetail(s) = self.top_mut() {
                    let task_v = payload.get("task").and_then(as_task);
                    match task_v {
                        Some(t) => {
                            s.task = Some(t);
                            s.recent_runs = payload
                                .get("runs")
                                .filter(|r| !r.is_null())
                                .map(as_runs)
                                .unwrap_or_default();
                            s.phase = Phase::Ready;
                            s.error_text.clear();
                        }
                        None => {
                            s.phase = Phase::Error;
                            s.error_text = "get returned no task payload".to_string();
                        }
                    }
                }
            }
            TaskKind::RunsLoad => {
                if let Screen::Runs(s) = self.top_mut() {
                    s.list
                        .set_items(as_runs(payload).iter().map(run_select_item).collect());
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::DriversLoad => {
                let target_label = format_target_label(&self.target);
                if let Screen::Drivers(s) = self.top_mut() {
                    let tasks = as_tasks(payload);
                    let mut lines: Vec<String> = Vec::new();
                    let mut seen = std::collections::HashSet::new();
                    for t in &tasks {
                        let driver = as_record(t.get("driver"));
                        let state = driver
                            .and_then(|d| d.get("state"))
                            .map(|v| fmt_value(Some(v)))
                            .unwrap_or_else(|| "none".to_string());
                        let detail = driver
                            .and_then(|d| d.get("detail"))
                            .map(|v| fmt_value(Some(v)))
                            .unwrap_or_default();
                        let key = format!("{state}|{detail}");
                        if seen.insert(key) {
                            lines.push(format!("driver coverage: {state} — {detail}"));
                        }
                    }
                    if lines.is_empty() {
                        lines.push(
                            "no tasks — driver state is per-session; run `schedule status` (s) to probe the OS scheduler explicitly"
                                .to_string(),
                        );
                    }
                    lines.push(format!("pinned target: {target_label}"));
                    lines.push(
                        "drivers: OS scheduler entry (schedule install) · opt-in watch process · manual tick. tick/reconcile/watch/schedule-status are mutations — explicit keys only."
                            .to_string(),
                    );
                    s.lines = lines;
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::Op => self.handle_op_payload(done, payload),
        }
    }

    fn handle_op_payload(&mut self, done: &TaskDone, payload: &Value) {
        match done {
            TaskDone::ScreenLoad => {}
            TaskDone::CreateStatus => {
                let task_v = payload.get("task").and_then(as_task);
                let id = task_v
                    .as_ref()
                    .and_then(|t| t.get("task_id"))
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_else(|| "?".to_string());
                let name = task_v
                    .as_ref()
                    .and_then(|t| t.get("name"))
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_else(|| "?".to_string());
                self.set_status_left(&format!("created {id} — {name}"));
                self.reload_root_list();
            }
            TaskDone::Mutate { label, task_id } => {
                self.set_status_left(&format!("{label} ok"));
                self.reload_detail(task_id);
                self.reload_root_list();
            }
            TaskDone::DeleteDone { label } => {
                self.set_status_left(&format!("{label} ok"));
                self.pop();
                self.reload_root_list();
            }
            TaskDone::ReconcileDone { task_id } => {
                let materialized = fmt_value(payload.get("materialized"));
                self.set_status_left(&format!("reconcile ok — materialized {materialized}"));
                self.reload_detail(task_id);
                self.reload_root_list();
            }
            TaskDone::DriversOp {
                kind,
                store_schedule,
                reload,
            } => {
                if *store_schedule {
                    if let Screen::Drivers(s) = self.top_mut() {
                        s.last_schedule_status = payload.get("schedule").cloned();
                    }
                }
                match kind {
                    DriversOpKind::ScheduleStatus => {
                        self.set_status_left("schedule status refreshed");
                    }
                    DriversOpKind::Install => {
                        // TS renders String(asRecord(payload.driver) ?? "") —
                        // the driver field is a string, so asRecord yields
                        // null → "". Keep the same honest rendering.
                        self.set_status_left("schedule install ok — ");
                    }
                    DriversOpKind::Uninstall => {
                        self.set_status_left("schedule uninstall ok");
                    }
                    DriversOpKind::Tick => {
                        let fired = payload
                            .get("fired")
                            .and_then(Value::as_array)
                            .map(|a| a.len())
                            .unwrap_or(0);
                        let missed = fmt_value(payload.get("missed_materialized"));
                        self.set_status_left(&format!(
                            "tick ok — fired {fired}, missed materialized {missed}"
                        ));
                    }
                }
                self.reload_root_list();
                if *reload {
                    self.reload_drivers_screen();
                }
            }
            TaskDone::Revalidate => self.handle_revalidate(payload),
        }
    }

    fn reload_root_list(&mut self) {
        self.reload_screen_at(0);
    }

    fn reload_detail(&mut self, task_id: &str) {
        // Prefer reloading an existing detail screen for this task;
        // otherwise just refresh the root list.
        for s in self.stack.iter_mut().rev() {
            if let Screen::TaskDetail(d) = s {
                if d.task_id == task_id {
                    d.phase = Phase::Loading;
                    d.scroll = 0;
                    let id = d.task_id.clone();
                    self.start_detail_load(id);
                    return;
                }
            }
        }
        self.reload_root_list();
    }

    fn reload_drivers_screen(&mut self) {
        for s in self.stack.iter_mut().rev() {
            if let Screen::Drivers(d) = s {
                d.phase = Phase::Loading;
                d.scroll = 0;
                self.start_task(
                    TaskKind::DriversLoad,
                    "drivers",
                    vec!["list".to_string()],
                    TaskDone::ScreenLoad,
                );
                return;
            }
        }
    }

    fn start_detail_load(&mut self, task_id: String) {
        self.start_task_closure(
            TaskKind::DetailLoad,
            "task",
            TaskDone::ScreenLoad,
            move || {
                let get = cli::run_args(&["get".to_string(), task_id.clone()]);
                match get {
                    Err(e) => Err(cli_error_line(&e)),
                    Ok(g) => {
                        let runs = cli::run_args(&[
                            "runs".to_string(),
                            "--task".to_string(),
                            task_id.clone(),
                            "--limit".to_string(),
                            "20".to_string(),
                        ])
                        .ok()
                        .map(|o| o.get("runs").cloned().unwrap_or(Value::Null));
                        Ok(json!({
                            "task": g.get("task").cloned().unwrap_or(Value::Null),
                            "runs": runs.unwrap_or(Value::Null),
                        }))
                    }
                }
            },
        );
    }

    fn reload_screen_at(&mut self, idx: usize) {
        enum Reload {
            Task(TaskKind, &'static str, Vec<String>),
            Detail(String),
            None,
        }
        let reload = match self.stack.get_mut(idx) {
            Some(Screen::TaskList(s)) => {
                s.phase = Phase::Loading;
                Reload::Task(TaskKind::TaskListLoad, "list", vec!["list".to_string()])
            }
            Some(Screen::TaskDetail(s)) => {
                let id = s.task_id.clone();
                s.phase = Phase::Loading;
                s.scroll = 0;
                Reload::Detail(id)
            }
            Some(Screen::Runs(s)) => {
                s.phase = Phase::Loading;
                let mut args = vec!["runs".to_string(), "--limit".to_string(), "200".to_string()];
                if let Some(t) = &s.task_filter {
                    args.push("--task".to_string());
                    args.push(t.clone());
                }
                Reload::Task(TaskKind::RunsLoad, "runs", args)
            }
            Some(Screen::Drivers(s)) => {
                s.phase = Phase::Loading;
                Reload::Task(TaskKind::DriversLoad, "drivers", vec!["list".to_string()])
            }
            _ => Reload::None,
        };
        match reload {
            Reload::Task(kind, label, args) => {
                self.start_task(kind, label, args, TaskDone::ScreenLoad)
            }
            Reload::Detail(id) => self.start_detail_load(id),
            Reload::None => {}
        }
    }

    // --- mutation gating ------------------------------------------------------

    fn gate(&mut self, command: &str) -> bool {
        let gate = mutation_allowed(self.capability.as_ref(), command);
        if !gate.allowed {
            self.set_status_left(&format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| command.to_string())
            ));
            return false;
        }
        true
    }

    // --- confirm / prompt / select ----------------------------------------------

    fn open_confirm(&mut self, modal: ConfirmModal) {
        self.modal = Some(Modal::Confirm(Box::new(modal)));
    }

    fn open_prompt(&mut self, kind: PromptKind, label: &str, placeholder: &str, draft: &str) {
        self.modal = Some(Modal::Prompt {
            kind,
            draft: draft.to_string(),
            placeholder: placeholder.to_string(),
            label: label.to_string(),
        });
    }

    fn confirm_accepted(&mut self, action: ConfirmAction) {
        self.modal = None;
        match action {
            ConfirmAction::Run { args, label, done } => {
                self.start_task(TaskKind::Op, &label, args, done);
            }
            ConfirmAction::StartWatch => {
                self.start_watch_detached();
            }
            ConfirmAction::Revalidate(pm) => {
                self.pending_mut = Some(pm);
                let task_id = match &self.pending_mut {
                    Some(p) => p.args.get(1).cloned().unwrap_or_default(),
                    None => String::new(),
                };
                self.start_task(
                    TaskKind::Op,
                    "revalidate",
                    vec!["get".to_string(), task_id],
                    TaskDone::Revalidate,
                );
            }
        }
    }

    // --- revalidation continuations ----------------------------------------------

    /// Called when a `revalidate` Op task returns its `get` payload:
    /// route to the pending mutation or mark stale.
    fn handle_revalidate(&mut self, payload: &Value) {
        let Some(pm) = self.pending_mut.take() else {
            return;
        };
        let fresh = payload.get("task").and_then(as_task);
        let Some(fresh_task) = fresh else {
            // Task vanished — honest stale signal.
            if let Screen::TaskDetail(s) = self.top_mut() {
                s.phase = Phase::Missing;
            }
            self.set_status_left("stale: task no longer exists");
            return;
        };
        let fresh_updated = fresh_task
            .get("updated_at")
            .and_then(Value::as_str)
            .map(str::to_string);
        let opened = pm.opened_updated_at.clone();
        if let (Some(o), Some(f)) = (&opened, &fresh_updated) {
            if o != f {
                // TS: confirm "Task changed since this view opened" —
                // Apply anyway runs; Refresh instead aborts.
                let name = fresh_task
                    .get("name")
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_default();
                let task_id = pm
                    .args
                    .get(1)
                    .cloned()
                    .unwrap_or_else(|| fmt_value(fresh_task.get("task_id")));
                self.open_confirm(ConfirmModal {
                    title: "Task changed since this view opened".to_string(),
                    target_lines: vec![
                        format!("task: {task_id} ({name})"),
                        format!("updated_at was: {o}"),
                        format!("updated_at now: {f}"),
                    ],
                    consequence:
                        "the task changed underneath this view; applying now writes to the latest state"
                            .to_string(),
                    danger: false,
                    confirm_label: "Apply anyway".to_string(),
                    cancel_label: Some("Refresh instead".to_string()),
                    focus_confirm: true,
                    action: ConfirmAction::Run {
                        args: pm.args.clone(),
                        label: pm.label.clone(),
                        done: done_for(&pm.after, &pm.label),
                    },
                });
                return;
            }
        }
        // Unchanged (or no baseline) → run the mutation.
        self.run_pending_mut(pm);
    }

    fn run_pending_mut(&mut self, pm: PendingMut) {
        let done = done_for(&pm.after, &pm.label);
        self.start_task(TaskKind::Op, &pm.label, pm.args, done);
    }

    // --- guided forms -------------------------------------------------------------

    /// Cancel the active wizard + any leaf modal.
    fn wiz_cancel(&mut self) {
        self.wizard = None;
        self.modal = None;
    }

    /// Open the leaf modal for the wizard's current step.
    fn wiz_open_modal(&mut self) {
        let Some(wiz) = self.wizard.as_mut() else {
            return;
        };
        match wiz {
            Wizard::Create(c) => match c.step {
                CreateStep::Name => {
                    self.open_prompt(PromptKind::Wizard, "Task name", "", "");
                }
                CreateStep::Prompt => {
                    self.open_prompt(
                        PromptKind::Wizard,
                        "Prompt delivered to the destination agent",
                        "",
                        "",
                    );
                }
                CreateStep::Schedule => {
                    if c.sched.is_none() {
                        c.sched = Some(SchedWiz::new(None));
                    }
                    self.sched_open_modal();
                }
                CreateStep::Dest => {
                    if c.dest.is_none() {
                        c.dest = Some(DestWiz::new(None));
                    }
                    self.dest_open_modal();
                }
                CreateStep::Misfire => {
                    let mut list = SelectList::new("no misfire policies", false);
                    list.set_items(vec![
                        SelectItem {
                            value: "skip".to_string(),
                            label: "skip".to_string(),
                            detail: "past occurrences become missed".to_string(),
                            disabled: false,
                        },
                        SelectItem {
                            value: "run_once".to_string(),
                            label: "run_once".to_string(),
                            detail: "collapse owed into one fire".to_string(),
                            disabled: false,
                        },
                    ]);
                    self.modal = Some(Modal::Select(SelectModal {
                        list,
                        title: "Misfire policy".to_string(),
                        route: SelectRoute::Wizard,
                    }));
                }
            },
            Wizard::Edit(e) => match e.field {
                None => {
                    // Field picker.
                    let task = e.task.clone();
                    let mut list = SelectList::new("no editable fields", false);
                    list.set_items(vec![
                        SelectItem {
                            value: "name".to_string(),
                            label: "name".to_string(),
                            detail: fmt_value(task.get("name")),
                            disabled: false,
                        },
                        SelectItem {
                            value: "prompt".to_string(),
                            label: "prompt".to_string(),
                            detail: task
                                .get("prompt")
                                .and_then(Value::as_str)
                                .map(|p| p.chars().take(80).collect())
                                .unwrap_or_default(),
                            disabled: false,
                        },
                        SelectItem {
                            value: "schedule".to_string(),
                            label: "schedule".to_string(),
                            detail: schedule_summary(task.get("schedule")),
                            disabled: false,
                        },
                        SelectItem {
                            value: "destination".to_string(),
                            label: "destination".to_string(),
                            detail: destination_summary(task.get("destination")),
                            disabled: false,
                        },
                        SelectItem {
                            value: "misfire".to_string(),
                            label: "misfire policy".to_string(),
                            detail: fmt_value(task.get("misfire")),
                            disabled: false,
                        },
                    ]);
                    self.modal = Some(Modal::Select(SelectModal {
                        list,
                        title: "Edit task field".to_string(),
                        route: SelectRoute::Wizard,
                    }));
                }
                Some(EditField::Name) | Some(EditField::Prompt) => {
                    let is_name = e.field == Some(EditField::Name);
                    let current = e
                        .task
                        .get(if is_name { "name" } else { "prompt" })
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_default();
                    let label = if is_name {
                        "New task name"
                    } else {
                        "New prompt"
                    };
                    self.open_prompt(PromptKind::Wizard, label, "", &current);
                }
                Some(EditField::Schedule) => {
                    if e.sched.is_none() {
                        e.sched = Some(SchedWiz::new(e.task.get("schedule")));
                    }
                    self.sched_open_modal();
                }
                Some(EditField::Destination) => {
                    if e.dest.is_none() {
                        e.dest = Some(DestWiz::new(e.task.get("destination")));
                    }
                    self.dest_open_modal();
                }
                Some(EditField::Misfire) => {
                    let current = e
                        .task
                        .get("misfire")
                        .and_then(Value::as_str)
                        .unwrap_or("skip");
                    let mut list = SelectList::new("", false);
                    list.set_items(vec![
                        SelectItem {
                            value: "skip".to_string(),
                            label: "skip".to_string(),
                            detail: "past occurrences become missed".to_string(),
                            disabled: false,
                        },
                        SelectItem {
                            value: "run_once".to_string(),
                            label: "run_once".to_string(),
                            detail: "collapse owed into one fire".to_string(),
                            disabled: false,
                        },
                    ]);
                    // Pre-select the current policy.
                    if let Some(pos) = list.items.iter().position(|i| i.value == current) {
                        list.cursor = pos;
                    }
                    self.modal = Some(Modal::Select(SelectModal {
                        list,
                        title: "Misfire policy".to_string(),
                        route: SelectRoute::Wizard,
                    }));
                }
            },
        }
    }

    /// Open the leaf modal for the schedule sub-wizard's current step.
    /// Builds the `Modal` inside the wizard borrow, then assigns it —
    /// avoids a second `&mut self` borrow while `s` is live.
    fn sched_open_modal(&mut self) {
        let modal = {
            let wiz = match self.wizard.as_mut() {
                Some(Wizard::Create(c)) => c.sched.as_mut(),
                Some(Wizard::Edit(e)) => e.sched.as_mut(),
                _ => None,
            };
            let Some(s) = wiz else { return };
            match s.step {
                SchedStep::PickType => {
                    let cur = s.cur_type().map(str::to_string);
                    let mut items = Vec::new();
                    for (ty, label) in SCHEDULE_TYPES {
                        let is_cur = cur.as_deref() == Some(ty);
                        items.push(SelectItem {
                            value: ty.to_string(),
                            label: label.to_string(),
                            detail: if is_cur {
                                "current".to_string()
                            } else {
                                String::new()
                            },
                            disabled: false,
                        });
                    }
                    items.push(SelectItem {
                        value: "webhook".to_string(),
                        label: "webhook — unsupported".to_string(),
                        detail: "unsupported_schedule — upstream gap (ADR-0026)".to_string(),
                        disabled: true,
                    });
                    let mut list = SelectList::new("no schedule types", false);
                    list.set_items(items);
                    Some(Modal::Select(SelectModal {
                        list,
                        title: "Schedule type".to_string(),
                        route: SelectRoute::Wizard,
                    }))
                }
                SchedStep::IntervalMin => {
                    let prefill = if s.cur_type() == Some("interval") {
                        s.cur
                            .as_ref()
                            .and_then(|c| c.get("every_ms"))
                            .and_then(Value::as_i64)
                            .map(|ms| (ms / 60_000).to_string())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    };
                    Some(prompt_modal(
                        "Interval — every N minutes (min 1, >= 60000ms)",
                        &prefill,
                    ))
                }
                SchedStep::FixedTime => Some(prompt_modal(
                    "Wall-clock time HH:MM (24h)",
                    &s.cur_field_str("time_of_day"),
                )),
                SchedStep::FixedWeekdays => {
                    let prefill = s
                        .cur
                        .as_ref()
                        .and_then(|c| c.get("weekdays"))
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .map(|d| fmt_value(Some(d)))
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    Some(prompt_modal(
                        "Weekdays, comma-separated 0=Sun..6=Sat (empty = daily)",
                        &prefill,
                    ))
                }
                SchedStep::FixedTz => Some(prompt_modal(
                    "Time zone IANA name (empty = host local)",
                    &s.cur_field_str("time_zone"),
                )),
                SchedStep::OnceAt => Some(prompt_modal(
                    "Run at — ISO 8601 instant with offset",
                    &s.cur_field_str("run_at"),
                )),
                SchedStep::EventPick => {
                    let cur_on = s.cur_field_str("on");
                    let items: Vec<SelectItem<String>> = HOOK_EVENT_NAMES
                        .iter()
                        .map(|name| SelectItem {
                            value: name.to_string(),
                            label: name.to_string(),
                            detail: if cur_on == *name {
                                "current".to_string()
                            } else {
                                String::new()
                            },
                            disabled: false,
                        })
                        .collect();
                    let mut list = SelectList::new("no hook events", true);
                    list.set_items(items);
                    Some(Modal::Select(SelectModal {
                        list,
                        title: "Event hook".to_string(),
                        route: SelectRoute::Wizard,
                    }))
                }
                SchedStep::EventFilter => {
                    let prefill = s
                        .cur
                        .as_ref()
                        .and_then(|c| c.get("filter"))
                        .filter(|f| f.is_object())
                        .map(|f| serde_json::to_string(f).unwrap_or_default())
                        .unwrap_or_default();
                    Some(prompt_modal(
                        "Event filter JSON (optional, e.g. {\"agent_status\":\"blocked\"}) — empty = none",
                        &prefill,
                    ))
                }
                SchedStep::EventDebounce | SchedStep::EventCooldown | SchedStep::EventMaxFires => {
                    let (label, cur_val) = match s.step {
                        SchedStep::EventDebounce => ("debounce_ms", s.cur_field_num("debounce_ms")),
                        SchedStep::EventCooldown => ("cooldown_ms", s.cur_field_num("cooldown_ms")),
                        _ => ("max_fires", s.cur_field_num("max_fires")),
                    };
                    Some(prompt_modal(
                        &format!("{label} ms/count (empty = unset)"),
                        &cur_val,
                    ))
                }
            }
        };
        if let Some(m) = modal {
            self.modal = Some(m);
        }
    }

    /// Open the leaf modal for the destination sub-wizard's current step.
    /// Same borrow discipline as `sched_open_modal`.
    fn dest_open_modal(&mut self) {
        let pinned_ws = self.target.workspace_id.clone();
        let pinned_pane_id = self.target.origin_pane_id.clone();
        let modal = {
            let wiz = match self.wizard.as_mut() {
                Some(Wizard::Create(c)) => c.dest.as_mut(),
                Some(Wizard::Edit(e)) => e.dest.as_mut(),
                _ => None,
            };
            let Some(d) = wiz else { return };
            match d.step {
                DestStep::PickKind => {
                    let cur = d.cur_kind().map(str::to_string);
                    let items = vec![
                        SelectItem {
                            value: "pane".to_string(),
                            label: "pane — deliver prompt into an existing pane".to_string(),
                            detail: String::new(),
                            disabled: false,
                        },
                        SelectItem {
                            value: "launch".to_string(),
                            label: "launch — start a new agent on a surface".to_string(),
                            detail: if cur.as_deref() == Some("launch") {
                                "current".to_string()
                            } else {
                                String::new()
                            },
                            disabled: false,
                        },
                    ];
                    let mut list = SelectList::new("no destination kinds", false);
                    list.set_items(items);
                    Some(Modal::Select(SelectModal {
                        list,
                        title: "Destination kind".to_string(),
                        route: SelectRoute::Wizard,
                    }))
                }
                DestStep::PaneId => {
                    let cur = d
                        .cur
                        .as_ref()
                        .and_then(|c| c.get("pane_id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| pinned_pane_id.clone())
                        .unwrap_or_default();
                    Some(prompt_modal("Target pane_id", &cur))
                }
                DestStep::PickSurface => {
                    let ws_detail = match &pinned_ws {
                        Some(w) => format!("ws {w}"),
                        None => "no pinned workspace".to_string(),
                    };
                    let items = vec![
                        SelectItem {
                            value: "workspace".to_string(),
                            label: "existing workspace".to_string(),
                            detail: ws_detail,
                            disabled: false,
                        },
                        SelectItem {
                            value: "new_workspace".to_string(),
                            label: "new workspace".to_string(),
                            detail: String::new(),
                            disabled: false,
                        },
                        SelectItem {
                            value: "tab".to_string(),
                            label: "tab in a workspace".to_string(),
                            detail: String::new(),
                            disabled: false,
                        },
                    ];
                    let mut list = SelectList::new("no surface kinds", false);
                    list.set_items(items);
                    Some(Modal::Select(SelectModal {
                        list,
                        title: "Launch surface".to_string(),
                        route: SelectRoute::Wizard,
                    }))
                }
                DestStep::WorkspaceId => Some(prompt_modal("workspace_id", "")),
                DestStep::TabId => Some(prompt_modal("tab_id", "")),
                DestStep::Agent => {
                    let prefill = d
                        .cur
                        .as_ref()
                        .and_then(|c| c.get("agent"))
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_default();
                    Some(prompt_modal(
                        "Agent name (provider/agent id, e.g. claude, codex)",
                        &prefill,
                    ))
                }
                DestStep::LaunchArgs => {
                    let prefill = d
                        .cur
                        .as_ref()
                        .and_then(|c| c.get("launch_args"))
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .map(|v| fmt_value(Some(v)))
                                .collect::<Vec<_>>()
                                .join(",")
                        })
                        .unwrap_or_default();
                    Some(prompt_modal(
                        "Launch args, comma-separated (empty = none)",
                        &prefill,
                    ))
                }
                DestStep::Via => {
                    let items = vec![
                        SelectItem {
                            value: "direct".to_string(),
                            label: "direct — agent.start/prompt on the surface".to_string(),
                            detail: String::new(),
                            disabled: false,
                        },
                        SelectItem {
                            value: "handoff-execute".to_string(),
                            label: "handoff-execute — via rebuildup.handoff".to_string(),
                            detail: String::new(),
                            disabled: false,
                        },
                    ];
                    let mut list = SelectList::new("no via modes", false);
                    list.set_items(items);
                    Some(Modal::Select(SelectModal {
                        list,
                        title: "Delivery via".to_string(),
                        route: SelectRoute::Wizard,
                    }))
                }
            }
        };
        if let Some(m) = modal {
            self.modal = Some(m);
        }
    }

    // --- wizard result handlers -----------------------------------------------------

    /// A wizard leaf prompt submitted (Enter on a Prompt modal).
    fn wiz_prompt(&mut self, raw: String) {
        let Some(wiz) = self.wizard.as_mut() else {
            return;
        };
        let act = wiz_prompt_step(wiz, &raw);
        self.wiz_apply(act);
    }

    /// A wizard leaf select submitted (Enter on a Select modal).
    fn wiz_select(&mut self, value: String) {
        let pinned_ws = self.target.workspace_id.clone();
        let Some(wiz) = self.wizard.as_mut() else {
            return;
        };
        let act = wiz_select_step(wiz, &value, pinned_ws.as_deref());
        self.wiz_apply(act);
    }

    /// Apply the outcome of a wizard step.
    fn wiz_apply(&mut self, act: WizAct) {
        match act {
            WizAct::Next => self.wiz_open_modal(),
            WizAct::SchedDone(v) => self.sched_done_parent(v),
            WizAct::DestDone(v) => self.dest_done_parent(v),
            WizAct::CreateReady => {
                if let Some(w) = self.wizard.take() {
                    self.finish_create_wizard(w);
                }
            }
            WizAct::EditSpec(spec, opened) => self.run_mut_spec(spec, opened),
            WizAct::Fail(msg) => {
                self.set_status_left(&msg);
                self.wizard = None;
            }
            WizAct::Abort => {
                self.wizard = None;
            }
        }
    }

    /// The schedule sub-form produced a value → continue the parent.
    fn sched_done_parent(&mut self, schedule: Value) {
        enum Next {
            OpenModal,
            Spec(Box<MutSpec>, Option<String>),
        }
        let next = {
            let Some(wiz) = self.wizard.as_mut() else {
                return;
            };
            match wiz {
                Wizard::Create(c) => {
                    c.schedule = Some(schedule);
                    c.step = CreateStep::Dest;
                    if c.dest.is_none() {
                        c.dest = Some(DestWiz::new(None));
                    }
                    Next::OpenModal
                }
                Wizard::Edit(e) => {
                    let name = e
                        .task
                        .get("name")
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_default();
                    let summary = schedule_summary(Some(&schedule));
                    Next::Spec(
                        Box::new(MutSpec {
                            gate_cmd: "update".to_string(),
                            label: "update schedule".to_string(),
                            args: vec![
                                "update".to_string(),
                                e.task_id.clone(),
                                "--schedule".to_string(),
                                serde_json::to_string(&schedule).unwrap_or_default(),
                            ],
                            confirm: Some(ConfirmData {
                                title: "Change task schedule?".to_string(),
                                target_lines: vec![
                                    format!("task: {} ({})", e.task_id, name),
                                    format!("new schedule: {summary}"),
                                ],
                                consequence: "resets the interval grid anchor; owed occurrences before now are not fired retroactively".to_string(),
                                confirm_label: "Apply".to_string(),
                                danger: false,
                            }),
                            after: MutAfter::Mutate {
                                task_id: e.task_id.clone(),
                            },
                        }),
                        e.opened_updated_at.clone(),
                    )
                }
            }
        };
        match next {
            Next::OpenModal => self.wiz_open_modal(),
            Next::Spec(spec, opened) => {
                self.wizard = None;
                self.run_mut_spec(*spec, opened);
            }
        }
    }

    /// The destination sub-form produced a value → continue the parent.
    fn dest_done_parent(&mut self, destination: Value) {
        enum Next {
            OpenModal,
            Spec(Box<MutSpec>, Option<String>),
        }
        let next = {
            let Some(wiz) = self.wizard.as_mut() else {
                return;
            };
            match wiz {
                Wizard::Create(c) => {
                    c.destination = Some(destination);
                    c.step = CreateStep::Misfire;
                    Next::OpenModal
                }
                Wizard::Edit(e) => {
                    let name = e
                        .task
                        .get("name")
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_default();
                    let summary = destination_summary(Some(&destination));
                    Next::Spec(
                        Box::new(MutSpec {
                            gate_cmd: "update".to_string(),
                            label: "update destination".to_string(),
                            args: vec![
                                "update".to_string(),
                                e.task_id.clone(),
                                "--destination".to_string(),
                                serde_json::to_string(&destination).unwrap_or_default(),
                            ],
                            confirm: Some(ConfirmData {
                                title: "Change task destination?".to_string(),
                                target_lines: vec![
                                    format!("task: {} ({})", e.task_id, name),
                                    format!("new destination: {summary}"),
                                ],
                                consequence: "future fires deliver to the new destination"
                                    .to_string(),
                                confirm_label: "Apply".to_string(),
                                danger: false,
                            }),
                            after: MutAfter::Mutate {
                                task_id: e.task_id.clone(),
                            },
                        }),
                        e.opened_updated_at.clone(),
                    )
                }
            }
        };
        match next {
            Next::OpenModal => self.wiz_open_modal(),
            Next::Spec(spec, opened) => {
                self.wizard = None;
                self.run_mut_spec(*spec, opened);
            }
        }
    }

    /// Misfire select inside Create → build args → confirm → run.
    fn finish_create_wizard(&mut self, wiz: Wizard) {
        let Wizard::Create(c) = wiz else { return };
        let Some(schedule) = c.schedule.clone() else {
            return;
        };
        let Some(destination) = c.destination.clone() else {
            return;
        };
        let Some(misfire) = c.misfire.clone() else {
            return;
        };
        let name = c.name.clone();
        let prompt = c.prompt.clone();
        let args = vec![
            "create".to_string(),
            "--name".to_string(),
            name.clone(),
            "--prompt".to_string(),
            prompt.clone(),
            "--schedule".to_string(),
            serde_json::to_string(&schedule).unwrap_or_default(),
            "--destination".to_string(),
            serde_json::to_string(&destination).unwrap_or_default(),
            "--misfire".to_string(),
            misfire.clone(),
            "--enabled".to_string(),
            "true".to_string(),
            "--created-by".to_string(),
            "tui".to_string(),
        ];
        let target_label = format_target_label(&self.target);
        let summary = vec![
            format!("name: {name}"),
            format!("prompt: {prompt}"),
            format!("schedule: {}", schedule_summary(Some(&schedule))),
            format!("destination: {}", destination_summary(Some(&destination))),
            format!("misfire: {misfire} · enabled: true"),
            format!("target: {target_label}"),
        ];
        self.open_confirm(ConfirmModal {
            title: "Create automation task?".to_string(),
            target_lines: summary,
            consequence:
                "registers a durable scheduled/event task; the OS scheduler or watch driver will fire it"
                    .to_string(),
            danger: false,
            confirm_label: "Create".to_string(),
            cancel_label: None,
            focus_confirm: true,
            action: ConfirmAction::Run {
                args,
                label: "create".to_string(),
                done: TaskDone::CreateStatus,
            },
        });
    }

    // --- mutation pipeline ------------------------------------------------------------

    /// gate → confirm? → revalidate → op (TS `mutate`).
    fn run_mut_spec(&mut self, spec: MutSpec, opened_updated_at: Option<String>) {
        if !self.gate(&spec.gate_cmd) {
            return;
        }
        if let Some(c) = spec.confirm.clone() {
            let task_id = spec.args.get(1).cloned().unwrap_or_default();
            let pm = PendingMut {
                label: spec.label.clone(),
                args: spec.args.clone(),
                after: spec.after.clone(),
                opened_updated_at,
            };
            self.open_confirm(ConfirmModal {
                title: c.title,
                target_lines: c.target_lines,
                consequence: c.consequence,
                danger: c.danger,
                confirm_label: c.confirm_label,
                cancel_label: None,
                focus_confirm: true,
                action: ConfirmAction::Revalidate(pm),
            });
            let _ = task_id;
            return;
        }
        let pm = PendingMut {
            label: spec.label.clone(),
            args: spec.args.clone(),
            after: spec.after,
            opened_updated_at,
        };
        self.pending_mut = Some(pm);
        let args = spec.args;
        let task_id = args.get(1).cloned().unwrap_or_default();
        self.start_task(
            TaskKind::Op,
            "revalidate",
            vec!["get".to_string(), task_id],
            TaskDone::Revalidate,
        );
    }

    // --- flows (ports of tui-views.ts handlers) -----------------------------------

    /// `n` — guided create-task form.
    fn create_flow(&mut self) {
        if !self.gate("create") {
            return;
        }
        self.wizard = Some(Wizard::Create(CreateWiz::new()));
        self.wiz_open_modal();
    }

    /// `e` — guided edit menu on task detail.
    /// `(task_id, task Value, opened updated_at)` for the mutation
    /// starters — the detail screen when it is on top, else the
    /// console's selected task row (v2 actions menu).
    fn mutation_target(&self) -> Option<(String, Value, Option<String>)> {
        let opened = |t: &Value| {
            t.get("updated_at")
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        match self.top() {
            Screen::TaskDetail(s) => s
                .task
                .as_ref()
                .map(|t| (s.task_id.clone(), t.clone(), opened(t))),
            _ => match self.stack.first() {
                Some(Screen::TaskList(l)) if l.phase == Phase::Ready => {
                    l.list.selected().map(|i| {
                        let t = i.value.clone();
                        let id = task_field(&t, "task_id")
                            .map(|v| fmt_value(Some(v)))
                            .unwrap_or_default();
                        let opened_at = opened(&t);
                        (id, t, opened_at)
                    })
                }
                _ => None,
            },
        }
    }

    /// Global reconcile — no `--task` (GUI header button parity).
    fn reconcile_all(&mut self) {
        if !self.gate("reconcile") {
            return;
        }
        self.start_task(
            TaskKind::Op,
            "reconcile",
            vec!["reconcile".to_string()],
            TaskDone::ReconcileDone {
                task_id: String::new(),
            },
        );
    }

    /// `[ actions ]` chip / `a` key — per-task action menu mirroring
    /// the GUI `TaskActions` row (toggle / run now / edit / runs /
    /// delete). Mutating entries route through the existing confirm
    /// overlays.
    fn open_actions_menu(&mut self) {
        let Some((task_id, task)) = self.console_selected_task() else {
            return;
        };
        let name = fmt_value(task.get("name"));
        let enabled = task.get("enabled").and_then(Value::as_bool) == Some(true);
        let mut list = SelectList::new("no actions", false);
        list.set_items(vec![
            SelectItem {
                value: "toggle".to_string(),
                label: if enabled { "disable" } else { "enable" }.to_string(),
                detail: "stop/start future fires (confirm)".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "run-now".to_string(),
                label: "run now".to_string(),
                detail: "deliver the prompt immediately (confirm)".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "edit".to_string(),
                label: "edit".to_string(),
                detail: "guided edit wizard".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "runs".to_string(),
                label: "runs".to_string(),
                detail: "recent runs for this task".to_string(),
                disabled: false,
            },
            SelectItem {
                value: "delete".to_string(),
                label: "delete".to_string(),
                detail: "remove the task (confirm)".to_string(),
                disabled: false,
            },
        ]);
        self.modal = Some(Modal::Select(SelectModal {
            list,
            title: format!("actions — {}", sanitize_display(&ellipsize(&name, 40))),
            route: SelectRoute::TaskActions(task_id),
        }));
    }

    /// `(task_id, task Value)` of the console's selected row.
    fn console_selected_task(&self) -> Option<(String, Value)> {
        match self.stack.first() {
            Some(Screen::TaskList(l)) if l.phase == Phase::Ready => l.list.selected().map(|i| {
                let t = i.value.clone();
                let id = task_field(&t, "task_id")
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_default();
                (id, t)
            }),
            _ => None,
        }
    }

    /// Dispatch an actions-menu pick for `task_id`.
    fn task_action(&mut self, task_id: &str, verb: &str) {
        match verb {
            "toggle" => self.apply_key_act(KeyAct::Toggle),
            "run-now" => self.apply_key_act(KeyAct::RunNow),
            "edit" => self.apply_key_act(KeyAct::Edit),
            "runs" => self.apply_key_act(KeyAct::PushRuns(Some(task_id.to_string()))),
            "delete" => self.apply_key_act(KeyAct::Delete),
            _ => {}
        }
    }

    fn edit_menu(&mut self) {
        if !self.gate("update") {
            return;
        }
        let Some((task_id, task, opened)) = self.mutation_target() else {
            return;
        };
        self.wizard = Some(Wizard::Edit(EditWiz {
            task_id,
            opened_updated_at: opened,
            task,
            field: None,
            sched: None,
            dest: None,
        }));
        self.wiz_open_modal();
    }

    /// `t` — enable/disable with confirmation + revalidation.
    fn toggle_enabled(&mut self) {
        let Some((task_id, task, opened)) = self.mutation_target() else {
            return;
        };
        let name = task
            .get("name")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_default();
        let schedule_summary_s = schedule_summary(task.get("schedule"));
        let enabling = task.get("enabled").and_then(Value::as_bool) != Some(true);
        let _ = schedule_summary_s;
        let spec = MutSpec {
            gate_cmd: "set-enabled".to_string(),
            label: if enabling { "enable" } else { "disable" }.to_string(),
            args: vec![
                "set-enabled".to_string(),
                task_id.clone(),
                if enabling { "true" } else { "false" }.to_string(),
            ],
            confirm: Some(ConfirmData {
                title: if enabling {
                    "Enable task?"
                } else {
                    "Disable task?"
                }
                .to_string(),
                target_lines: vec![
                    format!("task: {task_id} ({name})"),
                    format!("schedule: {}", schedule_summary_s),
                ],
                consequence: if enabling {
                    "opens a new owed-occurrence window from now".to_string()
                } else {
                    "stops future fires and materializes owed occurrences as missed runs"
                        .to_string()
                },
                confirm_label: if enabling { "Enable" } else { "Disable" }.to_string(),
                danger: false,
            }),
            after: MutAfter::Mutate { task_id },
        };
        self.run_mut_spec(spec, opened);
    }

    /// `x` — run now with confirmation + revalidation.
    fn run_now(&mut self) {
        let Some((task_id, task, opened)) = self.mutation_target() else {
            return;
        };
        let name = task
            .get("name")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_default();
        let prompt = task
            .get("prompt")
            .and_then(Value::as_str)
            .map(|p| p.chars().take(120).collect::<String>())
            .unwrap_or_default();
        let dest = destination_summary(task.get("destination"));
        let target_label = format_target_label(&self.target);
        let spec = MutSpec {
            gate_cmd: "run-now".to_string(),
            label: "run-now".to_string(),
            args: vec!["run-now".to_string(), task_id.clone()],
            confirm: Some(ConfirmData {
                title: "Run task now?".to_string(),
                target_lines: vec![
                    format!("task: {task_id} ({name})"),
                    format!("prompt: {prompt}"),
                    format!("destination: {dest}"),
                    format!("target: {target_label}"),
                ],
                consequence:
                    "delivers the prompt to the destination agent immediately (agent.prompt/agent.start); a manual run record is created"
                        .to_string(),
                confirm_label: "Run now".to_string(),
                danger: false,
            }),
            after: MutAfter::Mutate { task_id },
        };
        self.run_mut_spec(spec, opened);
    }

    /// `c` — reconcile missed occurrences (explicit, no confirm in TS).
    fn reconcile(&mut self) {
        let task_id = match self.top() {
            Screen::TaskDetail(s) => s.task_id.clone(),
            _ => return,
        };
        if !self.gate("reconcile") {
            return;
        }
        self.start_task(
            TaskKind::Op,
            "reconcile",
            vec![
                "reconcile".to_string(),
                "--task".to_string(),
                task_id.clone(),
            ],
            TaskDone::ReconcileDone { task_id },
        );
    }

    /// `D` — delete the task with confirmation + revalidation.
    fn delete_task(&mut self) {
        let Some((task_id, task, opened)) = self.mutation_target() else {
            return;
        };
        let name = task
            .get("name")
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_default();
        let sched = schedule_summary(task.get("schedule"));
        let run_count = fmt_value(task.get("run_count"));
        let spec = MutSpec {
            gate_cmd: "delete".to_string(),
            label: "delete".to_string(),
            args: vec!["delete".to_string(), task_id.clone()],
            confirm: Some(ConfirmData {
                title: "Delete automation task?".to_string(),
                target_lines: vec![
                    format!("task: {task_id} ({name})"),
                    format!("schedule: {sched}"),
                    format!("runs recorded: {run_count}"),
                ],
                consequence:
                    "removes the task and stops all future fires; existing run records are kept"
                        .to_string(),
                confirm_label: "Delete".to_string(),
                danger: true,
            }),
            after: MutAfter::Delete,
        };
        self.run_mut_spec(spec, opened);
    }

    /// Drivers `s` — explicit `schedule status` probe.
    fn drivers_schedule_status(&mut self) {
        if !self.gate("schedule status") {
            return;
        }
        self.start_task(
            TaskKind::Op,
            "schedule status",
            vec!["schedule".to_string(), "status".to_string()],
            TaskDone::DriversOp {
                kind: DriversOpKind::ScheduleStatus,
                store_schedule: true,
                reload: false,
            },
        );
    }

    /// Drivers `i` — install the OS scheduler entry.
    fn drivers_schedule_install(&mut self) {
        if !self.gate("schedule install") {
            return;
        }
        let socket = self
            .target
            .socket_path
            .clone()
            .unwrap_or_else(|| "ambient".to_string());
        self.open_confirm(ConfirmModal {
            title: "Install OS scheduler entry?".to_string(),
            target_lines: vec![
                format!("platform: {}", host_platform_label()),
                "entry: rebuildup.automations.tick — one scheduler entry invoking `automations tick` every 60s".to_string(),
                format!("socket: {socket}"),
            ],
            consequence:
                "writes a launchd agent / systemd --user timer / schtasks entry on THIS host; fires scheduled tasks without any watch process"
                    .to_string(),
            danger: false,
            confirm_label: "Install".to_string(),
            cancel_label: None,
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec!["schedule".to_string(), "install".to_string()],
                label: "schedule install".to_string(),
                done: TaskDone::DriversOp {
                    kind: DriversOpKind::Install,
                    store_schedule: false,
                    reload: true,
                },
            },
        });
    }

    /// Drivers `u` — uninstall the OS scheduler entry.
    fn drivers_schedule_uninstall(&mut self) {
        if !self.gate("schedule uninstall") {
            return;
        }
        self.open_confirm(ConfirmModal {
            title: "Uninstall OS scheduler entry?".to_string(),
            target_lines: vec![format!(
                "entry: rebuildup.automations.tick on {}",
                host_platform_label()
            )],
            consequence:
                "removes the OS scheduler entry; scheduled tasks stop firing until another driver (watch/manual) runs"
                    .to_string(),
            danger: true,
            confirm_label: "Uninstall".to_string(),
            cancel_label: None,
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec!["schedule".to_string(), "uninstall".to_string()],
                label: "schedule uninstall".to_string(),
                done: TaskDone::DriversOp {
                    kind: DriversOpKind::Uninstall,
                    store_schedule: false,
                    reload: true,
                },
            },
        });
    }

    /// Drivers `t` — manual tick (fires due occurrences).
    fn drivers_tick_now(&mut self) {
        if !self.gate("tick") {
            return;
        }
        let socket = self
            .target
            .socket_path
            .clone()
            .unwrap_or_else(|| "ambient".to_string());
        self.open_confirm(ConfirmModal {
            title: "Run tick now?".to_string(),
            target_lines: vec![
                format!("session socket: {socket}"),
                "all enabled tasks with due occurrences".to_string(),
            ],
            consequence:
                "fires every due scheduled/event occurrence NOW — delivers prompts to destination agents; owed missed occurrences are materialized per misfire policy"
                    .to_string(),
            danger: false,
            confirm_label: "Tick".to_string(),
            cancel_label: None,
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec!["tick".to_string()],
                label: "tick".to_string(),
                done: TaskDone::DriversOp {
                    kind: DriversOpKind::Tick,
                    store_schedule: false,
                    reload: true,
                },
            },
        });
    }

    /// Drivers `w` — start the detached watch driver.
    fn drivers_watch_start(&mut self) {
        if !self.gate("watch") {
            return;
        }
        let socket = self
            .target
            .socket_path
            .clone()
            .unwrap_or_else(|| "ambient".to_string());
        self.open_confirm(ConfirmModal {
            title: "Start watch driver?".to_string(),
            target_lines: vec![
                format!("detached process: automations watch --socket {socket}"),
                "this host, this session".to_string(),
            ],
            consequence:
                "spawns a detached foreground-equivalent tick loop (default 60s cap) that keeps firing tasks until stopped; it survives this pane closing — stop it via its pid/SIGTERM"
                    .to_string(),
            danger: false,
            confirm_label: "Start watch".to_string(),
            cancel_label: None,
            focus_confirm: true,
            action: ConfirmAction::StartWatch,
        });
    }

    /// Spawn the detached `watch` process (TS startWatchDetached).
    fn start_watch_detached(&mut self) {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "automations".to_string());
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("watch");
        if let Some(s) = &self.target.socket_path {
            cmd.arg("--socket").arg(s);
        }
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id() as i64;
                drop(child);
                self.set_status_left(&format!(
                    "watch started — pid {pid} (driver record on next refresh)"
                ));
                self.reload_root_list();
            }
            Err(e) => {
                self.set_status_left(&format!("watch start failed: {e}"));
            }
        }
    }

    // --- rendering ------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        // Transient status only — empty keeps a single persistent
        // footer (the console status band / canvas footer).
        let status = format!(
            "{}{}",
            if self.status_left.is_empty() {
                String::new()
            } else {
                format!("{}  ", self.status_left)
            },
            self.status_right,
        );
        let has_status = !status.is_empty();
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(if has_status { 1 } else { 0 }),
        ])
        .split(area);
        // The task-list console renders only while it is the top
        // screen; pushed screens replace it as chromeless canvas
        // surfaces (tui-visual-v1 §5). Skipping the console render also
        // keeps its hit regions from leaking clicks through the
        // covering surface.
        if matches!(self.top(), Screen::TaskList(_)) {
            self.render_console(frame, chunks[0]);
        } else {
            frame.render_widget(Clear, chunks[0]);
            self.render_screen(frame, chunks[0]);
        }
        if has_status {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    clip(&status, chunks[1].width as usize),
                    self.theme.muted,
                ))),
                chunks[1],
            );
        }
        if self.modal.is_some() {
            self.render_modal(frame, chunks[0]);
        }
    }

    /// v2 console (`tui-visual-v2` §3.6): context strip with surface
    /// actions, scope strip with the selected-task summary, `ListRow`
    /// task rows, and a status strip carrying key hints + scroll
    /// position. The wireframe's bottom action bar folds into the
    /// context strip per the four-band grammar (§2.1).
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let width = bands.context.width;
        let reconcile_ok = mutation_allowed(self.capability.as_ref(), "reconcile").allowed;
        let Some(Screen::TaskList(s)) = self.stack.first_mut() else {
            return;
        };
        if s.phase != Phase::Ready {
            let lines = loading_error_lines(
                s.phase,
                "loading automation tasks…",
                "failed to load tasks",
                &s.error_text,
                area.width as usize,
                area.height as usize,
                "R — retry · n new · d drivers",
                &theme,
            );
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }

        // --- context strip: identity · count + surface actions --------
        let target_label = format_target_label(&self.target);
        let task_count = s.tasks.len();
        let has_selection = s.list.selected().is_some();
        let left = vec![Span::styled(
            format!(
                " automations — {} · {} task{} ",
                sanitize_display(&target_label),
                task_count,
                if task_count == 1 { "" } else { "s" },
            ),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        let actions = vec![
            RowAction::secondary("actions", has_selection),
            RowAction::secondary("drivers", true),
            RowAction::primary("new", true),
            RowAction::secondary("reconcile", reconcile_ok),
            RowAction::secondary("refresh", true),
        ];
        let ctx_hits = [
            HIT_ACTIONS,
            HIT_DRIVERS,
            HIT_NEW,
            HIT_RECONCILE,
            HIT_REFRESH,
        ];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits.iter()) {
            self.hits.push(
                *id,
                Rect::new(bands.context.x + x, bands.context.y, *w, 1),
            );
        }

        // --- scope strip: `/` filter state, else selected-task summary -
        let scope_line = if s.list.filter_line_visible() {
            let q = s.list.filter_query();
            let draft = if s.list.filter_active {
                format!("/ {}▏", sanitize_display(&q))
            } else {
                format!(" filter: {}", sanitize_display(&q))
            };
            Line::from(Span::styled(draft, theme.primary))
        } else {
            // §3.6.1: no selected-task echo — the scope band carries
            // transient status; task facts live on the row and in the
            // detail canvas.
            let status = format!(
                "{}{}",
                if self.status_left.is_empty() {
                    String::new()
                } else {
                    format!("{}  ", self.status_left)
                },
                self.status_right
            );
            let status = sanitize_display(&status);
            Line::from(Span::styled(
                clip(&status, width as usize),
                theme.muted,
            ))
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: task rows --------------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        // §3.6.1 groups: scheduled (0) → event (1) → disabled (2);
        // header carries the group label + member count.
        let group_of = |item: &SelectItem<Value>| -> u8 { task_group_rank(&item.value) };
        let group_header = |rank: u8, count: usize, w: u16, t: &Theme| -> Line<'static> {
            let (label, style) = match rank {
                0 => ("scheduled", t.muted),
                1 => ("event", t.muted),
                _ => ("disabled", t.disabled),
            };
            console_group_header(label, count, style, None, w, t).0
        };
        let (lines, item_hits, scroll_pos) = {
            let (ls, hits, _top) = s.list.render_rows(
                body.width,
                body_h,
                &theme,
                task_list_row,
                Some((&group_of, &group_header)),
            );
            (
                ls,
                hits,
                (
                    s.list.filtered_position(),
                    s.list.filtered_len(),
                    s.list.scroll_top(),
                ),
            )
        };
        frame.render_widget(Paragraph::new(lines), body);
        for (pos, ly) in item_hits {
            self.hits.push(
                HIT_ITEM_BASE + pos as u32,
                Rect::new(body.x, body.y + ly as u16, body.width, 1),
            );
        }

        // --- status strip: hints + scroll position ----------------------
        let hint_src = "enter detail · a actions · n new · H runs · d drivers · c reconcile · r reload · j/k move · / filter · ? help · q quit";
        let pos = if scroll_pos.1 > body_h {
            format!(" {}/{} ", scroll_pos.0 + 1, scroll_pos.1)
        } else {
            String::new()
        };
        let hint_budget = (bands.status.width as usize).saturating_sub(pos.len() + 1);
        let fitted = fit_console_hint_text(hint_src, hint_budget.max(10) as u16);
        let mut fspans = vec![Span::styled(format!(" {fitted}"), theme.muted)];
        if !pos.is_empty() {
            let used: usize = fspans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let gap = (bands.status.width as usize).saturating_sub(used + pos.len());
            fspans.push(Span::raw(" ".repeat(gap)));
            fspans.push(Span::styled(pos, theme.muted));
        }
        frame.render_widget(Paragraph::new(Line::from(fspans)), bands.status);
    }


    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let width = area.width as usize;
        let height = area.height as usize;
        let theme = self.theme.clone();
        let target_label = format_target_label(&self.target);
        match self.stack.last_mut().expect("stack never empty") {
            Screen::TaskList(s) => {
                if s.phase != Phase::Ready {
                    let lines = loading_error_lines(
                        s.phase,
                        "loading automation tasks…",
                        "failed to load tasks",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — close",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let header = format!("automations — {}", target_label);
                let body_h = height.saturating_sub(1).max(1);
                let body = s.list.render(width, body_h, &theme);
                let mut lines = vec![Line::from(Span::styled(
                    clip(&header, width),
                    theme.foreground.add_modifier(Modifier::BOLD),
                ))];
                lines.extend(body);
                lines.truncate(height);
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::TaskDetail(s) => {
                if s.phase != Phase::Ready {
                    let title = if s.phase == Phase::Missing {
                        format!("task not found: {}", s.task_id)
                    } else if s.phase == Phase::Loading {
                        format!("loading task {}…", s.task_id)
                    } else {
                        "failed to load task".to_string()
                    };
                    let hint = if s.phase == Phase::Missing {
                        "it may have been deleted — go back and refresh"
                    } else {
                        "R — retry · Esc — back"
                    };
                    let lines = loading_error_lines(
                        s.phase,
                        &format!("loading task {}…", s.task_id),
                        &title,
                        &s.error_text,
                        width,
                        height,
                        hint,
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let title = s
                    .task
                    .as_ref()
                    .map(|t| fmt_value(t.get("name")))
                    .filter(|n| !n.is_empty() && n != "unknown")
                    .unwrap_or_else(|| s.task_id.clone());
                let head_w = 6 + UnicodeWidthStr::width(title.as_str()) + 3;
                let header = Line::from(vec![
                    Span::styled(" task ".to_string(), theme.primary),
                    Span::styled(
                        sanitize_display(&title),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(" — ".to_string(), theme.muted),
                    Span::styled(
                        ellipsize(&sanitize_display(&s.task_id), width.saturating_sub(head_w)),
                        theme.muted,
                    ),
                ]);
                let body = s.body_lines();
                let lines = canvas_lines(
                    &theme,
                    header,
                    &body,
                    &mut s.scroll,
                    width,
                    height,
                    "j/k scroll · esc back",
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Runs(s) => {
                if s.phase != Phase::Ready {
                    let lines = loading_error_lines(
                        s.phase,
                        "loading runs…",
                        "failed to load runs",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — back",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let header = match &s.task_filter {
                    Some(t) => format!("runs — task {}", sanitize_display(t)),
                    None => "runs".to_string(),
                };
                let body_h = height.saturating_sub(1).max(1);
                let body = s.list.render(width, body_h, &theme);
                let mut lines = vec![Line::from(Span::styled(
                    clip(&header, width),
                    theme.foreground.add_modifier(Modifier::BOLD),
                ))];
                lines.extend(body);
                lines.truncate(height);
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                frame.render_widget(Paragraph::new(lines), area);
                // Clickable run rows (tui-surfaces/v2 §5): geometry
                // mirrors SelectList::render_impl — header row shifts
                // everything down one.
                let filter_visible = usize::from(s.list.filter_line_visible());
                let len = s.list.filtered_len();
                let chrome = filter_visible + usize::from(len > 0);
                let visible = (body_h as u16).saturating_sub(chrome as u16 + 1).max(1) as usize;
                let top = s.list.scroll_top();
                for i in 0..visible.min(len.saturating_sub(top)) {
                    let pos = top + i;
                    let ry = area.y + 1 + filter_visible as u16 + i as u16;
                    self.hits.push(
                        HIT_RUNS_ITEM_BASE + pos as u32,
                        Rect::new(area.x, ry, area.width, 1),
                    );
                }
            }
            Screen::Drivers(s) => {
                if s.phase != Phase::Ready {
                    let lines = loading_error_lines(
                        s.phase,
                        "loading driver state…",
                        "failed to load driver state",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — back",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let header = Line::from(vec![
                    Span::styled(" drivers ".to_string(), theme.primary),
                    Span::styled(
                        format!("— {}", sanitize_display(&target_label)),
                        theme.muted,
                    ),
                ]);
                let body = s.body_lines();
                let lines = canvas_lines(
                    &theme,
                    header,
                    &body,
                    &mut s.scroll,
                    width,
                    height,
                    "j/k scroll · esc back",
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Scroll(s) => {
                let header = Line::from(vec![
                    Span::styled(" ".to_string(), theme.muted),
                    Span::styled(
                        sanitize_display(&s.title),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    ),
                ]);
                let lines = canvas_lines(
                    &theme,
                    header,
                    &s.lines,
                    &mut s.scroll,
                    width,
                    height,
                    "j/k scroll · esc back",
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
        }
    }

    fn render_modal(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let Some(modal) = self.modal.take() else {
            return;
        };
        match modal {
            Modal::Prompt {
                kind,
                draft,
                placeholder,
                label,
            } => {
                let theme = self.theme.clone();
                let mut spans = vec![
                    Span::styled("  > ".to_string(), theme.muted),
                    Span::styled(sanitize_display(&draft), theme.foreground),
                    Span::styled("▏".to_string(), theme.primary),
                ];
                if draft.is_empty() && !placeholder.is_empty() {
                    spans = vec![
                        Span::styled("  > ".to_string(), theme.muted),
                        Span::styled(
                            format!("{}▏", sanitize_display(&placeholder)),
                            theme.muted,
                        ),
                    ];
                }
                let mut lines = vec![Line::from(spans)];
                if !placeholder.is_empty() && !draft.is_empty() {
                    lines.push(Line::from(Span::styled(
                        format!("hint: {}", sanitize_display(&placeholder)),
                        theme.muted,
                    )));
                }
                render_dialog(
                    &theme,
                    frame,
                    area,
                    shell::DialogWidth::Medium,
                    &label,
                    &lines,
                    &[("esc", "cancel")],
                    &[("enter", "submit")],
                );
                self.modal = Some(Modal::Prompt {
                    kind,
                    draft,
                    placeholder,
                    label,
                });
            }
            Modal::Select(sel) => {
                self.render_select_modal(frame, area, sel);
            }
            Modal::Confirm(c) => {
                self.render_confirm_modal(frame, area, *c);
            }
        }
    }

    fn render_select_modal(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        mut sel: SelectModal,
    ) {
        let theme = self.theme.clone();
        // Dialog width is clamped by dialog_rect; compute the same
        // effective inner width up front so the list fills it.
        let dialog_w = shell::DialogWidth::Large
            .cols()
            .min(area.width.saturating_sub(2))
            .max(1);
        let inner_w = dialog_w.saturating_sub(2);
        // Size the list to its content (filter line + rows + the
        // reserved position-indicator row), capped so long lists
        // scroll inside the dialog.
        let want = sel.list.filtered_len() + usize::from(sel.list.filter_line_visible()) + 2;
        let list_h = want.clamp(6, 18).min(area.height.saturating_sub(8) as usize);
        // `render` (not list-only) keeps the detail column at >=60 cols
        // — action rows carry their consequence text there.
        let body = sel.list.render(inner_w as usize, list_h, &theme);
        let dialog = render_dialog(
            &theme,
            frame,
            area,
            shell::DialogWidth::Large,
            &sel.title,
            &body,
            &[("j/k", "move"), ("enter", "select")],
            &[("esc", "cancel")],
        );
        // Clickable rows: item k sits at header(1) + blank(1) +
        // filter_line + k inside the dialog's inner rect.
        // Geometry mirrors SelectList::render_impl.
        let inner = dialog_inner(dialog);
        let filter_visible = usize::from(sel.list.filter_line_visible());
        let len = sel.list.filtered_len();
        let chrome = filter_visible + usize::from(len > 0);
        let visible = list_h.saturating_sub(chrome + 1).max(1);
        let top = sel.list.scroll_top();
        for i in 0..visible.min(len.saturating_sub(top)) {
            let pos = top + i;
            let ry = inner.y + 2 + filter_visible as u16 + i as u16;
            if ry < inner.y + inner.height {
                self.hits.push(
                    HIT_MODAL_ITEM_BASE + pos as u32,
                    Rect::new(inner.x, ry, inner.width, 1),
                );
            }
        }
        self.modal = Some(Modal::Select(sel));
    }

    fn render_confirm_modal(&mut self, frame: &mut ratatui::Frame, area: Rect, c: ConfirmModal) {
        let theme = self.theme.clone();
        let mut lines: Vec<Line<'static>> = Vec::new();
        lines.push(Line::from(Span::styled(
            sanitize_display(&c.title),
            (if c.danger { theme.error } else { theme.foreground })
                .add_modifier(Modifier::BOLD),
        )));
        for t in &c.target_lines {
            for wrapped in wrap_text(&sanitize_display(t), 72) {
                lines.push(Line::from(Span::styled(wrapped, theme.foreground)));
            }
        }
        lines.push(Line::from(""));
        for cl in c.consequence.lines() {
            for wrapped in wrap_text(&sanitize_display(cl), 72) {
                lines.push(Line::from(Span::styled(wrapped, theme.muted)));
            }
        }
        lines.push(Line::from(""));
        let dialog = render_dialog(
            &theme,
            frame,
            area,
            shell::DialogWidth::Medium,
            "confirm",
            &lines,
            &[],
            &[],
        );
        // Footer buttons are real `button()` spans so hit regions match
        // the rendered cells: cancel left, confirm right.
        let inner = dialog_inner(dialog);
        let inner_w = inner.width as usize;
        let no_label = c.cancel_label.clone().unwrap_or_else(|| "cancel".to_string());
        let (no_spans, no_w) = button(
            &no_label,
            ButtonKind::Secondary,
            true,
            !c.focus_confirm,
            &theme,
        );
        let (yes_spans, yes_w) = button(
            &c.confirm_label,
            ButtonKind::Primary,
            true,
            c.focus_confirm,
            &theme,
        );
        let mut footer: Vec<Span> = no_spans;
        footer.push(Span::styled(" n esc ".to_string(), theme.muted));
        let left_w = no_w as usize + 6;
        let danger_w = if c.danger { 2usize } else { 0 };
        let right_w = danger_w + yes_w as usize + 2;
        let gap = inner_w.saturating_sub(left_w + right_w);
        footer.push(Span::raw(" ".repeat(gap)));
        if c.danger {
            footer.push(Span::styled("⚠ ".to_string(), theme.error));
        }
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
        self.modal = Some(Modal::Confirm(Box::new(c)));
    }

    // --- mouse + console dispatch (tui-surfaces/v2 §5) -------------------------

    /// Mouse handling: wheel scrolls the top overlay (or the console
    /// list when it is on top); click dispatches the topmost hit
    /// region recorded during the last frame. Modal regions sit above
    /// everything, so clicks while a modal is open only reach modal
    /// hit ids — the console beneath is click-through-safe.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if self.modal.is_some() {
                    return;
                }
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match self.stack.last_mut().expect("stack never empty") {
                    Screen::TaskDetail(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::Drivers(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::Scroll(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::Runs(s) => s.list.nudge_clamped(delta),
                    Screen::TaskList(s) => s.list.nudge_clamped(delta),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                if self.modal.is_some() {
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
            HIT_REFRESH => self.apply_key_act(KeyAct::ReloadTop),
            HIT_RECONCILE => self.apply_key_act(KeyAct::ReconcileAll),
            HIT_NEW => self.apply_key_act(KeyAct::Create),
            HIT_DRIVERS => self.apply_key_act(KeyAct::PushDrivers),
            HIT_ACTIONS => self.open_actions_menu(),
            _ if (HIT_ITEM_BASE..HIT_RUNS_ITEM_BASE).contains(&id) => {
                if let Some(Screen::TaskList(s)) = self.stack.first_mut() {
                    s.list.set_cursor_filtered((id - HIT_ITEM_BASE) as usize);
                }
            }
            _ if (HIT_RUNS_ITEM_BASE..HIT_MODAL_YES).contains(&id) => {
                if let Some(Screen::Runs(s)) = self.stack.last_mut() {
                    s.list
                        .set_cursor_filtered((id - HIT_RUNS_ITEM_BASE) as usize);
                }
            }
            _ => {}
        }
    }

    /// Dispatch a modal hit id: confirm buttons and select rows.
    fn dispatch_modal_hit(&mut self, id: u32) {
        match self.modal.take() {
            Some(Modal::Confirm(c)) => {
                if id == HIT_MODAL_YES {
                    let action = c.action;
                    self.confirm_accepted(action);
                }
                // HIT_MODAL_NO / outside click: modal dropped = cancel.
            }
            Some(Modal::Select(sel)) => {
                if id >= HIT_MODAL_ITEM_BASE {
                    let k = (id - HIT_MODAL_ITEM_BASE) as usize;
                    let mut sel = sel;
                    sel.list.set_cursor_filtered(sel.list.scroll_top() + k);
                    self.resolve_select(sel);
                } else {
                    self.modal = Some(Modal::Select(sel));
                }
            }
            Some(m) => {
                self.modal = Some(m);
            }
            None => {}
        }
    }

    /// Route a select-modal pick (Enter or click) by its `route`.
    /// Shared by the keyboard path and mouse dispatch.
    fn resolve_select(&mut self, sel: SelectModal) {
        let picked = sel
            .list
            .selected()
            .filter(|i| !i.disabled)
            .map(|i| i.value.clone());
        let Some(value) = picked else {
            self.modal = Some(Modal::Select(sel));
            return;
        };
        match sel.route {
            SelectRoute::Wizard => {
                if self.wizard.is_some() {
                    self.modal = None;
                    self.wiz_select(value);
                    self.wiz_open_modal_or_clear();
                } else {
                    self.modal = Some(Modal::Select(sel));
                }
            }
            SelectRoute::TaskActions(task_id) => {
                self.modal = None;
                self.task_action(&task_id, &value);
            }
        }
    }

    // --- key handling ----------------------------------------------------------------

    fn handle_key(&mut self, ev: &KeyEvent) {
        if ev.kind != KeyEventKind::Press {
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(ev);
            return;
        }
        if self.task.is_some() {
            // Esc cancels the running op cooperatively.
            if matches!(ev.code, KeyCode::Esc) {
                self.cancel_task();
            }
            return;
        }
        self.handle_screen_key(ev);
    }

    fn handle_screen_key(&mut self, ev: &KeyEvent) {
        let Some(mut screen) = self.stack.pop() else {
            return;
        };
        let act = screen_key_action(&mut screen, ev);
        self.stack.push(screen);
        self.apply_key_act(act);
    }

    /// Apply a `KeyAct` produced against the (already restored) top screen.
    fn apply_key_act(&mut self, act: KeyAct) {
        match act {
            KeyAct::None => {}
            KeyAct::Quit => self.quit = true,
            KeyAct::Pop => self.pop(),
            KeyAct::Create => self.create_flow(),
            KeyAct::Edit => self.edit_menu(),
            KeyAct::Toggle => self.toggle_enabled(),
            KeyAct::RunNow => self.run_now(),
            KeyAct::Reconcile => self.reconcile(),
            KeyAct::ReconcileAll => self.reconcile_all(),
            KeyAct::OpenActions => self.open_actions_menu(),
            KeyAct::Delete => self.delete_task(),
            KeyAct::OpenTask(id) => {
                self.push(Screen::TaskDetail(Box::new(TaskDetailScreen::new(&id))));
                self.start_detail_load(id);
            }
            KeyAct::PushRuns(filter) => {
                self.push(Screen::Runs(RunsScreen::new(filter.clone())));
                let mut args = vec!["runs".to_string(), "--limit".to_string(), "200".to_string()];
                if let Some(t) = &filter {
                    args.push("--task".to_string());
                    args.push(t.clone());
                }
                self.start_task(TaskKind::RunsLoad, "runs", args, TaskDone::ScreenLoad);
            }
            KeyAct::PushDrivers => {
                self.push(Screen::Drivers(DriversScreen::new()));
                self.start_task(
                    TaskKind::DriversLoad,
                    "drivers",
                    vec!["list".to_string()],
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::ReloadTop => {
                let idx = self.stack.len() - 1;
                self.reload_screen_at(idx);
            }
            KeyAct::PushRunDetail(run) => {
                let title = format!(
                    "run {}",
                    run.get("run_id")
                        .map(|v| fmt_value(Some(v)))
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(derived)".to_string())
                );
                self.push(Screen::Scroll(ScrollScreen {
                    title,
                    lines: run_detail_lines(&run),
                    scroll: 0,
                }));
            }
            KeyAct::DriversScheduleStatus => self.drivers_schedule_status(),
            KeyAct::DriversInstall => self.drivers_schedule_install(),
            KeyAct::DriversUninstall => self.drivers_schedule_uninstall(),
            KeyAct::DriversTick => self.drivers_tick_now(),
            KeyAct::DriversWatch => self.drivers_watch_start(),
        }
    }

    fn handle_modal_key(&mut self, ev: &KeyEvent) {
        match self.modal.take() {
            Some(Modal::Prompt {
                kind: _,
                mut draft,
                placeholder,
                label,
            }) => {
                match ev.code {
                    KeyCode::Char(c)
                        if !ev
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
                    {
                        draft.push(c);
                    }
                    KeyCode::Backspace => {
                        draft.pop();
                    }
                    KeyCode::Enter => {
                        // Wizard prompts only (PromptKind::Wizard).
                        if self.wizard.is_some() {
                            self.wiz_prompt(draft);
                            self.wiz_open_modal_or_clear();
                        }
                        return;
                    }
                    KeyCode::Esc => {
                        // Cancelled — drop modal AND the wizard.
                        self.wiz_cancel();
                        return;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Prompt {
                    kind: PromptKind::Wizard,
                    draft,
                    placeholder,
                    label,
                });
            }
            Some(Modal::Select(mut sel)) => {
                match sel.list.handle_key(ev) {
                    ListKeyResult::Consumed | ListKeyResult::Ignored => {
                        self.modal = Some(Modal::Select(sel));
                    }
                    ListKeyResult::OpenDetail => {
                        self.resolve_select(sel);
                    }
                    ListKeyResult::Cancel => {
                        // Esc/q — for wizard selects this cancels the
                        // form; a plain actions menu just closes.
                        if self.wizard.is_some() {
                            self.wiz_cancel();
                        }
                    }
                }
            }
            Some(Modal::Confirm(mut c)) => {
                let plain = !ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match ev.code {
                    KeyCode::Enter if c.focus_confirm => {
                        let action = std::mem::replace(
                            &mut c.action,
                            ConfirmAction::Run {
                                args: vec![],
                                label: String::new(),
                                done: TaskDone::ScreenLoad,
                            },
                        );
                        self.confirm_accepted(action);
                        return;
                    }
                    KeyCode::Char(ch) if plain => match ch {
                        'y' | 'Y' if !c.focus_confirm => {
                            let action = std::mem::replace(
                                &mut c.action,
                                ConfirmAction::Run {
                                    args: vec![],
                                    label: String::new(),
                                    done: TaskDone::ScreenLoad,
                                },
                            );
                            self.confirm_accepted(action);
                            return;
                        }
                        'n' | 'N' | 'q' => {
                            return;
                        }
                        _ => {}
                    },
                    KeyCode::Tab | KeyCode::BackTab => {
                        c.focus_confirm = !c.focus_confirm;
                    }
                    KeyCode::Esc => {
                        return;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Confirm(c));
            }
            None => {}
        }
    }

    /// After a wizard step resolved, open the next leaf modal — or
    /// clear the wizard when the flow completed/cancelled.
    fn wiz_open_modal_or_clear(&mut self) {
        if self.wizard.is_some() && self.modal.is_none() {
            self.wiz_open_modal();
        }
        if self.wizard.is_none() {
            self.modal = None;
        }
    }
}

/// What a guided-form step resolved to.
enum WizAct {
    /// Step advanced — open the next leaf modal.
    Next,
    /// Schedule sub-form produced a Schedule JSON value.
    SchedDone(Value),
    /// Destination sub-form produced a Destination JSON value.
    DestDone(Value),
    /// Create flow collected everything — run confirm + create.
    CreateReady,
    /// Edit flow produced a mutation spec + the view's opened
    /// `updated_at` baseline for the stale-generation re-read.
    EditSpec(MutSpec, Option<String>),
    /// Validation failed — status message + cancel the wizard.
    Fail(String),
    /// Silent abort (empty or unchanged input).
    Abort,
}

/// Route a wizard text-prompt submission. Mirrors the sequential
/// `ui.prompt` chains in `promptScheduleForm`/`promptDestinationForm`/
/// the create/edit flows of `tui-views.ts`.
fn wiz_prompt_step(wiz: &mut Wizard, raw: &str) -> WizAct {
    match wiz {
        Wizard::Create(c) => match c.step {
            CreateStep::Name => {
                let v = raw.trim().to_string();
                if v.is_empty() {
                    return WizAct::Fail("task name required — cancelled".to_string());
                }
                c.name = v;
                c.step = CreateStep::Prompt;
                WizAct::Next
            }
            CreateStep::Prompt => {
                if raw.trim().is_empty() {
                    return WizAct::Fail("prompt required — cancelled".to_string());
                }
                c.prompt = raw.to_string();
                c.step = CreateStep::Schedule;
                if c.sched.is_none() {
                    c.sched = Some(SchedWiz::new(None));
                }
                WizAct::Next
            }
            CreateStep::Schedule => match c.sched.as_mut() {
                Some(s) => sched_prompt_step(s, raw),
                None => WizAct::Next,
            },
            CreateStep::Dest => match c.dest.as_mut() {
                Some(d) => dest_prompt_step(d, raw),
                None => WizAct::Next,
            },
            CreateStep::Misfire => WizAct::Next,
        },
        Wizard::Edit(e) => match e.field {
            Some(EditField::Name) | Some(EditField::Prompt) => {
                let is_name = e.field == Some(EditField::Name);
                let value = raw.trim().to_string();
                let current = e
                    .task
                    .get(if is_name { "name" } else { "prompt" })
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_default();
                if value.is_empty() || value == current {
                    return WizAct::Abort;
                }
                let flag = if is_name { "--name" } else { "--prompt" };
                WizAct::EditSpec(
                    MutSpec {
                        gate_cmd: "update".to_string(),
                        label: format!("update {}", if is_name { "name" } else { "prompt" }),
                        args: vec![
                            "update".to_string(),
                            e.task_id.clone(),
                            flag.to_string(),
                            value,
                        ],
                        confirm: None,
                        after: MutAfter::Mutate {
                            task_id: e.task_id.clone(),
                        },
                    },
                    e.opened_updated_at.clone(),
                )
            }
            Some(EditField::Schedule) => match e.sched.as_mut() {
                Some(s) => sched_prompt_step(s, raw),
                None => WizAct::Next,
            },
            Some(EditField::Destination) => match e.dest.as_mut() {
                Some(d) => dest_prompt_step(d, raw),
                None => WizAct::Next,
            },
            _ => WizAct::Next,
        },
    }
}

/// Route a wizard select submission.
fn wiz_select_step(wiz: &mut Wizard, value: &str, pinned_ws: Option<&str>) -> WizAct {
    match wiz {
        Wizard::Create(c) => match c.step {
            CreateStep::Misfire => {
                c.misfire = Some(value.to_string());
                WizAct::CreateReady
            }
            CreateStep::Schedule => match c.sched.as_mut() {
                Some(s) => sched_select_step(s, value),
                None => WizAct::Next,
            },
            CreateStep::Dest => match c.dest.as_mut() {
                Some(d) => dest_select_step(d, value, pinned_ws),
                None => WizAct::Next,
            },
            _ => WizAct::Next,
        },
        Wizard::Edit(e) => match e.field {
            None => {
                e.field = match value {
                    "name" => Some(EditField::Name),
                    "prompt" => Some(EditField::Prompt),
                    "schedule" => Some(EditField::Schedule),
                    "destination" => Some(EditField::Destination),
                    "misfire" => Some(EditField::Misfire),
                    _ => None,
                };
                if e.field.is_none() {
                    return WizAct::Next;
                }
                match e.field {
                    Some(EditField::Schedule) if e.sched.is_none() => {
                        e.sched = Some(SchedWiz::new(e.task.get("schedule")));
                    }
                    Some(EditField::Destination) if e.dest.is_none() => {
                        e.dest = Some(DestWiz::new(e.task.get("destination")));
                    }
                    _ => {}
                }
                WizAct::Next
            }
            Some(EditField::Misfire) => {
                let current = e
                    .task
                    .get("misfire")
                    .and_then(Value::as_str)
                    .unwrap_or("skip");
                if value == current {
                    return WizAct::Abort;
                }
                let name = e
                    .task
                    .get("name")
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_default();
                WizAct::EditSpec(
                    MutSpec {
                        gate_cmd: "update".to_string(),
                        label: "update misfire".to_string(),
                        args: vec![
                            "update".to_string(),
                            e.task_id.clone(),
                            "--misfire".to_string(),
                            value.to_string(),
                        ],
                        confirm: Some(ConfirmData {
                            title: "Change misfire policy?".to_string(),
                            target_lines: vec![
                                format!("task: {} ({})", e.task_id, name),
                                format!("misfire: {value}"),
                            ],
                            consequence: "changes how owed occurrences are handled after downtime"
                                .to_string(),
                            confirm_label: "Apply".to_string(),
                            danger: false,
                        }),
                        after: MutAfter::Mutate {
                            task_id: e.task_id.clone(),
                        },
                    },
                    e.opened_updated_at.clone(),
                )
            }
            Some(EditField::Schedule) => match e.sched.as_mut() {
                Some(s) => sched_select_step(s, value),
                None => WizAct::Next,
            },
            Some(EditField::Destination) => match e.dest.as_mut() {
                Some(d) => dest_select_step(d, value, pinned_ws),
                None => WizAct::Next,
            },
            _ => WizAct::Next,
        },
    }
}

/// Schedule sub-form text step (promptScheduleForm port).
fn sched_prompt_step(s: &mut SchedWiz, raw: &str) -> WizAct {
    match s.step {
        SchedStep::IntervalMin => {
            let Some(m) = parse_positive_int_input(raw) else {
                return WizAct::Fail(
                    "invalid interval — must be a positive integer of minutes".to_string(),
                );
            };
            if m * 60_000 < 60_000 {
                return WizAct::Fail(
                    "invalid interval — must be a positive integer of minutes".to_string(),
                );
            }
            s.interval_minutes = m;
            WizAct::SchedDone(s.build())
        }
        SchedStep::FixedTime => {
            let t = raw.trim().to_string();
            if !is_hhmm(&t) {
                return WizAct::Fail("invalid time_of_day — expected HH:MM".to_string());
            }
            s.time_of_day = t;
            s.step = SchedStep::FixedWeekdays;
            WizAct::Next
        }
        SchedStep::FixedWeekdays => {
            let text = raw.trim();
            if text.is_empty() {
                s.weekdays = None;
            } else {
                match parse_weekdays(text) {
                    Some(days) => s.weekdays = Some(days),
                    None => {
                        return WizAct::Fail(
                            "invalid weekdays — integers 0..6 comma-separated".to_string(),
                        );
                    }
                }
            }
            s.step = SchedStep::FixedTz;
            WizAct::Next
        }
        SchedStep::FixedTz => {
            let tz = raw.trim().to_string();
            s.time_zone = if tz.is_empty() { None } else { Some(tz) };
            WizAct::SchedDone(s.build())
        }
        SchedStep::OnceAt => {
            let run_at = raw.trim().to_string();
            if !is_valid_instant(&run_at) {
                return WizAct::Fail("invalid run_at — expected an ISO 8601 instant".to_string());
            }
            s.run_at = run_at;
            WizAct::SchedDone(s.build())
        }
        SchedStep::EventFilter => {
            let text = raw.trim();
            if text.is_empty() {
                s.event_filter = None;
            } else {
                match serde_json::from_str::<Value>(text) {
                    Ok(v) if v.is_object() => s.event_filter = Some(v),
                    Ok(_) => {
                        return WizAct::Fail("invalid filter — expected a JSON object".to_string());
                    }
                    Err(_) => {
                        return WizAct::Fail("invalid filter — not valid JSON".to_string());
                    }
                }
            }
            s.step = SchedStep::EventDebounce;
            WizAct::Next
        }
        SchedStep::EventDebounce | SchedStep::EventCooldown | SchedStep::EventMaxFires => {
            let label = match s.step {
                SchedStep::EventDebounce => "debounce_ms",
                SchedStep::EventCooldown => "cooldown_ms",
                _ => "max_fires",
            };
            let text = raw.trim();
            let parsed = if text.is_empty() {
                None
            } else {
                match parse_positive_int_input(text) {
                    Some(n) => Some(n),
                    None => {
                        return WizAct::Fail(format!("{label}: expected a positive integer"));
                    }
                }
            };
            match s.step {
                SchedStep::EventDebounce => {
                    s.debounce_ms = parsed;
                    s.step = SchedStep::EventCooldown;
                }
                SchedStep::EventCooldown => {
                    s.cooldown_ms = parsed;
                    s.step = SchedStep::EventMaxFires;
                }
                _ => {
                    s.max_fires = parsed;
                    return WizAct::SchedDone(s.build());
                }
            }
            WizAct::Next
        }
        _ => WizAct::Next,
    }
}

/// Schedule sub-form select step.
fn sched_select_step(s: &mut SchedWiz, value: &str) -> WizAct {
    match s.step {
        SchedStep::PickType => {
            s.schedule_type = value.to_string();
            s.step = match value {
                "interval" => SchedStep::IntervalMin,
                "fixed_time" => SchedStep::FixedTime,
                "once" => SchedStep::OnceAt,
                "event" => SchedStep::EventPick,
                _ => SchedStep::PickType,
            };
            // Seed accumulators from `cur` when the picked type matches
            // (TS reads `cur` per-branch of promptScheduleForm).
            if s.cur_type() == Some(value) {
                match value {
                    "interval" => {
                        if let Some(ms) = s
                            .cur
                            .as_ref()
                            .and_then(|c| c.get("every_ms"))
                            .and_then(Value::as_i64)
                        {
                            s.interval_minutes = ms / 60_000;
                        }
                    }
                    "fixed_time" => {
                        s.time_of_day = s.cur_field_str("time_of_day");
                        s.weekdays = s
                            .cur
                            .as_ref()
                            .and_then(|c| c.get("weekdays"))
                            .and_then(Value::as_array)
                            .map(|a| a.iter().filter_map(|d| d.as_i64()).collect());
                        s.time_zone = s
                            .cur
                            .as_ref()
                            .and_then(|c| c.get("time_zone"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                    }
                    "event" => {
                        s.event_on = s.cur_field_str("on");
                        s.event_filter = s
                            .cur
                            .as_ref()
                            .and_then(|c| c.get("filter"))
                            .filter(|f| f.is_object())
                            .cloned();
                        s.debounce_ms = s.cur_field_num("debounce_ms").parse::<i64>().ok();
                        s.cooldown_ms = s.cur_field_num("cooldown_ms").parse::<i64>().ok();
                        s.max_fires = s.cur_field_num("max_fires").parse::<i64>().ok();
                    }
                    _ => {}
                }
            }
            WizAct::Next
        }
        SchedStep::EventPick => {
            s.event_on = value.to_string();
            s.step = SchedStep::EventFilter;
            WizAct::Next
        }
        _ => WizAct::Next,
    }
}

/// Destination sub-form text step (promptDestinationForm port).
fn dest_prompt_step(d: &mut DestWiz, raw: &str) -> WizAct {
    match d.step {
        DestStep::PaneId => {
            let pane = raw.trim().to_string();
            if pane.is_empty() {
                return WizAct::Fail("pane destination requires a pane_id".to_string());
            }
            d.is_pane = true;
            d.pane_id = pane;
            WizAct::DestDone(d.build())
        }
        DestStep::WorkspaceId => {
            let id = raw.trim().to_string();
            if id.is_empty() {
                return WizAct::Fail("workspace destination requires a workspace_id".to_string());
            }
            d.surface = Some(json!({"workspace_id": id}));
            d.step = DestStep::Agent;
            WizAct::Next
        }
        DestStep::TabId => {
            let id = raw.trim().to_string();
            if id.is_empty() {
                return WizAct::Fail("tab destination requires a tab_id".to_string());
            }
            d.surface = Some(json!({"tab_id": id}));
            d.step = DestStep::Agent;
            WizAct::Next
        }
        DestStep::Agent => {
            let agent = raw.trim().to_string();
            if agent.is_empty() {
                return WizAct::Fail("launch destination requires an agent name".to_string());
            }
            d.agent = agent;
            d.step = DestStep::LaunchArgs;
            WizAct::Next
        }
        DestStep::LaunchArgs => {
            let text = raw.trim();
            d.launch_args = if text.is_empty() {
                Vec::new()
            } else {
                text.split(',')
                    .map(|a| a.trim().to_string())
                    .filter(|a| !a.is_empty())
                    .collect()
            };
            d.step = DestStep::Via;
            WizAct::Next
        }
        _ => WizAct::Next,
    }
}

/// Destination sub-form select step.
fn dest_select_step(d: &mut DestWiz, value: &str, pinned_ws: Option<&str>) -> WizAct {
    match d.step {
        DestStep::PickKind => {
            d.is_pane = value == "pane";
            d.step = if d.is_pane {
                DestStep::PaneId
            } else {
                DestStep::PickSurface
            };
            WizAct::Next
        }
        DestStep::PickSurface => {
            match value {
                "new_workspace" => {
                    d.surface = Some(json!({"new_workspace": true}));
                }
                "tab" => {
                    d.step = DestStep::TabId;
                    return WizAct::Next;
                }
                _ => {
                    // workspace — pinned ws wins, then the current
                    // destination's workspace_id (edit mode), else ask.
                    if let Some(w) = pinned_ws {
                        d.surface = Some(json!({"workspace_id": w}));
                    } else {
                        let cur_ws = d
                            .cur
                            .as_ref()
                            .and_then(|c| c.get("surface"))
                            .and_then(|s| s.get("workspace_id"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .filter(|s| !s.is_empty());
                        match cur_ws {
                            Some(id) => d.surface = Some(json!({"workspace_id": id})),
                            None => {
                                d.step = DestStep::WorkspaceId;
                                return WizAct::Next;
                            }
                        }
                    }
                }
            }
            d.step = DestStep::Agent;
            WizAct::Next
        }
        DestStep::Via => {
            d.via = Some(value.to_string());
            WizAct::DestDone(d.build())
        }
        _ => WizAct::Next,
    }
}

/// Build the `TaskDone` routing for a completed `MutAfter`.
fn done_for(after: &MutAfter, label: &str) -> TaskDone {
    match after {
        MutAfter::Mutate { task_id } => TaskDone::Mutate {
            label: label.to_string(),
            task_id: task_id.clone(),
        },
        MutAfter::Delete => TaskDone::DeleteDone {
            label: label.to_string(),
        },
    }
}

/// Mutation spec collected by a guided form before the
/// gate → confirm → revalidate → run pipeline.
struct MutSpec {
    gate_cmd: String,
    label: String,
    args: Vec<String>,
    confirm: Option<ConfirmData>,
    after: MutAfter,
}

#[derive(Clone)]
struct ConfirmData {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    confirm_label: String,
    danger: bool,
}

/// Build a wizard text-entry modal.
fn prompt_modal(label: &str, draft: &str) -> Modal {
    Modal::Prompt {
        kind: PromptKind::Wizard,
        draft: draft.to_string(),
        placeholder: String::new(),
        label: label.to_string(),
    }
}

/// Result of a key press against the top screen; applied by
/// `App::apply_key_act` once the screen is back on the stack.
enum KeyAct {
    None,
    Quit,
    Pop,
    Create,
    Edit,
    Toggle,
    RunNow,
    Reconcile,
    /// Global reconcile (no --task) — the GUI header button.
    ReconcileAll,
    /// Console `[ actions ]` menu for the selected task.
    OpenActions,
    Delete,
    OpenTask(String),
    PushRuns(Option<String>),
    PushDrivers,
    PushRunDetail(Value),
    /// Reload whichever screen is on top (r/R refresh keys).
    ReloadTop,
    DriversScheduleStatus,
    DriversInstall,
    DriversUninstall,
    DriversTick,
    DriversWatch,
}

fn plain_char(ev: &KeyEvent, ch: char) -> bool {
    ev.code == KeyCode::Char(ch)
        && !ev
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Shared scroll-key handler; returns true when consumed.
fn scroll_key(ev: &KeyEvent, scroll: &mut usize) -> bool {
    match ev.code {
        KeyCode::Up | KeyCode::Char('k') => {
            if ev.code == KeyCode::Char('k')
                && ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return false;
            }
            *scroll = scroll.saturating_sub(1);
            true
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if ev.code == KeyCode::Char('j')
                && ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            {
                return false;
            }
            *scroll += 1;
            true
        }
        KeyCode::PageUp => {
            *scroll = scroll.saturating_sub(10);
            true
        }
        KeyCode::PageDown | KeyCode::Char(' ') => {
            *scroll += 10;
            true
        }
        KeyCode::Home => {
            *scroll = 0;
            true
        }
        KeyCode::End => {
            *scroll = usize::MAX;
            true
        }
        _ => false,
    }
}

fn screen_key_action(s: &mut Screen, ev: &KeyEvent) -> KeyAct {
    match s {
        Screen::TaskList(l) => task_list_key_action(l, ev),
        Screen::TaskDetail(d) => task_detail_key_action(d, ev),
        Screen::Runs(r) => runs_key_action(r, ev),
        Screen::Drivers(d) => drivers_key_action(d, ev),
        Screen::Scroll(sc) => scroll_screen_key_action(sc, ev),
    }
}

fn task_list_key_action(s: &mut TaskListScreen, ev: &KeyEvent) -> KeyAct {
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) if !item.disabled => {
                    KeyAct::OpenTask(fmt_value(item.value.get("task_id")))
                }
                _ => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Quit,
    }
    if ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return KeyAct::None;
    }
    let KeyCode::Char(c) = ev.code else {
        return KeyAct::None;
    };
    match c {
        'n' => KeyAct::Create,
        'a' => KeyAct::OpenActions,
        'c' => KeyAct::ReconcileAll,
        'H' => KeyAct::PushRuns(None),
        'd' => KeyAct::PushDrivers,
        'r' | 'R' => KeyAct::ReloadTop,
        _ => KeyAct::None,
    }
}

// KeyAct::StartLoad variant added below via enum extension — see note.

fn task_detail_key_action(s: &mut TaskDetailScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        if ev.kind == KeyEventKind::Press {
            if plain_char(ev, 'r') || plain_char(ev, 'R') {
                return KeyAct::ReloadTop;
            }
            if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
                return KeyAct::Pop;
            }
        }
        return KeyAct::None;
    }
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind != KeyEventKind::Press {
        return KeyAct::None;
    }
    if plain_char(ev, 'e') {
        return KeyAct::Edit;
    }
    if plain_char(ev, 't') {
        return KeyAct::Toggle;
    }
    if plain_char(ev, 'x') {
        return KeyAct::RunNow;
    }
    if plain_char(ev, 'v') {
        return KeyAct::PushRuns(Some(s.task_id.clone()));
    }
    if plain_char(ev, 'c') {
        return KeyAct::Reconcile;
    }
    if plain_char(ev, 'D') {
        return KeyAct::Delete;
    }
    if plain_char(ev, 'R') {
        return KeyAct::ReloadTop;
    }
    if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
        return KeyAct::Pop;
    }
    KeyAct::None
}

fn runs_key_action(s: &mut RunsScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        if ev.kind == KeyEventKind::Press {
            if plain_char(ev, 'r') || plain_char(ev, 'R') {
                return KeyAct::ReloadTop;
            }
            if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
                return KeyAct::Pop;
            }
        }
        return KeyAct::None;
    }
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) if !item.disabled => KeyAct::PushRunDetail(item.value.clone()),
                _ => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Pop,
    }
    if ev.kind == KeyEventKind::Press && (plain_char(ev, 'r') || plain_char(ev, 'R')) {
        return KeyAct::ReloadTop;
    }
    KeyAct::None
}

fn drivers_key_action(s: &mut DriversScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        if ev.kind == KeyEventKind::Press {
            if plain_char(ev, 'r') || plain_char(ev, 'R') {
                return KeyAct::ReloadTop;
            }
            if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
                return KeyAct::Pop;
            }
        }
        return KeyAct::None;
    }
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind != KeyEventKind::Press {
        return KeyAct::None;
    }
    match ev.code {
        KeyCode::Char('s') if plain_char(ev, 's') => return KeyAct::DriversScheduleStatus,
        KeyCode::Char('i') if plain_char(ev, 'i') => return KeyAct::DriversInstall,
        KeyCode::Char('u') if plain_char(ev, 'u') => return KeyAct::DriversUninstall,
        KeyCode::Char('t') if plain_char(ev, 't') => return KeyAct::DriversTick,
        KeyCode::Char('w') if plain_char(ev, 'w') => return KeyAct::DriversWatch,
        KeyCode::Char('R') => return KeyAct::ReloadTop,
        KeyCode::Esc | KeyCode::Char('q') => return KeyAct::Pop,
        _ => {}
    }
    KeyAct::None
}

fn scroll_screen_key_action(s: &mut ScrollScreen, ev: &KeyEvent) -> KeyAct {
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind == KeyEventKind::Press && (ev.code == KeyCode::Esc || plain_char(ev, 'q')) {
        return KeyAct::Pop;
    }
    KeyAct::None
}

// --- misc helpers --------------------------------------------------------------------

fn wrap_all(lines: &[String], width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for l in lines {
        out.extend(wrap_text(l, width));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn loading_error_lines(
    phase: Phase,
    loading: &str,
    error_title: &str,
    error_text: &str,
    width: usize,
    height: usize,
    hint: &str,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    if phase == Phase::Loading {
        lines.push(Line::from(Span::styled(loading.to_string(), theme.muted)));
    } else if phase == Phase::Missing {
        lines.push(Line::from(Span::styled(
            error_title.to_string(),
            theme.error.add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(hint.to_string(), theme.muted)));
    } else {
        lines.push(Line::from(Span::styled(
            error_title.to_string(),
            theme.error.add_modifier(Modifier::BOLD),
        )));
        for l in error_text.lines() {
            lines.push(Line::from(Span::styled(
                clip(l, width),
                theme.error,
            )));
        }
        lines.push(Line::from(Span::styled(hint.to_string(), theme.muted)));
    }
    while lines.len() < height {
        lines.push(Line::from(""));
    }
    lines.truncate(height);
    lines
}

/// Chromeless scroll canvas (tui-visual-v1 §5 detail surfaces): a
/// themed header line, wrapped foreground body, and a muted footer
/// with `hint` left and `n/m` position right. Replaces the legacy
/// bordered "expanded" frame.
fn canvas_lines(
    theme: &Theme,
    header: Line<'static>,
    source: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    hint: &str,
) -> Vec<Line<'static>> {
    let body_h = height.saturating_sub(2).max(1);
    let wrapped = wrap_all(source, width.saturating_sub(1).max(1));
    let max_scroll = wrapped.len().saturating_sub(body_h);
    *scroll = (*scroll).min(max_scroll);
    let mut lines: Vec<Line> = Vec::new();
    lines.push(header);
    for l in wrapped.iter().skip(*scroll).take(body_h) {
        lines.push(Line::from(Span::styled(
            clip(l, width),
            theme.foreground,
        )));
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
    let hint = format!(" {} ", hint);
    let hint_w = UnicodeWidthStr::width(hint.as_str());
    let pos_w = UnicodeWidthStr::width(pos.as_str());
    let gap = width.saturating_sub(hint_w + pos_w + 1);
    lines.push(Line::from(vec![
        Span::styled(hint, theme.muted),
        Span::raw(" ".repeat(gap)),
        Span::styled(pos, theme.muted),
    ]));
    lines.truncate(height.max(1));
    lines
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

/// Inner content rect of a dialog returned by [`render_dialog`].
fn dialog_inner(area: Rect) -> Rect {
    Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}

fn host_platform_label() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => match other {
            "linux" => "linux",
            _ => "unsupported",
        },
    }
}

fn parse_positive_int_input(raw: &str) -> Option<i64> {
    let t = raw.trim();
    let n = t.parse::<f64>().ok()?;
    if n.is_finite() && n.fract() == 0.0 && n > 0.0 {
        Some(n as i64)
    } else {
        None
    }
}

fn parse_weekdays(raw: &str) -> Option<Vec<i64>> {
    let parts: Vec<&str> = raw
        .split(',')
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut days = Vec::new();
    for p in parts {
        let n = p.parse::<i64>().ok()?;
        if !(0..=6).contains(&n) {
            return None;
        }
        days.push(n);
    }
    Some(days)
}

fn is_hhmm(s: &str) -> bool {
    // TS: /^\d{1,2}:\d{2}$/
    let Some((h, m)) = s.split_once(':') else {
        return false;
    };
    !h.is_empty()
        && h.len() <= 2
        && h.chars().all(|c| c.is_ascii_digit())
        && m.len() == 2
        && m.chars().all(|c| c.is_ascii_digit())
}

/// JS `Date.parse` approximation for the `once` form: RFC3339 instants,
/// naive date-times and bare dates all parse.
fn is_valid_instant(s: &str) -> bool {
    if chrono::DateTime::parse_from_rfc3339(s).is_ok() {
        return true;
    }
    if chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S").is_ok()
        || chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").is_ok()
    {
        return true;
    }
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

impl SchedWiz {
    fn cur_field_num(&self, key: &str) -> String {
        self.cur
            .as_ref()
            .and_then(|c| c.get(key))
            .map(|v| fmt_value(Some(v)))
            .unwrap_or_default()
    }
}

impl TaskDetailScreen {
    fn body_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        if let Some(task) = &self.task {
            let enabled = task.get("enabled").and_then(Value::as_bool) == Some(true);
            let name = fmt_value(task.get("name"));
            lines.push(format!(
                "task {}{}",
                name,
                if enabled { "" } else { " (disabled)" }
            ));
            for l in task_header_lines(task) {
                lines.push(format!("  {l}"));
            }
            lines.push(format!(
                "  prompt: {}",
                task.get("prompt")
                    .map(|v| fmt_value(Some(v)))
                    .unwrap_or_default()
            ));
        }
        if !self.recent_runs.is_empty() {
            lines.push(
                "recent runs (newest first; (derived) = owed occurrence, not stored):".to_string(),
            );
            for run in self.recent_runs.iter().take(10) {
                let derived = run.get("derived").and_then(Value::as_bool) == Some(true);
                lines.push(format!(
                    "  {}{} — {} · {}",
                    fmt_value(run.get("status")),
                    if derived { " (derived)" } else { "" },
                    run.get("scheduled_for")
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_else(|| "manual".to_string()),
                    fmt_value(run.get("trigger"))
                ));
            }
        } else {
            lines.push("recent runs: (none)".to_string());
        }
        lines.push(String::new());
        lines.push(
            "e edit · t enable/disable · x run now (confirm) · v runs · c reconcile · D delete (confirm) · R refresh"
                .to_string(),
        );
        lines
    }
}

impl DriversScreen {
    fn body_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.lines.iter().map(|l| format!("  {l}")).collect();
        if let Some(status) = &self.last_schedule_status {
            lines.push(String::new());
            lines.push(
                "last `schedule status` (explicit probe — writes a driver record):".to_string(),
            );
            if let Some(sched) = as_record(status.get("schedule")) {
                lines.push(format!(
                    "  platform: {} · state: {}",
                    sched
                        .get("platform")
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_else(|| "?".to_string()),
                    sched
                        .get("state")
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_else(|| "?".to_string())
                ));
                lines.push(format!(
                    "  detail: {}",
                    sched
                        .get("detail")
                        .map(|v| fmt_value(Some(v)))
                        .unwrap_or_default()
                ));
            } else {
                lines.push(format!(
                    "  {}",
                    serde_json::to_string(status).unwrap_or_default()
                ));
            }
        }
        lines.push(String::new());
        lines.push(
            "s schedule status (mutation) · i install OS scheduler (confirm) · u uninstall (confirm) · t tick now (confirm) · w start watch (confirm) · R refresh"
                .to_string(),
        );
        lines
    }
}

// --- entry points -------------------------------------------------------------------

fn tui_main(_args: &[String]) -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    // Capability document for mutation gating (fail closed on error).
    let capability = match cli::run_args(&["capability".to_string()]) {
        Ok(out) => Some(capability_doc(&out)),
        Err(_) => None,
    };

    let mut app = App::new(target.clone(), capability);
    // Kick the initial list load.
    app.start_task(
        TaskKind::TaskListLoad,
        "list",
        vec!["list".to_string()],
        TaskDone::ScreenLoad,
    );

    let title = format!(
        "Automations v{PLUGIN_VERSION} — {}",
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("automations tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("automations tui: {e}");
            return 1;
        }
    };
    let _ = crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture);
    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|f| app.render(f, f.area()))?;
            app.poll_task();
            if app.quit {
                break;
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => app.handle_key(&key),
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableMouseCapture);
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    crossterm::terminal::disable_raw_mode().ok();
    let _ = writeln!(io::stdout(), "{title}");
    let _ = writeln!(io::stdout(), "automations tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("automations tui: {e}");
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
                "usage: automations tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)"
            );
            0
        }
        other => {
            eprintln!("unknown tui command: {other}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use hoxay_tui::testkit::{area_text, row_text};
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::Paragraph;
    use ratatui::Terminal;

    use super::*;

    fn task(name: &str, enabled: bool, schedule: Value) -> Value {
        json!({
            "task_id": format!("aut-{name}"),
            "name": name,
            "enabled": enabled,
            "schedule": schedule,
            "next_run_at": "2025-01-01T02:00:00Z",
            "last_run_at": "2024-12-31T02:00:00Z",
            "run_count": 3,
            "missed_total": 0,
            "driver": {"state": "ready", "detail": ""},
        })
    }

    fn render_lines(lines: &[Line], width: u16, height: u16) -> Vec<String> {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| {
                f.render_widget(
                    Paragraph::new(lines.to_vec()),
                    Rect::new(0, 0, width, height),
                )
            })
            .unwrap();
        area_text(terminal.backend().buffer(), Rect::new(0, 0, width, height))
    }

    #[test]
    fn schedule_summary_is_human_readable() {
        assert_eq!(
            schedule_summary(Some(&json!({"type":"interval","every_ms":3600000}))),
            "every 1h"
        );
        assert_eq!(
            schedule_summary(Some(&json!({"type":"interval","every_ms":900000}))),
            "every 15m"
        );
        assert_eq!(
            schedule_summary(Some(&json!({"type":"fixed_time","time_of_day":"02:00"}))),
            "every day 02:00"
        );
        assert_eq!(
            schedule_summary(Some(&json!({
                "type":"fixed_time","time_of_day":"09:30","weekdays":[1,2,3,4,5]
            }))),
            "weekdays 09:30"
        );
        assert!(!schedule_summary(Some(&json!({"type":"interval","every_ms":3600000})))
            .contains("ms"));
    }

    #[test]
    fn group_rank_orders_scheduled_event_disabled() {
        let scheduled = task("a", true, json!({"type":"interval","every_ms":60000}));
        let event = task("b", true, json!({"type":"event","on":"push"}));
        let disabled = task("c", false, json!({"type":"interval","every_ms":60000}));
        assert_eq!(task_group_rank(&scheduled), 0);
        assert_eq!(task_group_rank(&event), 1);
        assert_eq!(task_group_rank(&disabled), 2);
    }

    #[test]
    fn row_shows_name_schedule_relative_times() {
        let theme = Theme::for_terminal();
        let t = task(
            "nightly-sync",
            true,
            json!({"type":"interval","every_ms":3600000}),
        );
        let item = task_select_item(&t);
        let row = task_list_row(&item, false, &theme);
        let line = render_list_row(&row, 92, &theme).line;
        let backend = TestBackend::new(92, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(vec![line]), f.area()))
            .unwrap();
        let text = row_text(terminal.backend().buffer(), 0, 0, 92);
        assert!(text.contains("nightly-sync"), "name primary: {text}");
        assert!(text.contains("every 1h"), "human schedule: {text}");
        assert!(text.contains("last"), "last run label: {text}");
        assert!(!text.contains("aut-nightly-sync"), "no task id: {text}");
        assert!(!text.contains("2025-01-01"), "no raw timestamp: {text}");
    }

    #[test]
    fn groups_render_headers_at_all_widths() {
        let theme = Theme::for_terminal();
        let tasks = [
            task("sched", true, json!({"type":"interval","every_ms":60000})),
            task("evt", true, json!({"type":"event","on":"push"})),
            task("off", false, json!({"type":"interval","every_ms":60000})),
        ];
        let mut items: Vec<_> = tasks.iter().map(task_select_item).collect();
        items.sort_by_key(|it| task_group_rank(&it.value));
        let mut list = SelectList::new("none", true);
        list.set_items(items);
        let group_of = |item: &SelectItem<Value>| -> u8 { task_group_rank(&item.value) };
        let group_header = |rank: u8, count: usize, w: u16, t: &Theme| -> Line<'static> {
            let (label, style) = match rank {
                0 => ("scheduled", t.muted),
                1 => ("event", t.muted),
                _ => ("disabled", t.disabled),
            };
            console_group_header(label, count, style, None, w, t).0
        };
        for width in [40u16, 60, 92, 120] {
            let (lines, _hits, _top) = list.render_rows(
                width,
                8,
                &theme,
                task_list_row,
                Some((&group_of, &group_header)),
            );
            let text = render_lines(&lines, width, 8).join("\n");
            for needle in ["scheduled", "event", "disabled", "sched", "evt", "off"] {
                assert!(text.contains(needle), "w{width} missing {needle}: {text}");
            }
        }
    }
}
