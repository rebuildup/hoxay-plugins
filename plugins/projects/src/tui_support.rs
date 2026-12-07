//! Shared helpers for the rebuildup.projects interactive TUI surfaces
//! (`herdr-plugins.tui/v1`, ADR-0031/0032/0033) — Rust port of
//! `tui-support.ts` plus the select-list model both surfaces share.
//!
//! Everything here is deliberately thin:
//!
//! - the TUI consumes the plugin's OWN public CLI in-process via
//!   `cli::run_args` for every read and mutation — the same contract
//!   CLI/MCP/GUI consumers use, so CLI/MCP/GUI behavior cannot drift
//!   (ADR-0036 pattern; the TS implementation spawned `src/cli.ts`);
//! - pane opening goes through the documented socket API
//!   (`plugin.pane.open`), never private channels;
//! - target identity is pinned at launch (tui-v1 §3): the `open`
//!   actions capture the origin context once and forward it as
//!   explicit `HERDR_TUI_*` env pins on `plugin.pane.open`.
//!   `HERDR_PANE_ID` is the UI pane's own surface identity and is
//!   NEVER used as a target.

use std::io::{self, Write};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use indexmap::IndexMap;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use serde_json::{json, Map, Value};
use unicode_width::UnicodeWidthStr;

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::console::{render_list_row, ListRow};
use hoxay_tui::elements::{button, dialog_header, pad_row, ButtonKind, HitId};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize, pad_end, pad_start, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli::{self, CliFailure};
use crate::state::{Project, PLUGIN_ID};

// --- pinned target identity -------------------------------------------------

/// Origin context captured at launch. Fields are `None` when unknown —
/// the UI must render that honestly rather than guess "current" focus.
#[derive(Clone, Default)]
pub struct PinnedTarget {
    /// Workspace the UI was launched from (pane placement target).
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    /// Origin focused pane at launch — context identity, NOT the UI pane.
    pub origin_pane_id: Option<String>,
    /// Origin cwd — a repo-registration hint only, never auto-applied.
    pub origin_cwd: Option<String>,
    /// Resolved herdr socket the UI talks to (display/diagnostics).
    pub socket_path: Option<String>,
    /// Session name when the socket maps to a named session.
    pub session: Option<String>,
}

