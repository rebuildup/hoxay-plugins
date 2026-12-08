//! rebuildup.textgen interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui-v1.md; native Rust
//! port of `tui.ts` + `tui-support.ts` + `tui-views.ts` for #331).
//!
//! Modes:
//!   `textgen tui open`  `open` action helper: pins the origin
//!                        context and calls `plugin.pane.open`
//!                        (placement "tab"), then exits promptly.
//!   `textgen tui main`  pane entrypoint (`[[panes]] id="main"`):
//!                        the generation console (task picker →
//!                        input form → provider → confirm →
//!                        generate → result review/copy).
//!
//! Unlike the TS implementation (which spawned `src/cli.ts` per op),
//! JSON commands run the CLI cores IN-PROCESS via `cli::run_args`
//! (ADR-0036 pattern, same as the handoff/checkpoints ports) — same
//! argv → same payload/failure, no self-respawn. `generate` input
//! JSON is fed through the `stdin_text` parameter, exactly like the
//! TS child stdin. Cancellation is cooperative: the worker thread
//! keeps running to completion (the CLI's own `--timeout` is the
//! real bound) and the result is discarded — the agent-path
//! workspace cleanup `finally` therefore always runs, matching the
//! TS `cancelPolicy: "detach"` semantics.
//!
//! Safety contract (ADR-0033 §3 / tui-v1 §5):
//! - read-only open: launch fetches `capability` only; `generate` is
//!   the ONLY mutating command and always goes through
//!   gate → confirm → explicit run.
//! - explicit target: the pinned origin context is shown in confirm
//!   dialogs; `--git-pane` names a pane explicitly; `HERDR_PANE_ID`
//!   is never a target.
//! - mutation gating: `mutationAllowed(capability, "generate")` —
//!   fail closed when the capability document is unavailable.
//! - secret non-display: input VALUES are never rendered — the
//!   confirm lists field names and sizes only; the CLI secret guard
//!   still applies.
//! - generation ≠ application: results are display+copy only. The
//!   contract persists nothing (#249) — the result view says so.

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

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
    console_bands, context_strip, fit_hint_text as fit_console_hint_text, master_detail,
    render_list_row, resize_hint, Badge, ListRow, RowAction, WidthMode,
};
use hoxay_tui::elements::{button, dialog_header, pad_row, ButtonKind, HitId, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell::{self, DialogWidth};
use hoxay_tui::text::{clip, ellipsize, pad_end, pad_start, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli::{self, CliOutput};
use crate::gitcontext::is_git_task;
use crate::input::js_len;
use crate::model::{task_spec, tasks, TaskKind, PLUGIN_ID, PLUGIN_VERSION};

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
    /// Origin cwd — a base dir for `@file` input fields and a git-context hint.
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

    let workspace_id = env_str("HERDR_TUI_WORKSPACE_ID")
        .or_else(|| jstr(context.get("workspace_id")));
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

// --- `open` action helper -------------------------------------------------------

/// Params for `plugin.pane.open` (ADR-0031 verified shape). Placement is
/// `tab` per the tui-v1 placement policy.
fn build_pane_open_params(target: &PinnedTarget) -> Value {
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
        "env": Value::Object(env),
    });
    if let Some(w) = &target.workspace_id {
        params["workspace_id"] = json!(w);
    }
    params
}

fn run_open() -> i32 {
    let target = resolve_pinned_target();
    let params = build_pane_open_params(&target);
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
    match cli::run_args(&["capability".to_string()], None) {
        Ok(CliOutput::Json(payload)) => {
            let tasks = capability_tasks(Some(&payload));
            if tasks.is_empty() {
                println!("textgen: capability reported no tasks");
            }
            for t in &tasks {
                let opt_in = if t.requires_opt_in { "\t(opt-in)" } else { "" };
                println!("{}{}\t{}", t.kind, opt_in, t.description);
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; \
                 CLI: textgen generate --task <kind> --input <file|->"
            );
            0
        }
        Ok(CliOutput::Raw(_)) => {
            eprintln!("textgen tui: capability returned raw output");
            1
        }
        Err(e) => {
            eprintln!("textgen tui: {}", cli::cli_error_line(&e));
            1
        }
    }
}

// --- capability → view model (pure, ported from tui-support.ts) -----------------

fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn as_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default()
}

