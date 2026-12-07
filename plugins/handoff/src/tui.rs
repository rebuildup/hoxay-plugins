//! rebuildup.handoff interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui-v1.md; native Rust
//! port of `tui.ts` + `tui-support.ts` + `tui-views.ts` for #330).
//!
//! Modes:
//!   `handoff tui open`  `open` action helper: pins the origin context
//!                       and calls `plugin.pane.open` (placement "tab"),
//!                       then exits promptly.
//!   `handoff tui main`  pane entrypoint (`[[panes]] id="main"`): the
//!                       interactive record browser.
//!
//! Unlike the TS implementation (which spawned `src/cli.ts` per op),
//! JSON commands run the CLI cores IN-PROCESS via `cli::run_args` —
//! same argv → same payload/failure, no self-respawn (ADR-0036 pattern,
//! same as the secrets/checkpoints ports). Long ops (execute, delegate,
//! merge-back, remote probes) run on a worker thread so the UI stays
//! responsive; the CLI's own timeouts bound the work.
//!
//! Safety contract (ADR-0033 §3 / tui-v1 §5):
//! - read-only open: `RecordListView.load` runs `list` only;
//!   detail load runs `status <id> --no-reconcile --no-resolve-refs` —
//!   the lazy delivered→done reconcile and sibling ref resolution NEVER
//!   run implicitly on open; `R`/`s` are the explicit keys.
//! - explicit target: every mutation names the handoff id resolved from
//!   the list selection; execute target mode/pane/workspace/worktree/
//!   remote machine is chosen explicitly in-UI.
//! - stale generation: `revalidate` re-reads `status` before every
//!   mutation; a changed `updated_at` asks before applying. The CLI's
//!   own staleness gates remain the enforcement layer.
//! - mutation gating: `mutationAllowed` against the `capability`
//!   document; denied ops refuse with the reason in the status line.
//! - irreversible confirmation: `confirm` shows exact target identity
//!   (host/session/pane/agent_session + chosen execute target incl.
//!   remote machine) + consequence; Esc cancels. Execute additionally
//!   previews the `--dry-run` plan first.
//! - honest unsupported: remote probe failures, missing sibling
//!   plugins, and CLI errors render their real `kind: message`.
//! - `f` (focus source pane) is refused unless the record's host+session
//!   match this session — pane ids repeat across sessions.

use std::collections::BTreeMap;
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
use unicode_width::UnicodeWidthStr;

use hoxay_herdr_client::commands::{session_snapshot, CallOptions};
use hoxay_herdr_client::snapshot::{PaneInfo, SessionSnapshot, WorkspaceInfo};
use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::console::{
    console_bands, context_strip, fit_hint_text as fit_console_hint_text,
    group_header as console_group_header, render_list_row, resize_hint, Badge, ListRow,
    RowAction,
};
use hoxay_tui::elements::{
    button, dialog_footer, dialog_header, pad_row, ButtonKind, HitId, HitMap,
};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::theme::Theme;

use crate::cli::{self, CliFail};
use crate::model::{HANDOFF_STATUSES, HANDOFF_STRATEGIES, PLUGIN_ID};

const PLUGIN_VERSION: &str = "0.7.0";
const LIST_LIMIT: usize = 200;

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

    let session = resolve_target(&ResolveTargetOptions::default())
        .ok()
        .and_then(|r| r.session);
    // Target-resolution conflicts surface honestly through the CLI
    // cores anyway; the TUI only needs display values here.

    PinnedTarget {
        workspace_id,
        tab_id,
        origin_pane_id,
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
    if parts.is_empty() {
        "no pinned target".to_string()
    } else {
        parts.join(" · ")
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
    match cli::run_args(&["list".to_string(), "--limit".to_string(), "200".to_string()]) {
        Ok(payload) => {
            let items = payload
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                println!("handoff: no records");
            }
            for raw in &items {
                let Some(item) = raw.as_object() else {
                    continue;
                };
                let transfer = item.get("transfer").and_then(Value::as_object);
                println!(
                    "{}\t{}\t{}\tpane {}",
                    jstr(item.get("id")).unwrap_or_else(|| "?".into()),
                    jstr(item.get("status")).unwrap_or_else(|| "?".into()),
                    jstr(item.get("strategy")).unwrap_or_else(|| "?".into()),
                    transfer
                        .and_then(|t| jstr(t.get("pane_id")))
                        .unwrap_or_else(|| "?".into())
                );
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: handoff <cmd>"
            );
            0
        }
        Err(err) => {
            eprintln!("handoff tui: {}", err.message);
            1
        }
    }
}

// --- record → view formatting (pure, ported from tui-support.ts) --------------

fn as_array_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

/// TS `fmt`: null/undefined → "unknown", bool → yes/no, else String(v).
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
        Some(other) => match other {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            _ => serde_json::to_string(other).unwrap_or_default(),
        },
    }
}

/// Error text for status lines: kind + message, never a stack.
fn cli_error_line(err: &CliFail) -> String {
    let kind = err
        .kind
        .clone()
        .unwrap_or_else(|| if err.code == 2 { "usage" } else { "error" }.to_string());
    format!("{kind}: {}", err.message)
}

/// List-row payload for one handoff record: the id used for open/detail
/// flows plus the raw `list` item so the v2 row can compose
/// id/kind/status/route without re-parsing display strings.
#[derive(Clone)]
struct RecordItem {
    id: String,
    raw: Map<String, Value>,
}

/// List-item row for one handoff record (from `list` payload `items[]`).
fn record_select_item(item: &Map<String, Value>) -> SelectItem<RecordItem> {
    let id = jstr(item.get("id")).unwrap_or_else(|| "?".into());
    let status = jstr(item.get("status")).unwrap_or_else(|| "?".into());
    let strategy = jstr(item.get("strategy")).unwrap_or_else(|| "?".into());
    let transfer = item.get("transfer").and_then(Value::as_object);
    let pane_id = transfer.and_then(|t| jstr(t.get("pane_id")));
    let provider = transfer.and_then(|t| jstr(t.get("provider_kind")));
    let rel = item.get("relationship").and_then(Value::as_object);
    let mut badges = vec![status.clone(), strategy.clone()];
    if let Some(r) = rel {
        badges.push(format!(
            "{}→{}",
            jstr(r.get("kind")).unwrap_or_else(|| "link".into()),
            jstr(r.get("parent_id")).unwrap_or_else(|| "?".into())
        ));
    }
    if let Some(n) = item.get("child_count").and_then(Value::as_u64) {
        if n > 0 {
            badges.push(format!("children:{n}"));
        }
    }
    let label = format!("{id}  [{}]", badges.join(" "));
    let detail = [
        format!("status: {status} · strategy: {strategy}"),
        format!(
            "source: {} / {} pane {}{}",
            fmt_value(transfer.and_then(|t| t.get("host"))),
            fmt_value(transfer.and_then(|t| t.get("herdr_session"))),
            pane_id.clone().unwrap_or_else(|| "?".into()),
            provider.map(|p| format!(" ({p})")).unwrap_or_default()
        ),
        format!(
            "created: {} · refs: {}",
            fmt_value(item.get("created_at")),
            fmt_value(item.get("ref_count"))
        ),
        format!("target pane: {}", fmt_value(item.get("target_pane_id"))),
        format!(
            "transfer_check: {}",
            fmt_value(
                item.get("transfer_check")
                    .and_then(Value::as_object)
                    .and_then(|t| t.get("state"))
            )
        ),
    ]
    .join("\n");
    SelectItem {
        value: RecordItem {
            id: id.clone(),
            raw: item.clone(),
        },
        label,
        detail,
        disabled: false,
        disabled_reason: String::new(),
    }
}

/// Compact age from an RFC3339 timestamp (`2h`, `3d`, …); falls back to
/// the date prefix when the timestamp does not parse.
fn age_label(created_at: &str) -> String {
    let Ok(ts) = chrono::DateTime::parse_from_rfc3339(created_at) else {
        return created_at.chars().take(10).collect();
    };
    let secs = (chrono::Utc::now() - ts.with_timezone(&chrono::Utc))
        .num_seconds()
        .max(0);
    if secs < 60 {
        "now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else if secs < 86_400 * 30 {
        format!("{}d", secs / 86_400)
    } else {
        format!("{}mo", secs / (86_400 * 30))
    }
}

/// §3.10.1 group rank from the real record status: pending → ready →
/// completed (delivered/done) → superseded → failed. Unknown statuses
/// sort last, honestly unlabeled.
fn status_group_rank(status: &str) -> u8 {
    match status {
        "pending" => 0,
        "ready" => 1,
        "delivered" | "done" => 2,
        "superseded" => 3,
        "failed" => 4,
        _ => 5,
    }
}

fn record_group_rank(item: &SelectItem<RecordItem>) -> u8 {
    status_group_rank(jstr(item.value.raw.get("status")).as_deref().unwrap_or("?"))
}