pub fn env_str(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub fn jstr(v: Option<&Value>) -> Option<String> {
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
pub fn resolve_pinned_target() -> PinnedTarget {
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
    PinnedTarget {
        workspace_id,
        tab_id,
        origin_pane_id,
        origin_cwd,
        socket_path: resolved.as_ref().map(|r| r.socket_path.clone()),
        session: resolved.and_then(|r| r.session),
    }
}

/// One-line human description of the pinned target for the status line.
pub fn format_target_label(target: &PinnedTarget) -> String {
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

// --- pane opening (open action → plugin.pane.open) ---------------------------

/// Params for `plugin.pane.open` (ADR-0031 verified shape). Placement is
/// `tab` per the tui-v1 placement policy: the projects surfaces are
/// workspace-scale browsers, multi-instance safe, and pane-backed so
/// `plugin.pane.focus/close` keep working.
pub fn build_pane_open_params(target: &PinnedTarget, entrypoint: &str) -> Value {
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
        "entrypoint": entrypoint,
        "placement": "tab",
        "env": env,
    });
    if let Some(w) = &target.workspace_id {
        params["workspace_id"] = json!(w);
    }
    params
}

/// `open`/`open-scripts` action helper: pin the origin context and call
/// `plugin.pane.open` (placement "tab"), then exit promptly.
pub fn run_open(entrypoint: &str) -> i32 {
    let target = resolve_pinned_target();
    let params = build_pane_open_params(&target, entrypoint);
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

// --- CLI bridge (in-process run_args; ADR-0036) --------------------------------

/// Structured failure from the projects CLI core — the in-process
/// equivalent of the TS `ProjectsCliError` (kind + message; `extra`
/// fields are preserved for callers that need them).
#[derive(Debug)]
pub struct CliError {
    pub message: String,
    /// `kind` when the failure carried one, else the envelope `code`
    /// (`usage` for exit 2, `error` otherwise) — mirrors the TS
    /// `parseCliEnvelope` kind resolution.
    pub kind: String,
    pub exit_code: i32,
}

fn cli_error(f: &CliFailure) -> CliError {
    CliError {
        message: f.message.clone(),
        kind: f
            .kind
            .clone()
            .unwrap_or_else(|| if f.exit_code == 2 { "usage" } else { "error" }.to_string()),
        exit_code: f.exit_code,
    }
}

/// Run `projects <args>` in-process and return the payload. Reads and
/// mutations share the same argv surface as external consumers.
/// `timeout_ms` is accepted for call-site parity; the CLI's own
/// per-RPC timeouts bound the work (same honesty rule as the sibling
/// native ports — cooperative cancel, no kill).
pub fn run_cli(args: &[String], _timeout_ms: Option<u64>) -> Result<Value, CliError> {
    cli::run_args(args)
        .map(|out| out.payload)
        .map_err(|e| cli_error(&e))
}

/// Error text for status lines: kind + message, never a stack.
pub fn error_line(err: &CliError) -> String {
    format!("{}: {}", err.kind, err.message)
}

/// Same rendering for a raw `CliFailure` (in-process task workers see
/// `CliFailure`, not the bridged `CliError`).
pub fn failure_line(f: &CliFailure) -> String {
    let kind = f
        .kind
        .clone()
        .unwrap_or_else(|| if f.exit_code == 2 { "usage" } else { "error" }.to_string());
    format!("{kind}: {}", f.message)
}

// --- mutation gating (capability / mutation_commands) ------------------------

/// Subset of the `capability` payload the TUI consults (tui-v1 §5.4).
#[derive(Clone, Default)]
pub struct CapabilityDoc {
    pub read_only: bool,
    pub mutation_commands: Vec<String>,
}

pub fn capability_doc(payload: &Value) -> CapabilityDoc {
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

pub struct MutationGate {
    pub allowed: bool,
    /// Human-readable reason when disabled — rendered, never hidden.
    pub reason: Option<String>,
}

/// Fail-closed gate: a missing capability document disables ALL
/// mutations (honest unsupported, contract item 9/4). `command` is the
/// CLI command path exactly as listed in `mutation_commands`
/// (e.g. "register", "repos add", "settings set", "scripts run").
pub fn mutation_allowed(capability: Option<&CapabilityDoc>, command: &str) -> MutationGate {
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

// --- payload → view formatting (pure, ported from tui-support.ts) --------------

pub fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

pub fn as_array_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

/// `fmt` — null/undefined → "unknown", bool → yes/no, else String(v).
pub fn fmt_value(v: Option<&Value>) -> String {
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
        Some(other) => other.to_string(),
    }
}

/// Tolerant `Project` parse — mirrors the TS `asProject`/`asProjects`
/// guards (id + title strings, repos array); missing scalar fields
/// default rather than dropping the project (TS type-asserts the same
/// way, so a hand-edited state entry still renders).
pub fn as_project(v: &Value) -> Option<Project> {
    let m = v.as_object()?;
    let id = m.get("id")?.as_str()?.to_string();
    let title = m.get("title")?.as_str()?.to_string();
    let repos = m.get("repos")?.as_array()?;
    let repos: Vec<crate::state::ProjectRepo> = repos
        .iter()
        .filter_map(|r| serde_json::from_value::<crate::state::ProjectRepo>(r.clone()).ok())
        .collect();
    Some(Project {
        id,
        title,
        repos,
        pinned: m.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        archived: m
            .get("archived")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        created_at: m
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        updated_at: m
            .get("updated_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        extra: IndexMap::new(),
    })
}

pub fn as_projects(v: Option<&Value>) -> Vec<Project> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(as_project).collect())
        .unwrap_or_default()
}

/// Select-list row for one registry project.
pub struct ProjectItem {
    pub project: Project,
    pub label: String,
    pub detail: String,
}

pub fn project_select_item(project: &Project) -> ProjectItem {
    let mut badges: Vec<&str> = Vec::new();
    if project.pinned {
        badges.push("pinned");
    }
    if project.archived {
        badges.push("archived");
    }
    let suffix = if badges.is_empty() {
        String::new()
    } else {
        format!(" [{}]", badges.join(", "))
    };
    let mut detail = vec![
        format!("id: {}", project.id),
        format!("title: {}", project.title),
        format!("repos: {}", project.repos.len()),
    ];
    for r in &project.repos {
        detail.push(format!(
            "  {}{}",
            r.root,
            r.remote
                .as_ref()
                .map(|rem| format!(" ← {rem}"))
                .unwrap_or_default()
        ));
    }
    detail.push(format!(
        "pinned: {} · archived: {}",
        project.pinned, project.archived
    ));
    detail.push(format!("created: {}", project.created_at));
    detail.push(format!("updated: {}", project.updated_at));
    ProjectItem {
        project: project.clone(),
        label: format!("{} ({}){}", project.title, project.id, suffix),
        detail: detail.join("\n"),
    }
}

/// Header lines describing one project (detail view top section).
pub fn project_header_lines(project: &Project) -> Vec<String> {
    vec![
        format!("id: {}", project.id),
        format!("title: {}", project.title),
        format!("pinned: {} · archived: {}", project.pinned, project.archived),
        format!("repos: {}", project.repos.len()),
        format!("created: {}", project.created_at),
        format!("updated: {}", project.updated_at),
    ]
}

/// Format a `repos list <project>` payload for a read-only detail view.
/// Every absent/unreachable field renders as `unknown`/explicit error —
/// nothing is fabricated (contract item 9).
pub fn format_repos_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "repos list — project {}",
        fmt_value(payload.get("project_id"))
    ));
    let repos = as_array_records(payload.get("repos"));
    if repos.is_empty() {
        lines.push("(no registered repos)".to_string());
    }
    for repo in repos {
        lines.push(format!("repo {}", fmt_value(repo.get("root"))));
        lines.push(format!(
            "  remote: {} · added: {}",
            fmt_value(repo.get("remote")),
            fmt_value(repo.get("added_at"))
        ));
        lines.push(format!(
            "  branch: {} · dirty: {} · submodules: {}",
            fmt_value(repo.get("branch")),
            fmt_value(repo.get("dirty")),
            fmt_value(repo.get("has_submodules"))
        ));
        if let Some(wts_error) = as_record(repo.get("worktrees_error")) {
            let detail = wts_error
                .get("detail")
                .and_then(Value::as_str)
                .map(|d| format!(" — {d}"))
                .unwrap_or_default();
            lines.push(format!(
                "  worktrees: unavailable ({}{})",
                fmt_value(wts_error.get("reason")),
                detail
            ));
        } else if repo.get("worktrees").is_none() {
            lines.push("  worktrees: unknown".to_string());
        } else {
            let worktrees = repo
                .get("worktrees")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if worktrees.is_empty() {
                lines.push("  worktrees: none reported by herdr".to_string());
            }
            for wt in &worktrees {
                lines.extend(format_worktree_lines(wt));
            }
        }
    }
    for skip in as_array_records(payload.get("skipped")) {
        lines.push(format!(
            "skipped {} — {}",
            fmt_value(skip.get("root")),
            fmt_value(skip.get("reason"))
        ));
    }
    for skip in as_array_records(payload.get("worktrees_skipped")) {
        let detail = skip
            .get("detail")
            .and_then(Value::as_str)
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        lines.push(format!(
            "worktree skipped {} — {}{}",
            fmt_value(skip.get("path")),
            fmt_value(skip.get("reason")),
            detail
        ));
    }
    lines
}

