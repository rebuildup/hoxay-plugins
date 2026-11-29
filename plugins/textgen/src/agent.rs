//! Agent-pane execution path for rebuildup.textgen (ADR-0017) —
//! native Rust port of `agent.ts`.
//!
//! Generation runs inside a dedicated herdr workspace/pane: the
//! plugin asks herdr to start a provider agent (`agent.start`),
//! submits the prompt (`agent.prompt --wait`), reads the terminal
//! (`agent.read`), extracts the marked result, and always cleans up
//! the workspace — including on failure. herdr remains the sole PTY
//! authority; the plugin never spawns the provider CLI itself on
//! this path.
//!
//! The transport is injectable so tests can fake the Socket API; the
//! default transport is one-request-per-call over herdr's local
//! socket (hoxay-herdr-client).

use serde_json::{json, Map, Value};
use std::thread;
use std::time::Duration;

use hoxay_herdr_client::commands::CallOptions;
use hoxay_herdr_client::socket::{self, ClientError};
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};

use crate::model::{PipelineError, PipelineResult, TextgenError};
use crate::output::extract_marked_result;
use crate::prompts::{prompt_to_agent_text, BuiltPrompt};

/// Minimal Socket API surface the agent path needs (fakeable).
/// Errors carry the TS-equivalent `err.message` text.
pub trait AgentTransport {
    fn call(&self, method: &str, params: Value) -> std::result::Result<Value, String>;
}

/// Default transport: one request per call over herdr's socket,
/// mirroring `socketTransport(callOptions)`.
pub struct SocketTransport {
    socket_path: String,
    timeout_ms: Option<u64>,
}

impl SocketTransport {
    /// Resolve the socket eagerly like the TS constructor; returns
    /// Err with the resolution failure message. Mirrors
    /// `options.socketPath ?? resolveSocketPath({ session })`: an
    /// explicit socket path is used verbatim (no conflict checks),
    /// otherwise `resolveTarget` runs without the mutation flag.
    pub fn new(options: &CallOptions) -> std::result::Result<Self, String> {
        let socket_path = match &options.socket_path {
            Some(path) => path.clone(),
            None => resolve_target(&ResolveTargetOptions {
                session: options.session.clone(),
                socket_path: None,
                mutation: false,
            })
            .map_err(|e| e.to_string())?
            .socket_path,
        };
        Ok(SocketTransport {
            socket_path,
            timeout_ms: options.timeout_ms,
        })
    }
}

/// TS `err.message` equivalent for transport failures.
fn client_error_message(err: &ClientError) -> String {
    match err {
        ClientError::Rpc(e) => format!("{}: {}", e.code, e.message),
        other => other.to_string(),
    }
}

impl AgentTransport for SocketTransport {
    fn call(&self, method: &str, params: Value) -> std::result::Result<Value, String> {
        socket::request(
            &self.socket_path,
            method,
            params,
            self.timeout_ms.unwrap_or(10_000),
        )
        .map_err(|e| client_error_message(&e))
    }
}

