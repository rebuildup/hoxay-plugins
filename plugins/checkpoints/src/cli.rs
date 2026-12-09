//! rebuildup.checkpoints CLI — hidden-ref checkpoint contract
//! (`herdr-plugins.checkpoints/v1`) for agents and external clients.
//! Rust port of `plugins/checkpoints/src/cli.ts`.
//!
//! Single JSON document on stdout; diagnostics on stderr.
//! Exit 0 success, 1 handled error, 2 usage.
//!
//! Repo targeting: `create`/`list --repo` accept `--repo PATH`; `create`
//! otherwise resolves a pane (positional arg, HERDR_PANE_ID, or
//! HERDR_PLUGIN_CONTEXT_JSON.focused_pane_id) through the herdr session
//! snapshot — the same path rebuildup.git uses. `plan`/`restore` default
//! to the checkpoint's recorded repo; `--repo PATH` may select another
//! worktree of the same repository (shared git common dir).
//!
//! `restore` always captures a `pre-restore` checkpoint first, refuses
//! shared worktrees (>=2 live panes under the repo root) and unreachable
//! sessions unless `--force`, then runs `git restore --source
//! --worktree --staged` + bounded `git clean -fd` + post-verify (see
//! restore.rs).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;

use chrono::Utc;
use hoxay_herdr_client::commands::{self, CallOptions, CommandError};
use hoxay_herdr_client::dirs::plugin_dirs;
use hoxay_herdr_client::snapshot::{PaneInfo, SessionSnapshot};
use hoxay_herdr_client::target::TargetResolutionError;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::auto::{drain_pending_captures, report_is_empty, AutoCaptureReport};
use crate::capture::{
    canonical_repo_root, capture_checkpoint, delete_ref, diff_revs, list_checkpoint_refs,
    new_group_id, resolve_checkpoint_repo, show_commit, verify_ref, CaptureOptions, CheckpointError,
    DomainError, ResolvedRepo,
};
use crate::git::{self, GitOptions};
use crate::restore::{panes_sharing_repo, plan_restore, restore_worktree};
use crate::state::{
    entry_json, load_state, now_iso, parse_iso_ms, session_key_for, update_state, CheckpointEntry,
    CheckpointsState, PLUGIN_ID,
};

const CONTRACT: &str = "herdr-plugins.checkpoints/v1";
const PLUGIN_VERSION: &str = "0.4.0";
const DEFAULT_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_DIFF_MAX_BYTES: u64 = 256 * 1024;
const DEFAULT_SHOW_MAX_BYTES: u64 = 64 * 1024;
const DEFAULT_LIST_LIMIT: usize = 100;
const MAX_LIST_LIMIT: usize = 1000;
const DEFAULT_GC_MAX_COUNT: usize = 50;
const DEFAULT_GC_MAX_AGE_DAYS: u64 = 30;
const DEFAULT_PRE_RESTORE_PROTECT_DAYS: u64 = 7;
const DAY_MS: f64 = 86_400_000.0;

// --- CLI failure surface ---------------------------------------------------------

/// Structured CLI failure — the in-process equivalent of the TS
/// `fail()`/domain-error stderr envelope. `exit_code` 2 renders
/// `code:"usage"`; `kind`/`extra` map onto the error object verbatim.
#[derive(Debug)]
pub struct CliFailure {
    pub message: String,
    pub exit_code: i32,
    pub kind: Option<String>,
    pub extra: Option<Map<String, Value>>,
}

impl CliFailure {
    fn new(message: impl Into<String>, exit_code: i32) -> Self {
        CliFailure {
            message: message.into(),
            exit_code,
            kind: None,
            extra: None,
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        CliFailure::new(message, 2)
    }

    /// TS `fail` document:
    /// `{contract, ok:false, error:{code,message,kind?,...extra}}`.
    pub fn error_doc(&self) -> Value {
        let mut error = Map::new();
        error.insert(
            "code".to_string(),
            json!(if self.exit_code == 2 { "usage" } else { "error" }),
        );
        error.insert("message".to_string(), json!(self.message));
        if let Some(kind) = &self.kind {
            error.insert("kind".to_string(), json!(kind));
        }
        if let Some(extra) = &self.extra {
            for (k, v) in extra {
                error.insert(k.clone(), v.clone());
            }
        }
        json!({ "contract": CONTRACT, "ok": false, "error": Value::Object(error) })
    }
}

impl std::fmt::Display for CliFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for CliFailure {}

fn fail(message: impl Into<String>, code: i32, kind: Option<String>, extra: Option<Map<String, Value>>) -> CliFailure {
    let mut f = CliFailure::new(message, code);
    f.kind = kind;
    f.extra = extra;
    f
}

fn fail2(message: impl Into<String>) -> CliFailure {
    CliFailure::usage(message)
}

/// Exit-1 tail for gc/prune when NO repo could be evaluated (every
/// wanted repo unreachable). The stdout payload already reports
/// ok:false; this mirrors the save/restore-group partial-failure
/// convention of a structured stderr error + non-zero exit.
fn unreachable_error_doc(
    command: &str,
    unreachable: &[UnreachableRepo],
) -> Value {
    let detail = unreachable
        .iter()
        .map(|u| format!("{} ({}: {})", u.repo_root, u.kind, u.message))
        .collect::<Vec<_>>()
        .join("; ");
    json!({
        "contract": CONTRACT,
        "ok": false,
        "error": {
            "code": "error",
            "message": format!("{command}: no repository could be evaluated — {detail}"),
            "kind": "unreachable_repos",
        }
    })
}

// --- options --------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CliOptions {
    pub command: String,
    pub args: Vec<String>,
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
    /// `--no-drain`: skip the lazy pending-capture drain for this
    /// invocation. Read-only surfaces (the TUI, contract tui-v1 §5.1 /
    /// ADR-0033 §3.1) pass it so opening a view never mutates state;
    /// pending marks are left untouched for a later explicit drain.
    pub no_drain: bool,
}

fn parse_args(argv: &[String]) -> CliOptions {
    let mut args: Vec<String> = argv.to_vec();
    let command = if args.is_empty() {
        "help".to_string()
    } else {
        args.remove(0)
    };
    let mut options = CliOptions {
        command,
        args: Vec::new(),
        session: None,
        socket_path: None,
        timeout_ms: None,
        no_drain: false,
    };
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--session" => {
                i += 1;
                options.session = args.get(i).cloned();
            }
            "--socket" => {
                i += 1;
                options.socket_path = args.get(i).cloned();
            }
            "--timeout" => {
                i += 1;
                if let Some(raw) = args.get(i) {
                    if let Ok(value) = raw.parse::<f64>() {
                        if value.is_finite() && value > 0.0 {
                            options.timeout_ms = Some(value as u64);
                        }
                    }
                }
            }
            "--no-drain" => options.no_drain = true,
            _ => rest.push(arg.clone()),
        }
        i += 1;
    }
    options.args = rest;
    options
}

// --- shared helpers -------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct PluginConfig {
    timeout_ms: Option<u64>,
    diff_max_bytes: Option<u64>,
    show_max_bytes: Option<u64>,
    gc_max_count: Option<usize>,
    gc_max_age_days: Option<u64>,
    pre_restore_protect_days: Option<u64>,
}

fn positive_config(value: Option<&Value>) -> Option<u64> {
    value
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v as u64)
}

fn load_config() -> PluginConfig {
    let file = plugin_dirs(PLUGIN_ID, None, None)
        .config_dir
        .join("config.json");
    let Ok(raw) = fs::read_to_string(&file) else {
        return PluginConfig::default();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return PluginConfig::default();
    };
    let get = |key: &str| parsed.get(key);
    PluginConfig {
        timeout_ms: positive_config(get("timeoutMs")),
        diff_max_bytes: positive_config(get("diffMaxBytes")),
        show_max_bytes: positive_config(get("showMaxBytes")),
        gc_max_count: positive_config(get("gcMaxCount")).map(|v| v as usize),
        gc_max_age_days: positive_config(get("gcMaxAgeDays")),
        pre_restore_protect_days: positive_config(get("preRestoreProtectDays")),
    }
}

fn effective_timeout_ms(options: &CliOptions, config: &PluginConfig) -> u64 {
    options
        .timeout_ms
        .or(config.timeout_ms)
        .unwrap_or(DEFAULT_TIMEOUT_MS)
}

fn call_options(options: &CliOptions) -> CallOptions {
    CallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: options.timeout_ms,
        mutation: false,
    }
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let index = args.iter().position(|a| a == name)?;
    args.get(index + 1).cloned()
}

/// All values of a repeatable flag (`--repo` may appear several times).
fn flag_values(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == name {
            if let Some(value) = args.get(i + 1) {
                out.push(value.clone());
                i += 1;
            }
        }
        i += 1;
    }
    out
}