fn str_list(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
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
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// One task row from `capability.tasks[]`.
#[derive(Clone)]
struct TextgenTaskInfo {
    kind: String,
    description: String,
    paths: Vec<String>,
    input_fields: Vec<String>,
    required_input: Vec<String>,
    output: String,
    requires_opt_in: bool,
}

/// Parse `capability.tasks` tolerantly; unknown entries are skipped.
fn capability_tasks(capability: Option<&Value>) -> Vec<TextgenTaskInfo> {
    let mut out = Vec::new();
    for t in as_records(capability.and_then(|c| c.get("tasks"))) {
        let Some(kind) = jstr(t.get("kind")) else {
            continue;
        };
        out.push(TextgenTaskInfo {
            kind,
            description: jstr(t.get("description")).unwrap_or_default(),
            paths: str_list(t.get("paths")),
            input_fields: str_list(t.get("input_fields")),
            required_input: str_list(t.get("required_input")),
            output: jstr(t.get("output")).unwrap_or_else(|| "text".to_string()),
            requires_opt_in: t.get("requires_opt_in") == Some(&Value::Bool(true)),
        });
    }
    out
}

/// One provider row from `capability.providers.{agent,api}`.
#[derive(Clone)]
struct ProviderOption {
    /// Wire id, e.g. "agent:claude" / "api:openai".
    id: String,
    /// Short label bits for the select row.
    detail: String,
    /// Non-empty ⇒ render disabled with this reason (honest unsupported).
    disabled_reason: Option<String>,
}

/// Flatten agent + api provider lists into selectable options.
/// Disabled/absent-credential/unlisted-manifest providers stay visible
/// with their reason — never silently dropped.
fn provider_options(capability: Option<&Value>) -> Vec<ProviderOption> {
    let providers = capability.and_then(|c| c.get("providers")).and_then(Value::as_object);
    let mut out = Vec::new();
    for p in as_records(providers.and_then(|pr| pr.get("agent"))) {
        let Some(id) = jstr(p.get("id")) else {
            continue;
        };
        let enabled = p.get("enabled") != Some(&Value::Bool(false));
        let availability = jstr(p.get("availability"));
        let disabled_reason = if !enabled {
            Some("disabled in config (agentProviders[].enabled)".to_string())
        } else if availability.as_deref() == Some("not_in_manifests") {
            Some("agent kind not in herdr server.agent_manifests".to_string())
        } else {
            None
        };
        let mut bits = vec![format!(
            "path agent · kind {}",
            jstr(p.get("kind")).unwrap_or_else(|| "?".to_string())
        )];
        if let Some(a) = &availability {
            bits.push(format!("availability {a}"));
        }
        if let Some(m) = p.get("model").and_then(Value::as_str) {
            bits.push(format!("model {m}"));
        }
        out.push(ProviderOption {
            id,
            detail: bits.join(" · "),
            disabled_reason,
        });
    }
    for p in as_records(providers.and_then(|pr| pr.get("api"))) {
        let Some(id) = jstr(p.get("id")) else {
            continue;
        };
        let enabled = p.get("enabled") == Some(&Value::Bool(true));
        let cred = p.get("credential_configured") == Some(&Value::Bool(true));
        let disabled_reason = if !enabled {
            Some("disabled — opt in via config add-api-generator --enable".to_string())
        } else if !cred {
            Some("no credential configured (env var or keys/<id>.key)".to_string())
        } else {
            None
        };
        let kind = jstr(p.get("kind")).unwrap_or_else(|| "?".to_string());
        let endpoint = jstr(p.get("endpoint")).unwrap_or_else(|| "?".to_string());
        let model_bit = match jstr(p.get("model")) {
            Some(m) => format!("model {m}"),
            None => "no model".to_string(),
        };
        out.push(ProviderOption {
            id,
            detail: format!("path api · kind {kind} · endpoint {endpoint} · {model_bit}"),
            disabled_reason,
        });
    }
    out
}

/// `guards.expensive_task_opt_in` from the capability document.
fn expensive_task_opt_in(capability: Option<&Value>) -> bool {
    capability
        .and_then(|c| c.get("guards"))
        .and_then(Value::as_object)
        .and_then(|g| g.get("expensive_task_opt_in"))
        == Some(&Value::Bool(true))
}

/// `config.defaultProvider` / `defaultModel` hints (redacted config).
fn config_defaults(capability: Option<&Value>) -> (Option<String>, Option<String>) {
    let config = capability.and_then(|c| c.get("config")).and_then(Value::as_object);
    (
        config.and_then(|c| jstr(c.get("defaultProvider"))),
        config.and_then(|c| jstr(c.get("defaultModel"))),
    )
}

/// Task list source: `capability.tasks` when available, else the plugin's
/// own task registry (model.rs — the same table the CLI validates
/// against).
fn effective_tasks(capability: Option<&Value>) -> Vec<TextgenTaskInfo> {
    let from_cap = capability_tasks(capability);
    if !from_cap.is_empty() {
        return from_cap;
    }
    tasks()
        .iter()
        .map(|t| {
            let spec = task_spec(t.kind);
            TextgenTaskInfo {
                kind: t.kind.as_str().to_string(),
                description: spec.description.to_string(),
                paths: spec.paths.iter().map(|p| p.as_str().to_string()).collect(),
                input_fields: spec.input_fields.iter().map(|s| s.to_string()).collect(),
                required_input: spec.required_input.iter().map(|s| s.to_string()).collect(),
                output: match spec.output {
                    crate::model::OutputShape::Text => "text",
                    crate::model::OutputShape::TextList => "text_list",
                    crate::model::OutputShape::PrContent => "pr_content",
                }
                .to_string(),
                requires_opt_in: spec.requires_opt_in,
            }
        })
        .collect()
}

/// §3.11.1 display label for a task kind — human labels on the
/// console; the internal enum key stays in detail/raw views.
fn task_display_label(kind: &str) -> String {
    match kind {
        "thread_title" => "Thread title".to_string(),
        "branch_name" => "Branch name".to_string(),
        "commit_message" => "Commit message".to_string(),
        "pr_content" => "PR content".to_string(),
        "review_guide" => "Review guide".to_string(),
        "next_prompt" => "Next prompt".to_string(),
        other => other.replace('_', " "),
    }
}

fn task_select_item(task: &TextgenTaskInfo) -> SelectItem<TextgenTaskInfo> {
    let required = if task.required_input.is_empty() {
        String::new()
    } else {
        format!(" · requires {}", task.required_input.join(", "))
    };
    let opt_in = if task.requires_opt_in {
        " · OPT-IN (expensive)"
    } else {
        ""
    };
    SelectItem {
        value: task.clone(),
        label: format!("{}{}", task_display_label(&task.kind), opt_in),
        detail: [
            format!("kind: {}", task.kind),
            task.description.clone(),
            format!(
                "paths: {} · output: {}{}",
                if task.paths.is_empty() {
                    "?".to_string()
                } else {
                    task.paths.join("/")
                },
                task.output,
                required
            ),
            format!(
                "fields: {}",
                if task.input_fields.is_empty() {
                    "(none)".to_string()
                } else {
                    task.input_fields.join(", ")
                }
            ),
        ]
        .join("\n"),
        disabled: false,
        disabled_reason: String::new(),
    }
}

/// §3.11.1 wide detail pane: the selected task's full explanation
/// (kind, description, paths, output, fields) plus the opt-in warning —
/// the row itself keeps only the short purpose. Free function so it
/// can borrow the list item while the screen is mutably borrowed.
fn task_detail_pane(
    theme: &Theme,
    frame: &mut ratatui::Frame,
    area: Rect,
    item: Option<&SelectItem<TextgenTaskInfo>>,
) {
    let Some(item) = item else { return };
    let w = area.width as usize;
    let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
        Span::styled(" task ".to_string(), theme.primary),
        Span::styled(
            ellipsize(
                &sanitize_display(&task_display_label(&item.value.kind)),
                w.saturating_sub(7),
            ),
            theme.foreground.add_modifier(Modifier::BOLD),
        ),
    ])];
    if item.value.requires_opt_in {
        lines.push(Line::from(Span::styled(
            "  OPT-IN: expensive — confirm before generate".to_string(),
            theme.warning,
        )));
    }
    for raw in item.detail.lines() {
        for wrapped in wrap_text(&sanitize_display(raw), w.saturating_sub(2).max(8)) {
            lines.push(Line::from(Span::styled(
                format!("  {}", clip(&wrapped, w.saturating_sub(2))),
                theme.muted,
            )));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

// --- generate argv + input -----------------------------------------------------

/// Per-task runner/CLI timeout: agent-only tasks use their contract
/// defaultTimeoutMs; agent+api tasks use the config agent prompt wait
/// default (300s) — plus a grace margin for workspace cleanup.
fn generate_timeout_ms(task: &str) -> u64 {
    let Some(kind) = TaskKind::parse(task) else {
        return 360_000;
    };
    let spec = task_spec(kind);
    let base = if spec.paths.len() == 1 && spec.paths[0] == crate::model::GenerationPath::Agent {
        spec.default_timeout_ms
    } else {
        300_000
    };
    base + 60_000
}

/// Build the `generate` argv — pure, unit-tested. Input goes via stdin.
fn build_generate_args(
    task: &str,
    provider: Option<&str>,
    model: Option<&str>,
    git_pane: Option<&str>,
    allow_expensive: bool,
    timeout_ms: u64,
) -> Vec<String> {
    let mut args = vec!["generate".to_string(), "--task".to_string(), task.to_string()];
    if let Some(p) = provider.filter(|p| !p.is_empty()) {
        args.push("--provider".to_string());
        args.push(p.to_string());
    }
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }
    if let Some(g) = git_pane.map(str::trim).filter(|g| !g.is_empty()) {
        args.push("--git-pane".to_string());
        args.push(g.to_string());
    }
    if allow_expensive {
        args.push("--allow-expensive".to_string());
    }
    if timeout_ms > 0 {
        args.push("--timeout".to_string());
        args.push(timeout_ms.to_string());
    }
    args
}

// --- input field values ---------------------------------------------------------

/// Cap for `@file` field reads — well under limits.maxInputChars default.
const FIELD_FILE_MAX_CHARS: usize = 1_000_000;

/// Resolve one input-field value entered in the TUI. Single-line prompts
/// cannot carry multiline text, so a leading `@` reads the rest as a
/// file path — resolved against the pinned origin cwd, then the process
/// cwd. File content is used verbatim; the CLI's input boundary +
/// secret guard still apply.
fn resolve_field_value(raw: &str, base_dir: Option<&str>) -> Result<String, String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('@') || js_len(trimmed) < 2 {
        return Ok(raw.to_string());
    }
    let rel = trimmed[1..].trim();
    if rel.is_empty() {
        return Err("@ with no path".to_string());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if Path::new(rel).is_absolute() {
        candidates.push(PathBuf::from(rel));
    }
    if let Some(b) = base_dir {
        candidates.push(Path::new(b).join(rel));
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join(rel));
    }
    let mut last_error = "unreadable".to_string();
    for candidate in candidates {
        match std::fs::read_to_string(&candidate) {
            Ok(content) => {
                if js_len(&content) > FIELD_FILE_MAX_CHARS {
                    return Err(format!(
                        "file exceeds {FIELD_FILE_MAX_CHARS} chars — split it or use the CLI"
                    ));
                }
                return Ok(content);
            }
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(format!("cannot read @file: {last_error}"))
}

// --- result rendering ------------------------------------------------------------

/// Format a successful `generate` payload for the result view.
/// The footer ALWAYS states the retention reality: textgen returns
/// results to the caller only — nothing is persisted plugin-side (#249)
/// and nothing is auto-applied to any agent/forge.
fn format_generate_result(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("task: {}", fmt_value(payload.get("task"))));
    lines.push(format!(
        "provider: {} · path {}",
        fmt_value(payload.get("provider")),
        fmt_value(payload.get("path"))
    ));
    lines.push(format!(
        "model: {} · elapsed {}ms",
        fmt_value(payload.get("model")),
        fmt_value(payload.get("elapsed_ms"))
    ));
    if let Some(git) = as_record(payload.get("git_context")) {
        lines.push(format!(
            "git context: pane {} · repo {} · branch {}",
            fmt_value(git.get("pane_id")),
            fmt_value(git.get("repo_root")),
            fmt_value(git.get("branch"))
        ));
    }
    for w in payload
        .get("warnings")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|w| w.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
    {
        lines.push(format!("warning: {w}"));
    }
    lines.push("─".repeat(40));

    match payload.get("result") {
        Some(Value::String(s)) => lines.push(s.clone()),
        Some(Value::Array(list)) => {
            for (i, candidate) in list.iter().enumerate() {
                lines.push(format!("--- candidate {} ---", i + 1));
                lines.push(candidate.as_str().map(str::to_string).unwrap_or_else(|| candidate.to_string()));
            }
        }
        Some(result @ Value::Object(_)) => {
            let pr = result.as_object().unwrap();
            if pr.contains_key("title") || pr.contains_key("body") {
                lines.push(format!("title: {}", fmt_value(pr.get("title"))));
                lines.push(String::new());
                match pr.get("body") {
                    Some(Value::String(b)) => lines.push(b.clone()),
                    other => lines.push(fmt_value(other)),
                }
            } else {
                lines.push(serde_json::to_string_pretty(result).unwrap_or_default());
            }
        }
        Some(other) => lines.push(serde_json::to_string_pretty(other).unwrap_or_default()),
        None => lines.push("unknown".to_string()),
    }

    lines.push("─".repeat(40));
    lines.push("not retained: textgen returns results to the caller only — nothing is".to_string());
    lines.push("persisted plugin-side and nothing is applied to an agent, git, or forge.".to_string());
    lines.push("adopting a result is always an explicit manual step (#249).".to_string());
    lines
}

/// Result text for the clipboard — raw result only, no chrome.
fn result_clipboard_text(payload: &Value) -> String {
    match payload.get("result") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(list)) => list
            .iter()
            .map(|c| {
                c.as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| c.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n\n---\n\n"),
        Some(result @ Value::Object(_)) => {
            let pr = result.as_object().unwrap();
            if pr.contains_key("title") || pr.contains_key("body") {
                let body = match pr.get("body") {
                    Some(Value::String(b)) => b.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                format!("{}\n\n{}", fmt_value(pr.get("title")), body)
                    .trim_end()
                    .to_string()
            } else {
                serde_json::to_string_pretty(result).unwrap_or_default()
            }
        }
        Some(other) => serde_json::to_string_pretty(other).unwrap_or_default(),
        None => "unknown".to_string(),
    }
}

// --- clipboard -------------------------------------------------------------------

fn clipboard_tools() -> Vec<Vec<String>> {
    if cfg!(target_os = "macos") {
        vec![vec!["pbcopy".to_string()]]
    } else if cfg!(windows) {
        vec![vec!["clip.exe".to_string()]]
    } else {
        vec![
            vec!["wl-copy".to_string()],
            vec!["xclip".to_string(), "-selection".to_string(), "clipboard".to_string()],
            vec!["xsel".to_string(), "--clipboard".to_string(), "--input".to_string()],
        ]
    }
}

/// Copy text to the OS clipboard through a well-known tool, text on
/// stdin only. Always an explicit user action; reports honest failure
/// when no tool exists.
fn copy_to_clipboard(text: &str) -> Result<(), String> {
    let mut last_reason = "no clipboard tool found".to_string();
    for tool in clipboard_tools() {
        let reason = match run_clipboard_tool(&tool[0], &tool[1..], text) {
            Ok(()) => return Ok(()),
            Err(r) => r,
        };
        last_reason = reason.clone();
        // "spawn-failed"/"exit 127" mean the tool binary is absent —
        // try the next; any other failure is the honest outcome.
        if reason != "spawn-failed" && reason != "exit 127" {
            break;
        }
    }
    Err(last_reason)
}

fn run_clipboard_tool(prog: &str, args: &[String], text: &str) -> Result<(), String> {
    let mut child = match Command::new(prog)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return Err("spawn-failed".to_string()),
    };
    if let Some(mut stdin) = child.stdin.take() {
        // EPIPE when the child exits before reading stdin — the exit
        // handler reports the real outcome.
        let _ = stdin.write_all(text.as_bytes());
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "exit {}",
                        status.code().map(|c| c.to_string()).unwrap_or_else(|| "?".to_string())
                    ))
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timeout".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return Err("spawn-failed".to_string()),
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

    /// List-only render — no inline detail column. Returns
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
        let use_detail = show_detail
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
                if item.disabled && !item.disabled_reason.is_empty() {
                    spans.push(Span::styled(
                        format!(
                            " {}",
                            ellipsize(
                                &sanitize_display(&item.disabled_reason),
                                list_w.saturating_sub(UnicodeWidthStr::width(shown.as_str()) + 14)
                            )
                        ),
                        theme.muted,
                    ));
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
            let base_w: usize = base
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let mut spans = base.spans.clone();
            spans.push(Span::raw(" ".repeat(list_w.saturating_sub(base_w))));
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

// --- screens ---------------------------------------------------------------------

/// Root view: the task picker (TaskListView port).
struct TaskScreen {
    list: SelectList<TextgenTaskInfo>,
    /// capability unavailable at launch → honest error banner; the task
    /// list still falls back to the built-in registry.
    capability_missing: bool,
}

impl TaskScreen {
    fn new(capability_missing: bool) -> Self {
        TaskScreen {
            list: SelectList::new("no generation tasks in capability document"),
            capability_missing,
        }
    }
}

/// Scrollable read+review surface: git-context preview or a generate
/// result. `c` copies the raw result to the clipboard (explicit action,
/// text via stdin only). There is deliberately NO apply/adopt key —
/// generation and application stay separated.
struct ResultScreen {
    title: String,
    source: Vec<String>,
    footer: Option<String>,
    /// Successful generate payload — enables copy + result formatting.
    payload: Option<Value>,
    scroll: usize,
}

impl ResultScreen {
    fn from_lines(title: &str, lines: Vec<String>, footer: Option<String>) -> Self {
        ResultScreen {
            title: title.to_string(),
            source: lines,
            footer,
            payload: None,
            scroll: 0,
        }
    }

    fn from_payload(payload: &Value) -> Self {
        ResultScreen {
            title: format!("result — {}", fmt_value(payload.get("task"))),
            source: format_generate_result(payload),
            footer: None,
            payload: Some(payload.clone()),
            scroll: 0,
        }
    }
}

enum Screen {
    Tasks(TaskScreen),
    Result(ResultScreen),
}

// --- pointer hit ids (tui-surfaces/v2 §5) -------------------------------------
//
// Console chips use ids 1..; task rows use `HIT_ITEM_BASE + filtered
// position`; modal overlay controls use the 200/300 ranges; the
// expanded result's copy chip uses `HIT_RESULT_COPY`.
const HIT_GENERATE: HitId = 1;
const HIT_REFRESH: HitId = 2;
const HIT_ITEM_BASE: HitId = 100;
const HIT_CONFIRM_YES: HitId = 200;
const HIT_CONFIRM_NO: HitId = 201;
const HIT_SELECT_BASE: HitId = 300;
const HIT_RESULT_COPY: HitId = 500;

// --- generate flow ---------------------------------------------------------------

/// Ordered steps of the generate flow (TS `generateFlow` sequence).
#[derive(Clone)]
enum FlowStep {
    /// Expensive-task opt-in confirm (review_guide without config opt-in).
    OptInConfirm,
    /// Provider select (explicit pick or contract default resolution).
    ProviderPick,
    /// Model override prompt.
    ModelPrompt,
    /// --git-pane prompt for git tasks.
    GitPanePrompt,
    /// One input-field prompt.
    FieldPrompt { field: String, required: bool },
    /// Final generate confirm.
    GenerateConfirm,
}

/// Collected generate parameters carried through the flow.
#[derive(Clone)]
struct GenerateFlow {
    task: TextgenTaskInfo,
    plan: Vec<FlowStep>,
    step: usize,
    allow_expensive: bool,
    /// `None` → omit --provider (contract resolution order applies).
    provider: Option<String>,
    model: Option<String>,
    git_pane: Option<String>,
    /// Ordered (field, JSON value) pairs — string or number.
    input: Vec<(String, Value)>,
}

impl GenerateFlow {
    fn input_json(&self) -> String {
        let mut map = Map::new();
        for (k, v) in &self.input {
            map.insert(k.clone(), v.clone());
        }
        serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| "{}".to_string())
    }
}

// --- modals -----------------------------------------------------------------------

/// What runs after a prompt completes (multi-step flows).
#[derive(Clone)]
enum PromptKind {
    /// generateFlow: model override.
    ModelOverride,
    /// generateFlow: --git-pane for git tasks.
    GitPane,
    /// generateFlow: one contract input field.
    InputField { field: String, required: bool },
}

#[derive(Clone)]
enum SelectPurpose {
    /// generateFlow: provider pick (value is the provider id or None).
    FlowProvider,
}

/// What a confirmed action runs.
enum ConfirmAction {
    /// generateFlow opt-in confirm → continue with allow_expensive.
    FlowOptIn,
    /// generateFlow final confirm → run `generate` as a task.
    FlowGenerate(Box<GenerateFlow>),
}

struct ConfirmModal {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    danger: bool,
    confirm_label: String,
    focus_confirm: bool,
    action: ConfirmAction,
}

struct SelectModal {
    purpose: SelectPurpose,
    list: SelectList<SelectItemValue>,
    title: String,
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

// --- CLI task kinds ---------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum CliTaskKind {
    /// `capability` re-fetch for the task list.
    CapabilityLoad,
    /// `git-context` preview for --git-pane (read-only).
    GitContextPreview,
    /// `generate` run.
    Generate,
}

/// What a finished task does with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Rebuild the task list + store the new capability document.
    CapabilityRefresh,
    /// Push the git-context preview screen, then continue the flow.
    GitContextPreview,
    /// Push the generate result screen.
    PushResult,
}