fn format_worktree_lines(wt: &Value) -> Vec<String> {
    let path_value = fmt_value(wt.get("path"));
    let mut flags: Vec<String> = Vec::new();
    if wt.get("branch").is_some() && !wt.get("branch").unwrap().is_null() {
        flags.push(format!("branch {}", fmt_value(wt.get("branch"))));
    }
    match wt.get("dirty").and_then(Value::as_bool) {
        Some(true) => flags.push("dirty".to_string()),
        Some(false) => flags.push("clean".to_string()),
        None => flags.push("dirty unknown".to_string()),
    }
    if let Some(ws) = jstr(wt.get("open_workspace_id")) {
        flags.push(format!("ws {ws}"));
    } else {
        flags.push("not open".to_string());
    }
    let mut lines = vec![format!(
        "  worktree {path_value} — {}",
        flags.join(" · ")
    )];
    let panes = wt
        .get("panes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if wt.get("panes_unavailable").and_then(Value::as_bool) == Some(true) {
        lines.push("    panes: unavailable (stale workspace id or unreachable snapshot)".to_string());
    }
    for pane in &panes {
        let pane_id = fmt_value(pane.get("pane_id"));
        let cwd = pane
            .get("cwd")
            .and_then(Value::as_str)
            .map(|c| format!(" cwd {c}"))
            .unwrap_or_default();
        let status = as_record(pane.get("status"));
        let status_text = match status {
            Some(st) => format!("status ok (branch {})", fmt_value(st.get("branch"))),
            None => format!(
                "status error: {}",
                as_record(pane.get("status_error"))
                    .and_then(|e| jstr(e.get("kind")))
                    .unwrap_or_else(|| "unknown".to_string())
            ),
        };
        lines.push(format!("    pane {pane_id}{cwd} — {status_text}"));
    }
    lines
}

/// Format a `scripts list <project>` payload (resolved script defs).
pub fn format_scripts_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "scripts — project {} · repo {}",
        fmt_value(payload.get("project_id")),
        fmt_value(payload.get("repo_root"))
    ));
    let scripts = as_array_records(payload.get("scripts"));
    if scripts.is_empty() {
        lines.push("(no scripts resolved)".to_string());
        return lines;
    }
    for s in scripts {
        let mut flags: Vec<&str> = Vec::new();
        if s.get("runOnWorktreeCreate").and_then(Value::as_bool) == Some(true) {
            flags.push("runOnWorktreeCreate");
        }
        if s.get("runOnSettle").and_then(Value::as_bool) == Some(true) {
            flags.push("runOnSettle");
        }
        if s.get("stopOnSettle").and_then(Value::as_bool) == Some(true) {
            flags.push("stopOnSettle");
        }
        let suffix = if flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", flags.join(", "))
        };
        lines.push(format!(
            "{} ({}){}",
            fmt_value(s.get("name")),
            fmt_value(s.get("id")),
            suffix
        ));
        lines.push(format!("  command: {}", fmt_value(s.get("command"))));
        lines.push(format!("  source: {}", fmt_value(s.get("source"))));
    }
    lines
}

