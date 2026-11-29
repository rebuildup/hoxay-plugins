//! Auto-trigger marks and lazy drain for rebuildup.projects (#180,
//! #182) — Rust port of `plugins/projects/src/triggers.ts`.
//!
//! Hook side records a `PendingTriggerMark` into `state.json` — no
//! socket work, no git, fast by contract (ADR-0002). The drain side
//! runs at the top of `scripts`-family CLI commands: each mark resolves
//! worktree path → `resolve_repo` → `git-common-dir` → projects
//! `repos[]` membership → layered script resolution (#50) → flagged
//! scripts → the same ADR-0010 runner (`start_run`) used by
//! `scripts run`.
//!
//! `runOnSettle`/`stopOnSettle` drain the rebuildup.inbox organize-
//! transition log through its public `transitions` CLI (ADR-0029) —
//! never inbox state files.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hoxay_herdr_client::commands::{session_snapshot, CallOptions};
use hoxay_herdr_client::target::{
    resolve_socket_path, resolve_target, session_key_for, ResolveTargetOptions,
};
use serde_json::{Map, Value};

use crate::git::{resolve_repo, repo_remote_identity, GitOptions, RepoInfo};
use crate::model::canonical_repo_root;
use crate::plugincli::{
    inbox_target_args, resolve_inbox_source, run_inbox_cli, InboxCliCallOptions,
    InboxSource, ResolveInboxResult,
};
use crate::runner::{start_run, stop_runs, RunnerDeps, StartRunInput, TransportError};
use crate::runs::{load_runs, RunTrigger, ScriptRun};
use crate::scripts::{resolve_scripts, ResolvedScript, ScriptLayers, BUILTIN_SCRIPTS};
use crate::state::{
    load_settings, load_state, update_state, PendingTriggerMark, Project, ProjectsState,
    StateError,
};
use crate::t3json::{load_t3_project_file, T3ProjectFileScript};

/// Only this event is wired in v1; settle triggers never ride the
/// hook-event path.
pub const WORKTREE_CREATED_EVENT: &str = "worktree.created";

/// Bounded pending-mark backlog; overflow drops the OLDEST marks.
pub const MAX_PENDING_TRIGGERS: usize = 200;

/// Canonical trigger-source label for settle-drain fires/skips.
pub const INBOX_SETTLED_SOURCE: &str = "inbox.settled";

/// Page size for the `--after` drain; equals the inbox per-session cap.
const SETTLE_DRAIN_LIMIT: u64 = 500;

/// snake_case wire form → dotted canonical (only the wired event).
pub fn canonical_trigger_event_name(raw: Option<&str>) -> Option<&'static str> {
    match raw {
        Some(WORKTREE_CREATED_EVENT) => Some(WORKTREE_CREATED_EVENT),
        Some("worktree_created") => Some(WORKTREE_CREATED_EVENT),
        _ => None,
    }
}

fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn str_field(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Extract the worktree checkout path from a `worktree.created` event
/// `data` payload (`data.worktree.path`, flat `worktree_path` accepted
/// defensively).
pub fn extract_worktree_path(data: &Value) -> Option<String> {
    if !is_record(data) {
        return None;
    }
    let worktree = data.get("worktree").filter(|w| w.is_object());
    str_field(worktree.and_then(|w| w.get("path")))
        .or_else(|| str_field(data.get("worktree_path")))
}

fn extract_workspace_id(data: &Value) -> Option<String> {
    if !is_record(data) {
        return None;
    }
    let workspace = data.get("workspace").filter(|w| w.is_object());
    str_field(workspace.and_then(|w| w.get("workspace_id")))
        .or_else(|| str_field(data.get("workspace_id")))
}

/// Build a pending mark from a normalized hook delivery, or None when
/// the payload cannot identify a worktree. `socket_path` is the
/// resolved socket of the EMITTING session (hook env), recorded
/// verbatim so the drain executes against the session that owns the
/// worktree.
pub fn build_trigger_mark(
    event: &str,
    data: &Map<String, Value>,
    socket_path: &str,
    received_at: Option<String>,
) -> Option<PendingTriggerMark> {
    let canonical = canonical_trigger_event_name(Some(event))?;
    if canonical != WORKTREE_CREATED_EVENT {
        return None;
    }
    let data_value = Value::Object(data.clone());
    let worktree_path = extract_worktree_path(&data_value)?;
    Some(PendingTriggerMark {
        event: canonical.to_string(),
        received_at: received_at.unwrap_or_else(crate::state::now_iso),
        socket_path: socket_path.to_string(),
        worktree_path,
        workspace_id: extract_workspace_id(&data_value),
        data: data.clone(),
        extra: Default::default(),
    })
}

/// Identity used for pending-mark dedupe: same event + session + path.
/// TS concatenates with no separator — ported verbatim.
fn mark_key(mark: &PendingTriggerMark) -> String {
    format!(
        "{}{}{}",
        mark.event,
        mark.socket_path,
        canonical_repo_root(&mark.worktree_path)
    )
}

///
/// Append a mark inside `update_state`. Idempotent: an identical
/// pending mark (same event/session/worktree path) is not duplicated.
/// Overflow drops the oldest marks and counts them.
pub fn record_trigger_mark(state: &mut ProjectsState, mark: PendingTriggerMark) -> &'static str {
    let key = mark_key(&mark);
    if state
        .pending_triggers
        .iter()
        .any(|m| mark_key(m) == key)
    {
        return "duplicate";
    }
    state.pending_triggers.push(mark);
    let overflow = state.pending_triggers.len() as i64 - MAX_PENDING_TRIGGERS as i64;
    if overflow > 0 {
        state.pending_triggers.drain(0..overflow as usize);
        state.pending_triggers_dropped += overflow;
    }
    "recorded"
}

