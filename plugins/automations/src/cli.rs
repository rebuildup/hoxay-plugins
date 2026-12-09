//! rebuildup.automations CLI — versioned structured interface
//! (`herdr-plugins.automations/v1`, STABLE per Issue #137/#144–#147).
//! Rust port of `src/cli.ts`.
//!
//! Output contract: one JSON document on stdout for success, one JSON
//! error object on stderr, exit 0 / 1 / 2 (usage). The plugin holds no
//! clock and no daemon — every command takes the wall clock at
//! invocation; occurrence math is deterministic (ADR-0022).

use std::path::Path;

use hoxay_herdr_client::target::{resolve_socket_path, ResolveTargetOptions};
use serde_json::{json, Map, Value};

use crate::execute::{self, CallOptions};
use crate::model::{
    next_occurrence_after, AutomationsError, HOOK_EVENT_NAMES, CONTRACT, PLUGIN_ID, RUN_STATUSES,
};
use crate::registry::{
    self, create_task, delete_task, finalize_run, list_runs, list_task_views, materialize_missed,
    prepare_event_tick, prepare_fire, prepare_tick, remove_driver, run_now, set_task_enabled,
    start_run, task_view, update_task, upsert_driver, CreateTaskInput, ListRunsOptions,
    ListTasksOptions, RunFinal, UpdateTaskInput,
};
use crate::scheduler::{self, scheduler_adapter_for, AdapterResult, ScheduleStatus, TickCommand};
use crate::state::{
    load_state, peek_registry, session_key_for, session_registry, update_state, AutomationsState,
    SessionRegistry, StateError,
};

pub const PLUGIN_VERSION: &str = "0.8.0";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

// ---------------------------------------------------------------------------
// Capability document
// ---------------------------------------------------------------------------

pub fn capability_document() -> Value {
    json!({
        "contract": CONTRACT,
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "build": hoxay_herdr_client::plugin_build_info!(),
        "contract_status": "stable",
        "commands": [
            "capability", "create", "list", "get", "update", "set-enabled",
            "delete", "run-now", "runs", "reconcile", "fire", "tick",
            "watch", "schedule",
        ],
        "mutation_commands": [
            "create", "update", "set-enabled", "delete", "run-now",
            "reconcile", "fire", "tick", "watch", "schedule install",
            "schedule uninstall", "schedule status",
        ],
        // Additive per-command metadata (#263 shared policy,
        // docs/contracts/README.md). `schedule` bare only validates the
        // subcommand (install|uninstall|status — all mutations, keyed
        // below); `tick`/`watch`/`fire` are daemon-class driver commands
        // and omit `idempotent` (excluded from retry semantics).
        "command_metadata": {
            "capability": {"kind": "read", "idempotent": true, "coalesce": true},
            "help": {"kind": "read", "idempotent": true, "coalesce": true},
            "list": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "get": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "runs": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "schedule": {"kind": "read", "idempotent": true, "coalesce": true},
            "create": {"kind": "mutation"},
            "update": {"kind": "mutation", "idempotent": true},
            "set-enabled": {"kind": "mutation", "idempotent": true},
            "delete": {"kind": "mutation"},
            "run-now": {"kind": "mutation"},
            "reconcile": {"kind": "mutation", "idempotent": true},
            "fire": {"kind": "mutation"},
            "tick": {"kind": "mutation"},
            "watch": {"kind": "mutation"},
            "schedule install": {"kind": "mutation", "idempotent": true},
            "schedule uninstall": {"kind": "mutation", "idempotent": true},
            "schedule status": {"kind": "mutation"},
        },
        "planned_commands": [],
        "schedules": ["interval", "fixed_time", "once", "event"],
        "reserved_schedules": ["webhook"],
        "hook_entrypoint": "./bin/automations hook",
        "hook_events": HOOK_EVENT_NAMES,
        "state_file": "state.json",
    })
}

// ---------------------------------------------------------------------------
// Arg parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct CliOptions {
    command: String,
    args: Vec<String>,
    session: Option<String>,
    socket_path: Option<String>,
    timeout_ms: Option<u64>,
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
        args: vec![],
        session: None,
        socket_path: None,
        timeout_ms: None,
    };
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--session" {
            i += 1;
            options.session = args.get(i).cloned();
        } else if arg == "--socket" {
            i += 1;
            options.socket_path = args.get(i).cloned();
        } else if arg == "--timeout" {
            i += 1;
            if let Some(v) = args.get(i).and_then(|s| s.parse::<f64>().ok()) {
                if v.is_finite() && v > 0.0 {
                    options.timeout_ms = Some(v as u64);
                }
            }
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }
    options.args = rest;
    options
}

// ---------------------------------------------------------------------------
// Errors / output
// ---------------------------------------------------------------------------

enum AppError {
    /// `help` — prints usage text, exit 0.
    Help,
    /// Usage error → exit 2, code "usage".
    Usage(String),
    /// Structured plugin error → exit 1 with its code.
    Automations(AutomationsError),
    /// Immediate emitError with explicit code (e.g. socket_unavailable).
    Emit { code: String, message: String, task_id: Option<String> },
    Other(String),
}