/// Positional args, skipping flag values.
fn positionals(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if value_flags.contains(&arg.as_str()) {
            // Skip the flag AND its value (TS `i += 1` inside the branch
            // plus the for-loop increment).
            i += 2;
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

/// Tolerant parse of `HERDR_PLUGIN_CONTEXT_JSON` (never fails).
fn invocation_context() -> Map<String, Value> {
    let Ok(raw) = std::env::var("HERDR_PLUGIN_CONTEXT_JSON") else {
        return Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    }
}

fn focused_pane_id() -> Option<String> {
    invocation_context()
        .get("focused_pane_id")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn find_pane<'a>(snapshot: &'a SessionSnapshot, pane_id: &str) -> Result<&'a PaneInfo, CliFailure> {
    snapshot
        .panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .ok_or_else(|| fail(format!("pane not found in session snapshot: {pane_id}"), 1, Some("pane_not_found".to_string()), None))
}

fn pane_cwd(pane: &PaneInfo) -> Result<String, CliFailure> {
    pane.cwd
        .clone()
        .or_else(|| {
            pane.extra
                .get("foreground_cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|c| !c.is_empty())
        .ok_or_else(|| {
            fail(
                format!("pane has no cwd in session snapshot: {}", pane.pane_id),
                1,
                Some("no_pane_cwd".to_string()),
                None,
            )
        })
}

fn git_fail(err: DomainError) -> CliFailure {
    let extra = match &err {
        DomainError::Checkpoint(e) => e.extra.clone(),
        DomainError::Git(_) => None,
    };
    fail(err.message().to_string(), 1, Some(err.kind().to_string()), extra)
}

fn socket_fail(err: CommandError) -> CliFailure {
    match err {
        CommandError::Target(e) => target_fail(e),
        CommandError::Client(e) => fail(e.to_string(), 1, None, None),
    }
}

fn target_fail(err: TargetResolutionError) -> CliFailure {
    // usage-marked target errors are CLI-value problems (exit 2);
    // ambient conflicts and missing mutation targets are exit 1.
    fail(err.message.clone(), if err.usage { 2 } else { 1 }, Some(err.code.as_str().to_string()), None)
}

fn state_fail(err: crate::state::StateError) -> CliFailure {
    fail(err.to_string(), 1, None, None)
}

fn diff_max_bytes_arg(args: &[String]) -> Result<Option<u64>, CliFailure> {
    let Some(raw) = flag_value(args, "--max-bytes") else {
        return Ok(None);
    };
    let value = raw.parse::<f64>().unwrap_or(f64::NAN);
    if !value.is_finite() || value <= 0.0 {
        return Err(fail2(format!("invalid --max-bytes: {raw}")));
    }
    Ok(Some(value as u64))
}

fn positive_flag(args: &[String], name: &str) -> Result<Option<u64>, CliFailure> {
    let Some(raw) = flag_value(args, name) else {
        return Ok(None);
    };
    let value = raw.parse::<f64>().unwrap_or(f64::NAN);
    if !value.is_finite() || value <= 0.0 {
        return Err(fail2(format!("invalid {name}: {raw}")));
    }
    Ok(Some(value as u64))
}

fn git_options_for(options: &CliOptions, config: &PluginConfig) -> GitOptions {
    GitOptions {
        timeout_ms: Some(effective_timeout_ms(options, config)),
        ..Default::default()
    }
}

// --- per-invocation state ---------------------------------------------------------

struct Cli {
    options: CliOptions,
    /// Lazy auto-capture drain report for the current invocation, merged
    /// into the emitted payload as `auto_captures` when non-empty. Set by
    /// `drain_auto` at the top of every state-touching command;
    /// `capability` and `help` never drain.
    auto_report: Option<AutoCaptureReport>,
}

impl Cli {
    /// Merge the drain report into the payload (TS `emit`).
    fn emit_payload(&self, payload: Value) -> Value {
        let Some(report) = &self.auto_report else {
            return payload;
        };
        if report_is_empty(report) {
            return payload;
        }
        let mut map = payload.as_object().cloned().unwrap_or_default();
        map.insert(
            "auto_captures".to_string(),
            crate::auto::report_json(report),
        );
        Value::Object(map)
    }

    /// Drain capture-pending marks left by the agent-status event hook.
    /// Best-effort by contract: an unreachable session or per-pane
    /// capture failure never fails the command — outcomes land in
    /// `auto_captures`.
    fn drain_auto(&mut self, config: &PluginConfig) -> Result<(), CliFailure> {
        if self.options.no_drain {
            return Ok(());
        }
        let timeout = effective_timeout_ms(&self.options, config);
        let report = drain_pending_captures(&call_options(&self.options), Some(timeout))
            .map_err(|e| match e {
                crate::auto::DrainError::Target(t) => target_fail(t),
                crate::auto::DrainError::State(s) => state_fail(s),
            })?;
        self.auto_report = Some(report);
        Ok(())
    }
}

// --- commands ---------------------------------------------------------------------

/// Resolve the target repo for `create`: explicit `--repo PATH` wins and
/// never touches the herdr session; otherwise a pane id (positional,
/// HERDR_PANE_ID, or plugin context) resolves through the session
/// snapshot exactly like rebuildup.git.
fn resolve_create_repo(
    cli: &Cli,
    config: &PluginConfig,
) -> Result<(ResolvedRepo, Option<String>), CliFailure> {
    let value_flags = ["--repo", "--label"];
    let repo_flag = flag_value(&cli.options.args, "--repo");
    if let Some(repo_flag) = repo_flag {
        if repo_flag.starts_with('-') {
            return Err(fail2("invalid --repo value"));
        }
        if !positionals(&cli.options.args, &value_flags).is_empty() {
            return Err(fail2("--repo and a pane id are mutually exclusive"));
        }
        let git_options = git_options_for(&cli.options, config);
        return resolve_checkpoint_repo(&repo_flag, &git_options)
            .map(|resolved| (resolved, None))
            .map_err(git_fail);
    }

    let explicit = positionals(&cli.options.args, &value_flags)
        .into_iter()
        .next()
        .or_else(|| std::env::var("HERDR_PANE_ID").ok().filter(|v| !v.is_empty()))
        .or_else(focused_pane_id);
    let Some(explicit) = explicit else {
        return Err(fail2(
            "repo target required: pass --repo PATH or a pane id (HERDR_PANE_ID/context)",
        ));
    };
    let snapshot = commands::session_snapshot(&call_options(&cli.options)).map_err(socket_fail)?;
    let pane = find_pane(&snapshot, &explicit)?;
    let cwd = pane_cwd(pane)?;
    let git_options = git_options_for(&cli.options, config);
    resolve_checkpoint_repo(&cwd, &git_options)
        .map(|resolved| (resolved, Some(explicit)))
        .map_err(git_fail)
}

fn cmd_create(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let (resolved, pane_id) = resolve_create_repo(cli, config)?;

    let label_flag = flag_value(&cli.options.args, "--label");
    if label_flag.as_deref().map(|v| v.starts_with('-')).unwrap_or(false) {
        return Err(fail2("invalid --label value"));
    }
    // `--auto` marks the entry as plugin/agent-initiated rather than an
    // explicit user `create` — same `kind` namespace the lazy work-unit
    // drain uses.
    let auto_kind = cli.options.args.iter().any(|a| a == "--auto");

    // An explicit create supersedes any pending auto-capture for the same
    // pane: capturing twice would record two identical work units.
    if let Some(pane_id) = &pane_id {
        let session_key = session_key_for(
            cli.options.session.as_deref(),
            cli.options.socket_path.as_deref(),
        )
        .map_err(target_fail)?;
        update_state(|state| {
            if let Some(sessions) = state.auto.as_mut() {
                if let Some(entries) = sessions.get_mut(&session_key) {
                    if let Some(pane_state) = entries.get_mut(pane_id) {
                        pane_state.pending = None;
                    }
                }
            }
        })
        .map_err(state_fail)?;
    }
    cli.drain_auto(config)?;

    let timeout = effective_timeout_ms(&cli.options, config);
    let entry = capture_checkpoint(
        &resolved,
        &CaptureOptions {
            timeout_ms: Some(timeout),
            label: label_flag,
            kind: Some(if auto_kind { "auto" } else { "manual" }.to_string()),
            ..Default::default()
        },
    )
    .map_err(git_fail)?;

    let checkpoint_count = update_state(|state| {
        state.checkpoints.insert(entry.id.clone(), entry.clone());
        state
            .checkpoints
            .values()
            .filter(|other| other.repo_root == resolved.root)
            .count()
    })
    .map_err(state_fail)?;

    // Project display-only metadata tokens for pane-targeted creates.
    if let Some(pane_id) = &pane_id {
        let mut tokens: BTreeMap<String, Option<String>> = BTreeMap::new();
        tokens.insert("checkpoint_latest".to_string(), Some(entry.id.clone()));
        tokens.insert(
            "checkpoint_count".to_string(),
            Some(checkpoint_count.to_string()),
        );
        let mut meta = call_options(&cli.options);
        meta.timeout_ms = cli.options.timeout_ms;
        let _ = commands::report_pane_metadata_as(pane_id, &tokens, PLUGIN_ID, None, &meta);
        // Display-only projection; never fail the capture for it.
    }

    let mut warnings: Vec<String> = Vec::new();
    if let Some(submodules) = &entry.submodules {
        if !submodules.is_empty() {
            warnings.push(format!(
                "submodule gitlinks recorded ({}); submodule worktree changes are not captured",
                submodules.len()
            ));
        }
    }

    Ok(json!({
        "contract": CONTRACT,
        "command": "create",
        "ok": true,
        "pane_id": pane_id,
        "repo_root": resolved.root,
        "checkpoint": entry_json(&entry),
        "warnings": warnings,
        "generated_at": now_iso(),
    }))
}

fn sort_entries(entries: &mut [CheckpointEntry]) {
    entries.sort_by(|a, b| b.created_at.cmp(&a.created_at));
}

fn cmd_list(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_auto(config)?;
    let value_flags = ["--repo", "--limit", "--group"];
    let pos = positionals(&cli.options.args, &value_flags);
    if !pos.is_empty() {
        return Err(fail2("list takes no positional arguments"));
    }

    let mut repo_root: Option<String> = None;
    if let Some(repo_flag) = flag_value(&cli.options.args, "--repo") {
        if repo_flag.starts_with('-') {
            return Err(fail2("invalid --repo value"));
        }
        let git_options = git_options_for(&cli.options, config);
        let info = git::resolve_repo(&repo_flag, &git_options).map_err(|e| git_fail(DomainError::Git(e)))?;
        repo_root = Some(canonical_repo_root(&info.root).map_err(git_fail)?);
    }

    let mut limit = DEFAULT_LIST_LIMIT;
    if let Some(limit_raw) = flag_value(&cli.options.args, "--limit") {
        let value = limit_raw.parse::<f64>().unwrap_or(f64::NAN);
        if !value.is_finite() || value.fract() != 0.0 || value < 1.0 || value > MAX_LIST_LIMIT as f64 {
            return Err(fail2(format!("invalid --limit: {limit_raw}")));
        }
        limit = value as usize;
    }

    let state = load_state().map_err(state_fail)?;
    let mut entries: Vec<CheckpointEntry> = state.checkpoints.values().cloned().collect();
    if let Some(root) = &repo_root {
        entries.retain(|e| &e.repo_root == root);
    }
    let group_flag = flag_value(&cli.options.args, "--group");
    if let Some(group_flag) = &group_flag {
        if group_flag.starts_with('-') {
            return Err(fail2("invalid --group value"));
        }
        entries.retain(|e| e.group_id.as_deref() == Some(group_flag.as_str()));
    }
    sort_entries(&mut entries);
    let total = entries.len();
    let page: Vec<CheckpointEntry> = entries.into_iter().take(limit).collect();
    let truncated = total > page.len();

    Ok(json!({
        "contract": CONTRACT,
        "command": "list",
        "repo_root": repo_root,
        "group": group_flag,
        "count": page.len(),
        "total": total,
        "truncated": truncated,
        "checkpoints": page.iter().map(entry_json).collect::<Vec<_>>(),
        "generated_at": now_iso(),
    }))
}

fn lookup_entry(id: &str) -> Result<CheckpointEntry, CliFailure> {
    let state = load_state().map_err(state_fail)?;
    state
        .checkpoints
        .get(id)
        .cloned()
        .ok_or_else(|| {
            fail(
                format!("no checkpoint with id: {id}"),
                1,
                Some("unknown_checkpoint".to_string()),
                None,
            )
        })
}

fn cmd_show(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_auto(config)?;
    let pos = positionals(&cli.options.args, &["--max-bytes"]);
    if pos.len() != 1 {
        return Err(fail2("show requires exactly one checkpoint id"));
    }
    let id = &pos[0];
    if id.starts_with('-') {
        return Err(fail2(format!("invalid checkpoint id: {id}")));
    }

    let entry = lookup_entry(id)?;

    // The repo may be gone or moved; that is reported, never hidden.
    let timeout = effective_timeout_ms(&cli.options, config);
    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };
    let info = git::resolve_repo(&entry.repo_root, &git_options)
        .map_err(|e| git_fail(DomainError::Git(e)))?;
    let repo_root = info.root;

    let ref_oid = verify_ref(&repo_root, &entry.ref_, &git_options).map_err(git_fail)?;
    let max_bytes = diff_max_bytes_arg(&cli.options.args)?
        .or(config.show_max_bytes)
        .unwrap_or(DEFAULT_SHOW_MAX_BYTES);

    // A missing/broken commit is reported via summary_error; it never
    // fails the command (the state entry is still inspectable).
    let mut summary_options = git_options.clone();
    summary_options.max_bytes = Some(max_bytes as usize);
    let (summary_json, summary_err_json) = match show_commit(&repo_root, &entry.commit, &summary_options) {
        Ok(s) => (
            json!({
                "output": s.stdout,
                "truncated": s.truncated,
                "bytes": s.bytes,
            }),
            Value::Null,
        ),
        Err(DomainError::Git(e)) => (Value::Null, json!(e.message)),
        Err(e) => return Err(git_fail(e)),
    };

    Ok(json!({
        "contract": CONTRACT,
        "command": "show",
        "checkpoint": entry_json(&entry),
        "repo_root": repo_root,
        "ref": { "name": entry.ref_, "exists": ref_oid.is_some(), "oid": ref_oid },
        "summary": summary_json,
        "summary_error": summary_err_json,
        "generated_at": now_iso(),
    }))
}

#[derive(Clone)]
enum DiffSide {
    Head,
    Checkpoint { id: String, entry: Box<CheckpointEntry> },
}

fn parse_diff_side(
    arg: &str,
    state: &CheckpointsState,
) -> Result<DiffSide, DomainError> {
    if arg == "HEAD" {
        return Ok(DiffSide::Head);
    }
    if arg.starts_with('-') {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "usage",
            format!("invalid diff side (option-like rejected): {arg}"),
        )));
    }
    state
        .checkpoints
        .get(arg)
        .cloned()
        .map(|entry| DiffSide::Checkpoint {
            id: arg.to_string(),
            entry: Box::new(entry),
        })
        .ok_or_else(|| {
            DomainError::Checkpoint(CheckpointError::new(
                "unknown_checkpoint",
                format!("no checkpoint with id: {arg}"),
            ))
        })
}