/// Format a `scripts results [project]` payload (run records).
pub fn format_runs_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let project = jstr(payload.get("project_id"))
        .map(|p| format!(" — project {p}"))
        .unwrap_or_default();
    lines.push(format!("script runs{project}"));
    let runs = as_array_records(payload.get("runs"));
    if runs.is_empty() {
        lines.push("(no runs recorded)".to_string());
        return lines;
    }
    for run in runs {
        let script = as_record(run.get("script")).cloned().unwrap_or_default();
        let repo = as_record(run.get("repo")).cloned().unwrap_or_default();
        lines.push(format!(
            "{} — {} → {} (exit {})",
            fmt_value(run.get("run_id")),
            fmt_value(script.get("name")),
            fmt_value(run.get("result")),
            fmt_value(run.get("exit_code"))
        ));
        lines.push(format!(
            "  repo {} · pane {} · started {}",
            fmt_value(repo.get("root")),
            fmt_value(run.get("pane_id")),
            fmt_value(run.get("started_at"))
        ));
        if let Some(finished) = run.get("finished_at").and_then(Value::as_str) {
            lines.push(format!("  finished {finished}"));
        }
        if let Some(err) = run.get("error").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            lines.push(format!("  error: {err}"));
        }
        if let Some(trigger) = as_record(run.get("trigger")) {
            lines.push(format!("  trigger: {}", fmt_value(trigger.get("kind"))));
        }
    }
    lines
}

/// Format a `discover` payload: candidate repos + honestly-skipped cwds.
pub fn format_discover_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push("discover — repos reachable from session pane cwds".to_string());
    let repos = as_array_records(payload.get("repos"));
    if repos.is_empty() {
        lines.push("(no repos discovered)".to_string());
    }
    for repo in repos {
        let owner = match jstr(repo.get("registered_project_id")) {
            None => "unregistered".to_string(),
            Some(pid) => format!("registered → {pid}"),
        };
        lines.push(format!("{} — {owner}", fmt_value(repo.get("root"))));
    }
    for skip in as_array_records(payload.get("skipped")) {
        lines.push(format!(
            "skipped {} — {}",
            fmt_value(skip.get("cwd")),
            fmt_value(skip.get("reason"))
        ));
    }
    lines
}

// --- select-list model (port of packages/tui SelectList semantics) ------------

#[derive(Clone)]
pub struct SelectItem<T> {
    pub value: T,
    pub label: String,
    pub detail: String,
    /// Disabled items render dimmed with `disabled_reason` and can
    /// never be highlighted for selection (contract item 4).
    pub disabled: bool,
    pub disabled_reason: Option<String>,
}

impl<T> SelectItem<T> {
    pub fn new(value: T, label: String, detail: String) -> Self {
        SelectItem {
            value,
            label,
            detail,
            disabled: false,
            disabled_reason: None,
        }
    }

    pub fn disabled(mut self, reason: Option<String>) -> Self {
        self.disabled = true;
        self.disabled_reason = reason;
        self
    }
}

pub struct SelectList<T: Clone> {
    items: Vec<SelectItem<T>>,
    /// Cursor is an index into `items`; movement operates on the
    /// filtered view, wrapping, and SKIPS disabled items (TS `move`).
    cursor: usize,
    scroll_top: usize,
    /// `/` filter draft; `filter_active` while editing.
    filter_active: bool,
    filter_draft: String,
    committed_filter: String,
    empty_text: String,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ListKeyResult {
    Consumed,
    Ignored,
    OpenDetail,
    Cancel,
}

impl<T: Clone> SelectList<T> {
    pub fn new(empty_text: &str) -> Self {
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

    pub fn set_items(&mut self, items: Vec<SelectItem<T>>) {
        self.items = items;
        self.clamp_cursor();
    }

    /// All items in insertion order (unfiltered) — for cross-item
    /// derivations like a shared source tag (§3.4.4).
    pub fn items(&self) -> &[SelectItem<T>] {
        &self.items
    }

    /// The currently highlighted item (before selection) — may be a
    /// disabled item when the cursor rests on one (TS `current`).
    pub fn current(&self) -> Option<&SelectItem<T>> {
        let f = self.filtered_indices();
        let pos = f.iter().position(|&r| r == self.cursor).unwrap_or(0);
        f.get(pos).and_then(|&i| self.items.get(i))
    }

    /// Whether the `/` filter draft is being edited — hosts must defer
    /// printable keys to the list instead of handling them as commands.
    pub fn filtering(&self) -> bool {
        self.filter_active
    }

    fn filter_query(&self) -> String {
        if self.filter_active {
            self.filter_draft.clone()
        } else {
            self.committed_filter.clone()
        }
    }

    /// Case-insensitive AND-of-terms substring filter over
    /// "label detail" — returns indices into `items`.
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
                let hay = format!(
                    "{} {}",
                    c.label.to_lowercase(),
                    c.detail.to_lowercase()
                );
                terms.iter().all(|t| hay.contains(t))
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// 0-based position of the cursor in the filtered view (status
    /// strip `n/total`).
    pub fn filtered_position(&self) -> usize {
        let f = self.filtered_indices();
        f.iter().position(|&r| r == self.cursor).unwrap_or(0)
    }

    /// Move by `delta` positions in the filtered view, wrapping, and
    /// skipping disabled items (TS `move`).
    fn move_cursor(&mut self, delta: isize) {
        let f = self.filtered_indices();
        if f.is_empty() {
            return;
        }
        let n = f.len();
        let mut pos = self.filtered_position();
        for _ in 0..n {
            pos = (pos as isize + delta).rem_euclid(n as isize) as usize;
            if !self.items[f[pos]].disabled {
                break;
            }
        }
        self.cursor = f[pos];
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

    /// The selected (non-disabled) item, if any.
    pub fn selected(&self) -> Option<&SelectItem<T>> {
        self.items.get(self.cursor).filter(|i| !i.disabled)
    }

    /// Handle a key inside the list. While the `/` filter is active
    /// every key is swallowed (TS contract — hosts never see them).
    pub fn handle_key(&mut self, ev: &KeyEvent) -> ListKeyResult {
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
                    // grapheme-aware in TS; char pop is equivalent for
                    // the BMP text filters see in practice.
                    self.filter_draft.pop();
                    self.cursor = 0;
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
                // Disabled items never fire onSelect (TS SelectList).
                if self.selected().is_some() {
                    ListKeyResult::OpenDetail
                } else {
                    ListKeyResult::Consumed
                }
            }
            KeyCode::Esc | KeyCode::Char('q') => ListKeyResult::Cancel,
            _ => ListKeyResult::Ignored,
        }
    }

