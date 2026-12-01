//! GitHub forge TUI (`git tui forge [main|open] [--cwd DIR]`).
//!
//! Rust port of `plugins/git/src/tui-forge.ts` +
//! `tui-forge-support.ts` + `tui-forge-views.ts`
//! (contract herdr-plugins.tui/v1, issues #239/#292).
//!
//! Design rules honored (same as the TS surface):
//! - the TUI calls the plugin's domain core in-process through the same
//!   `cli::parse_args` + `cli::dispatch` path the CLI binary uses, so
//!   CLI/MCP/GUI behavior cannot drift (#312 — the earlier subprocess
//!   self-respawn was removed); pane-scoped commands always carry the
//!   explicit positional pane id, so ambient `HERDR_PANE_ID` /
//!   `HERDR_PLUGIN_CONTEXT_JSON` can never leak (tui-v1 §3);
//! - target identity is pinned at launch (origin pane/cwd + repo); the
//!   pinned ORIGIN pane id is passed explicitly to every CLI call —
//!   never `HERDR_PANE_ID` (the UI pane's own id);
//! - non-TTY stdin degrades to a plain-text PR/issue list — never a
//!   fake UI;
//! - mutation gating via `capability`/`mutation_commands` fails closed;
//! - PR mutations re-read `pr reviews` (head.sha) + `pr view`
//!   (updatedAt) immediately before writing and pass the fresh sha as
//!   `--expect-head`; issue mutations re-read `issue view` and compare
//!   `updated_at`; drift asks before applying;
//! - every mutation is confirm-gated with exact target + consequence;
//! - `gh_missing`/`stale_head`/`merge_blocked`/`release_boundary`
//!   surface their real `kind: message`, never fabricated success.
//!
//! Async model: the TS surface uses `ui.prompt/confirm/select` modal
//! dialogs inside async flows. Here each mutation is a `Flow` state
//! machine; compute functions run under a scoped `&mut Flow` borrow and
//! return `FlowAction`s which the app then applies (push modal / spawn
//! CLI task / set status) — keeping borrows simple and the event loop
//! single-threaded.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Terminal;
use serde_json::{json, Map, Value};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use hoxay_herdr_client::socket;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;

mod app;
pub use app::run_forge_tui;

// ===========================================================================
// Constants + small value helpers (port of tui-forge-support.ts accessors)
// ===========================================================================

const PLUGIN_ID: &str = "rebuildup.git";
const PLUGIN_VERSION: &str = "0.7.0";
const CLI_TIMEOUT_MS: u64 = 60_000;
const OP_TIMEOUT_MS: u64 = 90_000;
const JOB_LOG_TIMEOUT_MS: u64 = 120_000;
const CAPABILITY_TIMEOUT_MS: u64 = 30_000;

fn as_records(v: Option<&Value>) -> Vec<&Map<String, Value>> {
    v.and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_object()).collect())
        .unwrap_or_default()
}

fn jstr(v: Option<&Value>) -> Option<String> {
    v.and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// `fmt()` — "unknown" for null/empty, "yes"/"no" for bools.
fn fmt(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "unknown".to_string(),
        Some(Value::String(s)) if s.is_empty() => "unknown".to_string(),
        Some(Value::Bool(b)) => {
            if *b {
                "yes".to_string()
            } else {
                "no".to_string()
            }
        }
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(|x| x.as_f64()).filter(|n| n.is_finite())
}

fn bool_at(v: &Value, key: &str) -> bool {
    v.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}

fn bool_map(m: &Map<String, Value>, key: &str) -> bool {
    m.get(key).and_then(|x| x.as_bool()).unwrap_or(false)
}

fn author_of(raw: Option<&Value>) -> String {
    match raw {
        Some(Value::String(s)) => s.clone(),
        Some(v) => fmt(v.get("login").or_else(|| v.get("name"))),
        None => "unknown".to_string(),
    }
}

fn short_sha12(sha: Option<&str>) -> String {
    match sha {
        Some(s) if !s.is_empty() => s.chars().take(12).collect(),
        _ => "unknown".to_string(),
    }
}

fn label_names(raw: Option<&Value>) -> Vec<String> {
    match raw {
        Some(Value::Array(items)) => items
            .iter()
            .map(|l| match l {
                Value::String(s) => s.clone(),
                other => jstr(other.get("name")).unwrap_or_else(|| fmt(Some(other))),
            })
            .filter(|s| !s.is_empty() && s != "unknown")
            .collect(),
        _ => Vec::new(),
    }
}

fn str_list(raw: Option<&Value>) -> Vec<String> {
    raw.and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .map(|x| match x {
                    Value::String(s) => s.clone(),
                    other => fmt(Some(other)),
                })
                .filter(|s| !s.is_empty() && s != "unknown")
                .collect()
        })
        .unwrap_or_default()
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

// ===========================================================================
// Payload formatting (port of tui-forge-support.ts formatters)
// ===========================================================================

/// `head.sha` echoed by every PR read surface that fetches refs.
fn head_sha_of(payload: &Value) -> Option<String> {
    jstr(payload.get("head").and_then(|h| h.get("sha")))
}

/// Select-list row for one PR from `pr list` → (label, detail).
fn pr_select_item(pr: &Value) -> (String, String) {
    let number = fmt(pr.get("number"));
    let title = fmt(pr.get("title"));
    let state = fmt(pr.get("state")).to_lowercase();
    let draft = bool_at(pr, "isDraft") || bool_at(pr, "is_draft");
    let mut labels: Vec<String> = Vec::new();
    if state != "unknown" {
        labels.push(state.clone());
    }
    if draft {
        labels.push("draft".to_string());
    }
    let suffix = if labels.is_empty() {
        String::new()
    } else {
        format!(" ({})", labels.join(","))
    };
    let detail = [
        format!("number: {number}"),
        format!("title: {title}"),
        format!("state: {}{}", state, if draft { " (draft)" } else { "" }),
        format!("author: {}", author_of(pr.get("author"))),
        format!(
            "head: {} → base: {}",
            fmt(pr.get("headRefName").or_else(|| pr.get("head_ref_name"))),
            fmt(pr.get("baseRefName").or_else(|| pr.get("base_ref_name")))
        ),
        format!(
            "updated: {}",
            fmt(pr.get("updatedAt").or_else(|| pr.get("updated_at")))
        ),
        format!("url: {}", fmt(pr.get("url"))),
    ]
    .join("\n");
    (format!("#{number} {title}{suffix}"), detail)
}

/// Select-list row for one issue from `issue list` → (label, detail).
fn issue_select_item(issue: &Value) -> (String, String) {
    let number = fmt(issue.get("number"));
    let title = fmt(issue.get("title"));
    let state = fmt(issue.get("state")).to_lowercase();
    let mut labels = label_names(issue.get("labels"));
    labels.truncate(4);
    let label_suffix = if labels.is_empty() {
        String::new()
    } else {
        format!(" [{}]", labels.join(", "))
    };
    let state_reason = jstr(
        issue
            .get("state_reason")
            .or_else(|| issue.get("stateReason")),
    );
    let assignees = str_list(issue.get("assignees"));
    let assignee_text = if issue.get("assignees").and_then(|v| v.as_array()).is_some() {
        if assignees.is_empty() {
            "none".to_string()
        } else {
            assignees.join(", ")
        }
    } else {
        "unknown".to_string()
    };
    let detail = [
        format!("number: {number}"),
        format!("title: {title}"),
        format!(
            "state: {}{}",
            state,
            state_reason.map(|r| format!(" ({r})")).unwrap_or_default()
        ),
        format!("author: {}", author_of(issue.get("author"))),
        format!(
            "labels: {}",
            if labels.is_empty() {
                "none".to_string()
            } else {
                labels.join(", ")
            }
        ),
        format!("assignees: {assignee_text}"),
        format!(
            "updated: {}",
            fmt(issue.get("updatedAt").or_else(|| issue.get("updated_at")))
        ),
        format!("url: {}", fmt(issue.get("url"))),
    ]
    .join("\n");
    (format!("#{number} {title} ({state}){label_suffix}"), detail)
}

fn pr_ref(pr: &Value, camel: &str, snake: &str) -> String {
    jstr(pr.get(camel))
        .or_else(|| jstr(pr.get(snake)))
        .unwrap_or_else(|| "unknown".to_string())
}

/// Header + body lines for the PR detail view (`pr view` payload).
fn format_pr_view(pr: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "#{} {}",
        fmt(pr.get("number")),
        fmt(pr.get("title"))
    ));
    let draft = bool_at(pr, "isDraft") || bool_at(pr, "is_draft");
    lines.push(
        [
            format!(
                "state: {}{}",
                fmt(pr.get("state")).to_lowercase(),
                if draft { " (draft)" } else { "" }
            ),
            format!("author: {}", author_of(pr.get("author"))),
            format!(
                "head: {} → base: {}",
                pr_ref(pr, "headRefName", "head_ref_name"),
                pr_ref(pr, "baseRefName", "base_ref_name")
            ),
            format!("mergeable: {}", fmt(pr.get("mergeable")).to_lowercase()),
            format!(
                "mergeState: {}",
                fmt(pr
                    .get("mergeStateStatus")
                    .or_else(|| pr.get("merge_state_status")))
            ),
            format!(
                "reviewDecision: {}",
                fmt(pr
                    .get("reviewDecision")
                    .or_else(|| pr.get("review_decision")))
            ),
            format!(
                "diff: +{}/-{} in {} files",
                fmt(pr.get("additions")),
                fmt(pr.get("deletions")),
                fmt(pr.get("changedFiles").or_else(|| pr.get("changed_files")))
            ),
            format!(
                "created: {} · updated: {}",
                pr_ref(pr, "createdAt", "created_at"),
                pr_ref(pr, "updatedAt", "updated_at")
            ),
            format!("url: {}", fmt(pr.get("url"))),
        ]
        .join("\n"),
    );
    if let Some(checks) = pr
        .get("statusCheckRollup")
        .or_else(|| pr.get("status_check_rollup"))
    {
        if checks.is_array() {
            let list = as_records(Some(checks));
            let failing = list
                .iter()
                .filter(|c| {
                    let bucket = fmt(c
                        .get("bucket")
                        .or_else(|| c.get("conclusion"))
                        .or_else(|| c.get("state")))
                    .to_lowercase();
                    ["fail", "failure", "error", "cancel"]
                        .iter()
                        .any(|k| bucket.contains(k))
                })
                .count();
            lines.push(format!(
                "checks: {} reported{}{}",
                list.len(),
                if failing > 0 {
                    format!(", {failing} failing")
                } else {
                    String::new()
                },
                if bool_at(pr, "checks_truncated") {
                    " (truncated)"
                } else {
                    ""
                }
            ));
        }
    }
    let body = jstr(pr.get("body")).unwrap_or_default();
    if !body.is_empty() {
        lines.push("--- body ---".to_string());
        lines.extend(body.split('\n').map(|s| s.to_string()));
        if bool_at(pr, "body_truncated") {
            lines.push("… (body truncated by contract)".to_string());
        }
    } else {
        lines.push("(no body)".to_string());
    }
    lines
}