fn cmd_diff(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_auto(config)?;
    let value_flags = ["--max-bytes"];
    let pos = positionals(&cli.options.args, &value_flags);
    if pos.len() != 2 {
        return Err(fail2(
            "diff requires exactly two sides: <checkpoint-id|HEAD> <checkpoint-id|HEAD>",
        ));
    }
    let arg_a = &pos[0];
    let arg_b = &pos[1];

    let state = load_state().map_err(state_fail)?;
    let side_a = parse_diff_side(arg_a, &state).map_err(|e| match e {
        DomainError::Checkpoint(c) if c.kind == "usage" => fail2(c.message),
        other => git_fail(other),
    })?;
    let side_b = parse_diff_side(arg_b, &state).map_err(|e| match e {
        DomainError::Checkpoint(c) if c.kind == "usage" => fail2(c.message),
        other => git_fail(other),
    })?;
    if matches!(side_a, DiffSide::Head) && matches!(side_b, DiffSide::Head) {
        return Err(fail2(
            "diff requires at least one checkpoint id (HEAD vs HEAD is meaningless)",
        ));
    }

    // Both checkpoint sides must live in the same repository; a HEAD side
    // adopts the other side's repo.
    let checkpoint_sides: Vec<&CheckpointEntry> = [&side_a, &side_b]
        .iter()
        .filter_map(|s| match s {
            DiffSide::Checkpoint { entry, .. } => Some(entry.as_ref()),
            DiffSide::Head => None,
        })
        .collect();
    let Some(first) = checkpoint_sides.first() else {
        return Err(fail2("diff requires at least one checkpoint id"));
    };
    let repo_root = first.repo_root.clone();
    for side in &checkpoint_sides {
        if side.repo_root != repo_root {
            return Err(fail(
                format!("diff sides belong to different repositories: {arg_a} vs {arg_b}"),
                1,
                Some("cross_repo".to_string()),
                None,
            ));
        }
    }

    let timeout = effective_timeout_ms(&cli.options, config);
    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };
    let info = git::resolve_repo(&repo_root, &git_options)
        .map_err(|e| git_fail(DomainError::Git(e)))?;
    let repo_root_resolved = info.root;

    let rev_of = |side: &DiffSide| -> String {
        match side {
            DiffSide::Head => "HEAD".to_string(),
            DiffSide::Checkpoint { entry, .. } => entry.ref_.clone(),
        }
    };
    let max_bytes = diff_max_bytes_arg(&cli.options.args)?
        .or(config.diff_max_bytes)
        .unwrap_or(DEFAULT_DIFF_MAX_BYTES);

    let mut bounded = git_options.clone();
    bounded.max_bytes = Some(max_bytes as usize);
    let result = diff_revs(&repo_root_resolved, &rev_of(&side_a), &rev_of(&side_b), &bounded)
        .map_err(git_fail)?;

    let describe = |side: &DiffSide| -> Value {
        match side {
            DiffSide::Head => json!({ "kind": "head", "rev": "HEAD" }),
            DiffSide::Checkpoint { id, entry } => json!({
                "kind": "checkpoint",
                "id": id,
                "rev": entry.ref_,
                "commit": entry.commit,
            }),
        }
    };

    Ok(json!({
        "contract": CONTRACT,
        "command": "diff",
        "repo_root": repo_root_resolved,
        "a": describe(&side_a),
        "b": describe(&side_b),
        "patch": result.stdout,
        "truncated": result.truncated,
        "bytes": result.bytes,
        "generated_at": now_iso(),
    }))
}

fn cmd_delete(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_auto(config)?;
    let pos = positionals(&cli.options.args, &[]);
    if pos.len() != 1 {
        return Err(fail2("delete requires exactly one checkpoint id"));
    }
    let id = &pos[0];
    if id.starts_with('-') {
        return Err(fail2(format!("invalid checkpoint id: {id}")));
    }

    let entry = lookup_entry(id)?;
    let timeout = effective_timeout_ms(&cli.options, config);
    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };

    // Ref deletion is best-effort against the live repo: when the repo is
    // gone the state record is still removed (it is the only index left)
    // and the payload reports ref_existed:false plus a warning.
    let mut warnings: Vec<String> = Vec::new();
    let mut ref_existed = false;
    match git::resolve_repo(&entry.repo_root, &git_options) {
        Ok(info) => match delete_ref(&info.root, &entry.ref_, &git_options) {
            Ok(existed) => ref_existed = existed,
            Err(e) => warnings.push(format!("ref deletion skipped: {}", e.message())),
        },
        Err(e) => warnings.push(format!("ref deletion skipped: {}", e.message)),
    }

    update_state(|state| {
        state.checkpoints.shift_remove(id);
    })
    .map_err(state_fail)?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "delete",
        "ok": true,
        "id": id,
        "ref": entry.ref_,
        "ref_existed": ref_existed,
        "warnings": warnings,
        "generated_at": now_iso(),
    }))
}