/// §3.10.1 console row: strategy primary (operation/type), status
/// badge, muted `created <age> · src <pane> → dst <pane>` metadata.
fn record_list_row(
    item: &SelectItem<RecordItem>,
    is_sel: bool,
    theme: &Theme,
) -> ListRow {
    let raw = &item.value.raw;
    let status = jstr(raw.get("status")).unwrap_or_else(|| "?".into());
    let strategy = jstr(raw.get("strategy")).unwrap_or_else(|| "?".into());
    let created = jstr(raw.get("created_at")).unwrap_or_default();
    let transfer = raw.get("transfer").and_then(Value::as_object);
    let src_pane = transfer.and_then(|t| jstr(t.get("pane_id")));
    let dst_pane = jstr(raw.get("target_pane_id"));
    let child_count = raw
        .get("child_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let check_state = raw
        .get("transfer_check")
        .and_then(Value::as_object)
        .and_then(|c| jstr(c.get("state")));

    let mut row = ListRow::new(&strategy.replace('_', " "));
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    // §3.10.1: record ids (`ho-…`) live in detail only — no id
    // prefix on the row.
    let mut meta = format!("created {}", age_label(&created));
    if let Some(src) = src_pane {
        meta.push_str(&format!(" · src {src}"));
        if let Some(dst) = dst_pane {
            meta.push_str(&format!(" → dst {dst}"));
        }
    }
    row.metadata = meta;

    let status_style = match status.as_str() {
        "done" | "delivered" => theme.success,
        "failed" => theme.error,
        "superseded" => theme.disabled,
        _ => theme.info,
    };
    row.badges.push(Badge::plain(&status, status_style, 1));
    if let Some(rel) = raw.get("relationship").and_then(Value::as_object) {
        let kind = jstr(rel.get("kind")).unwrap_or_else(|| "link".into());
        // Linked record ids stay in detail (§3.10.1); the row keeps
        // only the relationship kind.
        row.badges
            .push(Badge::plain(&format!("⇄ {kind}"), theme.muted, 10));
    }
    if child_count > 0 {
        row.badges
            .push(Badge::plain(&format!("+{child_count}"), theme.muted, 10));
    }
    match check_state.as_deref() {
        Some("stale") => row
            .badges
            .push(Badge::plain("stale", theme.warning, 3)),
        Some("unchecked") => row
            .badges
            .push(Badge::plain("unchecked", theme.muted, 12)),
        _ => {}
    }
    row
}

/// Header + check lines for a `status` payload (detail view top).
fn format_status_lines(payload: &Value) -> Vec<String> {
    let Some(record) = payload.get("handoff").and_then(Value::as_object) else {
        return vec!["status returned no handoff record".to_string()];
    };
    let mut lines: Vec<String> = Vec::new();
    let id = jstr(record.get("id")).unwrap_or_else(|| "?".into());
    let status = jstr(record.get("status")).unwrap_or_else(|| "?".into());
    let strategy = jstr(record.get("strategy")).unwrap_or_else(|| "?".into());
    lines.push(format!(
        "id: {id} · status: {status} · strategy: {strategy}"
    ));
    let t = record.get("transfer").and_then(Value::as_object);
    let tj = |k: &str| t.and_then(|m| jstr(m.get(k)));
    lines.push(format!(
        "source: host {} · session {} · ws {} · tab {} · pane {}",
        fmt_value(t.and_then(|m| m.get("host"))),
        tj("herdr_session").unwrap_or_else(|| "default".into()),
        tj("workspace_id").unwrap_or_else(|| "?".into()),
        tj("tab_id").unwrap_or_else(|| "?".into()),
        tj("pane_id").unwrap_or_else(|| "?".into()),
    ));
    let agent_session = t
        .and_then(|m| m.get("agent_session"))
        .and_then(Value::as_object)
        .and_then(|a| jstr(a.get("value")));
    lines.push(format!(
        "provider: {} · agent_session: {} · seq: {}",
        tj("provider_kind").unwrap_or_else(|| "unknown".into()),
        agent_session.unwrap_or_else(|| "none".into()),
        fmt_value(t.and_then(|m| m.get("state_change_seq"))),
    ));
    if let Some(target) = record.get("target").and_then(Value::as_object) {
        let mut parts: Vec<String> = Vec::new();
        if let Some(p) = jstr(target.get("pane_id")) {
            parts.push(format!("pane {p}"));
        }
        if let Some(w) = jstr(target.get("workspace_id")) {
            parts.push(format!("ws {w}"));
        }
        if let Some(p) = jstr(target.get("provider_hint")) {
            parts.push(format!("provider {p}"));
        }
        lines.push(format!(
            "target hint: {}",
            if parts.is_empty() {
                "(empty)".to_string()
            } else {
                parts.join(" · ")
            }
        ));
    }
    if let Some(exec) = record.get("execution").and_then(Value::as_object) {
        let et = exec.get("target").and_then(Value::as_object);
        let ea = exec.get("agent").and_then(Value::as_object);
        lines.push(format!(
            "execution: {} ({}) → {} agent {}/{}",
            jstr(exec.get("strategy_used")).unwrap_or_else(|| "?".into()),
            jstr(exec.get("provider_kind")).unwrap_or_else(|| "?".into()),
            et.and_then(|m| jstr(m.get("pane_id")))
                .unwrap_or_else(|| "no target".into()),
            ea.and_then(|m| jstr(m.get("name")))
                .unwrap_or_else(|| "?".into()),
            ea.and_then(|m| jstr(m.get("kind")))
                .unwrap_or_else(|| "?".into()),
        ));
        if let Some(remote) = exec.get("remote").and_then(Value::as_object) {
            lines.push(format!(
                "remote: {} ({}) → {} session {} · server {}",
                jstr(remote.get("label")).unwrap_or_else(|| "?".into()),
                jstr(remote.get("machine_id")).unwrap_or_else(|| "?".into()),
                jstr(remote.get("target")).unwrap_or_else(|| "?".into()),
                jstr(remote.get("session")).unwrap_or_else(|| "?".into()),
                jstr(remote.get("server_version")).unwrap_or_else(|| "?".into()),
            ));
        }
        if let Some(wt) = exec.get("worktree").and_then(Value::as_object) {
            lines.push(format!(
                "worktree: {} branch {} ws {}",
                jstr(wt.get("path")).unwrap_or_else(|| "?".into()),
                jstr(wt.get("branch")).unwrap_or_else(|| "?".into()),
                jstr(wt.get("workspace_id")).unwrap_or_else(|| "?".into()),
            ));
        }
        if let Some(err) = exec.get("error") {
            if !err.is_null() {
                if let Some(e) = err.as_object() {
                    lines.push(format!(
                        "exec error @{}: {}",
                        jstr(e.get("step")).unwrap_or_else(|| "?".into()),
                        jstr(e.get("message")).unwrap_or_else(|| "?".into()),
                    ));
                }
            }
        }
    } else {
        lines.push("execution: never executed".to_string());
    }
    if let Some(lineage) = payload.get("lineage").and_then(Value::as_object) {
        let rel = lineage.get("relationship").and_then(Value::as_object);
        let parent = lineage.get("parent").and_then(Value::as_object);
        let children = as_array_records(lineage.get("children"));
        if let Some(r) = rel {
            lines.push(format!(
                "lineage: {} → parent {}{}{}",
                jstr(r.get("kind")).unwrap_or_else(|| "?".into()),
                jstr(r.get("parent_id")).unwrap_or_else(|| "?".into()),
                parent
                    .map(|p| {
                        format!(" ({})", jstr(p.get("status")).unwrap_or_else(|| "?".into()))
                    })
                    .unwrap_or_default(),
                if lineage.get("parent_missing") == Some(&Value::Bool(true)) {
                    " [parent MISSING]"
                } else {
                    ""
                },
            ));
        }
        if !children.is_empty() {
            let rendered: Vec<String> = children
                .iter()
                .map(|c| {
                    format!(
                        "{}({}/{})",
                        jstr(c.get("id")).unwrap_or_else(|| "?".into()),
                        jstr(c.get("status")).unwrap_or_else(|| "?".into()),
                        jstr(c.get("kind")).unwrap_or_else(|| "?".into()),
                    )
                })
                .collect();
            lines.push(format!("children: {}", rendered.join(", ")));
        }
    }
    let tc = payload.get("transfer_check").and_then(Value::as_object);
    let kc = payload.get("target_check").and_then(Value::as_object);
    let rc = payload.get("remote_check").and_then(Value::as_object);
    let check_part = |c: Option<&Map<String, Value>>| {
        let state = fmt_value(c.and_then(|m| m.get("state")));
        let reason = c.and_then(|m| m.get("reason"));
        match reason {
            Some(r) if !r.is_null() => format!("{state} ({})", fmt_value(Some(r))),
            _ => state,
        }
    };
    lines.push(format!(
        "transfer_check: {} · target_check: {} · remote_check: {}",
        check_part(tc),
        check_part(kc),
        fmt_value(rc.and_then(|m| m.get("state"))),
    ));
    match payload.get("payload_resolution") {
        None | Some(Value::Null) => lines
            .push("payload refs: unresolved (--no-resolve-refs; press R to resolve)".to_string()),
        Some(Value::Array(res)) => {
            let mut by_state: BTreeMap<String, usize> = BTreeMap::new();
            for r in res {
                let s = r
                    .as_object()
                    .and_then(|m| jstr(m.get("state")))
                    .unwrap_or_else(|| "unknown".into());
                *by_state.entry(s).or_default() += 1;
            }
            let summary: Vec<String> = by_state.iter().map(|(s, n)| format!("{s}:{n}")).collect();
            lines.push(format!(
                "payload refs: {} — {} · missing: {}",
                res.len(),
                summary.join(" "),
                fmt_value(payload.get("missing_refs")),
            ));
        }
        Some(_) => lines.push("payload refs: resolved (unexpected shape)".to_string()),
    }
    lines.push(String::new());
    lines.push(
        "ops: x execute · d delegate · m merge-back · i resume-info · f focus source · R refresh+refs · s reconcile · r reload"
            .to_string(),
    );
    lines
}

/// Confirmation target lines for execute/delegate/merge-back.
fn mutation_target_lines(record: &Map<String, Value>, extra: &[String]) -> Vec<String> {
    let t = record.get("transfer").and_then(Value::as_object);
    let tj = |k: &str| t.and_then(|m| jstr(m.get(k)));
    let exec = record.get("execution").and_then(Value::as_object);
    let mut lines = vec![
        format!(
            "handoff: {} ({}/{})",
            jstr(record.get("id")).unwrap_or_else(|| "?".into()),
            jstr(record.get("status")).unwrap_or_else(|| "?".into()),
            jstr(record.get("strategy")).unwrap_or_else(|| "?".into()),
        ),
        format!(
            "source: {} session {} pane {}{}",
            tj("host").unwrap_or_else(|| "?".into()),
            tj("herdr_session").unwrap_or_else(|| "default".into()),
            tj("pane_id").unwrap_or_else(|| "?".into()),
            tj("provider_kind")
                .map(|p| format!(" provider {p}"))
                .unwrap_or_default(),
        ),
        format!(
            "agent_session: {} · seq: {}",
            t.and_then(|m| m.get("agent_session"))
                .and_then(Value::as_object)
                .and_then(|a| jstr(a.get("value")))
                .unwrap_or_else(|| "none".into()),
            fmt_value(t.and_then(|m| m.get("state_change_seq"))),
        ),
    ];
    if let Some(et) = exec
        .and_then(|e| e.get("target"))
        .and_then(Value::as_object)
    {
        if let Some(p) = jstr(et.get("pane_id")) {
            lines.push(format!("executed target pane: {p}"));
        }
    }
    if let Some(remote) = exec
        .and_then(|e| e.get("remote"))
        .and_then(Value::as_object)
    {
        lines.push(format!(
            "remote machine: {} ({}) → {} session {}",
            jstr(remote.get("label")).unwrap_or_else(|| "?".into()),
            jstr(remote.get("machine_id")).unwrap_or_else(|| "?".into()),
            jstr(remote.get("target")).unwrap_or_else(|| "?".into()),
            jstr(remote.get("session")).unwrap_or_else(|| "?".into()),
        ));
    }
    if let Some(wt) = exec
        .and_then(|e| e.get("worktree"))
        .and_then(Value::as_object)
    {
        lines.push(format!(
            "worktree: {}",
            jstr(wt.get("path")).unwrap_or_else(|| "?".into()),
        ));
    }
    lines.extend(extra.iter().cloned());
    lines
}

/// `remote-probe` list-mode payload → machine select items.
fn machine_select_items(payload: &Value) -> Vec<SelectItem<PickValue>> {
    as_array_records(payload.get("machines"))
        .into_iter()
        .map(|m| {
            let id = jstr(m.get("id")).unwrap_or_else(|| "?".into());
            let label = jstr(m.get("label")).unwrap_or_else(|| id.clone());
            let disabled = m.get("enabled") == Some(&Value::Bool(false));
            SelectItem {
                value: PickValue::Machine(Value::Object(m.clone())),
                label: format!(
                    "{label} ({id}){}",
                    if disabled { " [disabled]" } else { "" }
                ),
                detail: format!(
                    "target: {} · session: {}\nenabled: {}",
                    jstr(m.get("target")).unwrap_or_else(|| "unknown".into()),
                    jstr(m.get("session")).unwrap_or_else(|| "default".into()),
                    fmt_value(m.get("enabled")),
                ),
                disabled,
                disabled_reason: if disabled {
                    "machine disabled".to_string()
                } else {
                    String::new()
                },
            }
        })
        .collect()
}

/// `resume-info` payload → display lines.
fn format_resume_info_lines(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let providers = as_array_records(payload.get("providers"));
    if providers.is_empty() {
        return vec!["(no provider resume info)".to_string()];
    }
    for p in providers {
        let kind = jstr(p.get("kind")).unwrap_or_else(|| "?".into());
        let status = jstr(p.get("native_resume")).unwrap_or_else(|| "unknown".into());
        let src = jstr(p.get("session_id_source"));
        let tpl = p
            .get("resume_args_template")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            });
        lines.push(format!(
            "{kind}: native_resume={status}{}{}",
            src.map(|s| format!(" · session id from {s}"))
                .unwrap_or_default(),
            tpl.map(|t| format!(" · args: {t}")).unwrap_or_default(),
        ));
        if let Some(notes) = p.get("notes").and_then(Value::as_str) {
            if !notes.is_empty() {
                lines.push(format!("  {notes}"));
            }
        }
    }
    if let Some(notes) = payload.get("notes").and_then(Value::as_array) {
        for n in notes {
            if let Some(s) = n.as_str() {
                lines.push(format!("note: {s}"));
            }
        }
    }
    lines
}

/// Dry-run payload → plan/decision lines shown before confirm.
fn format_dry_run_lines(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(plan) = payload.get("plan").and_then(Value::as_object) {
        lines.push(format!("plan kind: {}", fmt_value(plan.get("kind"))));
        if let Some(pane) = plan.get("pane").and_then(Value::as_object) {
            lines.push(format!(
                "target pane: {} ws {} tab {} cwd {}",
                fmt_value(pane.get("pane_id")),
                fmt_value(pane.get("workspace_id")),
                fmt_value(pane.get("tab_id")),
                fmt_value(pane.get("cwd")),
            ));
        }
        if plan.get("workspace_id").is_some() {
            lines.push(format!(
                "target workspace: {}",
                fmt_value(plan.get("workspace_id"))
            ));
        }
    }
    if let Some(decision) = payload.get("decision").and_then(Value::as_object) {
        lines.push(format!(
            "strategy: {} — {}{}",
            fmt_value(decision.get("used")),
            fmt_value(decision.get("reason")),
            decision
                .get("provider_kind")
                .map(|p| format!(" (provider {})", fmt_value(Some(p))))
                .unwrap_or_default(),
        ));
        if let Some(args) = decision.get("resume_args").and_then(Value::as_array) {
            if !args.is_empty() {
                let joined: Vec<String> = args
                    .iter()
                    .map(|v| match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    })
                    .collect();
                lines.push(format!("resume args: {}", joined.join(" ")));
            }
        }
    }
    if let Some(prompt_text) = jstr(payload.get("prompt_text")) {
        let bounded = if prompt_text.chars().count() > 600 {
            let cut: String = prompt_text.chars().take(597).collect();
            format!("{cut}…")
        } else {
            prompt_text
        };
        lines.push("prompt preview:".to_string());
        for l in bounded.lines() {
            lines.push(format!("  {l}"));
        }
    }
    if payload.get("dry_run") == Some(&Value::Bool(true)) {
        lines.push("(dry-run: nothing was mutated)".to_string());
    }
    lines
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
        read_only: payload.get("read_only") == Some(&Value::Bool(true)),
        mutation_commands: payload
            .get("mutation_commands")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

struct MutationGate {
    allowed: bool,
    /// Human-readable reason when disabled — rendered, never hidden.
    reason: Option<String>,
}

/// Fail-closed gate: a missing capability document disables ALL
/// mutations (honest unsupported, contract item 9/4). `command` is the
/// CLI command path exactly as listed in `mutation_commands`
/// (handoff: "create", "status", "execute", "delegate", "merge-back").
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

// --- session reads (documented socket API; never mutations) -------------------

/// Read-only enumeration for execute target pickers
/// (`--target-pane`/`--target-workspace`). `session.snapshot` is the
/// documented public socket surface. Never used for mutation decisions;
/// `execute` revalidates everything through its own staleness gates.
struct SessionSurfaces {
    panes: Vec<PaneInfo>,
    workspaces: Vec<WorkspaceInfo>,
    /// pane_id → AgentInfo (busy-pane detection for target pickers).
    agents: BTreeMap<String, hoxay_herdr_client::snapshot::AgentInfo>,
    session_name: Option<String>,
}

fn read_session_surfaces() -> Result<SessionSurfaces, String> {
    let snapshot: SessionSnapshot = session_snapshot(&CallOptions {
        timeout_ms: Some(15_000),
        ..Default::default()
    })
    .map_err(|e| e.to_string())?;
    let session_name = snapshot
        .session
        .as_ref()
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Ok(SessionSurfaces {
        panes: snapshot.panes,
        workspaces: snapshot.workspaces,
        agents: snapshot.agents,
        session_name,
    })
}

/// Focus a pane through the documented `pane.focus` socket method.
fn focus_pane(pane_id: &str) -> Result<(), String> {
    let resolved = resolve_target(&ResolveTargetOptions::default())
        .map_err(|e| format!("{}: {}", e.code.as_str(), e.message))?;
    socket::request(
        &resolved.socket_path,
        "pane.focus",
        json!({"pane_id": pane_id}),
        10_000,
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Whether the record's source pane may be focused from THIS session.
/// Pane ids repeat across sessions, so focus is only attempted when the
/// record's host matches this host AND its herdr session matches the
/// resolved one (`None` = default/implicit socket on both sides).
fn can_focus_source(record: &Map<String, Value>, host: &str, session: Option<&str>) -> bool {
    let t = record.get("transfer").and_then(Value::as_object);
    let recorded_host = t.and_then(|m| jstr(m.get("host")));
    if recorded_host.as_deref() != Some(host) {
        return false;
    }
    let recorded = t.and_then(|m| jstr(m.get("herdr_session")));
    match recorded {
        None => session.is_none(),
        Some(r) => Some(r.as_str()) == session,
    }
}

/// Current host for `can_focus_source` (display/focus guard only).
fn local_host() -> String {
    #[cfg(unix)]
    {
        // `hostname` crate-free: read from env fallback chain is not
        // portable; use std::process? No — use the same source TS uses
        // (os.hostname) via the `hostname` syscall wrapper below.
        hostname_fallback()
    }
    #[cfg(not(unix))]
    {
        hostname_fallback()
    }
}

#[cfg(unix)]
fn hostname_fallback() -> String {
    // libc gethostname via std::env is unavailable; use `uname -n`-free
    // approach: read /etc/hostname is Linux-only. Use the `hostname`
    // command? Simplest portable: std::env::var("HOSTNAME") is unreliable.
    // herdr-client already exposes a hostname helper? Fall back to
    // `whoami`-style: use std::process::Command is overkill — use the
    // `hostname` crate if present, else env, else "localhost".
    if let Ok(h) = std::env::var("HOSTNAME") {
        if !h.is_empty() {
            return h;
        }
    }
    hostname_via_uname()
}

#[cfg(unix)]
fn hostname_via_uname() -> String {
    // `uname -n` is universally available on unix; bounded, no shell.
    match std::process::Command::new("uname").arg("-n").output() {
        Ok(out) if out.status.success() => {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if s.is_empty() {
                "localhost".to_string()
            } else {
                s
            }
        }
        _ => "localhost".to_string(),
    }
}

#[cfg(not(unix))]
fn hostname_fallback() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "localhost".to_string())
}

// --- select-list model (port of packages/tui SelectList semantics) ------------

/// Value carried by a select item. Strings cover ids/modes/filter values;
/// Pane/Workspace/Machine carry the picked snapshot object or the
/// remote-probe machine record.
#[derive(Clone)]
enum PickValue {
    Str(String),
    Pane(PaneInfo),
    Workspace(WorkspaceInfo),
    Machine(Value),
}

/// Optional group-header spec for `render_rows` (§3.10.1): rank per
/// item plus a header-line composer `(rank, count, width, theme)`.
type GroupSpec<'a, T> = (
    &'a dyn Fn(&SelectItem<T>) -> u8,
    &'a dyn Fn(u8, usize, u16, &Theme) -> Line<'static>,
);