    /// Whether the `/` filter line is rendered (editing or committed).
    pub fn filter_line_visible(&self) -> bool {
        self.filter_active || !self.committed_filter.is_empty()
    }

    /// The query text shown on the filter line, when visible.
    pub fn filter_query_display(&self) -> Option<String> {
        self.filter_line_visible().then(|| self.filter_query())
    }

    /// Number of rows in the filtered view (tui-surfaces/v1 §5 mouse
    /// hit-testing maps a clicked row back to a filtered position).
    pub fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    /// `scroll_top` after the last `render*` call (filtered positions).
    pub fn scroll_top(&self) -> usize {
        self.scroll_top
    }

    /// Total (unfiltered) item count.
    pub fn items_len(&self) -> usize {
        self.items.len()
    }

    /// Item at a filtered-list position (mouse hit-test on picker
    /// rows). Returns `None` when `pos` is out of range.
    pub fn item_at_filtered(&self, pos: usize) -> Option<&SelectItem<T>> {
        let f = self.filtered_indices();
        f.get(pos).and_then(|&i| self.items.get(i))
    }

    /// Move the cursor to a filtered-view position (mouse click).
    /// Disabled items may be highlighted but never selected.
    pub fn set_cursor_filtered(&mut self, pos: usize) {
        let f = self.filtered_indices();
        if let Some(&idx) = f.get(pos) {
            self.cursor = idx;
            self.clamp_cursor();
        }
    }

    /// Wheel-style cursor move: `delta` filtered positions, clamped at
    /// both ends (no wrap) and skipping disabled items.
    pub fn nudge_clamped(&mut self, delta: isize) {
        let f = self.filtered_indices();
        if f.is_empty() {
            return;
        }
        let n = f.len();
        let mut pos = self.filtered_position() as isize + delta;
        pos = pos.clamp(0, n as isize - 1);
        // Skip disabled rows in the direction of travel, bounded.
        for _ in 0..n {
            if !self.items[f[pos as usize]].disabled {
                break;
            }
            let next = pos + delta.signum();
            if next < 0 || next >= n as isize {
                break;
            }
            pos = next;
        }
        self.cursor = f[pos as usize];
        self.clamp_cursor();
    }

    /// List-only render for the v2 console — no inline detail column.
    /// Returns `(lines, scroll_top, chrome_rows, item_rows)` where the
    /// last three describe the item-row hit-test geometry: `chrome`
    /// counts non-item rows above the first item row (the `/` filter
    /// line), and `item_rows` counts rendered item rows starting at
    /// filtered position `scroll_top`.
    pub fn render_panel(
        &mut self,
        theme: &Theme,
        width: usize,
        height: usize,
    ) -> (Vec<Line<'static>>, usize, usize, usize) {
        let lines = self.render_impl(theme, width, height, false);
        let list_len = self.filtered_indices().len();
        let chrome = usize::from(self.filter_active || !self.committed_filter.is_empty());
        let visible = height
            .saturating_sub(chrome + usize::from(list_len > 0) + 1)
            .max(1);
        let item_rows = visible.min(list_len.saturating_sub(self.scroll_top));
        (lines, self.scroll_top, chrome, item_rows)
    }