impl From<AutomationsError> for AppError {
    fn from(e: AutomationsError) -> Self {
        AppError::Automations(e)
    }
}
impl From<StateError> for AppError {
    fn from(e: StateError) -> Self {
        match e {
            StateError::Automations(a) => AppError::Automations(a),
            StateError::Other(m) => AppError::Other(m),
        }
    }
}

fn usage(message: impl Into<String>) -> AppError {
    AppError::Usage(message.into())
}

fn emit(payload: Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("contract".into(), json!(CONTRACT));
    m.insert("ok".into(), json!(true));
    for (k, v) in payload {
        m.insert(k, v);
    }
    Value::Object(m)
}

fn emit_error_json(code: &str, message: &str, task_id: Option<&str>) -> String {
    let mut error = Map::new();
    error.insert("code".into(), json!(code));
    error.insert("message".into(), json!(message));
    if let Some(t) = task_id {
        error.insert("task_id".into(), json!(t));
    }
    let mut m = Map::new();
    m.insert("contract".into(), json!(CONTRACT));
    m.insert("ok".into(), json!(false));
    m.insert("error".into(), Value::Object(error));
    format!("{}\n", serde_json::to_string(&Value::Object(m)).unwrap_or_default())
}

fn emit_line(payload: &Value) -> String {
    format!("{}\n", serde_json::to_string(payload).unwrap_or_default())
}

fn error_exit_code(code: &str) -> i32 {
    if code == "usage" { 2 } else { 1 }
}

// ---------------------------------------------------------------------------
// Flag helpers
// ---------------------------------------------------------------------------

struct FlagValue {
    value: Option<String>,
    rest: Vec<String>,
}

fn take_flag(args: &[String], name: &str) -> Result<FlagValue, AppError> {
    if let Some(idx) = args.iter().position(|a| a == name) {
        let value = args.get(idx + 1).ok_or_else(|| usage(format!("{} requires a value", name)))?;
        let mut rest = args[..idx].to_vec();
        rest.extend_from_slice(&args[idx + 2..]);
        Ok(FlagValue {
            value: Some(value.clone()),
            rest,
        })
    } else {
        Ok(FlagValue {
            value: None,
            rest: args.to_vec(),
        })
    }
}

struct HasFlag {
    present: bool,
    rest: Vec<String>,
}

fn has_flag(args: &[String], name: &str) -> HasFlag {
    if let Some(idx) = args.iter().position(|a| a == name) {
        let mut rest = args[..idx].to_vec();
        rest.extend_from_slice(&args[idx + 1..]);
        HasFlag { present: true, rest }
    } else {
        HasFlag { present: false, rest: args.to_vec() }
    }
}

fn parse_json_flag(value: Option<&str>, field: &str) -> Result<Option<Value>, AppError> {
    let Some(v) = value else { return Ok(None) };
    serde_json::from_str::<Value>(v)
        .map(Some)
        .map_err(|_| usage(format!("{} must be a valid JSON value", field)))
}

fn parse_misfire_flag(value: Option<&str>) -> Result<Option<String>, AppError> {
    match value {
        None => Ok(None),
        Some("skip") | Some("run_once") => Ok(Some(value.unwrap().to_string())),
        Some(_) => Err(usage("--misfire must be 'skip' or 'run_once'")),
    }
}

fn parse_bool_flag(value: Option<&str>, field: &str) -> Result<Option<bool>, AppError> {
    match value {
        None => Ok(None),
        Some("true") | Some("1") | Some("yes") => Ok(Some(true)),
        Some("false") | Some("0") | Some("no") => Ok(Some(false)),
        Some(_) => Err(usage(format!("{} must be true|false", field))),
    }
}

fn parse_positive_int(value: Option<&str>, field: &str) -> Result<Option<usize>, AppError> {
    let Some(v) = value else { return Ok(None) };
    match v.parse::<f64>() {
        Ok(n) if n.is_finite() && n.fract() == 0.0 && n > 0.0 && n <= usize::MAX as f64 => {
            Ok(Some(n as usize))
        }
        _ => Err(usage(format!("{} must be a positive integer", field))),
    }
}

fn require_task_id(args: &[String], command: &str) -> Result<(String, Vec<String>), AppError> {
    let task_id = args.first();
    match task_id {
        Some(id) if !id.starts_with("--") => Ok((id.clone(), args[1..].to_vec())),
        _ => Err(usage(format!("{} requires a task_id argument", command))),
    }
}

// ---------------------------------------------------------------------------
// Session helpers
// ---------------------------------------------------------------------------

fn session_key(options: &CliOptions) -> Result<String, AppError> {
    session_key_for(options.session.as_deref(), options.socket_path.as_deref())
        .map_err(|e| AppError::Other(e.message))
}

/// State-closure variant: errors must be `StateError` inside
/// `update_state` mutations.
fn registry_for_state<'a>(
    state: &'a mut AutomationsState,
    options: &CliOptions,
) -> Result<&'a mut SessionRegistry, StateError> {
    let key = session_key_for(options.session.as_deref(), options.socket_path.as_deref())
        .map_err(|e| StateError::Other(e.message))?;
    Ok(session_registry(state, &key))
}