///
/// Resolve which worktree `plan`/`restore` operate on. Default is the
/// checkpoint's recorded `repo_root`; `--repo PATH` may select another
/// worktree of the SAME repository (shared git common dir / object
/// store), which is the only cross-checkout case checkpoint commits can
/// meaningfully restore into. Anything else is `repo_mismatch`.
fn resolve_target_repo(
    cli: &Cli,
    entry: &CheckpointEntry,
    config: &PluginConfig,
    repo_flag: Option<&str>,
) -> Result<ResolvedRepo, DomainError> {
    let timeout = effective_timeout_ms(&cli.options, config);
    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };
    let Some(repo_flag) = repo_flag else {
        return resolve_checkpoint_repo(&entry.repo_root, &git_options);
    };
    if repo_flag.starts_with('-') {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "usage",
            "invalid --repo value",
        )));
    }
    let resolved = resolve_checkpoint_repo(repo_flag, &git_options)?;
    let entry_repo = git::resolve_repo(&entry.repo_root, &git_options)?;
    let target_common = fs::canonicalize(&resolved.info.git_common_dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| resolved.info.git_common_dir.clone());
    let entry_common = fs::canonicalize(&entry_repo.git_common_dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| entry_repo.git_common_dir.clone());
    if target_common != entry_common {
        return Err(DomainError::Checkpoint(CheckpointError::new(
            "repo_mismatch",
            format!(
                "--repo {repo_flag} belongs to a different repository than checkpoint {} \
                 (git common dir {target_common} != {entry_common})",
                entry.id
            ),
        )));
    }
    Ok(resolved)
}

fn checkpoint_id_arg(cli: &Cli, command: &str) -> Result<String, CliFailure> {
    let pos = positionals(&cli.options.args, &["--repo"]);
    if pos.len() != 1 {
        return Err(fail2(format!("{command} requires exactly one checkpoint id")));
    }
    let id = &pos[0];
    if id.starts_with('-') {
        return Err(fail2(format!("invalid checkpoint id: {id}")));
    }
    Ok(id.clone())
}

fn cmd_plan(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_auto(config)?;
    let id = checkpoint_id_arg(cli, "plan")?;
    let entry = lookup_entry(&id)?;
    let repo_flag = flag_value(&cli.options.args, "--repo");
    let resolved = resolve_target_repo(cli, &entry, config, repo_flag.as_deref())
        .map_err(|e| match e {
            DomainError::Checkpoint(c) if c.kind == "usage" => fail2(c.message),
            other => git_fail(other),
        })?;
    let timeout = effective_timeout_ms(&cli.options, config);
    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };

    // Plan against the live ref when it exists, else the recorded commit —
    // plan is advisory and never mutates, so a missing ref is a warning.
    let mut warnings: Vec<String> = Vec::new();
    let ref_oid = verify_ref(&resolved.root, &entry.ref_, &git_options).map_err(git_fail)?;
    let commit = ref_oid.clone().unwrap_or_else(|| entry.commit.clone());
    if ref_oid.is_none() {
        warnings.push(format!(
            "checkpoint ref {} is missing; planning against recorded commit",
            entry.ref_
        ));
    }
    if let Some(submodules) = &entry.submodules {
        if !submodules.is_empty() {
            warnings.push(format!(
                "checkpoint recorded {} submodule gitlink(s); \
                 restore covers the root repo only, submodule worktrees are not restored",
                submodules.len()
            ));
        }
    }

    let plan = plan_restore(&resolved.root, &commit, &git_options).map_err(git_fail)?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "plan",
        "checkpoint": entry_json(&entry),
        "repo_root": resolved.root,
        "commit": commit,
        "ref": { "name": entry.ref_, "exists": ref_oid.is_some(), "oid": ref_oid },
        "plan": {
            "files_to_change": plan.files_to_change,
            "untracked_to_delete": plan.untracked_to_delete,
            "already_matches": plan.already_matches,
        },
        "warnings": warnings,
        "generated_at": now_iso(),
    }))
}

///
/// Shared-worktree isolation for `restore`: count live panes whose cwd is
/// the target root or nested under it. Two or more sharing panes means
/// another agent/user could be mid-edit — refuse unless `--force`.
/// An unreachable session cannot prove isolation, so it refuses too
/// (safer default; documented in the contract).
fn assert_restore_isolation(
    cli: &Cli,
    repo_root: &str,
    force: bool,
) -> Result<(String, Vec<String>), DomainError> {
    if force {
        return Ok(("forced".to_string(), Vec::new()));
    }
    let mut call = call_options(&cli.options);
    call.timeout_ms = cli.options.timeout_ms;
    let snapshot = commands::session_snapshot(&call).map_err(|e| {
        let detail = e.to_string();
        DomainError::Checkpoint(CheckpointError::new(
            "session_unreachable",
            format!(
                "cannot verify worktree isolation: herdr session unreachable ({detail}). \
                 Pass --force to restore anyway."
            ),
        ))
    })?;
    let sharing = panes_sharing_repo(&snapshot.panes, repo_root);
    if sharing.len() >= 2 {
        return Err(DomainError::Checkpoint(
            CheckpointError::new(
                "shared_worktree",
                format!(
                    "refusing to restore: {} live panes share worktree {} \
                     ({}). Restore would race their edits; pass --force to override.",
                    sharing.len(),
                    repo_root,
                    sharing.join(", ")
                ),
            )
            .with_extra({
                let mut m = Map::new();
                m.insert(
                    "panes".to_string(),
                    Value::Array(sharing.iter().map(|p| json!(p)).collect()),
                );
                m
            }),
        ));
    }
    Ok((
        if sharing.len() == 1 {
            "single_pane".to_string()
        } else {
            "no_panes".to_string()
        },
        sharing,
    ))
}

#[derive(Clone, serde::Serialize)]
struct PreRestoreRef {
    id: String,
    ref_: String,
    commit: String,
    label: Option<String>,
}

fn pre_restore_ref(entry: &CheckpointEntry) -> PreRestoreRef {
    PreRestoreRef {
        id: entry.id.clone(),
        ref_: entry.ref_.clone(),
        commit: entry.commit.clone(),
        label: entry.label.clone(),
    }
}

enum RestoreAttempt {
    Ok {
        id: String,
        repo_root: String,
        entry: Box<CheckpointEntry>,
        restored_commit: String,
        pre_restore: PreRestoreRef,
        isolation: String,
        sharing_panes: Vec<String>,
        clean_passes: usize,
        warnings: Vec<String>,
    },
    Fail {
        id: String,
        repo_root: String,
        kind: String,
        message: String,
        extra: Option<Map<String, Value>>,
        pre_restore: Option<PreRestoreRef>,
    },
}

fn attempt_fail(
    entry: &CheckpointEntry,
    repo_root: &str,
    err: DomainError,
    pre_entry: Option<&CheckpointEntry>,
) -> RestoreAttempt {
    let extra = match &err {
        DomainError::Checkpoint(e) => e.extra.clone(),
        DomainError::Git(_) => None,
    };
    let mut message = err.message().to_string();
    if let Some(pre) = pre_entry {
        message = format!(
            "{} — the worktree may be partially restored; \
             pre-restore checkpoint {} preserves the previous state \
             (restore it with: checkpoints restore {})",
            message, pre.id, pre.id
        );
    }
    RestoreAttempt::Fail {
        id: entry.id.clone(),
        repo_root: repo_root.to_string(),
        kind: err.kind().to_string(),
        message,
        extra,
        pre_restore: pre_entry.map(pre_restore_ref),
    }
}

///
/// Run the full restore pipeline for one checkpoint entry. Never exits
/// the process: every handled failure is returned as
/// `RestoreAttempt::Fail` so `restore-group` can continue with the
/// remaining repos and report per-repo status honestly.
/// `repo_flag` is the explicit `--repo` override (`None` for group
/// members, which always restore into their recorded repo).
fn attempt_restore(
    cli: &Cli,
    entry: &CheckpointEntry,
    config: &PluginConfig,
    force: bool,
    repo_flag: Option<&str>,
) -> Result<RestoreAttempt, CliFailure> {
    let timeout = effective_timeout_ms(&cli.options, config);
    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };
    let resolved = match resolve_target_repo(cli, entry, config, repo_flag) {
        Ok(resolved) => resolved,
        Err(err) => return Ok(attempt_fail(entry, &entry.repo_root, err, None)),
    };

    let mut pre_entry: Option<CheckpointEntry> = None;
    let outcome: Result<RestoreAttempt, DomainError> = (|| {
        let ref_oid = verify_ref(&resolved.root, &entry.ref_, &git_options)?;
        let Some(ref_oid) = ref_oid else {
            return Err(DomainError::Checkpoint(CheckpointError::new(
                "checkpoint_ref_missing",
                format!(
                    "checkpoint ref no longer exists: {} (state entry is stale; \
                     the objects may have been gc'd). Nothing was restored.",
                    entry.ref_
                ),
            )));
        };
        let mut warnings: Vec<String> = Vec::new();
        if ref_oid != entry.commit {
            warnings.push(format!(
                "checkpoint ref moved since capture (recorded {}, now {}); \
                 restoring the ref's current target",
                &entry.commit[..entry.commit.len().min(12)],
                &ref_oid[..ref_oid.len().min(12)]
            ));
        }

        let (isolation, sharing) = assert_restore_isolation(cli, &resolved.root, force)
            .map_err(|e| match e {
                DomainError::Checkpoint(c) => DomainError::Checkpoint(c),
                other => other,
            })?;
        if isolation == "forced" {
            warnings.push(
                "restore forced: shared-worktree isolation check bypassed via --force"
                    .to_string(),
            );
        }

        // Mandatory pre-restore checkpoint: persisted BEFORE any mutation
        // so a mid-restore failure always leaves a recoverable ref. If
        // capture fails the restore is refused — nothing has been
        // touched yet.
        let captured_pre = capture_checkpoint(
            &resolved,
            &CaptureOptions {
                timeout_ms: Some(timeout),
                label: Some(format!("pre-restore:{}", entry.id)),
                kind: Some("pre_restore".to_string()),
                ..Default::default()
            },
        )?;
        pre_entry = Some(captured_pre.clone());
        update_state(|state| {
            state.checkpoints.insert(captured_pre.id.clone(), captured_pre.clone());
        })
        .map_err(|e| {
            DomainError::Checkpoint(CheckpointError::new("state_error", e.to_string()))
        })?;

        let result = restore_worktree(&resolved.root, &ref_oid, &git_options)?;

        if let Some(submodules) = &entry.submodules {
            if !submodules.is_empty() {
                warnings.push(format!(
                    "checkpoint recorded {} submodule gitlink(s); \
                     v1 restores the root repo only — submodule worktrees were not restored",
                    submodules.len()
                ));
            }
        }

        Ok(RestoreAttempt::Ok {
            id: entry.id.clone(),
            repo_root: resolved.root.clone(),
            entry: Box::new(entry.clone()),
            restored_commit: ref_oid,
            pre_restore: pre_restore_ref(&captured_pre),
            isolation,
            sharing_panes: sharing,
            clean_passes: result,
            warnings,
        })
    })();

    match outcome {
        Ok(attempt) => Ok(attempt),
        Err(err) => Ok(attempt_fail(
            entry,
            &resolved.root,
            err,
            pre_entry.as_ref(),
        )),
    }
}