/// Format `pr reviews` payload (reviews + review requests).
fn format_pr_reviews_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("pr #{} — reviews", fmt(payload.get("number"))));
    if let Some(head) = payload.get("head") {
        lines.push(format!(
            "head: {} @ {}",
            fmt(head.get("ref")),
            short_sha12(jstr(head.get("sha")).as_deref())
        ));
    }
    if let Some(rr) = payload.get("review_requests") {
        let users = str_list(rr.get("users")).join(", ");
        let teams = str_list(rr.get("teams")).join(", ");
        let mut parts: Vec<String> = Vec::new();
        if !users.is_empty() {
            parts.push(format!("users: {users}"));
        }
        if !teams.is_empty() {
            parts.push(format!("teams: {teams}"));
        }
        lines.push(format!(
            "review requests: {}",
            if parts.is_empty() {
                "none".to_string()
            } else {
                parts.join(" · ")
            }
        ));
    }
    let reviews = as_records(payload.get("reviews"));
    if reviews.is_empty() {
        lines.push("(no submitted reviews)".to_string());
    }
    for r in &reviews {
        lines.push(format!(
            "{} — {} @ {}",
            fmt(r.get("author")),
            fmt(r.get("state")).to_lowercase(),
            fmt(r.get("submitted_at").or_else(|| r.get("submittedAt")))
        ));
        let body = jstr(r.get("body")).unwrap_or_default();
        if !body.is_empty() {
            for l in body.split('\n') {
                lines.push(format!("  {l}"));
            }
            if bool_map(r, "body_truncated") {
                lines.push("  … (truncated)".to_string());
            }
        }
    }
    if bool_at(payload, "reviews_truncated") {
        lines.push("… (reviews truncated — see CLI for full list)".to_string());
    }
    lines
}

/// Format `pr checks` payload.
fn format_pr_checks_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("pr #{} — checks", fmt(payload.get("number"))));
    if let Some(head) = payload.get("head") {
        lines.push(format!(
            "head: {} @ {}",
            fmt(head.get("ref")),
            short_sha12(jstr(head.get("sha")).as_deref())
        ));
    }
    let checks = as_records(payload.get("checks"));
    if checks.is_empty() {
        lines.push("(no checks reported)".to_string());
        return lines;
    }
    for c in &checks {
        let state = [
            fmt(c.get("bucket")),
            fmt(c.get("state")),
            fmt(c.get("conclusion")),
        ]
        .into_iter()
        .filter(|s| s != "unknown" && !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
        lines.push(format!(
            "{} — {}",
            fmt(c.get("name")),
            if state.is_empty() {
                "unknown".to_string()
            } else {
                state
            }
        ));
        let mut detail: Vec<String> = Vec::new();
        if let Some(w) = jstr(c.get("workflow")) {
            detail.push(format!("workflow {w}"));
        }
        if let Some(e) = jstr(c.get("event")) {
            detail.push(format!("event {e}"));
        }
        if !detail.is_empty() {
            lines.push(format!("  {}", detail.join(" · ")));
        }
        if let Some(d) = jstr(c.get("description")) {
            lines.push(format!("  {d}"));
        }
        if let Some(l) = jstr(c.get("link")) {
            lines.push(format!("  {l}"));
        }
    }
    if bool_at(payload, "checks_truncated") {
        lines.push("… (checks truncated)".to_string());
    }
    lines
}

/// Format `pr logs` mode=job payload (bounded log tail).
fn format_pr_job_log_payload(payload: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "job #{} log — {}/{} lines{}",
        fmt(payload.get("job_id")),
        fmt(payload.get("lines_returned")),
        fmt(payload.get("total_lines")),
        if bool_at(payload, "truncated") {
            " (truncated)"
        } else {
            ""
        }
    ));
    let log = jstr(payload.get("log")).unwrap_or_default();
    if log.is_empty() {
        lines.push("(empty log)".to_string());
        return lines;
    }
    lines.push("---".to_string());
    lines.extend(log.split('\n').map(|s| s.to_string()));
    lines
}

/// Header + body lines for the issue detail view (`issue view` payload).
fn format_issue_view(issue: &Value) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "#{} {}",
        fmt(issue.get("number")),
        fmt(issue.get("title"))
    ));
    let state = fmt(issue.get("state")).to_lowercase();
    let state_reason = jstr(
        issue
            .get("state_reason")
            .or_else(|| issue.get("stateReason")),
    );
    let labels = label_names(issue.get("labels"));
    let assignees = str_list(issue.get("assignees"));
    lines.push(
        [
            format!(
                "state: {}{}",
                state,
                state_reason.map(|r| format!(" ({r})")).unwrap_or_default()
            ),
            format!("author: {}", author_of(issue.get("author"))),
            format!(
                "labels: {}",
                if labels.is_empty() {
                    "none".to_string()
                } else {
                    labels.join(", ")
                }
            ),
            format!(
                "assignees: {}",
                if assignees.is_empty() {
                    "none".to_string()
                } else {
                    assignees.join(", ")
                }
            ),
            format!("milestone: {}", fmt(issue.get("milestone"))),
            format!(
                "created: {} · updated: {}",
                fmt(issue.get("created_at").or_else(|| issue.get("createdAt"))),
                fmt(issue.get("updated_at").or_else(|| issue.get("updatedAt")))
            ),
            format!("url: {}", fmt(issue.get("url"))),
        ]
        .join("\n"),
    );
    let body = jstr(issue.get("body")).unwrap_or_default();
    if !body.is_empty() {
        lines.push("--- body ---".to_string());
        lines.extend(body.split('\n').map(|s| s.to_string()));
        if bool_at(issue, "body_truncated") {
            lines.push("… (body truncated by contract)".to_string());
        }
    } else {
        lines.push("(no body)".to_string());
    }
    let comments = as_records(issue.get("comments"));
    lines.push(String::new());
    lines.push(format!(
        "comments ({}{}):",
        comments.len(),
        if bool_at(issue, "comments_truncated") {
            "+"
        } else {
            ""
        }
    ));
    if comments.is_empty() {
        lines.push("  (none)".to_string());
    }
    for c in &comments {
        lines.push(format!(
            "  #{} {} @ {}",
            fmt(c.get("id")),
            fmt(c.get("author")),
            fmt(c.get("created_at"))
        ));
        let text = jstr(c.get("body")).unwrap_or_default();
        for l in text.split('\n') {
            lines.push(format!("    {l}"));
        }
        if bool_map(c, "body_truncated") {
            lines.push("    … (truncated)".to_string());
        }
    }
    if bool_at(issue, "comments_truncated") {
        lines.push("  … (truncated — see CLI for full list)".to_string());
    }
    lines
}

// ===========================================================================
// Mutation gating + repo override (support port)
// ===========================================================================

/// Fail-closed gate against the `capability` document.
fn mutation_allowed(capability: Option<&Value>, command: &str) -> (bool, Option<String>) {
    let Some(cap) = capability else {
        return (
            false,
            Some("capability document unavailable — mutations disabled (fail closed)".to_string()),
        );
    };
    if cap
        .get("read_only")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return (false, Some("plugin reports read_only".to_string()));
    }
    let commands: Vec<String> = cap
        .get("mutation_commands")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    if !commands.iter().any(|c| c == command) {
        return (
            false,
            Some(format!("\"{command}\" is not in mutation_commands")),
        );
    }
    (true, None)
}

/// `owner/name` override grammar — same rule the CLI enforces.
fn valid_repo_override(value: &str) -> bool {
    let v = value.trim();
    if v.is_empty() {
        return false;
    }
    let mut parts = v.split('/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(a), Some(b), None) => {
            !a.is_empty()
                && !b.is_empty()
                && !a.contains(char::is_whitespace)
                && !b.contains(char::is_whitespace)
        }
        _ => false,
    }
}

fn validate_repo_override(input: &str) -> Option<String> {
    let value = input.trim();
    if value.is_empty() {
        return Some("empty repo override — cancelled".to_string());
    }
    if value.starts_with('-') {
        return Some("repo override must not start with '-'".to_string());
    }
    if !valid_repo_override(value) {
        return Some(format!(
            "invalid repo override (expected owner/name): {}",
            serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
        ));
    }
    None
}

// ===========================================================================
// In-process domain bridge (was: CLI subprocess bridge, #312)
// ===========================================================================