struct Task {
    rx: mpsc::Receiver<Result<Value, String>>,
    kind: CliTaskKind,
    label: String,
    done: TaskDone,
    cancelled: bool,
}

// --- app ---------------------------------------------------------------------------

struct App {
    target: PinnedTarget,
    /// Raw `capability` payload; None = unavailable (fail closed).
    capability: Option<Value>,
    /// Screen stack; index 0 is always the task list (root).
    stack: Vec<Screen>,
    modal: Option<Modal>,
    status_left: String,
    status_right: String,
    task: Option<Task>,
    task_label: String,
    quit: bool,
    /// In-flight generate flow; every modal in the TUI belongs to it,
    /// so any modal dismissal cancels the flow (TS: a null return
    /// aborts `generateFlow`).
    flow: Option<GenerateFlow>,
    /// Pointer hit regions recorded during the last render (v2 §5).
    hits: HitMap,
    /// Semantic theme (`tui-visual-v1`) resolved at launch.
    theme: Theme,
}

/// Provider select rows carry `Option<String>` — the first row is the
/// "(default provider resolution)" entry whose value is None.
type SelectItemValue = Option<String>;

impl App {
    fn new(target: PinnedTarget, capability: Option<Value>) -> Self {
        let capability_missing = capability.is_none();
        let mut app = App {
            target,
            capability,
            stack: vec![Screen::Tasks(TaskScreen::new(capability_missing))],
            modal: None,
            status_left: String::new(),
            status_right: String::new(),
            task: None,
            task_label: String::new(),
            quit: false,
            flow: None,
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        };
        app.reload_task_list();
        app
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

    /// (Re)build the root task list from the current capability doc.
    fn reload_task_list(&mut self) {
        if let Screen::Tasks(s) = self.stack.first_mut().expect("stack never empty") {
            s.list
                .set_items(effective_tasks(self.capability.as_ref()).iter().map(task_select_item).collect());
        }
    }

    // --- task runner ---------------------------------------------------------

    /// Spawn `cli::run_args` on a worker thread. Cancellation is
    /// cooperative: the result is dropped and the status reads
    /// "cancelled"; the CLI's own timeouts bound the work — for
    /// `generate` the thread keeps running so the agent-path workspace
    /// cleanup `finally` still executes (TS `cancelPolicy: "detach"`).
    fn start_task(
        &mut self,
        kind: CliTaskKind,
        label: &str,
        args: Vec<String>,
        stdin: Option<String>,
        done: TaskDone,
    ) {
        if self.task.is_some() {
            // One op at a time (TS TaskRunner queues; we refuse politely).
            self.set_status_left(&format!("busy: {} still running", self.task_label));
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = cli::run_args(&args, stdin)
                .map(|out| match out {
                    CliOutput::Json(v) => v,
                    CliOutput::Raw(s) => Value::String(s),
                })
                .map_err(|e| cli::cli_error_line(&e));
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
        let detach = kind == CliTaskKind::Generate;
        if task.cancelled {
            self.set_status_left(&if detach {
                format!("{label} cancelled — generation continues in background; result discarded")
            } else {
                format!("{label} cancelled")
            });
            self.status_right.clear();
            return;
        }
        self.status_right.clear();
        match result {
            Ok(payload) => self.handle_task_payload(kind, &done, &payload),
            Err(err) => self.handle_task_error(kind, &done, &label, &err),
        }
    }

    fn handle_task_error(&mut self, _kind: CliTaskKind, done: &TaskDone, label: &str, err: &str) {
        // TS runOp: `${label} ${status}: ${error}` on the status line,
        // then the flow continues (preview) or ends (generate).
        self.set_status_left(&format!("{label} error: {err}"));
        if matches!(done, TaskDone::GitContextPreview) {
            self.flow_step();
        }
    }

    fn handle_task_payload(&mut self, kind: CliTaskKind, done: &TaskDone, payload: &Value) {
        match (kind, done) {
            (CliTaskKind::CapabilityLoad, TaskDone::CapabilityRefresh) => {
                self.capability = Some(payload.clone());
                if let Screen::Tasks(s) = self.top_mut() {
                    s.capability_missing = false;
                }
                self.reload_task_list();
                self.set_status_left("capability refreshed");
            }
            (CliTaskKind::GitContextPreview, TaskDone::GitContextPreview) => {
                let input = as_record(payload.get("input")).cloned().unwrap_or_default();
                let mut lines = vec![
                    format!(
                        "git-context — task {} · pane {}",
                        fmt_value(payload.get("task")),
                        fmt_value(payload.get("pane_id"))
                    ),
                    format!(
                        "repo: {} · branch: {}",
                        fmt_value(payload.get("repo_root")),
                        fmt_value(payload.get("branch"))
                    ),
                    String::new(),
                    "collected input fields (explicit --input values override these):".to_string(),
                ];
                for (key, value) in &input {
                    let rendered = match value {
                        Value::String(s) => format!("{} chars", js_len(s)),
                        other => other.to_string(),
                    };
                    lines.push(format!("  {key}: {rendered}"));
                }
                let sources = payload.get("sources").and_then(Value::as_array);
                if let Some(srcs) = sources.filter(|s| !s.is_empty()) {
                    lines.push(String::new());
                    lines.push("sources:".to_string());
                    for s in srcs {
                        lines.push(format!(
                            "  {}",
                            s.get("command")
                                .map(|c| fmt_value(Some(c)))
                                // TS `fmt(s)` on a record → String(obj)
                                .unwrap_or_else(|| "[object Object]".to_string())
                        ));
                    }
                }
                for w in payload
                    .get("warnings")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|w| w.as_str().map(str::to_string))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default()
                {
                    lines.push(format!("warning: {w}"));
                }
                self.push(Screen::Result(ResultScreen::from_lines(
                    "git context preview",
                    lines,
                    Some(
                        "read-only preview — collect via rebuildup.git git-v1; nothing was generated"
                            .to_string(),
                    ),
                )));
                self.flow_step();
            }
            (CliTaskKind::Generate, TaskDone::PushResult) => {
                self.push(Screen::Result(ResultScreen::from_payload(payload)));
            }
            _ => {}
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

    // --- confirm / prompt / select flows ----------------------------------------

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
        items: Vec<SelectItem<SelectItemValue>>,
        title: &str,
    ) {
        let mut list = SelectList::new("no providers");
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
            ConfirmAction::FlowOptIn => {
                if let Some(flow) = self.flow.as_mut() {
                    flow.allow_expensive = true;
                }
                self.flow_step();
            }
            ConfirmAction::FlowGenerate(flow) => self.run_generate(*flow),
        }
    }

    fn prompt_submit(&mut self, kind: PromptKind, draft: String) {
        self.modal = None;
        match kind {
            PromptKind::ModelOverride => {
                let trimmed = draft.trim();
                if let Some(flow) = self.flow.as_mut() {
                    flow.model = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                self.flow_step();
            }
            PromptKind::GitPane => {
                let trimmed = draft.trim();
                let pane = if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                };
                let Some(flow) = self.flow.as_mut() else {
                    return;
                };
                flow.git_pane = pane.clone();
                if pane.is_none() {
                    self.flow_step();
                    return;
                }
                // Optional `git-context` preview for --git-pane
                // (read-only) — the flow continues when the preview
                // task settles, success or failure.
                let pane = pane.expect("checked above");
                let task_kind = flow.task.kind.clone();
                let args = vec![
                    "git-context".to_string(),
                    "--task".to_string(),
                    task_kind,
                    "--git-pane".to_string(),
                    pane,
                ];
                self.start_task(
                    CliTaskKind::GitContextPreview,
                    "git-context",
                    args,
                    None,
                    TaskDone::GitContextPreview,
                );
            }
            PromptKind::InputField { field, required } => {
                let trimmed = draft.trim();
                if trimmed.is_empty() {
                    if required {
                        self.flow = None;
                        self.set_status_left(&format!("{field} is required — generate aborted"));
                        return;
                    }
                    self.flow_step();
                    return;
                }
                let base_dir = self.target.origin_cwd.clone();
                match resolve_field_value(&draft, base_dir.as_deref()) {
                    Ok(value) => {
                        // `candidates` is the only numeric field.
                        if field == "candidates" {
                            let n: f64 = value.trim().parse().unwrap_or(f64::NAN);
                            if !n.is_finite() || n < 1.0 || n > 5.0 {
                                self.flow = None;
                                self.set_status_left(
                                    "candidates must be a number 1–5 — generate aborted",
                                );
                                return;
                            }
                            if let Some(flow) = self.flow.as_mut() {
                                flow.input.push((
                                    field.clone(),
                                    Value::from(n.floor() as i64),
                                ));
                            }
                        } else if let Some(flow) = self.flow.as_mut() {
                            flow.input.push((field.clone(), Value::String(value)));
                        }
                        self.flow_step();
                    }
                    Err(reason) => {
                        self.flow = None;
                        self.set_status_left(&format!("input {field}: {reason}"));
                    }
                }
            }
        }
    }

    fn resolve_select(&mut self, purpose: SelectPurpose, value: SelectItemValue) {
        match purpose {
            SelectPurpose::FlowProvider => {
                if let Some(flow) = self.flow.as_mut() {
                    flow.provider = value;
                }
                self.flow_step();
            }
        }
    }

    // --- generate flow -----------------------------------------------------------

    /// Enter selection on the root task list → start the generate flow.
    fn start_generate_flow(&mut self, task: TextgenTaskInfo) {
        if !self.gate("generate") {
            return;
        }
        let Some(kind) = TaskKind::parse(&task.kind) else {
            self.set_status_left(&format!("unknown task kind: {}", task.kind));
            return;
        };
        // Expensive-task opt-in: review_guide bills like a multi-step
        // agent investigation. --allow-expensive is per-run and always
        // explicit.
        let mut plan = Vec::new();
        if task.requires_opt_in && !expensive_task_opt_in(self.capability.as_ref()) {
            plan.push(FlowStep::OptInConfirm);
        }
        plan.push(FlowStep::ProviderPick);
        plan.push(FlowStep::ModelPrompt);
        if is_git_task(kind) {
            plan.push(FlowStep::GitPanePrompt);
        }
        for field in &task.input_fields {
            plan.push(FlowStep::FieldPrompt {
                field: field.clone(),
                required: task.required_input.contains(field),
            });
        }
        plan.push(FlowStep::GenerateConfirm);
        self.flow = Some(GenerateFlow {
            task,
            plan,
            step: 0,
            allow_expensive: false,
            provider: None,
            model: None,
            git_pane: None,
            input: Vec::new(),
        });
        self.flow_step();
    }

    /// Advance the generate flow by exactly one step: each step opens a
    /// modal, starts a task (git preview), or finishes (generate run).
    fn flow_step(&mut self) {
        let Some(mut flow) = self.flow.take() else {
            return;
        };
        let Some(step) = flow.plan.get(flow.step).cloned() else {
            self.flow = Some(flow);
            return;
        };
        flow.step += 1;
        match step {
            FlowStep::OptInConfirm => {
                let task_kind = flow.task.kind.clone();
                self.flow = Some(flow);
                self.open_confirm(ConfirmModal {
                    title: format!("{task_kind} requires opt-in"),
                    target_lines: vec![
                        format!("task: {task_kind}"),
                        "runs a multi-step read-only agent investigation".to_string(),
                        "largest subscription cost of any textgen task".to_string(),
                    ],
                    consequence: "pass --allow-expensive for THIS run only? (config guards.expensiveTaskOptIn stays unchanged)".to_string(),
                    danger: false,
                    confirm_label: "Allow this run".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::FlowOptIn,
                });
            }
            FlowStep::ProviderPick => {
                let providers = provider_options(self.capability.as_ref());
                let (default_provider, _) = config_defaults(self.capability.as_ref());
                let mut items: Vec<SelectItem<SelectItemValue>> = vec![SelectItem {
                    value: None,
                    label: "(default provider resolution)".to_string(),
                    detail: [
                        default_provider
                            .map(|p| format!("config default: {p}"))
                            .unwrap_or_else(|| "no config default".to_string()),
                        "agent path preferred over api when both usable".to_string(),
                    ]
                    .join("\n"),
                    disabled: false,
                    disabled_reason: String::new(),
                }];
                for p in providers {
                    items.push(SelectItem {
                        value: Some(p.id.clone()),
                        label: p.id,
                        detail: p.detail,
                        disabled: p.disabled_reason.is_some(),
                        disabled_reason: p.disabled_reason.unwrap_or_default(),
                    });
                }
                self.flow = Some(flow);
                self.open_select(SelectPurpose::FlowProvider, items, "provider");
            }
            FlowStep::ModelPrompt => {
                let (_, default_model) = config_defaults(self.capability.as_ref());
                let placeholder = default_model
                    .map(|m| format!("config default: {m}"))
                    .unwrap_or_default();
                self.flow = Some(flow);
                self.open_prompt(
                    PromptKind::ModelOverride,
                    "Model override (optional — Enter for provider/config default; ignored on agent path)",
                    &placeholder,
                    "",
                );
            }
            FlowStep::GitPanePrompt => {
                let placeholder = self
                    .target
                    .origin_pane_id
                    .as_ref()
                    .map(|p| format!("origin pane: {p}"))
                    .unwrap_or_default();
                self.flow = Some(flow);
                self.open_prompt(
                    PromptKind::GitPane,
                    "Pane id for repo context via rebuildup.git (blank = manual input only)",
                    &placeholder,
                    "",
                );
            }
            FlowStep::FieldPrompt { field, required } => {
                let label = format!(
                    "{field}{} — value or @/path/to/file",
                    if required { " (required)" } else { "" }
                );
                self.flow = Some(flow);
                self.open_prompt(PromptKind::InputField { field, required }, &label, "", "");
            }
            FlowStep::GenerateConfirm => {
                // Confirm: exact run parameters + consequence. Field
                // VALUES stay out of the dialog — names and sizes only.
                let mut target_lines = vec![
                    format!("task: {} ({})", flow.task.kind, flow.task.output),
                    format!(
                        "provider: {}",
                        flow.provider.clone().unwrap_or_else(|| "default resolution".to_string())
                    ),
                ];
                if let Some(m) = &flow.model {
                    target_lines.push(format!("model: {m}"));
                }
                if let Some(g) = &flow.git_pane {
                    target_lines.push(format!("git pane: {g}"));
                }
                if flow.input.is_empty() {
                    target_lines.push("input: (none — git pane may supply fields)".to_string());
                } else {
                    target_lines.push("input:".to_string());
                    for (k, v) in &flow.input {
                        let rendered = match v {
                            Value::Number(n) => n.to_string(),
                            Value::String(s) => format!("{} chars", js_len(s)),
                            other => other.to_string(),
                        };
                        target_lines.push(format!("  {k}: {rendered}"));
                    }
                }
                target_lines.push(format!(
                    "target: {}",
                    format_target_label(&self.target)
                ));
                let mut consequence = "spawns a provider agent pane (visible in herdr, interruptible) or calls a configured API generator; the result is shown here ONLY — textgen persists nothing and applies nothing".to_string();
                if flow.allow_expensive {
                    consequence.push_str("; --allow-expensive passed for this run");
                }
                let confirmed_flow = flow.clone();
                self.open_confirm(ConfirmModal {
                    title: format!("Generate {}?", flow.task.kind),
                    target_lines,
                    consequence,
                    danger: false,
                    confirm_label: "Generate".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::FlowGenerate(Box::new(confirmed_flow)),
                });
            }
        }
    }

    /// Final step: run `generate` with the collected spec. Input JSON is
    /// fed via stdin; cancel detaches so the agent workspace cleanup
    /// `finally` still runs.
    fn run_generate(&mut self, flow: GenerateFlow) {
        let timeout = generate_timeout_ms(&flow.task.kind);
        let args = build_generate_args(
            &flow.task.kind,
            flow.provider.as_deref(),
            flow.model.as_deref(),
            flow.git_pane.as_deref(),
            flow.allow_expensive,
            timeout,
        );
        let input = flow.input_json();
        self.start_task(
            CliTaskKind::Generate,
            "generate",
            args,
            Some(input),
            TaskDone::PushResult,
        );
    }

    /// Re-fetch `capability` (read-only) and rebuild the task list.
    fn refresh_capability(&mut self) {
        self.start_task(
            CliTaskKind::CapabilityLoad,
            "capability",
            vec!["capability".to_string()],
            None,
            TaskDone::CapabilityRefresh,
        );
    }

    // --- rendering ------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        frame.render_widget(Clear, area);
        // The tasks console owns the full frame under tui-visual-v2
        // (its status band carries the notice + hints); a pushed
        // Result screen keeps the chromeless canvas + status strip
        // split (tui-visual-v1 §4.5).
        if matches!(self.top(), Screen::Result(_)) {
            // Transient status only — empty keeps the canvas footer as
            // the single persistent footer row.
            let status = format!(
                "{}{}",
                if self.status_left.is_empty() {
                    String::new()
                } else {
                    format!("{}  ", self.status_left)
                },
                self.status_right
            );
            let has_status = !status.is_empty();
            let chunks = ratatui::layout::Layout::vertical([
                ratatui::layout::Constraint::Min(0),
                ratatui::layout::Constraint::Length(if has_status { 1 } else { 0 }),
            ])
            .split(area);
            self.render_screen(frame, chunks[0]);
            if has_status {
                frame.render_widget(
                    Paragraph::new(clip(&status, chunks[1].width as usize))
                        .style(self.theme.muted),
                    chunks[1],
                );
            }
        } else {
            self.render_console(frame, area);
        }
        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
    }