fn cmd_restore(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_auto(config)?;
    let force = cli.options.args.iter().any(|a| a == "--force");
    let id = checkpoint_id_arg(cli, "restore")?;
    let entry = lookup_entry(&id)?;
    let repo_flag = flag_value(&cli.options.args, "--repo");

    let attempt = attempt_restore(cli, &entry, config, force, repo_flag.as_deref())?;
    match attempt {
        RestoreAttempt::Ok {
            entry,
            repo_root,
            restored_commit,
            pre_restore,
            isolation,
            sharing_panes,
            clean_passes,
            warnings,
            ..
        } => Ok(json!({
            "contract": CONTRACT,
            "command": "restore",
            "ok": true,
            "checkpoint": entry_json(&entry),
            "repo_root": repo_root,
            "restored_commit": restored_commit,
            "pre_restore": {
                "id": pre_restore.id,
                "ref": pre_restore.ref_,
                "commit": pre_restore.commit,
                "label": pre_restore.label,
            },
            "isolation": isolation,
            "sharing_panes": sharing_panes,
            "clean_passes": clean_passes,
            "warnings": warnings,
            "generated_at": now_iso(),
        })),
        RestoreAttempt::Fail {
            kind,
            message,
            extra,
            pre_restore,
            ..
        } => {
            let mut extra_map = extra.unwrap_or_default();
            if let Some(pre) = pre_restore {
                extra_map.insert("pre_restore_checkpoint_id".to_string(), json!(pre.id));
                extra_map.insert("pre_restore_ref".to_string(), json!(pre.ref_));
                extra_map.insert("pre_restore_commit".to_string(), json!(pre.commit));
            }
            Err(fail(message, 1, Some(kind), Some(extra_map)))
        }
    }
}

///
/// `restore-group <group-id>`: restore every checkpoint captured by one
/// `save` call, one repo at a time. Per-repo status is always reported
/// individually; a partial restore is `ok:false` + exit 1 — never
/// dressed up as a full success. Each member gets its own mandatory
/// pre-restore checkpoint and isolation check.
fn cmd_restore_group(cli: &mut Cli, config: &PluginConfig) -> Result<CliOutput, CliFailure> {
    cli.drain_auto(config)?;
    if flag_value(&cli.options.args, "--repo").is_some() {
        return Err(fail2(
            "restore-group does not accept --repo; members restore into their recorded repos",
        ));
    }
    let pos = positionals(&cli.options.args, &["--repo"]);
    if pos.len() != 1 {
        return Err(fail2("restore-group requires exactly one group id"));
    }
    let group_id = &pos[0];
    if group_id.starts_with('-') {
        return Err(fail2(format!("invalid group id: {group_id}")));
    }

    let state = load_state().map_err(state_fail)?;
    let mut members: Vec<CheckpointEntry> = state
        .checkpoints
        .values()
        .filter(|entry| entry.group_id.as_deref() == Some(group_id.as_str()))
        .cloned()
        .collect();
    members.sort_by(|a, b| {
        a.repo_root
            .cmp(&b.repo_root)
            .then_with(|| a.id.cmp(&b.id))
    });
    if members.is_empty() {
        return Err(git_fail(DomainError::Checkpoint(CheckpointError::new(
            "unknown_group",
            format!("no checkpoint group with id: {group_id}"),
        ))));
    }

    let force = cli.options.args.iter().any(|a| a == "--force");
    let mut results: Vec<Value> = Vec::new();
    for entry in &members {
        let attempt = attempt_restore(cli, entry, config, force, None)?;
        match attempt {
            RestoreAttempt::Ok {
                id,
                repo_root,
                entry,
                restored_commit,
                pre_restore,
                isolation,
                sharing_panes,
                clean_passes,
                warnings,
                ..
            } => results.push(json!({
                "id": id,
                "repo_root": repo_root,
                "ok": true,
                "checkpoint": entry_json(&entry),
                "restored_commit": restored_commit,
                "pre_restore": {
                    "id": pre_restore.id,
                    "ref": pre_restore.ref_,
                    "commit": pre_restore.commit,
                    "label": pre_restore.label,
                },
                "isolation": isolation,
                "sharing_panes": sharing_panes,
                "clean_passes": clean_passes,
                "warnings": warnings,
            })),
            RestoreAttempt::Fail {
                id,
                repo_root,
                kind,
                message,
                extra,
                pre_restore,
            } => {
                let mut error = Map::new();
                error.insert("kind".to_string(), json!(kind));
                error.insert("message".to_string(), json!(message));
                if let Some(extra) = extra {
                    for (k, v) in extra {
                        error.insert(k, v);
                    }
                }
                let mut rec = Map::new();
                rec.insert("id".to_string(), json!(id));
                rec.insert("repo_root".to_string(), json!(repo_root));
                rec.insert("ok".to_string(), json!(false));
                rec.insert("error".to_string(), Value::Object(error));
                if let Some(pre) = pre_restore {
                    rec.insert(
                        "pre_restore".to_string(),
                        json!({
                            "id": pre.id,
                            "ref": pre.ref_,
                            "commit": pre.commit,
                            "label": pre.label,
                        }),
                    );
                }
                results.push(Value::Object(rec));
            }
        }
    }

    let failures = results.iter().filter(|r| r.get("ok").and_then(Value::as_bool) != Some(true)).count();
    let total = results.len();
    let payload = cli.emit_payload(json!({
        "contract": CONTRACT,
        "command": "restore-group",
        "ok": failures == 0,
        "group": group_id,
        "total": total,
        "succeeded": total - failures,
        "failed": failures,
        "results": results,
        "generated_at": now_iso(),
    }));

    if failures > 0 {
        let failed_ids: Vec<String> = results
            .iter()
            .filter(|r| r.get("ok").and_then(Value::as_bool) != Some(true))
            .map(|r| r.get("id").and_then(Value::as_str).unwrap_or("?").to_string())
            .collect();
        let stderr_doc = json!({
            "contract": CONTRACT,
            "ok": false,
            "error": {
                "code": "error",
                "message": format!(
                    "restore-group {}: {} of {} repos failed ({}); succeeded repos were still restored",
                    group_id, failures, total, failed_ids.join(", ")
                ),
                "kind": "partial_restore",
            }
        });
        return Ok(CliOutput {
            payload,
            exit_code: 1,
            stderr_doc: Some(stderr_doc),
        });
    }
    Ok(CliOutput {
        payload,
        exit_code: 0,
        stderr_doc: None,
    })
}

// --- Multi-repo save -------------------------------------------------------

// --- Retention GC ----------------------------------------------------------

struct GcPolicy {
    max_count: usize,
    max_age_days: u64,
    protect_days: u64,
}

fn gc_policy(cli: &Cli, config: &PluginConfig) -> Result<GcPolicy, CliFailure> {
    Ok(GcPolicy {
        max_count: positive_flag(&cli.options.args, "--max-count")?
            .map(|v| v as usize)
            .or(config.gc_max_count)
            .unwrap_or(DEFAULT_GC_MAX_COUNT),
        max_age_days: positive_flag(&cli.options.args, "--max-age-days")?
            .or(config.gc_max_age_days)
            .unwrap_or(DEFAULT_GC_MAX_AGE_DAYS),
        protect_days: positive_flag(&cli.options.args, "--protect-days")?
            .or(config.pre_restore_protect_days)
            .unwrap_or(DEFAULT_PRE_RESTORE_PROTECT_DAYS),
    })
}

#[derive(Debug, Clone)]
struct UnreachableRepo {
    repo_root: String,
    kind: String,
    message: String,
}

///
/// Resolve the set of live repo roots GC/prune operate on, deduped by
/// canonical root. Callers needing common-dir dedupe (prune's ref
/// scan) do it themselves via the returned `common_dir`. Repos that no
/// longer resolve are reported in `unreachable` and skipped — their
/// state entries are never touched (refs cannot be enumerated or
/// deleted without the repo).
fn resolve_gc_repos(
    repo_roots: &[String],
    repo_flag: Option<&str>,
    timeout: u64,
) -> (Vec<(String, String)>, Vec<UnreachableRepo>) {
    let wanted: Vec<String> = match repo_flag {
        Some(flag) => vec![flag.to_string()],
        None => repo_roots.to_vec(),
    };
    let mut repos: Vec<(String, String)> = Vec::new();
    let mut unreachable: Vec<UnreachableRepo> = Vec::new();
    let mut seen_roots: HashSet<String> = HashSet::new();
    for target in wanted {
        match git::resolve_repo(&target, &GitOptions {
            timeout_ms: Some(timeout),
            ..Default::default()
        }) {
            Ok(info) => {
                let root = fs::canonicalize(&info.root)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(info.root.clone());
                if seen_roots.contains(&root) {
                    continue;
                }
                seen_roots.insert(root.clone());
                let common_dir = fs::canonicalize(&info.git_common_dir)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or(info.git_common_dir.clone());
                repos.push((root, common_dir));
            }
            Err(e) => unreachable.push(UnreachableRepo {
                repo_root: target,
                kind: e.kind.as_str().to_string(),
                message: e.message,
            }),
        }
    }
    (repos, unreachable)
}