#[derive(Debug)]
struct CliError {
    kind: String,
    message: String,
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

/// Map a `RunError` onto the `CliError` the subprocess bridge produced:
/// the child's stderr carried the same `stderr_doc()` JSON, parsed for
/// `error.kind`/`error.code` + `error.message`.
fn cli_error_from_run(err: &crate::cli::RunError) -> CliError {
    let doc = err.stderr_doc();
    if let Ok(parsed) = serde_json::from_str::<Value>(doc.trim()) {
        if let Some(e) = parsed.get("error").and_then(|e| e.as_object()) {
            let kind = jstr(e.get("kind"))
                .or_else(|| jstr(e.get("code")))
                .unwrap_or_else(|| "cli_error".to_string());
            let message = jstr(e.get("message")).unwrap_or_else(|| err.to_string());
            return CliError { kind, message };
        }
    }
    CliError {
        kind: "cli_error".to_string(),
        message: doc,
    }
}

/// Run `git <args>` in-process through the same `parse_args` +
/// `dispatch` path the CLI binary uses, so CLI/MCP/GUI behavior cannot
/// drift (#312 — replaces the per-call self-respawn). `timeout_ms`
/// becomes the per-call herdr/gh timeout via `CliOptions::timeout_ms`
/// (previously an envelope-level kill around the whole child).
fn run_domain(args: &[String], timeout_ms: u64) -> Result<Value, CliError> {
    let mut options = crate::cli::parse_args(args).map_err(|e| cli_error_from_run(&e))?;
    options.timeout_ms = Some(timeout_ms);
    crate::cli::dispatch(options).map_err(|e| cli_error_from_run(&e))
}

// ===========================================================================
// Pinned target identity (port of resolvePinnedTarget / buildPaneOpenParams)
// ===========================================================================

/// Origin context captured at launch. Fields are `None` when unknown —
/// the UI must render that honestly rather than guess "current" focus.
#[derive(Debug, Clone, Default)]
struct ForgePinned {
    workspace_id: Option<String>,
    tab_id: Option<String>,
    /// Origin focused pane at launch — the forge repo resolves from ITS cwd.
    origin_pane_id: Option<String>,
    /// Origin cwd — display hint only; the CLI re-resolves via the pane.
    origin_cwd: Option<String>,
    /// Session name when the socket maps to a named session.
    session: Option<String>,
}

fn parse_plugin_context(raw: Option<&str>) -> Map<String, Value> {
    raw.and_then(|s| serde_json::from_str::<Value>(s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Resolve the pinned launch target. Precedence per field:
/// explicit `HERDR_TUI_*` env pins → `HERDR_PLUGIN_CONTEXT_JSON` origin
/// fields → null. `HERDR_PANE_ID` is deliberately ignored.
fn resolve_pinned_target() -> ForgePinned {
    let context = parse_plugin_context(std::env::var("HERDR_PLUGIN_CONTEXT_JSON").ok().as_deref());
    let focused_pane = context
        .get("focused_pane")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let env_str = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    };
    let ctx_str = |m: &Map<String, Value>, k: &str| jstr(m.get(k));

    let workspace_id =
        env_str("HERDR_TUI_WORKSPACE_ID").or_else(|| ctx_str(&context, "workspace_id"));
    let tab_id = env_str("HERDR_TUI_TAB_ID").or_else(|| ctx_str(&context, "tab_id"));
    let origin_pane_id = env_str("HERDR_TUI_PANE_ID")
        .or_else(|| ctx_str(&context, "focused_pane_id"))
        .or_else(|| ctx_str(&focused_pane, "pane_id"))
        .or_else(|| ctx_str(&focused_pane, "id"));
    let origin_cwd = env_str("HERDR_TUI_CWD")
        .or_else(|| ctx_str(&focused_pane, "cwd"))
        .or_else(|| ctx_str(&context, "cwd"))
        .or_else(|| ctx_str(&context, "workspace_cwd"));

    let mut session = None;
    if let Ok(resolved) = resolve_target(&ResolveTargetOptions::default()) {
        session = resolved.session;
    }
    ForgePinned {
        workspace_id,
        tab_id,
        origin_pane_id,
        origin_cwd,
        session,
    }
}

/// One-line human description of the pinned target for the status line.
fn format_target_label(target: &ForgePinned) -> String {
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

// ===========================================================================
// `open` action helper — plugin.pane.open via the documented socket API
// ===========================================================================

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
        "entrypoint": "forge",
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
                serde_json::json!({"ok": false, "error": {"kind": "target_error", "message": e.to_string()}})
            );
            return 1;
        }
    };
    match socket::request(&resolved.socket_path, "plugin.pane.open", params, 10_000) {
        Ok(result) => {
            println!(
                "{}",
                serde_json::json!({"ok": true, "plugin": PLUGIN_ID, "pane": result})
            );
            0
        }
        Err(e) => {
            eprintln!(
                "{}",
                serde_json::json!({"ok": false, "error": {"kind": "pane_open_failed", "message": e.to_string()}})
            );
            1
        }
    }
}