    /// Compose body rows for the tui-visual-v2 consoles (§2.3): the
    /// caller owns row anatomy via `make_row`; this owns cursor
    /// scroll-window tracking and optional group headers. `group`
    /// returns the group label for an item — groups must be contiguous
    /// in item order — and a muted ` label (n) ` header line is emitted
    /// when the visible group changes (`n` counts the whole filtered
    /// view). Returns `(lines, hits, scroll_top)` where `hits` lists
    /// `(filtered_pos, line_index)` for every rendered item row so the
    /// caller can place hit regions; item lines always start at body
    /// row 0 and group headers consume body rows too.
    pub fn render_rows(
        &mut self,
        width: u16,
        height: usize,
        theme: &Theme,
        group: impl Fn(&T) -> Option<String>,
        make_row: impl Fn(&SelectItem<T>, bool, &Theme) -> ListRow,
    ) -> (Vec<Line<'static>>, Vec<(usize, usize)>, usize) {
        let f = self.filtered_indices();
        let list_len = f.len();
        // Reserve one row per distinct group so headers never push an
        // item row past the bottom of the body.
        let mut group_counts: IndexMap<String, usize> = IndexMap::new();
        let mut item_groups: Vec<Option<String>> = Vec::with_capacity(list_len);
        for &idx in &f {
            let g = group(&self.items[idx].value);
            if let Some(label) = &g {
                *group_counts.entry(label.clone()).or_insert(0) += 1;
            }
            item_groups.push(g);
        }
        let header_reserve = group_counts.len();
        let visible = height.saturating_sub(header_reserve).max(1);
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

        let mut lines: Vec<Line<'static>> = Vec::new();
        let mut hits: Vec<(usize, usize)> = Vec::new();
        if list_len == 0 {
            lines.push(Line::from(Span::styled(
                format!("  {}", self.empty_text),
                theme.muted,
            )));
        } else {
            let mut prev_group: Option<String> = None;
            let mut first = true;
            for i in 0..visible.min(list_len.saturating_sub(self.scroll_top)) {
                let filtered_pos = self.scroll_top + i;
                let g = item_groups[filtered_pos].clone();
                if first || g != prev_group {
                    first = false;
                    if let Some(label) = &g {
                        let count = group_counts.get(label).copied().unwrap_or(0);
                        lines.push(Line::from(Span::styled(
                            format!(" {} ({})", label, count),
                            theme.muted,
                        )));
                    }
                    prev_group = g;
                }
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

    /// Render the list into styled lines for `width`×`height`.
    pub fn render(&mut self, theme: &Theme, width: usize, height: usize) -> Vec<Line<'static>> {
        self.render_impl(theme, width, height, true)
    }

    /// Render only the list column — no trailing detail pane. Used by
    /// `tui-surfaces/v1` primary panels, where the `context` panel
    /// carries the selection detail instead (tui.rs, #398).
    pub fn render_list_only(
        &mut self,
        theme: &Theme,
        width: usize,
        height: usize,
    ) -> Vec<Line<'static>> {
        self.render_impl(theme, width, height, false)
    }

    fn render_impl(
        &mut self,
        theme: &Theme,
        width: usize,
        height: usize,
        allow_detail: bool,
    ) -> Vec<Line<'static>> {
        let f = self.filtered_indices();
        let list_len = f.len();
        // `current` for the detail pane is the highlighted item even
        // when disabled (TS renders sel?.detail regardless of disabled).
        let sel_idx = f.iter().position(|&r| r == self.cursor);
        let sel_item = sel_idx.and_then(|p| f.get(p)).and_then(|&i| self.items.get(i));
        let use_detail = allow_detail
            && width >= 60
            && sel_item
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
                let mut spans = vec![
                    Span::styled(if is_sel { "▌ " } else { "  " }, marker_style),
                    Span::styled(pad_end(&shown, label_w), label_style),
                ];
                if item.disabled {
                    if let Some(reason) = &item.disabled_reason {
                        let reason_w = list_w.saturating_sub(UnicodeWidthStr::width(shown.as_str()) + 14);
                        spans.push(Span::styled(
                            format!(" {}", ellipsize(&sanitize_display(reason), reason_w)),
                            theme.muted,
                        ));
                    }
                }
                let line = Line::from(spans);
                let bg = if is_sel { theme.selected } else { Style::default() };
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
        out
    }
}

// --- small shared render helpers ------------------------------------------------

/// Scope-strip line for a v2 console list (tui-visual-v2 §2.1): the
/// `/` filter draft while editing, the committed filter otherwise,
/// `None` when unfiltered (the caller falls back to its own scope
/// content such as the selection summary).
pub fn scope_strip_line<T: Clone>(list: &SelectList<T>, theme: &Theme) -> Option<Line<'static>> {
    if list.filtering() {
        let draft = list.filter_query_display().unwrap_or_default();
        Some(Line::from(vec![
            Span::styled(" / ", theme.primary),
            Span::styled(
                format!("{}▏", sanitize_display(&draft)),
                theme.primary,
            ),
        ]))
    } else {
        list.filter_query_display().map(|q| {
            Line::from(Span::styled(
                format!(" filter: {}", sanitize_display(&q)),
                theme.primary,
            ))
        })
    }
}

