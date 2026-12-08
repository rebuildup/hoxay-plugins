//! rebuildup.checkpoints interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui-v1.md; native Rust
//! port of `tui.ts` + `tui-support.ts` + `tui-views.ts` for #328).
//!
//! Modes:
//!   `checkpoints tui open`  `open` action helper: pins the origin
//!                           context and calls `plugin.pane.open`
//!                           (placement "tab"), then exits promptly.
//!   `checkpoints tui main`  pane entrypoint (`[[panes]] id="main"`):
//!                           the interactive checkpoint browser.
//!
//! Unlike the TS implementation (which spawned `src/cli.ts` per op),
//! JSON commands run the CLI cores IN-PROCESS via `cli::run_args` —
//! same argv → same payload/failure, no self-respawn (ADR-0036 pattern,
//! same as the secrets/controls/machines ports). Long ops (restore,
//! save, gc) run on a worker thread so the UI stays responsive; the
//! CLI's own per-git-call timeouts bound the work.
//!
//! Safety contract (ADR-0033 §3 / tui-v1 §5):
//! - read-only open: every read passes `--no-drain`, so the lazy
//!   pending-capture drain never fires implicitly; `a` is the only TUI
//!   path that drains (explicit `list` invocation, same as the CLI).
//! - explicit target: `create`/`save` name the pinned origin pane id or
//!   an explicitly entered repo path; `HERDR_PANE_ID` (the UI pane) is
//!   never consulted because every pane-resolving command gets its
//!   target as an explicit argv element.
//! - stale generation: `revalidate` re-reads `show <id>` before
//!   restore/delete; the CLI's own ref/isolation checks remain the
//!   final authority at apply time.
//! - mutation gating: `mutationAllowed` against the `capability`
//!   document; denied ops render disabled-with-reason.
//! - irreversible confirmation: every mutation confirms with exact
//!   target + consequence; restore/delete/group-restore/retention-apply
//!   are `danger`.
//! - honest unsupported: CLI/git/socket failures render their real
//!   `kind: message`, never a fabricated success.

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
use hoxay_tui::elements::{
    button, dialog_footer, dialog_header, pad_row, ButtonKind, FieldState, HitMap,
};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize, pad_end, pad_start, wrap_text};
use hoxay_tui::theme::Theme;

use crate::cli::{self, CliFailure};
use crate::state::{load_state, session_key_for, CheckpointEntry, PLUGIN_ID};

const PLUGIN_VERSION: &str = "0.4.0";
const LIST_LIMIT: usize = 500;

// --- pinned target identity -------------------------------------------------

/// Origin context captured at launch. Fields are `None` when unknown —
/// the UI must render that honestly rather than guess "current" focus.
#[derive(Clone, Default)]
struct PinnedTarget {
    /// Workspace the UI was launched from (pane placement target).
    workspace_id: Option<String>,
    tab_id: Option<String>,
    /// Origin focused pane at launch — the default `create` target.
    origin_pane_id: Option<String>,
    /// Origin cwd — a repo-path hint for `create --repo`, never auto-applied.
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

// --- payload → view formatting (pure, ported from tui-support.ts) --------------

fn as_record(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn as_array_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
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
        Some(other) => other
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| other.to_string()),
    }
}

/// Checkpoint `kind` with the contract's pre-#74 default applied.
fn checkpoint_kind(entry: &CheckpointEntry) -> &str {
    entry.kind.as_deref().unwrap_or("manual")
}

/// Short id label: first 8 chars of the checkpoint id.
fn short_id(id: &str) -> &str {
    if id.len() > 8 {
        &id[..8]
    } else {
        id
    }
}

fn repo_basename(repo_root: &str) -> String {
    let normalized = repo_root.trim_end_matches(['/', '\\']);
    normalized
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(repo_root)
        .to_string()
}

/// §3.5.1 repo grouping order: first-appearance order in the payload
/// (most recent repo first); members keep payload order within a repo.
fn repo_group_order(entries: &[CheckpointEntry]) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    for e in entries {
        let b = repo_basename(&e.repo_root);
        if !order.contains(&b) {
            order.push(b);
        }
    }
    order
}

/// Type guard for a `checkpoints` array element in a `list` payload.
fn as_checkpoint(v: &Value) -> Option<CheckpointEntry> {
    serde_json::from_value::<CheckpointEntry>(v.clone()).ok()
}

/// Extract the checkpoint list from a `list` payload.
fn as_checkpoints(payload: &Value) -> Vec<CheckpointEntry> {
    payload
        .get("checkpoints")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(as_checkpoint).collect())
        .unwrap_or_default()
}

/// Select-list row for one checkpoint entry.
fn checkpoint_select_item(entry: &CheckpointEntry) -> SelectItem<CheckpointEntry> {
    let kind = checkpoint_kind(entry);
    let mut label_parts = vec![short_id(&entry.id).to_string(), format!("[{kind}]")];
    if let Some(label) = entry.label.as_deref().filter(|l| !l.is_empty()) {
        label_parts.push(label.to_string());
    }
    if let Some(group) = &entry.group_id {
        label_parts.push(format!("group:{}", short_id(group)));
    }
    let badges = label_parts.join(" ");
    let branch = entry.branch.as_deref().unwrap_or("detached");
    let mut detail_lines = vec![
        format!("id: {}", entry.id),
        format!(
            "repo: {} ({})",
            entry.repo_root,
            repo_basename(&entry.repo_root)
        ),
        format!("ref: {}", entry.ref_),
        format!("commit: {} · head: {}", entry.commit, entry.head_sha),
        format!("branch: {branch} · created: {}", entry.created_at),
        format!(
            "kind: {kind}{}",
            entry
                .group_id
                .as_ref()
                .map(|g| format!(" · group: {g}"))
                .unwrap_or_default()
        ),
    ];
    if let Some(summary) = entry.files_summary.as_deref().filter(|s| !s.is_empty()) {
        detail_lines.push(format!(
            "files: {}{}",
            if entry.files_summary_truncated == Some(true) {
                "(truncated) "
            } else {
                ""
            },
            summary
        ));
    }
    if let Some(submodules) = &entry.submodules {
        if !submodules.is_empty() {
            detail_lines.push(format!(
                "submodules: {} gitlink(s) recorded",
                submodules.len()
            ));
        }
    }
    SelectItem {
        value: entry.clone(),
        label: format!("{badges} — {}", entry.created_at),
        detail: detail_lines.join("\n"),
    }
}

/// Compact relative age for list metadata (`created_at` is ISO-8601;
/// unparseable values fall back to the raw timestamp tail).
fn age_label(created_at: &str) -> String {
    let Ok(ts) = chrono::DateTime::parse_from_rfc3339(created_at) else {
        return created_at.chars().take(10).collect();
    };
    let secs = (chrono::Utc::now() - ts.with_timezone(&chrono::Utc)).num_seconds().max(0);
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

/// §3.5.1 console row: human label primary; unnamed checkpoints fall
/// back to the age alone (the repo group header already names the
/// repo and the metadata carries `branch · age` — the timestamp must
/// appear only once per row). id/SHA/group id live in detail only.
fn checkpoint_list_row(
    item: &SelectItem<CheckpointEntry>,
    is_sel: bool,
    theme: &Theme,
) -> ListRow {
    let e = &item.value;
    let kind = checkpoint_kind(e);
    let age = age_label(&e.created_at);
    let branch = e.branch.as_deref().unwrap_or("detached");
    let unnamed = e.label.as_deref().filter(|l| !l.is_empty()).is_none();
    // #549 R3-03: an unnamed checkpoint says so — the age alone read
    // as a title ("2d main"). `unnamed checkpoint · <age>` keeps the
    // timestamp without implying it is a name.
    let primary = match e.label.as_deref().filter(|l| !l.is_empty()) {
        Some(label) => label.to_string(),
        None => format!("unnamed checkpoint · {}", age),
    };
    let mut row = ListRow::new(&primary);
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    // Repo is group-common (header); age already sits in the primary
    // fallback for unnamed rows — never repeat either.
    row.metadata = if unnamed {
        branch.to_string()
    } else {
        format!("{} · {}", branch, age)
    };
    if kind != "manual" {
        row.badges.push(Badge::plain(kind, theme.muted, 8));
    }
    if e.files_summary_truncated == Some(true) {
        row.badges.push(Badge::plain("trunc", theme.muted, 4));
    }
    row
}

/// Header lines describing one checkpoint (detail view top section).
fn checkpoint_header_lines(entry: &CheckpointEntry) -> Vec<String> {
    let kind = checkpoint_kind(entry);
    let branch = entry.branch.as_deref().unwrap_or("detached");
    let mut lines = vec![
        format!("id: {}", entry.id),
        format!(
            "kind: {kind}{}",
            entry
                .group_id
                .as_ref()
                .map(|g| format!(" · group: {g}"))
                .unwrap_or_default()
        ),
        format!("repo: {}", entry.repo_root),
        format!("ref: {}", entry.ref_),
        format!("commit: {}", entry.commit),
        format!("head: {} · branch: {branch}", entry.head_sha),
        format!("created: {}", entry.created_at),
    ];
    if let Some(label) = entry.label.as_deref().filter(|l| !l.is_empty()) {
        lines.push(format!("label: {label}"));
    }
    if let Some(summary) = entry.files_summary.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!(
            "files: {}{}",
            if entry.files_summary_truncated == Some(true) {
                "(truncated) "
            } else {
                ""
            },
            summary
        ));
    }
    if let Some(submodules) = &entry.submodules {
        if !submodules.is_empty() {
            lines.push(format!(
                "submodules: {} (worktree contents not captured)",
                submodules.join(", ")
            ));
        }
    }
    lines
}

fn describe_diff_side(side: Option<&Value>) -> String {
    let Some(s) = as_record(side) else {
        return "?".to_string();
    };
    if s.get("kind").and_then(Value::as_str) == Some("head") {
        return "HEAD".to_string();
    }
    let id = s.get("id").and_then(Value::as_str).unwrap_or("?");
    format!("{} ({id})", short_id(id))
}

/// Format a `show` payload for a read-only detail view.
fn format_show_payload(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    match payload.get("checkpoint").and_then(as_checkpoint) {
        Some(entry) => lines.extend(checkpoint_header_lines(&entry)),
        None => lines.push("show — checkpoint payload missing".to_string()),
    }
    if let Some(reference) = as_record(payload.get("ref")) {
        let exists = reference.get("exists").and_then(Value::as_bool) == Some(true);
        lines.push(format!(
            "ref {}: {}",
            fmt_value(reference.get("name")),
            if exists {
                format!("exists ({})", fmt_value(reference.get("oid")))
            } else {
                "MISSING — state entry is stale".to_string()
            }
        ));
    }
    if let Some(summary) = as_record(payload.get("summary")) {
        let output = summary.get("output").and_then(Value::as_str).unwrap_or("");
        lines.push("--- git show ---".to_string());
        if output.is_empty() {
            lines.push("(empty summary)".to_string());
        } else {
            lines.extend(output.split('\n').map(str::to_string));
        }
        if summary.get("truncated").and_then(Value::as_bool) == Some(true) {
            lines.push("(summary truncated by --max-bytes)".to_string());
        }
    } else if let Some(err) = payload
        .get("summary_error")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("summary unavailable: {err}"));
    }
    lines
}

/// Format a `diff` payload (patch text) for a scrollable viewer.
fn format_diff_payload(payload: &Value) -> Vec<String> {
    let mut lines = vec![
        format!(
            "diff {} → {}",
            describe_diff_side(payload.get("a")),
            describe_diff_side(payload.get("b"))
        ),
        format!("repo: {}", fmt_value(payload.get("repo_root"))),
    ];
    if payload.get("truncated").and_then(Value::as_bool) == Some(true) {
        lines.push(format!(
            "(patch truncated at {} bytes — raise --max-bytes via CLI for more)",
            fmt_value(payload.get("bytes"))
        ));
    } else {
        lines.push(format!("bytes: {}", fmt_value(payload.get("bytes"))));
    }
    let patch = payload.get("patch").and_then(Value::as_str).unwrap_or("");
    lines.push("--- patch ---".to_string());
    if patch.is_empty() {
        lines.push("(empty diff)".to_string());
    } else {
        lines.extend(patch.split('\n').map(str::to_string));
    }
    lines
}