    /// Chromeless scroll canvas for the Result screen (tui-visual-v1
    /// §4.5): bold title with the ` copy ` affordance right-aligned on
    /// the same row, `─` rule, wrapped body, muted footer lines, and a
    /// right-aligned `n/m` position footer.
    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let (title, copy_enabled) = match self.top() {
            Screen::Result(s) => (
                s.title.clone(),
                s.payload.is_some() && area.height >= 4 && area.width >= 40,
            ),
            Screen::Tasks(_) => (String::new(), false),
        };
        let width = area.width as usize;
        if width == 0 || area.height == 0 {
            return;
        }
        // Title row + rule.
        let mut title_spans: Vec<Span<'static>> = vec![Span::styled(
            format!(" {}", clip(&sanitize_display(&title), width.saturating_sub(14))),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        if copy_enabled {
            let (btn, w) = button("copy", ButtonKind::Secondary, true, false, &theme);
            let used = 1 + UnicodeWidthStr::width(title_spans[0].content.as_ref());
            let gap = (width as u16).saturating_sub(used as u16 + w);
            title_spans.push(Span::raw(" ".repeat(gap as usize)));
            title_spans.extend(btn);
            self.hits.push(
                HIT_RESULT_COPY,
                Rect::new(area.x + width as u16 - w, area.y, w, 1),
            );
        }
        frame.render_widget(
            Paragraph::new(Line::from(title_spans)),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height > 1 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    "─".repeat(width),
                    theme.border,
                ))),
                Rect::new(area.x, area.y + 1, area.width, 1),
            );
        }
        let body_area = Rect::new(
            area.x,
            area.y + 2,
            area.width,
            area.height.saturating_sub(3),
        );
        let height = body_area.height as usize;
        match self.top_mut() {
            Screen::Result(s) => {
                let footer_lines = s
                    .footer
                    .as_ref()
                    .map(|f| wrap_text(f, width.saturating_sub(2).max(10)))
                    .unwrap_or_default();
                let body_h = height
                    .saturating_sub(footer_lines.len())
                    .saturating_sub(1)
                    .max(1);
                let wrapped: Vec<String> = s
                    .source
                    .iter()
                    .flat_map(|l| wrap_text(&sanitize_display(l), width.saturating_sub(2).max(1)))
                    .collect();
                let max_scroll = wrapped.len().saturating_sub(body_h);
                s.scroll = s.scroll.min(max_scroll);
                let view: Vec<String> = wrapped
                    .iter()
                    .skip(s.scroll)
                    .take(body_h)
                    .cloned()
                    .collect();
                let mut lines: Vec<Line> = Vec::new();
                for v in &view {
                    lines.push(Line::from(Span::styled(
                        clip(v, width),
                        theme.foreground,
                    )));
                }
                while lines.len() + footer_lines.len() + 1 < height {
                    lines.push(Line::from(""));
                }
                for f in &footer_lines {
                    lines.push(Line::from(Span::styled(
                        clip(f, width),
                        theme.muted,
                    )));
                }
                let pos = if wrapped.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", (s.scroll + 1).min(wrapped.len()), wrapped.len())
                };
                lines.push(Line::from(Span::styled(
                    pad_start(&pos, width),
                    theme.muted,
                )));
                lines.truncate(height);
                frame.render_widget(Paragraph::new(lines), body_area);
            }
            Screen::Tasks(_) => {}
        }
    }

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
            Some(Modal::Select(mut sel)) => {
                // Compact raised dialog sized to the filtered list
                // (header + blank + items + 2 borders).
                let want = sel.list.filtered_len()
                    + usize::from(sel.list.filter_active || !sel.list.committed_filter.is_empty())
                    + 3;
                let list_h = want.clamp(6, 18).min(area.height.saturating_sub(8) as usize);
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
                let (lines, top, chrome, rows) =
                    sel.list.render_panel(&theme, inner.width as usize, body_h);
                let mut all: Vec<Line<'static>> = vec![
                    dialog_header(&sel.title, "esc", &theme, inner.width),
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
                self.modal = Some(Modal::Select(sel));
            }
            Some(Modal::Confirm(c)) => {
                let c = *c;
                let (confirm_rect, cancel_rect) = render_confirm_box(
                    frame,
                    area,
                    &c.title,
                    &c.target_lines,
                    &c.consequence,
                    c.danger,
                    &c.confirm_label,
                    "cancel",
                    c.focus_confirm,
                    &theme,
                );
                self.hits.push(HIT_CONFIRM_YES, confirm_rect);
                self.hits.push(HIT_CONFIRM_NO, cancel_rect);
                self.modal = Some(Modal::Confirm(Box::new(c)));
            }
            None => {}
        }
    }

    // --- key handling ----------------------------------------------------------------

    // --- v2 console surface (tui-surfaces/v2, ADR-0039) ----------------------

    /// Mouse handling (tui-surfaces/v2 §5): console hit regions select
    /// task rows and activate chips; the wheel scrolls the expanded
    /// result or nudges the task selection. Modal overlays take their
    /// hits from `render_modal` (confirm buttons, select rows); the
    /// expanded result's copy chip comes from `render_screen`.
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
                    Screen::Result(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                    }
                    Screen::Tasks(s) => s.list.nudge(delta),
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

    /// Dispatch a console/expanded hit id recorded during render.
    /// Console hits only act while the Tasks screen is on top — the
    /// expanded result owns the pointer then.
    fn dispatch_hit(&mut self, id: HitId) {
        if id == HIT_RESULT_COPY {
            if matches!(self.top(), Screen::Result(_)) {
                self.copy_result();
            }
            return;
        }
        if !matches!(self.top(), Screen::Tasks(_)) {
            return;
        }
        match id {
            HIT_GENERATE => self.generate_selected(),
            HIT_REFRESH => self.refresh_capability(),
            _ => {
                if id >= HIT_ITEM_BASE {
                    if let Screen::Tasks(s) = self.top_mut() {
                        s.list
                            .select_filtered_position((id - HIT_ITEM_BASE) as usize);
                    }
                }
            }
        }
    }

    /// Enter/click equivalent of the task list's OpenDetail: start
    /// the generate flow for the selected task.
    fn generate_selected(&mut self) {
        let task = match self.top() {
            Screen::Tasks(s) => s
                .list
                .selected()
                .filter(|i| !i.disabled)
                .map(|i| i.value.clone()),
            _ => None,
        };
        if let Some(task) = task {
            self.start_generate_flow(task);
        }
    }

    /// `c` key equivalent: copy the result payload to the clipboard.
    fn copy_result(&mut self) {
        if let Screen::Result(s) = self.top() {
            if let Some(payload) = &s.payload {
                let text = result_clipboard_text(payload);
                match copy_to_clipboard(&text) {
                    Ok(()) => self.set_status_left("result copied to clipboard"),
                    Err(reason) => self.set_status_left(&format!(
                        "clipboard unavailable ({reason}) — select/copy manually"
                    )),
                }
            }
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
                    let picked = sel.list.selected().map(|i| i.value.clone());
                    match picked {
                        Some(value) if sel.list.selected().map(|i| !i.disabled).unwrap_or(false) => {
                            let purpose = sel.purpose.clone();
                            self.resolve_select(purpose, value);
                        }
                        _ => {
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
                        let action = c.action;
                        self.confirm_accepted(action);
                    } else {
                        self.modal = Some(Modal::Confirm(c));
                    }
                } else if id == HIT_CONFIRM_NO {
                    // Cancel — the flow dies with the modal (TS: a
                    // null return aborts generateFlow).
                    self.flow = None;
                } else {
                    self.modal = Some(Modal::Confirm(c));
                }
            }
            other => {
                self.modal = other;
            }
        }
    }

    /// v2 console (tui-visual-v2 §2.1/§3.11.1): four bands — context
    /// strip with task count + capability state and the surface
    /// actions (generate — capability- and selection-gated — /
    /// refresh), scope strip with the `/` filter field or transient
    /// status, body rows via `render_list_row` (task kind primary,
    /// description muted, OPT-IN/disabled badges) plus the wide
    /// detail pane, status strip with boundary-safe hints, transient
    /// notice, and scroll position. Capability-missing renders the
    /// honest warning banner above the list; the Result screen stays
    /// a chromeless canvas (§3.11.2).
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let width = bands.context.width;

        // --- context strip: identity · capability + actions -----------
        let count = match self.stack.first() {
            Some(Screen::Tasks(t)) => format!("{} tasks", t.list.filtered_len()),
            _ => String::new(),
        };
        let capability_missing = matches!(
            self.stack.first(),
            Some(Screen::Tasks(t)) if t.capability_missing
        );
        let mut left: Vec<Span<'static>> = vec![Span::styled(
            format!(" textgen — {} ", count),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        if !count.is_empty() {
            left.push(Span::styled(
                if capability_missing {
                    " capability ⚠"
                } else {
                    " capability ✓"
                },
                if capability_missing {
                    theme.warning
                } else {
                    theme.success
                },
            ));
        }
        let selected_ok = matches!(
            self.stack.first(),
            Some(Screen::Tasks(t)) if t.list.selected().map(|i| !i.disabled).unwrap_or(false)
        );
        let actions = vec![
            RowAction::secondary(
                "generate",
                selected_ok
                    && mutation_allowed(self.capability.as_ref(), "generate").allowed,
            ),
            RowAction::secondary("refresh", true),
        ];
        let ctx_hits = [HIT_GENERATE, HIT_REFRESH];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits) {
            self.hits
                .push(id, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
        }

        // --- scope strip: filter field or selected-task summary --------
        let scope_line = if let Some(Screen::Tasks(t)) = self.stack.first() {
            if t.list.filter_active {
                Line::from(vec![
                    Span::styled(" / ", theme.primary),
                    Span::styled(
                        format!("{}▏", sanitize_display(&t.list.filter_draft)),
                        theme.primary,
                    ),
                ])
            } else if !t.list.committed_filter.is_empty() {
                Line::from(Span::styled(
                    format!(" filter: {}", sanitize_display(&t.list.committed_filter)),
                    theme.primary,
                ))
            } else {
                // §3.11.1: no selected-task echo — the scope band
                // carries transient status only; task facts live on
                // the row and in the preview canvas.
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
                    format!(" {}", ellipsize(&status, width as usize - 1)),
                    theme.muted,
                ))
            }
        } else {
            Line::from("")
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: task rows -------------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        let Some(Screen::Tasks(s)) = self.stack.first_mut() else {
            return;
        };
        let mut y = body.y;
        let mut lines: Vec<Line<'static>> = Vec::new();
        if s.capability_missing {
            lines.push(Line::from(Span::styled(
                clip(
                    "capability document unavailable — generate is disabled (fail closed); task list falls back to the built-in registry",
                    width as usize,
                ),
                theme.warning,
            )));
            y += 1;
        }
        let inner_h = body_h.saturating_sub(lines.len()).max(1);
        let inner = Rect::new(body.x, y, body.width, inner_h as u16);
        // §3.11.1: at wide width the selected task gets an adjacent
        // detail pane — the row keeps a short purpose, the pane shows
        // the full explanation plus the opt-in warning.
        let (list_rect, detail_rect) = if WidthMode::for_width(inner.width).master_detail() {
            match master_detail(inner, (inner.width as f64 * 0.45) as u16) {
                Some((l, d)) => (l, Some(d)),
                None => (inner, None),
            }
        } else {
            (inner, None)
        };

        let f = s.list.filtered_indices();
        let n = f.len();
        s.list.clamp_cursor();
        if s.list.cursor < s.list.scroll_top {
            s.list.scroll_top = s.list.cursor;
        } else if s.list.cursor >= s.list.scroll_top + inner_h {
            s.list.scroll_top = s.list.cursor + 1 - inner_h;
        }
        s.list.scroll_top = s.list.scroll_top.min(n.saturating_sub(inner_h));

        if n == 0 {
            lines.push(Line::from(Span::styled(
                format!("  {}", s.list.empty_text),
                theme.muted,
            )));
            lines.truncate(body_h);
            frame.render_widget(Paragraph::new(lines), body);
            return;
        }

        let rows = inner_h.min(n.saturating_sub(s.list.scroll_top));
        for i in 0..rows {
            let row_idx = f[s.list.scroll_top + i];
            let item = &s.list.items[row_idx];
            let is_sel = row_idx == s.list.cursor;
            // §3.11.1 row anatomy: display label primary + short
            // purpose muted + OPT-IN/disabled badges; the internal
            // enum key lives in detail/raw views only.
            let mut row = ListRow::new(&task_display_label(&item.value.kind));
            row.marker = Some((
                if is_sel { "▌ " } else { "  " }.to_string(),
                if is_sel { theme.primary } else { theme.muted },
            ));
            row.metadata = item.value.description.clone();
            if item.value.requires_opt_in {
                row.badges.push(Badge::plain(
                    "OPT-IN (expensive)",
                    theme.warning,
                    20,
                ));
            }
            if item.disabled {
                row.primary_style = Some(theme.disabled);
                if !item.disabled_reason.is_empty() {
                    row.badges.push(Badge::plain(
                        &ellipsize(&item.disabled_reason, 24),
                        theme.disabled,
                        10,
                    ));
                }
            }
            row.selected = is_sel;
            let composed = render_list_row(&row, list_rect.width, &theme);
            let ry = list_rect.y + i as u16;
            self.hits.push(
                HIT_ITEM_BASE + (s.list.scroll_top + i) as HitId,
                Rect::new(list_rect.x, ry, list_rect.width, 1),
            );
            frame.render_widget(
                Paragraph::new(composed.line),
                Rect::new(list_rect.x, ry, list_rect.width, 1),
            );
        }
        if let Some(pane) = detail_rect {
            task_detail_pane(&theme, frame, pane, s.list.selected());
        }
        if !lines.is_empty() {
            // Capability banner occupies body rows above the list.
            frame.render_widget(
                Paragraph::new(lines),
                Rect::new(body.x, body.y, body.width, (body_h - inner_h) as u16),
            );
        }

        // --- status strip: notice + hints + scroll position ------------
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
        let hint_src = if status.is_empty() {
            "enter generate · / filter · r refresh · c copy · esc/q quit".to_string()
        } else {
            format!("{} · enter generate · / filter · r refresh · c copy · esc/q quit", status)
        };
        let pos = if n > inner_h {
            format!(" {}/{} ", s.list.filtered_position() + 1, n)
        } else {
            String::new()
        };
        let hint_budget = (bands.status.width as usize).saturating_sub(pos.len() + 1);
        let fitted = fit_console_hint_text(&hint_src, hint_budget.max(10) as u16);
        let mut fspans = vec![Span::styled(format!(" {}", fitted), theme.muted)];
        if !pos.is_empty() {
            let used: usize = fspans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let gap = (bands.status.width as usize).saturating_sub(used + pos.len());
            fspans.push(Span::raw(" ".repeat(gap)));
            fspans.push(Span::styled(pos, theme.muted));
        }
        frame.render_widget(
            Paragraph::new(Line::from(fspans)),
            bands.status,
        );
    }
    fn handle_key(&mut self, ev: &KeyEvent) {
        if ev.kind != KeyEventKind::Press {
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(ev);
            return;
        }
        if self.task.is_some() {
            // Esc cancels the running op cooperatively (generate
            // detaches — the worker thread finishes and cleans up).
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

    fn apply_key_act(&mut self, act: KeyAct) {
        match act {
            KeyAct::None => {}
            KeyAct::Quit => self.quit = true,
            KeyAct::Pop => self.pop(),
            KeyAct::Generate(task) => self.start_generate_flow(task),
            KeyAct::Refresh => self.refresh_capability(),
            KeyAct::CopyResult => {
                if let Screen::Result(s) = self.top() {
                    if let Some(payload) = &s.payload {
                        let text = result_clipboard_text(payload);
                        match copy_to_clipboard(&text) {
                            Ok(()) => self.set_status_left("result copied to clipboard"),
                            Err(reason) => self.set_status_left(&format!(
                                "clipboard unavailable ({reason}) — select/copy manually"
                            )),
                        }
                    }
                }
            }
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
                        // Cancelled — the taken modal is dropped and the
                        // flow dies with it (TS: null return aborts).
                        self.flow = None;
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
                        // Esc/q — dismiss the picker; the flow dies.
                        self.flow = None;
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
                            // Cancelled — drop the modal; the flow dies.
                            self.flow = None;
                            return;
                        }
                        _ => {}
                    },
                    KeyCode::Tab | KeyCode::BackTab => {
                        c.focus_confirm = !c.focus_confirm;
                    }
                    KeyCode::Esc => {
                        self.flow = None;
                        return;
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Confirm(Box::new(c)));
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
                clip(&sanitize_display(placeholder), input_budget.saturating_sub(1)),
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
    let mut all: Vec<Line<'static>> = vec![
        dialog_header(label, "esc", theme, inner_w),
        Line::from(""),
    ];
    all.extend(lines);
    frame.render_widget(Paragraph::new(all).block(block), rect);
}