pub fn plain_char(ev: &KeyEvent, ch: char) -> bool {
    ev.code == KeyCode::Char(ch)
        && !ev
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Shared scroll-key handler; returns true when consumed.
pub fn scroll_key(ev: &KeyEvent, scroll: &mut usize) -> bool {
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

pub fn wrap_all(lines: &[String], width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for l in lines {
        out.extend(wrap_text(l, width));
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
pub enum Phase {
    Loading,
    Ready,
    Error,
    /// Detail-only: the project vanished between list and open.
    Missing,
}

#[allow(clippy::too_many_arguments)]
pub fn loading_error_lines(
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
        lines.push(Line::from(Span::styled(
            loading.to_string(),
            theme.muted,
        )));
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
        lines.push(Line::from(Span::styled(
            hint.to_string(),
            theme.muted,
        )));
    }
    while lines.len() < height {
        lines.push(Line::from(""));
    }
    lines.truncate(height);
    lines
}

/// Shared scrollable-body renderer (DetailView/PagedTextView port):
/// title, dim rule, wrapped source lines, position footer.
pub fn render_scroll_body(
    title: &str,
    source_lines: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    footer_hint: &str,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let body_h = height.saturating_sub(if title.is_empty() { 1 } else { 3 }).max(1);
    let wrapped = wrap_all(source_lines, width.saturating_sub(2).max(1));
    let max_scroll = wrapped.len().saturating_sub(body_h);
    *scroll = (*scroll).min(max_scroll);
    let view: Vec<String> = wrapped
        .iter()
        .skip(*scroll)
        .take(body_h)
        .cloned()
        .collect();
    let mut lines: Vec<Line> = Vec::new();
    if !title.is_empty() {
        lines.push(Line::from(Span::styled(
            clip(title, width),
            theme.foreground.add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            theme.border,
        )));
    }
    for v in &view {
        lines.push(Line::from(Span::styled(
            clip(v, width),
            theme.foreground,
        )));
    }
    while lines.len() + 1 < height {
        lines.push(Line::from(""));
    }
    let pos = if wrapped.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", (*scroll).min(wrapped.len().saturating_sub(1)) + 1, wrapped.len())
    };
    lines.push(Line::from(Span::styled(
        clip(&format!("{pos} · {footer_hint}"), width),
        theme.muted,
    )));
    lines.truncate(height);
    lines
}

/// Read-only scroll text screen (DetailView port).
pub struct ScrollScreen {
    pub title: String,
    pub lines: Vec<String>,
    pub scroll: usize,
}

impl ScrollScreen {
    pub fn new(title: String, lines: Vec<String>) -> Self {
        ScrollScreen {
            title,
            lines,
            scroll: 0,
        }
    }
}

/// Lexical `path.resolve` for the client-side repo narrowing in the
/// scripts runs view (no fs access — both sides are already absolute).
pub fn path_resolve(p: &str) -> String {
    let is_windows = cfg!(windows);
    let sep = if is_windows { '\\' } else { '/' };
    let other = if is_windows { '/' } else { '\\' };
    let normalized = p.replace(other, &sep.to_string());
    // Windows drive prefix.
    let prefix = if is_windows && normalized.len() >= 2 && normalized.as_bytes()[1] == b':' {
        normalized[..2].to_string()
    } else {
        String::new()
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split(sep) {
        match seg {
            "" | "." => {}
            ".." => {
                if parts.last().map(|l| *l != "..").unwrap_or(false) {
                    parts.pop();
                } else if prefix.is_empty() {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join(&sep.to_string());
    if prefix.is_empty() {
        if p.starts_with(sep) {
            format!("{sep}{joined}")
        } else {
            joined
        }
    } else {
        format!("{prefix}{sep}{joined}")
    }
}

/// Convenience: run the CLI and unwrap to payload or propagate error
/// text — used by the non-TTY plain-list fallbacks.
pub fn cli_or_err(args: &[&str]) -> Result<Value, CliError> {
    let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run_cli(&argv, None)
}

pub fn print_json_line(v: &Value) {
    let _ = writeln!(io::stdout(), "{}", serde_json::to_string(v).unwrap_or_default());
}

// --- shared modal views (ConfirmView / PromptView ports) -------------------------
//
// Both TUI surfaces (registry `tui` and scripts `tui-scripts`) render the
// same confirm/prompt modals; the key semantics are the packages/tui
// contract, the box chrome is the native port's consistent look.

/// Key outcome for the confirm modal (packages/tui ConfirmView.handleKey):
/// `y` always confirms; `n`/`q`/Esc cancel; Enter/Space activates the
/// focused button; Tab/arrows/h/l toggle focus.
#[derive(Clone, Copy, PartialEq)]
pub enum ConfirmKey {
    /// Key consumed, nothing decided (focus may have toggled).
    Pending,
    Confirm,
    Cancel,
}

/// Feed a key event; mutates `focus_confirm` on toggle keys.
pub fn confirm_key(ev: &KeyEvent, focus_confirm: &mut bool) -> ConfirmKey {
    let plain = !ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match ev.code {
        KeyCode::Char('y') | KeyCode::Char('Y') if plain => ConfirmKey::Confirm,
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Char('q') if plain => {
            ConfirmKey::Cancel
        }
        KeyCode::Enter | KeyCode::Char(' ') if plain => {
            if *focus_confirm {
                ConfirmKey::Confirm
            } else {
                ConfirmKey::Cancel
            }
        }
        KeyCode::Tab
        | KeyCode::Left
        | KeyCode::Right
        | KeyCode::BackTab
        | KeyCode::Char('h')
        | KeyCode::Char('l')
            if plain =>
        {
            *focus_confirm = !*focus_confirm;
            ConfirmKey::Pending
        }
        KeyCode::Esc => ConfirmKey::Cancel,
        _ => ConfirmKey::Pending,
    }
}

/// Key outcome for the single-line prompt modal.
#[derive(Clone, Copy, PartialEq)]
pub enum PromptKey {
    /// Key consumed, draft possibly edited.
    Edited,
    Submit,
    Cancel,
}

/// Feed a key event into the prompt draft (append/backspace/Enter/Esc).
pub fn prompt_key(ev: &KeyEvent, draft: &mut String) -> PromptKey {
    match ev.code {
        KeyCode::Char(c)
            if !ev
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            draft.push(c);
            PromptKey::Edited
        }
        KeyCode::Char('c')
            if ev.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            PromptKey::Cancel
        }
        KeyCode::Backspace => {
            draft.pop();
            PromptKey::Edited
        }
        KeyCode::Enter => PromptKey::Submit,
        KeyCode::Esc => PromptKey::Cancel,
        _ => PromptKey::Edited,
    }
}

/// Centered raised confirm dialog (tui-visual-v1 §4.3): title /
/// target lines / consequence on the `theme.raised` surface, real
/// `button()` affordances for cancel/confirm. Returns absolute hit
/// rects for the two buttons.
#[allow(clippy::too_many_arguments)]
pub fn render_confirm_box(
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
    let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(2);
    let wrap_w = inner_w as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        sanitize_display(title),
        (if danger { theme.error } else { theme.foreground })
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
    let (no_spans, no_w) = button(cancel_label, ButtonKind::Secondary, true, !focus_confirm, theme);
    let (yes_spans, yes_w) = button(confirm_label, ButtonKind::Primary, true, focus_confirm, theme);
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
    let rect = shell::dialog_rect(area, shell::DialogWidth::Medium, h);
    frame.render_widget(ratatui::widgets::Clear, rect);
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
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
    frame.render_widget(
        ratatui::widgets::Paragraph::new(all).block(block),
        rect,
    );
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
pub fn render_prompt_box(
    frame: &mut ratatui::Frame,
    area: Rect,
    label: &str,
    draft: &str,
    placeholder: &str,
    theme: &Theme,
) {
    let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(2);
    let input_budget = inner_w as usize;
    let input_line: Line<'static> = if draft.is_empty() && !placeholder.is_empty() {
        Line::from(vec![
            Span::styled("▏".to_string(), theme.primary),
            Span::styled(
                clip(&sanitize_display(placeholder), input_budget.saturating_sub(1)),
                theme.muted,
            ),
        ])
    } else {
        Line::from(vec![
            Span::styled(
                clip(&sanitize_display(&format!("{draft}▏")), input_budget),
                theme.foreground,
            ),
        ])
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
    let rect = shell::dialog_rect(area, shell::DialogWidth::Medium, h);
    frame.render_widget(ratatui::widgets::Clear, rect);
    let block = ratatui::widgets::Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_style(theme.border)
        .style(theme.raised);
    let mut all: Vec<Line<'static>> = vec![
        dialog_header(label, "esc", theme, inner_w),
        Line::from(""),
    ];
    all.extend(lines);
    frame.render_widget(
        ratatui::widgets::Paragraph::new(all).block(block),
        rect,
    );
}

/// Render a row of action chips; returns the line plus absolute
/// hit rects for each chip (tui-surfaces/v2 §3). Shared by the
/// console headers and expanded overlays of both projects TUIs.
pub fn chip_row(
    chips: &[(HitId, &str, bool)],
    area: Rect,
    theme: &Theme,
) -> (Line<'static>, Vec<(HitId, Rect)>) {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut cursor = 0usize;
    let mut rects = Vec::new();
    for &(id, label, enabled) in chips {
        let (chip_spans, w) = button(label, ButtonKind::Secondary, enabled, false, theme);
        if cursor < area.width as usize {
            let rw = w.min(area.width.saturating_sub(cursor as u16));
            if rw > 0 {
                rects.push((id, Rect::new(area.x + cursor as u16, area.y, rw, 1)));
            }
        }
        for sp in chip_spans {
            spans.push(sp);
        }
        spans.push(Span::raw("  "));
        cursor += w as usize + 2;
    }
    (Line::from(spans), rects)
}