/// Format a `plan` payload (restore preview — advisory, no mutation).
fn format_plan_payload(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    match payload.get("checkpoint").and_then(as_checkpoint) {
        Some(entry) => {
            lines.push(format!(
                "restore plan — {} ({})",
                entry.id,
                checkpoint_kind(&entry)
            ));
            lines.push(format!(
                "repo: {} · commit: {}",
                fmt_value(payload.get("repo_root")),
                fmt_value(payload.get("commit"))
            ));
        }
        None => {
            lines.push("restore plan".to_string());
            lines.push(format!(
                "repo: {} · commit: {}",
                fmt_value(payload.get("repo_root")),
                fmt_value(payload.get("commit"))
            ));
        }
    }
    if let Some(reference) = as_record(payload.get("ref")) {
        let exists = reference.get("exists").and_then(Value::as_bool) == Some(true);
        lines.push(format!(
            "ref {}: {}",
            fmt_value(reference.get("name")),
            if exists {
                format!("exists ({})", fmt_value(reference.get("oid")))
            } else {
                "MISSING — planning against recorded commit".to_string()
            }
        ));
    }
    if let Some(plan) = as_record(payload.get("plan")) {
        lines.push(format!(
            "files to change: {}",
            fmt_value(plan.get("files_to_change"))
        ));
        lines.push(format!(
            "untracked files to delete: {}",
            fmt_value(plan.get("untracked_to_delete"))
        ));
        if plan.get("already_matches").and_then(Value::as_bool) == Some(true) {
            lines.push("worktree already matches the checkpoint".to_string());
        }
    }
    for w in payload
        .get("warnings")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        lines.push(format!("warning: {w}"));
    }
    lines.push("(plan is advisory — nothing was mutated)".to_string());
    lines
}

/// Format a `gc`/`prune` payload (dry-run or applied).
fn format_gc_payload(payload: &Value, command: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let dry_run = payload.get("dry_run").and_then(Value::as_bool) == Some(true);
    lines.push(format!(
        "{command}{} — ok: {}",
        if dry_run { " dry-run" } else { "" },
        fmt_value(payload.get("ok"))
    ));
    if let Some(policy) = as_record(payload.get("policy")) {
        lines.push(format!(
            "policy: max_count={} · max_age_days={} · pre_restore_protect_days={}",
            fmt_value(policy.get("max_count")),
            fmt_value(policy.get("max_age_days")),
            fmt_value(policy.get("pre_restore_protect_days"))
        ));
    }
    for repo in as_array_records(payload.get("repos")) {
        lines.push(format!("repo {}", fmt_value(repo.get("repo_root"))));
        if command == "gc" {
            lines.push(format!(
                "  evaluated: {} · kept: {}",
                fmt_value(repo.get("evaluated")),
                fmt_value(repo.get("kept"))
            ));
            let evict = if dry_run {
                repo.get("would_delete")
            } else {
                repo.get("deleted")
            };
            let ids: Vec<String> = evict
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|v| v.to_string().trim_matches('"').to_string())
                        .collect()
                })
                .unwrap_or_default();
            lines.push(format!(
                "  {}: {}",
                if dry_run { "would delete" } else { "deleted" },
                ids.len()
            ));
            for id in ids.iter().take(20) {
                lines.push(format!("    - {id}"));
            }
            if ids.len() > 20 {
                lines.push(format!("    … and {} more", ids.len() - 20));
            }
            let protected_ids: Vec<String> = repo
                .get("protected")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            if !protected_ids.is_empty() {
                lines.push(format!(
                    "  protected (recent pre_restore): {}",
                    protected_ids.join(", ")
                ));
            }
        } else {
            lines.push(format!(
                "  scanned: {} · orphans: {}",
                fmt_value(repo.get("scanned")),
                fmt_value(repo.get("orphans"))
            ));
            let orphans: Vec<String> = repo
                .get("orphans")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            for r in orphans.iter().take(20) {
                lines.push(format!("    orphan: {r}"));
            }
            if orphans.len() > 20 {
                lines.push(format!("    … and {} more", orphans.len() - 20));
            }
            let deleted: Vec<String> = repo
                .get("deleted")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|v| v.as_str().unwrap_or("").to_string())
                        .collect()
                })
                .unwrap_or_default();
            if !dry_run && !deleted.is_empty() {
                lines.push(format!("  deleted: {}", deleted.len()));
            }
        }
        for e in repo
            .get("errors")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_object).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .take(10)
        {
            let id_or_ref = e.get("id").or_else(|| e.get("ref"));
            lines.push(format!(
                "  error: {} — {}",
                fmt_value(id_or_ref),
                fmt_value(e.get("message"))
            ));
        }
    }
    for u in as_array_records(payload.get("unreachable")) {
        lines.push(format!(
            "unreachable: {} ({} — {})",
            fmt_value(u.get("repo_root")),
            fmt_value(u.get("kind")),
            fmt_value(u.get("message"))
        ));
    }
    if let Some(totals) = as_record(payload.get("totals")) {
        let mut parts: Vec<String> = totals
            .iter()
            .map(|(k, v)| {
                format!(
                    "{k}={}",
                    v.as_array()
                        .map(|a| a.len().to_string())
                        .unwrap_or_else(|| fmt_value(Some(v)))
                )
            })
            .collect();
        parts.sort();
        // TS Object.entries preserves insertion order — totals were
        // inserted in fixed order; serde Map sorts keys, so restore the
        // contract order explicitly.
        let order = [
            "evaluated",
            "would_delete",
            "deleted",
            "scanned",
            "orphans",
            "protected",
            "kept",
            "errors",
        ];
        let mut ordered: Vec<String> = Vec::new();
        for key in order {
            if let Some(v) = totals.get(key) {
                ordered.push(format!(
                    "{key}={}",
                    v.as_array()
                        .map(|a| a.len().to_string())
                        .unwrap_or_else(|| fmt_value(Some(v)))
                ));
            }
        }
        for p in &parts {
            let key = p.split('=').next().unwrap_or("");
            if !order.contains(&key) {
                ordered.push(p.clone());
            }
        }
        lines.push(format!("totals: {}", ordered.join(" · ")));
    }
    if dry_run {
        lines.push("(dry-run — press a to apply, r to re-run)".to_string());
    }
    lines
}

/// Format the `auto_captures` drain report merged into a payload.
fn format_auto_captures(payload: &Value) -> Option<Vec<String>> {
    let report = as_record(payload.get("auto_captures"))?;
    let mut lines = Vec::new();
    let captured: Vec<String> = report
        .get("captured")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|v| v.as_str().unwrap_or("").to_string())
                .collect()
        })
        .unwrap_or_default();
    let skipped = as_array_records(report.get("skipped"));
    lines.push(format!(
        "auto-captures: {} captured, {} skipped",
        captured.len(),
        skipped.len()
    ));
    for id in captured.iter().take(20) {
        lines.push(format!("  captured: {id}"));
    }
    for s in skipped.iter().take(20) {
        lines.push(format!(
            "  skipped {} — {}",
            fmt_value(s.get("pane_id")),
            fmt_value(s.get("reason"))
        ));
    }
    if report.get("session_unreachable").and_then(Value::as_bool) == Some(true) {
        lines.push(
            "herdr session unreachable — pending marks left for a later invocation".to_string(),
        );
    }
    Some(lines)
}

/// Format a `save`/`restore`/`restore-group` result payload.
fn format_mutation_payload(payload: &Value) -> Vec<String> {
    let mut lines = Vec::new();
    let command = fmt_value(payload.get("command"));
    lines.push(format!("{command} — ok: {}", fmt_value(payload.get("ok"))));
    if let Some(group) = payload.get("group").and_then(Value::as_str) {
        lines.push(format!("group: {group}"));
    }
    if let Some(pre) = as_record(payload.get("pre_restore")) {
        lines.push(format!(
            "pre-restore checkpoint: {} ({})",
            fmt_value(pre.get("id")),
            fmt_value(pre.get("ref"))
        ));
    }
    if let Some(restored) = payload.get("restored_commit").and_then(Value::as_str) {
        lines.push(format!("restored commit: {restored}"));
    }
    if let Some(isolation) = payload.get("isolation").and_then(Value::as_str) {
        lines.push(format!("isolation: {isolation}"));
        let sharing: Vec<String> = payload
            .get("sharing_panes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|v| v.as_str().unwrap_or("").to_string())
                    .collect()
            })
            .unwrap_or_default();
        if !sharing.is_empty() {
            lines.push(format!("sharing panes: {}", sharing.join(", ")));
        }
    }
    if let Some(passes) = payload.get("clean_passes").and_then(Value::as_u64) {
        lines.push(format!("clean passes: {passes}"));
    }
    if let Some(results) = payload.get("results").and_then(Value::as_array) {
        lines.push(format!(
            "repos: {}/{} succeeded",
            fmt_value(payload.get("succeeded")),
            fmt_value(payload.get("total"))
        ));
        for r in results.iter().take(30).filter_map(Value::as_object) {
            let ok = r.get("ok").and_then(Value::as_bool) == Some(true);
            let status = if ok {
                "ok".to_string()
            } else {
                format!(
                    "FAILED ({})",
                    fmt_value(as_record(r.get("error")).and_then(|e| e.get("kind")))
                )
            };
            lines.push(format!("  {} — {status}", fmt_value(r.get("repo_root"))));
            if !ok {
                lines.push(format!(
                    "    {}",
                    fmt_value(as_record(r.get("error")).and_then(|e| e.get("message")))
                ));
            }
        }
    }
    for w in payload
        .get("warnings")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default()
    {
        lines.push(format!("warning: {w}"));
    }
    for s in as_array_records(payload.get("skipped_panes")) {
        lines.push(format!(
            "skipped pane {} — {}",
            fmt_value(s.get("pane_id")),
            fmt_value(s.get("reason"))
        ));
    }
    if let Some(auto) = format_auto_captures(payload) {
        lines.extend(auto);
    }
    lines
}