///
/// `gc` — bounded retention for checkpoint entries (#75). Per repo
/// (canonical root), evicts the oldest entries beyond `--max-count`
/// and every entry older than `--max-age-days`. `kind:"pre_restore"`
/// entries younger than `--protect-days` are exempt — they are the
/// recovery anchor for a recent restore. Deletion removes the hidden
/// ref AND the state entry together; a ref that fails to delete keeps
/// its state entry (reported, retried next run). `--dry-run` reports
/// exactly what would be evicted without mutating anything.
fn cmd_gc(cli: &mut Cli, config: &PluginConfig) -> Result<CliOutput, CliFailure> {
    cli.drain_auto(config)?;
    let value_flags = ["--repo", "--max-count", "--max-age-days", "--protect-days"];
    let pos = positionals(&cli.options.args, &value_flags);
    if !pos.is_empty() {
        return Err(fail2("gc takes no positional arguments"));
    }
    let dry_run = cli.options.args.iter().any(|a| a == "--dry-run");
    let repo_flag = flag_value(&cli.options.args, "--repo");
    if repo_flag.as_deref().map(|v| v.starts_with('-')).unwrap_or(false) {
        return Err(fail2("invalid --repo value"));
    }
    let timeout = effective_timeout_ms(&cli.options, config);
    let policy = gc_policy(cli, config)?;

    let state = load_state().map_err(state_fail)?;
    let mut by_repo: IndexMap<String, Vec<CheckpointEntry>> = IndexMap::new();
    for entry in state.checkpoints.values() {
        by_repo
            .entry(entry.repo_root.clone())
            .or_default()
            .push(entry.clone());
    }

    let wanted_roots: Vec<String> = if by_repo.is_empty() {
        Vec::new()
    } else {
        by_repo.keys().cloned().collect()
    };
    let (repos, unreachable) =
        resolve_gc_repos(&wanted_roots, repo_flag.as_deref(), timeout);

    let now_ms = Utc::now().timestamp_millis() as f64;
    let mut repo_reports: Vec<Value> = Vec::new();
    let mut state_removals: Vec<String> = Vec::new();
    let mut evaluated = 0usize;
    let mut deleted = 0usize;
    let mut would_delete = 0usize;
    let mut protected_count = 0usize;
    let mut kept_count = 0usize;
    let mut error_count = 0usize;

    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };

    for (repo_root, _common_dir) in &repos {
        // Entries recorded against this canonical root. repo_root values
        // in state are already canonical, so an exact match is correct;
        // a repo that moved fails resolution earlier and lands in
        // `unreachable`.
        let mut entries = by_repo
            .get(repo_root)
            .cloned()
            .unwrap_or_default();
        entries.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut evict_ids: HashSet<String> = HashSet::new();
        let mut protected_ids: Vec<String> = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        let mut kept = 0usize;

        for (index, entry) in entries.iter().enumerate() {
            evaluated += 1;
            let created_ms = parse_iso_ms(&entry.created_at);
            let age_days = created_ms
                .map(|c| (now_ms - c) / DAY_MS)
                .unwrap_or(f64::INFINITY);
            let is_protected_pre_restore = entry.kind.as_deref() == Some("pre_restore")
                && age_days < policy.protect_days as f64;
            if is_protected_pre_restore {
                protected_ids.push(entry.id.clone());
                protected_count += 1;
                kept += 1;
                continue;
            }
            if index >= policy.max_count || age_days > policy.max_age_days as f64 {
                evict_ids.insert(entry.id.clone());
            } else {
                kept += 1;
            }
        }
        kept_count += kept;

        let mut deleted_ids: Vec<String> = Vec::new();
        let mut would_delete_ids: Vec<String> = Vec::new();
        if dry_run {
            for entry in &entries {
                if evict_ids.contains(&entry.id) {
                    would_delete_ids.push(entry.id.clone());
                }
            }
            would_delete += would_delete_ids.len();
        } else {
            for entry in &entries {
                if !evict_ids.contains(&entry.id) {
                    continue;
                }
                match delete_ref(repo_root, &entry.ref_, &git_options) {
                    Ok(_) => {
                        deleted_ids.push(entry.id.clone());
                        state_removals.push(entry.id.clone());
                    }
                    Err(DomainError::Git(e)) => {
                        errors.push(json!({ "id": entry.id, "message": e.message }));
                        error_count += 1;
                    }
                    Err(e) => {
                        errors.push(json!({ "id": entry.id, "message": e.message() }));
                        error_count += 1;
                    }
                }
            }
            deleted += deleted_ids.len();
        }

        let mut report = Map::new();
        report.insert("repo_root".to_string(), json!(repo_root));
        report.insert("evaluated".to_string(), json!(entries.len()));
        if dry_run {
            report.insert("would_delete".to_string(), json!(would_delete_ids));
        } else {
            report.insert("deleted".to_string(), json!(deleted_ids));
        }
        report.insert("protected".to_string(), json!(protected_ids));
        report.insert("kept".to_string(), json!(kept));
        if !errors.is_empty() {
            report.insert("errors".to_string(), Value::Array(errors));
        }
        repo_reports.push(Value::Object(report));
    }

    if !dry_run && !state_removals.is_empty() {
        let removals: HashSet<String> = state_removals.into_iter().collect();
        update_state(|state| {
            for id in &removals {
                state.checkpoints.shift_remove(id);
            }
        })
        .map_err(state_fail)?;
    }

    // ok is false only when NOTHING could be evaluated (every wanted repo
    // unreachable); partial unreachable is reported in `unreachable` with
    // ok:true. A false ok must not exit 0 — same honesty rule as
    // save/restore-group partial failures.
    let ok = unreachable.is_empty() || !repo_reports.is_empty();
    let mut totals = Map::new();
    totals.insert("evaluated".to_string(), json!(evaluated));
    if dry_run {
        totals.insert("would_delete".to_string(), json!(would_delete));
    } else {
        totals.insert("deleted".to_string(), json!(deleted));
    }
    totals.insert("protected".to_string(), json!(protected_count));
    totals.insert("kept".to_string(), json!(kept_count));
    totals.insert("errors".to_string(), json!(error_count));

    let payload = cli.emit_payload(json!({
        "contract": CONTRACT,
        "command": "gc",
        "ok": ok,
        "dry_run": dry_run,
        "policy": {
            "max_count": policy.max_count,
            "max_age_days": policy.max_age_days,
            "pre_restore_protect_days": policy.protect_days,
        },
        "repos": repo_reports,
        "unreachable": unreachable.iter().map(|u| json!({
            "repo_root": u.repo_root,
            "kind": u.kind,
            "message": u.message,
        })).collect::<Vec<_>>(),
        "totals": Value::Object(totals),
        "generated_at": now_iso(),
    }));

    if !ok {
        let stderr_doc = unreachable_error_doc("gc", &unreachable);
        return Ok(CliOutput {
            payload,
            exit_code: 1,
            stderr_doc: Some(stderr_doc),
        });
    }
    Ok(CliOutput {
        payload,
        exit_code: 0,
        stderr_doc: None,
    })
}