// --- per-screen key handling (free fns so `App` methods stay borrowable) ---------

enum KeyAct {
    None,
    Quit,
    Pop,
    Generate(TextgenTaskInfo),
    Refresh,
    CopyResult,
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
        Screen::Tasks(t) => task_screen_key_action(t, ev),
        Screen::Result(r) => result_screen_key_action(r, ev),
    }
}

fn task_screen_key_action(s: &mut TaskScreen, ev: &KeyEvent) -> KeyAct {
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::Generate(item.value.clone()),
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
        'r' | 'R' => KeyAct::Refresh,
        _ => KeyAct::None,
    }
}

fn result_screen_key_action(s: &mut ResultScreen, ev: &KeyEvent) -> KeyAct {
    // `c` copies the raw result — explicit action, before scroll keys.
    if s.payload.is_some() && plain_char(ev, 'c') {
        return KeyAct::CopyResult;
    }
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind == KeyEventKind::Press && (ev.code == KeyCode::Esc || plain_char(ev, 'q')) {
        return KeyAct::Pop;
    }
    KeyAct::None
}

// --- mutation gating ---------------------------------------------------------------

/// Fail-closed gate: a missing capability document disables ALL
/// mutations (honest unsupported). `command` is the CLI command path
/// exactly as listed in `mutation_commands`.
struct MutationGate {
    allowed: bool,
    reason: Option<String>,
}