/// Error text for status lines: kind + message, never a stack.
fn cli_error_line(err: &CliFailure) -> String {
    match &err.kind {
        Some(kind) => format!("{kind}: {}", err.message),
        None => err.message.clone(),
    }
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

// --- read-only flag ------------------------------------------------------------

/// Every read the TUI performs goes through the CLI with `--no-drain`
/// appended: the lazy pending-capture drain mutates state, so it must
/// never run implicitly on open (tui-v1 §5.1, ADR-0033 §3.1). Mutations
/// deliberately omit the flag.
fn read_args(command: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = command.iter().map(|s| s.to_string()).collect();
    out.push("--no-drain".to_string());
    out
}

/// Count capture-pending marks recorded for THIS herdr session, read
/// straight from plugin state (read-only — never drains). Returns None
/// when the state file cannot be read, so the UI renders "unknown"
/// honestly instead of a fabricated 0.
fn pending_auto_capture_count() -> Option<usize> {
    let state = load_state().ok()?;
    let session_key = session_key_for(
        env_str("HERDR_SESSION").as_deref(),
        env_str("HERDR_SOCKET_PATH").as_deref(),
    )
    .ok()?;
    let entries = state.auto.as_ref()?.get(&session_key)?;
    Some(entries.values().filter(|e| e.pending.is_some()).count())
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
    match cli::run_args(&[
        "list".to_string(),
        "--limit".to_string(),
        "200".to_string(),
        "--no-drain".to_string(),
    ]) {
        Ok(out) => {
            let payload = out.payload;
            let checkpoints = as_checkpoints(&payload);
            if checkpoints.is_empty() {
                println!("checkpoints: none");
            }
            for e in &checkpoints {
                let group = e
                    .group_id
                    .as_ref()
                    .map(|g| format!(" group:{}", short_id(g)))
                    .unwrap_or_default();
                println!(
                    "{}\t[{}]{}\t{}\t{}",
                    e.id,
                    checkpoint_kind(e),
                    group,
                    sanitize_display(&e.repo_root),
                    e.created_at
                );
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: checkpoints <cmd>"
            );
            0
        }
        Err(err) => {
            eprintln!("checkpoints tui: {}", err.message);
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
}

/// Optional group-header spec for `render_rows` (§3.5.1): rank per
/// item plus a header-line composer `(rank, count, width, theme)`.
type GroupSpec<'a, T> = (
    &'a dyn Fn(&SelectItem<T>) -> u8,
    &'a dyn Fn(u8, usize, u16, &Theme) -> Line<'static>,
);

struct SelectList<T: Clone> {
    items: Vec<SelectItem<T>>,
    /// Cursor is an index into `items`; movement operates on the
    /// filtered view, wrapping.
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
            // plan-row units (§3.5.1 repo grouping).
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
                let style = theme.foreground;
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
        out.truncate(height);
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
    /// Detail-only: the checkpoint vanished between list and open.
    Missing,
    /// Retention-only: a real (non-dry-run) apply completed.
    Applied,
}

/// Which inline filter field owns keyboard focus on the v2 console
/// (`tui-surfaces/v2` §3.1 `field`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldFocus {
    None,
    Repo,
    Group,
}

/// GUI `LIMIT_OPTIONS` parity (`CheckpointsSurface.tsx`).
const LIMIT_OPTIONS: [usize; 4] = [50, 100, 200, 500];

/// Mouse hit ids for the console (`tui-surfaces/v2` §5). Item rows use
/// `HIT_ITEM_BASE + filtered position`.
const HIT_REFRESH: u32 = 1;
const HIT_CAPTURE: u32 = 2;
const HIT_SAVE_GROUP: u32 = 3;
const HIT_GROUPS: u32 = 4;
const HIT_MAINT: u32 = 5;
const HIT_DRAIN: u32 = 6;
const HIT_REPO_FIELD: u32 = 10;
const HIT_GROUP_FIELD: u32 = 11;
const HIT_LIMIT: u32 = 12;
const HIT_ITEM_BASE: u32 = 100;
/// Expanded-screen list rows (groups browser / group detail).
const HIT_GROUPLIST_ITEM_BASE: u32 = 2_000;
const HIT_GROUPDETAIL_ITEM_BASE: u32 = 3_000;
/// Modal control hits (confirm buttons, select rows) — always the
/// topmost regions because they are pushed last.
const HIT_MODAL_YES: u32 = 9_000;
const HIT_MODAL_NO: u32 = 9_001;
const HIT_MODAL_ITEM_BASE: u32 = 9_100;

struct ListScreen {
    list: SelectList<CheckpointEntry>,
    phase: Phase,
    error_text: String,
    repo_filter: Option<String>,
    /// Server-side `--group` filter (GUI group filter input).
    group_filter: Option<String>,
    /// Server-side `--limit` (GUI limit select).
    limit: usize,
    entries: Vec<CheckpointEntry>,
    pending_count: Option<usize>,
    // --- tui-surfaces/v2 console state -------------------------------------
    /// Inline `repo:` filter field (GUI repo filter input).
    repo_field: FieldState,
    /// Inline `group:` filter field.
    group_field: FieldState,
    field_focus: FieldFocus,
    /// Index into `LIMIT_OPTIONS` for the `limit N` chip.
    limit_index: usize,
}

impl ListScreen {
    fn new() -> Self {
        ListScreen {
            list: SelectList::new("no checkpoints — c capture · w capture by repo · s save group"),
            phase: Phase::Loading,
            error_text: String::new(),
            repo_filter: None,
            group_filter: None,
            limit: LIST_LIMIT,
            entries: Vec::new(),
            pending_count: None,
            repo_field: FieldState::empty(),
            group_field: FieldState::empty(),
            field_focus: FieldFocus::None,
            limit_index: LIMIT_OPTIONS
                .iter()
                .position(|n| *n == LIST_LIMIT)
                .unwrap_or(3),
        }
    }
}

struct DetailScreen {
    checkpoint_id: String,
    entry: Option<CheckpointEntry>,
    content: Vec<String>,
    phase: Phase,
    error_text: String,
    scroll: usize,
}

impl DetailScreen {
    fn new(checkpoint_id: &str) -> Self {
        DetailScreen {
            checkpoint_id: checkpoint_id.to_string(),
            entry: None,
            content: Vec::new(),
            phase: Phase::Loading,
            error_text: String::new(),
            scroll: 0,
        }
    }
}

struct DiffScreen {
    side_a: String,
    side_b: String,
    repo_root: Option<String>,
    title: String,
    source_lines: Vec<String>,
    phase: Phase,
    error_text: String,
    scroll: usize,
}

struct GroupListScreen {
    list: SelectList<GroupSummary>,
    phase: Phase,
    error_text: String,
}

#[derive(Clone)]
struct GroupSummary {
    group_id: String,
    members: Vec<CheckpointEntry>,
    repos: Vec<String>,
    latest: String,
}

fn summarize_groups(entries: &[CheckpointEntry]) -> Vec<GroupSummary> {
    let mut by_group: Vec<(String, Vec<CheckpointEntry>)> = Vec::new();
    for e in entries {
        let Some(gid) = &e.group_id else {
            continue;
        };
        if let Some(slot) = by_group.iter_mut().find(|(g, _)| g == gid) {
            slot.1.push(e.clone());
        } else {
            by_group.push((gid.clone(), vec![e.clone()]));
        }
    }
    let mut groups: Vec<GroupSummary> = by_group
        .into_iter()
        .map(|(group_id, mut members)| {
            members.sort_by(|a, b| b.created_at.cmp(&a.created_at));
            let mut repos: Vec<String> = members.iter().map(|m| m.repo_root.clone()).collect();
            repos.sort();
            repos.dedup();
            let latest = members
                .iter()
                .map(|m| m.created_at.clone())
                .max()
                .unwrap_or_default();
            GroupSummary {
                group_id,
                members,
                repos,
                latest,
            }
        })
        .collect();
    groups.sort_by(|a, b| b.latest.cmp(&a.latest));
    groups
}

fn group_select_item(g: &GroupSummary) -> SelectItem<GroupSummary> {
    let mut detail = vec![
        format!("group: {}", g.group_id),
        format!("latest: {}", g.latest),
    ];
    for r in &g.repos {
        detail.push(format!("repo: {r}"));
    }
    for m in g.members.iter().take(10) {
        detail.push(format!(
            "  {} [{}] {}",
            m.id,
            checkpoint_kind(m),
            m.created_at
        ));
    }
    if g.members.len() > 10 {
        detail.push(format!("  … and {} more", g.members.len() - 10));
    }
    SelectItem {
        value: g.clone(),
        label: format!(
            "group {} — {} checkpoint(s) · {} repo(s)",
            short_id(&g.group_id),
            g.members.len(),
            g.repos.len()
        ),
        detail: detail.join("\n"),
    }
}

struct GroupDetailScreen {
    group_id: String,
    list: SelectList<CheckpointEntry>,
    members: Vec<CheckpointEntry>,
    phase: Phase,
    error_text: String,
}

impl GroupDetailScreen {
    fn new(group_id: &str) -> Self {
        GroupDetailScreen {
            group_id: group_id.to_string(),
            list: SelectList::new("group has no checkpoints (deleted since save?)"),
            members: Vec::new(),
            phase: Phase::Loading,
            error_text: String::new(),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum RetentionMode {
    Gc,
    Prune,
}

impl RetentionMode {
    fn command(&self) -> &'static str {
        match self {
            RetentionMode::Gc => "gc",
            RetentionMode::Prune => "prune",
        }
    }
}

struct RetentionScreen {
    mode: RetentionMode,
    payload: Option<Value>,
    title: String,
    source_lines: Vec<String>,
    phase: Phase,
    error_text: String,
    scroll: usize,
}

impl RetentionScreen {
    fn new(mode: RetentionMode) -> Self {
        RetentionScreen {
            mode,
            payload: None,
            title: format!("{} — dry-run", mode.command()),
            source_lines: Vec::new(),
            phase: Phase::Loading,
            error_text: String::new(),
            scroll: 0,
        }
    }
}

/// Read-only scroll view (formatted CLI results: plan/show/mutation/
/// auto-report/help).
struct ScrollScreen {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

enum Screen {
    List(ListScreen),
    Detail(Box<DetailScreen>),
    Diff(DiffScreen),
    GroupList(GroupListScreen),
    GroupDetail(GroupDetailScreen),
    Retention(RetentionScreen),
    Scroll(ScrollScreen),
}

// --- tasks ------------------------------------------------------------------------

/// What a finished CLI task should do with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Route the payload to the screen that issued the load.
    ScreenLoad,
    /// Push a formatted plan detail view; then reload the screen beneath
    /// it (the mutation initiator) when `reload_initiator`.
    PushPlan {
        title: String,
        reload_initiator: bool,
    },
    /// Push a mutation-result detail (formatMutationPayload + auto lines).
    PushMutationDetail {
        title: String,
        reload_initiator: bool,
    },
    /// Status summary + reload the root list (create).
    CreateStatus,
    /// Pop the initiator screen + status (delete).
    PopStatus,
    /// Update the retention screen in place (gc/prune apply).
    RetentionApply,
    /// Push the auto-capture report detail + reload list (drain `a`).
    DrainReport,
    /// Open the diff-side picker with fetched candidates.
    OpenDiffSidePick {
        side_a: String,
        repo_root: Option<String>,
        also_exclude: Option<String>,
    },
    /// Push a diff screen from a fetched payload.
    PushDiff {
        side_a: String,
        side_b: String,
        repo_root: Option<String>,
    },
    /// Revalidation `show` payload for a pending restore/delete confirm.
    Revalidate,
}

#[derive(Clone, Copy, PartialEq)]
enum TaskKind {
    /// Root checkpoint list load (`list --limit 500 [--repo R] --no-drain`).
    ListLoad,
    /// Detail `show <id> --no-drain`.
    DetailLoad,
    /// Diff `diff a b --no-drain` (payload pushes a Diff screen).
    DiffFetch,
    /// Group list `list --limit 1000 --no-drain`.
    GroupListLoad,
    /// Group detail `list --group G --limit 500 --no-drain`.
    GroupDetailLoad,
    /// Retention dry-run or apply (`gc|prune [--dry-run] --no-drain|none`).
    RetentionRun,
    /// Diff-side candidate fetch (`list --limit 500 --no-drain`).
    DiffSideCandidates,
    /// Mutation/other op with TaskDone routing.
    Op,
}

struct Task {
    rx: mpsc::Receiver<Result<Value, String>>,
    kind: TaskKind,
    label: String,
    done: TaskDone,
    /// Screen the load targets (index into stack at issue time; loads
    /// always target the top screen, so this is informational).
    cancelled: bool,
}

// --- modals -----------------------------------------------------------------------

/// What runs after a label prompt completes (create/save flows).
#[derive(Clone)]
struct LabeledRun {
    /// argv prefix; `--label <value>` is appended on submit when non-empty.
    base_args: Vec<String>,
    /// Task label + result routing (create → status, save → detail).
    done: TaskDone,
}

/// What a confirmed mutation runs.
enum ConfirmAction {
    /// Run CLI argv as a task with the given done-routing.
    Run {
        args: Vec<String>,
        label: String,
        done: TaskDone,
    },
    /// Ask for an optional label, then run (create/save).
    RunLabeled(LabeledRun),
}

#[derive(Clone)]
enum PromptKind {
    /// Optional checkpoint label (empty = none).
    Label { run: LabeledRun },
    /// Repo path for `create --repo` — confirm, then label prompt.
    CreateRepoPath,
}

#[derive(Clone)]
enum SelectPurpose {
    /// Pick the "other side" for a diff (value is a rev: checkpoint id or HEAD).
    DiffSide {
        side_a: String,
        repo_root: Option<String>,
    },
    /// `[ capture ]` chip target picker: "pane" | "repo".
    CaptureTarget,
    /// `limit N` chip picker: one of `LIMIT_OPTIONS` as a string.
    Limit,
    /// `[ maint ]` chip picker: "gc" | "prune" dry-run entry points.
    Maintenance,
}

struct SelectModal {
    purpose: SelectPurpose,
    list: SelectList<String>,
    title: String,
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
    /// Screen stack; index 0 is always the checkpoint list (root).
    stack: Vec<Screen>,
    modal: Option<Modal>,
    status_left: String,
    status_right: String,
    task: Option<Task>,
    task_label: String,
    quit: bool,
    /// Checkpoint id awaiting a restore confirm (set by `r`, consumed by
    /// the revalidate task result).
    pending_restore_id: Option<String>,
    /// Checkpoint id awaiting a delete confirm.
    pending_delete_id: Option<String>,
    /// Mouse hit regions recorded during the last render
    /// (`tui-surfaces/v2` §5); cleared at each frame start. Console,
    /// expanded-screen, and modal regions share the map — modal
    /// regions are pushed last so they win overlaps.
    hits: HitMap,
    /// Semantic theme resolved once at startup (tui-visual-v1).
    theme: Theme,
}

impl App {
    fn new(target: PinnedTarget, capability: Option<CapabilityDoc>) -> Self {
        App {
            target,
            capability,
            stack: vec![Screen::List(ListScreen::new())],
            modal: None,
            status_left: String::new(),
            status_right: String::new(),
            task: None,
            task_label: String::new(),
            quit: false,
            pending_restore_id: None,
            pending_delete_id: None,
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
    /// "cancelled"; the CLI's own git timeouts bound the work (same
    /// honesty rule as the TS task runner's kill, minus the kill).
    fn start_task(&mut self, kind: TaskKind, label: &str, args: Vec<String>, done: TaskDone) {
        if self.task.is_some() {
            // One op at a time (TS TaskRunner queues; we refuse politely).
            self.set_status_left(&format!("busy: {} still running", self.task_label));
            return;
        }
        let (tx, rx) = mpsc::channel();
        let argv = args;
        std::thread::spawn(move || {
            let result = cli::run_args(&argv).map(|out| out.payload).map_err(|e| {
                // Partial-failure payloads (save/restore-group/gc/prune
                // ok:false with exit 1) still arrive as Ok — the
                // CliOutput.payload is the contract surface.
                cli_error_line(&e)
            });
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
                    // unknown_checkpoint → missing phase (stale honesty).
                    if err.starts_with("unknown_checkpoint") {
                        s.phase = Phase::Missing;
                    } else {
                        s.phase = Phase::Error;
                        s.error_text = err.to_string();
                    }
                }
            }
            TaskKind::DiffFetch => {
                self.set_status_left(&format!("{label} failed: {err}"));
            }
            TaskKind::GroupListLoad => {
                if let Screen::GroupList(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::GroupDetailLoad => {
                if let Screen::GroupDetail(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::RetentionRun => {
                if let Screen::Retention(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = format!("{} failed — see status line", s.mode.command());
                }
                self.set_status_left(&format!("{label} failed: {err}"));
            }
            TaskKind::DiffSideCandidates => {
                self.set_status_left(&format!("{label} failed: {err}"));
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
                    s.entries = as_checkpoints(payload);
                    // §3.5.1: items sorted into repo groups (stable —
                    // payload order kept within each repo).
                    let order = repo_group_order(&s.entries);
                    let mut items: Vec<_> =
                        s.entries.iter().map(checkpoint_select_item).collect();
                    items.sort_by_key(|it| {
                        order
                            .iter()
                            .position(|r| *r == repo_basename(&it.value.repo_root))
                            .unwrap_or(usize::MAX)
                    });
                    s.list.set_items(items);
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                    s.pending_count = pending_auto_capture_count();
                }
            }
            TaskKind::DetailLoad => {
                if let Screen::Detail(s) = self.top_mut() {
                    match payload.get("checkpoint").and_then(as_checkpoint) {
                        Some(entry) => {
                            s.entry = Some(entry);
                            s.content = format_show_payload(payload);
                            s.phase = Phase::Ready;
                            s.error_text.clear();
                        }
                        None => {
                            s.phase = Phase::Error;
                            s.error_text = "show returned no checkpoint payload".to_string();
                        }
                    }
                }
            }
            TaskKind::DiffFetch => {
                if let TaskDone::PushDiff {
                    side_a,
                    side_b,
                    repo_root,
                } = done
                {
                    self.push(Screen::Diff(DiffScreen {
                        side_a: side_a.clone(),
                        side_b: side_b.clone(),
                        repo_root: repo_root.clone(),
                        title: format!("diff {side_a} → {side_b}"),
                        source_lines: format_diff_payload(payload),
                        phase: Phase::Ready,
                        error_text: String::new(),
                        scroll: 0,
                    }));
                }
            }
            TaskKind::GroupListLoad => {
                if let Screen::GroupList(s) = self.top_mut() {
                    let groups = summarize_groups(&as_checkpoints(payload));
                    s.list
                        .set_items(groups.iter().map(group_select_item).collect());
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::GroupDetailLoad => {
                if let Screen::GroupDetail(s) = self.top_mut() {
                    s.members = as_checkpoints(payload);
                    s.list
                        .set_items(s.members.iter().map(checkpoint_select_item).collect());
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::RetentionRun => {
                if let Screen::Retention(s) = self.top_mut() {
                    let applied = matches!(done, TaskDone::RetentionApply);
                    s.payload = Some(payload.clone());
                    s.source_lines = format_gc_payload(payload, s.mode.command());
                    s.phase = if applied {
                        Phase::Applied
                    } else {
                        Phase::Ready
                    };
                    s.error_text.clear();
                    if applied {
                        s.title = format!("{} — applied", s.mode.command());
                    } else {
                        s.title = format!("{} — dry-run", s.mode.command());
                    }
                    s.scroll = 0;
                }
            }
            TaskKind::DiffSideCandidates => {
                if let TaskDone::OpenDiffSidePick {
                    side_a,
                    repo_root,
                    also_exclude,
                } = done
                {
                    self.open_diff_side_pick(
                        side_a,
                        repo_root.as_deref(),
                        also_exclude.as_deref(),
                        payload,
                    );
                }
            }
            TaskKind::Op => self.handle_op_payload(done, payload),
        }
    }

    fn handle_op_payload(&mut self, done: &TaskDone, payload: &Value) {
        match done {
            TaskDone::PushPlan {
                title,
                reload_initiator,
            } => {
                let lines = format_plan_payload(payload);
                self.push(Screen::Scroll(ScrollScreen {
                    title: title.clone(),
                    lines,
                    scroll: 0,
                }));
                if *reload_initiator {
                    self.reload_initiator_screen();
                }
            }
            TaskDone::PushMutationDetail {
                title,
                reload_initiator,
            } => {
                let mut lines = format_mutation_payload(payload);
                if let Some(auto) = format_auto_captures(payload) {
                    lines.extend(auto);
                }
                self.push(Screen::Scroll(ScrollScreen {
                    title: title.clone(),
                    lines,
                    scroll: 0,
                }));
                if *reload_initiator {
                    self.reload_initiator_screen();
                }
            }
            TaskDone::CreateStatus => {
                let id = payload
                    .get("checkpoint")
                    .and_then(as_checkpoint)
                    .map(|e| e.id)
                    .unwrap_or_else(|| "?".to_string());
                self.set_status_left(&format!(
                    "captured {id} — {}",
                    fmt_value(payload.get("repo_root"))
                ));
                self.reload_root_list();
            }
            TaskDone::PopStatus => {
                let id = payload.get("id").and_then(Value::as_str).unwrap_or("?");
                self.set_status_left(&format!("deleted {}", short_id(id)));
                self.pop();
                self.reload_root_list();
            }
            TaskDone::DrainReport => {
                let lines = format_auto_captures(payload)
                    .unwrap_or_else(|| vec!["no auto_captures report in payload".to_string()]);
                self.push(Screen::Scroll(ScrollScreen {
                    title: "auto-capture drain".to_string(),
                    lines,
                    scroll: 0,
                }));
                self.reload_root_list();
            }
            TaskDone::Revalidate => self.handle_revalidate(payload),
            TaskDone::OpenDiffSidePick { .. }
            | TaskDone::PushDiff { .. }
            | TaskDone::RetentionApply
            | TaskDone::ScreenLoad => {}
        }
    }

    /// Reload the screen beneath the just-pushed result detail (the
    /// mutation initiator — list, checkpoint detail, or group detail).
    fn reload_initiator_screen(&mut self) {
        if self.stack.len() >= 2 {
            let idx = self.stack.len() - 2;
            self.reload_screen_at(idx);
        }
    }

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
                let args = Self::console_list_args(s);
                s.phase = Phase::Loading;
                Reload::Task(TaskKind::ListLoad, "list", args)
            }
            Some(Screen::Detail(s)) => {
                let id = s.checkpoint_id.clone();
                s.phase = Phase::Loading;
                s.scroll = 0;
                let mut args = vec!["show".to_string(), id];
                args.push("--no-drain".to_string());
                Reload::Task(TaskKind::DetailLoad, "show", args)
            }
            Some(Screen::GroupList(s)) => {
                s.phase = Phase::Loading;
                Reload::Task(
                    TaskKind::GroupListLoad,
                    "groups",
                    read_args(&["list", "--limit", "1000"]),
                )
            }
            Some(Screen::GroupDetail(s)) => {
                let gid = s.group_id.clone();
                s.phase = Phase::Loading;
                Reload::Task(
                    TaskKind::GroupDetailLoad,
                    "group",
                    read_args(&["list", "--group", &gid, "--limit", "500"]),
                )
            }
            _ => Reload::None,
        };
        if let Reload::Task(kind, label, args) = reload {
            self.start_task(kind, label, args, TaskDone::ScreenLoad);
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

    fn confirm_accepted(&mut self, action: ConfirmAction) {
        self.modal = None;
        match action {
            ConfirmAction::Run { args, label, done } => {
                self.start_task(TaskKind::Op, &label, args, done);
            }
            ConfirmAction::RunLabeled(run) => {
                self.open_prompt(
                    PromptKind::Label { run },
                    "Label (optional — Enter for none)",
                    "",
                    "",
                );
            }
        }
    }

    fn prompt_submit(&mut self, kind: PromptKind, draft: String) {
        self.modal = None;
        match kind {
            PromptKind::Label { run } => {
                let mut args = run.base_args.clone();
                let label = draft.trim();
                if !label.is_empty() {
                    args.push("--label".to_string());
                    args.push(label.to_string());
                }
                let done = run.done.clone();
                let title = match &done {
                    TaskDone::CreateStatus => "create".to_string(),
                    TaskDone::PushMutationDetail { title, .. } => title.clone(),
                    _ => "save".to_string(),
                };
                self.start_task(TaskKind::Op, &title, args, done);
            }
            PromptKind::CreateRepoPath => {
                let value = draft.trim().to_string();
                if value.is_empty() {
                    self.set_status_left("empty repo path — cancelled");
                    return;
                }
                // TS order: repo-path prompt → confirm → label prompt.
                let target_label = format_target_label(&self.target);
                self.open_confirm(ConfirmModal {
                    title: "Capture checkpoint?".to_string(),
                    target_lines: vec![
                        format!("repo: {value}"),
                        format!("target: {target_label}"),
                    ],
                    consequence: "snapshots the repo worktree into a hidden-ref checkpoint; never touches the real index".to_string(),
                    danger: false,
                    confirm_label: "Capture".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::RunLabeled(LabeledRun {
                        base_args: vec![
                            "create".to_string(),
                            "--repo".to_string(),
                            value,
                        ],
                        done: TaskDone::CreateStatus,
                    }),
                });
            }
        }
    }

    fn open_diff_side_pick(
        &mut self,
        side_a: &str,
        repo_root: Option<&str>,
        also_exclude: Option<&str>,
        payload: &Value,
    ) {
        let mut items: Vec<SelectItem<String>> = vec![SelectItem {
            value: "HEAD".to_string(),
            label: "HEAD (current worktree HEAD)".to_string(),
            detail: if side_a.is_empty() {
                "diff checkpoint → HEAD".to_string()
            } else {
                "diff → HEAD".to_string()
            },
        }];
        for e in as_checkpoints(payload) {
            if e.id == side_a || Some(e.id.as_str()) == also_exclude {
                continue;
            }
            if let Some(root) = repo_root {
                if e.repo_root != root {
                    continue;
                }
            }
            items.push(SelectItem {
                value: e.id.clone(),
                label: format!(
                    "{} [{}] {}",
                    short_id(&e.id),
                    checkpoint_kind(&e),
                    e.created_at
                ),
                detail: format!("{}\ncommit {}", e.repo_root, e.commit),
            });
        }
        let mut list = SelectList::new("no other checkpoints in this repo");
        list.set_items(items);
        self.modal = Some(Modal::Select(SelectModal {
            purpose: SelectPurpose::DiffSide {
                side_a: side_a.to_string(),
                repo_root: repo_root.map(str::to_string),
            },
            list,
            title: "pick diff side".to_string(),
        }));
    }

    // --- flows (ports of tui-views.ts handlers) -----------------------------------

    /// `c` — capture the pinned origin pane's repo (explicit pane id argv).
    fn create_for_pinned_pane(&mut self) {
        let Some(pane_id) = self.target.origin_pane_id.clone() else {
            self.set_status_left(
                "no pinned pane — use w to capture by repo path, or open from a pane context",
            );
            return;
        };
        if !self.gate("create") {
            return;
        }
        let cwd = self.target.origin_cwd.clone();
        let target_label = format_target_label(&self.target);
        let mut target_lines = vec![format!(
            "pane: {pane_id} (pinned at launch — NOT the TUI pane)"
        )];
        if let Some(c) = &cwd {
            target_lines.push(format!("pane cwd: {c}"));
        }
        target_lines.push(format!("target: {target_label}"));
        self.open_confirm(ConfirmModal {
            title: "Capture checkpoint?".to_string(),
            target_lines,
            consequence: "snapshots the pane repo's worktree into a hidden-ref checkpoint (tracked + staged + untracked, .gitignore respected); never touches the real index".to_string(),
            danger: false,
            confirm_label: "Capture".to_string(),
            focus_confirm: true,
            action: ConfirmAction::RunLabeled(LabeledRun {
                base_args: vec!["create".to_string(), pane_id],
                done: TaskDone::CreateStatus,
            }),
        });
    }

    /// `w` — capture by explicit repo path (`create --repo`).
    fn create_by_repo_path(&mut self) {
        if !self.gate("create") {
            return;
        }
        let hint = self.target.origin_cwd.clone();
        let (label, placeholder, draft) = match &hint {
            Some(h) => (
                format!("Repo path to capture (origin cwd: {h})"),
                String::new(),
                h.clone(),
            ),
            None => (
                "Repo path to capture".to_string(),
                String::new(),
                String::new(),
            ),
        };
        // TS order: repo-path prompt → confirm → label prompt.
        self.open_prompt(PromptKind::CreateRepoPath, &label, &placeholder, &draft);
    }

    /// `s` — multi-repo `save` group (pinned pane repo or live discovery).
    fn save_group(&mut self) {
        let pane_id = self.target.origin_pane_id.clone();
        if !self.gate("save") {
            return;
        }
        let discovered = pane_id.is_none();
        let target_label = format_target_label(&self.target);
        let target_lines = vec![
            if discovered {
                "repos: live discovery — EVERY distinct repo reachable from session pane cwds"
                    .to_string()
            } else {
                format!(
                    "pane: {} (pinned at launch — its repo only)",
                    pane_id.as_deref().unwrap_or("")
                )
            },
            format!("target: {target_label}"),
        ];
        let consequence = if discovered {
            "captures one checkpoint per discovered repo under a shared group id; non-repo cwds are skipped and reported"
        } else {
            "captures one checkpoint for the pane's repo under a new group id"
        };
        let mut base_args = vec!["save".to_string()];
        if !discovered {
            if let Some(p) = &pane_id {
                base_args.push("--pane".to_string());
                base_args.push(p.clone());
            }
        }
        self.open_confirm(ConfirmModal {
            title: "Save checkpoint group?".to_string(),
            target_lines,
            consequence: consequence.to_string(),
            danger: false,
            confirm_label: "Save".to_string(),
            focus_confirm: true,
            action: ConfirmAction::RunLabeled(LabeledRun {
                base_args,
                done: TaskDone::PushMutationDetail {
                    title: "save".to_string(),
                    reload_initiator: true,
                },
            }),
        });
    }

    /// `a` — explicit pending-capture drain (the ONLY TUI path that drains).
    fn drain_pending(&mut self) {
        self.start_task(
            TaskKind::Op,
            "drain pending captures",
            vec!["list".to_string(), "--limit".to_string(), "1".to_string()],
            TaskDone::DrainReport,
        );
    }

    /// Detail `p` — read-only restore plan preview.
    fn plan_preview(&mut self, checkpoint_id: &str) {
        let args = read_args(&["plan", checkpoint_id]);
        self.start_task(
            TaskKind::Op,
            "plan",
            args,
            TaskDone::PushPlan {
                title: format!("restore plan — {}", short_id(checkpoint_id)),
                reload_initiator: false,
            },
        );
    }

    /// Detail `d`/`o` — diff viewer; `o` re-picks the other side first.
    fn diff_view(&mut self, a: &str, b: &str, repo_root: Option<&str>) {
        let args = read_args(&["diff", a, b]);
        self.start_task(
            TaskKind::DiffFetch,
            "diff",
            args,
            TaskDone::PushDiff {
                side_a: a.to_string(),
                side_b: b.to_string(),
                repo_root: repo_root.map(str::to_string),
            },
        );
    }

    fn pick_other_side(&mut self, side_a: &str, repo_root: Option<String>) {
        self.pick_diff_side(side_a, repo_root, None);
    }

    /// Diff view `o` — re-pick side B, excluding both current sides.
    fn pick_other_side_from_diff(&mut self, side_a: &str, side_b: &str, repo_root: Option<String>) {
        self.pick_diff_side(side_a, repo_root, Some(side_b.to_string()));
    }

    fn pick_diff_side(
        &mut self,
        side_a: &str,
        repo_root: Option<String>,
        also_exclude: Option<String>,
    ) {
        // Candidates: same-repo checkpoints, fetched read-only.
        let args = read_args(&["list", "--limit", &LIST_LIMIT.to_string()]);
        self.start_task(
            TaskKind::DiffSideCandidates,
            "list",
            args,
            TaskDone::OpenDiffSidePick {
                side_a: side_a.to_string(),
                repo_root,
                also_exclude,
            },
        );
    }

    /// `r` — destructive restore with evacuation confirmation.
    fn restore_flow(&mut self, entry: &CheckpointEntry) {
        if !self.gate("restore") {
            return;
        }
        // Stale-generation gate: re-read `show <id>` before mutating.
        let args = read_args(&["show", &entry.id]);
        self.pending_restore_id = Some(entry.id.clone());
        self.start_task(TaskKind::Op, "revalidate", args, TaskDone::Revalidate);
    }

    /// `x` — delete the hidden ref + state entry.
    fn delete_flow(&mut self, entry: &CheckpointEntry) {
        if !self.gate("delete") {
            return;
        }
        let args = read_args(&["show", &entry.id]);
        self.pending_delete_id = Some(entry.id.clone());
        self.start_task(TaskKind::Op, "revalidate", args, TaskDone::Revalidate);
    }

    /// Group detail `r` — restore every member repo.
    fn restore_group(&mut self, group_id: &str, members: &[CheckpointEntry]) {
        if !self.gate("restore-group") {
            return;
        }
        let mut repos: Vec<String> = members.iter().map(|m| m.repo_root.clone()).collect();
        repos.sort();
        repos.dedup();
        let target_label = format_target_label(&self.target);
        let mut target_lines = vec![
            format!("group: {group_id}"),
            format!(
                "members: {} checkpoint(s) across {} repo(s)",
                members.len(),
                repos.len()
            ),
        ];
        for r in repos.iter().take(10) {
            target_lines.push(format!("repo: {r}"));
        }
        if repos.len() > 10 {
            target_lines.push(format!("… and {} more repos", repos.len() - 10));
        }
        target_lines.push(format!("target: {target_label}"));
        self.open_confirm(ConfirmModal {
            title: "Restore checkpoint group? (destructive)".to_string(),
            target_lines,
            consequence: "restores EVERY member repo's worktree+index to its checkpoint and deletes post-checkpoint untracked files; each repo gets a mandatory pre-restore checkpoint first; per-repo failures are reported honestly (partial restore is ok:false)".to_string(),
            danger: true,
            confirm_label: "Restore group".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec!["restore-group".to_string(), group_id.to_string()],
                label: format!("restore-group {}", short_id(group_id)),
                done: TaskDone::PushMutationDetail {
                    title: format!("restore-group {}", short_id(group_id)),
                    reload_initiator: true,
                },
            },
        });
    }

    /// Retention `a` — apply gc/prune for real after dry-run confirm.
    fn retention_apply(&mut self, mode: RetentionMode) {
        if !self.gate(mode.command()) {
            return;
        }
        let payload = match self.top() {
            Screen::Retention(s) => s.payload.clone(),
            _ => None,
        };
        let would_delete = payload
            .as_ref()
            .and_then(|p| as_record(p.get("totals")))
            .and_then(|t| t.get("would_delete"))
            .and_then(Value::as_u64);
        let repos = payload
            .as_ref()
            .and_then(|p| p.get("repos"))
            .and_then(Value::as_array)
            .map(|a| a.len());
        let target_label = format_target_label(&self.target);
        let target_lines = vec![
            format!(
                "mode: {} (all checkpoint repos known to state)",
                mode.command()
            ),
            format!(
                "would delete: {} entr{}",
                would_delete
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
                "ies"
            ),
            format!(
                "repos evaluated: {}",
                repos
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "unknown".to_string())
            ),
            format!("target: {target_label}"),
        ];
        let consequence = if mode == RetentionMode::Gc {
            "deletes the selected checkpoint hidden refs AND their state entries; recent pre_restore checkpoints stay protected"
        } else {
            "deletes hidden refs the state index no longer references; state entries are untouched"
        };
        self.open_confirm(ConfirmModal {
            title: format!("{} for real?", mode.command()),
            target_lines,
            consequence: consequence.to_string(),
            danger: true,
            confirm_label: format!("Apply {}", mode.command()),
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec![mode.command().to_string()],
                label: mode.command().to_string(),
                done: TaskDone::RetentionApply,
            },
        });
    }

    // --- revalidation continuations ------------------------------------------------

    /// Called when a `revalidate` Op task returns its `show` payload:
    /// route to the pending restore/delete confirm or mark stale.
    fn handle_revalidate(&mut self, payload: &Value) {
        let fresh = payload.get("checkpoint").and_then(as_checkpoint);
        if let Some(id) = self.pending_restore_id.take() {
            match fresh {
                Some(entry) => {
                    self.confirm_restore(&entry);
                }
                None => {
                    if let Screen::Detail(s) = self.top_mut() {
                        s.phase = Phase::Missing;
                    }
                    self.set_status_left(&format!("stale: checkpoint {id} no longer exists"));
                }
            }
            return;
        }
        if let Some(id) = self.pending_delete_id.take() {
            match fresh {
                Some(entry) => self.confirm_delete(&entry),
                None => {
                    if let Screen::Detail(s) = self.top_mut() {
                        s.phase = Phase::Missing;
                    }
                    self.set_status_left(&format!("stale: checkpoint {id} no longer exists"));
                }
            }
        }
    }

    fn confirm_restore(&mut self, entry: &CheckpointEntry) {
        let target_label = format_target_label(&self.target);
        let kind = checkpoint_kind(entry).to_string();
        let branch = entry.branch.as_deref().unwrap_or("detached").to_string();
        self.open_confirm(ConfirmModal {
            title: "Restore checkpoint? (destructive)".to_string(),
            target_lines: vec![
                format!("checkpoint: {} [{}]", entry.id, kind),
                format!("repo: {}", entry.repo_root),
                format!("commit: {} · branch at capture: {branch}", entry.commit),
                format!("created: {}", entry.created_at),
                format!("target: {target_label}"),
            ],
            consequence: "rewrites the worktree+index to the checkpoint and DELETES untracked files created after it; a mandatory pre-restore checkpoint is captured first for recovery; refuses shared worktrees (>=2 live panes) and unreachable sessions".to_string(),
            danger: true,
            confirm_label: "Restore".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec!["restore".to_string(), entry.id.clone()],
                label: "restore".to_string(),
                done: TaskDone::PushMutationDetail {
                    title: format!("restore {}", short_id(&entry.id)),
                    reload_initiator: true,
                },
            },
        });
    }

    fn confirm_delete(&mut self, entry: &CheckpointEntry) {
        self.open_confirm(ConfirmModal {
            title: "Delete checkpoint?".to_string(),
            target_lines: vec![
                format!("checkpoint: {} [{}]", entry.id, checkpoint_kind(entry)),
                format!("repo: {}", entry.repo_root),
                format!("ref: {}", entry.ref_),
            ],
            consequence: "deletes the hidden git ref and the state entry; the checkpoint objects become unrecoverable once git gc runs".to_string(),
            danger: true,
            confirm_label: "Delete".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Run {
                args: vec!["delete".to_string(), entry.id.clone()],
                label: "delete".to_string(),
                done: TaskDone::PopStatus,
            },
        });
    }

    // --- rendering ------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(1),
        ])
        .split(area);
        // The console (root `List` screen) renders only while it is
        // the top screen; pushed screens replace it as chromeless
        // canvas surfaces (tui-visual-v1 §5). Skipping the console
        // render also keeps its hit regions from leaking clicks
        // through the covering surface.
        if matches!(self.top(), Screen::List(_)) {
            self.render_console(frame, chunks[0]);
        } else {
            frame.render_widget(Clear, chunks[0]);
            self.render_screen(frame, chunks[0]);
        }
        // Status line.
        let status = format!(
            "{}{}",
            if self.status_left.is_empty() {
                String::new()
            } else {
                format!("{}  ", self.status_left)
            },
            self.status_right,
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                clip(&status, chunks[1].width as usize),
                self.theme.muted,
            ))),
            chunks[1],
        );
        if self.modal.is_some() {
            self.render_modal(frame, chunks[0]);
        }
    }

    /// v2 console (`tui-visual-v2` §3.5): context strip with surface
    /// actions, scope strip with inline repo/group fields + limit
    /// chip + `/` filter, `ListRow` checkpoint rows, and a status
    /// strip carrying key hints + scroll position.
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let width = bands.context.width;
        let Screen::List(s) = &mut self.stack[0] else {
            return;
        };
        if s.phase != Phase::Ready {
            let lines = loading_error_lines(
                s.phase,
                "loading checkpoints…",
                "failed to load checkpoints",
                &s.error_text,
                area.width as usize,
                area.height as usize,
                "R — retry",
                &theme,
            );
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }

        // Gate flags computed before the mutable list borrow below.
        let can_create = mutation_allowed(self.capability.as_ref(), "create").allowed;
        let can_save = mutation_allowed(self.capability.as_ref(), "save").allowed;
        let target_label = format_target_label(&self.target);
        let pending = match s.pending_count {
            None => "pend:?".to_string(),
            Some(0) => "pend:0".to_string(),
            Some(n) => format!("pend:{n}"),
        };

        // --- context strip: identity · state + surface actions --------
        let mut left = vec![Span::styled(
            format!(" checkpoints — {} · ", sanitize_display(&target_label)),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        left.push(Span::styled(
            format!(
                "{} · {} · ",
                s.repo_filter
                    .as_deref()
                    .map(|r| format!("repo {r}"))
                    .unwrap_or_else(|| "all repos".to_string()),
                pending,
            ),
            theme.muted,
        ));
        let mut actions = vec![
            RowAction::primary("capture", can_create),
            RowAction::secondary("save group", can_save),
            RowAction::secondary("groups", true),
            RowAction::secondary("maint", true),
        ];
        let mut ctx_hits = vec![HIT_CAPTURE, HIT_SAVE_GROUP, HIT_GROUPS, HIT_MAINT];
        if matches!(s.pending_count, Some(n) if n > 0) {
            actions.push(RowAction::secondary("drain", true));
            ctx_hits.push(HIT_DRAIN);
        }
        actions.push(RowAction::secondary("refresh", true));
        ctx_hits.push(HIT_REFRESH);
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits.iter()) {
            self.hits.push(
                *id,
                Rect::new(bands.context.x + x, bands.context.y, *w, 1),
            );
        }

        // --- scope strip: inline fields + limit chip + `/` filter -----
        let scope_right = bands.scope.x.saturating_add(bands.scope.width);
        let scope_w = bands.scope.width;
        let mut spans: Vec<Span<'static>> = Vec::new();
        let mut x = bands.scope.x;

        // repo field — always composed; the hit region is only
        // recorded when it fits (f/F keep it reachable at any width).
        let repo_text = if s.repo_field.text.is_empty() && s.field_focus != FieldFocus::Repo {
            "(all)".to_string()
        } else {
            s.repo_field.text.clone()
        };
        let repo_focused = s.field_focus == FieldFocus::Repo;
        let repo_clip = clip(&sanitize_display(&repo_text), 24);
        let repo_w = 6 + UnicodeWidthStr::width(repo_clip.as_str()) as u16
            + u16::from(repo_focused);
        if scope_w >= 16 && x + repo_w <= scope_right {
            spans.push(Span::styled(" repo: ", theme.muted));
            spans.push(Span::styled(
                repo_clip,
                if repo_focused {
                    theme.foreground
                } else {
                    theme.muted
                },
            ));
            if repo_focused {
                spans.push(Span::styled("▏", theme.foreground));
            }
            self.hits
                .push(HIT_REPO_FIELD, Rect::new(x, bands.scope.y, repo_w, 1));
            x += repo_w;
            spans.push(Span::raw(" "));
            x += 1;
        }

        // group field + limit chip (shed together below 56 cols, as in
        // the v1 controls row; keys stay live at every width).
        if scope_w >= 56 {
            let group_text = if s.group_field.text.is_empty()
                && s.field_focus != FieldFocus::Group
            {
                "(all)".to_string()
            } else {
                s.group_field.text.clone()
            };
            let group_focused = s.field_focus == FieldFocus::Group;
            let group_clip = clip(&sanitize_display(&group_text), 20);
            let group_w = 8 + UnicodeWidthStr::width(group_clip.as_str()) as u16
                + u16::from(group_focused);
            if x + group_w + 8 <= scope_right {
                spans.push(Span::styled(" group: ", theme.muted));
                spans.push(Span::styled(
                    group_clip,
                    if group_focused {
                        theme.foreground
                    } else {
                        theme.muted
                    },
                ));
                if group_focused {
                    spans.push(Span::styled("▏", theme.foreground));
                }
                self.hits.push(
                    HIT_GROUP_FIELD,
                    Rect::new(x, bands.scope.y, group_w, 1),
                );
                x += group_w;
                spans.push(Span::raw(" "));
                x += 1;
            }
            let limit_label = format!("limit {}", LIMIT_OPTIONS[s.limit_index]);
            let (limit_spans, limit_w) =
                button(&limit_label, ButtonKind::Secondary, true, false, &theme);
            if x + limit_w + 4 <= scope_right {
                spans.extend(limit_spans);
                self.hits
                    .push(HIT_LIMIT, Rect::new(x, bands.scope.y, limit_w, 1));
                x += limit_w;
                spans.push(Span::raw(" "));
                x += 1;
            }
        }

        // `/` filter state trails the fields (editing draft or the
        // committed query); keyboard `/` works regardless of width.
        if s.list.filter_line_visible() {
            let q = s.list.filter_query();
            let draft = if s.list.filter_active {
                format!("{}▏", sanitize_display(&q))
            } else {
                sanitize_display(&q)
            };
            let ftext = format!(" / {draft}");
            let avail = scope_right.saturating_sub(x) as usize;
            if avail > 0 {
                spans.push(Span::styled(
                    clip(&ftext, avail),
                    theme.primary,
                ));
            }
        }
        frame.render_widget(Paragraph::new(Line::from(spans)), bands.scope);

        // --- body: v2 list rows ---------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        // §3.5.1 repo group headers: rank = first-appearance order of
        // repo basenames in the payload; the header carries the repo
        // name + member count.
        let repo_order = repo_group_order(&s.entries);
        let group_of = |item: &SelectItem<CheckpointEntry>| -> u8 {
            repo_order
                .iter()
                .position(|r| *r == repo_basename(&item.value.repo_root))
                .map(|i| i.min(255) as u8)
                .unwrap_or(u8::MAX)
        };
        let group_header = |rank: u8, count: usize, w: u16, t: &Theme| -> Line<'static> {
            let name = repo_order
                .get(rank as usize)
                .cloned()
                .unwrap_or_else(|| "other".to_string());
            console_group_header(&name, count, t.muted, None, w, t).0
        };
        let (lines, item_hits, scroll_pos) = {
            let (ls, hits, _top) = s.list.render_rows(
                body.width,
                body_h,
                &theme,
                checkpoint_list_row,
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

        // --- status strip: hints + scroll position --------------------
        let hint_src = "enter detail · j/k move · / filter · f/F fields · l limit · c/w new · s group · g groups · m maint · a drain · r reload · ? help · q quit";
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


    /// `expanded` overlay bodies for every pushed screen
    /// (`tui-surfaces/v2` §3.1). The root `List` console is rendered
    /// separately by `render_console`.
    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let width = area.width as usize;
        let height = area.height as usize;
        // Borrow the stack slot directly (not `top_mut`) so arms can
        // also push mouse hit regions into `self.hits`.
        match self.stack.last_mut().expect("stack never empty") {
            // The root console renders via `render_console`; this arm
            // only guards the impossible case of List on top of the
            // stack while another screen is open.
            Screen::List(_) => {}
            Screen::Detail(s) => {
                if s.phase != Phase::Ready {
                    let title = if s.phase == Phase::Missing {
                        format!("checkpoint not found: {}", s.checkpoint_id)
                    } else if s.phase == Phase::Loading {
                        "loading checkpoint…".to_string()
                    } else {
                        "failed to load checkpoint".to_string()
                    };
                    let lines = loading_error_lines(
                        s.phase,
                        "loading checkpoint…",
                        &title,
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — back",
                        &self.theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                // `expanded` view: bordered full-body frame
                // (tui-surfaces/v1 §3).
                let title = s
                    .entry
                    .as_ref()
                    .and_then(|e| e.label.clone())
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| short_id(&s.checkpoint_id).to_string());
                let theme = self.theme.clone();
                let mut lines: Vec<Line> = vec![Line::from(vec![
                    Span::styled(" checkpoint ".to_string(), theme.primary),
                    Span::styled(
                        sanitize_display(&title),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" — {}", sanitize_display(short_id(&s.checkpoint_id))),
                        theme.muted,
                    ),
                ])];
                lines.push(Line::from(""));
                let body_top = lines.len();
                let body_h = height.saturating_sub(body_top + 1).max(1);
                let wrapped = wrap_all(&s.content, width.saturating_sub(1).max(1));
                let max_scroll = wrapped.len().saturating_sub(body_h);
                s.scroll = s.scroll.min(max_scroll);
                for v in wrapped.iter().skip(s.scroll).take(body_h) {
                    lines.push(Line::from(Span::styled(clip(v, width), theme.foreground)));
                }
                while lines.len() + 1 < height {
                    lines.push(Line::from(""));
                }
                let pos = if wrapped.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", s.scroll + 1, wrapped.len())
                };
                let hint = "p plan · d diff HEAD · o diff side · r restore · x delete · g group · j/k scroll · esc back";
                let hint_w = UnicodeWidthStr::width(hint);
                let pos_w = UnicodeWidthStr::width(pos.as_str());
                let gap = width.saturating_sub(hint_w + pos_w + 1);
                lines.push(Line::from(vec![
                    Span::styled(format!(" {hint} "), theme.muted),
                    Span::raw(" ".repeat(gap)),
                    Span::styled(pos, theme.muted),
                ]));
                lines.truncate(height);
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Diff(s) => {
                let theme = self.theme.clone();
                if s.phase == Phase::Loading {
                    frame.render_widget(
                        Paragraph::new(vec![Line::from(Span::styled(
                            "loading diff…",
                            theme.muted,
                        ))]),
                        area,
                    );
                    return;
                }
                if s.phase == Phase::Error {
                    let lines = loading_error_lines(
                        s.phase,
                        "",
                        "failed to load diff",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · esc — back",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let header = Line::from(vec![
                    Span::styled(" diff ".to_string(), theme.primary),
                    Span::styled(
                        sanitize_display(&s.title),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    ),
                ]);
                let lines = canvas_lines(
                    &theme,
                    header,
                    &s.source_lines,
                    &mut s.scroll,
                    width,
                    height,
                    "j/k scroll · esc back",
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::GroupList(s) => {
                let theme = self.theme.clone();
                if s.phase != Phase::Ready {
                    let lines = loading_error_lines(
                        s.phase,
                        "loading groups…",
                        "failed to load groups",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · esc — back",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                // Chromeless canvas: themed header + list rows
                // (tui-visual-v1 §5).
                let body_h = height.saturating_sub(1).max(1);
                let body = s.list.render(width, body_h, &theme);
                let mut lines = vec![Line::from(vec![
                    Span::styled(" groups ".to_string(), theme.primary),
                    Span::styled("— named checkpoint sets".to_string(), theme.muted),
                ])];
                lines.extend(body);
                lines.truncate(height);
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                frame.render_widget(Paragraph::new(lines), area);
                // Row hit regions for click-to-select. Geometry
                // mirrors SelectList::render_impl: header row, then
                // filter line + item rows.
                let filter_visible = usize::from(s.list.filter_line_visible());
                let len = s.list.filtered_len();
                let chrome_impl = filter_visible + usize::from(len > 0);
                let visible = body_h.saturating_sub(chrome_impl + 1).max(1);
                let top = s.list.scroll_top();
                for i in 0..visible.min(len.saturating_sub(top)) {
                    let pos = top + i;
                    self.hits.push(
                        HIT_GROUPLIST_ITEM_BASE + pos as u32,
                        Rect::new(
                            area.x,
                            area.y + 1 + filter_visible as u16 + i as u16,
                            area.width,
                            1,
                        ),
                    );
                }
            }
            Screen::GroupDetail(s) => {
                let theme = self.theme.clone();
                if s.phase != Phase::Ready {
                    let title = format!("loading group {}…", short_id(&s.group_id));
                    let lines = loading_error_lines(
                        s.phase,
                        &title,
                        "failed to load group",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · esc — back",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let mut repos: Vec<String> =
                    s.members.iter().map(|m| m.repo_root.clone()).collect();
                repos.sort();
                repos.dedup();
                let summary = format!(
                    "{} member(s) · {} repo(s) · r restore-group",
                    s.members.len(),
                    repos.len()
                );
                // Chromeless canvas: themed header + member rows
                // (tui-visual-v1 §5).
                let body_h = height.saturating_sub(1).max(1);
                let body = s.list.render(width, body_h, &theme);
                let mut lines = vec![Line::from(vec![
                    Span::styled(" group ".to_string(), theme.primary),
                    Span::styled(
                        sanitize_display(short_id(&s.group_id)),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" — {summary}"), theme.muted),
                ])];
                lines.extend(body);
                lines.truncate(height);
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                frame.render_widget(Paragraph::new(lines), area);
                let filter_visible = usize::from(s.list.filter_line_visible());
                let len = s.list.filtered_len();
                let chrome_impl = filter_visible + usize::from(len > 0);
                let visible = body_h.saturating_sub(chrome_impl + 1).max(1);
                let top = s.list.scroll_top();
                for i in 0..visible.min(len.saturating_sub(top)) {
                    let pos = top + i;
                    self.hits.push(
                        HIT_GROUPDETAIL_ITEM_BASE + pos as u32,
                        Rect::new(
                            area.x,
                            area.y + 1 + filter_visible as u16 + i as u16,
                            area.width,
                            1,
                        ),
                    );
                }
            }
            Screen::Retention(s) => {
                let theme = self.theme.clone();
                if s.phase == Phase::Loading {
                    frame.render_widget(
                        Paragraph::new(vec![Line::from(Span::styled(
                            format!("{} dry-run…", s.mode.command()),
                            theme.muted,
                        ))]),
                        area,
                    );
                    return;
                }
                if s.phase == Phase::Error {
                    let lines = loading_error_lines(
                        s.phase,
                        "",
                        &format!("{} failed", s.mode.command()),
                        &s.error_text,
                        width,
                        height,
                        "r — retry dry-run · esc — back",
                        &theme,
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let footer = if s.phase == Phase::Applied {
                    "a apply again · r re-run dry-run · j/k scroll · esc back"
                } else {
                    "a apply for real (confirm) · r re-run dry-run · j/k scroll · esc back"
                };
                let header = Line::from(vec![
                    Span::styled(" retention ".to_string(), theme.primary),
                    Span::styled(
                        sanitize_display(&s.title),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    ),
                ]);
                let lines = canvas_lines(
                    &theme,
                    header,
                    &s.source_lines,
                    &mut s.scroll,
                    width,
                    height,
                    footer,
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Scroll(s) => {
                let theme = self.theme.clone();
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
                        Span::styled(format!("{}▏", sanitize_display(&placeholder)), theme.muted),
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
        let list_h = want
            .clamp(6, 18)
            .min(area.height.saturating_sub(8) as usize);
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
            (if c.danger {
                theme.error
            } else {
                theme.foreground
            })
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
        let (no_spans, no_w) = button(
            "cancel",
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

    // --- panel focus / context card / mouse (tui-surfaces/v1) -------------------

    // --- mouse + console dispatch (tui-surfaces/v2 §5) -------------------------

    /// `list` argv shared by the console's reload paths: committed
    /// repo/group filters + limit, always `--no-drain`.
    fn console_list_args(s: &ListScreen) -> Vec<String> {
        let mut args = vec![
            "list".to_string(),
            "--limit".to_string(),
            s.limit.to_string(),
        ];
        if let Some(r) = &s.repo_filter {
            args.push("--repo".to_string());
            args.push(r.clone());
        }
        if let Some(g) = &s.group_filter {
            args.push("--group".to_string());
            args.push(g.clone());
        }
        args.push("--no-drain".to_string());
        args
    }

    /// Reload the root list with the console's committed filters.
    fn console_reload(&mut self) {
        if let Screen::List(s) = self.stack.first_mut().expect("stack never empty") {
            s.phase = Phase::Loading;
            let args = Self::console_list_args(s);
            self.start_task(TaskKind::ListLoad, "list", args, TaskDone::ScreenLoad);
        }
    }

    /// Commit the inline repo/group fields and reload (GUI FilterBar
    /// Enter semantics).
    fn commit_console_fields(&mut self) {
        if let Screen::List(s) = self.stack.first_mut().expect("stack never empty") {
            s.repo_filter = {
                let t = s.repo_field.text.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            };
            s.group_filter = {
                let t = s.group_field.text.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            };
            s.field_focus = FieldFocus::None;
        }
        self.console_reload();
    }

    /// Focus an inline filter field (`f`/`F` keys or chip click).
    fn focus_console_field(&mut self, focus: FieldFocus) {
        if let Screen::List(s) = self.stack.first_mut().expect("stack never empty") {
            s.field_focus = focus;
            match focus {
                FieldFocus::Repo => {
                    s.repo_field = FieldState::new(s.repo_filter.clone().unwrap_or_default())
                }
                FieldFocus::Group => {
                    s.group_field = FieldState::new(s.group_filter.clone().unwrap_or_default())
                }
                FieldFocus::None => {}
            }
        }
    }

    /// `[ capture ]` chip menu — GUI CreateForm target select.
    fn open_capture_menu(&mut self) {
        let mut list = SelectList::new("no targets");
        list.set_items(vec![
            SelectItem {
                value: "pane".to_string(),
                label: "focused pane (pinned at launch)".to_string(),
                detail: "capture the pane's repo worktree".to_string(),
            },
            SelectItem {
                value: "repo".to_string(),
                label: "repository path".to_string(),
                detail: "capture an explicit repo path".to_string(),
            },
        ]);
        self.modal = Some(Modal::Select(SelectModal {
            purpose: SelectPurpose::CaptureTarget,
            list,
            title: "capture target".to_string(),
        }));
    }

    /// `limit N` chip menu — GUI limit select.
    fn open_limit_menu(&mut self) {
        let mut list = SelectList::new("no limits");
        list.set_items(
            LIMIT_OPTIONS
                .iter()
                .map(|n| SelectItem {
                    value: n.to_string(),
                    label: n.to_string(),
                    detail: String::new(),
                })
                .collect(),
        );
        self.modal = Some(Modal::Select(SelectModal {
            purpose: SelectPurpose::Limit,
            list,
            title: "list limit".to_string(),
        }));
    }

    /// `[ maint ]` chip menu — GUI Maintenance dialog entry points
    /// (dry-run first; `a` applies inside the retention view).
    fn open_maintenance_menu(&mut self) {
        let mut list = SelectList::new("no maintenance commands");
        list.set_items(vec![
            SelectItem {
                value: "gc".to_string(),
                label: "gc — garbage-collect unreachable checkpoints".to_string(),
                detail: "dry-run first, apply inside the view".to_string(),
            },
            SelectItem {
                value: "prune".to_string(),
                label: "prune — prune expired checkpoints".to_string(),
                detail: "dry-run first, apply inside the view".to_string(),
            },
        ]);
        self.modal = Some(Modal::Select(SelectModal {
            purpose: SelectPurpose::Maintenance,
            list,
            title: "maintenance".to_string(),
        }));
    }

    /// Push the retention view + its dry-run task (shared by the
    /// `G`/`p` keys and the maintenance menu).
    fn open_retention(&mut self, mode: RetentionMode) {
        self.push(Screen::Retention(RetentionScreen::new(mode)));
        let label = match mode {
            RetentionMode::Gc => "gc dry-run",
            RetentionMode::Prune => "prune dry-run",
        };
        self.start_task(
            TaskKind::RetentionRun,
            label,
            read_args(&[mode.command(), "--dry-run"]),
            TaskDone::ScreenLoad,
        );
    }

    /// Mouse handling (tui-surfaces/v2 §5): the hit map records every
    /// clickable region during render — console chips/fields/rows,
    /// expanded-screen rows, and modal controls (pushed last, so they
    /// win overlaps). Every pointer op has a keyboard equivalent.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                if self.modal.is_some() {
                    return; // overlays keep keyboard scroll parity only
                }
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match self.stack.last_mut().expect("stack never empty") {
                    Screen::Detail(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::Diff(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::Retention(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::Scroll(s) => s.scroll = (s.scroll as isize + delta).max(0) as usize,
                    Screen::GroupDetail(s) => {
                        s.list.nudge_clamped(delta);
                    }
                    Screen::GroupList(s) => s.list.nudge_clamped(delta),
                    Screen::List(s) => s.list.nudge_clamped(delta),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                if self.modal.is_some() {
                    // Only modal-range ids are live while an overlay
                    // is open; everything beneath is click-through-safe
                    // because modal regions were pushed last.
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

    /// Dispatch a console/expanded-screen hit id (mouse click).
    fn dispatch_hit(&mut self, id: u32) {
        match id {
            HIT_REFRESH => self.console_reload(),
            HIT_CAPTURE => self.open_capture_menu(),
            HIT_SAVE_GROUP => self.save_group(),
            HIT_GROUPS => self.apply_key_act(KeyAct::PushGroupList),
            HIT_MAINT => self.open_maintenance_menu(),
            HIT_DRAIN => self.drain_pending(),
            HIT_REPO_FIELD => self.focus_console_field(FieldFocus::Repo),
            HIT_GROUP_FIELD => self.focus_console_field(FieldFocus::Group),
            HIT_LIMIT => self.open_limit_menu(),
            _ if (HIT_ITEM_BASE..HIT_GROUPLIST_ITEM_BASE).contains(&id) => {
                if let Screen::List(s) = self.stack.first_mut().expect("stack never empty") {
                    let pos = (id - HIT_ITEM_BASE) as usize;
                    s.list.set_cursor_filtered(pos);
                }
            }
            _ if (HIT_GROUPLIST_ITEM_BASE..HIT_GROUPDETAIL_ITEM_BASE).contains(&id) => {
                if let Screen::GroupList(s) = self.stack.last_mut().expect("stack never empty") {
                    let pos = (id - HIT_GROUPLIST_ITEM_BASE) as usize;
                    s.list.set_cursor_filtered(pos);
                }
            }
            _ if (HIT_GROUPDETAIL_ITEM_BASE..HIT_MODAL_YES).contains(&id) => {
                if let Screen::GroupDetail(s) = self.stack.last_mut().expect("stack never empty") {
                    let pos = (id - HIT_GROUPDETAIL_ITEM_BASE) as usize;
                    s.list.set_cursor_filtered(pos);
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
                // HIT_MODAL_NO / outside: drop the modal (cancel).
            }
            Some(Modal::Select(mut sel)) => {
                if id >= HIT_MODAL_ITEM_BASE {
                    // Clicked row k → filtered position scroll_top + k.
                    let k = (id - HIT_MODAL_ITEM_BASE) as usize;
                    let pos = sel.list.scroll_top() + k;
                    sel.list.set_cursor_filtered(pos);
                    let picked = sel.list.selected().map(|i| i.value.clone());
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
            other => {
                self.modal = other;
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
            KeyAct::Status(msg) => self.set_status_left(msg),
            KeyAct::Start {
                kind,
                label,
                args,
                done,
            } => self.start_task(kind, label, args, done),
            KeyAct::CreatePinned => self.create_for_pinned_pane(),
            KeyAct::CreateRepo => self.create_by_repo_path(),
            KeyAct::SaveGroup => self.save_group(),
            KeyAct::DrainPending => self.drain_pending(),
            KeyAct::CommitFilters => self.commit_console_fields(),
            KeyAct::FocusField(f) => self.focus_console_field(f),
            KeyAct::OpenCaptureMenu => self.open_capture_menu(),
            KeyAct::OpenLimitMenu => self.open_limit_menu(),
            KeyAct::OpenMaintenanceMenu => self.open_maintenance_menu(),
            KeyAct::PushGroupList => {
                self.push(Screen::GroupList(GroupListScreen {
                    list: SelectList::new("no checkpoint groups — groups come from `save`"),
                    phase: Phase::Loading,
                    error_text: String::new(),
                }));
                self.start_task(
                    TaskKind::GroupListLoad,
                    "groups",
                    read_args(&["list", "--limit", "1000"]),
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::PushRetention(mode) => self.open_retention(mode),
            KeyAct::OpenCheckpoint(id) => {
                self.push(Screen::Detail(Box::new(DetailScreen::new(&id))));
                self.start_task(
                    TaskKind::DetailLoad,
                    "show",
                    read_args(&["show", &id]),
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::PushGroupDetail(gid) => {
                self.push(Screen::GroupDetail(GroupDetailScreen::new(&gid)));
                self.start_task(
                    TaskKind::GroupDetailLoad,
                    "group",
                    read_args(&["list", "--group", &gid, "--limit", "500"]),
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::PlanPreview(id) => self.plan_preview(&id),
            KeyAct::DiffView { a, b, repo_root } => self.diff_view(&a, &b, repo_root.as_deref()),
            KeyAct::PickOtherSide { side_a, repo_root } => self.pick_other_side(&side_a, repo_root),
            KeyAct::PickDiffSide {
                side_a,
                side_b,
                repo_root,
            } => self.pick_other_side_from_diff(&side_a, &side_b, repo_root),
            KeyAct::Restore(entry) => self.restore_flow(&entry),
            KeyAct::Delete(entry) => self.delete_flow(&entry),
            KeyAct::RestoreGroup { group_id, members } => self.restore_group(&group_id, &members),
            KeyAct::RetentionApply(mode) => self.retention_apply(mode),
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
                            // Cancelled — drop the modal.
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
                self.modal = Some(Modal::Confirm(Box::new(c)));
            }
            None => {}
        }
    }

    fn resolve_select(&mut self, purpose: SelectPurpose, value: String) {
        match purpose {
            SelectPurpose::DiffSide {
                side_a, repo_root, ..
            } => {
                self.diff_view(&side_a, &value, repo_root.as_deref());
            }
            SelectPurpose::CaptureTarget => match value.as_str() {
                "pane" => self.create_for_pinned_pane(),
                "repo" => self.create_by_repo_path(),
                _ => {}
            },
            SelectPurpose::Limit => {
                if let Ok(n) = value.parse::<usize>() {
                    if let Some(i) = LIMIT_OPTIONS.iter().position(|o| *o == n) {
                        if let Screen::List(s) = self.stack.first_mut().expect("stack never empty")
                        {
                            s.limit = n;
                            s.limit_index = i;
                        }
                        self.console_reload();
                    }
                }
            }
            SelectPurpose::Maintenance => match value.as_str() {
                "gc" => self.open_retention(RetentionMode::Gc),
                "prune" => self.open_retention(RetentionMode::Prune),
                _ => {}
            },
        }
    }
}

// --- key handling (free fns so `App` methods stay borrowable) --------------------

/// Result of a key press against the top screen; applied by
/// `App::apply_key_act` once the screen is back on the stack.
enum KeyAct {
    None,
    Quit,
    Pop,
    Status(&'static str),
    Start {
        kind: TaskKind,
        label: &'static str,
        args: Vec<String>,
        done: TaskDone,
    },
    CreatePinned,
    CreateRepo,
    OpenCaptureMenu,
    SaveGroup,
    DrainPending,
    /// Commit the inline repo/group fields and reload the list.
    CommitFilters,
    /// Focus an inline filter field.
    FocusField(FieldFocus),
    OpenLimitMenu,
    OpenMaintenanceMenu,
    PushGroupList,
    PushRetention(RetentionMode),
    OpenCheckpoint(String),
    PushGroupDetail(String),
    PlanPreview(String),
    DiffView {
        a: String,
        b: String,
        repo_root: Option<String>,
    },
    PickOtherSide {
        side_a: String,
        repo_root: Option<String>,
    },
    PickDiffSide {
        side_a: String,
        side_b: String,
        repo_root: Option<String>,
    },
    Restore(CheckpointEntry),
    Delete(CheckpointEntry),
    RestoreGroup {
        group_id: String,
        members: Vec<CheckpointEntry>,
    },
    RetentionApply(RetentionMode),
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

fn detail_reload(id: String) -> KeyAct {
    let mut args = vec!["show".to_string(), id];
    args.push("--no-drain".to_string());
    KeyAct::Start {
        kind: TaskKind::DetailLoad,
        label: "show",
        args,
        done: TaskDone::ScreenLoad,
    }
}

fn screen_key_action(s: &mut Screen, ev: &KeyEvent) -> KeyAct {
    match s {
        Screen::List(l) => list_key_action(l, ev),
        Screen::Detail(d) => detail_key_action(d, ev),
        Screen::Diff(d) => diff_key_action(d, ev),
        Screen::GroupList(g) => group_list_key_action(g, ev),
        Screen::GroupDetail(g) => group_detail_key_action(g, ev),
        Screen::Retention(r) => retention_key_action(r, ev),
        Screen::Scroll(sc) => scroll_screen_key_action(sc, ev),
    }
}

/// Console key handling (`tui-surfaces/v2`): inline filter fields
/// take priority while focused; otherwise the row list keeps its
/// SelectList navigation and the command keys map to chips/menus.
fn list_key_action(s: &mut ListScreen, ev: &KeyEvent) -> KeyAct {
    // Inline field editing (repo/group filters).
    if s.field_focus != FieldFocus::None {
        let field = match s.field_focus {
            FieldFocus::Repo => &mut s.repo_field,
            FieldFocus::Group => &mut s.group_field,
            FieldFocus::None => unreachable!(),
        };
        match ev.code {
            KeyCode::Esc => {
                s.field_focus = FieldFocus::None;
            }
            KeyCode::Enter => return KeyAct::CommitFilters,
            KeyCode::Backspace => field.backspace(),
            KeyCode::Delete => field.delete(),
            KeyCode::Left => field.move_left(),
            KeyCode::Right => field.move_right(),
            KeyCode::Home => field.cursor = 0,
            KeyCode::End => field.cursor = field.text.chars().count(),
            KeyCode::Char(c)
                if !ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                field.insert(c);
            }
            _ => {}
        }
        return KeyAct::None;
    }

    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenCheckpoint(item.value.id.clone()),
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
        'c' => KeyAct::CreatePinned,
        'C' => KeyAct::OpenCaptureMenu,
        'w' => KeyAct::CreateRepo,
        's' => KeyAct::SaveGroup,
        'g' => KeyAct::PushGroupList,
        'G' => KeyAct::PushRetention(RetentionMode::Gc),
        'p' => KeyAct::PushRetention(RetentionMode::Prune),
        'm' => KeyAct::OpenMaintenanceMenu,
        'a' => KeyAct::DrainPending,
        'f' => KeyAct::FocusField(FieldFocus::Repo),
        'F' => KeyAct::FocusField(FieldFocus::Group),
        'l' => KeyAct::OpenLimitMenu,
        'r' | 'R' => {
            let args = App::console_list_args(s);
            s.phase = Phase::Loading;
            KeyAct::Start {
                kind: TaskKind::ListLoad,
                label: "list",
                args,
                done: TaskDone::ScreenLoad,
            }
        }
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
                let id = s.checkpoint_id.clone();
                s.phase = Phase::Loading;
                detail_reload(id)
            }
            KeyCode::Esc | KeyCode::Char('q') => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    let Some(entry) = s.entry.clone() else {
        return KeyAct::None;
    };
    let id = s.checkpoint_id.clone();
    match ev.code {
        KeyCode::Char('p') => KeyAct::PlanPreview(id),
        KeyCode::Char('d') => KeyAct::DiffView {
            a: id,
            b: "HEAD".to_string(),
            repo_root: Some(entry.repo_root.clone()),
        },
        KeyCode::Char('o') => KeyAct::PickOtherSide {
            side_a: id,
            repo_root: Some(entry.repo_root.clone()),
        },
        KeyCode::Char('r') => KeyAct::Restore(entry),
        KeyCode::Char('x') => KeyAct::Delete(entry),
        KeyCode::Char('g') => match &entry.group_id {
            Some(gid) => KeyAct::PushGroupDetail(gid.clone()),
            None => KeyAct::Status("checkpoint has no group_id"),
        },
        KeyCode::Char('R') => {
            s.phase = Phase::Loading;
            detail_reload(id)
        }
        KeyCode::Esc | KeyCode::Char('q') => KeyAct::Pop,
        _ => KeyAct::None,
    }
}

fn diff_key_action(s: &mut DiffScreen, ev: &KeyEvent) -> KeyAct {
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind != KeyEventKind::Press {
        return KeyAct::None;
    }
    if plain_char(ev, 'o') {
        return KeyAct::PickDiffSide {
            side_a: s.side_a.clone(),
            side_b: s.side_b.clone(),
            repo_root: s.repo_root.clone(),
        };
    }
    if (plain_char(ev, 'r') || plain_char(ev, 'R')) && s.phase == Phase::Error {
        let a = s.side_a.clone();
        let b = s.side_b.clone();
        let repo = s.repo_root.clone();
        s.phase = Phase::Loading;
        return KeyAct::DiffView {
            a,
            b,
            repo_root: repo,
        };
    }
    if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
        return KeyAct::Pop;
    }
    KeyAct::None
}

fn group_list_key_action(s: &mut GroupListScreen, ev: &KeyEvent) -> KeyAct {
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::PushGroupDetail(item.value.group_id.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Pop,
    }
    if plain_char(ev, 'r') || plain_char(ev, 'R') {
        s.phase = Phase::Loading;
        return KeyAct::Start {
            kind: TaskKind::GroupListLoad,
            label: "groups",
            args: read_args(&["list", "--limit", "1000"]),
            done: TaskDone::ScreenLoad,
        };
    }
    KeyAct::None
}

fn group_detail_key_action(s: &mut GroupDetailScreen, ev: &KeyEvent) -> KeyAct {
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenCheckpoint(item.value.id.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Pop,
    }
    if plain_char(ev, 'r') && s.phase == Phase::Ready {
        return KeyAct::RestoreGroup {
            group_id: s.group_id.clone(),
            members: s.members.clone(),
        };
    }
    if plain_char(ev, 'r') || plain_char(ev, 'R') {
        s.phase = Phase::Loading;
        let gid = s.group_id.clone();
        return KeyAct::Start {
            kind: TaskKind::GroupDetailLoad,
            label: "group",
            args: read_args(&["list", "--group", &gid, "--limit", "500"]),
            done: TaskDone::ScreenLoad,
        };
    }
    KeyAct::None
}

fn retention_key_action(s: &mut RetentionScreen, ev: &KeyEvent) -> KeyAct {
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind != KeyEventKind::Press {
        return KeyAct::None;
    }
    if plain_char(ev, 'a') && (s.phase == Phase::Ready || s.phase == Phase::Applied) {
        return KeyAct::RetentionApply(s.mode);
    }
    if (plain_char(ev, 'r') || plain_char(ev, 'R')) && s.phase != Phase::Loading {
        let mode = s.mode;
        s.phase = Phase::Loading;
        let label = match mode {
            RetentionMode::Gc => "gc dry-run",
            RetentionMode::Prune => "prune dry-run",
        };
        return KeyAct::Start {
            kind: TaskKind::RetentionRun,
            label,
            args: read_args(&[mode.command(), "--dry-run"]),
            done: TaskDone::ScreenLoad,
        };
    }
    if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
        return KeyAct::Pop;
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
        lines.push(Line::from(Span::styled(clip(l, width), theme.foreground)));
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
    let hint = format!(" {hint} ");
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

// --- entry points -------------------------------------------------------------------

fn tui_main(_args: &[String]) -> i32 {
    let target = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    // Capability document for mutation gating (fail closed on error).
    // `capability` never drains pending captures, so this read is safe.
    let capability = match cli::run_args(&["capability".to_string()]) {
        Ok(out) => Some(capability_doc(&out.payload)),
        Err(_) => None,
    };

    let mut app = App::new(target.clone(), capability);
    // Kick the initial list load.
    app.start_task(
        TaskKind::ListLoad,
        "list",
        read_args(&["list", "--limit", &LIST_LIMIT.to_string()]),
        TaskDone::ScreenLoad,
    );

    let title = format!(
        "Checkpoints v{PLUGIN_VERSION} — {}",
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("checkpoints tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(io::stdout())) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("checkpoints tui: {e}");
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
    let _ = writeln!(io::stdout(), "checkpoints tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("checkpoints tui: {e}");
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
                "usage: checkpoints tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)"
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

    fn entry(id: &str, repo: &str, label: Option<&str>, branch: &str) -> CheckpointEntry {
        CheckpointEntry {
            id: id.to_string(),
            repo_root: format!("/repos/{repo}"),
            repo_key: "k".to_string(),
            ref_: format!("refs/herdr-plugins/checkpoints/k/{id}"),
            commit: "abcdef1234567890".to_string(),
            head_sha: "0".repeat(40),
            branch: Some(branch.to_string()),
            created_at: "2025-01-01T00:00:00Z".to_string(),
            label: label.map(str::to_string),
            files_summary: None,
            files_summary_truncated: None,
            submodules: None,
            kind: Some("manual".to_string()),
            group_id: Some("grp-12345678".to_string()),
            extra: Default::default(),
        }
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
    fn row_uses_label_primary_and_hides_id_sha() {
        let theme = Theme::for_terminal();
        let item = checkpoint_select_item(&entry(
            "ck-abcdef123456",
            "hoxay-plugins",
            Some("nightly pair"),
            "main",
        ));
        let row = checkpoint_list_row(&item, false, &theme);
        let line = render_list_row(&row, 92, &theme).line;
        let backend = TestBackend::new(92, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(vec![line]), f.area()))
            .unwrap();
        let text = row_text(terminal.backend().buffer(), 0, 0, 92);
        assert!(text.contains("nightly pair"), "label primary: {text}");
        // §3.5.1: repo is group-common (header) — never repeated on
        // the row; branch + age stay as muted metadata.
        assert!(!text.contains("hoxay-plugins"), "repo stays in group header: {text}");
        assert!(text.contains("main"), "branch metadata: {text}");
        assert!(!text.contains("abcdef12"), "no short id: {text}");
        assert!(!text.contains("group:"), "no group badge: {text}");
    }

    #[test]
    fn unnamed_falls_back_to_age_once_and_branch() {
        let theme = Theme::for_terminal();
        let item = checkpoint_select_item(&entry(
            "ck-999988887777",
            "api-server",
            None,
            "feat/x",
        ));
        let row = checkpoint_list_row(&item, false, &theme);
        let line = render_list_row(&row, 92, &theme).line;
        let backend = TestBackend::new(92, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(vec![line]), f.area()))
            .unwrap();
        let text = row_text(terminal.backend().buffer(), 0, 0, 92);
        // §3.5.1 / #549 R3-03: unnamed primary says "unnamed
        // checkpoint · <age>" — never a bare age that reads as a
        // title; branch stays metadata, repo in the group header.
        assert!(text.contains("unnamed checkpoint"), "unnamed label: {text}");
        assert!(text.contains("feat/x"), "branch metadata: {text}");
        assert!(!text.contains("api-server"), "repo stays in group header: {text}");
        assert!(!text.contains("99998888"), "never a bare id: {text}");
    }

    #[test]
    fn repo_group_headers_render_at_all_widths() {
        let theme = Theme::for_terminal();
        let entries = vec![
            entry("ck-aaaaaaaa1111", "repo-a", Some("alpha"), "main"),
            entry("ck-bbbbbbbb2222", "repo-b", Some("beta"), "dev"),
        ];
        let order = repo_group_order(&entries);
        let mut items: Vec<_> = entries.iter().map(checkpoint_select_item).collect();
        items.sort_by_key(|it| {
            order
                .iter()
                .position(|r| *r == repo_basename(&it.value.repo_root))
                .unwrap_or(usize::MAX)
        });
        let mut list = SelectList::new("none");
        list.set_items(items);
        let group_of = |item: &SelectItem<CheckpointEntry>| -> u8 {
            order
                .iter()
                .position(|r| *r == repo_basename(&item.value.repo_root))
                .map(|i| i.min(255) as u8)
                .unwrap_or(u8::MAX)
        };
        let names = order.clone();
        let group_header = move |rank: u8, count: usize, w: u16, t: &Theme| -> Line<'static> {
            let name = names.get(rank as usize).cloned().unwrap_or_default();
            console_group_header(&name, count, t.muted, None, w, t).0
        };
        for width in [40u16, 60, 92, 120] {
            let (lines, _hits, _top) = list.render_rows(
                width,
                8,
                &theme,
                checkpoint_list_row,
                Some((&group_of, &group_header)),
            );
            let text = render_lines(&lines, width, 8).join("\n");
            assert!(text.contains("repo-a"), "w{width}: {text}");
            assert!(text.contains("repo-b"), "w{width}: {text}");
            assert!(text.contains("alpha"), "w{width}: {text}");
            assert!(text.contains("beta"), "w{width}: {text}");
        }
    }
}
