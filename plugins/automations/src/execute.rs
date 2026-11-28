//! Run delivery for rebuildup.automations (#145, ADR-0023) — Rust port
//! of `src/execute.ts`.
//!
//! `deliver_run` performs the actual herdr socket work for one run
//! record: `destination.kind="pane"` → `agent.prompt` to the pane's
//! live agent; `destination.kind="launch"` → resolve the surface to a
//! fresh pane (`workspace.create` / `tab.create` / `pane.split`) then
//! `agent.start` + `agent.prompt`. Every outcome is OBSERVED — API
//! acceptance and `agent_status` reads only; PTY text is never parsed
//! (AGENTS §4).
//!
//! Transport (socket) failures are classified separately from
//! server-side rejections: callers preflight connectivity BEFORE
//! creating run records, and any failure after that point becomes an
//! honest `failed` run.

use hoxay_herdr_client::socket::{request, ClientError};
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use serde_json::{json, Map, Value};
use std::thread;
use std::time::Duration;

use crate::model::{Destination, LaunchSurface, RunError, RunRecord, TaskRecord};

/// Per-call options (TS `CallOptions`): `--session`, `--socket`,
/// `--timeout`.
#[derive(Debug, Clone, Default)]
pub struct CallOptions {
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
}

impl CallOptions {
    fn timeout_or_default(&self) -> u64 {
        self.timeout_ms.unwrap_or(10_000)
    }
}

/// Mirrors TS `socketFor` in agents.ts/panes.ts: an explicit `--socket`
/// wins verbatim (no conflict validation); otherwise the target
/// resolves by `--session`/ambient env with the implicit
/// default-session fallback allowed.
fn socket_for(options: &CallOptions) -> Result<String, String> {
    if let Some(socket) = &options.socket_path {
        return Ok(socket.clone());
    }
    resolve_target(&ResolveTargetOptions {
        session: options.session.clone(),
        socket_path: None,
        mutation: false,
    })
    .map(|t| t.socket_path)
    .map_err(|e| e.message)
}

fn call(options: &CallOptions, method: &str, params: Value) -> Result<Value, ClientError> {
    let socket = socket_for(options).map_err(|m| ClientError::Malformed(m))?;
    request(&socket, method, params, options.timeout_or_default())
}

fn as_record(value: &Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        json!({})
    }
}

// --- Delivery ---------------------------------------------------------------

/// `agent.get` — resolve a target to its live agent object; rejects
/// when unknown. Tolerant unwrap: `{agent: {...}}` envelope or bare.
fn agent_get(target: &str, options: &CallOptions) -> Result<Value, ClientError> {
    let result = call(options, "agent.get", json!({ "target": target }))?;
    let agent = result.get("agent").filter(|v| !v.is_null()).cloned().unwrap_or(result);
    Ok(as_record(&agent))
}

/// `agent.prompt` — submit text (no wait options, matching the TS call).
fn agent_prompt(target: &str, text: &str, options: &CallOptions) -> Result<Value, ClientError> {
    call(
        options,
        "agent.prompt",
        json!({ "target": target, "text": text }),
    )
}

struct AgentStartResult {
    agent: Value,
    argv: Vec<String>,
}

/// `agent.start` — launch a detected kind in an existing pane.
fn agent_start(
    name: &str,
    kind: &str,
    pane_id: &str,
    args: Option<&[String]>,
    timeout_ms: Option<u64>,
    options: &CallOptions,
) -> Result<AgentStartResult, ClientError> {
    let mut wire = Map::new();
    wire.insert("name".into(), json!(name));
    wire.insert("kind".into(), json!(kind));
    wire.insert("pane_id".into(), json!(pane_id));
    if let Some(a) = args {
        wire.insert("args".into(), json!(a));
    }
    if let Some(t) = timeout_ms {
        wire.insert("timeout_ms".into(), json!(t));
    }
    let result = call(options, "agent.start", Value::Object(wire))?;
    let inner = result
        .get("agent_started")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| result.clone());
    let agent = inner
        .get("agent")
        .filter(|v| !v.is_null())
        .or_else(|| result.get("agent").filter(|v| !v.is_null()))
        .cloned()
        .unwrap_or(Value::Null);
    let argv = inner
        .get("argv")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    Ok(AgentStartResult {
        agent: as_record(&agent),
        argv,
    })
}

fn workspace_create(
    label: &str,
    options: &CallOptions,
) -> Result<Value, ClientError> {
    call(
        options,
        "workspace.create",
        json!({ "label": label, "focus": false }),
    )
}