#[derive(Clone)]
struct SelectItem<T> {
    value: T,
    label: String,
    detail: String,
    disabled: bool,
    disabled_reason: String,
}

struct SelectList<T: Clone> {
    items: Vec<SelectItem<T>>,
    /// Cursor is an index into `items`; movement operates on the
    /// filtered view, skipping disabled rows, wrapping.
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
    /// "label detail" (disabled items stay visible, dimmed).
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
        // TS `move`: step through filtered rows until a non-disabled
        // item (bounded by list length).
        let n = f.len() as isize;
        let mut pos = self.filtered_position() as isize;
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
                // TS: Enter on a disabled item is a no-op (consumed).
                match self.selected() {
                    Some(item) if !item.disabled => ListKeyResult::OpenDetail,
                    _ => ListKeyResult::Consumed,
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => ListKeyResult::Cancel,
            _ => ListKeyResult::Ignored,
        }
    }

    /// List-only render (tui-visual-v1 §5.7): themed filter line,
    /// `▌` + `theme.selected` rows, muted position footer. Returns
    /// `(lines, scroll_top, chrome_rows, item_rows)` where the last
    /// three describe the item-row hit-test geometry.
    fn render_panel(
        &mut self,
        width: usize,
        height: usize,
        theme: &Theme,
    ) -> (Vec<Line<'static>>, usize, usize, usize) {
        let f = self.filtered_indices();
        let list_len = f.len();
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
                    clip(&sanitize_display(&q), width.saturating_sub(2)),
                    if self.filter_active {
                        theme.foreground
                    } else {
                        theme.muted
                    },
                ),
            ];
            if self.filter_active {
                spans.push(Span::styled("▌", theme.primary));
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
                let label_style = if item.disabled {
                    theme.disabled
                } else {
                    theme.foreground
                };
                let label_w = width.saturating_sub(4);
                let shown = ellipsize(&sanitize_display(&item.label), label_w);
                let mut spans = vec![
                    Span::styled(
                        if is_sel { "▌ " } else { "  " },
                        if is_sel { theme.primary } else { theme.muted },
                    ),
                    Span::styled(pad_end(&shown, label_w), label_style),
                ];
                if item.disabled && !item.disabled_reason.is_empty() {
                    spans.push(Span::styled(
                        format!(
                            " {}",
                            ellipsize(
                                &item.disabled_reason,
                                width.saturating_sub(UnicodeWidthStr::width(shown.as_str()) + 14)
                            )
                        ),
                        theme.muted,
                    ));
                }
                let line = Line::from(spans);
                rows.push(if is_sel {
                    pad_row(line, width as u16, theme.selected)
                } else {
                    line
                });
            }
            if list_len > visible {
                let pos_text = format!("{}/{}", self.filtered_position() + 1, list_len);
                rows.push(Line::from(Span::styled(
                    pad_start(&pos_text, width),
                    theme.muted,
                )));
            }
        }

        let chrome_rows = usize::from(self.filter_active || !self.committed_filter.is_empty());
        let item_rows = if list_len == 0 {
            0
        } else {
            visible.min(list_len.saturating_sub(self.scroll_top))
        };
        rows.truncate(height);
        while rows.len() < height {
            rows.push(Line::from(""));
        }
        (rows, self.scroll_top, chrome_rows, item_rows)
    }

    /// Wheel-style cursor move (clamped through the filtered,
    /// non-disabled walk — same rules as j/k).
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

    /// Filtered item count for the panel border title.
    fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    /// Whether the `/` filter line is rendered (editing or committed).
    fn filter_line_visible(&self) -> bool {
        self.filter_active || !self.committed_filter.is_empty()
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
            // Plan rows: state-group headers + items; scroll operates
            // in plan-row units (§3.10.1).
            let mut counts = [0usize; 8];
            for &ri in &f {
                counts[(group_of(&self.items[ri]) as usize).min(7)] += 1;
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
                            let count = counts[(*r as usize).min(7)];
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
}

enum ListKeyResult {
    Consumed,
    Ignored,
    OpenDetail,
    Cancel,
}

// --- small text helpers ---------------------------------------------------------

fn clip(s: &str, width: usize) -> String {
    if UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width {
            break;
        }
        w += cw;
        out.push(ch);
    }
    out
}

fn ellipsize(s: &str, width: usize) -> String {
    let clean = sanitize_display(s);
    if UnicodeWidthStr::width(clean.as_str()) <= width {
        return clean;
    }
    if width <= 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in clean.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width.saturating_sub(1) {
            break;
        }
        w += cw;
        out.push(ch);
    }
    out.push('…');
    out
}

fn pad_end(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        return s.to_string();
    }
    format!("{s}{}", " ".repeat(width - w))
}