fn task_view_for(options: &CliOptions, task_id: &str, now: i64) -> Result<Value, AppError> {
    let state = load_state()?;
    let key = session_key(options)?;
    let Some(registry) = peek_registry(&state, &key) else {
        return Err(AutomationsError::with_task(
            "task_not_found",
            format!("unknown task_id '{}'", task_id),
            task_id,
        )
        .into());
    };
    task_view(registry, task_id, now).map_err(AppError::from)
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

fn cmd_create(options: &CliOptions) -> Result<Value, AppError> {
    let mut args = options.args.clone();
    let name = take_flag(&args, "--name")?;
    args = name.rest;
    let prompt = take_flag(&args, "--prompt")?;
    args = prompt.rest;
    let schedule = take_flag(&args, "--schedule")?;
    args = schedule.rest;
    let destination = take_flag(&args, "--destination")?;
    args = destination.rest;
    let misfire = take_flag(&args, "--misfire")?;
    args = misfire.rest;
    let enabled = take_flag(&args, "--enabled")?;
    args = enabled.rest;
    let created_by = take_flag(&args, "--created-by")?;
    args = created_by.rest;
    if !args.is_empty() {
        return Err(usage(format!("create: unexpected argument '{}'", args[0])));
    }
    if name.value.is_none()
        || prompt.value.is_none()
        || schedule.value.is_none()
        || destination.value.is_none()
    {
        return Err(usage(
            "create requires --name, --prompt, --schedule <json>, --destination <json>",
        ));
    }
    let schedule_json = parse_json_flag(schedule.value.as_deref(), "--schedule")?;
    let destination_json = parse_json_flag(destination.value.as_deref(), "--destination")?;
    let misfire_parsed = parse_misfire_flag(misfire.value.as_deref())?;
    let enabled_parsed = parse_bool_flag(enabled.value.as_deref(), "--enabled")?;
    let now = now_ms();
    let task = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        create_task(
            registry,
            CreateTaskInput {
                name: name.value.clone(),
                prompt: prompt.value.clone(),
                schedule: schedule_json.clone(),
                destination: destination_json.clone(),
                misfire: misfire_parsed.clone(),
                enabled: enabled_parsed,
                created_by: created_by.value.clone(),
            },
            now,
        )
        .map_err(StateError::from)
    })?;
    let view = task_view_for(options, &task.task_id, now)?;
    let mut m = Map::new();
    m.insert("task".into(), view);
    Ok(emit(m))
}

fn cmd_list(options: &CliOptions) -> Result<Value, AppError> {
    let mut args = options.args.clone();
    let enabled = take_flag(&args, "--enabled")?;
    args = enabled.rest;
    let limit_flag = take_flag(&args, "--limit")?;
    args = limit_flag.rest;
    if !args.is_empty() {
        return Err(usage(format!("list: unexpected argument '{}'", args[0])));
    }
    let enabled_filter = parse_bool_flag(enabled.value.as_deref(), "--enabled")?;
    let limit = parse_positive_int(limit_flag.value.as_deref(), "--limit")?;
    let now = now_ms();
    let state = load_state()?;
    let key = session_key(options)?;
    let mut tasks = match peek_registry(&state, &key) {
        Some(registry) => list_task_views(
            registry,
            &ListTasksOptions {
                enabled: enabled_filter,
                now_ms: now,
            },
        ),
        None => vec![],
    };
    if let Some(l) = limit {
        tasks.truncate(l);
    }
    let mut m = Map::new();
    m.insert("tasks".into(), Value::Array(tasks));
    Ok(emit(m))
}

fn cmd_get(options: &CliOptions) -> Result<Value, AppError> {
    let (task_id, rest) = require_task_id(&options.args, "get")?;
    if !rest.is_empty() {
        return Err(usage(format!("get: unexpected argument '{}'", rest[0])));
    }
    let now = now_ms();
    let view = task_view_for(options, &task_id, now)?;
    let mut m = Map::new();
    m.insert("task".into(), view);
    Ok(emit(m))
}

fn cmd_update(options: &CliOptions) -> Result<Value, AppError> {
    let (task_id, rest) = require_task_id(&options.args, "update")?;
    let mut args = rest;
    let name = take_flag(&args, "--name")?;
    args = name.rest;
    let prompt = take_flag(&args, "--prompt")?;
    args = prompt.rest;
    let schedule = take_flag(&args, "--schedule")?;
    args = schedule.rest;
    let destination = take_flag(&args, "--destination")?;
    args = destination.rest;
    let misfire = take_flag(&args, "--misfire")?;
    args = misfire.rest;
    if !args.is_empty() {
        return Err(usage(format!("update: unexpected argument '{}'", args[0])));
    }
    if name.value.is_none()
        && prompt.value.is_none()
        && schedule.value.is_none()
        && destination.value.is_none()
        && misfire.value.is_none()
    {
        return Err(usage(
            "update requires at least one of --name/--prompt/--schedule/--destination/--misfire",
        ));
    }
    let schedule_json = parse_json_flag(schedule.value.as_deref(), "--schedule")?;
    let destination_json = parse_json_flag(destination.value.as_deref(), "--destination")?;
    let misfire_val = parse_misfire_flag(misfire.value.as_deref())?;
    let now = now_ms();
    update_state(|state| {
        let registry = registry_for_state(state, options)?;
        update_task(
            registry,
            &task_id,
            UpdateTaskInput {
                name: name.value.clone(),
                prompt: prompt.value.clone(),
                schedule: schedule_json.clone(),
                destination: destination_json.clone(),
                misfire: misfire_val.clone(),
            },
            now,
        )
        .map_err(StateError::from)
    })?;
    let view = task_view_for(options, &task_id, now)?;
    let mut m = Map::new();
    m.insert("task".into(), view);
    Ok(emit(m))
}