#[derive(Debug, Clone)]
pub struct AgentExecParams {
    /// herdr agent kind (e.g. "claude").
    pub kind: String,
    /// Agent display/start name; also the prompt/wait/read target.
    pub name: String,
    /// Extra argv forwarded to `agent.start` (e.g. model flag).
    pub args: Option<Vec<String>>,
    pub prompt: BuiltPrompt,
    pub startup_timeout_ms: u64,
    pub prompt_timeout_ms: u64,
    pub read_lines: u64,
    /// Optional cwd for the dedicated workspace.
    pub cwd: Option<String>,
    /// Workspace label; defaults to a textgen-tagged label.
    pub label: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AgentExecResult {
    /// Raw terminal text read back from the agent pane.
    pub raw_text: String,
    /// Extracted marked region, or None when markers were absent.
    pub marked_text: Option<String>,
    pub agent_name: String,
    pub pane_id: String,
    pub workspace_id: String,
    /// Non-fatal cleanup notes (e.g. workspace.close failed).
    pub cleanup_warnings: Vec<String>,
}

fn as_record(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn agent_fail_details(
    code: &str,
    message: impl Into<String>,
    details: Map<String, Value>,
) -> PipelineError {
    PipelineError::Textgen(TextgenError::new(code, "agent_execution", message, details))
}

fn agent_detail(pairs: &[(&str, &str)]) -> Map<String, Value> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect()
}

fn sleep_ms(ms: u64) {
    thread::sleep(Duration::from_millis(ms));
}

///
/// Run one generation inside a dedicated herdr workspace. Always
/// attempts workspace cleanup; structured errors carry the failing
/// stage.
pub fn execute_agent_prompt<T: AgentTransport + ?Sized>(
    transport: &T,
    params: &AgentExecParams,
) -> PipelineResult<AgentExecResult> {
    let mut cleanup_warnings: Vec<String> = Vec::new();
    let mut workspace_id: Option<String> = None;

    // Rust has no `finally`; run the body in a closure and always
    // attempt cleanup afterwards.
    let outcome = execute_body(transport, params, &mut workspace_id);

    if let Some(ws) = &workspace_id {
        match transport.call(
            "workspace.close",
            json!({ "workspace_id": ws }),
        ) {
            Ok(_) => {}
            Err(e) => cleanup_warnings.push(format!("workspace.close failed: {e}")),
        }
    }

    let mut result = outcome?;
    result.cleanup_warnings = cleanup_warnings;
    Ok(result)
}

fn execute_body<T: AgentTransport + ?Sized>(
    transport: &T,
    params: &AgentExecParams,
    workspace_id: &mut Option<String>,
) -> PipelineResult<AgentExecResult> {
    let agent_name = params.name.clone();
    // 1. Dedicated workspace + root pane (never reuse an existing
    //    pane — identity/generation invariants, and the pane may be
    //    in use).
    let mut create_params = json!({
        "label": params.label.clone().unwrap_or_else(|| format!("textgen:{}", params.kind)),
        "focus": false,
    });
    if let Some(cwd) = &params.cwd {
        create_params["cwd"] = json!(cwd);
    }
    // TS lets the transport rejection propagate unwrapped — a raw
    // `{code:"error", message}` failure, not a TextgenError.
    let created = transport
        .call("workspace.create", create_params)
        .map_err(PipelineError::Raw)?;
    let workspace = as_record(&created["workspace"]);
    let root_pane = as_record(&created["root_pane"]);
    *workspace_id = workspace
        .get("workspace_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let pane_id = root_pane
        .get("pane_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if workspace_id.is_none() || pane_id.is_empty() {
        let keys: Vec<String> = created
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        let mut d = Map::new();
        d.insert(
            "result_keys".into(),
            Value::Array(keys.into_iter().map(Value::String).collect()),
        );
        return Err(agent_fail_details(
            "agent_workspace_failed",
            "workspace.create returned no workspace/pane ids",
            d,
        ));
    }

    // 2. Start the provider agent in that pane. Freshly created
    //    panes race shell readiness (`agent_pane_busy: not an
    //    available shell`); retry that specific failure briefly.
    //    Other start errors (unknown kind, blocked startup) surface
    //    immediately — retrying them could spawn a second agent
    //    process.
    let mut started: Option<Value> = None;
    let mut last_start_error: Option<String> = None;
    for attempt in 0..20 {
        let mut start_params = json!({
            "name": agent_name,
            "kind": params.kind,
            "pane_id": pane_id,
            "timeout_ms": params.startup_timeout_ms,
        });
        if let Some(args) = &params.args {
            if !args.is_empty() {
                start_params["args"] = Value::Array(
                    args.iter().map(|a| Value::String(a.clone())).collect(),
                );
            }
        }
        match transport.call("agent.start", start_params) {
            Ok(v) => {
                started = Some(v);
                break;
            }
            Err(e) => {
                last_start_error = Some(e.clone());
                let transient = is_shell_busy(&e) && attempt < 19;
                if transient {
                    sleep_ms(500);
                    continue;
                }
                return Err(agent_fail_details(
                    "agent_start_failed",
                    format!("agent.start({}) failed: {e}", params.kind),
                    agent_detail(&[("kind", params.kind.as_str())]),
                ));
            }
        }
    }
    let started = match started {
        Some(s) => s,
        None => {
            let message = last_start_error.unwrap_or_default();
            return Err(agent_fail_details(
                "agent_start_failed",
                format!("agent.start({}) failed: {message}", params.kind),
                agent_detail(&[("kind", params.kind.as_str())]),
            ));
        }
    };
    let started_agent = as_record(&started["agent"]);
    let reported_name = started_agent
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(agent_name.as_str())
        .to_string();

    // 3. Submit the prompt and wait for a settled state. The named
    //    agent can lag registration by a beat after agent.start
    //    returns ("not an active named agent" / "not ready for
    //    prompts"); retry that specific race briefly.
    //    `agent_blocked` is never retried.
    let text = prompt_to_agent_text(&params.prompt);
    let mut prompted: Option<Value> = None;
    for attempt in 0..20 {
        let prompt_params = json!({
            "target": reported_name,
            "text": text,
            "wait": {
                "until": ["idle", "done", "blocked"],
                "timeout_ms": params.prompt_timeout_ms,
            },
        });
        match transport.call("agent.prompt", prompt_params) {
            Ok(v) => {
                prompted = Some(v);
                break;
            }
            Err(e) => {
                let transient = is_prompt_race(&e) && attempt < 19;
                if transient {
                    sleep_ms(500);
                    continue;
                }
                let code = if e.to_lowercase().contains("blocked") {
                    "agent_blocked"
                } else {
                    "agent_prompt_failed"
                };
                return Err(agent_fail_details(
                    code,
                    format!("agent.prompt failed: {e}"),
                    agent_detail(&[("agent", reported_name.as_str())]),
                ));
            }
        }
    }
    let prompted = match prompted {
        Some(p) => p,
        None => {
            return Err(agent_fail_details(
                "agent_prompt_failed",
                "agent.prompt failed: agent never became promptable",
                agent_detail(&[("agent", reported_name.as_str())]),
            ));
        }
    };
    let prompted_agent = as_record(&prompted["agent"]);
    if prompted_agent.get("agent_status").and_then(|s| s.as_str()) == Some("blocked") {
        return Err(agent_fail_details(
            "agent_blocked",
            "agent entered blocked state during generation",
            agent_detail(&[("agent", reported_name.as_str())]),
        ));
    }

    // 4. Read back the terminal and extract the marked result.
    let read_params = json!({
        "target": reported_name,
        "source": "recent",
        "lines": params.read_lines,
        "strip_ansi": true,
    });
    let read = transport.call("agent.read", read_params).map_err(|e| {
        agent_fail_details(
            "agent_read_failed",
            format!("agent.read failed: {e}"),
            agent_detail(&[("agent", reported_name.as_str())]),
        )
    })?;
    let read_record = as_record(&read["read"]);
    let raw_text = read_record
        .get("text")
        .and_then(|t| t.as_str())
        .or_else(|| read.get("text").and_then(|t| t.as_str()))
        .unwrap_or("")
        .to_string();

    Ok(AgentExecResult {
        marked_text: extract_marked_result(&raw_text),
        raw_text,
        agent_name: reported_name,
        pane_id,
        workspace_id: workspace_id.clone().unwrap_or_default(),
        cleanup_warnings: Vec::new(),
    })
}

/// TS `/not an available shell|agent_pane_busy/i`.
fn is_shell_busy(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("not an available shell") || lower.contains("agent_pane_busy")
}

/// TS `/not an active named agent|not ready for prompts/i`.
fn is_prompt_race(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("not an active named agent") || lower.contains("not ready for prompts")
}