///
/// `prune` — deleteStaleRefs equivalent (#75): delete hidden refs under
/// `refs/herdr-plugins/checkpoints/` that the state index does not
/// reference. Protection is by full ref name: any ref named by ANY
/// state entry is kept, in every repo scanned (repo-key namespacing
/// makes cross-repo collisions impossible in practice, and the rule
/// stays conservative). Repos scanned: `--repo PATH`, else every repo
/// root known to state. `--dry-run` lists orphans without deleting.
fn cmd_prune(cli: &mut Cli, config: &PluginConfig) -> Result<CliOutput, CliFailure> {
    cli.drain_auto(config)?;
    let value_flags = ["--repo"];
    let pos = positionals(&cli.options.args, &value_flags);
    if !pos.is_empty() {
        return Err(fail2("prune takes no positional arguments"));
    }
    let dry_run = cli.options.args.iter().any(|a| a == "--dry-run");
    let repo_flag = flag_value(&cli.options.args, "--repo");
    if repo_flag.as_deref().map(|v| v.starts_with('-')).unwrap_or(false) {
        return Err(fail2("invalid --repo value"));
    }
    let timeout = effective_timeout_ms(&cli.options, config);

    let state = load_state().map_err(state_fail)?;
    let protected_refs: HashSet<String> = state
        .checkpoints
        .values()
        .map(|e| e.ref_.clone())
        .collect();
    let state_repo_roots: Vec<String> = {
        let mut seen = HashSet::new();
        state
            .checkpoints
            .values()
            .map(|e| e.repo_root.clone())
            .filter(|r| seen.insert(r.clone()))
            .collect()
    };

    let (repos, mut unreachable) =
        resolve_gc_repos(&state_repo_roots, repo_flag.as_deref(), timeout);

    let mut repo_reports: Vec<Value> = Vec::new();
    let mut scanned = 0usize;
    let mut orphans_count = 0usize;
    let mut deleted_count = 0usize;
    let mut would_delete_count = 0usize;
    let mut error_count = 0usize;
    let mut seen_commons: HashSet<String> = HashSet::new();

    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };

    for (repo_root, common_dir) in &repos {
        if seen_commons.contains(common_dir) {
            continue;
        }
        seen_commons.insert(common_dir.clone());
        let refs = match list_checkpoint_refs(repo_root, &git_options) {
            Ok(refs) => refs,
            Err(DomainError::Git(e)) => {
                unreachable.push(UnreachableRepo {
                    repo_root: repo_root.clone(),
                    kind: e.kind.as_str().to_string(),
                    message: e.message,
                });
                continue;
            }
            Err(e) => {
                unreachable.push(UnreachableRepo {
                    repo_root: repo_root.clone(),
                    kind: e.kind().to_string(),
                    message: e.message().to_string(),
                });
                continue;
            }
        };
        let orphans: Vec<String> = refs
            .iter()
            .filter(|r| !protected_refs.contains(*r))
            .cloned()
            .collect();
        let mut deleted: Vec<String> = Vec::new();
        let mut errors: Vec<Value> = Vec::new();
        if dry_run {
            would_delete_count += orphans.len();
        } else {
            for r in &orphans {
                match git::git_ok(repo_root, &["update-ref", "--no-deref", "-d", r], &git_options) {
                    Ok(_) => deleted.push(r.clone()),
                    Err(e) => {
                        errors.push(json!({ "ref": r, "message": e.message }));
                        error_count += 1;
                    }
                }
            }
            deleted_count += deleted.len();
        }
        scanned += refs.len();
        orphans_count += orphans.len();
        let mut report = Map::new();
        report.insert("repo_root".to_string(), json!(repo_root));
        report.insert("scanned".to_string(), json!(refs.len()));
        report.insert("orphans".to_string(), json!(orphans));
        if !dry_run {
            report.insert("deleted".to_string(), json!(deleted));
        }
        if !errors.is_empty() {
            report.insert("errors".to_string(), Value::Array(errors));
        }
        repo_reports.push(Value::Object(report));
    }

    // Same honesty rule as gc: ok is false only when NO repo could be
    // scanned (every wanted repo unreachable or ref listing failed).
    let ok = unreachable.is_empty() || !repo_reports.is_empty();
    let mut totals = Map::new();
    totals.insert("scanned".to_string(), json!(scanned));
    totals.insert("orphans".to_string(), json!(orphans_count));
    if dry_run {
        totals.insert("would_delete".to_string(), json!(would_delete_count));
    } else {
        totals.insert("deleted".to_string(), json!(deleted_count));
    }
    totals.insert("errors".to_string(), json!(error_count));

    let payload = cli.emit_payload(json!({
        "contract": CONTRACT,
        "command": "prune",
        "ok": ok,
        "dry_run": dry_run,
        "repos": repo_reports,
        "unreachable": unreachable.iter().map(|u| json!({
            "repo_root": u.repo_root,
            "kind": u.kind,
            "message": u.message,
        })).collect::<Vec<_>>(),
        "totals": Value::Object(totals),
        "generated_at": now_iso(),
    }));

    if !ok {
        let stderr_doc = unreachable_error_doc("prune", &unreachable);
        return Ok(CliOutput {
            payload,
            exit_code: 1,
            stderr_doc: Some(stderr_doc),
        });
    }
    Ok(CliOutput {
        payload,
        exit_code: 0,
        stderr_doc: None,
    })
}

// --- Multi-repo save -------------------------------------------------------

fn save_error_kind(err: &DomainError) -> (String, String) {
    (err.kind().to_string(), err.message().to_string())
}

///
/// `save` — multi-repo checkpoint group (#75). Captures one checkpoint
/// per repo under a shared `group_id`; `restore-group <id>` restores
/// them together. Repo set resolution, in priority order:
///
/// 1. repeated `--repo PATH` flags — explicit enumeration;
/// 2. a pane id (`--pane`, positional, HERDR_PANE_ID, plugin context)
///    — that pane's repo only, same resolution as `create`;
/// 3. otherwise live discovery: every distinct repo resolved from the
///    session snapshot's pane cwds (no cross-plugin state dependency).
///
/// Per-repo capture failures are reported individually; `ok` is true
/// only when every repo captured.
fn cmd_save(cli: &mut Cli, config: &PluginConfig) -> Result<CliOutput, CliFailure> {
    cli.drain_auto(config)?;
    let timeout = effective_timeout_ms(&cli.options, config);

    let value_flags = ["--repo", "--label", "--pane"];
    let repo_flags = flag_values(&cli.options.args, "--repo");
    let pane_flag = flag_value(&cli.options.args, "--pane");
    let pos = positionals(&cli.options.args, &value_flags);
    if pos.len() > 1 {
        return Err(fail2("save takes at most one pane id"));
    }
    let explicit_pane = pane_flag
        .clone()
        .or_else(|| pos.into_iter().next())
        .or_else(|| std::env::var("HERDR_PANE_ID").ok().filter(|v| !v.is_empty()))
        .or_else(focused_pane_id);
    if !repo_flags.is_empty() && explicit_pane.is_some() {
        return Err(fail2("--repo and a pane id are mutually exclusive"));
    }
    for value in repo_flags
        .iter()
        .chain(pane_flag.iter())
    {
        if value.starts_with('-') {
            return Err(fail2("invalid flag value"));
        }
    }

    let label_flag = flag_value(&cli.options.args, "--label");
    if label_flag.as_deref().map(|v| v.starts_with('-')).unwrap_or(false) {
        return Err(fail2("invalid --label value"));
    }

    // Phase 1: resolve the repo set. Explicit --repo paths and discovered
    // pane repos are captured best-effort per repo; a pane-targeted save
    // fails hard on resolution errors (same contract as `create`).
    let mut resolved_repos: Vec<ResolvedRepo> = Vec::new();
    let mut failed_repos: Vec<UnreachableRepo> = Vec::new();
    let mut skipped_panes: Vec<Value> = Vec::new();

    let git_options = GitOptions {
        timeout_ms: Some(timeout),
        ..Default::default()
    };

    if !repo_flags.is_empty() {
        for repo_path in &repo_flags {
            match resolve_checkpoint_repo(repo_path, &git_options) {
                Ok(resolved) => resolved_repos.push(resolved),
                Err(err) => {
                    let (kind, message) = save_error_kind(&err);
                    failed_repos.push(UnreachableRepo {
                        repo_root: repo_path.clone(),
                        kind,
                        message,
                    });
                }
            }
        }
    } else if let Some(explicit_pane) = &explicit_pane {
        let snapshot = commands::session_snapshot(&call_options(&cli.options)).map_err(socket_fail)?;
        let pane = find_pane(&snapshot, explicit_pane)?;
        let cwd = pane_cwd(pane)?;
        match resolve_checkpoint_repo(&cwd, &git_options) {
            Ok(resolved) => resolved_repos.push(resolved),
            Err(err) => return Err(git_fail(err)),
        }
    } else {
        let snapshot = match commands::session_snapshot(&call_options(&cli.options)) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                return Err(fail(
                    format!(
                        "save requires --repo PATH or a reachable herdr session for pane discovery \
                         (session unreachable: {err})"
                    ),
                    1,
                    Some("session_unreachable".to_string()),
                    None,
                ));
            }
        };
        let mut seen_cwds: HashSet<String> = HashSet::new();
        let mut seen_roots: HashSet<String> = HashSet::new();
        for pane in &snapshot.panes {
            let cwd = pane
                .cwd
                .clone()
                .or_else(|| {
                    pane.extra
                        .get("foreground_cwd")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            let Some(cwd) = cwd.filter(|c| !c.is_empty()) else {
                skipped_panes.push(json!({
                    "pane_id": pane.pane_id,
                    "reason": "no_pane_cwd",
                }));
                continue;
            };
            if seen_cwds.contains(&cwd) {
                continue;
            }
            seen_cwds.insert(cwd.clone());
            match resolve_checkpoint_repo(&cwd, &git_options) {
                Ok(resolved) => {
                    if seen_roots.contains(&resolved.root) {
                        continue;
                    }
                    seen_roots.insert(resolved.root.clone());
                    resolved_repos.push(resolved);
                }
                Err(err) => {
                    let (kind, _message) = save_error_kind(&err);
                    skipped_panes.push(json!({
                        "pane_id": pane.pane_id,
                        "reason": kind,
                    }));
                }
            }
        }
    }

    // Phase 2: capture each repo under one shared group id.
    let group_id = new_group_id(Utc::now());
    let mut results: Vec<Value> = failed_repos
        .iter()
        .map(|f| {
            json!({
                "ok": false,
                "repo_root": f.repo_root,
                "error": { "kind": f.kind, "message": f.message },
            })
        })
        .collect();
    let mut captured: Vec<CheckpointEntry> = Vec::new();
    for resolved in &resolved_repos {
        match capture_checkpoint(
            resolved,
            &CaptureOptions {
                timeout_ms: Some(timeout),
                label: label_flag.clone(),
                kind: Some("manual".to_string()),
                ..Default::default()
            },
        ) {
            Ok(mut entry) => {
                entry.group_id = Some(group_id.clone());
                results.push(json!({
                    "ok": true,
                    "repo_root": resolved.root,
                    "checkpoint": entry_json(&entry),
                }));
                captured.push(entry);
            }
            Err(err) => {
                let (kind, message) = save_error_kind(&err);
                results.push(json!({
                    "ok": false,
                    "repo_root": resolved.root,
                    "error": { "kind": kind, "message": message },
                }));
            }
        }
    }

    if !captured.is_empty() {
        update_state(|state| {
            for entry in &captured {
                state.checkpoints.insert(entry.id.clone(), entry.clone());
            }
        })
        .map_err(state_fail)?;
    }

    let failures = results
        .iter()
        .filter(|r| r.get("ok").and_then(Value::as_bool) != Some(true))
        .count();
    let total = results.len();
    let mut payload_map = Map::new();
    payload_map.insert("contract".to_string(), json!(CONTRACT));
    payload_map.insert("command".to_string(), json!("save"));
    payload_map.insert("ok".to_string(), json!(failures == 0));
    payload_map.insert("group".to_string(), json!(group_id));
    payload_map.insert("total".to_string(), json!(total));
    payload_map.insert("succeeded".to_string(), json!(total - failures));
    payload_map.insert("failed".to_string(), json!(failures));
    payload_map.insert("results".to_string(), Value::Array(results));
    payload_map.insert("generated_at".to_string(), json!(now_iso()));
    if !skipped_panes.is_empty() {
        payload_map.insert("skipped_panes".to_string(), Value::Array(skipped_panes));
    }
    let payload = cli.emit_payload(Value::Object(payload_map));

    if failures > 0 {
        let stderr_doc = json!({
            "contract": CONTRACT,
            "ok": false,
            "error": {
                "code": "error",
                "message": format!(
                    "save {}: {} of {} repos failed; succeeded repos were still captured",
                    group_id, failures, total
                ),
                "kind": "partial_save",
            }
        });
        return Ok(CliOutput {
            payload,
            exit_code: 1,
            stderr_doc: Some(stderr_doc),
        });
    }
    Ok(CliOutput {
        payload,
        exit_code: 0,
        stderr_doc: None,
    })
}