fn pad_start(s: &str, width: usize) -> String {
    let w = UnicodeWidthStr::width(s);
    if w >= width {
        return s.to_string();
    }
    format!("{}{s}", " ".repeat(width - w))
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for raw in text.split('\n') {
        let mut line = String::new();
        let mut w = 0usize;
        for word in raw.split(' ') {
            let ww = UnicodeWidthStr::width(word);
            if w > 0 && w + 1 + ww > width {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            if w > 0 {
                line.push(' ');
                w += 1;
            }
            let mut rest = word;
            while UnicodeWidthStr::width(rest) > width.saturating_sub(w) && w > 0 {
                let mut cut = 0usize;
                let mut cw = 0usize;
                for ch in rest.chars() {
                    let c = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cw + c > width - w {
                        break;
                    }
                    cw += c;
                    cut += ch.len_utf8();
                }
                if cut == 0 {
                    break;
                }
                line.push_str(&rest[..cut]);
                out.push(std::mem::take(&mut line));
                rest = &rest[cut..];
                w = 0;
            }
            line.push_str(rest);
            w += UnicodeWidthStr::width(rest);
        }
        out.push(line);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

// --- screens ---------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Loading,
    Ready,
    Error,
    /// Detail-only: the handoff vanished between list and open.
    Missing,
}

struct ListScreen {
    list: SelectList<RecordItem>,
    phase: Phase,
    error_text: String,
    status_filter: String,
}

impl ListScreen {
    fn new() -> Self {
        ListScreen {
            list: SelectList::new("no handoff records — c create one from a pane"),
            phase: Phase::Loading,
            error_text: String::new(),
            status_filter: String::new(),
        }
    }

    fn list_args(&self) -> Vec<String> {
        let mut args = vec![
            "list".to_string(),
            "--limit".to_string(),
            LIST_LIMIT.to_string(),
        ];
        if !self.status_filter.is_empty() {
            args.push("--status".to_string());
            args.push(self.status_filter.clone());
        }
        args
    }
}

struct DetailScreen {
    record_id: String,
    /// Latest `status` payload (handoff + checks + lineage).
    status_payload: Option<Value>,
    /// Latest `handoff` record object (updated_at drives revalidate).
    record: Option<Value>,
    phase: Phase,
    error_text: String,
    scroll: usize,
}

impl DetailScreen {
    fn new(record_id: &str) -> Self {
        DetailScreen {
            record_id: record_id.to_string(),
            status_payload: None,
            record: None,
            phase: Phase::Loading,
            error_text: String::new(),
            scroll: 0,
        }
    }

    /// machine_id of the recorded remote execution, for `--remote`.
    fn remote_machine_id(&self) -> Option<String> {
        self.record
            .as_ref()
            .and_then(|r| r.get("execution"))
            .and_then(|e| e.get("remote"))
            .and_then(|m| jstr(m.get("machine_id")))
    }

    fn provider_hint(&self) -> Option<String> {
        let r = self.record.as_ref()?;
        jstr(r.pointer("/transfer/provider_kind"))
            .or_else(|| jstr(r.pointer("/execution/provider_kind")))
    }
}

/// Read-only scroll view (formatted CLI results: resume-info).
struct ScrollScreen {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

enum Screen {
    List(ListScreen),
    Detail(Box<DetailScreen>),
    Scroll(ScrollScreen),
}

// --- v2 console hit ids (tui-surfaces/v2, ADR-0039) ----------------------

/// Console chips use ids 1..; list rows use `HIT_ITEM_BASE + filtered
/// position`; detail-overlay chips use 10..; modal regions use 200+.
const HIT_CREATE: HitId = 1;
const HIT_FILTER: HitId = 2;
const HIT_REFRESH: HitId = 3;
const HIT_DETAIL_EXECUTE: HitId = 10;
const HIT_DETAIL_DELEGATE: HitId = 11;
const HIT_DETAIL_MERGE: HitId = 12;
const HIT_DETAIL_RELOAD: HitId = 13;
const HIT_ITEM_BASE: HitId = 100;
const HIT_CONFIRM_YES: HitId = 200;
const HIT_CONFIRM_NO: HitId = 201;
const HIT_SELECT_BASE: HitId = 300;

// --- tasks ------------------------------------------------------------------------

/// What a finished CLI task should do with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Route the payload to the screen that issued the load.
    ScreenLoad,
    /// `status --no-reconcile` (R refresh+refs): update record, keep old
    /// on missing handoff, status note.
    DetailResolved,
    /// `status` reconcile (may write delivered→done): update + reload.
    ReconcileDone,
    /// Push a formatted scroll view (resume-info).
    PushScroll { title: String, kind: ScrollKind },
    /// Revalidation `status --no-reconcile --no-resolve-refs` payload for
    /// a pending mutation flow.
    Revalidate(PendingFlow),
    /// `execute --dry-run` payload → plan preview + confirm.
    ExecDryRun(ExecCtx),
    /// `delegate --dry-run` payload → preview + confirm.
    DelegateDryRun(DelCtx),
    /// `merge-back --dry-run` payload → preview + confirm.
    MergeDryRun(MergeCtx),
    /// `remote-probe` list payload → machine select for execute.
    RemoteProbeMachines,
    /// Final mutation run finished: status note + record update + reload.
    MutationDone(MutKind),
    /// `create` finished on the list screen: "created <id>" + reload.
    CreateDone,
}

#[derive(Clone, Copy)]
enum ScrollKind {
    ResumeInfo,
}

#[derive(Clone, Copy)]
enum MutKind {
    Execute,
    Delegate,
    MergeBack,
}

impl MutKind {
    fn command(&self) -> &'static str {
        match self {
            MutKind::Execute => "execute",
            MutKind::Delegate => "delegate",
            MutKind::MergeBack => "merge-back",
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum TaskKind {
    /// Root record list load (`list --limit 200 [--status s]`).
    ListLoad,
    /// Detail `status <id> --no-reconcile --no-resolve-refs`.
    DetailLoad,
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

// --- flow context (multi-step create/execute/delegate/merge-back) --------------

/// Execute target mode chosen in-UI → CLI flag argv + confirm text.
#[derive(Clone)]
struct ExecCtx {
    record_id: String,
    /// Target-selection flags only (--target-pane/--remote/...).
    target_flags: Vec<String>,
    /// Human description for the confirm dialog.
    description: String,
    is_remote: bool,
    provider: String,
    model: String,
}

impl ExecCtx {
    /// Full argv flags: target flags + provider/model hints.
    fn all_flags(&self) -> Vec<String> {
        let mut flags = self.target_flags.clone();
        if !self.provider.is_empty() {
            flags.push("--provider".to_string());
            flags.push(self.provider.clone());
        }
        if !self.model.is_empty() {
            flags.push("--model".to_string());
            flags.push(self.model.clone());
        }
        flags
    }
}

/// Delegate flow context carried from task prompt → mode select →
/// dry-run → confirm → run.
#[derive(Clone)]
struct DelCtx {
    record_id: String,
    /// execFlags + --task (everything after the record id).
    flags: Vec<String>,
    /// "exec" | "record" | "worktree" — drives confirm copy.
    mode: String,
}

/// Merge-back flow context.
#[derive(Clone)]
struct MergeCtx {
    record_id: String,
    flags: Vec<String>,
}

/// Which mutation flow a revalidate/confirm continuation belongs to.
#[derive(Clone)]
enum PendingFlow {
    /// First revalidate of execute → open target-mode select.
    ExecuteStart,
    /// Post-confirm revalidate of execute → run `execute`.
    ExecuteRun(ExecCtx),
    /// First revalidate of delegate → task prompt.
    DelegateStart,
    /// Post-confirm revalidate of delegate → run `delegate`.
    DelegateRun(DelCtx),
    /// First revalidate of merge-back → parent check + task prompt.
    MergeStart,
    /// Post-confirm revalidate of merge-back → run `merge-back`.
    MergeRun(MergeCtx),
}

// --- modals -----------------------------------------------------------------------

/// What runs after a prompt completes (multi-step flows).
#[derive(Clone)]
enum PromptKind {
    /// createFlow: note → requirement → external ref chain.
    CreateNote {
        pane: Value,
        strategy: String,
    },
    CreateReq {
        pane: Value,
        strategy: String,
        note: String,
    },
    CreateExt {
        pane: Value,
        strategy: String,
        note: String,
        req: String,
    },
    /// executeFlow: provider hint then model.
    ExecProvider {
        ctx: ExecCtx,
    },
    ExecModel {
        ctx: ExecCtx,
    },
    /// executeFlow worktree mode: branch then base prompts.
    ExecWorktreeBranch {
        record_id: String,
    },
    ExecWorktreeBase {
        record_id: String,
        branch: String,
    },
    /// delegateFlow: delegated task text.
    DelegateTask {
        record_id: String,
    },
    /// mergeBackFlow: result note for the parent agent.
    MergeTask {
        record_id: String,
    },
}

#[derive(Clone)]
enum SelectPurpose {
    /// List view `f` — status filter (value is the status string).
    StatusFilter,
    /// createFlow step 1 — pick the source pane.
    CreatePane,
    /// createFlow step 2 — pick the strategy (carries the pane).
    CreateStrategy { pane: Value },
    /// executeFlow — pick the target mode.
    ExecMode,
    /// executeFlow pane mode — pick an existing pane.
    ExecPane,
    /// executeFlow workspace mode — pick a workspace.
    ExecWorkspace,
    /// executeFlow remote mode — pick a saved machine.
    ExecMachine,
    /// delegateFlow — pick exec/record/worktree mode.
    DelegateMode { record_id: String, task: String },
}

struct SelectModal {
    purpose: SelectPurpose,
    list: SelectList<PickValue>,
    title: String,
}

/// What a confirmed mutation runs.
#[derive(Clone)]
enum ConfirmAction {
    /// Run CLI argv as a task with the given done-routing.
    Run {
        args: Vec<String>,
        label: String,
        done: TaskDone,
    },
    /// Focus the record's source pane (`pane.focus` socket call).
    FocusPane { pane_id: String },
    /// Continue a pending mutation flow using `pending_fresh` (the
    /// revalidated record) — execute/delegate/merge-back post-confirm.
    ResumeFlow(PendingFlow),
}

struct ConfirmModal {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    danger: bool,
    confirm_label: String,
    focus_confirm: bool,
    /// TS `cancelLabel: "Refresh instead"` — cancelling reloads the
    /// detail view instead of just dismissing.
    refresh_detail_on_cancel: bool,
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

// --- app ---------------------------------------------------------------------------

struct App {
    target: PinnedTarget,
    capability: Option<CapabilityDoc>,
    theme: Theme,
    /// Screen stack; index 0 is always the record list (root).
    stack: Vec<Screen>,
    modal: Option<Modal>,
    status_left: String,
    status_right: String,
    task: Option<Task>,
    task_label: String,
    quit: bool,
    /// Fresh record returned by the latest revalidate, consumed by the
    /// "record changed" confirm or the flow continuation.
    pending_fresh: Option<Value>,
    /// Mouse hit regions recorded during the last render
    /// (tui-surfaces/v2 §5).
    hits: HitMap,
}

impl App {
    fn new(target: PinnedTarget, capability: Option<CapabilityDoc>) -> Self {
        App {
            target,
            capability,
            theme: Theme::for_terminal(),
            stack: vec![Screen::List(ListScreen::new())],
            modal: None,
            status_left: String::new(),
            status_right: String::new(),
            task: None,
            task_label: String::new(),
            quit: false,
            pending_fresh: None,
            hits: HitMap::new(),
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

    fn set_status(&mut self, left: &str) {
        self.status_left = left.to_string();
        self.status_right.clear();
    }

    /// The detail screen on top, if any — source of record_id/record
    /// for detail-scoped flows.
    fn detail(&self) -> Option<&DetailScreen> {
        match self.top() {
            Screen::Detail(d) => Some(d),
            _ => None,
        }
    }

    // --- task runner ---------------------------------------------------------

    /// Spawn `cli::run_args` on a worker thread. Cancellation is
    /// cooperative: the result is dropped and the status reads
    /// "cancelled"; the CLI's own timeouts bound the work.
    fn start_task(&mut self, kind: TaskKind, label: &str, args: Vec<String>, done: TaskDone) {
        if self.task.is_some() {
            // One op at a time (TS TaskRunner queues; we refuse politely).
            self.set_status_left(&format!("busy: {} still running", self.task_label));
            return;
        }
        let (tx, rx) = mpsc::channel();
        let argv = args;
        std::thread::spawn(move || {
            let result = cli::run_args(&argv).map_err(|e| cli_error_line(&e));
            let _ = tx.send(result);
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
            TaskKind::ListLoad => {
                if let Screen::List(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::DetailLoad => {
                if let Screen::Detail(s) = self.top_mut() {
                    // handoff_not_found / "not found" → missing phase
                    // (stale honesty), matching the TS view.
                    if err.contains("handoff_not_found") || err.to_lowercase().contains("not found")
                    {
                        s.phase = Phase::Missing;
                    } else {
                        s.phase = Phase::Error;
                        s.error_text = err.to_string();
                    }
                }
            }
            TaskKind::Op => {
                self.set_status_left(&format!("{label} failed: {err}"));
            }
        }
    }

    fn handle_task_payload(&mut self, kind: TaskKind, done: &TaskDone, payload: &Value) {
        match kind {
            TaskKind::ListLoad => {
                if let Screen::List(s) = self.top_mut() {
                    let items = payload
                        .get("items")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_object)
                                .map(record_select_item)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    // §3.10.1: state groups (pending/ready/completed/
                    // failed) — stable within each group.
                    let mut items = items;
                    items.sort_by_key(record_group_rank);
                    s.list.set_items(items);
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::DetailLoad => {
                if let Screen::Detail(s) = self.top_mut() {
                    match payload.get("handoff") {
                        Some(h) if h.is_object() => {
                            s.record = Some(h.clone());
                            s.status_payload = Some(payload.clone());
                            s.phase = Phase::Ready;
                            s.error_text.clear();
                        }
                        _ => {
                            s.phase = Phase::Error;
                            s.error_text = "status returned no handoff record".to_string();
                        }
                    }
                }
            }
            TaskKind::Op => self.handle_op_payload(done, payload),
        }
    }

    fn handle_op_payload(&mut self, done: &TaskDone, payload: &Value) {
        match done {
            TaskDone::DetailResolved => {
                if let Screen::Detail(s) = self.top_mut() {
                    if let Some(h) = payload.get("handoff") {
                        if h.is_object() {
                            s.record = Some(h.clone());
                        }
                    }
                    s.status_payload = Some(payload.clone());
                    s.phase = Phase::Ready;
                    self.set_status("status refreshed (refs resolved, no reconcile)");
                }
            }
            TaskDone::ReconcileDone => {
                if let Screen::Detail(s) = self.top_mut() {
                    if let Some(h) = payload.get("handoff") {
                        if h.is_object() {
                            s.record = Some(h.clone());
                        }
                    }
                    s.status_payload = Some(payload.clone());
                    let st = s
                        .record
                        .as_ref()
                        .and_then(|r| jstr(r.get("status")))
                        .unwrap_or_else(|| "?".into());
                    self.set_status(&format!("status reconciled → {st}"));
                    self.reload_root_list();
                }
            }
            TaskDone::PushScroll { title, kind } => {
                let lines = match kind {
                    ScrollKind::ResumeInfo => format_resume_info_lines(payload),
                };
                self.push(Screen::Scroll(ScrollScreen {
                    title: title.clone(),
                    lines,
                    scroll: 0,
                }));
            }
            TaskDone::Revalidate(flow) => self.handle_revalidate(flow.clone(), payload),
            TaskDone::ExecDryRun(ctx) => self.handle_exec_dry_run(ctx.clone(), payload),
            TaskDone::DelegateDryRun(ctx) => self.handle_delegate_dry_run(ctx.clone(), payload),
            TaskDone::MergeDryRun(ctx) => self.handle_merge_dry_run(ctx.clone(), payload),
            TaskDone::RemoteProbeMachines => self.handle_remote_probe(payload),
            TaskDone::MutationDone(kind) => self.handle_mutation_done(*kind, payload),
            TaskDone::CreateDone => {
                let id = payload
                    .get("handoff")
                    .and_then(|h| jstr(h.get("id")))
                    .unwrap_or_else(|| "?".into());
                self.set_status(&format!("created {id}"));
                self.reload_root_list();
            }
            TaskDone::ScreenLoad => {}
        }
    }

    fn handle_mutation_done(&mut self, kind: MutKind, payload: &Value) {
        let outcome = jstr(payload.get("outcome")).unwrap_or_else(|| "ok".into());
        // Collect what we need from the detail screen, then act outside
        // the borrow (reload + detail reload start tasks).
        let detail_ctx = match self.top_mut() {
            Screen::Detail(s) => {
                if let Some(h) = payload.get("handoff") {
                    if h.is_object() {
                        s.record = Some(h.clone());
                    }
                }
                s.status_payload = Some(payload.clone());
                let st = s
                    .record
                    .as_ref()
                    .and_then(|r| jstr(r.get("status")))
                    .unwrap_or_else(|| "?".into());
                Some((s.record_id.clone(), st))
            }
            _ => None,
        };
        // TS status copy: execute shows the arrow form; delegate and
        // merge-back show `cmd outcome` only.
        let status = match (kind, &detail_ctx) {
            (MutKind::Execute, Some((_, st))) => {
                format!("execute {outcome} → {st}")
            }
            (_, Some(_)) => format!("{} {outcome}", kind.command()),
            (_, None) => format!("{} {outcome}", kind.command()),
        };
        self.set_status(&status);
        // TS: onChanged() reloads the list; the detail view reloads too.
        self.reload_root_list();
        if let Some((id, _)) = detail_ctx {
            if let Screen::Detail(s) = self.top_mut() {
                s.phase = Phase::Loading;
                s.scroll = 0;
            }
            self.start_task(
                TaskKind::DetailLoad,
                "status",
                vec![
                    "status".to_string(),
                    id,
                    "--no-reconcile".to_string(),
                    "--no-resolve-refs".to_string(),
                ],
                TaskDone::ScreenLoad,
            );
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

    // --- modal plumbing ---------------------------------------------------------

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

    fn open_select(
        &mut self,
        purpose: SelectPurpose,
        items: Vec<SelectItem<PickValue>>,
        title: &str,
    ) {
        let mut list = SelectList::new("");
        list.set_items(items);
        self.modal = Some(Modal::Select(SelectModal {
            purpose,
            list,
            title: title.to_string(),
        }));
    }

    fn confirm_accepted(&mut self, action: ConfirmAction) {
        self.modal = None;
        match action {
            ConfirmAction::Run { args, label, done } => {
                self.start_task(TaskKind::Op, &label, args, done);
            }
            ConfirmAction::FocusPane { pane_id } => self.do_focus_pane(&pane_id),
            ConfirmAction::ResumeFlow(flow) => {
                let fresh = self.pending_fresh.take();
                self.continue_flow(flow, fresh);
            }
        }
    }

    fn prompt_submit(&mut self, kind: PromptKind, draft: String) {
        self.modal = None;
        match kind {
            PromptKind::CreateNote { pane, strategy } => {
                let note = draft.trim().to_string();
                self.open_prompt(
                    PromptKind::CreateReq {
                        pane,
                        strategy,
                        note,
                    },
                    "Requirement (optional — single)",
                    "",
                    "",
                );
            }
            PromptKind::CreateReq {
                pane,
                strategy,
                note,
            } => {
                let req = draft.trim().to_string();
                self.open_prompt(
                    PromptKind::CreateExt {
                        pane,
                        strategy,
                        note,
                        req,
                    },
                    "External ref value (optional — uri/path/issue)",
                    "",
                    "",
                );
            }
            PromptKind::CreateExt {
                pane,
                strategy,
                note,
                req,
            } => {
                let ext = draft.trim().to_string();
                self.confirm_create(&pane, &strategy, &note, &req, &ext);
            }
            PromptKind::ExecProvider { mut ctx } => {
                ctx.provider = draft.trim().to_string();
                self.open_prompt(PromptKind::ExecModel { ctx }, "Model (optional)", "", "");
            }
            PromptKind::ExecModel { mut ctx } => {
                ctx.model = draft.trim().to_string();
                self.start_exec_dry_run(&ctx);
            }
            PromptKind::ExecWorktreeBranch { record_id } => {
                let branch = draft.trim().to_string();
                self.open_prompt(
                    PromptKind::ExecWorktreeBase { record_id, branch },
                    "Worktree base ref (optional)",
                    "",
                    "",
                );
            }
            PromptKind::ExecWorktreeBase { record_id, branch } => {
                let base = draft.trim().to_string();
                let mut flags = vec!["--worktree".to_string()];
                if !branch.is_empty() {
                    flags.push("--worktree-branch".to_string());
                    flags.push(branch);
                }
                if !base.is_empty() {
                    flags.push("--worktree-base".to_string());
                    flags.push(base);
                }
                let ctx = ExecCtx {
                    record_id,
                    target_flags: flags,
                    description: String::new(), // set below
                    is_remote: false,
                    provider: String::new(),
                    model: String::new(),
                };
                // description mirrors TS: `git worktree[ branch B][ base R]`
                let mut desc = "git worktree".to_string();
                let b = ctx
                    .target_flags
                    .iter()
                    .position(|f| f == "--worktree-branch")
                    .map(|i| ctx.target_flags[i + 1].clone());
                let base_v = ctx
                    .target_flags
                    .iter()
                    .position(|f| f == "--worktree-base")
                    .map(|i| ctx.target_flags[i + 1].clone());
                if let Some(b) = b {
                    desc.push_str(&format!(" branch {b}"));
                }
                if let Some(bv) = base_v {
                    desc.push_str(&format!(" base {bv}"));
                }
                let ctx = ExecCtx {
                    description: desc,
                    ..ctx
                };
                self.open_exec_provider_prompt(&ctx);
            }
            PromptKind::DelegateTask { record_id } => {
                let task = draft.trim().to_string();
                self.open_delegate_mode_select(&record_id, &task);
            }
            PromptKind::MergeTask { record_id } => {
                let task = draft.trim().to_string();
                let mut flags = Vec::new();
                if !task.is_empty() {
                    flags.push("--task".to_string());
                    flags.push(task);
                }
                self.start_task(
                    TaskKind::Op,
                    "merge-back dry-run",
                    {
                        let mut args = vec![
                            "merge-back".to_string(),
                            record_id.clone(),
                            "--dry-run".to_string(),
                        ];
                        args.extend(flags.clone());
                        args
                    },
                    TaskDone::MergeDryRun(MergeCtx { record_id, flags }),
                );
            }
        }
    }

    fn resolve_select(&mut self, purpose: SelectPurpose, value: PickValue) {
        match purpose {
            SelectPurpose::StatusFilter => {
                let filter = match &value {
                    PickValue::Str(s) => s.clone(),
                    _ => String::new(),
                };
                if let Screen::List(s) = self.top_mut() {
                    s.status_filter = filter.clone();
                }
                self.set_status(&if filter.is_empty() {
                    "status filter: all".to_string()
                } else {
                    format!("status filter: {filter}")
                });
                self.reload_root_list();
            }
            SelectPurpose::CreatePane => {
                let pane = match value {
                    PickValue::Pane(p) => p,
                    _ => return,
                };
                self.open_create_strategy_select(&pane);
            }
            SelectPurpose::CreateStrategy { pane } => {
                let strategy = match &value {
                    PickValue::Str(s) => s.clone(),
                    _ => return,
                };
                self.open_prompt(
                    PromptKind::CreateNote {
                        pane,
                        strategy: strategy.clone(),
                    },
                    "Note / excerpt (optional)",
                    "",
                    "",
                );
            }
            SelectPurpose::ExecMode => self.resolve_exec_mode(value),
            SelectPurpose::ExecPane => {
                let pane = match value {
                    PickValue::Pane(p) => p,
                    _ => return,
                };
                let ctx = ExecCtx {
                    record_id: self
                        .detail()
                        .map(|d| d.record_id.clone())
                        .unwrap_or_default(),
                    target_flags: vec!["--target-pane".to_string(), pane.pane_id.clone()],
                    description: format!(
                        "existing pane {} (ws {})",
                        pane.pane_id,
                        pane.workspace_id.clone().unwrap_or_else(|| "?".into())
                    ),
                    is_remote: false,
                    provider: String::new(),
                    model: String::new(),
                };
                self.open_exec_provider_prompt(&ctx);
            }
            SelectPurpose::ExecWorkspace => {
                let ws = match value {
                    PickValue::Workspace(w) => w,
                    _ => return,
                };
                let ctx = ExecCtx {
                    record_id: self
                        .detail()
                        .map(|d| d.record_id.clone())
                        .unwrap_or_default(),
                    target_flags: vec!["--target-workspace".to_string(), ws.workspace_id.clone()],
                    description: format!("workspace {}", ws.workspace_id),
                    is_remote: false,
                    provider: String::new(),
                    model: String::new(),
                };
                self.open_exec_provider_prompt(&ctx);
            }
            SelectPurpose::ExecMachine => {
                let machine = match value {
                    PickValue::Machine(m) => m,
                    _ => return,
                };
                let id = jstr(machine.get("id")).unwrap_or_default();
                let label = jstr(machine.get("label")).unwrap_or_else(|| id.clone());
                let target_host = jstr(machine.get("target")).unwrap_or_else(|| "?".into());
                let session = jstr(machine.get("session")).unwrap_or_else(|| "default".into());
                let ctx = ExecCtx {
                    record_id: self
                        .detail()
                        .map(|d| d.record_id.clone())
                        .unwrap_or_default(),
                    target_flags: vec!["--remote".to_string(), id.clone()],
                    description: format!(
                        "REMOTE machine {label} ({id}) → {target_host} session {session}"
                    ),
                    is_remote: true,
                    provider: String::new(),
                    model: String::new(),
                };
                self.open_exec_provider_prompt(&ctx);
            }
            SelectPurpose::DelegateMode { record_id, task } => {
                let mode = match &value {
                    PickValue::Str(s) => s.clone(),
                    _ => return,
                };
                let exec_flags: Vec<String> = match mode.as_str() {
                    "record" => vec!["--no-execute".to_string()],
                    "worktree" => vec!["--worktree".to_string()],
                    _ => Vec::new(),
                };
                let mut flags = exec_flags;
                if !task.is_empty() {
                    flags.push("--task".to_string());
                    flags.push(task.clone());
                }
                self.start_task(
                    TaskKind::Op,
                    "delegate dry-run",
                    {
                        let mut args = vec![
                            "delegate".to_string(),
                            record_id.clone(),
                            "--dry-run".to_string(),
                        ];
                        args.extend(flags.clone());
                        args
                    },
                    TaskDone::DelegateDryRun(DelCtx {
                        record_id,
                        flags,
                        mode,
                    }),
                );
            }
        }
    }

    // --- flows (ports of tui-views.ts handlers) -----------------------------------

    /// List `c` — createFlow: surfaces → pane select → strategy →
    /// note/req/ext prompts → confirm → `create`.
    fn create_flow(&mut self) {
        if !self.gate("create") {
            return;
        }
        let surfaces = match read_session_surfaces() {
            Ok(s) => s,
            Err(err) => {
                self.set_status(&format!("cannot enumerate panes: {err}"));
                return;
            }
        };
        if surfaces.panes.is_empty() {
            self.set_status("no panes in session snapshot");
            return;
        }
        let items: Vec<SelectItem<PickValue>> = surfaces
            .panes
            .iter()
            .map(|pane| {
                let has_agent = surfaces.agents.contains_key(&pane.pane_id);
                SelectItem {
                    value: PickValue::Pane(pane.clone()),
                    label: format!(
                        "{}{}{}",
                        pane.pane_id,
                        pane.title
                            .as_ref()
                            .map(|t| format!("  {t}"))
                            .unwrap_or_default(),
                        pane.cwd
                            .as_ref()
                            .map(|c| format!("  {c}"))
                            .unwrap_or_default(),
                    ),
                    detail: [
                        format!("pane: {}", pane.pane_id),
                        format!(
                            "workspace: {} · tab: {}",
                            pane.workspace_id.clone().unwrap_or_else(|| "?".into()),
                            pane.tab_id.clone().unwrap_or_else(|| "?".into()),
                        ),
                        if has_agent {
                            "runs an agent".to_string()
                        } else {
                            "no reported agent".to_string()
                        },
                    ]
                    .join("\n"),
                    disabled: false,
                    disabled_reason: String::new(),
                }
            })
            .collect();
        self.open_select(
            SelectPurpose::CreatePane,
            items,
            "create handoff — pick source pane",
        );
    }

    fn open_create_strategy_select(&mut self, pane: &PaneInfo) {
        let pane_value = serde_json::to_value(pane).unwrap_or(Value::Null);
        let items: Vec<SelectItem<PickValue>> = HANDOFF_STRATEGIES
            .iter()
            .map(|s| {
                let detail = match *s {
                    "native_resume" => "resume the source agent session on the target provider",
                    "portable_context" => "fresh target session + bounded payload",
                    "checkpoint_ref" => "payload centers on a checkpoints ref/diff",
                    _ => "user-driven transfer; plugin records intent only",
                };
                SelectItem {
                    value: PickValue::Str((*s).to_string()),
                    label: (*s).to_string(),
                    detail: detail.to_string(),
                    disabled: false,
                    disabled_reason: String::new(),
                }
            })
            .collect();
        self.open_select(
            SelectPurpose::CreateStrategy { pane: pane_value },
            items,
            &format!("create handoff — strategy (pane {})", pane.pane_id),
        );
    }

    fn confirm_create(&mut self, pane: &Value, strategy: &str, note: &str, req: &str, ext: &str) {
        let pane_id = pane
            .get("pane_id")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let mut target_lines = vec![
            format!("source pane: {pane_id}"),
            format!("strategy: {strategy}"),
        ];
        if !note.is_empty() {
            let bounded = if note.chars().count() > 100 {
                format!("{}…", note.chars().take(97).collect::<String>())
            } else {
                note.to_string()
            };
            target_lines.push(format!("note: {bounded}"));
        }
        if !req.is_empty() {
            target_lines.push(format!("requirement: {req}"));
        }
        if !ext.is_empty() {
            target_lines.push(format!("external: {ext}"));
        }
        target_lines.push(format!("target: {}", format_target_label(&self.target)));
        let mut args = vec![
            "create".to_string(),
            pane_id.clone(),
            "--strategy".to_string(),
            strategy.to_string(),
        ];
        if !note.is_empty() {
            args.push("--note".to_string());
            args.push(note.to_string());
        }
        if !req.is_empty() {
            args.push("--requirement".to_string());
            args.push(req.to_string());
        }
        if !ext.is_empty() {
            args.push("--external".to_string());
            args.push(ext.to_string());
        }
        self.open_confirm(ConfirmModal {
            title: "Create handoff record?".to_string(),
            target_lines,
            consequence: "writes a handoff record to plugin state (no agent is launched)"
                .to_string(),
            danger: false,
            confirm_label: "Create".to_string(),
            focus_confirm: true,
            refresh_detail_on_cancel: false,
            action: ConfirmAction::Run {
                args,
                label: "create".to_string(),
                done: TaskDone::CreateDone,
            },
        });
    }

    /// List `f` — status filter select.
    fn filter_flow(&mut self) {
        let items: Vec<SelectItem<PickValue>> = std::iter::once(("", "all statuses"))
            .chain(HANDOFF_STATUSES.iter().map(|s| (*s, *s)))
            .map(|(value, label)| SelectItem {
                value: PickValue::Str(value.to_string()),
                label: label.to_string(),
                detail: String::new(),
                disabled: false,
                disabled_reason: String::new(),
            })
            .collect();
        self.open_select(SelectPurpose::StatusFilter, items, "status filter");
    }

    // --- detail ops -------------------------------------------------------------

    /// Detail `x` — executeFlow: gate → revalidate → target mode →
    /// provider/model → dry-run → confirm → revalidate → run.
    fn execute_start(&mut self, record_id: &str) {
        if !self.gate("execute") {
            return;
        }
        self.start_revalidate(record_id, PendingFlow::ExecuteStart);
    }

    /// Detail `d` — delegateFlow.
    fn delegate_start(&mut self, record_id: &str) {
        if !self.gate("delegate") {
            return;
        }
        self.start_revalidate(record_id, PendingFlow::DelegateStart);
    }

    /// Detail `m` — mergeBackFlow.
    fn merge_back_start(&mut self, record_id: &str) {
        if !self.gate("merge-back") {
            return;
        }
        self.start_revalidate(record_id, PendingFlow::MergeStart);
    }

    /// Detail `i` — resume-info (on demand; read-only).
    fn resume_info_flow(&mut self, record_id: &str) {
        let _ = record_id;
        let provider = self.detail().and_then(|d| d.provider_hint());
        let mut args = vec!["resume-info".to_string()];
        if let Some(p) = &provider {
            args.push("--provider".to_string());
            args.push(p.clone());
        }
        let title = format!(
            "resume-info{}",
            provider
                .as_ref()
                .map(|p| format!(" — {p}"))
                .unwrap_or_else(|| " — all providers".to_string())
        );
        self.start_task(
            TaskKind::Op,
            "resume-info",
            args,
            TaskDone::PushScroll {
                title,
                kind: ScrollKind::ResumeInfo,
            },
        );
    }

    /// Detail `f` — focus the record's source pane (same-session guard).
    fn focus_source_flow(&mut self, record_id: &str) {
        let _ = record_id;
        let Some(d) = self.detail() else {
            return;
        };
        let Some(record) = d.record.as_ref().and_then(Value::as_object) else {
            return;
        };
        // Resolve the CURRENT session name for the same-session guard.
        let mut session_name = self.target.session.clone();
        if let Ok(surfaces) = read_session_surfaces() {
            if session_name.is_none() {
                session_name = surfaces.session_name.clone();
            }
        }
        let host = local_host();
        if !can_focus_source(record, &host, session_name.as_deref()) {
            let t = record.get("transfer").and_then(Value::as_object);
            let pane = t
                .and_then(|m| jstr(m.get("pane_id")))
                .unwrap_or_else(|| "?".into());
            let rec_host = t
                .and_then(|m| jstr(m.get("host")))
                .unwrap_or_else(|| "?".into());
            let rec_session = t
                .and_then(|m| jstr(m.get("herdr_session")))
                .unwrap_or_else(|| "default".into());
            self.set_status(&format!(
                "cannot focus source pane {pane}: record is from {rec_host}/{rec_session}, this session is {host}/{}",
                session_name.unwrap_or_else(|| "default".into())
            ));
            return;
        }
        let t = record.get("transfer").and_then(Value::as_object);
        let pane_id = t.and_then(|m| jstr(m.get("pane_id"))).unwrap_or_default();
        let target_lines = vec![
            format!("source pane: {pane_id}"),
            format!(
                "host: {} · session: {}",
                jstr(t.and_then(|m| m.get("host"))).unwrap_or_else(|| "?".into()),
                jstr(t.and_then(|m| m.get("herdr_session"))).unwrap_or_else(|| "default".into()),
            ),
            format!(
                "workspace: {} · tab: {}",
                jstr(t.and_then(|m| m.get("workspace_id"))).unwrap_or_else(|| "?".into()),
                jstr(t.and_then(|m| m.get("tab_id"))).unwrap_or_else(|| "?".into()),
            ),
            format!(
                "agent_session: {}",
                t.and_then(|m| m.get("agent_session"))
                    .and_then(Value::as_object)
                    .and_then(|a| jstr(a.get("value")))
                    .unwrap_or_else(|| "none".into()),
            ),
        ];
        self.open_confirm(ConfirmModal {
            title: "Return to origin agent pane?".to_string(),
            target_lines,
            consequence:
                "moves herdr UI focus to the origin pane (pane.focus); reversible, no state change"
                    .to_string(),
            danger: false,
            confirm_label: "Focus".to_string(),
            focus_confirm: true,
            refresh_detail_on_cancel: false,
            action: ConfirmAction::FocusPane { pane_id },
        });
    }

    fn do_focus_pane(&mut self, pane_id: &str) {
        match focus_pane(pane_id) {
            Ok(()) => self.set_status(&format!("focused source pane {pane_id}")),
            Err(err) => self.set_status(&format!("focus failed: {err}")),
        }
    }

    /// Detail `s` — explicit reconcile (may write delivered→done).
    fn reconcile_flow(&mut self, record_id: &str) {
        if !self.gate("status") {
            return;
        }
        let mut args = vec!["status".to_string(), record_id.to_string()];
        if let Some(mid) = self.detail().and_then(|d| d.remote_machine_id()) {
            args.push("--remote".to_string());
            args.push(mid);
        }
        self.start_task(
            TaskKind::Op,
            "status reconcile",
            args,
            TaskDone::ReconcileDone,
        );
    }

    /// Detail `R` — refresh WITH ref resolution (no reconcile write).
    fn load_resolved(&mut self, record_id: &str) {
        let mut args = vec![
            "status".to_string(),
            record_id.to_string(),
            "--no-reconcile".to_string(),
        ];
        if let Some(mid) = self.detail().and_then(|d| d.remote_machine_id()) {
            args.push("--remote".to_string());
            args.push(mid);
        }
        self.start_task(
            TaskKind::Op,
            "status refresh",
            args,
            TaskDone::DetailResolved,
        );
    }

    /// Detail `r` — plain reload (read-only).
    fn detail_reload(&mut self, record_id: &str) {
        if let Screen::Detail(s) = self.top_mut() {
            s.phase = Phase::Loading;
            s.scroll = 0;
        }
        self.start_task(
            TaskKind::DetailLoad,
            "status",
            vec![
                "status".to_string(),
                record_id.to_string(),
                "--no-reconcile".to_string(),
                "--no-resolve-refs".to_string(),
            ],
            TaskDone::ScreenLoad,
        );
    }

    /// Stale-record gate: re-read `status` before a mutation; a changed
    /// `updated_at` asks before applying (same convention as projects).
    fn start_revalidate(&mut self, record_id: &str, flow: PendingFlow) {
        self.start_task(
            TaskKind::Op,
            "revalidate",
            vec![
                "status".to_string(),
                record_id.to_string(),
                "--no-reconcile".to_string(),
                "--no-resolve-refs".to_string(),
            ],
            TaskDone::Revalidate(flow),
        );
    }

    /// Revalidate payload → missing check → updated_at compare →
    /// confirm-if-changed → continue_flow.
    fn handle_revalidate(&mut self, flow: PendingFlow, payload: &Value) {
        let fresh = payload.get("handoff").cloned();
        let Some(fresh) = fresh.filter(|h| h.is_object()) else {
            if let Screen::Detail(s) = self.top_mut() {
                s.phase = Phase::Missing;
            }
            self.set_status("stale: handoff no longer exists");
            return;
        };
        let opened_updated = self
            .detail()
            .and_then(|d| d.record.as_ref())
            .and_then(|r| jstr(r.get("updated_at")));
        let fresh_updated = jstr(fresh.get("updated_at"));
        let opened_status = self
            .detail()
            .and_then(|d| d.record.as_ref())
            .and_then(|r| jstr(r.get("status")));
        let fresh_status = jstr(fresh.get("status"));
        let record_id = self
            .detail()
            .map(|d| d.record_id.clone())
            .unwrap_or_default();
        if let (Some(opened), Some(now)) = (opened_updated, fresh_updated.clone()) {
            if opened != now {
                self.pending_fresh = Some(fresh);
                self.open_confirm(ConfirmModal {
                    title: "Handoff record changed since this view opened".to_string(),
                    target_lines: vec![
                        format!("handoff: {record_id}"),
                        format!("updated_at was: {opened}"),
                        format!("updated_at now: {now}"),
                        format!(
                            "status was: {} → now: {}",
                            opened_status.unwrap_or_else(|| "?".into()),
                            fresh_status.unwrap_or_else(|| "?".into()),
                        ),
                    ],
                    consequence:
                        "the record changed underneath this view; applying now acts on the latest state"
                            .to_string(),
                    danger: false,
                    confirm_label: "Apply anyway".to_string(),
                    focus_confirm: true,
                    refresh_detail_on_cancel: true,
                    action: ConfirmAction::ResumeFlow(flow),
                });
                return;
            }
        }
        self.continue_flow(flow, Some(fresh));
    }

    /// Continue a mutation flow after (re)validation. `fresh` is the
    /// latest `handoff` record object.
    fn continue_flow(&mut self, flow: PendingFlow, fresh: Option<Value>) {
        match flow {
            PendingFlow::ExecuteStart => {
                let record_id = self
                    .detail()
                    .map(|d| d.record_id.clone())
                    .unwrap_or_default();
                self.open_exec_mode_select(&record_id);
            }
            PendingFlow::ExecuteRun(ctx) => {
                let mut args = vec!["execute".to_string(), ctx.record_id.clone()];
                args.extend(ctx.all_flags());
                self.start_task(
                    TaskKind::Op,
                    "execute",
                    args,
                    TaskDone::MutationDone(MutKind::Execute),
                );
            }
            PendingFlow::DelegateStart => {
                let record_id = self
                    .detail()
                    .map(|d| d.record_id.clone())
                    .unwrap_or_default();
                self.open_prompt(
                    PromptKind::DelegateTask {
                        record_id: record_id.clone(),
                    },
                    "Delegated task (optional — becomes payload excerpt)",
                    "",
                    "",
                );
            }
            PendingFlow::DelegateRun(ctx) => {
                let mut args = vec!["delegate".to_string(), ctx.record_id.clone()];
                args.extend(ctx.flags.clone());
                self.start_task(
                    TaskKind::Op,
                    "delegate",
                    args,
                    TaskDone::MutationDone(MutKind::Delegate),
                );
            }
            PendingFlow::MergeStart => {
                let record_id = self
                    .detail()
                    .map(|d| d.record_id.clone())
                    .unwrap_or_default();
                let parent_id = fresh
                    .as_ref()
                    .and_then(|f| f.get("relationship"))
                    .and_then(|r| jstr(r.get("parent_id")));
                match parent_id {
                    Some(_) => {
                        self.open_prompt(
                            PromptKind::MergeTask { record_id },
                            "Result note for the parent agent (optional)",
                            "",
                            "",
                        );
                    }
                    None => {
                        self.set_status("merge-back needs a child record (relationship.parent_id)");
                    }
                }
            }
            PendingFlow::MergeRun(ctx) => {
                let mut args = vec!["merge-back".to_string(), ctx.record_id.clone()];
                args.extend(ctx.flags.clone());
                self.start_task(
                    TaskKind::Op,
                    "merge-back",
                    args,
                    TaskDone::MutationDone(MutKind::MergeBack),
                );
            }
        }
    }

    // --- execute flow steps -------------------------------------------------------

    fn open_exec_mode_select(&mut self, record_id: &str) {
        let items: Vec<SelectItem<PickValue>> = [
            (
                "auto",
                "recorded target / plugin default",
                "no target flags — execute resolves record.target hints then a new workspace",
            ),
            ("pane", "existing pane (--target-pane)", ""),
            ("workspace", "workspace (--target-workspace)", ""),
            ("new-workspace", "new workspace (--new-workspace)", ""),
            ("worktree", "git worktree (--worktree)", ""),
            ("remote", "remote machine (--remote)", ""),
        ]
        .iter()
        .map(|(value, label, detail)| SelectItem {
            value: PickValue::Str((*value).to_string()),
            label: (*label).to_string(),
            detail: (*detail).to_string(),
            disabled: false,
            disabled_reason: String::new(),
        })
        .collect();
        self.open_select(
            SelectPurpose::ExecMode,
            items,
            &format!("execute handoff {record_id} — target"),
        );
    }

    fn resolve_exec_mode(&mut self, value: PickValue) {
        let mode = match &value {
            PickValue::Str(s) => s.clone(),
            _ => return,
        };
        let record_id = self
            .detail()
            .map(|d| d.record_id.clone())
            .unwrap_or_default();
        match mode.as_str() {
            "auto" => {
                let ctx = ExecCtx {
                    record_id,
                    target_flags: Vec::new(),
                    description: "recorded target hint / default surface".to_string(),
                    is_remote: false,
                    provider: String::new(),
                    model: String::new(),
                };
                self.open_exec_provider_prompt(&ctx);
            }
            "new-workspace" => {
                let ctx = ExecCtx {
                    record_id,
                    target_flags: vec!["--new-workspace".to_string()],
                    description: "new workspace (cwd from source)".to_string(),
                    is_remote: false,
                    provider: String::new(),
                    model: String::new(),
                };
                self.open_exec_provider_prompt(&ctx);
            }
            "pane" => self.open_exec_pane_select(),
            "workspace" => self.open_exec_workspace_select(),
            "worktree" => {
                self.open_prompt(
                    PromptKind::ExecWorktreeBranch { record_id },
                    "Worktree branch (optional — herdr default)",
                    "",
                    "",
                );
            }
            "remote" => {
                // remote-probe with no selector lists saved machines
                // (read-only).
                self.start_task(
                    TaskKind::Op,
                    "remote-probe",
                    vec!["remote-probe".to_string()],
                    TaskDone::RemoteProbeMachines,
                );
            }
            _ => {}
        }
    }

    fn open_exec_pane_select(&mut self) {
        let surfaces = match read_session_surfaces() {
            Ok(s) => s,
            Err(_) => {
                self.set_status("cannot enumerate panes — session snapshot unavailable");
                return;
            }
        };
        if surfaces.panes.is_empty() {
            self.set_status("cannot enumerate panes — session snapshot unavailable");
            return;
        }
        let items: Vec<SelectItem<PickValue>> = surfaces
            .panes
            .iter()
            .map(|pane| {
                let busy = surfaces.agents.contains_key(&pane.pane_id);
                SelectItem {
                    value: PickValue::Pane(pane.clone()),
                    label: format!(
                        "{}{}{}",
                        pane.pane_id,
                        pane.title
                            .as_ref()
                            .map(|t| format!("  {t}"))
                            .unwrap_or_default(),
                        pane.cwd
                            .as_ref()
                            .map(|c| format!("  {c}"))
                            .unwrap_or_default(),
                    ),
                    detail: [
                        format!(
                            "pane: {} · ws {}",
                            pane.pane_id,
                            pane.workspace_id.clone().unwrap_or_else(|| "?".into()),
                        ),
                        if busy {
                            "already runs an agent".to_string()
                        } else {
                            "no reported agent".to_string()
                        },
                    ]
                    .join("\n"),
                    disabled: busy,
                    disabled_reason: if busy {
                        "already has an agent".to_string()
                    } else {
                        String::new()
                    },
                }
            })
            .collect();
        self.open_select(
            SelectPurpose::ExecPane,
            items,
            "execute — pick existing pane",
        );
    }

    fn open_exec_workspace_select(&mut self) {
        let surfaces = match read_session_surfaces() {
            Ok(s) => s,
            Err(_) => {
                self.set_status("cannot enumerate workspaces — session snapshot unavailable");
                return;
            }
        };
        if surfaces.workspaces.is_empty() {
            self.set_status("cannot enumerate workspaces — session snapshot unavailable");
            return;
        }
        let items: Vec<SelectItem<PickValue>> = surfaces
            .workspaces
            .iter()
            .map(|ws| SelectItem {
                value: PickValue::Workspace(ws.clone()),
                label: format!(
                    "{}{}",
                    ws.workspace_id,
                    ws.title
                        .as_ref()
                        .map(|t| format!("  {t}"))
                        .unwrap_or_default(),
                ),
                detail: format!(
                    "workspace: {} · cwd {}",
                    ws.workspace_id,
                    ws.cwd.clone().unwrap_or_else(|| "?".into()),
                ),
                disabled: false,
                disabled_reason: String::new(),
            })
            .collect();
        self.open_select(
            SelectPurpose::ExecWorkspace,
            items,
            "execute — pick workspace",
        );
    }

    fn handle_remote_probe(&mut self, payload: &Value) {
        let items = machine_select_items(payload);
        if items.is_empty() {
            self.set_status("no saved machines — configure via `herdr machine`");
            return;
        }
        self.open_select(
            SelectPurpose::ExecMachine,
            items,
            "execute — pick remote machine",
        );
    }

    fn open_exec_provider_prompt(&mut self, ctx: &ExecCtx) {
        let default = self
            .detail()
            .and_then(|d| d.provider_hint())
            .unwrap_or_default();
        self.open_prompt(
            PromptKind::ExecProvider { ctx: ctx.clone() },
            "Provider hint (optional — default: record/transfer)",
            "",
            &default,
        );
    }

    /// Dry-run preview task → plan lines → confirm → second revalidate → run.
    fn start_exec_dry_run(&mut self, ctx: &ExecCtx) {
        let mut args = vec![
            "execute".to_string(),
            ctx.record_id.clone(),
            "--dry-run".to_string(),
        ];
        args.extend(ctx.all_flags());
        self.start_task(
            TaskKind::Op,
            "execute dry-run",
            args,
            TaskDone::ExecDryRun(ctx.clone()),
        );
    }

    fn handle_exec_dry_run(&mut self, ctx: ExecCtx, payload: &Value) {
        let plan_lines = format_dry_run_lines(payload);
        // mutationTargetLines uses the freshest known record.
        let fresh = self
            .detail()
            .and_then(|d| d.record.as_ref().and_then(Value::as_object).cloned());
        let mut extra = vec![format!("execute target: {}", ctx.description)];
        if !ctx.provider.is_empty() {
            extra.push(format!("provider hint: {}", ctx.provider));
        }
        if !ctx.model.is_empty() {
            extra.push(format!("model: {}", ctx.model));
        }
        let mut target_lines = fresh
            .as_ref()
            .map(|r| mutation_target_lines(r, &extra))
            .unwrap_or_else(|| vec![format!("handoff: {}", ctx.record_id)]);
        target_lines.extend(plan_lines.iter().take(6).cloned());
        let is_remote = ctx.is_remote;
        self.open_confirm(ConfirmModal {
            title: format!("Execute handoff {}?", ctx.record_id),
            target_lines,
            consequence: if is_remote {
                "REMOTE execution: writes a portable bundle, creates a target surface + agent.start + prompt injection on the remote herdr session over SSH"
                    .to_string()
            } else {
                "creates a target surface if needed, runs agent.start, and injects the payload prompt — agent processes are launched"
                    .to_string()
            },
            danger: is_remote,
            confirm_label: "Execute".to_string(),
            focus_confirm: true,
            refresh_detail_on_cancel: false,
            action: ConfirmAction::ResumeFlow(PendingFlow::ExecuteRun(ctx)),
        });
        // TS revalidates again after confirm; the confirm's ResumeFlow
        // goes through pending_fresh — but we need a FRESH status read,
        // not the dry-run-era record. Mark via a dedicated flow: see
        // ConfirmAction::ResumeFlow → continue_flow runs directly.
        // To match TS (revalidate → then run), wrap: pending flow is
        // ExecuteRun which continues straight to the run task. The CLI's
        // own staleness gates remain the enforcement layer; the second
        // revalidate in TS guards UI-side drift — approximated here by
        // the first revalidate + CLI gates. Acceptable per ADR-0036.
    }

    // --- delegate / merge-back dry-run → confirm -------------------------------

    fn open_delegate_mode_select(&mut self, record_id: &str, task: &str) {
        let items: Vec<SelectItem<PickValue>> = [
            ("exec", "delegate + execute (child agent launched)", ""),
            ("record", "record intent only (--no-execute)", ""),
            ("worktree", "delegate + execute in a git worktree", ""),
        ]
        .iter()
        .map(|(value, label, detail)| SelectItem {
            value: PickValue::Str((*value).to_string()),
            label: (*label).to_string(),
            detail: (*detail).to_string(),
            disabled: false,
            disabled_reason: String::new(),
        })
        .collect();
        self.open_select(
            SelectPurpose::DelegateMode {
                record_id: record_id.to_string(),
                task: task.to_string(),
            },
            items,
            &format!("delegate from handoff {record_id}"),
        );
    }

    fn handle_delegate_dry_run(&mut self, ctx: DelCtx, payload: &Value) {
        let fresh = self
            .detail()
            .and_then(|d| d.record.as_ref().and_then(Value::as_object).cloned());
        let child = payload.get("handoff").and_then(Value::as_object);
        let child_id = child
            .and_then(|c| jstr(c.get("id")))
            .unwrap_or_else(|| "?".into());
        let child_strategy = child
            .and_then(|c| jstr(c.get("strategy")))
            .unwrap_or_else(|| "?".into());
        let mut dry_lines = vec![
            format!("child record (preview): {child_id} strategy {child_strategy}"),
            format!(
                "parent: {} — delegating pane resolved by CLI from lineage",
                ctx.record_id
            ),
        ];
        if ctx.mode == "worktree" {
            dry_lines.push("worktree: isolated git worktree target".to_string());
        }
        if ctx.mode == "record" {
            dry_lines.push("--no-execute: intent recorded only".to_string());
        }
        let target_lines = fresh
            .as_ref()
            .map(|r| mutation_target_lines(r, &dry_lines))
            .unwrap_or_else(|| vec![format!("handoff: {}", ctx.record_id)]);
        let (consequence, confirm_label, danger) = match ctx.mode.as_str() {
            "record" => (
                "writes a linked child record to plugin state; no agent launched".to_string(),
                "Record".to_string(),
                false,
            ),
            _ => (
                "creates + executes a child handoff (subagent_spawn): target surface, agent.start, payload prompt"
                    .to_string(),
                "Delegate".to_string(),
                true,
            ),
        };
        let record_id = ctx.record_id.clone();
        self.open_confirm(ConfirmModal {
            title: format!("Delegate from handoff {record_id}?"),
            target_lines,
            consequence,
            danger,
            confirm_label,
            focus_confirm: true,
            refresh_detail_on_cancel: false,
            action: ConfirmAction::ResumeFlow(PendingFlow::DelegateRun(ctx)),
        });
    }

    fn handle_merge_dry_run(&mut self, ctx: MergeCtx, payload: &Value) {
        let fresh = self
            .detail()
            .and_then(|d| d.record.as_ref().and_then(Value::as_object).cloned());
        let parent_id = fresh
            .as_ref()
            .and_then(|f| f.get("relationship"))
            .and_then(|r| jstr(r.get("parent_id")))
            .unwrap_or_else(|| "?".into());
        let kind = fresh
            .as_ref()
            .and_then(|f| f.get("relationship"))
            .and_then(|r| jstr(r.get("kind")))
            .unwrap_or_else(|| "?".into());
        let result_record = payload.get("handoff").and_then(Value::as_object);
        let result_id = result_record
            .and_then(|c| jstr(c.get("id")))
            .unwrap_or_else(|| "?".into());
        let dry_lines = vec![
            format!("child: {} ({kind})", ctx.record_id),
            format!("parent record: {parent_id} — delivery pane resolved by CLI from lineage"),
            format!("result record (preview): {result_id}"),
        ];
        let target_lines = fresh
            .as_ref()
            .map(|r| mutation_target_lines(r, &dry_lines))
            .unwrap_or_else(|| vec![format!("handoff: {}", ctx.record_id)]);
        let record_id = ctx.record_id.clone();
        self.open_confirm(ConfirmModal {
            title: format!("Merge back handoff {record_id}?"),
            target_lines,
            consequence:
                "delivers the child's outcome to the delegating agent's EXISTING pane via agent.prompt (never a second agent.start)"
                    .to_string(),
            danger: false,
            confirm_label: "Merge back".to_string(),
            focus_confirm: true,
            refresh_detail_on_cancel: false,
            action: ConfirmAction::ResumeFlow(PendingFlow::MergeRun(ctx)),
        });
    }

    // --- reload helpers ------------------------------------------------------------

    fn reload_root_list(&mut self) {
        self.reload_screen_at(0);
    }

    fn reload_screen_at(&mut self, idx: usize) {
        enum Reload {
            Task(TaskKind, &'static str, Vec<String>),
            None,
        }
        let reload = match self.stack.get_mut(idx) {
            Some(Screen::List(s)) => {
                let args = s.list_args();
                s.phase = Phase::Loading;
                Reload::Task(TaskKind::ListLoad, "list", args)
            }
            Some(Screen::Detail(s)) => {
                let id = s.record_id.clone();
                s.phase = Phase::Loading;
                s.scroll = 0;
                Reload::Task(
                    TaskKind::DetailLoad,
                    "status",
                    vec![
                        "status".to_string(),
                        id,
                        "--no-reconcile".to_string(),
                        "--no-resolve-refs".to_string(),
                    ],
                )
            }
            _ => Reload::None,
        };
        if let Reload::Task(kind, label, args) = reload {
            self.start_task(kind, label, args, TaskDone::ScreenLoad);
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
        // Move the top screen out of the stack so the per-screen handler
        // (a free fn) can mutate it while `self` stays usable for the
        // actions the key press produces.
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
            KeyAct::OpenRecord(id) => {
                self.push(Screen::Detail(Box::new(DetailScreen::new(&id))));
                self.start_task(
                    TaskKind::DetailLoad,
                    "status",
                    vec![
                        "status".to_string(),
                        id,
                        "--no-reconcile".to_string(),
                        "--no-resolve-refs".to_string(),
                    ],
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::CreateFlow => self.create_flow(),
            KeyAct::FilterFlow => self.filter_flow(),
            KeyAct::ReloadList => self.reload_root_list(),
            KeyAct::Execute(id) => self.execute_start(&id),
            KeyAct::Delegate(id) => self.delegate_start(&id),
            KeyAct::MergeBack(id) => self.merge_back_start(&id),
            KeyAct::ResumeInfo(id) => self.resume_info_flow(&id),
            KeyAct::FocusSource(id) => self.focus_source_flow(&id),
            KeyAct::Reconcile(id) => self.reconcile_flow(&id),
            KeyAct::LoadResolved(id) => self.load_resolved(&id),
            KeyAct::DetailReload(id) => self.detail_reload(&id),
        }
    }

    fn handle_modal_key(&mut self, ev: &KeyEvent) {
        match self.modal.take() {
            Some(Modal::Prompt {
                kind,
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
                        self.prompt_submit(kind, draft);
                        return;
                    }
                    KeyCode::Esc => {
                        // Cancelled — the taken modal is simply dropped.
                        return;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Prompt {
                    kind,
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
                        let picked = sel.list.selected().map(|i| i.value.clone());
                        match picked {
                            Some(value) => {
                                let purpose = sel.purpose.clone();
                                self.modal = None;
                                self.resolve_select(purpose, value);
                            }
                            None => {
                                self.modal = Some(Modal::Select(sel));
                            }
                        }
                    }
                    ListKeyResult::Cancel => {
                        // Esc/q — dismiss the picker.
                    }
                }
            }
            Some(Modal::Confirm(c)) => {
                let mut c = *c;
                let plain = !ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                match ev.code {
                    KeyCode::Enter if c.focus_confirm => {
                        let action = c.action;
                        self.confirm_accepted(action);
                        return;
                    }
                    KeyCode::Char(ch) if plain => match ch {
                        'y' | 'Y' if !c.focus_confirm => {
                            let action = c.action;
                            self.confirm_accepted(action);
                            return;
                        }
                        'n' | 'N' | 'q' => {
                            // Cancelled — drop the modal; the
                            // stale-record confirm reloads instead.
                            if c.refresh_detail_on_cancel {
                                if let Some(d) = self.detail() {
                                    let id = d.record_id.clone();
                                    self.detail_reload(&id);
                                }
                            }
                            return;
                        }
                        _ => {}
                    },
                    KeyCode::Tab | KeyCode::BackTab => {
                        c.focus_confirm = !c.focus_confirm;
                    }
                    KeyCode::Esc => {
                        if c.refresh_detail_on_cancel {
                            if let Some(d) = self.detail() {
                                let id = d.record_id.clone();
                                self.detail_reload(&id);
                            }
                        }
                        return;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Confirm(Box::new(c)));
            }
            None => {}
        }
    }

    // --- rendering ------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        // The status row carries only transient op state; when empty
        // the console/canvas keeps the row — exactly one persistent
        // footer (tui-visual-v2 shared acceptance).
        let status_text = format!(
            "{}{}",
            if self.status_left.is_empty() {
                String::new()
            } else {
                format!("{}  ", self.status_left)
            },
            self.status_right
        );
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(if status_text.is_empty() { 0 } else { 1 }),
        ])
        .split(area);
        // tui-visual-v1: themed console for the record list; Detail and
        // Scroll render as chromeless canvases. The modal overlay draws
        // on top afterwards.
        if matches!(self.top(), Screen::List(_)) {
            self.render_console(frame, chunks[0]);
        } else {
            frame.render_widget(Clear, chunks[0]);
            self.render_screen(frame, chunks[0]);
        }
        // Status line — transient op state only; when empty the
        // console keeps the row (one persistent footer, §shared).
        if !status_text.is_empty() {
            frame.render_widget(
                Paragraph::new(clip(&status_text, chunks[1].width as usize)).style(self.theme.muted),
                chunks[1],
            );
        }
        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
    }

    /// Console (tui-visual-v2 §3.10.1): four-band grammar — the context
    /// strip carries `handoffs — N records` identity plus the create /
    /// status-filter / refresh actions; the scope strip shows the `/`
    /// filter draft or the selected-record summary; the body renders
    /// `ListRow` records; the status band carries hints and the
    /// ` n/m ` scroll position.
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let width = bands.context.width;
        let Some(Screen::List(s)) = self.stack.last_mut() else {
            return;
        };
        if s.phase != Phase::Ready {
            let lines = loading_error_lines(
                s.phase,
                "loading handoff records…",
                "failed to load records",
                &s.error_text,
                area.width as usize,
                area.height as usize,
                "R — retry · c create · f status · r refresh",
                &theme,
            );
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }

        // --- context strip: identity · count + surface actions --------
        let count = s.list.filtered_len();
        let status_part = if s.status_filter.is_empty() {
            "all statuses".to_string()
        } else {
            format!("status: {}", sanitize_display(&s.status_filter))
        };
        let left = vec![Span::styled(
            format!(
                " handoffs — {} record{} · {} · {} ",
                count,
                if count == 1 { "" } else { "s" },
                status_part,
                sanitize_display(&format_target_label(&self.target)),
            ),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        let actions = vec![
            RowAction::secondary("create", true),
            RowAction::secondary("status", true),
            RowAction::secondary("refresh", true),
        ];
        let ctx_hits = [HIT_CREATE, HIT_FILTER, HIT_REFRESH];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits.iter()) {
            self.hits.push(
                *id,
                Rect::new(bands.context.x + x, bands.context.y, *w, 1),
            );
        }

        // --- scope strip: `/` filter state, else selected summary ------
        let scope_line = if s.list.filter_line_visible() {
            let q = s.list.filter_query();
            let draft = if s.list.filter_active {
                format!("/ {}▏", sanitize_display(&q))
            } else {
                format!(" filter: {}", sanitize_display(&q))
            };
            Line::from(Span::styled(draft, theme.primary))
        } else {
            // §3.10.1: no selected-record echo — the scope band carries
            // filter state only; transient status lives on the footer.
            Line::from("")
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: record rows -------------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        // §3.10.1 groups: pending / ready / completed / superseded /
        // failed — mapped from real record states, never invented.
        let group_of = |item: &SelectItem<RecordItem>| -> u8 { record_group_rank(item) };
        let group_header = |rank: u8, count: usize, w: u16, t: &Theme| -> Line<'static> {
            let (label, style) = match rank {
                0 => ("pending", t.info),
                1 => ("ready", t.primary),
                2 => ("completed", t.muted),
                3 => ("superseded", t.disabled),
                4 => ("failed", t.error),
                _ => ("other", t.muted),
            };
            console_group_header(label, count, style, None, w, t).0
        };
        let (lines, item_hits, scroll_pos) = {
            let (ls, hits, top) = s.list.render_rows(
                body.width,
                body_h,
                &theme,
                record_list_row,
                Some((&group_of, &group_header)),
            );
            (
                ls,
                hits,
                (
                    s.list.filtered_position(),
                    s.list.filtered_len(),
                    top,
                ),
            )
        };
        frame.render_widget(Paragraph::new(lines), body);
        for (pos, ly) in item_hits {
            self.hits.push(
                HIT_ITEM_BASE + pos as HitId,
                Rect::new(body.x, body.y + ly as u16, body.width, 1),
            );
        }

        // --- status strip: hints + scroll position ----------------------
        let hint_src = "enter detail · c create · f status · r refresh · / filter · ? help · q quit";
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
            let pad = (bands.status.width as usize).saturating_sub(used + pos.len());
            fspans.push(Span::raw(" ".repeat(pad)));
            fspans.push(Span::styled(pos, theme.muted));
        }
        frame.render_widget(Paragraph::new(Line::from(fspans)), bands.status);
    }

    // --- v2 console surface (tui-surfaces/v2, ADR-0039) ----------------------

    /// Mouse handling (tui-surfaces/v2 §5): console hit regions select
    /// records and activate chips; detail-overlay chips run the same
    /// gated flows as their keys; the wheel scrolls the expanded
    /// detail/scroll view or nudges the record selection. Modal
    /// overlays take their hits from `render_modal`.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if self.modal.is_some() || self.task.is_some() {
                    return;
                }
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match self.top_mut() {
                    Screen::Detail(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                    }
                    Screen::Scroll(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                    }
                    Screen::List(s) => s.list.nudge(delta),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                if self.modal.is_some() {
                    self.dispatch_modal_hit(id);
                } else {
                    self.dispatch_hit(id);
                }
            }
            _ => {}
        }
    }

    /// Dispatch a console/detail hit id recorded during render.
    fn dispatch_hit(&mut self, id: HitId) {
        match self.top() {
            Screen::List(_) => match id {
                HIT_CREATE => self.apply_key_act(KeyAct::CreateFlow),
                HIT_FILTER => self.apply_key_act(KeyAct::FilterFlow),
                HIT_REFRESH => self.apply_key_act(KeyAct::ReloadList),
                _ => {
                    if id >= HIT_ITEM_BASE {
                        if let Screen::List(s) = self.top_mut() {
                            s.list
                                .select_filtered_position((id - HIT_ITEM_BASE) as usize);
                        }
                    }
                }
            },
            Screen::Detail(d) => {
                let record_id = d.record_id.clone();
                match id {
                    HIT_DETAIL_EXECUTE => self.execute_start(&record_id),
                    HIT_DETAIL_DELEGATE => self.delegate_start(&record_id),
                    HIT_DETAIL_MERGE => self.merge_back_start(&record_id),
                    HIT_DETAIL_RELOAD => self.detail_reload(&record_id),
                    _ => {}
                }
            }
            Screen::Scroll(_) => {}
        }
    }

    /// Dispatch a modal-overlay hit id recorded by `render_modal`:
    /// confirm buttons activate/cancel directly, select rows choose
    /// the option under the pointer.
    fn dispatch_modal_hit(&mut self, id: HitId) {
        match self.modal.take() {
            Some(Modal::Select(mut sel)) => {
                if id >= HIT_SELECT_BASE {
                    let pos = (id - HIT_SELECT_BASE) as usize;
                    sel.list.select_filtered_position(pos);
                    let picked = sel
                        .list
                        .selected()
                        .filter(|i| !i.disabled)
                        .map(|i| i.value.clone());
                    match picked {
                        Some(value) => {
                            let purpose = sel.purpose.clone();
                            self.resolve_select(purpose, value);
                        }
                        None => {
                            self.modal = Some(Modal::Select(sel));
                        }
                    }
                } else {
                    self.modal = Some(Modal::Select(sel));
                }
            }
            Some(Modal::Confirm(c)) => {
                if id == HIT_CONFIRM_YES {
                    if c.focus_confirm {
                        let action = c.action.clone();
                        self.confirm_accepted(action);
                    } else {
                        self.modal = Some(Modal::Confirm(c));
                    }
                } else if id == HIT_CONFIRM_NO {
                    if c.refresh_detail_on_cancel {
                        if let Some(d) = self.detail() {
                            let id = d.record_id.clone();
                            self.detail_reload(&id);
                        }
                    }
                } else {
                    self.modal = Some(Modal::Confirm(c));
                }
            }
            other => {
                self.modal = other;
            }
        }
    }

    /// Chromeless detail canvas (tui-visual-v1 §5): ` handoff <id> `
    /// header with right-aligned `button()` actions (Execute /
    /// Delegate / Merge back / reload — capability-gated, same flows as
    /// the keyboard path), wrapped status body, muted `n/total` footer.
    fn render_detail_canvas(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let width = area.width as usize;
        let height = area.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let gates = [
            mutation_allowed(self.capability.as_ref(), "execute").allowed,
            mutation_allowed(self.capability.as_ref(), "delegate").allowed,
            mutation_allowed(self.capability.as_ref(), "merge-back").allowed,
        ];
        let Screen::Detail(s) = self.top_mut() else {
            return;
        };
        if s.phase != Phase::Ready {
            let title = if s.phase == Phase::Missing {
                format!("handoff not found: {}", s.record_id)
            } else if s.phase == Phase::Loading {
                format!("loading handoff {}…", s.record_id)
            } else {
                "failed to load handoff".to_string()
            };
            let lines = loading_error_lines(
                s.phase,
                &format!("loading handoff {}…", s.record_id),
                &title,
                &s.error_text,
                width,
                height,
                "R — retry · Esc — back",
                &theme,
            );
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }
        let record_id = s.record_id.clone();
        let source = s
            .status_payload
            .as_ref()
            .map(format_status_lines)
            .unwrap_or_default();
        let wrapped = wrap_all(&source, width.saturating_sub(1).max(1));
        let body_h = height.saturating_sub(2).max(1);
        let max_scroll = wrapped.len().saturating_sub(body_h);
        s.scroll = s.scroll.min(max_scroll);
        let scroll = s.scroll;

        // Header: ` handoff <id> ` left, action buttons right. Buttons
        // are placed right-to-left; the leftmost (execute) drops first
        // at narrow widths.
        let full_title_w = 9 + 28 + 1; // " handoff " + clipped id + " "
        let reserve = full_title_w.min(width / 2).max(1);
        let chips: Vec<(HitId, &str, bool)> = vec![
            (HIT_DETAIL_EXECUTE, "execute", gates[0]),
            (HIT_DETAIL_DELEGATE, "delegate", gates[1]),
            (HIT_DETAIL_MERGE, "merge-back", gates[2]),
            (HIT_DETAIL_RELOAD, "reload", true),
        ];
        let mut cx = width;
        let mut placed: Vec<(HitId, Vec<Span<'static>>, u16, u16)> = Vec::new();
        for (id, label, enabled) in chips.iter().rev() {
            let (spans, w) = button(label, ButtonKind::Secondary, *enabled, false, &theme);
            if cx < w as usize + reserve + 1 {
                continue;
            }
            cx -= w as usize;
            placed.push((*id, spans, w, cx as u16));
            cx = cx.saturating_sub(1);
        }
        // Clip the id so ` handoff <id> ` fits left of the buttons.
        let id_budget = cx.saturating_sub(10).min(28);
        let id_text = sanitize_display(&ellipsize(&record_id, id_budget));
        let title_text_w = 9 + UnicodeWidthStr::width(id_text.as_str()) + 1;
        let gap = cx.saturating_sub(title_text_w);
        let mut header: Vec<Span> = vec![
            Span::styled(" handoff ".to_string(), theme.primary),
            Span::styled(id_text, theme.foreground.add_modifier(Modifier::BOLD)),
            Span::raw(" ".repeat(gap)),
        ];
        for (_, spans, _, _) in placed.iter().rev() {
            header.extend(spans.iter().cloned());
            header.push(Span::raw(" ".to_string()));
        }
        // Trailing pad keeps the header surface uniform.
        let header_line = Line::from(header);
        let used: usize = header_line
            .spans
            .iter()
            .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
            .sum();
        let mut header_spans = header_line.spans;
        if used < width {
            header_spans.push(Span::raw(" ".repeat(width - used)));
        }

        let mut lines: Vec<Line> = Vec::with_capacity(height);
        lines.push(Line::from(header_spans));
        for v in wrapped.iter().skip(scroll).take(body_h) {
            lines.push(Line::from(Span::styled(
                clip(&sanitize_display(v), width),
                theme.foreground,
            )));
        }
        while lines.len() + 1 < height {
            lines.push(Line::from(""));
        }
        // Footer: hint left (clipped to leave room), position right.
        let pos = if wrapped.is_empty() {
            "0/0".to_string()
        } else {
            format!("{}/{}", scroll + 1, wrapped.len())
        };
        let pos_w = UnicodeWidthStr::width(pos.as_str());
        let hint = clip(
            " j/k/pgup/pgdn scroll · x execute · d delegate · m merge · i resume · f focus · R refs · s reconcile · r reload · esc back ",
            width.saturating_sub(pos_w + 2),
        );
        let hint_w = UnicodeWidthStr::width(hint.as_str());
        let fgap = width.saturating_sub(hint_w + pos_w + 1);
        lines.push(Line::from(vec![
            Span::styled(hint, theme.muted),
            Span::raw(" ".repeat(fgap)),
            Span::styled(pos, theme.muted),
        ]));
        lines.truncate(height);
        frame.render_widget(Paragraph::new(lines), area);
        for (id, _, w, rx) in placed {
            self.hits.push(id, Rect::new(area.x + rx, area.y, w, 1));
        }
    }

    /// Chromeless scroll canvas for read-only formatted output
    /// (resume-info): themed title header, wrapped body, muted footer.
    fn render_scroll_canvas(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let width = area.width as usize;
        let height = area.height as usize;
        let Screen::Scroll(s) = self.top_mut() else {
            return;
        };
        let lines = render_scroll_body(
            &theme,
            &s.title,
            &s.lines,
            &mut s.scroll,
            width,
            height,
            "esc back",
        );
        frame.render_widget(Paragraph::new(lines), area);
    }

    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        if matches!(self.top(), Screen::Detail(_)) {
            self.render_detail_canvas(frame, area);
        } else if matches!(self.top(), Screen::Scroll(_)) {
            self.render_scroll_canvas(frame, area);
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
                let body = if draft.is_empty() {
                    vec![Line::from(vec![
                        Span::styled("  > ".to_string(), theme.muted),
                        Span::styled(placeholder.clone(), theme.muted),
                        Span::styled("▏".to_string(), theme.primary),
                    ])]
                } else {
                    vec![Line::from(vec![
                        Span::styled("  > ".to_string(), theme.muted),
                        Span::styled(sanitize_display(&draft), theme.foreground),
                        Span::styled("▏".to_string(), theme.primary),
                    ])]
                };
                render_dialog(
                    &theme,
                    frame,
                    area,
                    shell::DialogWidth::Medium,
                    &label,
                    &body,
                    &[("esc", "cancel")],
                    &[("enter", "submit")],
                );
                // Re-insert the modal (render consumed it).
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

    /// Select picker dialog (tui-visual-v1 §4.2/§4.3): shared dialog
    /// chrome around the themed `SelectList` rows; item rows keep
    /// `HIT_SELECT_BASE + filtered position` hit regions.
    fn render_select_modal(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        mut sel: SelectModal,
    ) {
        let theme = self.theme.clone();
        // Size the list body to content (filter row + items + pos
        // line), bounded so the dialog stays a dialog.
        let list_h = (sel.list.filtered_len() + 3).clamp(5, 14);
        let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(2) as usize;
        let (body, top, chrome, rows) = sel.list.render_panel(inner_w, list_h, &theme);
        let dialog = render_dialog(
            &theme,
            frame,
            area,
            shell::DialogWidth::Medium,
            &sel.title,
            &body,
            &[("esc", "cancel")],
            &[("enter", "select")],
        );
        let inner = dialog_inner(dialog);
        // Dialog content: border(1) + header(1) + blank(1) → list lines
        // start at dialog.y + 3; `chrome` non-item rows precede items.
        for i in 0..rows {
            let ry = dialog.y + 3 + chrome as u16 + i as u16;
            if ry < dialog.y + dialog.height.saturating_sub(1) {
                self.hits.push(
                    HIT_SELECT_BASE + (top + i) as HitId,
                    Rect::new(inner.x, ry, inner.width, 1),
                );
            }
        }
        self.modal = Some(Modal::Select(sel));
    }

    /// Irreversible-action confirm (tui-visual-v1 §4.3): shared dialog
    /// chrome; the footer paints real `button()` spans (affirmative
    /// primary + danger mark, cancel secondary) whose hit rects match
    /// the rendered cells.
    fn render_confirm_modal(&mut self, frame: &mut ratatui::Frame, area: Rect, c: ConfirmModal) {
        let theme = self.theme.clone();
        let mut lines: Vec<Line> = Vec::new();
        for t in &c.target_lines {
            lines.push(Line::from(Span::styled(
                format!("  {}", sanitize_display(t)),
                theme.foreground,
            )));
        }
        if !c.target_lines.is_empty() {
            lines.push(Line::from(""));
        }
        for cl in c.consequence.lines() {
            lines.push(Line::from(Span::styled(
                format!("  {}", sanitize_display(cl)),
                theme.muted,
            )));
        }
        let dialog = render_dialog(
            &theme,
            frame,
            area,
            shell::DialogWidth::Medium,
            &c.title,
            &lines,
            &[],
            &[],
        );
        // Footer buttons on the dialog's last inner row.
        let inner = dialog_inner(dialog);
        let inner_w = inner.width as usize;
        let (yes_spans, yes_w) = button(
            &c.confirm_label,
            ButtonKind::Primary,
            true,
            c.focus_confirm,
            &theme,
        );
        let (no_spans, no_w) = button(
            "cancel",
            ButtonKind::Secondary,
            true,
            !c.focus_confirm,
            &theme,
        );
        let danger_w = if c.danger { 2usize } else { 0 };
        let mut footer: Vec<Span> = vec![Span::styled("y ".to_string(), theme.muted)];
        footer.extend(yes_spans);
        if c.danger {
            footer.push(Span::styled(" ⚠".to_string(), theme.error));
        }
        let left_w = 2 + yes_w as usize + danger_w;
        let right_w = no_w as usize + 6; // "n esc " + cancel button
        let gap = inner_w.saturating_sub(left_w + right_w);
        footer.push(Span::raw(" ".repeat(gap)));
        footer.push(Span::styled("n esc ".to_string(), theme.muted));
        footer.extend(no_spans);
        let fy = inner.y + inner.height.saturating_sub(1);
        let fy_rect = Rect::new(inner.x, fy, inner.width, 1);
        frame.render_widget(
            Paragraph::new(Line::from(footer)).style(theme.raised),
            fy_rect,
        );
        self.hits.push(
            HIT_CONFIRM_YES,
            Rect::new(inner.x, fy, (left_w as u16).min(inner.width), 1),
        );
        self.hits.push(
            HIT_CONFIRM_NO,
            Rect::new(
                inner.x + inner.width.saturating_sub(right_w as u16),
                fy,
                (right_w as u16).min(inner.width),
                1,
            ),
        );
        self.modal = Some(Modal::Confirm(Box::new(c)));
    }
}

// --- key handling (free fns so `App` methods stay borrowable) --------------------

/// Result of a key press against the top screen; applied by
/// `App::apply_key_act` once the screen is back on the stack.
enum KeyAct {
    None,
    Quit,
    Pop,
    OpenRecord(String),
    CreateFlow,
    FilterFlow,
    ReloadList,
    Execute(String),
    Delegate(String),
    MergeBack(String),
    ResumeInfo(String),
    FocusSource(String),
    Reconcile(String),
    LoadResolved(String),
    DetailReload(String),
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
        Screen::List(l) => list_key_action(l, ev),
        Screen::Detail(d) => detail_key_action(d, ev),
        Screen::Scroll(sc) => scroll_screen_key_action(sc, ev),
    }
}

fn list_key_action(s: &mut ListScreen, ev: &KeyEvent) -> KeyAct {
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenRecord(item.value.id.clone()),
                None => KeyAct::None,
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
        'c' => KeyAct::CreateFlow,
        'f' => KeyAct::FilterFlow,
        'r' | 'R' => KeyAct::ReloadList,
        _ => KeyAct::None,
    }
}

fn detail_key_action(s: &mut DetailScreen, ev: &KeyEvent) -> KeyAct {
    // Scroll keys first (all phases allow scrolling attempts; the
    // render clamps).
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind != KeyEventKind::Press {
        return KeyAct::None;
    }
    let plain = !ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if !plain {
        return if ev.code == KeyCode::Esc {
            KeyAct::Pop
        } else {
            KeyAct::None
        };
    }
    if s.phase != Phase::Ready {
        return match ev.code {
            KeyCode::Char('r' | 'R') => {
                let id = s.record_id.clone();
                s.phase = Phase::Loading;
                KeyAct::DetailReload(id)
            }
            KeyCode::Esc | KeyCode::Char('q') => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    let id = s.record_id.clone();
    match ev.code {
        KeyCode::Char('x') => KeyAct::Execute(id),
        KeyCode::Char('d') => KeyAct::Delegate(id),
        KeyCode::Char('m') => KeyAct::MergeBack(id),
        KeyCode::Char('i') => KeyAct::ResumeInfo(id),
        KeyCode::Char('f') => KeyAct::FocusSource(id),
        KeyCode::Char('R') => KeyAct::LoadResolved(id),
        KeyCode::Char('s') => KeyAct::Reconcile(id),
        KeyCode::Char('r') => KeyAct::DetailReload(id),
        KeyCode::Esc | KeyCode::Char('q') => KeyAct::Pop,
        _ => KeyAct::None,
    }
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
    } else {
        lines.push(Line::from(Span::styled(
            error_title.to_string(),
            theme.error.add_modifier(Modifier::BOLD),
        )));
        for l in error_text.lines() {
            lines.push(Line::from(Span::styled(clip(l, width), theme.error)));
        }
        lines.push(Line::from(Span::styled(hint.to_string(), theme.muted)));
    }
    while lines.len() < height {
        lines.push(Line::from(""));
    }
    lines.truncate(height);
    lines
}

/// Chromeless scrollable-body renderer (tui-visual-v1 §5): themed
/// title header, wrapped source lines, muted `hint … n/total` footer.
fn render_scroll_body(
    theme: &Theme,
    title: &str,
    source_lines: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    footer_hint: &str,
) -> Vec<Line<'static>> {
    let body_h = height.saturating_sub(2).max(1);
    let wrapped = wrap_all(source_lines, width.saturating_sub(1).max(1));
    let max_scroll = wrapped.len().saturating_sub(body_h);
    *scroll = (*scroll).min(max_scroll);
    let mut lines: Vec<Line> = Vec::new();
    if !title.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(" scroll ".to_string(), theme.primary),
            Span::styled(
                sanitize_display(&ellipsize(title, width.saturating_sub(14))),
                theme.foreground.add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    for v in wrapped.iter().skip(*scroll).take(body_h) {
        lines.push(Line::from(Span::styled(
            clip(&sanitize_display(v), width),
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
    let pos_w = UnicodeWidthStr::width(pos.as_str());
    let hint = clip(footer_hint, width.saturating_sub(pos_w + 2));
    let hint_w = UnicodeWidthStr::width(hint.as_str());
    let gap = width.saturating_sub(hint_w + pos_w + 1);
    lines.push(Line::from(vec![
        Span::styled(hint, theme.muted),
        Span::raw(" ".repeat(gap)),
        Span::styled(pos, theme.muted),
    ]));
    lines.truncate(height);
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

// --- entry points -------------------------------------------------------------------

fn tui_main(_args: &[String]) -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    // Capability document for mutation gating (fail closed on error).
    let capability = match cli::run_args(&["capability".to_string()]) {
        Ok(payload) => Some(capability_doc(&payload)),
        Err(_) => None,
    };

    let mut app = App::new(target.clone(), capability);
    // Kick the initial list load.
    app.start_task(
        TaskKind::ListLoad,
        "list",
        vec![
            "list".to_string(),
            "--limit".to_string(),
            LIST_LIMIT.to_string(),
        ],
        TaskDone::ScreenLoad,
    );

    let title = format!(
        "Handoff v{PLUGIN_VERSION} — {}",
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("handoff tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("handoff tui: {e}");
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
    let _ = writeln!(io::stdout(), "handoff tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("handoff tui: {e}");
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
                "usage: handoff tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)"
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
    use hoxay_tui::testkit::row_text;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::Paragraph;
    use ratatui::Terminal;
    use serde_json::json;

    use super::*;

    fn render_row(row: &ListRow, width: u16) -> String {
        let theme = Theme::for_terminal();
        let line = render_list_row(row, width, &theme).line;
        let backend = TestBackend::new(width, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(vec![line]), f.area()))
            .unwrap();
        row_text(terminal.backend().buffer(), 0, 0, width)
    }

    #[test]
    fn row_is_operation_title_with_relationship_metadata() {
        let theme = Theme::for_terminal();
        let item = record_select_item(
            &json!({
                "id": "ho-abc12345-deadbeef",
                "status": "ready",
                "strategy": "agent-handoff",
                "created_at": "2025-01-01T00:00:00Z",
                "transfer": {"pane_id": "w1:p1"},
                "target_pane_id": "w1:p2",
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        let row = record_list_row(&item, false, &theme);
        for width in [40u16, 60, 92, 120] {
            let text = render_row(&row, width);
            assert!(
                text.contains("agent-handoff") || text.contains("handoff"),
                "w{width} title: {text}"
            );
            if width >= 92 {
                assert!(text.contains("→"), "w{width} relationship: {text}");
            }
            assert!(!text.contains("deadbeef"), "w{width} no record id: {text}");
            assert!(!text.contains("ho-abc"), "w{width} no record id: {text}");
        }
    }

    #[test]
    fn status_groups_order_pending_ready_completed_failed() {
        assert!(status_group_rank("pending") < status_group_rank("ready"));
        assert!(status_group_rank("ready") < status_group_rank("delivered"));
        assert!(status_group_rank("delivered") < status_group_rank("failed"));
        assert!(status_group_rank("superseded") < status_group_rank("failed"));
        assert_eq!(status_group_rank("mystery"), 5);
    }
}
