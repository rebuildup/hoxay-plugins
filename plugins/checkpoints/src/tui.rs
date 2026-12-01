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
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::{json, Map, Value};
use unicode_width::UnicodeWidthStr;

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize, pad_end, pad_start, wrap_text};

use crate::cli::{self, CliFailure};
use crate::state::{load_state, session_key_for, CheckpointEntry, PLUGIN_ID};

const PLUGIN_VERSION: &str = "0.4.0";
const LIST_LIMIT: usize = 500;

/// `tui-surfaces/v1` §6: below this width the docked `context` panel
/// collapses to an on-demand right-edge sheet.
const CONTEXT_BREAKPOINT_COLS: u16 = 92;
/// Desired docked/sheet width of the `context` panel.
const CONTEXT_COLS: u16 = 36;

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
    if id.len() > 8 { &id[..8] } else { id }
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
    let mut label_parts = vec![
        short_id(&entry.id).to_string(),
        format!("[{kind}]"),
    ];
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
                .map(|a| a.iter().map(|v| v.to_string().trim_matches('"').to_string()).collect())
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
                    v.as_array().map(|a| a.len().to_string()).unwrap_or_else(|| fmt_value(Some(v)))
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
        .map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect())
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
    lines.push(format!(
        "{command} — ok: {}",
        fmt_value(payload.get("ok"))
    ));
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
            .map(|a| a.iter().map(|v| v.as_str().unwrap_or("").to_string()).collect())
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
    Some(
        entries
            .values()
            .filter(|e| e.pending.is_some())
            .count(),
    )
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

    /// Whether `/` filter editing is active (tui-surfaces/v1 §4 — while
    /// editing, every key belongs to the list, never to panel focus).
    fn filtering(&self) -> bool {
        self.filter_active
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
    fn render(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.render_impl(width, height, true)
    }

    /// Render only the list column — no trailing detail pane. Used by
    /// `tui-surfaces/v1` primary panels, where the `context` panel
    /// carries the selection detail instead.
    fn render_list_only(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.render_impl(width, height, false)
    }

    fn render_impl(
        &mut self,
        width: usize,
        height: usize,
        allow_detail: bool,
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
        if self.filter_active || !self.committed_filter.is_empty() {
            let q = self.filter_query();
            let mut spans = vec![
                Span::styled("/", Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(
                    clip(&sanitize_display(&q), list_w.saturating_sub(2)),
                    if self.filter_active {
                        Style::default()
                    } else {
                        Style::default().add_modifier(Modifier::DIM)
                    },
                ),
            ];
            if self.filter_active {
                spans.push(Span::styled(
                    "▌",
                    Style::default().add_modifier(Modifier::REVERSED),
                ));
            }
            rows.push(Line::from(spans));
        }
        if list_len == 0 {
            rows.push(Line::from(Span::styled(
                format!("  {}", self.empty_text),
                Style::default().add_modifier(Modifier::DIM),
            )));
        } else {
            for i in 0..visible.min(list_len.saturating_sub(self.scroll_top)) {
                let row_idx = f[self.scroll_top + i];
                let item = &self.items[row_idx];
                let is_sel = row_idx == self.cursor;
                let style = if is_sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                let label_w = list_w.saturating_sub(4);
                let shown = ellipsize(&sanitize_display(&item.label), label_w);
                rows.push(Line::from(vec![
                    Span::styled(if is_sel { "❯ " } else { "  " }, style),
                    Span::styled(pad_end(&shown, label_w), style),
                ]));
            }
            if list_len > visible {
                let pos_text = format!("{}/{}", self.filtered_position() + 1, list_len);
                rows.push(Line::from(Span::styled(
                    pad_start(&pos_text, list_w),
                    Style::default().add_modifier(Modifier::DIM),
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
            spans.push(Span::styled(
                "│",
                Style::default().add_modifier(Modifier::DIM),
            ));
            spans.push(Span::raw(" "));
            let detail_row_idx = r as isize - filter_offset as isize;
            let (d_text, d_style) = if detail_row_idx == 0 {
                (
                    detail_title.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                )
            } else if detail_row_idx > 0 {
                let idx = (detail_row_idx - 1) as usize;
                detail_lines
                    .get(idx)
                    .map(|l| {
                        (
                            clip(&sanitize_display(l), detail_w.saturating_sub(1)),
                            Style::default().add_modifier(Modifier::DIM),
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

struct ListScreen {
    list: SelectList<CheckpointEntry>,
    phase: Phase,
    error_text: String,
    repo_filter: Option<String>,
    entries: Vec<CheckpointEntry>,
    pending_count: Option<usize>,
}

impl ListScreen {
    fn new() -> Self {
        ListScreen {
            list: SelectList::new("no checkpoints — c capture · w capture by repo · s save group"),
            phase: Phase::Loading,
            error_text: String::new(),
            repo_filter: None,
            entries: Vec::new(),
            pending_count: None,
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

/// Panel focus target for `tui-surfaces/v1` list surfaces (ADR-0038).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Primary,
    Context,
}

/// Geometry of the panels drawn in the last frame, for mouse
/// hit-testing (tui-surfaces/v1 §5). Inner rects exclude the 1-cell
/// border of each panel block; `list_top`/`list_chrome`/`list_rows`
/// map a clicked row back to a filtered-list position.
#[derive(Clone, Copy)]
struct PanelRects {
    /// Inner content rect of the `primary` list panel.
    primary_inner: Rect,
    /// Inner content rect of the `context` panel when visible
    /// (docked, or open as a narrow-width sheet).
    context_inner: Option<Rect>,
    /// Whether the context panel is currently docked (wide layout).
    context_docked: bool,
    /// `scroll_top` of the list at render time (filtered positions).
    list_top: usize,
    /// Rows reserved above the items (1 when the filter line shows).
    list_chrome: usize,
    /// Item rows actually rendered — clicks beyond this hit the
    /// position indicator or blank space and must not select.
    list_rows: usize,
}

/// Screens rendered as `primary` + `context` panels
/// (tui-surfaces/v1 §3). `Detail`/`Diff`/`Retention`/`Scroll` are
/// `expanded` views; `modal` is the `overlay`.
fn is_panel_screen(s: &Screen) -> bool {
    matches!(
        s,
        Screen::List(_) | Screen::GroupList(_) | Screen::GroupDetail(_)
    )
}

// --- tasks ------------------------------------------------------------------------

/// What a finished CLI task should do with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Route the payload to the screen that issued the load.
    ScreenLoad,
    /// Push a formatted plan detail view; then reload the screen beneath
    /// it (the mutation initiator) when `reload_initiator`.
    PushPlan { title: String, reload_initiator: bool },
    /// Push a mutation-result detail (formatMutationPayload + auto lines).
    PushMutationDetail { title: String, reload_initiator: bool },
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
    /// Repo path filter for the list (`list --repo`; empty = all).
    RepoFilter,
}

#[derive(Clone)]
enum SelectPurpose {
    /// Pick the "other side" for a diff (value is a rev: checkpoint id or HEAD).
    DiffSide {
        side_a: String,
        repo_root: Option<String>,
    },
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
    /// Panel focus for `tui-surfaces/v1` list surfaces.
    focus: Focus,
    /// Scroll offset of the docked `context` panel.
    context_scroll: usize,
    /// Whether the narrow-width context sheet is open.
    context_sheet: bool,
    /// Panel geometry of the last frame (mouse hit-testing).
    panels: Option<PanelRects>,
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
            focus: Focus::Primary,
            context_scroll: 0,
            context_sheet: false,
            panels: None,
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
        self.reset_panel_state();
    }

    fn pop(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
            self.reset_panel_state();
        }
    }

    /// Panel focus/scroll/sheet state is per-view: reset whenever the
    /// screen stack changes so a stale sheet cannot leak across views.
    fn reset_panel_state(&mut self) {
        self.focus = Focus::Primary;
        self.context_scroll = 0;
        self.context_sheet = false;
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
                    s.list.set_items(s.entries.iter().map(checkpoint_select_item).collect());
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
                    s.list.set_items(groups.iter().map(group_select_item).collect());
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::GroupDetailLoad => {
                if let Screen::GroupDetail(s) = self.top_mut() {
                    s.members = as_checkpoints(payload);
                    s.list.set_items(
                        s.members.iter().map(checkpoint_select_item).collect(),
                    );
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::RetentionRun => {
                if let Screen::Retention(s) = self.top_mut() {
                    let applied = matches!(done, TaskDone::RetentionApply);
                    s.payload = Some(payload.clone());
                    s.source_lines = format_gc_payload(payload, s.mode.command());
                    s.phase = if applied { Phase::Applied } else { Phase::Ready };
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
                let repo = s.repo_filter.clone();
                let mut args =
                    vec!["list".to_string(), "--limit".to_string(), LIST_LIMIT.to_string()];
                if let Some(r) = repo {
                    args.push("--repo".to_string());
                    args.push(r);
                }
                args.push("--no-drain".to_string());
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
            ConfirmAction::Run {
                args,
                label,
                done,
            } => {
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
            PromptKind::RepoFilter => {
                let value = draft.trim().to_string();
                if value.is_empty() {
                    self.set_status_left("repo filter cleared");
                    if let Screen::List(s) = self.top_mut() {
                        s.repo_filter = None;
                    }
                } else {
                    if let Screen::List(s) = self.top_mut() {
                        s.repo_filter = Some(value.clone());
                    }
                    self.set_status_left(&format!("repo filter: {value}"));
                }
                self.reload_root_list();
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
        let mut target_lines = vec![
            format!("pane: {pane_id} (pinned at launch — NOT the TUI pane)"),
        ];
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
            None => ("Repo path to capture".to_string(), String::new(), String::new()),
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
                "repos: live discovery — EVERY distinct repo reachable from session pane cwds".to_string()
            } else {
                format!("pane: {} (pinned at launch — its repo only)", pane_id.as_deref().unwrap_or(""))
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

    /// `f` — repo filter for the list (`list --repo`).
    fn filter_by_repo(&mut self) {
        let current = match self.top() {
            Screen::List(s) => s.repo_filter.clone().unwrap_or_default(),
            _ => String::new(),
        };
        self.open_prompt(
            PromptKind::RepoFilter,
            "Repo path filter (absolute path inside the repo; empty = all repos)",
            "",
            &current,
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
    fn pick_other_side_from_diff(
        &mut self,
        side_a: &str,
        side_b: &str,
        repo_root: Option<String>,
    ) {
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
        self.start_task(
            TaskKind::Op,
            "revalidate",
            args,
            TaskDone::Revalidate,
        );
    }

    /// `x` — delete the hidden ref + state entry.
    fn delete_flow(&mut self, entry: &CheckpointEntry) {
        if !self.gate("delete") {
            return;
        }
        let args = read_args(&["show", &entry.id]);
        self.pending_delete_id = Some(entry.id.clone());
        self.start_task(
            TaskKind::Op,
            "revalidate",
            args,
            TaskDone::Revalidate,
        );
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
            format!("mode: {} (all checkpoint repos known to state)", mode.command()),
            format!(
                "would delete: {} entr{}",
                would_delete.map(|n| n.to_string()).unwrap_or_else(|| "unknown".to_string()),
                "ies"
            ),
            format!(
                "repos evaluated: {}",
                repos.map(|n| n.to_string()).unwrap_or_else(|| "unknown".to_string())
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
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(1),
        ])
        .split(area);
        self.render_screen(frame, chunks[0]);
        // `· ctx` marks context-panel focus on list surfaces
        // (tui-surfaces/v1 §4).
        let ctx_tag = if is_panel_screen(self.top())
            && (self.focus == Focus::Context || self.context_sheet)
        {
            " · ctx"
        } else {
            ""
        };
        // Status line.
        let status = format!(
            "{}{}{}",
            if self.status_left.is_empty() {
                String::new()
            } else {
                format!("{}  ", self.status_left)
            },
            self.status_right,
            ctx_tag
        );
        frame.render_widget(
            Paragraph::new(clip(&status, chunks[1].width as usize))
                .style(Style::default().add_modifier(Modifier::DIM)),
            chunks[1],
        );
        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
    }

    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        // `primary` + `context` panels for loaded list surfaces
        // (tui-surfaces/v1 §3); expanded views and loading states keep
        // the full body.
        if is_panel_screen(self.top()) && self.top_panel_ready() {
            self.render_panels(frame, area);
            return;
        }
        self.panels = None;
        let width = area.width as usize;
        let height = area.height as usize;
        let target_label = format_target_label(&self.target);
        match self.top_mut() {
            Screen::List(s) => {
                if s.phase != Phase::Ready {
                    let lines = loading_error_lines(
                        s.phase,
                        "loading checkpoints…",
                        "failed to load checkpoints",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — close",
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let pending = match s.pending_count {
                    None => "pending auto-captures: unknown".to_string(),
                    Some(0) => "no pending auto-captures".to_string(),
                    Some(n) => format!("{n} pending auto-capture(s) — a drains explicitly"),
                };
                let header = [
                    s.repo_filter
                        .as_ref()
                        .map(|r| format!("repo: {r}"))
                        .unwrap_or_else(|| "all repos".to_string()),
                    pending,
                    target_label.clone(),
                ]
                .join(" · ");
                let body_h = height.saturating_sub(1).max(1);
                let body = s.list.render(width, body_h);
                let mut lines = vec![Line::from(Span::styled(
                    clip(&header, width),
                    Style::default().add_modifier(Modifier::DIM),
                ))];
                lines.extend(body);
                lines.truncate(height);
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                frame.render_widget(Paragraph::new(lines), area);
            }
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
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" expanded — {} ", sanitize_display(&title)));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                let width = inner.width as usize;
                let height = inner.height as usize;
                let header = s
                    .entry
                    .as_ref()
                    .map(checkpoint_header_lines)
                    .unwrap_or_default();
                let header_h = header.len() + 1; // + separator
                let body_h = height.saturating_sub(header_h + 1).max(1);
                let wrapped = wrap_all(&s.content, width.saturating_sub(2).max(1));
                let max_scroll = wrapped.len().saturating_sub(body_h);
                s.scroll = s.scroll.min(max_scroll);
                let view: Vec<String> = wrapped
                    .iter()
                    .skip(s.scroll)
                    .take(body_h)
                    .cloned()
                    .collect();
                let mut lines: Vec<Line> = Vec::new();
                for h in &header {
                    lines.push(Line::from(clip(h, width)));
                }
                lines.push(Line::from(Span::styled(
                    "─".repeat(width),
                    Style::default().add_modifier(Modifier::DIM),
                )));
                for v in &view {
                    lines.push(Line::from(clip(v, width)));
                }
                while lines.len() + 1 < height {
                    lines.push(Line::from(""));
                }
                let pos = if wrapped.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", s.scroll + 1, wrapped.len())
                };
                lines.push(Line::from(Span::styled(
                    clip(
                        &format!("{pos} · p plan · d diff HEAD · o diff side · r restore · x delete · g group"),
                        width,
                    ),
                    Style::default().add_modifier(Modifier::DIM),
                )));
                lines.truncate(height);
                frame.render_widget(Paragraph::new(lines), inner);
            }
            Screen::Diff(s) => {
                if s.phase == Phase::Loading {
                    frame.render_widget(
                        Paragraph::new(vec![Line::from(Span::styled(
                            "loading diff…",
                            Style::default().add_modifier(Modifier::DIM),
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
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                // `expanded` view: bordered full-body frame
                // (tui-surfaces/v1 §3).
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" expanded — {} ", sanitize_display(&s.title)));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                let lines = render_scroll_body(
                    &s.title,
                    &s.source_lines,
                    &mut s.scroll,
                    inner.width as usize,
                    inner.height as usize,
                    "esc back",
                );
                frame.render_widget(Paragraph::new(lines), inner);
            }
            Screen::GroupList(s) => {
                if s.phase != Phase::Ready {
                    let lines = loading_error_lines(
                        s.phase,
                        "loading groups…",
                        "failed to load groups",
                        &s.error_text,
                        width,
                        height,
                        "R — retry · esc — back",
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let body = s.list.render(width, height);
                frame.render_widget(Paragraph::new(body), area);
            }
            Screen::GroupDetail(s) => {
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
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let mut repos: Vec<String> =
                    s.members.iter().map(|m| m.repo_root.clone()).collect();
                repos.sort();
                repos.dedup();
                let header = format!(
                    "group {} — {} member(s) · {} repo(s) · r restore-group",
                    s.group_id,
                    s.members.len(),
                    repos.len()
                );
                let body_h = height.saturating_sub(1).max(1);
                let body = s.list.render(width, body_h);
                let mut lines = vec![Line::from(Span::styled(
                    clip(&header, width),
                    Style::default().add_modifier(Modifier::BOLD),
                ))];
                lines.extend(body);
                lines.truncate(height);
                while lines.len() < height {
                    lines.push(Line::from(""));
                }
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Retention(s) => {
                if s.phase == Phase::Loading {
                    frame.render_widget(
                        Paragraph::new(vec![Line::from(Span::styled(
                            format!("{} dry-run…", s.mode.command()),
                            Style::default().add_modifier(Modifier::DIM),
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
                    );
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                let footer = if s.phase == Phase::Applied {
                    "a apply again · r re-run dry-run · esc back"
                } else {
                    "a apply for real (confirm) · r re-run dry-run · esc back"
                };
                // `expanded` view: bordered full-body frame
                // (tui-surfaces/v1 §3).
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" expanded — {} ", sanitize_display(&s.title)));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                let lines = render_scroll_body(
                    &s.title,
                    &s.source_lines,
                    &mut s.scroll,
                    inner.width as usize,
                    inner.height as usize,
                    footer,
                );
                frame.render_widget(Paragraph::new(lines), inner);
            }
            Screen::Scroll(s) => {
                // `expanded` view: bordered full-body frame
                // (tui-surfaces/v1 §3).
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" expanded — {} ", sanitize_display(&s.title)));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                let lines = render_scroll_body(
                    &s.title,
                    &s.lines,
                    &mut s.scroll,
                    inner.width as usize,
                    inner.height as usize,
                    "esc back",
                );
                frame.render_widget(Paragraph::new(lines), inner);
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
                let w = (area.width as usize * 3 / 5).clamp(30, 72);
                let h = 7usize;
                let x = area.x + (area.width.saturating_sub(w as u16)) / 2;
                let y = area.y + (area.height.saturating_sub(h as u16)) / 2;
                let mut lines = vec![
                    Line::from(Span::styled(
                        format!(" {label}"),
                        Style::default().add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        format!("❯ {draft}▌"),
                        Style::default().fg(Color::Cyan),
                    )),
                    Line::from(Span::styled(
                        format!("  {placeholder}"),
                        Style::default().add_modifier(Modifier::DIM),
                    )),
                    Line::from(""),
                    Line::from(Span::styled(
                        "Enter — submit · Esc — cancel",
                        Style::default().add_modifier(Modifier::DIM),
                    )),
                ];
                lines.truncate(h);
                // Draw box manually.
                let mut all: Vec<Line> = vec![Line::from(Span::raw("┌".to_string() + &"─".repeat(w - 2) + "┐"))];
                for l in &lines {
                    all.push(Line::from(vec![
                        Span::raw("│".to_string()),
                        Span::raw(format!(" {:<width$} ", clip(&l.spans.iter().map(|s| s.content.clone()).collect::<String>(), w - 4), width = w - 4)),
                        Span::raw("│".to_string()),
                    ]));
                }
                all.push(Line::from(Span::raw("└".to_string() + &"─".repeat(w - 2) + "┘")));
                frame.render_widget(Paragraph::new(all), Rect::new(x, y, w as u16, (h + 2) as u16));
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
                // restore handled inside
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
        let w = (area.width as usize * 3 / 5).clamp(30, 80);
        let h = (area.height as usize * 3 / 5).clamp(8, 20);
        let x = area.x + (area.width.saturating_sub(w as u16)) / 2;
        let y = area.y + (area.height.saturating_sub(h as u16)) / 2;
        let body = sel.list.render(w, h.saturating_sub(2));
        let mut lines: Vec<Line> = vec![Line::from(Span::styled(
            format!(" {}", sel.title),
            Style::default().add_modifier(Modifier::BOLD),
        ))];
        lines.extend(body);
        lines.truncate(h);
        while lines.len() < h {
            lines.push(Line::from(""));
        }
        frame.render_widget(Paragraph::new(lines), Rect::new(x, y, w as u16, h as u16));
        self.modal = Some(Modal::Select(sel));
    }

    fn render_confirm_modal(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        c: ConfirmModal,
    ) {
        let w = (area.width as usize * 3 / 5).clamp(30, 76);
        let content_h = 3 + c.target_lines.len() + 2 + c.consequence.lines().count() + 2;
        let h = (content_h + 2).min(area.height as usize).max(6);
        let x = area.x + (area.width.saturating_sub(w as u16)) / 2;
        let y = area.y + (area.height.saturating_sub(h as u16)) / 2;
        let mut lines: Vec<Line> = Vec::new();
        lines.push(Line::from(Span::styled(
            format!(" {}", c.title),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(""));
        for t in &c.target_lines {
            lines.push(Line::from(Span::styled(
                format!("  {t}"),
                Style::default(),
            )));
        }
        lines.push(Line::from(""));
        for cl in c.consequence.lines() {
            lines.push(Line::from(Span::styled(
                format!("  {cl}"),
                Style::default().add_modifier(Modifier::DIM),
            )));
        }
        lines.push(Line::from(""));
        let (yes_style, no_style) = if c.focus_confirm {
            (
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                Style::default().add_modifier(Modifier::DIM),
            )
        } else {
            (
                Style::default().add_modifier(Modifier::DIM),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )
        };
        let danger_mark = if c.danger { " ⚠" } else { "" };
        lines.push(Line::from(vec![
            Span::styled(format!("[{}]", c.confirm_label), yes_style),
            Span::styled(danger_mark, Style::default().fg(Color::Red)),
            Span::raw("   "),
            Span::styled("[Esc] cancel", no_style),
        ]));
        lines.truncate(h.saturating_sub(1));
        while lines.len() < h.saturating_sub(1) {
            lines.push(Line::from(""));
        }
        // Simple box: title row + body.
        let mut all: Vec<Line> = vec![Line::from(Span::styled(
            format!("┌{}┐", "─".repeat(w.saturating_sub(2))),
            Style::default().add_modifier(Modifier::DIM),
        ))];
        for l in &lines {
            let text: String = l
                .spans
                .iter()
                .map(|s| s.content.clone())
                .collect();
            all.push(Line::from(vec![
                Span::styled("│", Style::default().add_modifier(Modifier::DIM)),
                Span::raw(format!(" {:<width$} ", clip(&text, w.saturating_sub(4)), width = w.saturating_sub(4))),
                Span::styled("│", Style::default().add_modifier(Modifier::DIM)),
            ]));
        }
        all.push(Line::from(Span::styled(
            format!("└{}┘", "─".repeat(w.saturating_sub(2))),
            Style::default().add_modifier(Modifier::DIM),
        )));
        frame.render_widget(
            Paragraph::new(all),
            Rect::new(x, y, w as u16, ((h + 2).min(area.height as usize)) as u16),
        );
        self.modal = Some(Modal::Confirm(Box::new(c)));
    }

    // --- panel focus / context card / mouse (tui-surfaces/v1) -------------------

    /// Whether the top screen is a list surface with loaded data —
    /// those render as `primary` + `context` panels.
    fn top_panel_ready(&self) -> bool {
        match self.top() {
            Screen::List(s) => s.phase == Phase::Ready,
            Screen::GroupList(s) => s.phase == Phase::Ready,
            Screen::GroupDetail(s) => s.phase == Phase::Ready,
            _ => false,
        }
    }

    /// `(scroll_top, filter_line_visible, filtered_len)` of the top
    /// panel screen's list — mouse hit-test geometry.
    fn top_list_state(&self) -> (usize, bool, usize) {
        match self.top() {
            Screen::List(s) => (
                s.list.scroll_top(),
                s.list.filter_line_visible(),
                s.list.filtered_len(),
            ),
            Screen::GroupList(s) => (
                s.list.scroll_top(),
                s.list.filter_line_visible(),
                s.list.filtered_len(),
            ),
            Screen::GroupDetail(s) => (
                s.list.scroll_top(),
                s.list.filter_line_visible(),
                s.list.filtered_len(),
            ),
            _ => (0, false, 0),
        }
    }

    /// Border title of the `primary` panel for the top screen.
    fn panel_title(&self) -> String {
        match self.top() {
            Screen::List(s) => format!(
                "checkpoints · {}",
                s.repo_filter.as_deref().unwrap_or("all repos")
            ),
            Screen::GroupList(_) => "groups".to_string(),
            Screen::GroupDetail(s) => format!("group {}", short_id(&s.group_id)),
            _ => "view".to_string(),
        }
    }

    /// `primary` + `context` panels for a loaded list surface
    /// (tui-surfaces/v1 §3/§6): docked when wide, an on-demand sheet
    /// when narrow. Records panel geometry for mouse hit-testing.
    fn render_panels(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let card = self.context_card();
        let title = self.panel_title();
        let layout = shell::context_layout(area, CONTEXT_BREAKPOINT_COLS, CONTEXT_COLS);
        let mut panels = PanelRects {
            primary_inner: area,
            context_inner: None,
            context_docked: false,
            list_top: 0,
            list_chrome: 0,
            list_rows: 0,
        };
        match layout {
            shell::PanelLayout::Docked { primary, context } => {
                panels.context_docked = true;
                panels.primary_inner = self.render_primary(
                    frame,
                    primary,
                    self.focus == Focus::Primary,
                    &title,
                    &mut panels,
                );
                let (t, lines) = card.unwrap_or_else(|| ("context".to_string(), Vec::new()));
                panels.context_inner = Some(render_context_panel(
                    frame,
                    context,
                    self.focus == Focus::Context,
                    t,
                    lines,
                    &mut self.context_scroll,
                ));
            }
            shell::PanelLayout::Narrow { primary } => {
                let primary_focused = self.focus == Focus::Primary && !self.context_sheet;
                panels.primary_inner =
                    self.render_primary(frame, primary, primary_focused, &title, &mut panels);
                if self.context_sheet {
                    match shell::sheet_rect(area, CONTEXT_COLS) {
                        Some(sheet) => {
                            frame.render_widget(Clear, sheet);
                            let (t, lines) =
                                card.unwrap_or_else(|| ("context".to_string(), Vec::new()));
                            panels.context_inner = Some(render_context_panel(
                                frame,
                                sheet,
                                true,
                                t,
                                lines,
                                &mut self.context_scroll,
                            ));
                        }
                        None => {
                            // Too small for a sheet — close it honestly.
                            self.context_sheet = false;
                            self.focus = Focus::Primary;
                        }
                    }
                }
            }
        }
        // Reset focus state that outlived its panel.
        if self.focus == Focus::Context && panels.context_inner.is_none() {
            self.focus = Focus::Primary;
            self.context_sheet = false;
        }
        self.panels = Some(panels);
    }

    /// `primary` panel: bordered block whose border style marks focus.
    /// Renders the top screen's `SelectList` without its built-in
    /// detail column (the `context` panel carries it). Records
    /// hit-test geometry into `panels`; returns the inner rect.
    fn render_primary(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        focused: bool,
        title: &str,
        panels: &mut PanelRects,
    ) -> Rect {
        let border_style = if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        let count = self.filtered_len_top();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(format!(" {} — {} ", title, count));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let lines = match self.top_mut() {
            Screen::List(s) => s
                .list
                .render_list_only(inner.width as usize, inner.height as usize),
            Screen::GroupList(s) => s
                .list
                .render_list_only(inner.width as usize, inner.height as usize),
            Screen::GroupDetail(s) => s
                .list
                .render_list_only(inner.width as usize, inner.height as usize),
            _ => Vec::new(),
        };
        frame.render_widget(Paragraph::new(lines), inner);

        // Hit-test geometry: item rows start after the filter line and
        // number `min(visible, remaining)` — mirror SelectList::render.
        let (top, filter_visible, len) = self.top_list_state();
        panels.list_top = top;
        panels.list_chrome = usize::from(filter_visible);
        let chrome_impl = usize::from(filter_visible) + usize::from(len > 0);
        let visible = (inner.height as usize)
            .saturating_sub(chrome_impl + 1)
            .max(1);
        panels.list_rows = visible.min(len.saturating_sub(top));
        panels.primary_inner = inner;
        inner
    }

    /// `context` panel card for the top list screen's selection:
    /// `(panel title, body lines)`. `None` for expanded views — they
    /// have no context panel.
    fn context_card(&self) -> Option<(String, Vec<String>)> {
        match self.top() {
            Screen::List(s) => {
                if s.phase != Phase::Ready {
                    return None;
                }
                let mut header = vec![
                    s.repo_filter
                        .as_ref()
                        .map(|r| format!("repo: {r}"))
                        .unwrap_or_else(|| "all repos".to_string()),
                    match s.pending_count {
                        None => "pending auto-captures: unknown".to_string(),
                        Some(0) => "no pending auto-captures".to_string(),
                        Some(n) => {
                            format!("{n} pending auto-capture(s) — a drains explicitly")
                        }
                    },
                    format_target_label(&self.target),
                ];
                match s.list.selected() {
                    Some(item) => {
                        let mut lines = header;
                        lines.push(String::new());
                        lines.extend(item.detail.lines().map(str::to_string));
                        lines.push(String::new());
                        lines.push(
                            "enter — open · p plan · d diff · o side · r restore · x delete · g group"
                                .to_string(),
                        );
                        Some((ellipsize(&sanitize_display(&item.label), 30), lines))
                    }
                    None => {
                        header.push(String::new());
                        header.push(
                            "no checkpoints — c capture · w by repo · s save group".to_string(),
                        );
                        Some(("checkpoints".to_string(), header))
                    }
                }
            }
            Screen::GroupList(s) => {
                if s.phase != Phase::Ready {
                    return None;
                }
                match s.list.selected() {
                    Some(item) => {
                        let g = &item.value;
                        let mut lines = vec![
                            format!("group: {}", g.group_id),
                            format!("latest: {}", g.latest),
                            format!("repos: {}", g.repos.len()),
                        ];
                        for r in &g.repos {
                            lines.push(format!("  {}", repo_basename(r)));
                        }
                        lines.push(format!("members: {}", g.members.len()));
                        lines.push(String::new());
                        lines.push("enter — open group · r — refresh".to_string());
                        Some((format!("group {}", short_id(&g.group_id)), lines))
                    }
                    None => Some((
                        "groups".to_string(),
                        vec!["no groups — save one from the list (s)".to_string()],
                    )),
                }
            }
            Screen::GroupDetail(s) => {
                if s.phase != Phase::Ready {
                    return None;
                }
                let mut lines = vec![
                    format!("group: {}", s.group_id),
                    format!("members: {}", s.members.len()),
                ];
                let mut repos: Vec<String> =
                    s.members.iter().map(|m| m.repo_root.clone()).collect();
                repos.sort();
                repos.dedup();
                for r in &repos {
                    lines.push(format!("repo: {}", repo_basename(r)));
                }
                lines.push(String::new());
                if let Some(item) = s.list.selected() {
                    lines.extend(item.detail.lines().map(str::to_string));
                    lines.push(String::new());
                    lines.push("enter — open checkpoint · r — restore group".to_string());
                } else {
                    lines.push("no members — group may have been deleted".to_string());
                }
                Some((format!("group {}", short_id(&s.group_id)), lines))
            }
            _ => None,
        }
    }

    /// Whether the top panel screen's `/` filter is being edited —
    /// while it is, every key belongs to the list, never to panel focus.
    fn top_filtering(&self) -> bool {
        match self.top() {
            Screen::List(s) => s.list.filtering(),
            Screen::GroupList(s) => s.list.filtering(),
            Screen::GroupDetail(s) => s.list.filtering(),
            _ => false,
        }
    }

    /// Tab/BackTab: cycle primary ↔ context focus; on narrow layouts
    /// Tab toggles the context sheet instead (§4/§6). Returns true
    /// when the key was consumed by panel navigation.
    fn panel_key(&mut self, ev: &KeyEvent) -> bool {
        if !is_panel_screen(self.top()) || self.top_filtering() {
            return false;
        }
        match ev.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_focus();
                return true;
            }
            KeyCode::Esc => {
                // Esc step-back: close the narrow sheet first, then
                // unfocus the context panel; only then does the key
                // reach the screen's own back/quit handling (§4).
                if self.context_sheet {
                    self.context_sheet = false;
                    self.focus = Focus::Primary;
                    return true;
                }
                if self.focus == Focus::Context {
                    self.focus = Focus::Primary;
                    return true;
                }
                return false;
            }
            _ => {}
        }
        if self.focus == Focus::Context {
            let delta = match ev.code {
                KeyCode::Up | KeyCode::Char('k') => Some(-1isize),
                KeyCode::Down | KeyCode::Char('j') => Some(1),
                KeyCode::PageUp => Some(-10),
                KeyCode::PageDown => Some(10),
                KeyCode::Home => {
                    self.context_scroll = 0;
                    return true;
                }
                KeyCode::End => {
                    self.context_scroll = usize::MAX;
                    return true;
                }
                _ => None,
            };
            if let Some(d) = delta {
                let plain = !ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                let is_char = matches!(ev.code, KeyCode::Char('j') | KeyCode::Char('k'));
                if !is_char || plain {
                    self.scroll_context(d);
                    return true;
                }
            }
        }
        false
    }

    fn toggle_focus(&mut self) {
        if self.panels.map(|p| !p.context_docked).unwrap_or(true) {
            self.context_sheet = !self.context_sheet;
            self.focus = if self.context_sheet {
                Focus::Context
            } else {
                Focus::Primary
            };
            return;
        }
        self.focus = match self.focus {
            Focus::Primary => Focus::Context,
            Focus::Context => Focus::Primary,
        };
    }

    fn scroll_context(&mut self, delta: isize) {
        if delta < 0 {
            self.context_scroll = self.context_scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.context_scroll += delta as usize;
        }
    }

    /// Mouse handling (tui-surfaces/v1 §5): click selects a list row
    /// or focuses the context panel; wheel scrolls the focused panel
    /// (or the expanded view). The modal overlay ignores the pointer —
    /// every operation has a keyboard equivalent.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.modal.is_some() {
            return;
        }
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match self.top_mut() {
                    Screen::Detail(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                        return;
                    }
                    Screen::Diff(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                        return;
                    }
                    Screen::Retention(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                        return;
                    }
                    Screen::Scroll(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                        return;
                    }
                    _ => {}
                }
                if is_panel_screen(self.top()) {
                    if self.focus == Focus::Context {
                        self.scroll_context(delta);
                    } else {
                        self.nudge_top_list(delta);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !is_panel_screen(self.top()) {
                    return;
                }
                let Some(p) = self.panels else { return };
                let inside = |r: Rect| {
                    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
                };
                if inside(p.primary_inner) {
                    let pos = (row - p.primary_inner.y) as usize;
                    if pos >= p.list_chrome && pos - p.list_chrome < p.list_rows {
                        let filtered_pos = p.list_top + (pos - p.list_chrome);
                        self.set_cursor_filtered(filtered_pos);
                        self.focus = Focus::Primary;
                    }
                } else if p.context_inner.map(inside).unwrap_or(false) {
                    self.focus = Focus::Context;
                    if !p.context_docked {
                        self.context_sheet = true;
                    }
                }
            }
            _ => {}
        }
    }

    /// Filtered item count of the top panel screen's list.
    fn filtered_len_top(&self) -> usize {
        match self.top() {
            Screen::List(s) => s.list.filtered_len(),
            Screen::GroupList(s) => s.list.filtered_len(),
            Screen::GroupDetail(s) => s.list.filtered_len(),
            _ => 0,
        }
    }

    /// Wheel-style cursor move on the top panel screen's list.
    fn nudge_top_list(&mut self, delta: isize) {
        match self.top_mut() {
            Screen::List(s) => s.list.nudge_clamped(delta),
            Screen::GroupList(s) => s.list.nudge_clamped(delta),
            Screen::GroupDetail(s) => s.list.nudge_clamped(delta),
            _ => {}
        }
    }

    /// Move the top panel screen's list cursor to a filtered position.
    fn set_cursor_filtered(&mut self, pos: usize) {
        match self.top_mut() {
            Screen::List(s) => s.list.set_cursor_filtered(pos),
            Screen::GroupList(s) => s.list.set_cursor_filtered(pos),
            Screen::GroupDetail(s) => s.list.set_cursor_filtered(pos),
            _ => {}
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
        if self.panel_key(ev) {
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
            KeyAct::FilterRepo => self.filter_by_repo(),
            KeyAct::PushGroupList => {
                self.push(Screen::GroupList(GroupListScreen {
                    list: SelectList::new(
                        "no checkpoint groups — groups come from `save`",
                    ),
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
            KeyAct::PushRetention(mode) => {
                self.push(Screen::Retention(RetentionScreen::new(mode)));
                // TS parity: the view dry-runs on open (`r` only
                // re-runs); without this the screen sat at
                // "… dry-run…" until a keypress.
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
            KeyAct::DiffView {
                a,
                b,
                repo_root,
            } => self.diff_view(&a, &b, repo_root.as_deref()),
            KeyAct::PickOtherSide { side_a, repo_root } => {
                self.pick_other_side(&side_a, repo_root)
            }
            KeyAct::PickDiffSide {
                side_a,
                side_b,
                repo_root,
            } => self.pick_other_side_from_diff(&side_a, &side_b, repo_root),
            KeyAct::Restore(entry) => self.restore_flow(&entry),
            KeyAct::Delete(entry) => self.delete_flow(&entry),
            KeyAct::RestoreGroup { group_id, members } => {
                self.restore_group(&group_id, &members)
            }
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
        }
    }
}

/// `context` panel chrome shared by every list surface
/// (tui-surfaces/v1 §3): bordered block whose border style marks
/// focus, wrapped body lines, and a scroll-position hint when the
/// card overflows. Returns the inner content rect for hit-testing.
fn render_context_panel(
    frame: &mut ratatui::Frame,
    area: Rect,
    focused: bool,
    title: String,
    lines: Vec<String>,
    scroll: &mut usize,
) -> Rect {
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(format!(" context — {} ", title));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let wrapped: Vec<Line> = lines
        .iter()
        .flat_map(|l| {
            wrap_text(&sanitize_display(l), inner.width as usize)
                .into_iter()
                .map(Line::from)
                .collect::<Vec<_>>()
        })
        .collect();
    let visible = (inner.height as usize).saturating_sub(1).max(1);
    let max_scroll = wrapped.len().saturating_sub(visible);
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }
    let body_area = if max_scroll > 0 && inner.height > 1 {
        Rect {
            height: inner.height - 1,
            ..inner
        }
    } else {
        inner
    };
    frame.render_widget(
        Paragraph::new(wrapped).scroll((*scroll as u16, 0)),
        body_area,
    );
    if max_scroll > 0 {
        let hint = format!(" {}/{} ", *scroll + 1, max_scroll + 1);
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
    SaveGroup,
    DrainPending,
    FilterRepo,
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

fn list_key_action(s: &mut ListScreen, ev: &KeyEvent) -> KeyAct {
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
        'w' => KeyAct::CreateRepo,
        's' => KeyAct::SaveGroup,
        'g' => KeyAct::PushGroupList,
        'G' => KeyAct::PushRetention(RetentionMode::Gc),
        'p' => KeyAct::PushRetention(RetentionMode::Prune),
        'a' => KeyAct::DrainPending,
        'f' => KeyAct::FilterRepo,
        'r' | 'R' => {
            let repo = s.repo_filter.clone();
            let mut args = vec![
                "list".to_string(),
                "--limit".to_string(),
                LIST_LIMIT.to_string(),
            ];
            if let Some(r) = repo {
                args.push("--repo".to_string());
                args.push(r);
            }
            args.push("--no-drain".to_string());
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

fn loading_error_lines(
    phase: Phase,
    loading: &str,
    error_title: &str,
    error_text: &str,
    width: usize,
    height: usize,
    hint: &str,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line> = Vec::new();
    if phase == Phase::Loading {
        lines.push(Line::from(Span::styled(
            loading.to_string(),
            Style::default().add_modifier(Modifier::DIM),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            error_title.to_string(),
            Style::default()
                .fg(Color::Red)
                .add_modifier(Modifier::BOLD),
        )));
        for l in error_text.lines() {
            lines.push(Line::from(Span::styled(
                clip(l, width),
                Style::default().fg(Color::Red),
            )));
        }
        lines.push(Line::from(Span::styled(
            hint.to_string(),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    while lines.len() < height {
        lines.push(Line::from(""));
    }
    lines.truncate(height);
    lines
}

/// Shared scrollable-body renderer (ScrollableTextView port): title,
/// dim rule, wrapped source lines, position footer.
fn render_scroll_body(
    title: &str,
    source_lines: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    footer_hint: &str,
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
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    for v in &view {
        lines.push(Line::from(clip(v, width)));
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
        Style::default().add_modifier(Modifier::DIM),
    )));
    lines.truncate(height);
    lines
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

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(
        io::stdout(),
    )) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("checkpoints tui: {e}");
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