fn cmd_set_enabled(options: &CliOptions) -> Result<Value, AppError> {
    let (task_id, rest) = require_task_id(&options.args, "set-enabled")?;
    let value = rest.first().cloned();
    if value.is_none() || rest.len() > 1 {
        return Err(usage("set-enabled requires <task_id> <true|false>"));
    }
    let enabled = parse_bool_flag(value.as_deref(), "enabled")?;
    let Some(enabled) = enabled else {
        return Err(usage("set-enabled requires <true|false>"));
    };
    let now = now_ms();
    update_state(|state| {
        let registry = registry_for_state(state, options)?;
        set_task_enabled(registry, &task_id, enabled, now).map_err(StateError::from)
    })?;
    let view = task_view_for(options, &task_id, now)?;
    let mut m = Map::new();
    m.insert("task".into(), view);
    Ok(emit(m))
}

fn cmd_delete(options: &CliOptions) -> Result<Value, AppError> {
    let (task_id, rest) = require_task_id(&options.args, "delete")?;
    if !rest.is_empty() {
        return Err(usage(format!("delete: unexpected argument '{}'", rest[0])));
    }
    let (tid, runs_removed) = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        delete_task(registry, &task_id).map_err(StateError::from)
    })?;
    let mut m = Map::new();
    m.insert("task_id".into(), json!(tid));
    m.insert("runs_removed".into(), json!(runs_removed));
    Ok(emit(m))
}

// ---------------------------------------------------------------------------
// Run execution plumbing (#145)
// ---------------------------------------------------------------------------

fn transport_for(options: &CliOptions) -> CallOptions {
    CallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: options.timeout_ms,
    }
}

/// Connectivity preflight (contract §Missed-run): an unreachable herdr
/// is a transport error — exit non-zero, NO run record fabricated.
fn preflight_transport(options: &CliOptions) -> Result<(), AppError> {
    if let Err(e) = execute::preflight_session_snapshot(&transport_for(options)) {
        return Err(AppError::Emit {
            code: "socket_unavailable".to_string(),
            message: format!("herdr unreachable: {}", e),
            task_id: None,
        });
    }
    Ok(())
}

struct DeliveryReport {
    run_id: String,
    task_id: String,
    status: String,
}

fn delivery_report_json(r: &DeliveryReport) -> Value {
    json!({
        "run_id": r.run_id,
        "task_id": r.task_id,
        "status": r.status,
    })
}

/// Deliver a `running` run outside the state lock, then finalize.
fn deliver_and_finalize(options: &CliOptions, run_id: &str) -> Result<DeliveryReport, AppError> {
    let transport = transport_for(options);
    // Fresh read: the task may have been updated between prepare and now.
    let state = load_state()?;
    let key = session_key(options)?;
    let registry = peek_registry(&state, &key);
    let run = registry.and_then(|r| r.runs.get(run_id));
    let (run, registry) = match (registry, run) {
        (Some(reg), Some(run)) => (run.clone(), reg),
        _ => {
            return Err(AppError::Emit {
                code: "error".to_string(),
                message: format!("run '{}' disappeared before delivery", run_id),
                task_id: None,
            })
        }
    };
    let Some(task) = registry.tasks.get(&run.task_id).cloned() else {
        return Err(AppError::Emit {
            code: "task_not_found".to_string(),
            message: format!("task '{}' missing before delivery", run.task_id),
            task_id: Some(run.task_id.clone()),
        });
    };
    let outcome = execute::deliver(&task, &run, &transport);
    let finished = update_state(|s| {
        let reg = registry_for_state(s, options)?;
        let result = Some(outcome.result.clone().unwrap_or(Value::Null));
        finalize_run(
            reg,
            run_id,
            RunFinal {
                status: outcome.status.clone(),
                finished_at_ms: now_ms(),
                result,
                error: outcome.error.clone().map(Some),
                destination_snapshot: Some(outcome.destination_snapshot.clone()),
            },
        )
        .map_err(StateError::from)
    })?;
    Ok(DeliveryReport {
        run_id: finished.run_id,
        task_id: finished.task_id,
        status: finished.status,
    })
}

// ---------------------------------------------------------------------------
// fire / tick / watch / schedule (#145)
// ---------------------------------------------------------------------------