fn mutation_allowed(capability: Option<&Value>, command: &str) -> MutationGate {
    let Some(cap) = capability else {
        return MutationGate {
            allowed: false,
            reason: Some(
                "capability document unavailable — mutations disabled (fail closed)".to_string(),
            ),
        };
    };
    if cap.get("read_only") == Some(&Value::Bool(true)) {
        return MutationGate {
            allowed: false,
            reason: Some("plugin reports read_only".to_string()),
        };
    }
    let commands: Vec<String> = cap
        .get("mutation_commands")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|c| c.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if !commands.iter().any(|c| c == command) {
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

// --- entry points -------------------------------------------------------------------

fn fetch_capability() -> Option<Value> {
    match cli::run_args(&["capability".to_string()], None) {
        Ok(CliOutput::Json(v)) => Some(v),
        _ => None,
    }
}

fn tui_main(_args: &[String]) -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    // Capability document for task/provider metadata + mutation gating
    // (fail closed on error — generate stays disabled, honestly).
    let capability = fetch_capability();

    let mut app = App::new(target.clone(), capability);

    let title = format!(
        "TextGen v{PLUGIN_VERSION} — {}",
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("textgen tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(
        io::stdout(),
    )) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("textgen tui: {e}");
            return 1;
        }
    };
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::event::EnableMouseCapture
    );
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

    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::event::DisableMouseCapture
    );
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    crossterm::terminal::disable_raw_mode().ok();
    let _ = writeln!(io::stdout(), "{title}");
    let _ = writeln!(io::stdout(), "textgen tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("textgen tui: {e}");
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
                "usage: textgen tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)"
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
    use super::*;

    fn task(kind: &str) -> TextgenTaskInfo {
        TextgenTaskInfo {
            kind: kind.to_string(),
            description: "purpose".to_string(),
            paths: vec![],
            input_fields: vec![],
            required_input: vec![],
            output: "text".to_string(),
            requires_opt_in: false,
        }
    }

    #[test]
    fn display_labels_match_contract() {
        let cases = [
            ("thread_title", "Thread title"),
            ("branch_name", "Branch name"),
            ("commit_message", "Commit message"),
            ("pr_content", "PR content"),
            ("review_guide", "Review guide"),
            ("next_prompt", "Next prompt"),
        ];
        for (kind, label) in cases {
            assert_eq!(task_display_label(kind), label);
        }
        assert_eq!(task_display_label("custom_kind"), "custom kind");
    }

    #[test]
    fn select_item_uses_display_label_and_keeps_kind_in_detail() {
        let item = task_select_item(&task("commit_message"));
        assert!(item.label.contains("Commit message"), "{}", item.label);
        assert!(!item.label.contains("commit_message"), "{}", item.label);
        assert!(item.detail.contains("kind: commit_message"), "{}", item.detail);
    }
}