// --- Drain -----------------------------------------------------------------

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TriggerFire {
    pub run_id: String,
    pub project_id: String,
    pub script: String,
    pub worktree_path: String,
    pub result: String,
    /// Trigger source; `worktree.created` (default) or `inbox.settled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition_seq: Option<f64>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TriggerSkip {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition_seq: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub socket_path: Option<String>,
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SettleStop {
    pub run_id: String,
    pub project_id: String,
    pub script: String,
    pub pane_id: String,
    pub action: String,
    pub transition_seq: f64,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SettleCursorInfo {
    pub session_key: String,
    pub cursor_before: f64,
    pub cursor_after: f64,
    pub cursor_expired: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TriggerDrainReport {
    pub fired: Vec<TriggerFire>,
    pub skipped: Vec<TriggerSkip>,
    pub duplicates: u64,
    pub pending_remaining: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_unreachable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inbox_unavailable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settle: Option<SettleCursorInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<Vec<SettleStop>>,
}

impl Default for TriggerDrainReport {
    fn default() -> Self {
        Self {
            fired: Vec::new(),
            skipped: Vec::new(),
            duplicates: 0,
            pending_remaining: 0,
            session_unreachable: None,
            inbox_unavailable: None,
            settle: None,
            stopped: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DrainConfig {
    /// `runTimeoutMs` etc. forwarded to the ADR-0010 runner.
    pub wait_timeout_ms: Option<u64>,
    pub log_max_bytes: Option<usize>,
    pub stop_grace_ms: Option<u64>,
    pub stop_confirm_ms: Option<u64>,
}

fn empty_report() -> TriggerDrainReport {
    TriggerDrainReport::default()
}

fn runs_transport_err(e: crate::runs::StateError) -> TransportError {
    TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    }
}

fn transport_err(e: StateError) -> TransportError {
    TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    }
}

/// member root → git-common-dir cache for membership checks.
fn member_common_dir(root: &str, timeout_ms: Option<u64>) -> Option<String> {
    let options = GitOptions {
        timeout_ms,
        ..Default::default()
    };
    match resolve_repo(root, &options) {
        Ok(info) => Some(canonical_repo_root(&info.git_common_dir)),
        Err(_) => None,
    }
}

enum ScriptResolution {
    Ok(Vec<ResolvedScript>),
    Err { kind: String, message: String },
}

///
/// Same layered resolution as `scripts list`/`scripts run` (project
/// settings override → env default → t3.json → builtin) but returns
/// structured errors instead of failing — a broken t3.json in ONE repo
/// must not kill the whole drain.
fn resolve_scripts_safe(
    root: &str,
    project_id: Option<&str>,
    env_default: Option<&Value>,
) -> ScriptResolution {
    let mut override_value: Option<Value> = None;
    if let Some(pid) = project_id {
        match load_settings(pid) {
            Ok(settings) => {
                if let Some(v) = settings.get("defaultProjectScripts") {
                    if let Some(s) = v.as_str() {
                        override_value = Some(Value::String(s.to_string()));
                    }
                }
            }
            Err(_) => {}
        }
    }
    let t3 = match load_t3_project_file(root) {
        Ok(t) => t,
        Err(err) => {
            // TS: kind "t3json_invalid", message err.message, extra
            // {path: err.file, reason: err.reason} — the extra only
            // surfaces through `detail`, which carries the message.
            return ScriptResolution::Err {
                kind: "t3json_invalid".to_string(),
                message: err.to_string(),
            };
        }
    };
    let t3_scripts: Option<&[T3ProjectFileScript]> = t3.as_ref().map(|t| t.scripts.as_slice());
    match resolve_scripts(&ScriptLayers {
        override_: override_value.as_ref(),
        env_default,
        t3_scripts,
        builtin: Some(BUILTIN_SCRIPTS),
    }) {
        Ok(scripts) => ScriptResolution::Ok(scripts),
        Err(err) => ScriptResolution::Err {
            kind: err.reason.to_string(),
            message: err.message.clone(),
        },
    }
}

/// Find the single project owning the event worktree's repo group.
fn match_project(
    state: &ProjectsState,
    common_dir: &str,
    timeout_ms: Option<u64>,
) -> Result<Project, (String, Option<String>)> {
    let mut common_cache: HashMap<String, Option<String>> = HashMap::new();
    let mut matches: Vec<Project> = Vec::new();
    for project in state.projects.values() {
        if project.archived {
            continue;
        }
        let mut hit = false;
        for member in &project.repos {
            let key = canonical_repo_root(&member.root);
            let dir = match common_cache.get(&key) {
                Some(d) => d.clone(),
                None => {
                    let d = member_common_dir(&member.root, timeout_ms);
                    common_cache.insert(key.clone(), d.clone());
                    d
                }
            };
            if dir.as_deref() == Some(common_dir) {
                hit = true;
                break;
            }
        }
        if hit {
            matches.push(project.clone());
        }
    }
    if matches.is_empty() {
        return Err(("repo_not_registered".to_string(), None));
    }
    if matches.len() > 1 {
        return Err((
            "ambiguous_project".to_string(),
            Some(
                matches
                    .iter()
                    .map(|p| p.id.clone())
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        ));
    }
    Ok(matches.remove(0))
}

/// True for socket-level failures (not RPC errors, not GitError) —
/// those mean the emitting session is unreachable and the mark should
/// stay pending. TS: `!(err instanceof HerdrRpcError) && !(err
/// instanceof GitError)`; GitError never reaches this path (git probes
/// are handled before `start_run`), so `!is_rpc` is the mirror.
fn is_connection_error(err: &TransportError) -> bool {
    !err.is_rpc
}

///
/// Drain pending `worktree.created` marks into script runs. Called at
/// the top of `scripts`-family CLI commands; a no-op (one state read)
/// when nothing is pending.
pub fn drain_worktree_triggers(
    options: &CallOptions,
    config: &DrainConfig,
    env_default: Option<&Value>,
) -> Result<TriggerDrainReport, TransportError> {
    let mut report = empty_report();
    let timeout_ms = options.timeout_ms;

    let state = load_state().map_err(transport_err)?;
    let all: Vec<PendingTriggerMark> = state
        .pending_triggers
        .iter()
        .filter(|m| m.event == WORKTREE_CREATED_EVENT)
        .cloned()
        .collect();
    if all.is_empty() {
        return Ok(report);
    }

    // Dedupe identical deliveries.
    let mut seen: HashSet<String> = HashSet::new();
    let mut unique: Vec<PendingTriggerMark> = Vec::new();
    for mark in all {
        let key = mark_key(&mark);
        if seen.contains(&key) {
            report.duplicates += 1;
            continue;
        }
        seen.insert(key);
        unique.push(mark);
    }

    // Preflight each emitting socket once; unreachable sessions keep
    // their marks pending.
    let mut sockets: Vec<String> = unique
        .iter()
        .map(|m| m.socket_path.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    sockets.sort();
    let mut socket_alive: HashMap<String, bool> = HashMap::new();
    for socket_path in &sockets {
        let probe = CallOptions {
            socket_path: Some(socket_path.clone()),
            timeout_ms,
            ..Default::default()
        };
        let alive = session_snapshot(&probe).is_ok();
        socket_alive.insert(socket_path.clone(), alive);
    }

    let live: Vec<PendingTriggerMark> = unique
        .iter()
        .filter(|m| socket_alive.get(&m.socket_path).copied().unwrap_or(false))
        .cloned()
        .collect();
    let dead: Vec<PendingTriggerMark> = unique
        .iter()
        .filter(|m| !socket_alive.get(&m.socket_path).copied().unwrap_or(false))
        .cloned()
        .collect();
    for mark in &dead {
        report.session_unreachable = Some(true);
        report.skipped.push(TriggerSkip {
            worktree_path: Some(mark.worktree_path.clone()),
            socket_path: Some(mark.socket_path.clone()),
            reason: "session_unreachable".to_string(),
            source: Some(WORKTREE_CREATED_EVENT.to_string()),
            ..Default::default()
        });
    }

    // Consume the live marks under the lock before any execution.
    let consumed_keys: HashSet<String> = live.iter().map(mark_key).collect();
    update_state(|s| {
        s.pending_triggers
            .retain(|m| !consumed_keys.contains(&mark_key(m)));
    })
    .map_err(transport_err)?;

    let deps_for = |socket_path: &str| -> Result<RunnerDeps, TransportError> {
        let mut opts = options.clone();
        opts.socket_path = Some(socket_path.to_string());
        let session_key = session_key_for(&ResolveTargetOptions {
            session: None,
            socket_path: Some(socket_path.to_string()),
            mutation: true,
        })
        .map_err(|e| TransportError {
            message: e.to_string(),
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })?;
        Ok(RunnerDeps {
            options: opts,
            wait_timeout_ms: config.wait_timeout_ms,
            log_max_bytes: config.log_max_bytes,
            stop_grace_ms: config.stop_grace_ms,
            stop_confirm_ms: config.stop_confirm_ms,
            session_key: Some(session_key),
            host: None,
            platform: None,
        })
    };

    let git_options = GitOptions {
        timeout_ms,
        ..Default::default()
    };

    for mark in &live {
        macro_rules! skip {
            ($reason:expr) => {{
                report.skipped.push(TriggerSkip {
                    worktree_path: Some(mark.worktree_path.clone()),
                    socket_path: Some(mark.socket_path.clone()),
                    reason: $reason.to_string(),
                    source: Some(WORKTREE_CREATED_EVENT.to_string()),
                    ..Default::default()
                });
                continue;
            }};
            ($reason:expr, $detail:expr) => {{
                report.skipped.push(TriggerSkip {
                    worktree_path: Some(mark.worktree_path.clone()),
                    socket_path: Some(mark.socket_path.clone()),
                    reason: $reason.to_string(),
                    detail: Some($detail.to_string()),
                    source: Some(WORKTREE_CREATED_EVENT.to_string()),
                    ..Default::default()
                });
                continue;
            }};
        }

        // 1. Resolve the event worktree → repo group identity.
        if !Path::new(&mark.worktree_path).exists() {
            skip!("worktree_gone");
        }
        let info: RepoInfo = match resolve_repo(&mark.worktree_path, &git_options) {
            Ok(i) => i,
            Err(err) => {
                skip!(err.kind.as_str());
            }
        };
        let worktree_root = canonical_repo_root(&info.root);
        let common_dir = canonical_repo_root(&info.git_common_dir);

        // 2. Match the repo group against registry membership.
        let fresh = load_state().map_err(transport_err)?;
        let project = match match_project(&fresh, &common_dir, timeout_ms) {
            Ok(p) => p,
            Err((reason, detail)) => {
                if let Some(d) = detail {
                    skip!(reason, d);
                } else {
                    skip!(reason);
                }
            }
        };

        // 3. Layered script resolution against the EVENT worktree root.
        let resolved = resolve_scripts_safe(&worktree_root, Some(&project.id), env_default);
        let scripts = match resolved {
            ScriptResolution::Ok(s) => s,
            ScriptResolution::Err { kind, message } => {
                skip!(kind, message);
            }
        };
        let flagged: Vec<&ResolvedScript> = scripts
            .iter()
            .filter(|s| s.run_on_worktree_create)
            .collect();
        if flagged.is_empty() {
            skip!("no_run_on_worktree_create_scripts");
        }

        let mut remote: Option<String> = None;
        if let Ok(r) = repo_remote_identity(&worktree_root, &git_options) {
            remote = r;
        }

        // 4. Fire each flagged script through the established runner.
        let deps = match deps_for(&mark.socket_path) {
            Ok(d) => d,
            Err(e) => {
                skip!("session_unreachable", e.message);
            }
        };
        for script in flagged {
            let run_script = crate::runs::RunScriptRef {
                id: script.id.clone(),
                name: script.name.clone(),
                command: script.command.clone(),
                source: script.source.to_string(),
                extra: Default::default(),
            };
            match start_run(
                StartRunInput {
                    project: &project,
                    script: run_script,
                    repo_root: worktree_root.clone(),
                    remote: remote.clone(),
                    trigger: Some(RunTrigger {
                        kind: WORKTREE_CREATED_EVENT.to_string(),
                        worktree_path: Some(mark.worktree_path.clone()),
                        event_received_at: Some(mark.received_at.clone()),
                        ..Default::default()
                    }),
                    shell: None,
                },
                &deps,
            ) {
                Ok(run) => report.fired.push(TriggerFire {
                    run_id: run.run_id,
                    project_id: project.id.clone(),
                    script: script.name.clone(),
                    worktree_path: mark.worktree_path.clone(),
                    result: run.result.clone(),
                    source: Some(WORKTREE_CREATED_EVENT.to_string()),
                    pane_id: None,
                    transition_seq: None,
                }),
                Err(err) => {
                    if is_connection_error(&err) {
                        skip!("session_unreachable", err.message);
                    } else {
                        skip!("run_start_failed", err.message);
                    }
                }
            }
        }
    }

    let remaining = load_state().map_err(transport_err)?;
    report.pending_remaining = remaining.pending_triggers.len() as u64;
    Ok(report)
}

// --- Settle triggers (#182, ADR-0029) ---------------------------------------

/// Wire shape of one `inbox transitions` item (validated loosely).
#[derive(Debug, Clone)]
struct InboxTransitionItem {
    seq: f64,
    at: String,
    kind: String,
    pane_id: String,
    cwd: Option<String>,
}

fn is_transition_item(value: &Value) -> Option<InboxTransitionItem> {
    let t = value.as_object()?;
    let seq = t.get("seq")?.as_f64()?;
    let kind = t.get("kind")?.as_str()?.to_string();
    let pane_id = t.get("pane_id")?.as_str()?.to_string();
    let at = t.get("at")?.as_str()?.to_string();
    Some(InboxTransitionItem {
        seq,
        at,
        kind,
        pane_id,
        cwd: str_field(t.get("cwd")),
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SettleDrainReport {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_seq: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_before: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_after: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor_expired: Option<bool>,
    pub fired: Vec<TriggerFire>,
    pub skipped: Vec<TriggerSkip>,
    pub stopped: Vec<SettleStop>,
}

fn settle_skip(
    report: &mut SettleDrainReport,
    t: &InboxTransitionItem,
    reason: &str,
    detail: Option<String>,
) {
    report.skipped.push(TriggerSkip {
        pane_id: Some(t.pane_id.clone()),
        cwd: t.cwd.clone(),
        transition_seq: Some(t.seq),
        reason: reason.to_string(),
        source: Some(INBOX_SETTLED_SOURCE.to_string()),
        detail,
        ..Default::default()
    });
}

///
/// Drain new inbox organize transitions into `runOnSettle` fires and
/// `stopOnSettle` stops. Called at the top of `scripts`-family CLI
/// commands next to `drain_worktree_triggers` (same no-daemon
/// discipline).
pub fn drain_settle_triggers(
    options: &CallOptions,
    config: &DrainConfig,
    env_default: Option<&Value>,
    inbox_root: Option<&str>,
) -> Result<SettleDrainReport, TransportError> {
    let mut report = SettleDrainReport {
        available: true,
        session_key: None,
        head_seq: None,
        cursor_before: None,
        cursor_after: None,
        cursor_expired: None,
        fired: Vec::new(),
        skipped: Vec::new(),
        stopped: Vec::new(),
    };
    let timeout_ms = options.timeout_ms;
    let git_options = GitOptions {
        timeout_ms,
        ..Default::default()
    };

    let source: InboxSource = match resolve_inbox_source(inbox_root) {
        ResolveInboxResult::Ok { source } => source,
        ResolveInboxResult::Err { .. } => {
            report.available = false;
            return Ok(report);
        }
    };
    // Pin the child to the SAME socket this invocation resolved
    // (explicit --socket > HERDR_SOCKET_PATH > --session/HERDR_SESSION >
    // default) — the ambient env must never let the inbox CLI drift.
    let socket_path = match options.socket_path.clone() {
        Some(sp) if !sp.trim().is_empty() => sp,
        _ => match resolve_socket_path(&ResolveTargetOptions {
            session: options.session.clone(),
            socket_path: None,
            mutation: false,
        }) {
            Ok(p) => p,
            Err(e) => {
                report.available = false;
                let _ = e;
                return Ok(report);
            }
        },
    };
    let call = InboxCliCallOptions {
        session: options.session.clone(),
        socket_path: Some(socket_path.clone()),
        timeout_ms,
    };

    // Phase 1: head metadata only — establishes the session_key and
    // whether anything new exists past our cursor.
    let mut meta_args = vec!["transitions".to_string(), "--limit".to_string(), "1".to_string()];
    meta_args.extend(inbox_target_args(&call));
    let meta = run_inbox_cli(&source, &meta_args, &call).map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let meta_json = meta.json.clone();
    let meta_ok = meta.status == 0
        && meta_json.is_some()
        && meta_json
            .as_ref()
            .and_then(|j| j.get("command"))
            .and_then(Value::as_str)
            == Some("transitions")
        && meta_json
            .as_ref()
            .and_then(|j| j.get("session_key"))
            .map(|v| v.is_string())
            .unwrap_or(false)
        && meta_json
            .as_ref()
            .and_then(|j| j.get("head_seq"))
            .map(|v| v.is_number())
            .unwrap_or(false);
    if !meta_ok {
        report.available = false;
        return Ok(report);
    }
    let meta_json = meta_json.unwrap();
    let session_key = meta_json
        .get("session_key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let head_seq = meta_json
        .get("head_seq")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let oldest_seq = meta_json
        .get("oldest_seq")
        .and_then(Value::as_f64);

    let state = load_state().map_err(transport_err)?;
    let cursor_before = state
        .settle_cursors
        .get(&session_key)
        .copied()
        .unwrap_or(0.0);
    report.session_key = Some(session_key.clone());
    report.cursor_before = Some(cursor_before);

    if head_seq <= cursor_before {
        report.cursor_after = Some(cursor_before);
        report.cursor_expired = Some(false);
        return Ok(report);
    }

    // Phase 2: the full drained batch, ascending seq, exclusive --after.
    let mut page_args = vec![
        "transitions".to_string(),
        "--after".to_string(),
        cursor_before.to_string(),
        "--limit".to_string(),
        SETTLE_DRAIN_LIMIT.to_string(),
    ];
    page_args.extend(inbox_target_args(&call));
    let page = run_inbox_cli(&source, &page_args, &call).map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let page_json = page.json.clone();
    let page_ok = page.status == 0
        && page_json.is_some()
        && page_json
            .as_ref()
            .and_then(|j| j.get("command"))
            .and_then(Value::as_str)
            == Some("transitions")
        && page_json
            .as_ref()
            .and_then(|j| j.get("transitions"))
            .map(|v| v.is_array())
            .unwrap_or(false);
    if !page_ok {
        report.available = false;
        return Ok(report);
    }
    let page_json = page_json.unwrap();
    let items: Vec<InboxTransitionItem> = page_json
        .get("transitions")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(is_transition_item).collect())
        .unwrap_or_default();
    let head_seq_after = page_json
        .get("head_seq")
        .and_then(Value::as_f64)
        .unwrap_or(head_seq);
    report.head_seq = Some(head_seq_after);
    report.cursor_expired = Some(
        oldest_seq.map(|o| cursor_before + 1.0 < o).unwrap_or(false),
    );

    // Runs snapshot BEFORE this drain fires anything.
    let runs_before = load_runs().map_err(runs_transport_err)?;
    let mut fired_transition_seqs: HashSet<u64> = HashSet::new(); // seq.to_bits()
    for r in runs_before.runs.values() {
        if let Some(trigger) = &r.trigger {
            if trigger.kind == INBOX_SETTLED_SOURCE {
                if let Some(seq) = trigger.transition_seq {
                    fired_transition_seqs.insert(seq.to_bits());
                }
            }
        }
    }

    // Collapse: latest cleared/restored seq per pane within THIS batch.
    let mut supersede_seq: HashMap<String, f64> = HashMap::new();
    for t in &items {
        if t.kind == "cleared" || t.kind == "restored" {
            let entry = supersede_seq.entry(t.pane_id.clone()).or_insert(0.0);
            *entry = entry.max(t.seq);
        }
    }

    // Execution-target gating (O2, #83): settle fires/stops are herdr
    // mutations requiring a mutation-grade target.
    let actionable: Vec<&InboxTransitionItem> = items
        .iter()
        .filter(|t| {
            t.kind == "settled"
                && supersede_seq.get(&t.pane_id).copied().unwrap_or(0.0) <= t.seq
                && !fired_transition_seqs.contains(&t.seq.to_bits())
        })
        .collect();
    let mut exec_socket_path: Option<String> = None;
    if !actionable.is_empty() {
        match resolve_target(&ResolveTargetOptions {
            session: options.session.clone(),
            socket_path: options.socket_path.clone(),
            mutation: true,
        }) {
            Ok(target) => exec_socket_path = Some(target.socket_path),
            // TS catches only TargetResolutionError (the only error
            // resolve_target produces) → every actionable transition
            // reports target_required and the cursor does NOT advance.
            Err(err) => {
                for t in &actionable {
                    settle_skip(&mut report, t, "target_required", Some(err.message.clone()));
                }
                report.cursor_after = Some(cursor_before);
                return Ok(report);
            }
        }
    }

    let effective_socket = exec_socket_path.clone().unwrap_or_else(|| socket_path.clone());
    let deps = RunnerDeps {
        options: CallOptions {
            socket_path: Some(effective_socket.clone()),
            session: options.session.clone(),
            timeout_ms: options.timeout_ms,
            mutation: options.mutation,
        },
        wait_timeout_ms: config.wait_timeout_ms,
        log_max_bytes: config.log_max_bytes,
        stop_grace_ms: config.stop_grace_ms,
        stop_confirm_ms: config.stop_confirm_ms,
        session_key: session_key_for(&ResolveTargetOptions {
            session: None,
            socket_path: Some(effective_socket.clone()),
            mutation: true,
        })
        .ok(),
        host: None,
        platform: None,
    };

    // stopOnSettle script resolution is cached per (worktree root,
    // project id).
    let mut stop_resolution_cache: HashMap<String, Result<Vec<ResolvedScript>, String>> =
        HashMap::new();

    for t in &items {
        if t.kind != "settled" {
            continue;
        }
        macro_rules! skip {
            ($reason:expr) => {{
                settle_skip(&mut report, t, &$reason, None);
                continue;
            }};
            ($reason:expr, $detail:expr) => {{
                settle_skip(&mut report, t, &$reason, Some($detail.to_string()));
                continue;
            }};
        }

        // Within-batch collapse.
        if supersede_seq.get(&t.pane_id).copied().unwrap_or(0.0) > t.seq {
            skip!("settle_superseded");
        }
        // Idempotency: a run already fired for this exact transition seq.
        if fired_transition_seqs.contains(&t.seq.to_bits()) {
            skip!("already_fired");
        }

        // 1. cwd → repo group identity.
        let cwd = match &t.cwd {
            Some(c) if !c.is_empty() => c.clone(),
            _ => skip!("cwd_unavailable"),
        };
        if !Path::new(&cwd).exists() {
            skip!("cwd_gone", cwd.clone());
        }
        let info: RepoInfo = match resolve_repo(&cwd, &git_options) {
            Ok(i) => i,
            Err(err) => skip!(err.kind.as_str()),
        };
        let worktree_root = canonical_repo_root(&info.root);
        let common_dir = canonical_repo_root(&info.git_common_dir);

        let fresh = load_state().map_err(transport_err)?;
        let project = match match_project(&fresh, &common_dir, timeout_ms) {
            Ok(p) => p,
            Err((reason, detail)) => {
                if let Some(d) = detail {
                    skip!(reason, d);
                } else {
                    skip!(reason);
                }
            }
        };

        // 2. Layered script resolution on the settled pane's worktree.
        let resolved = resolve_scripts_safe(&worktree_root, Some(&project.id), env_default);
        let scripts = match resolved {
            ScriptResolution::Ok(s) => s,
            ScriptResolution::Err { kind, message } => skip!(kind, message),
        };

        // 3. stopOnSettle FIRST (pre-drain run snapshot).
        let mut by_project: HashMap<String, Vec<ScriptRun>> = HashMap::new();
        for r in runs_before.runs.values() {
            if r.result == "running"
                && canonical_repo_root(&r.repo.root) == worktree_root
            {
                by_project
                    .entry(r.project_id.clone())
                    .or_default()
                    .push(r.clone());
            }
        }
        let mut project_ids: Vec<String> = by_project.keys().cloned().collect();
        project_ids.sort();
        for project_id in project_ids {
            let runs = by_project.remove(&project_id).unwrap_or_default();
            let cache_key = format!("{worktree_root} {project_id}");
            if !stop_resolution_cache.contains_key(&cache_key) {
                let again = resolve_scripts_safe(&worktree_root, Some(&project_id), env_default);
                let entry = match again {
                    ScriptResolution::Ok(s) => Ok(s),
                    ScriptResolution::Err { kind, message } => {
                        Err(format!("{kind}: {message}"))
                    }
                };
                stop_resolution_cache.insert(cache_key.clone(), entry);
            }
            let cached = stop_resolution_cache.get(&cache_key).unwrap();
            let resolved_scripts = match cached {
                Ok(s) => s,
                Err(e) => skip!("stop_script_resolution_failed", e.clone()),
            };
            for run in &runs {
                let script = resolved_scripts
                    .iter()
                    .find(|s| s.id == run.script.id)
                    .or_else(|| resolved_scripts.iter().find(|s| s.name == run.script.name));
                if script.and_then(|s| s.stop_on_settle) != Some(true) {
                    continue;
                }
                match stop_runs(&run.run_id, &deps) {
                    Ok(outcomes) => {
                        for outcome in outcomes {
                            report.stopped.push(SettleStop {
                                run_id: outcome.run.run_id,
                                project_id: outcome.run.project_id,
                                script: outcome.run.script.name,
                                pane_id: outcome.run.pane_id,
                                action: outcome.action.to_string(),
                                transition_seq: t.seq,
                            });
                        }
                    }
                    Err(err) => skip!("stop_failed", err.message),
                }
            }
        }

        // 4. runOnSettle fires through the unchanged ADR-0010 runner.
        let flagged: Vec<&ResolvedScript> = scripts
            .iter()
            .filter(|s| s.run_on_settle == Some(true))
            .collect();
        if flagged.is_empty() {
            skip!("no_run_on_settle_scripts");
        }
        let mut remote: Option<String> = None;
        if let Ok(r) = repo_remote_identity(&worktree_root, &git_options) {
            remote = r;
        }
        for script in flagged {
            let run_script = crate::runs::RunScriptRef {
                id: script.id.clone(),
                name: script.name.clone(),
                command: script.command.clone(),
                source: script.source.to_string(),
                extra: Default::default(),
            };
            match start_run(
                StartRunInput {
                    project: &project,
                    script: run_script,
                    repo_root: worktree_root.clone(),
                    remote: remote.clone(),
                    trigger: Some(RunTrigger {
                        kind: INBOX_SETTLED_SOURCE.to_string(),
                        pane_id: Some(t.pane_id.clone()),
                        transition_seq: Some(t.seq),
                        transition_at: Some(t.at.clone()),
                        ..Default::default()
                    }),
                    shell: None,
                },
                &deps,
            ) {
                Ok(run) => {
                    fired_transition_seqs.insert(t.seq.to_bits());
                    report.fired.push(TriggerFire {
                        run_id: run.run_id,
                        project_id: project.id.clone(),
                        script: script.name.clone(),
                        worktree_path: worktree_root.clone(),
                        result: run.result.clone(),
                        source: Some(INBOX_SETTLED_SOURCE.to_string()),
                        pane_id: Some(t.pane_id.clone()),
                        transition_seq: Some(t.seq),
                    });
                }
                Err(err) => {
                    if is_connection_error(&err) {
                        settle_skip(&mut report, t, "session_unreachable", Some(err.message));
                    } else {
                        settle_skip(&mut report, t, "run_start_failed", Some(err.message));
                    }
                }
            }
        }
    }

    // Cursor advances to head ONLY after the batch is processed.
    let session_key_for_cursor = session_key.clone();
    update_state(|s| {
        s.settle_cursors
            .insert(session_key_for_cursor, head_seq_after);
    })
    .map_err(transport_err)?;
    report.cursor_after = Some(head_seq_after);
    Ok(report)
}