fn cmd_capability(config: &PluginConfig) -> Value {
    json!({
        "contract": CONTRACT,
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "build": hoxay_herdr_client::plugin_build_info!(),
        "commands": [
            "capability",
            "create",
            "save",
            "list",
            "show",
            "diff",
            "plan",
            "restore",
            "restore-group",
            "delete",
            "gc",
            "prune",
        ],
        "read_only": false,
        "mutation_commands": ["create", "save", "delete", "restore", "restore-group", "gc", "prune"],
        // Additive per-command metadata (#263 shared policy,
        // docs/contracts/README.md). Read commands still drain
        // capture-pending marks (auto checkpoints) unless --no-drain,
        // so they are NOT marked coalesce; gc/prune converge to the
        // same retention end-state and are idempotent.
        "command_metadata": {
            "capability": {"kind": "read", "idempotent": true, "coalesce": true},
            "help": {"kind": "read", "idempotent": true, "coalesce": true},
            "list": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "show": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "diff": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "plan": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "create": {"kind": "mutation"},
            "save": {"kind": "mutation"},
            "delete": {"kind": "mutation"},
            "restore": {"kind": "mutation"},
            "restore-group": {"kind": "mutation"},
            "gc": {"kind": "mutation", "idempotent": true},
            "prune": {"kind": "mutation", "idempotent": true},
        },
        "requires": { "git": true, "bun": true },
        "defaults": {
            "timeoutMs": config.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            "diffMaxBytes": config.diff_max_bytes.unwrap_or(DEFAULT_DIFF_MAX_BYTES),
            "showMaxBytes": config.show_max_bytes.unwrap_or(DEFAULT_SHOW_MAX_BYTES),
            "listLimit": DEFAULT_LIST_LIMIT,
            "gcMaxCount": config.gc_max_count.unwrap_or(DEFAULT_GC_MAX_COUNT),
            "gcMaxAgeDays": config.gc_max_age_days.unwrap_or(DEFAULT_GC_MAX_AGE_DAYS),
            "preRestoreProtectDays": config.pre_restore_protect_days.unwrap_or(DEFAULT_PRE_RESTORE_PROTECT_DAYS),
        },
    })
}

const USAGE: &str = "rebuildup.checkpoints — hidden-ref worktree checkpoints (contract herdr-plugins.checkpoints/v1)\n\nUsage:\n  checkpoints create [--repo PATH | <pane_id>] [--label TEXT] [--auto]\n      [--session NAME] [--timeout MS]\n  checkpoints save [--repo PATH ...] [--pane ID | <pane_id>] [--label TEXT]\n      [--session NAME] [--socket PATH] [--timeout MS]\n  checkpoints list [--repo PATH] [--group ID] [--limit N]\n  checkpoints show <checkpoint-id> [--max-bytes N]\n  checkpoints diff <checkpoint-id|HEAD> <checkpoint-id|HEAD> [--max-bytes N]\n  checkpoints plan <checkpoint-id> [--repo PATH]\n  checkpoints restore <checkpoint-id> [--repo PATH] [--force]\n      [--session NAME] [--socket PATH] [--timeout MS]\n  checkpoints restore-group <group-id> [--force]\n      [--session NAME] [--socket PATH] [--timeout MS]\n  checkpoints delete <checkpoint-id>\n  checkpoints gc [--repo PATH] [--dry-run]\n      [--max-count N] [--max-age-days N] [--protect-days N]\n  checkpoints prune [--repo PATH] [--dry-run]\n  checkpoints capability\n\nsave captures one checkpoint per repo under a shared group id (explicit\n--repo list, a pane's repo, or live discovery across all session pane\nrepos); restore-group restores every member with per-repo status —\na partial restore reports ok:false and exits 1.\n\ngc enforces per-repo retention (newest --max-count entries, entries\nyounger than --max-age-days; recent pre_restore entries are protected\nfor --protect-days). prune deletes hidden refs the state index no\nlonger references (deleteStaleRefs equivalent). Both support --dry-run.\n\nrestore first captures a mandatory pre-restore checkpoint (recover\nyour previous state with 'restore <pre-restore-id>'), refuses when the\nherdr session is unreachable or >=2 live panes share the worktree\n(unless --force), then restores tracked+staged content and deletes\nuntracked files — post-checkpoint untracked files are removed.\n\nEvery command first drains capture-pending marks recorded by the\npane.agent_status_changed event hook (working→idle/done transitions):\neach still-valid mark becomes an 'auto' checkpoint for the pane's repo.\nResults are reported in the payload's 'auto_captures' field.\nRead-only surfaces that must not mutate on open (the interactive TUI)\npass --no-drain to skip the drain; pending marks stay pending.\nSee docs/contracts/integrity/checkpoints-v1.md.\n";

/// Result of a successful CLI dispatch: the stdout payload plus the
/// process-level side channel the TS implementation expressed via
/// `process.exitCode`/stderr writes after emitting.
pub struct CliOutput {
    pub payload: Value,
    pub exit_code: i32,
    /// Structured stderr error document (partial-failure honesty).
    pub stderr_doc: Option<Value>,
}

fn dispatch(cli: &mut Cli) -> Result<CliOutput, CliFailure> {
    let config = load_config();
    let command = cli.options.command.clone();
    match command.as_str() {
        "create" => cmd_create(cli, &config).map(|p| CliOutput {
            payload: cli.emit_payload(p),
            exit_code: 0,
            stderr_doc: None,
        }),
        "save" => cmd_save(cli, &config),
        "list" => cmd_list(cli, &config).map(|p| CliOutput {
            payload: cli.emit_payload(p),
            exit_code: 0,
            stderr_doc: None,
        }),
        "show" => cmd_show(cli, &config).map(|p| CliOutput {
            payload: cli.emit_payload(p),
            exit_code: 0,
            stderr_doc: None,
        }),
        "diff" => cmd_diff(cli, &config).map(|p| CliOutput {
            payload: cli.emit_payload(p),
            exit_code: 0,
            stderr_doc: None,
        }),
        "plan" => cmd_plan(cli, &config).map(|p| CliOutput {
            payload: cli.emit_payload(p),
            exit_code: 0,
            stderr_doc: None,
        }),
        "restore" => cmd_restore(cli, &config).map(|out| CliOutput {
            payload: out,
            exit_code: 0,
            stderr_doc: None,
        }),
        "restore-group" => cmd_restore_group(cli, &config),
        "delete" => cmd_delete(cli, &config).map(|p| CliOutput {
            payload: cli.emit_payload(p),
            exit_code: 0,
            stderr_doc: None,
        }),
        "gc" => cmd_gc(cli, &config),
        "prune" => cmd_prune(cli, &config),
        "capability" => {
            // capability never drains pending captures.
            let payload = cmd_capability(&config);
            // cmd_capability is sync in Rust (no awaits needed).
            Ok(CliOutput {
                payload: cli.emit_payload(payload),
                exit_code: 0,
                stderr_doc: None,
            })
        }
        "help" | "--help" | "-h" => Err(CliFailure {
            message: "__help__".to_string(),
            exit_code: 0,
            kind: None,
            extra: None,
        }),
        other => Err(CliFailure::usage(format!(
            "unknown command: {other}\n\n{USAGE}"
        ))),
    }
}

/// In-process CLI entry — the same argv external consumers pass to the
/// `checkpoints` binary. Returns the JSON payload on success; TUI callers
/// read `.payload`, binary callers print it.
pub fn run_args(args: &[String]) -> Result<CliOutput, CliFailure> {
    let options = parse_args(args);
    let mut cli = Cli {
        options,
        auto_report: None,
    };
    dispatch(&mut cli)
}

/// Binary entry: prints the JSON payload / error envelope and maps to
/// the documented exit codes.
pub fn run_cli(args: &[String]) -> i32 {
    match run_args(args) {
        Ok(out) => {
            let mut stdout = std::io::stdout();
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&out.payload).unwrap_or_default()
            );
            if let Some(doc) = out.stderr_doc {
                let mut stderr = std::io::stderr();
                let _ = writeln!(
                    stderr,
                    "{}",
                    serde_json::to_string(&doc).unwrap_or_default()
                );
            }
            out.exit_code
        }
        Err(f) if f.exit_code == 0 && f.message == "__help__" => {
            print!("{USAGE}");
            0
        }
        Err(f) => {
            let mut stderr = std::io::stderr();
            let _ = writeln!(
                stderr,
                "{}",
                serde_json::to_string(&f.error_doc()).unwrap_or_default()
            );
            f.exit_code
        }
    }
}