fn tab_create(
    workspace_id: &str,
    label: &str,
    options: &CallOptions,
) -> Result<Value, ClientError> {
    call(
        options,
        "tab.create",
        json!({ "workspace_id": workspace_id, "label": label, "focus": false }),
    )
}

fn pane_split(
    direction: &str,
    target_pane_id: &str,
    label: &str,
    options: &CallOptions,
) -> Result<Value, ClientError> {
    call(
        options,
        "pane.split",
        json!({
            "direction": direction,
            "target_pane_id": target_pane_id,
            "label": label,
            "focus": false,
        }),
    )
}

/// `session.snapshot` — cheap connectivity probe + pane listing for the
/// `{tab_id}` split path. Tolerant unwrap like the TS wrapper.
fn session_snapshot_panes(options: &CallOptions) -> Result<Vec<Value>, ClientError> {
    let result = call(options, "session.snapshot", json!({}))?;
    let snapshot = result
        .get("snapshot")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or(result);
    Ok(snapshot
        .get("panes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

// --- Prompt provenance ---------------------------------------------------------

/// Structured provenance prefix (ADR-0023 §1).
pub fn build_run_prompt(task: &TaskRecord, run: &RunRecord) -> String {
    let when = if run.trigger == "manual" {
        "manual run".to_string()
    } else {
        format!(
            "scheduled_for {}",
            run.scheduled_for.as_deref().unwrap_or("unknown")
        )
    };
    format!(
        "[automations] scheduled task {} (\"{}\") run {} — {}\n\n{}",
        task.task_id, task.name, run.run_id, when, task.prompt
    )
}

// --- Error classification ------------------------------------------------------

fn opt_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// herdr socket unreachable / client-side transport failure.
fn is_transport_error(err: &ClientError) -> bool {
    !matches!(err, ClientError::Rpc(_))
}

fn error_code(err: &ClientError) -> Option<String> {
    match err {
        ClientError::Rpc(e) => Some(e.code.clone()),
        _ => None,
    }
}

fn error_message(err: &ClientError) -> String {
    err.to_string()
}

fn destination_gone(code: &str, message: &str) -> bool {
    let re_tests = [
        "not_found",
        "no_such",
        "gone",
        "exited",
        "missing",
        "closed",
        "unknown agent",
    ];
    let hay = format!("{} {}", code, message).to_lowercase();
    re_tests.iter().any(|t| hay.contains(t))
}

/// Map a delivery failure to the run's honest error record.
fn run_error(err: &ClientError) -> RunError {
    if is_transport_error(err) {
        return RunError {
            code: "socket_unavailable".to_string(),
            message: format!(
                "herdr transport failure during delivery: {}",
                error_message(err)
            ),
        };
    }
    let code = error_code(err).unwrap_or_else(|| "delivery_error".to_string());
    let message = error_message(err);
    if destination_gone(&code, &message) {
        return RunError {
            code: "destination_unavailable".to_string(),
            message,
        };
    }
    RunError { code, message }
}

// --- Delivery ------------------------------------------------------------------

pub struct DeliveryOutcome {
    pub status: String, // "success" | "failed"
    pub result: Option<Value>,
    pub error: Option<RunError>,
    /// Fire-time resolved destination (pane/surface/agent identities).
    pub destination_snapshot: Value,
}

fn agent_status_of(agent: &Value) -> Option<String> {
    agent.get("agent_status").and_then(|v| v.as_str()).map(String::from)
}

struct DeliveryFailure {
    code: String,
    message: String,
}

/// herdr agent names: `[a-z][a-z0-9_-]{0,31}`.
pub fn automation_agent_name(run_id: &str) -> String {
    let hex = run_id
        .strip_prefix("run_")
        .unwrap_or(run_id)
        .replace('-', "");
    let slice: String = hex.chars().take(20).collect();
    format!("auto-{}", if slice.is_empty() { "run".to_string() } else { slice })
}

const AGENT_START_TIMEOUT_MS: u64 = 60_000;
const PROMPT_REGISTRY_RETRIES: u32 = 10;
const PROMPT_REGISTRY_DELAY_MS: u64 = 500;

struct ResolvedSurface {
    pane_id: String,
    workspace_id: Option<String>,
    tab_id: Option<String>,
    created: Option<&'static str>, // "workspace" | "tab" | "split"
}

/// Resolve a launch surface to a fresh shell pane (ADR-0023 §1).
/// Call errors propagate as `DeliverError::Call` (classified by
/// `run_error`); missing-pane outcomes are `DeliveryFailure`s.
fn resolve_launch_surface(
    destination: &Destination,
    task: &TaskRecord,
    options: &CallOptions,
) -> Result<ResolvedSurface, DeliverError> {
    let Destination::Launch { surface, .. } = destination else {
        return Err(DeliveryFailure {
            code: "destination_unavailable".to_string(),
            message: "not a launch destination".to_string(),
        }
        .into());
    };
    let label: String = format!("automations: {}", task.name).chars().take(80).collect();
    let fail = |message: &str| -> DeliverError {
        DeliveryFailure {
            code: "destination_unavailable".to_string(),
            message: message.to_string(),
        }
        .into()
    };
    match surface {
        LaunchSurface::NewWorkspace { .. } => {
            let created = workspace_create(&label, options)?;
            let pane_id = opt_str(created.get("root_pane").and_then(|p| p.get("pane_id")));
            let Some(pane_id) = pane_id else {
                return Err(fail("workspace.create returned no pane"));
            };
            let root = created.get("root_pane").cloned().unwrap_or(Value::Null);
            Ok(ResolvedSurface {
                pane_id,
                workspace_id: opt_str(created.get("workspace").and_then(|w| w.get("workspace_id")))
                    .or_else(|| opt_str(root.get("workspace_id"))),
                tab_id: opt_str(created.get("tab").and_then(|t| t.get("tab_id")))
                    .or_else(|| opt_str(root.get("tab_id"))),
                created: Some("workspace"),
            })
        }
        LaunchSurface::Workspace { workspace_id } => {
            let created = tab_create(workspace_id, &label, options)?;
            let pane_id = opt_str(created.get("root_pane").and_then(|p| p.get("pane_id")));
            let Some(pane_id) = pane_id else {
                return Err(fail("tab.create returned no pane"));
            };
            let root = created.get("root_pane").cloned().unwrap_or(Value::Null);
            Ok(ResolvedSurface {
                pane_id,
                workspace_id: Some(workspace_id.clone()),
                tab_id: opt_str(created.get("tab").and_then(|t| t.get("tab_id")))
                    .or_else(|| opt_str(root.get("tab_id"))),
                created: Some("tab"),
            })
        }
        LaunchSurface::Tab { tab_id } => {
            let snapshot = session_snapshot_panes(options)?;
            let panes: Vec<&Value> = snapshot
                .iter()
                .filter(|p| opt_str(p.get("tab_id")) == Some(tab_id.clone()))
                .collect();
            let target_pane_id = panes
                .first()
                .and_then(|p| opt_str(p.get("pane_id")));
            let Some(target_pane_id) = target_pane_id else {
                return Err(fail(&format!(
                    "tab '{}' has no pane to split",
                    tab_id
                )));
            };
            let split = pane_split("right", &target_pane_id, &label, options)?;
            let pane = split
                .get("pane")
                .filter(|v| !v.is_null())
                .or_else(|| split.get("split").and_then(|s| s.get("pane")))
                .cloned()
                .unwrap_or(Value::Null);
            let pane_id = opt_str(pane.get("pane_id"));
            let Some(pane_id) = pane_id else {
                return Err(fail("pane.split returned no pane"));
            };
            Ok(ResolvedSurface {
                pane_id,
                workspace_id: opt_str(pane.get("workspace_id"))
                    .or_else(|| panes.first().and_then(|p| opt_str(p.get("workspace_id")))),
                tab_id: Some(tab_id.clone()),
                created: Some("split"),
            })
        }
    }
}

// Internal: unifies DeliveryFailure and ClientError so call errors keep
// their RPC/transport classification for `run_error`.
enum DeliverError {
    Failure(DeliveryFailure),
    Call(ClientError),
}

impl From<DeliveryFailure> for DeliverError {
    fn from(f: DeliveryFailure) -> Self {
        DeliverError::Failure(f)
    }
}
impl From<ClientError> for DeliverError {
    fn from(e: ClientError) -> Self {
        DeliverError::Call(e)
    }
}

fn deliver_inner(
    task: &TaskRecord,
    run: &RunRecord,
    prompt: &str,
    options: &CallOptions,
) -> Result<DeliveryOutcome, DeliverError> {
    let destination = &task.destination;
    match destination {
        Destination::Pane { pane_id } => {
            // Live-agent check first: agent.get resolves the pane's
            // agent or rejects — a closed pane / missing agent is
            // destination_unavailable.
            let before = agent_get(pane_id, options)?;
            agent_prompt(pane_id, prompt, options)?;
            let after = agent_get(pane_id, options).ok();
            let status_after = after.as_ref().and_then(agent_status_of);
            let status_before = agent_status_of(&before);
            Ok(DeliveryOutcome {
                status: "success".to_string(),
                result: Some(json!({
                    "summary": format!("prompt delivered to agent in pane {}", pane_id),
                    "agent_status": status_after.or(status_before),
                })),
                error: None,
                destination_snapshot: json!({
                    "kind": "pane",
                    "pane_id": pane_id,
                    "agent_status_at_delivery": agent_status_of(&before),
                }),
            })
        }
        Destination::Launch {
            agent,
            launch_args,
            via,
            ..
        } => {
            if via.as_deref() == Some("handoff-execute") {
                // Reserved extension (ADR-0023 §2): schema-accepted but
                // the handoff-execute invocation path is not implemented
                // in v1 — fail honestly rather than silently delivering.
                return Err(DeliveryFailure {
                    code: "unsupported_destination".to_string(),
                    message: "destination.via 'handoff-execute' is reserved and not implemented in v1"
                        .to_string(),
                }
                .into());
            }
            let surface = resolve_launch_surface(destination, task, options)?;
            let started = agent_start(
                &automation_agent_name(&run.run_id),
                agent,
                &surface.pane_id,
                launch_args.as_deref(),
                Some(AGENT_START_TIMEOUT_MS),
                options,
            )?;
            // `agent.start` returns on interactive readiness, but herdr's
            // prompt registry can lag — retry briefly on the transient
            // "not an active named agent" race (same as handoff execute).
            let mut prompt_err: Option<ClientError> = None;
            for attempt in 0..=PROMPT_REGISTRY_RETRIES {
                match agent_prompt(&surface.pane_id, prompt, options) {
                    Ok(_) => {
                        prompt_err = None;
                        break;
                    }
                    Err(e) => {
                        let msg = error_message(&e);
                        let transient = (msg.contains("not an active named agent")
                            || msg.contains("agent_not_ready"))
                            && attempt < PROMPT_REGISTRY_RETRIES;
                        prompt_err = Some(e);
                        if !transient {
                            break;
                        }
                        thread::sleep(Duration::from_millis(PROMPT_REGISTRY_DELAY_MS));
                    }
                }
            }
            if let Some(e) = prompt_err {
                return Err(DeliverError::Call(e));
            }
            let after = agent_get(&surface.pane_id, options).ok();
            let status_after = after.as_ref().and_then(agent_status_of);
            let status_launched = agent_status_of(&started.agent);
            Ok(DeliveryOutcome {
                status: "success".to_string(),
                result: Some(json!({
                    "summary": format!(
                        "agent '{}' started in pane {} (surface {}) and prompt delivered",
                        agent,
                        surface.pane_id,
                        surface.created.unwrap_or("existing")
                    ),
                    "agent_status": status_after.or(status_launched),
                })),
                error: None,
                destination_snapshot: json!({
                    "kind": "launch",
                    "via": via.clone().unwrap_or_else(|| "direct".to_string()),
                    "agent": agent,
                    "agent_name": automation_agent_name(&run.run_id),
                    "pane_id": surface.pane_id,
                    "workspace_id": surface.workspace_id,
                    "tab_id": surface.tab_id,
                    "surface_created": surface.created,
                    "argv": started.argv,
                }),
            })
        }
    }
}

/// Deliver one run, mapping every failure into an honest outcome.
/// Never fails for delivery-level failures — every outcome is
/// `success`/`failed` with observed values. Callers MUST have
/// preflighted transport connectivity before the run record was
/// created (contract: transport error → no fabricated run).
pub fn deliver(
    task: &TaskRecord,
    run: &RunRecord,
    options: &CallOptions,
) -> DeliveryOutcome {
    let prompt = build_run_prompt(task, run);
    let kind = match &task.destination {
        Destination::Pane { .. } => "pane",
        Destination::Launch { .. } => "launch",
    };
    match deliver_inner(task, run, &prompt, options) {
        Ok(o) => o,
        Err(DeliverError::Failure(DeliveryFailure { code, message })) => DeliveryOutcome {
            status: "failed".to_string(),
            result: None,
            error: Some(RunError { code, message }),
            destination_snapshot: json!({ "kind": kind }),
        },
        Err(DeliverError::Call(e)) => DeliveryOutcome {
            status: "failed".to_string(),
            result: None,
            error: Some(run_error(&e)),
            destination_snapshot: json!({ "kind": kind }),
        },
    }
}

/// Connectivity preflight probe (`session.snapshot`).
pub fn preflight_session_snapshot(options: &CallOptions) -> Result<(), ClientError> {
    session_snapshot_panes(options).map(|_| ())
}