fn cmd_fire(options: &CliOptions) -> Result<Value, AppError> {
    let (task_id, rest) = require_task_id(&options.args, "fire")?;
    let scheduled_for = take_flag(&rest, "--scheduled-for")?;
    if !scheduled_for.rest.is_empty() {
        return Err(usage(format!(
            "fire: unexpected argument '{}'",
            scheduled_for.rest[0]
        )));
    }
    let Some(sf) = scheduled_for.value.clone() else {
        return Err(usage("fire requires --scheduled-for <iso8601>"));
    };
    preflight_transport(options)?;
    let now = now_ms();
    let prep = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        prepare_fire(registry, &task_id, &sf, now).map_err(StateError::from)
    })?;
    if prep.action == "existing" {
        let mut m = Map::new();
        m.insert("run".into(), serde_json::to_value(&prep.run).unwrap_or(Value::Null));
        m.insert("deduplicated".into(), json!(true));
        return Ok(emit(m));
    }
    let delivered = deliver_and_finalize(options, &prep.run.run_id)?;
    let mut m = Map::new();
    m.insert("run".into(), delivery_report_json(&delivered));
    m.insert("deduplicated".into(), json!(false));
    Ok(emit(m))
}

struct TickSummary {
    tasks_scanned: usize,
    fired: Vec<DeliveryReport>,
    missed_materialized: usize,
    events: EventSummary,
}

struct EventSummary {
    consumed: usize,
    fired: usize,
    suppressed: usize,
    deduplicated: usize,
    pending: usize,
    dropped: i64,
}

/// One tick pass: prepare under the lock, deliver each pending run.
fn run_tick_once(options: &CliOptions) -> Result<TickSummary, AppError> {
    preflight_transport(options)?;
    let now = now_ms();
    let (time_prep, event_prep) = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        let time = prepare_tick(registry, now).map_err(StateError::from)?;
        let events = prepare_event_tick(registry, now).map_err(StateError::from)?;
        Ok::<(registry::TickPrep, registry::EventTickPrep), StateError>((time, events))
    })?;
    let mut fired = Vec::new();
    for run in time_prep.pending.iter().chain(event_prep.pending.iter()) {
        fired.push(deliver_and_finalize(options, &run.run_id)?);
    }
    // Dropped-mark total is read post-mutation.
    let state = load_state()?;
    let key = session_key(options)?;
    let dropped = peek_registry(&state, &key)
        .map(|r| r.pending_events_dropped)
        .unwrap_or(0);
    Ok(TickSummary {
        tasks_scanned: time_prep.tasks_scanned,
        fired,
        missed_materialized: time_prep.missed_materialized,
        events: EventSummary {
            consumed: event_prep.consumed,
            fired: event_prep.fired,
            suppressed: event_prep.suppressed,
            deduplicated: event_prep.deduplicated,
            pending: event_prep.remaining,
            dropped,
        },
    })
}

fn tick_summary_json(s: &TickSummary) -> Value {
    json!({
        "tasks_scanned": s.tasks_scanned,
        "fired": s.fired.iter().map(delivery_report_json).collect::<Vec<_>>(),
        "missed_materialized": s.missed_materialized,
        "events": {
            "consumed": s.events.consumed,
            "fired": s.events.fired,
            "suppressed": s.events.suppressed,
            "deduplicated": s.events.deduplicated,
            "pending": s.events.pending,
            "dropped": s.events.dropped,
        },
    })
}

fn cmd_tick(options: &CliOptions) -> Result<Value, AppError> {
    if !options.args.is_empty() {
        return Err(usage(format!("tick: unexpected argument '{}'", options.args[0])));
    }
    let summary = run_tick_once(options)?;
    let mut m = Map::new();
    if let Value::Object(obj) = tick_summary_json(&summary) {
        for (k, v) in obj {
            m.insert(k, v);
        }
    }
    Ok(emit(m))
}

/// Host platform in TS `process.platform` vocabulary.
fn host_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn watch_driver_record(detail: &str) -> crate::model::DriverRecord {
    crate::model::DriverRecord {
        contract: CONTRACT.to_string(),
        driver_id: "watch".to_string(),
        kind: "watch".to_string(),
        status: "active".to_string(),
        detail: detail.to_string(),
        pid: Some(std::process::id() as i64),
        platform: Some(std::env::consts::OS.to_string()),
        entry: None,
        installed_at: None,
        updated_at: now_iso(),
    }
}

fn os_driver_record(
    platform: &str,
    status: &str,
    detail: &str,
) -> crate::model::DriverRecord {
    crate::model::DriverRecord {
        contract: CONTRACT.to_string(),
        driver_id: "os-scheduler".to_string(),
        kind: "os-scheduler".to_string(),
        status: status.to_string(),
        detail: detail.to_string(),
        pid: None,
        platform: Some(platform.to_string()),
        entry: Some(scheduler::TICK_ENTRY_LABEL.to_string()),
        installed_at: if status == "installed" {
            Some(now_iso())
        } else {
            None
        },
        updated_at: now_iso(),
    }
}