// ===========================================================================
// Screens
// ===========================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListKind {
    Prs,
    Issues,
    Comments,
    Logs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadPhase {
    Loading,
    Ready,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadKind {
    PrList,
    IssueList,
    PrStatus,
    PrDetail,
    IssueDetail,
    PrComments,
    PrLogsRuns,
    PrLogsJobs,
}

#[derive(Debug, Clone)]
struct FItem {
    label: String,
    detail: String,
    value: Value,
}

#[derive(Debug, Clone)]
struct FListScreen {
    id: u64,
    kind: ListKind,
    items: Vec<FItem>,
    cursor: usize,
    scroll_top: usize,
    filter_active: bool,
    filter_draft: String,
    committed_filter: String,
    phase: LoadPhase,
    /// (kind, message) for the error phase.
    error: Option<(Option<String>, String)>,
    /// Prs/Issues: state filter; Issues: label filter; Logs: mode + run id.
    state: String,
    label_filter: String,
    log_mode: LogMode,
    current_run_id: Option<String>,
    /// PR number for Comments/Logs lists.
    pr_number: Option<i64>,
    /// Freshness snapshots carried into mutation flows (PR comments view).
    opened_updated_at: Option<String>,
    opened_head_sha: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogMode {
    Runs,
    Jobs,
}

impl FListScreen {
    fn filtered_indices(&self) -> Vec<usize> {
        let q = if self.filter_active {
            self.filter_draft.as_str()
        } else {
            self.committed_filter.as_str()
        };
        let q = q.trim().to_lowercase();
        if q.is_empty() {
            return (0..self.items.len()).collect();
        }
        let terms: Vec<&str> = q.split_whitespace().collect();
        (0..self.items.len())
            .filter(|&i| {
                let item = &self.items[i];
                let hay = format!("{} {}", item.label, item.detail).to_lowercase();
                terms.iter().all(|t| hay.contains(t))
            })
            .collect()
    }

    fn move_cursor(&mut self, delta: isize) {
        let list = self.filtered_indices();
        if list.is_empty() {
            return;
        }
        let n = list.len();
        self.cursor = ((self.cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn current(&self) -> Option<&FItem> {
        self.filtered_indices()
            .get(self.cursor)
            .map(|&i| &self.items[i])
    }

    fn set_items(&mut self, items: Vec<FItem>) {
        self.items = items;
        self.cursor = 0;
        self.scroll_top = 0;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailPhase {
    Loading,
    Ready,
    Error,
}

#[derive(Debug, Clone)]
struct FDetailScreen {
    id: u64,
    /// ScreenView-ish title (e.g. "pr #12").
    title: String,
    /// Source lines (unwrapped); rendered with word wrap + scroll.
    lines: Vec<String>,
    phase: DetailPhase,
    error: Option<(Option<String>, String)>,
    scroll: usize,
    footer: String,
    /// For PR/issue detail views: opened payload snapshots for freshness.
    opened_updated_at: Option<String>,
    opened_head_sha: Option<String>,
    /// Context for reloads + actions.
    number: i64,
    is_issue: bool,
    /// Which loader refreshes this screen (`None` = payload viewer).
    load_kind: Option<LoadKind>,
    /// Raw payload snapshots for confirm targets / flows.
    pr_snapshot: Option<Value>,
    issue_snapshot: Option<Value>,
}

#[derive(Debug, Clone)]
struct FPromptScreen {
    label: String,
    draft: String,
}

#[derive(Debug, Clone)]
struct FConfirmScreen {
    title: String,
    target: Vec<String>,
    consequence: String,
    confirm_label: String,
    cancel_label: String,
    danger: bool,
}

#[derive(Debug, Clone)]
struct SelectOpt {
    label: String,
    detail: String,
    value: String,
}

#[derive(Debug, Clone)]
struct FSelectScreen {
    title: String,
    items: Vec<SelectOpt>,
    cursor: usize,
}

#[derive(Debug)]
enum FScreen {
    /// Root: pick the forge surface (3 fixed items).
    Home {
        cursor: usize,
    },
    List(FListScreen),
    Detail(FDetailScreen),
    Prompt(FPromptScreen),
    Confirm(FConfirmScreen),
    Select(FSelectScreen),
}

impl FScreen {
    fn id(&self) -> Option<u64> {
        match self {
            FScreen::List(l) => Some(l.id),
            FScreen::Detail(d) => Some(d.id),
            _ => None,
        }
    }
}

// ===========================================================================
// Panel types (tui-surfaces/v1)
// ===========================================================================

/// Which panel owns keyboard focus on a panel base view
/// (tui-surfaces/v1 §4). `Detail` expanded views and the modal
/// overlays own all keys while on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    List,
    Context,
}

/// Geometry of the panels drawn in the last frame, for mouse
/// hit-testing (tui-surfaces/v1 §5). Inner rects exclude the 1-cell
/// border of each panel block; `list_top`/`list_chrome`/`list_rows`
/// map a clicked row back to a filtered-list position.
#[derive(Clone, Copy)]
struct PanelRects {
    /// Inner content rect of the `primary` panel.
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
    /// Item rows rendered in the primary panel (0 while loading/error).
    list_rows: usize,
}

/// Plugin-declared context breakpoint: below this many columns the
/// docked context panel collapses to an on-demand sheet (§6).
const CONTEXT_BREAKPOINT_COLS: u16 = 92;
/// Width of the docked context panel / narrow-width sheet.
const CONTEXT_COLS: u16 = 36;

/// Root picker entries `(label, detail)` for the `Home` base view.
const FORGE_HOME_ITEMS: [(&str, &str); 3] = [
    (
        "Pull requests",
        "list / view / review / comment / merge (gh-backed)",
    ),
    (
        "Issues",
        "list / view / create / edit / comment / close (gh-backed)",
    ),
    (
        "PR for current branch",
        "open PR of the pinned pane's current branch, or honest none",
    ),
];

// ===========================================================================
// Background tasks
// ===========================================================================

/// What a finished background op feeds back into.
#[derive(Debug)]
enum BgResult {
    /// View load finished for screen `screen_id`.
    Load {
        screen_id: u64,
        kind: LoadKind,
        result: Result<Value, CliError>,
    },
    /// One-shot payload fetch → Detail screen, or head-sha feed.
    Payload {
        tag: PayloadTag,
        result: Result<Value, CliError>,
    },
    /// Flow-owned CLI op (mutations + freshness re-reads).
    FlowCli { result: Result<Value, CliError> },
}

#[derive(Debug, Clone)]
enum PayloadTag {
    /// `pr reviews` pushed as a browsable payload view.
    Reviews(i64),
    /// `pr reviews` consumed only for `head.sha` freshness (no view).
    HeadSha(i64),
    Checks(i64),
    /// `pr logs --job <id>` payload (bounded log tail).
    JobLog(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BgKind {
    Load,
    Payload,
    FlowCli,
}

struct BgTask {
    label: String,
    rx: mpsc::Receiver<BgResult>,
}

// ===========================================================================
// Flows — sequential modal/CLI state machines for mutations
// ===========================================================================

#[derive(Debug, Clone)]
struct ConfirmSpec {
    title: String,
    target: Vec<String>,
    consequence: String,
    confirm_label: String,
    cancel_label: String,
    danger: bool,
}

/// One input step inside a flow (prompt text or select choice).
#[derive(Debug, Clone)]
enum InputStep {
    Prompt { key: &'static str, label: String },
    Select { key: &'static str, spec: SelectSpec },
}

#[derive(Debug, Clone)]
struct SelectSpec {
    title: String,
    items: Vec<SelectOpt>,
}

/// Modal result routed back into the active flow.
#[derive(Debug)]
enum ModalResult {
    Text(Option<String>),
    Bool(bool),
    Choice(Option<String>),
    /// Esc on prompt/select — abort the flow.
    Cancel,
}

/// Actions a flow asks the app to perform (applied after the scoped
/// flow borrow ends).
#[derive(Debug)]
enum FlowAction {
    PushPrompt {
        label: String,
        initial: String,
    },
    PushConfirm(ConfirmSpec),
    PushSelect(SelectSpec),
    RunCli {
        label: String,
        args: Vec<String>,
        timeout_ms: u64,
    },
    SetStatus(String),
    /// Re-run the load for the screen that owns this flow.
    ReloadOwner {
        screen_id: u64,
    },
    /// Re-run loads for ancestor list screens (post-create).
    ReloadLists,
    OpenPr(i64),
    OpenIssue(i64),
    ClearFlow,
}

// ---- shared forge args (free fn so flow compute can use a cloned target) ----

#[derive(Debug, Clone)]
struct ForgeTarget {
    pane_id: Option<String>,
    repo_override: Option<String>,
}

/// `pr|issue <action> <pane> [pos...] [--repo o/n] [flags...]`.
fn forge_args(
    forge: &ForgeTarget,
    family: &str,
    action: &str,
    positional: &[String],
    flags: &[String],
) -> Option<Vec<String>> {
    let pane = forge.pane_id.clone()?;
    let mut args = vec![family.to_string(), action.to_string(), pane];
    args.extend(positional.iter().cloned());
    if let Some(repo) = &forge.repo_override {
        args.push("--repo".to_string());
        args.push(repo.clone());
    }
    args.extend(flags.iter().cloned());
    Some(args)
}

// ---- PR mutation spec -------------------------------------------------------

#[derive(Debug, Clone)]
enum PrMutSpec {
    Comment {
        body: String,
    },
    Review {
        event: String,
        body: String,
    },
    Reviewers {
        add: String,
        remove: String,
    },
    Merge {
        mode: String,
    },
    /// Reply to a line comment (review-thread reply).
    Reply {
        comment_id: i64,
        body: String,
        loc: String,
    },
}

impl PrMutSpec {
    fn cli_label(&self) -> String {
        match self {
            PrMutSpec::Comment { .. } => "pr comment".to_string(),
            PrMutSpec::Review { event, .. } => {
                format!("pr review ({})", event.to_lowercase().replace('_', "-"))
            }
            PrMutSpec::Reviewers { .. } => "pr reviewers".to_string(),
            PrMutSpec::Merge { mode } => format!("pr merge ({mode})"),
            PrMutSpec::Reply { .. } => "pr reply".to_string(),
        }
    }

    fn command(&self) -> &'static str {
        match self {
            PrMutSpec::Comment { .. } => "comment",
            PrMutSpec::Review { .. } => "review",
            PrMutSpec::Reviewers { .. } => "reviewers",
            PrMutSpec::Merge { .. } => "merge",
            PrMutSpec::Reply { .. } => "reply",
        }
    }

    /// Extra positionals after the PR number (reply comment id).
    fn extra_positionals(&self) -> Vec<String> {
        match self {
            PrMutSpec::Reply { comment_id, .. } => vec![comment_id.to_string()],
            _ => Vec::new(),
        }
    }

    /// Input steps collected before the confirm dialog (merge mode is
    /// collected by the starter; auto-merge method appended dynamically).
    fn input_steps(&self) -> Vec<InputStep> {
        match self {
            PrMutSpec::Comment { .. } => vec![InputStep::Prompt {
                key: "body",
                label: "PR comment body (required)".to_string(),
            }],
            PrMutSpec::Review { .. } => vec![
                InputStep::Select {
                    key: "event",
                    spec: SelectSpec {
                        title: "Review event".to_string(),
                        items: vec![
                            SelectOpt {
                                label: "Approve".to_string(),
                                detail: "submit an approving review".to_string(),
                                value: "APPROVE".to_string(),
                            },
                            SelectOpt {
                                label: "Request changes".to_string(),
                                detail: "submit a changes-requested review".to_string(),
                                value: "REQUEST_CHANGES".to_string(),
                            },
                            SelectOpt {
                                label: "Comment review".to_string(),
                                detail: "submit a review with only a comment body".to_string(),
                                value: "COMMENT".to_string(),
                            },
                        ],
                    },
                },
                InputStep::Prompt {
                    key: "body",
                    label: "Review body (optional)".to_string(),
                },
            ],
            PrMutSpec::Reviewers { .. } => vec![
                InputStep::Prompt {
                    key: "add",
                    label: "Reviewers to add (comma-separated logins — empty for none)".to_string(),
                },
                InputStep::Prompt {
                    key: "remove",
                    label: "Reviewers to remove (comma-separated logins — empty for none)"
                        .to_string(),
                },
            ],
            PrMutSpec::Merge { .. } => Vec::new(),
            PrMutSpec::Reply { comment_id, .. } => vec![InputStep::Prompt {
                key: "body",
                label: format!("Reply body for comment #{comment_id} (required)"),
            }],
        }
    }

    /// Flag tokens; `--expect-head <sha>` appended last by the caller.
    fn flag_args(&self, inputs: &BTreeMap<String, String>) -> Vec<String> {
        let mut args: Vec<String> = Vec::new();
        match self {
            PrMutSpec::Comment { body } => {
                args.extend(["--body".to_string(), body.clone()]);
            }
            PrMutSpec::Review { event, body } => {
                let flag = match event.as_str() {
                    "APPROVE" => "--approve",
                    "REQUEST_CHANGES" => "--request-changes",
                    _ => "--comment",
                };
                args.push(flag.to_string());
                if !body.is_empty() {
                    args.extend(["--body".to_string(), body.clone()]);
                }
            }
            PrMutSpec::Reviewers { add, remove } => {
                if !add.is_empty() {
                    args.extend(["--add-reviewer".to_string(), add.clone()]);
                }
                if !remove.is_empty() {
                    args.extend(["--remove-reviewer".to_string(), remove.clone()]);
                }
            }
            PrMutSpec::Merge { mode } => match mode.as_str() {
                "auto" => {
                    if let Some(m) = inputs.get("method") {
                        args.push(format!("--{m}"));
                    }
                    args.push("--auto".to_string());
                }
                "disable-auto" => args.push("--disable-auto".to_string()),
                "default" => {}
                other => args.push(format!("--{other}")),
            },
            PrMutSpec::Reply { body, .. } => {
                args.extend(["--body".to_string(), body.clone()]);
            }
        }
        args
    }
}

/// PR mutation flow state.
#[derive(Debug)]
struct PrMutFlow {
    number: i64,
    inputs: BTreeMap<String, String>,
    /// Remaining input steps; `step_idx` counts collected ones.
    steps: Vec<InputStep>,
    step_idx: usize,
    /// Built once all inputs are in (placeholders resolved).
    spec: Option<PrMutSpec>,
    stage: PrMutStage,
    opened_updated_at: Option<String>,
    opened_head_sha: Option<String>,
    /// Freshness re-read results.
    fresh_reviews: Option<Value>,
    fresh_head_sha: Option<String>,
    fresh_updated_at: Option<String>,
    /// PR meta snapshot for confirm targets.
    pr_title: String,
    pr_state: String,
    pr_is_draft: bool,
    pr_merge_state: String,
    pr_review_decision: String,
    owner_screen_id: Option<u64>,
    /// Stashed confirm spec for the drift-apply dialog.
    pending_confirm: Option<ConfirmSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrMutStage {
    /// Collecting `steps[step_idx]`; awaiting modal.
    Inputs,
    /// Awaiting confirm dialog.
    Confirm,
    /// Running `pr reviews` freshness read.
    RevalReviews,
    /// Running `pr view` freshness read.
    RevalView,
    /// Drift detected — awaiting apply-anyway confirm.
    DriftConfirm,
    /// Running the mutation CLI.
    Mutate,
}

// ---- Issue mutation ----------------------------------------------------------

#[derive(Debug, Clone)]
enum IssueMutSpec {
    Comment {
        body: String,
    },
    Edit {
        flags: Vec<String>,
    },
    Close {
        reason: String,
    },
    /// Reopen = `issue edit --state open`.
    Reopen,
}

impl IssueMutSpec {
    fn action(&self) -> &'static str {
        match self {
            IssueMutSpec::Comment { .. } => "comment",
            IssueMutSpec::Edit { .. } | IssueMutSpec::Reopen => "edit",
            IssueMutSpec::Close { .. } => "close",
        }
    }
    fn cli_label(&self) -> String {
        match self {
            IssueMutSpec::Comment { .. } => "issue comment".to_string(),
            IssueMutSpec::Edit { .. } => "issue edit".to_string(),
            IssueMutSpec::Close { .. } => "issue close".to_string(),
            IssueMutSpec::Reopen => "issue reopen".to_string(),
        }
    }
}

/// Issue mutation flow state.
#[derive(Debug)]
struct IssueMutFlow {
    number: i64,
    inputs: BTreeMap<String, String>,
    steps: Vec<InputStep>,
    step_idx: usize,
    /// `None` until inputs complete (edit builds flags then).
    spec: Option<IssueMutSpec>,
    stage: IssueMutStage,
    opened_updated_at: Option<String>,
    fresh_updated_at: Option<String>,
    /// Current title at flow start (edit "hasChange" check).
    edit_current_title: Option<String>,
    owner_screen_id: Option<u64>,
    /// Stashed confirm spec for the drift-apply dialog.
    pending_confirm: Option<ConfirmSpec>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IssueMutStage {
    Inputs,
    Confirm,
    /// Running `issue view` freshness read.
    Reval,
    /// Drift detected — awaiting apply-anyway confirm.
    DriftConfirm,
    Mutate,
}

// ---- Create flows ------------------------------------------------------------

#[derive(Debug)]
struct PrCreateFlow {
    inputs: BTreeMap<String, String>,
    steps: Vec<InputStep>,
    step_idx: usize,
    stage: PrCreateStage,
    draft: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrCreateStage {
    Inputs,
    DraftConfirm,
    CreateConfirm,
    Cli,
}

#[derive(Debug)]
struct IssueCreateFlow {
    inputs: BTreeMap<String, String>,
    steps: Vec<InputStep>,
    step_idx: usize,
    stage: IssueCreateStage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IssueCreateStage {
    Inputs,
    Confirm,
    Cli,
}

/// The single active flow (mutations are sequential; one modal at a time).
#[derive(Debug)]
enum Flow {
    PrMut(Box<PrMutFlow>),
    IssueMut(Box<IssueMutFlow>),
    PrCreate(Box<PrCreateFlow>),
    IssueCreate(Box<IssueCreateFlow>),
}

// ===========================================================================
// Flow compute functions — pure state transitions returning actions
// ===========================================================================

fn pr_create_steps() -> Vec<InputStep> {
    vec![
        InputStep::Prompt {
            key: "title",
            label: "PR title (required)".to_string(),
        },
        InputStep::Prompt {
            key: "body",
            label: "PR body (optional — single line; use CLI --body-file for long text)"
                .to_string(),
        },
        InputStep::Prompt {
            key: "base",
            label: "Base branch (optional — Enter for repo default)".to_string(),
        },
        InputStep::Prompt {
            key: "head",
            label: "Head branch/ref (optional — Enter for current branch)".to_string(),
        },
    ]
}

fn issue_create_steps() -> Vec<InputStep> {
    vec![
        InputStep::Prompt {
            key: "title",
            label: "Issue title (required)".to_string(),
        },
        InputStep::Prompt {
            key: "body",
            label: "Issue body (optional — single line; use CLI --body-file for long text)"
                .to_string(),
        },
        InputStep::Prompt {
            key: "labels",
            label: "Labels (comma-separated — optional)".to_string(),
        },
        InputStep::Prompt {
            key: "assignees",
            label: "Assignees (comma-separated — optional)".to_string(),
        },
    ]
}

fn step_modal(step: &InputStep) -> FlowAction {
    match step {
        InputStep::Prompt { label, .. } => FlowAction::PushPrompt {
            label: label.clone(),
            initial: String::new(),
        },
        InputStep::Select { spec, .. } => FlowAction::PushSelect(SelectSpec {
            title: spec.title.clone(),
            items: spec.items.clone(),
        }),
    }
}

/// Store a modal result into flow inputs; returns the step key consumed
/// or None on cancel/mismatch.
fn consume_input(
    inputs: &mut BTreeMap<String, String>,
    steps: &[InputStep],
    step_idx: &mut usize,
    result: &ModalResult,
) -> Option<String> {
    let step = steps.get(*step_idx)?;
    let (key, value) = match (step, result) {
        (InputStep::Prompt { key, .. }, ModalResult::Text(t)) => (*key, t.clone()?),
        (InputStep::Select { key, .. }, ModalResult::Choice(c)) => (*key, c.clone()?),
        _ => return None,
    };
    inputs.insert(key.to_string(), value);
    *step_idx += 1;
    Some(key.to_string())
}

// ---- PR mutation compute -----------------------------------------------------

/// Resolve placeholder spec fields from collected inputs. Returns
/// actions to emit when input collection completes (confirm push) or an
/// abort status.
fn pr_mut_finish_inputs(
    f: &mut PrMutFlow,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    // Merge: resolve the pending mode placeholder, then maybe append the
    // auto-merge method step.
    if let Some(PrMutSpec::Merge { mode }) = f.spec.clone() {
        if mode == "__pending__" {
            let mode = f.inputs.get("mode").cloned().unwrap_or_default();
            f.spec = Some(PrMutSpec::Merge { mode: mode.clone() });
            if mode == "auto"
                && !f
                    .steps
                    .iter()
                    .any(|s| matches!(s, InputStep::Select { key: "method", .. }))
            {
                f.steps.push(InputStep::Select {
                    key: "method",
                    spec: SelectSpec {
                        title: "Auto-merge method".to_string(),
                        items: vec![
                            SelectOpt {
                                label: "Squash".to_string(),
                                detail: String::new(),
                                value: "squash".to_string(),
                            },
                            SelectOpt {
                                label: "Merge commit".to_string(),
                                detail: String::new(),
                                value: "merge".to_string(),
                            },
                            SelectOpt {
                                label: "Rebase".to_string(),
                                detail: String::new(),
                                value: "rebase".to_string(),
                            },
                        ],
                    },
                });
                return vec![step_modal(f.steps.last().expect("step"))];
            }
            // Non-auto (or method already collected): fall through to confirm.
        } else if mode == "auto"
            && f.inputs.contains_key("method")
            && !f
                .steps
                .iter()
                .any(|s| matches!(s, InputStep::Select { key: "method", .. }))
        {
            // unreachable guard
        }
    }
    // Resolve spec placeholders.
    let spec = match f.spec.clone() {
        Some(PrMutSpec::Review { .. }) => Some(PrMutSpec::Review {
            event: f.inputs.get("event").cloned().unwrap_or_default(),
            body: f.inputs.get("body").cloned().unwrap_or_default(),
        }),
        Some(PrMutSpec::Reviewers { .. }) => {
            let add = f.inputs.get("add").cloned().unwrap_or_default();
            let remove = f.inputs.get("remove").cloned().unwrap_or_default();
            if add.is_empty() && remove.is_empty() {
                return vec![
                    FlowAction::SetStatus("no reviewers given — cancelled".to_string()),
                    FlowAction::ClearFlow,
                ];
            }
            Some(PrMutSpec::Reviewers { add, remove })
        }
        Some(PrMutSpec::Comment { .. }) => Some(PrMutSpec::Comment {
            body: f.inputs.get("body").cloned().unwrap_or_default(),
        }),
        Some(PrMutSpec::Reply {
            comment_id, loc, ..
        }) => Some(PrMutSpec::Reply {
            comment_id,
            body: f.inputs.get("body").cloned().unwrap_or_default(),
            loc,
        }),
        other => other,
    };
    f.spec = spec;
    f.stage = PrMutStage::Confirm;
    let spec = f.spec.clone().expect("spec");
    let confirm = build_pr_mut_confirm(f, &spec, forge, target_label);
    vec![FlowAction::PushConfirm(confirm)]
}

fn pr_mut_advance(f: &mut PrMutFlow, forge: &ForgeTarget, target_label: &str) -> Vec<FlowAction> {
    match f.stage {
        PrMutStage::Inputs => {
            if f.step_idx < f.steps.len() {
                let step = f.steps[f.step_idx].clone();
                vec![step_modal(&step)]
            } else {
                pr_mut_finish_inputs(f, forge, target_label)
            }
        }
        PrMutStage::RevalReviews => {
            match forge_args(forge, "pr", "reviews", &[f.number.to_string()], &[]) {
                Some(args) => vec![FlowAction::RunCli {
                    label: "pr reviews (freshness)".to_string(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![
                    FlowAction::SetStatus("no pane pinned — cannot revalidate PR head".to_string()),
                    FlowAction::ClearFlow,
                ],
            }
        }
        PrMutStage::RevalView => {
            match forge_args(forge, "pr", "view", &[f.number.to_string()], &[]) {
                Some(args) => vec![FlowAction::RunCli {
                    label: "pr view (freshness)".to_string(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![
                    FlowAction::SetStatus("no pane pinned — cannot revalidate PR head".to_string()),
                    FlowAction::ClearFlow,
                ],
            }
        }
        PrMutStage::DriftConfirm => {
            // Confirm spec was stashed on the flow by the drift branch.
            match f.pending_confirm.take() {
                Some(c) => vec![FlowAction::PushConfirm(c)],
                None => vec![FlowAction::ClearFlow],
            }
        }
        PrMutStage::Mutate => {
            let Some(spec) = f.spec.clone() else {
                return vec![FlowAction::ClearFlow];
            };
            let head_sha = f.fresh_head_sha.clone().unwrap_or_default();
            let mut flags = spec.flag_args(&f.inputs);
            flags.push("--expect-head".to_string());
            flags.push(head_sha);
            let mut positional = vec![f.number.to_string()];
            positional.extend(spec.extra_positionals());
            match forge_args(forge, "pr", spec.command(), &positional, &flags) {
                Some(args) => vec![FlowAction::RunCli {
                    label: spec.cli_label(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![FlowAction::ClearFlow],
            }
        }
        _ => Vec::new(),
    }
}

/// Confirm target lines shared by PR mutations.
fn pr_target_lines(f: &PrMutFlow, forge: &ForgeTarget, target_label: &str) -> Vec<String> {
    let repo = forge
        .repo_override
        .clone()
        .unwrap_or_else(|| "(pane repo)".to_string());
    let pane = forge.pane_id.clone().unwrap_or_else(|| "?".into());
    let head_short = f
        .opened_head_sha
        .as_deref()
        .map(|s| s.chars().take(12).collect::<String>())
        .unwrap_or_else(|| "unknown".to_string());
    vec![
        format!("pr: #{} {}", f.number, f.pr_title),
        format!("repo: {repo}"),
        format!("pane: {pane}"),
        format!("head: {head_short} (fresh head verified before write)"),
        format!(
            "state: {}{}",
            f.pr_state,
            if f.pr_is_draft { " (draft)" } else { "" }
        ),
        format!("mergeState: {}", f.pr_merge_state),
        format!("target: {target_label}"),
    ]
}

fn build_pr_mut_confirm(
    f: &PrMutFlow,
    spec: &PrMutSpec,
    forge: &ForgeTarget,
    target_label: &str,
) -> ConfirmSpec {
    let mut target = pr_target_lines(f, forge, target_label);
    let (title, consequence, confirm_label, danger) = match spec {
        PrMutSpec::Comment { body } => {
            target.push(format!(
                "body: {}",
                body.chars().take(160).collect::<String>()
            ));
            (
                "Post PR comment?".to_string(),
                "posts a public comment on the pull request".to_string(),
                "Post".to_string(),
                false,
            )
        }
        PrMutSpec::Review { event, body } => {
            target.push(format!("event: {event}"));
            if !body.is_empty() {
                target.push(format!(
                    "body: {}",
                    body.chars().take(160).collect::<String>()
                ));
            }
            let ev = event.to_lowercase().replace('_', " ");
            (
                format!("Submit {ev} review?"),
                "submits a formal review on the pull request (visible to collaborators)"
                    .to_string(),
                "Submit review".to_string(),
                *event == "REQUEST_CHANGES",
            )
        }
        PrMutSpec::Reviewers { add, remove } => {
            target.push(format!(
                "add: {}",
                if add.is_empty() { "none" } else { add.as_str() }
            ));
            target.push(format!(
                "remove: {}",
                if remove.is_empty() {
                    "none"
                } else {
                    remove.as_str()
                }
            ));
            // current reviewers line (from reviews payload when available)
            target.push(format!("current reviewers: {}", f.current_reviewers_text()));
            (
                "Update PR reviewers?".to_string(),
                "requests/dismisses reviewers on the pull request".to_string(),
                "Update reviewers".to_string(),
                false,
            )
        }
        PrMutSpec::Merge { mode } => {
            let irreversible = match mode.as_str() {
                "disable-auto" => {
                    "disarms GitHub auto-merge — the PR will no longer merge automatically"
                }
                "auto" => {
                    "arms GitHub auto-merge — the PR merges automatically once checks/reviews clear"
                }
                _ => "MERGES the pull request immediately — this cannot be undone from the TUI",
            };
            target.push(format!("mode: {mode}"));
            target.push(format!("reviewDecision: {}", f.pr_review_decision));
            target.push(format!("isDraft: {}", f.pr_is_draft));
            (
                match mode.as_str() {
                    "disable-auto" => "Disable auto-merge?".to_string(),
                    "auto" => "Enable auto-merge?".to_string(),
                    _ => "Merge pull request?".to_string(),
                },
                irreversible.to_string(),
                match mode.as_str() {
                    "disable-auto" => "Disable".to_string(),
                    "auto" => "Enable".to_string(),
                    _ => "Merge".to_string(),
                },
                mode != "auto" && mode != "disable-auto",
            )
        }
        PrMutSpec::Reply {
            comment_id,
            body,
            loc,
            ..
        } => {
            target = vec![
                format!("pr: #{}", f.number),
                format!("reply to comment: #{comment_id}"),
                format!("path: {loc}"),
                format!(
                    "repo: {}",
                    forge
                        .repo_override
                        .clone()
                        .unwrap_or_else(|| "(pane repo)".to_string())
                ),
                format!(
                    "pane: {}",
                    forge.pane_id.clone().unwrap_or_else(|| "?".into())
                ),
                format!("target: {target_label}"),
            ];
            target.push(format!(
                "body: {}",
                body.chars().take(160).collect::<String>()
            ));
            (
                "Post review-thread reply?".to_string(),
                "posts a public reply inside the review thread".to_string(),
                "Post reply".to_string(),
                false,
            )
        }
    };
    ConfirmSpec {
        title,
        target,
        consequence,
        confirm_label,
        cancel_label: "Cancel".to_string(),
        danger,
    }
}

impl PrMutFlow {
    fn current_reviewers_text(&self) -> String {
        // Best-effort from the freshness reviews payload.
        let Some(rr) = self
            .fresh_reviews
            .as_ref()
            .and_then(|r| r.get("review_requests"))
        else {
            return "unknown".to_string();
        };
        let mut parts: Vec<String> = Vec::new();
        parts.extend(str_list(rr.get("users")));
        parts.extend(str_list(rr.get("teams")));
        if parts.is_empty() {
            "none".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Handle a modal result inside a PR mutation flow.
fn pr_mut_on_modal(
    f: &mut PrMutFlow,
    result: ModalResult,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        PrMutStage::Inputs => match result {
            ModalResult::Cancel => vec![FlowAction::ClearFlow],
            _ => {
                // Validate comment/reply body before storing.
                if let Some(InputStep::Prompt { key, .. }) = f.steps.get(f.step_idx) {
                    if *key == "body" {
                        let is_required = matches!(
                            f.spec,
                            Some(PrMutSpec::Comment { .. } | PrMutSpec::Reply { .. })
                        );
                        if is_required {
                            if let ModalResult::Text(Some(t)) = &result {
                                if t.trim().is_empty() {
                                    return vec![
                                        FlowAction::SetStatus(
                                            "empty comment — cancelled".to_string(),
                                        ),
                                        FlowAction::ClearFlow,
                                    ];
                                }
                            }
                        }
                    }
                }
                consume_input(&mut f.inputs, &f.steps, &mut f.step_idx, &result);
                pr_mut_advance(f, forge, target_label)
            }
        },
        PrMutStage::Confirm => match result {
            ModalResult::Bool(true) => {
                f.stage = PrMutStage::RevalReviews;
                pr_mut_advance(f, forge, target_label)
            }
            _ => vec![
                FlowAction::SetStatus("cancelled".to_string()),
                FlowAction::ClearFlow,
            ],
        },
        PrMutStage::DriftConfirm => match result {
            ModalResult::Bool(true) => {
                f.stage = PrMutStage::Mutate;
                pr_mut_advance(f, forge, target_label)
            }
            _ => vec![
                FlowAction::SetStatus("refresh instead — mutation aborted".to_string()),
                FlowAction::ClearFlow,
            ],
        },
        _ => Vec::new(),
    }
}

/// Handle a finished flow CLI result inside a PR mutation flow.
fn pr_mut_on_cli(
    f: &mut PrMutFlow,
    result: Result<Value, CliError>,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        PrMutStage::RevalReviews => match result {
            Ok(payload) => {
                f.fresh_reviews = Some(payload.clone());
                f.fresh_head_sha = head_sha_of(&payload);
                if f.fresh_head_sha.is_none() {
                    return vec![
                        FlowAction::SetStatus(
                            "revalidate failed: PR head sha unavailable".to_string(),
                        ),
                        FlowAction::ClearFlow,
                    ];
                }
                f.stage = PrMutStage::RevalView;
                pr_mut_advance(f, forge, target_label)
            }
            Err(err) => vec![
                FlowAction::SetStatus(format!("revalidate failed: {err}")),
                FlowAction::ClearFlow,
            ],
        },
        PrMutStage::RevalView => match result {
            Ok(payload) => {
                let fresh_updated_at = payload
                    .get("pr")
                    .and_then(|p| p.as_object())
                    .and_then(|p| jstr(p.get("updatedAt").or_else(|| p.get("updated_at"))));
                f.fresh_updated_at = fresh_updated_at.clone();
                let opened_sha = f.opened_head_sha.clone();
                let opened_updated = f.opened_updated_at.clone();
                let drifted = (opened_updated.is_some()
                    && fresh_updated_at.is_some()
                    && fresh_updated_at != opened_updated)
                    || (opened_sha.is_some()
                        && opened_sha.as_deref() != f.fresh_head_sha.as_deref());
                if drifted {
                    let head12 = |s: &Option<String>| {
                        s.as_deref()
                            .map(|x| x.chars().take(12).collect::<String>())
                            .unwrap_or_else(|| "unknown".to_string())
                    };
                    let confirm = ConfirmSpec {
                        title: "PR changed since this view opened".to_string(),
                        target: vec![
                            format!("pr: #{}", f.number),
                            format!(
                                "opened updated_at: {}",
                                opened_updated.clone().unwrap_or_else(|| "unknown".into())
                            ),
                            format!(
                                "current updated_at: {}",
                                fresh_updated_at.clone().unwrap_or_else(|| "unknown".into())
                            ),
                            format!("opened head: {}", head12(&opened_sha)),
                            format!("current head: {}", head12(&f.fresh_head_sha)),
                        ],
                        consequence: "the PR moved since this view loaded; applying now binds the mutation to the CURRENT head sha (--expect-head)".to_string(),
                        confirm_label: "Apply to current head".to_string(),
                        cancel_label: "Refresh instead".to_string(),
                        danger: false,
                    };
                    f.pending_confirm = Some(confirm);
                    f.stage = PrMutStage::DriftConfirm;
                    return pr_mut_advance(f, forge, target_label);
                }
                f.stage = PrMutStage::Mutate;
                pr_mut_advance(f, forge, target_label)
            }
            Err(err) => vec![
                FlowAction::SetStatus(format!("revalidate failed: {err}")),
                FlowAction::ClearFlow,
            ],
        },
        PrMutStage::Mutate => match result {
            Ok(_) => {
                let label = f.spec.as_ref().map(|s| s.cli_label()).unwrap_or_default();
                let owner = f.owner_screen_id;
                vec![
                    FlowAction::SetStatus(format!("{label} ok")),
                    FlowAction::ClearFlow,
                ]
                .into_iter()
                .chain(owner.map(|id| FlowAction::ReloadOwner { screen_id: id }))
                .collect()
            }
            Err(err) => vec![
                // Honest kind:message — stale_head/merge_blocked/etc.
                FlowAction::SetStatus(format!("{}: {}", err.kind, err.message)),
                FlowAction::ClearFlow,
            ],
        },
        _ => Vec::new(),
    }
}

// ---- Issue mutation compute --------------------------------------------------

fn issue_comment_steps() -> Vec<InputStep> {
    vec![InputStep::Prompt {
        key: "body",
        label: "Issue comment body (required)".to_string(),
    }]
}

fn issue_close_steps() -> Vec<InputStep> {
    vec![InputStep::Select {
        key: "reason",
        spec: SelectSpec {
            title: "Close reason".to_string(),
            items: vec![
                SelectOpt {
                    label: "Completed".to_string(),
                    detail: "close as completed".to_string(),
                    value: "completed".to_string(),
                },
                SelectOpt {
                    label: "Not planned".to_string(),
                    detail: "close as not planned".to_string(),
                    value: "not planned".to_string(),
                },
                SelectOpt {
                    label: "No reason".to_string(),
                    detail: "close without a reason".to_string(),
                    value: String::new(),
                },
            ],
        },
    }]
}

fn issue_edit_steps(_current_title: &str, current_state: &str) -> Vec<InputStep> {
    vec![
        InputStep::Prompt {
            key: "title",
            label: "New title (empty keeps current)".to_string(),
        },
        InputStep::Select {
            key: "state",
            spec: SelectSpec {
                title: "State".to_string(),
                items: vec![
                    SelectOpt {
                        label: "Keep state".to_string(),
                        detail: format!("current: {current_state}"),
                        value: "keep".to_string(),
                    },
                    SelectOpt {
                        label: "Open".to_string(),
                        detail: "reopen / mark open".to_string(),
                        value: "open".to_string(),
                    },
                    SelectOpt {
                        label: "Closed".to_string(),
                        detail: "close the issue".to_string(),
                        value: "closed".to_string(),
                    },
                ],
            },
        },
        InputStep::Prompt {
            key: "add_labels",
            label: "Labels to add (comma-separated — empty for none)".to_string(),
        },
        InputStep::Prompt {
            key: "remove_labels",
            label: "Labels to remove (comma-separated — empty for none)".to_string(),
        },
        InputStep::Prompt {
            key: "add_assignees",
            label: "Assignees to add (comma-separated — empty for none)".to_string(),
        },
        InputStep::Prompt {
            key: "remove_assignees",
            label: "Assignees to remove (comma-separated — empty for none)".to_string(),
        },
    ]
    .into_iter()
    .map(|mut s| {
        if let InputStep::Prompt { label, .. } = &mut s {
            if *label == "New title (empty keeps current)" {
                // Prefill handled at push time via `initial`.
            }
        }
        s
    })
    .collect()
}

/// Resolve the issue spec once all inputs are collected.
/// Returns (spec, error-status) — error aborts the flow.
fn resolve_issue_spec(f: &mut IssueMutFlow) -> Result<IssueMutSpec, String> {
    // The spec kind is determined by which starter built the flow; we
    // stored a marker in `spec` already for Comment/Close/Reopen, while
    // Edit leaves `spec = None`. Distinguish via steps content.
    if f.spec.is_some() {
        return Ok(f.spec.clone().expect("spec"));
    }
    // Edit flow: build flags from inputs.
    let title = f.inputs.get("title").cloned().unwrap_or_default();
    let state = f
        .inputs
        .get("state")
        .cloned()
        .unwrap_or_else(|| "keep".into());
    let a_labels = split_csv(f.inputs.get("add_labels").map(|s| s.as_str()).unwrap_or(""));
    let r_labels = split_csv(
        f.inputs
            .get("remove_labels")
            .map(|s| s.as_str())
            .unwrap_or(""),
    );
    let a_assignees = split_csv(
        f.inputs
            .get("add_assignees")
            .map(|s| s.as_str())
            .unwrap_or(""),
    );
    let r_assignees = split_csv(
        f.inputs
            .get("remove_assignees")
            .map(|s| s.as_str())
            .unwrap_or(""),
    );
    let current_title = f.edit_current_title.clone().unwrap_or_default();
    let has_change = (!title.is_empty() && title != current_title)
        || state != "keep"
        || !a_labels.is_empty()
        || !r_labels.is_empty()
        || !a_assignees.is_empty()
        || !r_assignees.is_empty();
    if !has_change {
        return Err("no changes — cancelled".to_string());
    }
    let mut flags: Vec<String> = Vec::new();
    if !title.is_empty() && title != current_title {
        flags.extend(["--title".to_string(), title]);
    }
    if state != "keep" {
        flags.extend(["--state".to_string(), state]);
    }
    for l in &a_labels {
        flags.extend(["--add-label".to_string(), l.clone()]);
    }
    for l in &r_labels {
        flags.extend(["--remove-label".to_string(), l.clone()]);
    }
    for a in &a_assignees {
        flags.extend(["--add-assignee".to_string(), a.clone()]);
    }
    for a in &r_assignees {
        flags.extend(["--remove-assignee".to_string(), a.clone()]);
    }
    Ok(IssueMutSpec::Edit { flags })
}

fn issue_mut_advance(
    f: &mut IssueMutFlow,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        IssueMutStage::Inputs => {
            if f.step_idx < f.steps.len() {
                let step = f.steps[f.step_idx].clone();
                // Prefill the edit title prompt.
                if let InputStep::Prompt { key, .. } = &step {
                    if *key == "title" {
                        if let Some(t) = &f.edit_current_title {
                            return vec![FlowAction::PushPrompt {
                                label: step_label(&step),
                                initial: t.clone(),
                            }];
                        }
                    }
                }
                vec![step_modal(&step)]
            } else {
                // Inputs complete → resolve spec → confirm.
                match resolve_issue_spec(f) {
                    Ok(spec) => {
                        f.spec = Some(spec);
                        f.stage = IssueMutStage::Confirm;
                        let spec = f.spec.clone().expect("spec");
                        vec![FlowAction::PushConfirm(build_issue_mut_confirm(
                            f,
                            &spec,
                            forge,
                            target_label,
                        ))]
                    }
                    Err(msg) => vec![FlowAction::SetStatus(msg), FlowAction::ClearFlow],
                }
            }
        }
        IssueMutStage::Reval => {
            match forge_args(forge, "issue", "view", &[f.number.to_string()], &[]) {
                Some(args) => vec![FlowAction::RunCli {
                    label: "issue view (freshness)".to_string(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![
                    FlowAction::SetStatus("no pane pinned — cannot revalidate issue".to_string()),
                    FlowAction::ClearFlow,
                ],
            }
        }
        IssueMutStage::DriftConfirm => match f.pending_confirm.take() {
            Some(c) => vec![FlowAction::PushConfirm(c)],
            None => vec![FlowAction::ClearFlow],
        },
        IssueMutStage::Mutate => {
            let Some(spec) = f.spec.clone() else {
                return vec![FlowAction::ClearFlow];
            };
            let mut flags: Vec<String> = Vec::new();
            match &spec {
                IssueMutSpec::Comment { body } => {
                    flags.extend(["--body".to_string(), body.clone()]);
                }
                IssueMutSpec::Edit { flags: f2 } => flags = f2.clone(),
                IssueMutSpec::Close { reason } => {
                    if !reason.is_empty() {
                        flags.extend(["--reason".to_string(), reason.clone()]);
                    }
                }
                IssueMutSpec::Reopen => {
                    flags.extend(["--state".to_string(), "open".to_string()]);
                }
            }
            match forge_args(
                forge,
                "issue",
                spec.action(),
                &[f.number.to_string()],
                &flags,
            ) {
                Some(args) => vec![FlowAction::RunCli {
                    label: spec.cli_label(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![FlowAction::ClearFlow],
            }
        }
        _ => Vec::new(),
    }
}

fn step_label(step: &InputStep) -> String {
    match step {
        InputStep::Prompt { label, .. } => label.clone(),
        InputStep::Select { spec, .. } => spec.title.clone(),
    }
}

fn issue_target_lines(f: &IssueMutFlow, forge: &ForgeTarget, target_label: &str) -> Vec<String> {
    let repo = forge
        .repo_override
        .clone()
        .unwrap_or_else(|| "(pane repo)".to_string());
    let pane = forge.pane_id.clone().unwrap_or_else(|| "?".into());
    vec![
        format!("issue: #{}", f.number),
        format!("repo: {repo}"),
        format!("pane: {pane}"),
        format!("target: {target_label}"),
    ]
}

fn build_issue_mut_confirm(
    f: &IssueMutFlow,
    spec: &IssueMutSpec,
    forge: &ForgeTarget,
    target_label: &str,
) -> ConfirmSpec {
    let base = issue_target_lines(f, forge, target_label);
    match spec {
        IssueMutSpec::Comment { body } => {
            let mut t = base;
            t.push(format!(
                "body: {}",
                body.chars().take(160).collect::<String>()
            ));
            ConfirmSpec {
                title: "Post issue comment?".to_string(),
                target: t,
                consequence: "posts a public comment on the issue".to_string(),
                confirm_label: "Post".to_string(),
                cancel_label: "Cancel".to_string(),
                danger: false,
            }
        }
        IssueMutSpec::Edit { flags } => {
            let mut t = base;
            let mut i = 0;
            while i + 1 < flags.len() {
                let flag = &flags[i];
                let val = &flags[i + 1];
                let label = match flag.as_str() {
                    "--title" => "new title",
                    "--state" => "new state",
                    "--add-label" => "add label",
                    "--remove-label" => "remove label",
                    "--add-assignee" => "add assignee",
                    "--remove-assignee" => "remove assignee",
                    _ => flag.as_str(),
                };
                t.push(format!("{label}: {val}"));
                i += 2;
            }
            ConfirmSpec {
                title: "Edit issue?".to_string(),
                target: t,
                consequence: "updates the issue on the forge (title/state/labels/assignees)"
                    .to_string(),
                confirm_label: "Apply edit".to_string(),
                cancel_label: "Cancel".to_string(),
                danger: false,
            }
        }
        IssueMutSpec::Close { reason } => {
            let mut t = base;
            if !reason.is_empty() {
                t.push(format!("reason: {reason}"));
            }
            ConfirmSpec {
                title: "Close issue?".to_string(),
                target: t,
                consequence: "closes the issue on the forge".to_string(),
                confirm_label: "Close".to_string(),
                cancel_label: "Cancel".to_string(),
                danger: false,
            }
        }
        IssueMutSpec::Reopen => ConfirmSpec {
            title: "Reopen issue?".to_string(),
            target: base,
            consequence: "reopens the issue on the forge".to_string(),
            confirm_label: "Reopen".to_string(),
            cancel_label: "Cancel".to_string(),
            danger: false,
        },
    }
}

fn issue_mut_on_modal(
    f: &mut IssueMutFlow,
    result: ModalResult,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        IssueMutStage::Inputs => match result {
            ModalResult::Cancel => vec![FlowAction::ClearFlow],
            _ => {
                // Comment body required.
                if f.spec
                    .as_ref()
                    .map(|s| matches!(s, IssueMutSpec::Comment { .. }))
                    .unwrap_or(false)
                {
                    if let ModalResult::Text(Some(t)) = &result {
                        if t.trim().is_empty() {
                            return vec![
                                FlowAction::SetStatus("empty comment — cancelled".to_string()),
                                FlowAction::ClearFlow,
                            ];
                        }
                    }
                }
                consume_input(&mut f.inputs, &f.steps, &mut f.step_idx, &result);
                issue_mut_advance(f, forge, target_label)
            }
        },
        IssueMutStage::Confirm => match result {
            ModalResult::Bool(true) => {
                f.stage = IssueMutStage::Reval;
                issue_mut_advance(f, forge, target_label)
            }
            _ => vec![
                FlowAction::SetStatus("cancelled".to_string()),
                FlowAction::ClearFlow,
            ],
        },
        IssueMutStage::DriftConfirm => match result {
            ModalResult::Bool(true) => {
                f.stage = IssueMutStage::Mutate;
                issue_mut_advance(f, forge, target_label)
            }
            _ => vec![
                FlowAction::SetStatus("refresh instead — mutation aborted".to_string()),
                FlowAction::ClearFlow,
            ],
        },
        _ => Vec::new(),
    }
}

fn issue_mut_on_cli(
    f: &mut IssueMutFlow,
    result: Result<Value, CliError>,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        IssueMutStage::Reval => match result {
            Ok(payload) => {
                let issue = payload.get("issue").and_then(|i| i.as_object());
                let Some(issue) = issue else {
                    return vec![
                        FlowAction::SetStatus(
                            "revalidate failed: issue view returned no payload".to_string(),
                        ),
                        FlowAction::ClearFlow,
                    ];
                };
                let issue_v = Value::Object(issue.clone());
                let fresh_updated_at = jstr(
                    issue_v
                        .get("updated_at")
                        .or_else(|| issue_v.get("updatedAt")),
                );
                f.fresh_updated_at = fresh_updated_at.clone();
                let drifted = f.opened_updated_at.is_some()
                    && fresh_updated_at.is_some()
                    && fresh_updated_at != f.opened_updated_at;
                if drifted {
                    let confirm = ConfirmSpec {
                        title: "Issue changed since this view opened".to_string(),
                        target: vec![
                            format!("issue: #{}", f.number),
                            format!(
                                "opened updated_at: {}",
                                f.opened_updated_at
                                    .clone()
                                    .unwrap_or_else(|| "unknown".into())
                            ),
                            format!(
                                "current updated_at: {}",
                                fresh_updated_at.unwrap_or_else(|| "unknown".into())
                            ),
                        ],
                        consequence: "the issue changed underneath this view; applying now writes to the latest state".to_string(),
                        confirm_label: "Apply anyway".to_string(),
                        cancel_label: "Refresh instead".to_string(),
                        danger: false,
                    };
                    f.pending_confirm = Some(confirm);
                    f.stage = IssueMutStage::DriftConfirm;
                    return issue_mut_advance(f, forge, target_label);
                }
                f.stage = IssueMutStage::Mutate;
                issue_mut_advance(f, forge, target_label)
            }
            Err(err) => vec![
                FlowAction::SetStatus(format!("revalidate failed: {err}")),
                FlowAction::ClearFlow,
            ],
        },
        IssueMutStage::Mutate => match result {
            Ok(_) => {
                let status = match &f.spec {
                    Some(IssueMutSpec::Comment { .. }) => "comment posted".to_string(),
                    Some(IssueMutSpec::Reopen) => "issue reopened".to_string(),
                    Some(IssueMutSpec::Close { .. }) => "issue closed".to_string(),
                    _ => format!(
                        "{} ok",
                        f.spec.as_ref().map(|s| s.cli_label()).unwrap_or_default()
                    ),
                };
                let owner = f.owner_screen_id;
                vec![FlowAction::SetStatus(status), FlowAction::ClearFlow]
                    .into_iter()
                    .chain(owner.map(|id| FlowAction::ReloadOwner { screen_id: id }))
                    .collect()
            }
            Err(err) => vec![
                FlowAction::SetStatus(format!("{}: {}", err.kind, err.message)),
                FlowAction::ClearFlow,
            ],
        },
        _ => Vec::new(),
    }
}

// ---- Create flows compute ----------------------------------------------------

fn pr_create_on_modal(
    f: &mut PrCreateFlow,
    result: ModalResult,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        PrCreateStage::Inputs => match result {
            ModalResult::Cancel => vec![FlowAction::ClearFlow],
            ModalResult::Text(Some(text)) => {
                let Some(InputStep::Prompt { key, .. }) = f.steps.get(f.step_idx) else {
                    return vec![FlowAction::ClearFlow];
                };
                let key = *key;
                if key == "title" && text.trim().is_empty() {
                    return vec![
                        FlowAction::SetStatus("empty title — cancelled".to_string()),
                        FlowAction::ClearFlow,
                    ];
                }
                f.inputs.insert(key.to_string(), text);
                f.step_idx += 1;
                pr_create_advance(f, forge, target_label)
            }
            _ => vec![FlowAction::ClearFlow],
        },
        // Draft confirm: Bool(true)=draft, Bool(false)="Ready" (not draft,
        // continue) — faithful to ui.confirm semantics where the cancel
        // label resolves false but the flow continues.
        PrCreateStage::DraftConfirm => match result {
            ModalResult::Bool(draft) => {
                f.draft = draft;
                f.stage = PrCreateStage::CreateConfirm;
                pr_create_advance(f, forge, target_label)
            }
            ModalResult::Cancel => vec![
                FlowAction::SetStatus("cancelled".to_string()),
                FlowAction::ClearFlow,
            ],
            _ => Vec::new(),
        },
        PrCreateStage::CreateConfirm => match result {
            ModalResult::Bool(true) => {
                f.stage = PrCreateStage::Cli;
                pr_create_advance(f, forge, target_label)
            }
            _ => vec![
                FlowAction::SetStatus("cancelled".to_string()),
                FlowAction::ClearFlow,
            ],
        },
        _ => Vec::new(),
    }
}

fn pr_create_advance(
    f: &mut PrCreateFlow,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        PrCreateStage::Inputs => {
            if f.step_idx < f.steps.len() {
                let step = f.steps[f.step_idx].clone();
                vec![step_modal(&step)]
            } else {
                f.stage = PrCreateStage::DraftConfirm;
                vec![FlowAction::PushConfirm(ConfirmSpec {
                    title: "Create as draft?".to_string(),
                    target: vec![
                        format!(
                            "repo: {}",
                            forge
                                .repo_override
                                .clone()
                                .unwrap_or_else(|| "(pane repo)".to_string())
                        ),
                        format!(
                            "pane: {}",
                            forge.pane_id.clone().unwrap_or_else(|| "?".into())
                        ),
                    ],
                    consequence: "a draft PR is created on the forge (not marked ready for review)"
                        .to_string(),
                    confirm_label: "Draft".to_string(),
                    cancel_label: "Ready".to_string(),
                    danger: false,
                })]
            }
        }
        PrCreateStage::CreateConfirm => {
            let title = f.inputs.get("title").cloned().unwrap_or_default();
            let body = f.inputs.get("body").cloned().unwrap_or_default();
            let base = f.inputs.get("base").cloned().unwrap_or_default();
            let head = f.inputs.get("head").cloned().unwrap_or_default();
            let mut target = vec![format!("title: {title}")];
            if !body.trim().is_empty() {
                target.push(format!(
                    "body: {}",
                    body.trim().chars().take(120).collect::<String>()
                ));
            }
            if !base.trim().is_empty() {
                target.push(format!("base: {}", base.trim()));
            }
            if !head.trim().is_empty() {
                target.push(format!("head: {}", head.trim()));
            }
            target.push(format!("draft: {}", f.draft));
            target.push(format!(
                "repo: {}",
                forge
                    .repo_override
                    .clone()
                    .unwrap_or_else(|| "(pane repo)".to_string())
            ));
            target.push(format!(
                "pane: {}",
                forge.pane_id.clone().unwrap_or_else(|| "?".into())
            ));
            target.push(format!("target: {target_label}"));
            vec![FlowAction::PushConfirm(ConfirmSpec {
                title: "Create pull request?".to_string(),
                target,
                consequence: "creates a pull request on the forge (visible to collaborators)"
                    .to_string(),
                confirm_label: "Create PR".to_string(),
                cancel_label: "Cancel".to_string(),
                danger: false,
            })]
        }
        PrCreateStage::Cli => {
            let title = f.inputs.get("title").cloned().unwrap_or_default();
            let body = f.inputs.get("body").cloned().unwrap_or_default();
            let base = f.inputs.get("base").cloned().unwrap_or_default();
            let head = f.inputs.get("head").cloned().unwrap_or_default();
            let draft = f.draft;
            let mut flags = vec!["--title".to_string(), title];
            if !body.trim().is_empty() {
                flags.extend(["--body".to_string(), body.trim().to_string()]);
            }
            if !base.trim().is_empty() {
                flags.extend(["--base".to_string(), base.trim().to_string()]);
            }
            if !head.trim().is_empty() {
                flags.extend(["--head".to_string(), head.trim().to_string()]);
            }
            if draft {
                flags.push("--draft".to_string());
            }
            match forge_args(forge, "pr", "create", &[], &flags) {
                Some(args) => vec![FlowAction::RunCli {
                    label: "pr create".to_string(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![FlowAction::ClearFlow],
            }
        }
        _ => Vec::new(),
    }
}

fn pr_create_on_cli(f: &mut PrCreateFlow, result: Result<Value, CliError>) -> Vec<FlowAction> {
    match result {
        Ok(payload) => {
            let url = jstr(payload.get("url"));
            let number = num(payload.get("number")).map(|n| n as i64);
            let _ = f;
            vec![
                FlowAction::SetStatus(format!(
                    "PR created{}{}",
                    number.map(|n| format!(" #{n}")).unwrap_or_default(),
                    url.map(|u| format!(" — {u}")).unwrap_or_default()
                )),
                FlowAction::ClearFlow,
                FlowAction::ReloadLists,
            ]
            .into_iter()
            .chain(number.map(FlowAction::OpenPr))
            .collect()
        }
        Err(err) => vec![
            FlowAction::SetStatus(format!("{}: {}", err.kind, err.message)),
            FlowAction::ClearFlow,
        ],
    }
}

fn issue_create_on_modal(
    f: &mut IssueCreateFlow,
    result: ModalResult,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        IssueCreateStage::Inputs => match result {
            ModalResult::Cancel => vec![FlowAction::ClearFlow],
            ModalResult::Text(Some(text)) => {
                let Some(InputStep::Prompt { key, .. }) = f.steps.get(f.step_idx) else {
                    return vec![FlowAction::ClearFlow];
                };
                let key = *key;
                if key == "title" && text.trim().is_empty() {
                    return vec![
                        FlowAction::SetStatus("empty title — cancelled".to_string()),
                        FlowAction::ClearFlow,
                    ];
                }
                f.inputs.insert(key.to_string(), text);
                f.step_idx += 1;
                issue_create_advance(f, forge, target_label)
            }
            _ => vec![FlowAction::ClearFlow],
        },
        IssueCreateStage::Confirm => match result {
            ModalResult::Bool(true) => {
                f.stage = IssueCreateStage::Cli;
                issue_create_advance(f, forge, target_label)
            }
            _ => vec![
                FlowAction::SetStatus("cancelled".to_string()),
                FlowAction::ClearFlow,
            ],
        },
        _ => Vec::new(),
    }
}

fn issue_create_advance(
    f: &mut IssueCreateFlow,
    forge: &ForgeTarget,
    target_label: &str,
) -> Vec<FlowAction> {
    match f.stage {
        IssueCreateStage::Inputs => {
            if f.step_idx < f.steps.len() {
                let step = f.steps[f.step_idx].clone();
                vec![step_modal(&step)]
            } else {
                f.stage = IssueCreateStage::Confirm;
                let title = f.inputs.get("title").cloned().unwrap_or_default();
                let body = f.inputs.get("body").cloned().unwrap_or_default();
                let labels = split_csv(f.inputs.get("labels").map(|s| s.as_str()).unwrap_or(""));
                let assignees =
                    split_csv(f.inputs.get("assignees").map(|s| s.as_str()).unwrap_or(""));
                let mut target = vec![format!("title: {title}")];
                if !body.trim().is_empty() {
                    target.push(format!(
                        "body: {}",
                        body.trim().chars().take(120).collect::<String>()
                    ));
                }
                if !labels.is_empty() {
                    target.push(format!("labels: {}", labels.join(", ")));
                }
                if !assignees.is_empty() {
                    target.push(format!("assignees: {}", assignees.join(", ")));
                }
                target.push(format!(
                    "repo: {}",
                    forge
                        .repo_override
                        .clone()
                        .unwrap_or_else(|| "(pane repo)".to_string())
                ));
                target.push(format!(
                    "pane: {}",
                    forge.pane_id.clone().unwrap_or_else(|| "?".into())
                ));
                target.push(format!("target: {target_label}"));
                vec![FlowAction::PushConfirm(ConfirmSpec {
                    title: "Create issue?".to_string(),
                    target,
                    consequence: "creates an issue on the forge (visible to collaborators)"
                        .to_string(),
                    confirm_label: "Create issue".to_string(),
                    cancel_label: "Cancel".to_string(),
                    danger: false,
                })]
            }
        }
        IssueCreateStage::Cli => {
            let title = f.inputs.get("title").cloned().unwrap_or_default();
            let body = f.inputs.get("body").cloned().unwrap_or_default();
            let labels = split_csv(f.inputs.get("labels").map(|s| s.as_str()).unwrap_or(""));
            let assignees = split_csv(f.inputs.get("assignees").map(|s| s.as_str()).unwrap_or(""));
            let mut flags = vec!["--title".to_string(), title];
            if !body.trim().is_empty() {
                flags.extend(["--body".to_string(), body.trim().to_string()]);
            }
            for l in &labels {
                flags.extend(["--label".to_string(), l.clone()]);
            }
            for a in &assignees {
                flags.extend(["--assignee".to_string(), a.clone()]);
            }
            match forge_args(forge, "issue", "create", &[], &flags) {
                Some(args) => vec![FlowAction::RunCli {
                    label: "issue create".to_string(),
                    args,
                    timeout_ms: OP_TIMEOUT_MS,
                }],
                None => vec![FlowAction::ClearFlow],
            }
        }
        _ => Vec::new(),
    }
}

fn issue_create_on_cli(
    f: &mut IssueCreateFlow,
    result: Result<Value, CliError>,
) -> Vec<FlowAction> {
    match result {
        Ok(payload) => {
            let url = jstr(payload.get("url"));
            let number = num(payload.get("number")).map(|n| n as i64);
            let _ = f;
            vec![
                FlowAction::SetStatus(format!(
                    "issue created{}{}",
                    number.map(|n| format!(" #{n}")).unwrap_or_default(),
                    url.map(|u| format!(" — {u}")).unwrap_or_default()
                )),
                FlowAction::ClearFlow,
                FlowAction::ReloadLists,
            ]
            .into_iter()
            .chain(number.map(FlowAction::OpenIssue))
            .collect()
        }
        Err(err) => vec![
            FlowAction::SetStatus(format!("{}: {}", err.kind, err.message)),
            FlowAction::ClearFlow,
        ],
    }
}