static WATCH_STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn watch_signal_handler(_sig: libc::c_int) {
    WATCH_STOPPING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Opt-in foreground driver (ADR-0022 §2). Returns the exit code path —
/// `watch` never returns an `emit` payload; it streams JSONL.
fn cmd_watch(options: &CliOptions) -> Result<Value, AppError> {
    let mut args = options.args.clone();
    let interval_flag = take_flag(&args, "--interval")?;
    args = interval_flag.rest;
    if !args.is_empty() {
        return Err(usage(format!("watch: unexpected argument '{}'", args[0])));
    }
    let interval_sec = interval_flag
        .value
        .as_deref()
        .unwrap_or("60")
        .parse::<f64>()
        .unwrap_or(f64::NAN);
    let cap_ms = if interval_sec.is_finite() && interval_sec > 0.0 {
        interval_sec
    } else {
        60.0
    } * 1000.0;

    update_state(|state| {
        let registry = registry_for_state(state, options)?;
        upsert_driver(registry, watch_driver_record(&format!("watch process pid {}", std::process::id())));
        Ok::<(), StateError>(())
    })?;
    let started_line = emit_line(&json!({
        "contract": CONTRACT,
        "type": "watch.started",
        "pid": std::process::id(),
        "interval_ms": cap_ms as i64,
        "at": now_iso(),
    }));
    print!("{}", started_line);
    let _ = std::io::Write::flush(&mut std::io::stdout());

    // Signal handling: SIGINT/SIGTERM stop cleanly.
    WATCH_STOPPING.store(false, std::sync::atomic::Ordering::SeqCst);
    #[cfg(unix)]
    unsafe {
        let handler: extern "C" fn(libc::c_int) = watch_signal_handler;
        libc::signal(libc::SIGINT, handler as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handler as libc::sighandler_t);
    }
    #[cfg(windows)]
    {
        // Best-effort: SetConsoleCtrlHandler via windows-sys is not a dep;
        // watch on Windows relies on process termination (documented).
    }

    loop {
        if WATCH_STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        match run_tick_once(options) {
            Ok(summary) => {
                let line = emit_line(&json!({
                    "contract": CONTRACT,
                    "type": "watch.tick",
                    "tasks_scanned": summary.tasks_scanned,
                    "fired": summary.fired.iter().map(delivery_report_json).collect::<Vec<_>>(),
                    "missed_materialized": summary.missed_materialized,
                    "events": {
                        "consumed": summary.events.consumed,
                        "fired": summary.events.fired,
                        "suppressed": summary.events.suppressed,
                        "deduplicated": summary.events.deduplicated,
                        "pending": summary.events.pending,
                        "dropped": summary.events.dropped,
                    },
                    "at": now_iso(),
                }));
                print!("{}", line);
            }
            Err(e) => {
                let msg = match &e {
                    AppError::Automations(a) => a.message.clone(),
                    AppError::Other(m) => m.clone(),
                    AppError::Usage(m) => m.clone(),
                    AppError::Emit { message, .. } => message.clone(),
                    AppError::Help => "help".to_string(),
                };
                let line = emit_line(&json!({
                    "contract": CONTRACT,
                    "type": "watch.error",
                    "error": msg,
                    "at": now_iso(),
                }));
                print!("{}", line);
            }
        }
        let _ = std::io::Write::flush(&mut std::io::stdout());
        if WATCH_STOPPING.load(std::sync::atomic::Ordering::SeqCst) {
            break;
        }
        // Sleep until the next due occurrence, capped at --interval.
        let mut sleep_ms = cap_ms;
        if let Ok(state) = load_state() {
            if let Ok(key) = session_key(options) {
                if let Some(registry) = peek_registry(&state, &key) {
                    let now = now_ms();
                    let mut next_due = f64::INFINITY;
                    for task in registry.tasks.values() {
                        if !task.enabled {
                            continue;
                        }
                        if let Some(next) = next_occurrence_after(task, now) {
                            let n = next as f64;
                            if n < next_due {
                                next_due = n;
                            }
                        }
                    }
                    if next_due.is_finite() {
                        sleep_ms = ((next_due - now as f64).max(1_000.0))
                            .min(cap_ms);
                    }
                }
            }
        }
        // Refresh the driver heartbeat each loop.
        let _ = update_state(|state| {
            let registry = registry_for_state(state, options)?;
            upsert_driver(registry, watch_driver_record(&format!("watch process pid {}", std::process::id())));
            Ok::<(), StateError>(())
        });
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms.max(1.0) as u64));
    }

    let _ = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        remove_driver(registry, "watch");
        Ok::<(), StateError>(())
    });
    // The loop only exits via the stop flag — reason is always "signal".
    let reason = "signal";
    let line = emit_line(&json!({
        "contract": CONTRACT,
        "type": "watch.stopped",
        "reason": reason,
        "at": now_iso(),
    }));
    print!("{}", line);
    let _ = std::io::Write::flush(&mut std::io::stdout());
    Ok(Value::Null)
}

fn tick_command_for(options: &CliOptions) -> Result<TickCommand, AppError> {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| AppError::Other(e.to_string()))?;
    let socket = match &options.socket_path {
        Some(sp) if !sp.trim().is_empty() => {
            let p = Path::new(sp);
            if p.is_absolute() {
                sp.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(p).to_string_lossy().into_owned())
                    .unwrap_or_else(|_| sp.clone())
            }
        }
        _ => resolve_socket_path(&ResolveTargetOptions {
            session: options.session.clone(),
            socket_path: None,
            mutation: false,
        })
        .map_err(|e| AppError::Other(e.message))?,
    };
    Ok(TickCommand {
        exe,
        socket_path: socket,
    })
}

fn cmd_schedule(options: &CliOptions) -> Result<Value, AppError> {
    let sub = options.args.first().cloned();
    let rest = options.args.get(1..).unwrap_or(&[]).to_vec();
    let Some(sub) = sub else {
        return Err(usage("schedule requires install|uninstall|status"));
    };
    if !["install", "uninstall", "status"].contains(&sub.as_str()) {
        return Err(usage("schedule requires install|uninstall|status"));
    }
    if !rest.is_empty() {
        return Err(usage(format!("schedule {}: unexpected argument '{}'", sub, rest[0])));
    }
    let platform = host_platform();
    let adapter = scheduler_adapter_for(platform);
    if sub == "install" {
        let cmd = tick_command_for(options)?;
        let result: AdapterResult = adapter.install(&cmd)?;
        update_state(|state| {
            let registry = registry_for_state(state, options)?;
            upsert_driver(
                registry,
                os_driver_record(
                    &adapter.platform,
                    if result.ok { "installed" } else { "error" },
                    &result.detail,
                ),
            );
            Ok::<(), StateError>(())
        })?;
        if !result.ok {
            return Err(AppError::Emit {
                code: "error".to_string(),
                message: result.detail,
                task_id: None,
            });
        }
        let mut m = Map::new();
        m.insert("driver".into(), json!("os-scheduler"));
        m.insert("platform".into(), json!(adapter.platform));
        m.insert("detail".into(), json!(result.detail));
        return Ok(emit(m));
    }
    if sub == "uninstall" {
        let result = adapter.uninstall()?;
        update_state(|state| {
            let registry = registry_for_state(state, options)?;
            remove_driver(registry, "os-scheduler");
            Ok::<(), StateError>(())
        })?;
        if !result.ok {
            return Err(AppError::Emit {
                code: "error".to_string(),
                message: result.detail,
                task_id: None,
            });
        }
        let mut m = Map::new();
        m.insert("driver".into(), json!("os-scheduler"));
        m.insert("platform".into(), json!(adapter.platform));
        m.insert("detail".into(), json!(result.detail));
        return Ok(emit(m));
    }
    // status
    let st = adapter.status()?;
    let record_status = match st.state {
        ScheduleStatus::Installed => "installed",
        ScheduleStatus::Error => "error",
        _ => "stale",
    };
    update_state(|state| {
        let registry = registry_for_state(state, options)?;
        upsert_driver(
            registry,
            os_driver_record(&adapter.platform, record_status, &st.detail),
        );
        Ok::<(), StateError>(())
    })?;
    let mut m = Map::new();
    m.insert(
        "schedule".into(),
        json!({
            "platform": adapter.platform,
            "state": st.state.as_str(),
            "detail": st.detail,
        }),
    );
    Ok(emit(m))
}

fn cmd_run_now(options: &CliOptions) -> Result<Value, AppError> {
    let (task_id, rest) = require_task_id(&options.args, "run-now")?;
    if !rest.is_empty() {
        return Err(usage(format!("run-now: unexpected argument '{}'", rest[0])));
    }
    preflight_transport(options)?;
    let now = now_ms();
    let run = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        run_now(registry, &task_id, now).map_err(StateError::from)
    })?;
    let run_id = run.run_id.clone();
    update_state(|state| {
        let registry = registry_for_state(state, options)?;
        start_run(registry, &run_id, now_ms()).map_err(StateError::from)
    })?;
    let delivered = deliver_and_finalize(options, &run_id)?;
    let mut m = Map::new();
    m.insert("run".into(), delivery_report_json(&delivered));
    Ok(emit(m))
}

fn cmd_runs(options: &CliOptions) -> Result<Value, AppError> {
    let mut args = options.args.clone();
    let task = take_flag(&args, "--task")?;
    args = task.rest;
    let status = take_flag(&args, "--status")?;
    args = status.rest;
    let limit = take_flag(&args, "--limit")?;
    args = limit.rest;
    let stored_only = has_flag(&args, "--stored-only");
    args = stored_only.rest;
    if !args.is_empty() {
        return Err(usage(format!("runs: unexpected argument '{}'", args[0])));
    }
    let mut status_filter: Option<String> = None;
    if let Some(s) = &status.value {
        if !RUN_STATUSES.contains(&s.as_str()) {
            return Err(usage(format!(
                "runs: --status must be one of {}",
                RUN_STATUSES.join("|")
            )));
        }
        status_filter = Some(s.clone());
    }
    let limit_n = parse_positive_int(limit.value.as_deref(), "--limit")?;
    let now = now_ms();
    let state = load_state()?;
    let key = session_key(options)?;
    let runs = match peek_registry(&state, &key) {
        Some(registry) => list_runs(
            registry,
            &ListRunsOptions {
                task_id: task.value.as_deref(),
                status: status_filter.as_deref(),
                include_missed: !stored_only.present,
                limit: limit_n,
                now_ms: now,
            },
        )
        .iter()
        .map(|v| v.to_json())
        .collect::<Vec<_>>(),
        None => vec![],
    };
    let mut m = Map::new();
    m.insert("runs".into(), Value::Array(runs));
    Ok(emit(m))
}

fn cmd_reconcile(options: &CliOptions) -> Result<Value, AppError> {
    let mut args = options.args.clone();
    let task = take_flag(&args, "--task")?;
    args = task.rest;
    if !args.is_empty() {
        return Err(usage(format!("reconcile: unexpected argument '{}'", args[0])));
    }
    let now = now_ms();
    let written = update_state(|state| {
        let registry = registry_for_state(state, options)?;
        materialize_missed(registry, task.value.as_deref(), now, None).map_err(StateError::from)
    })?;
    let mut m = Map::new();
    m.insert("materialized".into(), json!(written));
    Ok(emit(m))
}

fn help_text() -> &'static str {
    "rebuildup.automations — scheduled agent runs (contract herdr-plugins.automations/v1, stable)\ncommands:\n  capability\n  create --name N --prompt P --schedule '<json>' --destination '<json>' [--misfire skip|run_once] [--enabled true|false] [--created-by cli]\n  list [--enabled true|false] [--limit N]\n  get <task_id>\n  update <task_id> [--name N] [--prompt P] [--schedule '<json>'] [--destination '<json>'] [--misfire skip|run_once]\n  set-enabled <task_id> <true|false>\n  delete <task_id>\n  run-now <task_id>\n  runs [--task <task_id>] [--status S] [--limit N] [--stored-only]\n  reconcile [--task <task_id>]\n  fire <task_id> --scheduled-for <iso8601>\n  tick\n  watch [--interval SEC]\n  schedule install|uninstall|status\nglobal flags: --session NAME --socket PATH --timeout MS\nevent triggers (#146): manifest [[events]] -> src/hook.ts records pending marks;\n  `tick` (OS scheduler/watch/manual) drains them into event runs.\nwebhook schedules: unsupported in v1 (upstream gap, ADR-0026)\nsee docs/contracts/generation/automations-v1.md and docs/specs/generation/automations.md\n"
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn dispatch(args: &[String]) -> Result<Value, AppError> {
    let options = parse_args(args);
    match options.command.as_str() {
            "capability" | "--capability" => Ok(capability_document()),
            "help" | "--help" | "-h" => Err(AppError::Help),
            "create" => cmd_create(&options),
            "list" => cmd_list(&options),
            "get" => cmd_get(&options),
            "update" => cmd_update(&options),
            "set-enabled" => cmd_set_enabled(&options),
            "delete" => cmd_delete(&options),
            "run-now" => cmd_run_now(&options),
            "runs" => cmd_runs(&options),
            "reconcile" => cmd_reconcile(&options),
            "fire" => cmd_fire(&options),
            "tick" => cmd_tick(&options),
            "watch" => cmd_watch(&options),
            "schedule" => cmd_schedule(&options),
        other => Err(usage(format!(
            "unknown command '{}' — see 'help' (registry: create/list/get/update/set-enabled/delete/run-now/runs/reconcile; drivers: fire/tick/watch/schedule)",
            other
        ))),
    }
}

fn app_error_parts(e: &AppError) -> (String, String, Option<String>, i32) {
    match e {
        AppError::Help => unreachable!(),
        AppError::Usage(m) => ("usage".to_string(), m.clone(), None, 2),
        AppError::Automations(a) => {
            (a.code.clone(), a.message.clone(), a.task_id.clone(), error_exit_code(&a.code))
        }
        AppError::Emit { code, message, task_id } => {
            (code.clone(), message.clone(), task_id.clone(), error_exit_code(code))
        }
        AppError::Other(m) => ("error".to_string(), m.clone(), None, 1),
    }
}

/// Binary entry: prints the JSON payload / error envelope and maps to
/// the documented exit codes. `watch` streams JSONL itself and returns
/// a Null payload marker (nothing extra printed).
pub fn run_cli(args: &[String]) -> i32 {
    match dispatch(args) {
        Ok(payload) => {
            if !payload.is_null() {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).unwrap_or_default()
                );
            }
            0
        }
        Err(AppError::Help) => {
            print!("{}", help_text());
            0
        }
        Err(e) => {
            let (code, message, task_id, exit) = app_error_parts(&e);
            eprint!("{}", emit_error_json(&code, &message, task_id.as_deref()));
            exit
        }
    }
}

/// Structured failure for in-process callers (the TUI bridge).
pub struct CliFailure {
    /// Error `code` (or "usage") — the TUI renders `kind: message`.
    pub kind: String,
    pub message: String,
    pub exit_code: i32,
}

/// In-process CLI entry — the same argv external consumers pass to the
/// `automations` binary. Returns the parsed JSON payload on success.
pub fn run_args(args: &[String]) -> Result<Value, CliFailure> {
    match dispatch(args) {
        Ok(payload) => Ok(payload),
        Err(AppError::Help) => Err(CliFailure {
            kind: "help".to_string(),
            message: help_text().to_string(),
            exit_code: 0,
        }),
        Err(e) => {
            let (kind, message, _task_id, exit_code) = app_error_parts(&e);
            Err(CliFailure {
                kind,
                message,
                exit_code,
            })
        }
    }
}
