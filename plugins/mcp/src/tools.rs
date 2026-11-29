//! Tool registry + handlers for `rebuildup.mcp` (contract
//! `herdr-plugins.mcp/v1`). Port of `plugins/mcp/src/tools.ts`.
//!
//! Every implemented tool returns a structured payload that the server
//! wraps as `{contract, ok:true, tool, result}` in `structuredContent`
//! (plus a JSON text representation). Failures produce `ToolError`
//! with a contract error code — never fabricated success.
//!
//! Identity echo (ADR-0025 §4): results that touch herdr objects carry
//! an `identity` block resolved live from `session.snapshot`/`agent.*`.
//! Optional `expect_*` arguments on agent reads refuse mismatches with
//! `stale_generation`.

use crate::events::{normalized_snapshot_doc, EventError, EventHub};
use crate::model::*;
use crate::plugincli::{self, PluginRunResult};
use crate::session::ResolvedTarget;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions, TargetResolutionError};
use hoxay_herdr_client::ClientError;
use serde_json::{json, Map, Value};
use std::sync::Arc;

// --- Errors ------------------------------------------------------------------

#[derive(Debug)]
pub struct ToolError {
    pub code: McpErrorCode,
    pub message: String,
    pub details: Option<Value>,
}

impl ToolError {
    pub fn new(code: McpErrorCode, message: impl Into<String>, details: Option<Value>) -> Self {
        ToolError {
            code,
            message: message.into(),
            details,
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ToolError {}

fn invalid_params(message: &str) -> ToolError {
    ToolError::new(McpErrorCode::InvalidParams, message, None)
}

fn invalid_params_d(message: &str, details: Value) -> ToolError {
    ToolError::new(McpErrorCode::InvalidParams, message, Some(details))
}

// --- Context -------------------------------------------------------------------

/// Per-call outcome of `tools/call` (mirrors TS callTool result).
pub struct ToolOutcome {
    pub payload: Value,
    pub is_error: bool,
    pub error: Option<ToolError>,
}

/// Shared, thread-safe tool context (the server fans requests out).
#[derive(Clone)]
pub struct ToolContext {
    /// Resolved herdr socket path (fixed at server start).
    pub socket_path: String,
    /// Named session when resolved via `--session`/`HERDR_SESSION`.
    pub session_name: Option<String>,
    /// Resolved-via tag for capability reporting.
    pub resolved_via: &'static str,
    pub access_level: AccessLevel,
    /// Wall-clock budget for upstream calls.
    pub timeout_ms: u64,
    /// In-process event subscription hub; closed on server stop.
    pub events: Arc<EventHub>,
}

pub fn default_tool_context(target: &ResolvedTarget, access_level: AccessLevel) -> ToolContext {
    ToolContext {
        socket_path: target.socket_path.clone(),
        session_name: target.session_name.clone(),
        resolved_via: target.resolved_via,
        access_level,
        timeout_ms: 30_000,
        events: Arc::new(EventHub::new(&target.socket_path, 30_000)),
    }
}

// --- Herdr error mapping --------------------------------------------------------

fn as_record(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn is_socket_failure(err: &ClientError) -> bool {
    if matches!(err, ClientError::Rpc(_)) {
        return false;
    }
    let message = err.to_string().to_lowercase();
    [
        "timed out",
        "socket closed",
        "econnrefused",
        "enoent",
        "econnreset",
        "epipe",
    ]
    .iter()
    .any(|n| message.contains(n))
}

/// Upstream call failure: a socket RPC/transport error or a
/// target-resolution conflict (TS `TargetResolutionError`, which is not
/// a `HerdrRpcError` and maps to `internal` in `mapUpstreamError`).
#[derive(Debug)]
enum UpstreamError {
    Client(ClientError),
    Target(TargetResolutionError),
}

/// Map a thrown upstream error to a contract ToolError.
fn map_upstream_error(err: &UpstreamError, what: &str) -> ToolError {
    if let UpstreamError::Target(target_err) = err {
        return ToolError::new(
            McpErrorCode::Internal,
            format!("{}: {}", what, target_err.message),
            None,
        );
    }
    let err = match err {
        UpstreamError::Client(e) => e,
        UpstreamError::Target(_) => unreachable!(),
    };
    if let ClientError::Rpc(rpc) = err {
        let code = rpc.code.to_lowercase();
        if code.contains("not_found") || code.contains("unknown") {
            return ToolError::new(
                McpErrorCode::NotFound,
                format!("{}: {}", what, rpc),
                Some(json!({"upstream": rpc.code})),
            );
        }
        if code.contains("timeout") {
            return ToolError::new(
                McpErrorCode::SessionUnreachable,
                format!("{}: {}", what, rpc),
                Some(json!({"upstream": rpc.code})),
            );
        }
        return ToolError::new(
            McpErrorCode::Internal,
            format!("{}: {}", what, rpc),
            Some(json!({"upstream": rpc.code})),
        );
    }
    if is_socket_failure(err) {
        return ToolError::new(
            McpErrorCode::SessionUnreachable,
            format!("{}: herdr socket unreachable", what),
            Some(json!({"cause": err.to_string()})),
        );
    }
    ToolError::new(McpErrorCode::Internal, format!("{}: {}", what, err), None)
}

/// Map hub EventError onto ToolError; pass through everything else.
fn map_event_error(err: EventError, what: &str) -> ToolError {
    ToolError::new(err.code, format!("{}: {}", what, err.message), err.details)
}

fn request(ctx: &ToolContext, method: &str, params: Value) -> Result<Value, UpstreamError> {
    // TS routes every herdr-client call through socketFor→resolveTarget:
    // the resolved socket is re-validated against ambient HERDR_* env
    // and contradictions fail closed (target_conflict → internal).
    let resolved = resolve_target(&ResolveTargetOptions {
        socket_path: Some(ctx.socket_path.clone()),
        session: None,
        mutation: false,
    })
    .map_err(UpstreamError::Target)?;
    hoxay_herdr_client::request(&resolved.socket_path, method, params, ctx.timeout_ms)
        .map_err(UpstreamError::Client)
}

/// Live `session.snapshot`, normalized to the TS doc shape (agents map).
fn live_snapshot(ctx: &ToolContext) -> Result<Value, ToolError> {
    match request(ctx, "session.snapshot", json!({})) {
        Ok(raw) => Ok(normalized_snapshot_doc(&raw)),
        Err(err) => Err(map_upstream_error(&err, "session.snapshot")),
    }
}

// --- Identity -------------------------------------------------------------------

#[derive(Default)]
struct IdentityFields {
    pane_id: Option<String>,
    workspace_id: Option<String>,
    tab_id: Option<String>,
    agent: Option<String>,
    agent_session: Option<Value>,
    state_change_seq: Option<Value>,
}

fn str_field(record: &Map<String, Value>, key: &str) -> Option<String> {
    record
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}



/// Build the contract `identity` echo: host + resolved herdr session +
/// whatever object identity the caller resolved live.
fn identity_block(ctx: &ToolContext, snapshot: Option<&Value>, fields: &IdentityFields) -> Value {
    let mut identity = Map::new();
    identity.insert("host".into(), json!(hoxay_herdr_client::target::hostname()));
    let session_name = snapshot
        .and_then(|s| s.get("session"))
        .and_then(|s| s.get("name"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| ctx.session_name.clone());
    if let Some(name) = session_name {
        identity.insert("herdr_session".into(), json!(name));
    }
    if let Some(v) = &fields.pane_id {
        identity.insert("pane_id".into(), json!(v));
    }
    if let Some(v) = &fields.workspace_id {
        identity.insert("workspace_id".into(), json!(v));
    }
    if let Some(v) = &fields.tab_id {
        identity.insert("tab_id".into(), json!(v));
    }
    if let Some(v) = &fields.agent {
        identity.insert("agent".into(), json!(v));
    }
    if let Some(s) = &fields.agent_session {
        if !s.is_null() {
            // Keep only string agent/kind/value keys, like the TS ref build.
            let mut ref_map = Map::new();
            for key in ["agent", "kind", "value"] {
                if let Some(v) = s.get(key).and_then(|v| v.as_str()) {
                    ref_map.insert(key.to_string(), json!(v));
                }
            }
            if !ref_map.is_empty() {
                identity.insert("agent_session".into(), Value::Object(ref_map));
            }
        }
    }
    if let Some(seq) = &fields.state_change_seq {
        identity.insert("state_change_seq".into(), seq.clone());
    }
    Value::Object(identity)
}

fn agent_identity_fields(agent: &Value) -> IdentityFields {
    let record = as_record(agent);
    IdentityFields {
        pane_id: str_field(&record, "pane_id"),
        workspace_id: str_field(&record, "workspace_id"),
        tab_id: str_field(&record, "tab_id"),
        agent: str_field(&record, "agent"),
        agent_session: record.get("agent_session").cloned(),
        state_change_seq: record
            .get("state_change_seq")
            .filter(|v| v.is_number())
            .cloned(),
    }
}

// --- Stale-generation guards ------------------------------------------------------

fn check_expectations(agent: &Value, args: &Map<String, Value>) -> Result<(), ToolError> {
    let fields = agent_identity_fields(agent);
    if let Some(expect_seq) = args.get("expect_state_seq") {
        match expect_seq.as_f64() {
            Some(n) if n.is_finite() => {
                let live_seq = fields
                    .state_change_seq
                    .as_ref()
                    .and_then(|v| v.as_f64());
                if live_seq != Some(n) {
                    return Err(ToolError::new(
                        McpErrorCode::StaleGeneration,
                        format!(
                            "state_change_seq mismatch: expected {}, live {}",
                            expect_seq,
                            fields
                                .state_change_seq
                                .as_ref()
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "unknown".into())
                        ),
                        Some(json!({
                            "expected": expect_seq,
                            "live": fields.state_change_seq.clone().unwrap_or(Value::Null),
                        })),
                    ));
                }
            }
            _ => return Err(invalid_params("expect_state_seq must be a number")),
        }
    }
    if let Some(expect_session) = args.get("expect_agent_session") {
        {
            match expect_session.as_str() {
                Some(expected) => {
                    let live = agent
                        .get("agent_session")
                        .and_then(|s| s.get("value"))
                        .and_then(|v| v.as_str());
                    if live != Some(expected) {
                        return Err(ToolError::new(
                            McpErrorCode::StaleGeneration,
                            format!(
                                "agent_session mismatch: expected {}, live {}",
                                expected,
                                live.unwrap_or("unknown")
                            ),
                            Some(json!({
                                "expected": expected,
                                "live": live,
                            })),
                        ));
                    }
                }
                None => return Err(invalid_params("expect_agent_session must be a string")),
            }
        }
    }
    if let Some(expect_pane) = args.get("expect_pane") {
        {
            match expect_pane.as_str() {
                Some(expected) => {
                    if fields.pane_id.as_deref() != Some(expected) {
                        return Err(ToolError::new(
                            McpErrorCode::StaleGeneration,
                            format!(
                                "pane identity mismatch: expected {}, live {}",
                                expected,
                                fields.pane_id.clone().unwrap_or_else(|| "unknown".into())
                            ),
                            Some(json!({
                                "expected": expected,
                                "live": fields.pane_id,
                            })),
                        ));
                    }
                }
                None => return Err(invalid_params("expect_pane must be a string")),
            }
        }
    }
    Ok(())
}

struct ResolvedAgent {
    agent: Value,
    identity: Value,
}

/// Resolve an agent target live and verify its pane is in the snapshot.
fn resolve_agent(
    ctx: &ToolContext,
    target: &str,
    args: &Map<String, Value>,
) -> Result<ResolvedAgent, ToolError> {
    let snapshot = live_snapshot(ctx)?;
    let result = request(ctx, "agent.get", json!({"target": target}))
        .map_err(|e| map_upstream_error(&e, &format!("agent.get {}", target)))?;
    // Tolerant unwrap: `{agent: {...}}` envelope or a bare agent object.
    let agent = match result.get("agent") {
        Some(v) if v.is_object() => v.clone(),
        Some(_) => json!({}),
        None => result.clone(),
    };
    let fields = agent_identity_fields(&agent);
    // A resolved agent whose pane is absent from the live snapshot is a
    // stale/reused identity — refuse rather than echo it (ADR-0025 §4).
    if let Some(pane_id) = &fields.pane_id {
        let panes = snapshot.get("panes").and_then(|v| v.as_array());
        if let Some(panes) = panes {
            if !panes.is_empty()
                && !panes
                    .iter()
                    .any(|p| p.get("pane_id").and_then(|v| v.as_str()) == Some(pane_id.as_str()))
            {
                return Err(ToolError::new(
                    McpErrorCode::NotFound,
                    format!(
                        "agent {} resolved to pane {} which is not present in the live session snapshot",
                        target, pane_id
                    ),
                    Some(json!({"target": target, "pane_id": pane_id})),
                ));
            }
        }
    }
    check_expectations(&agent, args)?;
    let identity = identity_block(ctx, Some(&snapshot), &fields);
    Ok(ResolvedAgent { agent, identity })
}

// --- Argument helpers -------------------------------------------------------------

fn require_string(args: &Map<String, Value>, key: &str) -> Result<String, ToolError> {
    match args.get(key).and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err(invalid_params(&format!(
            "missing or invalid required argument: {}",
            key
        ))),
    }
}

fn optional_string(args: &Map<String, Value>, key: &str) -> Result<Option<String>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_str() {
            Some(s) => Ok(Some(s.to_string())),
            None => Err(invalid_params(&format!(
                "argument {} must be a string",
                key
            ))),
        },
    }
}

fn optional_number(args: &Map<String, Value>, key: &str) -> Result<Option<f64>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(n) if n.is_finite() => Ok(Some(n)),
            _ => Err(invalid_params(&format!(
                "argument {} must be a number",
                key
            ))),
        },
    }
}

fn optional_boolean(args: &Map<String, Value>, key: &str) -> Result<Option<bool>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_bool() {
            Some(b) => Ok(Some(b)),
            None => Err(invalid_params(&format!(
                "argument {} must be a boolean",
                key
            ))),
        },
    }
}

fn optional_string_array(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, ToolError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr {
                match v.as_str() {
                    Some(s) => out.push(s.to_string()),
                    None => {
                        return Err(invalid_params(&format!(
                            "argument {} must be an array of strings",
                            key
                        )))
                    }
                }
            }
            Ok(Some(out))
        }
        _ => Err(invalid_params(&format!(
            "argument {} must be an array of strings",
            key
        ))),
    }
}

const AGENT_STATUSES: &[&str] = &["idle", "working", "blocked", "done", "unknown"];

/// String-array arg validated against herdr's agent status enum.
fn optional_status_array(
    args: &Map<String, Value>,
    key: &str,
) -> Result<Option<Vec<String>>, ToolError> {
    let value = optional_string_array(args, key)?;
    if let Some(statuses) = &value {
        for status in statuses {
            if !AGENT_STATUSES.contains(&status.as_str()) {
                return Err(invalid_params(&format!(
                    "argument {} must contain only {}, got: {}",
                    key,
                    AGENT_STATUSES.join("|"),
                    status
                )));
            }
        }
    }
    Ok(value)
}

// --- Plugin CLI helpers -----------------------------------------------------------

/// Map a sibling-CLI failure kind/message onto the contract error codes.
fn map_plugin_error_kind(kind: Option<&str>, message: &str) -> McpErrorCode {
    let k = kind.unwrap_or("").to_lowercase();
    let m = message.to_lowercase();
    if k.contains("stale") {
        return McpErrorCode::StaleGeneration;
    }
    if k.contains("requires_interactive_input") || k.contains("agent_blocked") {
        // herdr has no structured dialog/approval response API: a blocked
        // agent cannot accept agent.prompt — an upstream capability gap.
        return McpErrorCode::UpstreamGap;
    }
    if k.contains("unsupported")
        || k.contains("provider_unknown")
        || k.contains("worktree_unsupported")
        || k.contains("busy")
    {
        return McpErrorCode::Unsupported;
    }
    if k.contains("unsafe_agent_argument")
        || k.contains("invalid")
        || k.contains("usage")
        || k.contains("required")
    {
        return McpErrorCode::InvalidParams;
    }
    if k.contains("no_agent_session") || k.contains("mismatch") {
        return McpErrorCode::InvalidParams;
    }
    if k.contains("not_found")
        || k.contains("no_pane_cwd")
        || k.contains("missing")
        || m.contains("not found")
    {
        return McpErrorCode::NotFound;
    }
    if k.contains("not_a_repo") || k.contains("bare_repo") || k.contains("git_missing") {
        return McpErrorCode::Unsupported;
    }
    if k.contains("session") || k.contains("socket") || k.contains("unreachable") {
        return McpErrorCode::SessionUnreachable;
    }
    McpErrorCode::Internal
}

/// Extract `{kind, message}` from the child's last stderr JSON line.
fn child_error_envelope(stderr: &str) -> (Option<String>, Option<String>) {
    let last = stderr.trim().lines().last().unwrap_or("");
    let Ok(parsed) = serde_json::from_str::<Value>(last) else {
        return (None, None);
    };
    let error = parsed.get("error").cloned().unwrap_or(Value::Null);
    let kind = error
        .get("kind")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let message = error
        .get("message")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    (kind, message)
}

/// Run a sibling plugin CLI command (read or mutation) and return its
/// JSON document wrapped with plugin identity.
fn plugin_command(
    ctx: &ToolContext,
    plugin_id: &str,
    plugin_contract: &str,
    args: &[String],
) -> Result<Value, ToolError> {
    let res = plugincli::run_plugin_cli(plugin_id, args, &ctx.socket_path, Some(ctx.timeout_ms));
    let PluginRunResult::Ok { source, result } = res else {
        let error = res.error().unwrap_or("plugin unavailable").to_string();
        return Err(ToolError::new(
            McpErrorCode::PluginUnavailable,
            error,
            Some(json!({"plugin": plugin_id})),
        ));
    };
    if result.status != Some(0) || result.json.is_none() {
        let (kind, message) = child_error_envelope(&result.stderr);
        let message = message.unwrap_or_else(|| {
            format!(
                "plugin CLI exited with status {} and no JSON document",
                result
                    .status
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "unknown".into())
            )
        });
        return Err(ToolError::new(
            map_plugin_error_kind(kind.as_deref(), &message),
            format!("{}: {}", plugin_id, message),
            Some(json!({
                "plugin": plugin_id,
                "plugin_kind": kind,
                "exit_status": result.status,
            })),
        ));
    }
    let json_doc = result.json.clone().unwrap();
    if json_doc.get("ok") == Some(&json!(false)) || json_doc.get("error").is_some() {
        let error = json_doc.get("error").cloned().unwrap_or(Value::Null);
        let kind = error
            .get("kind")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let message = error
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("plugin command failed")
            .to_string();
        return Err(ToolError::new(
            map_plugin_error_kind(kind.as_deref(), &message),
            format!("{}: {}", plugin_id, message),
            Some(json!({
                "plugin": plugin_id,
                "plugin_kind": kind,
            })),
        ));
    }
    Ok(json!({
        "plugin": plugin_id,
        "plugin_contract": plugin_contract,
        "resolved_via": source.resolved_via,
        "result": json_doc,
    }))
}

/// Resolve a pane's workspace/tab/cwd identity from the live snapshot.
fn pane_identity(ctx: &ToolContext, snapshot: &Value, pane_id: &str) -> Result<Value, ToolError> {
    let panes = snapshot.get("panes").and_then(|v| v.as_array());
    let pane = panes.and_then(|arr| {
        arr.iter()
            .find(|p| p.get("pane_id").and_then(|v| v.as_str()) == Some(pane_id))
            .cloned()
    });
    let Some(pane) = pane else {
        return Err(ToolError::new(
            McpErrorCode::NotFound,
            format!("pane not found in live session snapshot: {}", pane_id),
            Some(json!({"pane_id": pane_id})),
        ));
    };
    let record = as_record(&pane);
    let fields = IdentityFields {
        pane_id: Some(pane_id.to_string()),
        workspace_id: str_field(&record, "workspace_id"),
        tab_id: str_field(&record, "tab_id"),
        ..Default::default()
    };
    let mut identity = identity_block(ctx, Some(snapshot), &fields);
    if let Some(cwd) = pane.get("cwd").and_then(|v| v.as_str()) {
        identity["cwd"] = json!(cwd);
    }
    Ok(identity)
}

// --- Mutation helpers -------------------------------------------------------------

/// `rebuildup.controls` provider permission modes (controls/v1 launch
/// table, ADR-0018). Mirrored locally — the MCP plugin consumes
/// controls only through its CLI contract.
pub const CONTROLS_PERMISSION_MODES: &[&str] =
    &["supervised", "auto-accept-edits", "auto", "full-access"];

fn permission_mode_rank(mode: &str) -> u8 {
    match mode {
        "supervised" => 0,
        "auto-accept-edits" => 1,
        "auto" => 2,
        "full-access" => 3,
        _ => 0,
    }
}

/// The highest provider permission mode each MCP access level may launch.
fn access_permission_cap(level: AccessLevel) -> &'static str {
    match level {
        // Unreachable: agent_start requires supervised+.
        AccessLevel::ReadOnly => "supervised",
        AccessLevel::Supervised => "supervised",
        AccessLevel::Full => "full-access",
    }
}

/// `expect_*` MCP args → controls `--expect-*` CLI flags.
fn expect_cli_args(args: &Map<String, Value>) -> Result<Vec<String>, ToolError> {
    let mut out = Vec::new();
    if let Some(pane) = optional_string(args, "expect_pane")? {
        out.push("--expect-pane".into());
        out.push(pane);
    }
    if let Some(seq) = optional_number(args, "expect_state_seq")? {
        out.push("--expect-state-seq".into());
        out.push(seq.to_string());
    }
    if let Some(session) = optional_string(args, "expect_agent_session")? {
        out.push("--expect-agent-session".into());
        out.push(session);
    }
    Ok(out)
}

/// Flatten `until`-style status arrays into repeated CLI flags.
fn status_cli_args(flag: &str, statuses: Option<&[String]>) -> Vec<String> {
    let mut out = Vec::new();
    for status in statuses.unwrap_or(&[]) {
        out.push(flag.to_string());
        out.push(status.clone());
    }
    out
}

fn plugin_cli_effect(plugin_id: &str, command: &str, detail: Option<Value>) -> Value {
    let mut e = Map::new();
    e.insert("surface".into(), json!(plugin_id));
    e.insert("method".into(), json!(format!("cli {}", command)));
    if let Some(d) = detail {
        e.insert("detail".into(), d);
    }
    Value::Object(e)
}

/// Identity echo for a just-launched agent: resolve the agent now
/// occupying `paneId` from a fresh snapshot; fall back to pane-level
/// identity when the agent record is not yet visible.
fn launched_agent_identity(ctx: &ToolContext, pane_id: &str) -> Result<Value, ToolError> {
    let snapshot = live_snapshot(ctx)?;
    let agents = snapshot.get("agents").and_then(|v| v.as_object());
    if let Some(agent) = agents.and_then(|a| a.get(pane_id)) {
        let mut fields = agent_identity_fields(agent);
        // Snapshot agent entries are keyed by pane_id and may omit the
        // field itself; backfill from the key, then from the pane record.
        if fields.pane_id.is_none() {
            fields.pane_id = Some(pane_id.to_string());
        }
        if fields.workspace_id.is_none() || fields.tab_id.is_none() {
            let panes = snapshot.get("panes").and_then(|v| v.as_array());
            if let Some(pane) = panes.and_then(|arr| {
                arr.iter()
                    .find(|p| p.get("pane_id").and_then(|v| v.as_str()) == Some(pane_id))
            }) {
                let record = as_record(pane);
                if fields.workspace_id.is_none() {
                    fields.workspace_id = str_field(&record, "workspace_id");
                }
                if fields.tab_id.is_none() {
                    fields.tab_id = str_field(&record, "tab_id");
                }
            }
        }
        return Ok(identity_block(ctx, Some(&snapshot), &fields));
    }
    pane_identity(ctx, &snapshot, pane_id)
}

// --- Capability -------------------------------------------------------------------

/// Per-plugin availability for `herdr_capability` / CLI `capability`.
fn plugin_availability(_ctx: &ToolContext) -> Vec<Value> {
    let mut entries = Vec::new();
    for (plugin_id, contract) in plugincli::READ_PLUGIN_CONTRACTS
        .iter()
        .chain(plugincli::MUTATION_PLUGIN_CONTRACTS.iter())
    {
        match plugincli::resolve_plugin_source(plugin_id) {
            plugincli::ResolvePluginResult::Ok(source) => entries.push(json!({
                "plugin": plugin_id,
                "contract": contract,
                "available": true,
                "resolved_via": source.resolved_via,
            })),
            plugincli::ResolvePluginResult::Err { error } => entries.push(json!({
                "plugin": plugin_id,
                "contract": contract,
                "available": false,
                "error": error,
            })),
        }
    }
    entries
}

// --- Tool definitions ---------------------------------------------------------------

pub struct ToolDefinition {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
    pub spec_index: usize,
}

fn spec_for(name: &str) -> usize {
    TOOL_TABLE
        .iter()
        .position(|t| t.name == name)
        .expect("tool table entry")
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn expect_properties() -> Value {
    json!({
        "expect_state_seq": {"type": "number", "description": "refuse with stale_generation on mismatch"},
        "expect_agent_session": {"type": "string", "description": "expected live agent_session.value"},
        "expect_pane": {"type": "string", "description": "expected live pane_id"},
    })
}

fn merge_props(base: Value, extra: Value) -> Value {
    let mut m = as_record(&base);
    if let Value::Object(e) = extra {
        for (k, v) in e {
            m.insert(k, v);
        }
    }
    Value::Object(m)
}

/// All tool definitions in contract order (TOOL_DEFINITIONS + planned).
pub fn all_tool_definitions() -> Vec<ToolDefinition> {
    let mut defs: Vec<ToolDefinition> = Vec::new();
    let push = |name: &'static str,
                description: &'static str,
                input_schema: Value,
                defs: &mut Vec<ToolDefinition>| {
        defs.push(ToolDefinition {
            name,
            description,
            input_schema,
            spec_index: spec_for(name),
        });
    };

    push(
        "herdr_capability",
        "Contract version, negotiated access level, resolved session target, tool table, and sibling-plugin availability for herdr-plugins.mcp/v1.",
        schema(json!({}), &[]),
        &mut defs,
    );
    push(
        "session_snapshot",
        "Live herdr session.snapshot: workspaces, tabs, panes, agents.",
        schema(json!({}), &[]),
        &mut defs,
    );
    push(
        "agent_list",
        "List agents in the resolved herdr session (agent.list).",
        schema(json!({}), &[]),
        &mut defs,
    );
    push(
        "agent_get",
        "Resolve an agent target to its live AgentInfo (pane/workspace/tab identity, status, state_change_seq, agent_session). Optional expect_* args refuse stale identities with stale_generation.",
        schema(merge_props(json!({
            "target": {"type": "string", "description": "herdr agent target (pane id or agent name)"},
        }), expect_properties()), &["target"]),
        &mut defs,
    );
    push(
        "agent_read",
        "Bounded agent scrollback read (agent.read). Structured history is conversations_search/show.",
        schema(merge_props(json!({
            "target": {"type": "string", "description": "herdr agent target (pane id or agent name)"},
            "source": {"type": "string", "enum": ["visible", "recent", "recent_unwrapped", "detection"], "description": "read source (default recent)"},
            "lines": {"type": "number", "description": "max lines"},
            "format": {"type": "string", "enum": ["text", "ansi"], "description": "default text"},
            "strip_ansi": {"type": "boolean", "description": "strip ANSI escapes (default true)"},
        }), expect_properties()), &["target"]),
        &mut defs,
    );
    push(
        "workspace_list",
        "List workspaces in the resolved herdr session (from session.snapshot).",
        schema(json!({}), &[]),
        &mut defs,
    );
    push(
        "pane_list",
        "List panes with their agent state (flattened session.snapshot).",
        schema(json!({}), &[]),
        &mut defs,
    );
    push(
        "conversations_search",
        "Search the rebuildup.conversations transcript index (substring match over event fields; paged via cursor).",
        schema(json!({
            "query": {"type": "string", "description": "case-insensitive substring query"},
            "pane": {"type": "string", "description": "filter by pane_id"},
            "session_id": {"type": "string", "description": "filter by provider session id"},
            "provider": {"type": "string", "description": "filter by provider id"},
            "type": {"type": "string", "description": "filter by event type"},
            "limit": {"type": "number", "description": "max results per page"},
            "cursor": {"type": "string", "description": "opaque next_cursor from a previous page"},
        }), &["query"]),
        &mut defs,
    );
    push(
        "conversations_show",
        "Show indexed conversation events matching a ref (event_id / tool_use_id / session id) via rebuildup.conversations show.",
        schema(json!({
            "ref": {"type": "string", "description": "event id, tool_use_id, or session reference"},
            "pane": {"type": "string", "description": "filter by pane_id"},
            "session_id": {"type": "string", "description": "filter by provider session id"},
            "provider": {"type": "string", "description": "filter by provider id"},
        }), &["ref"]),
        &mut defs,
    );
    push(
        "git_status",
        "Git status for the repository containing a pane's cwd (rebuildup.git status).",
        schema(json!({"pane_id": {"type": "string"}}), &["pane_id"]),
        &mut defs,
    );
    push(
        "git_files",
        "Changed-file list for the repository containing a pane's cwd (rebuildup.git files).",
        schema(
            json!({
                "pane_id": {"type": "string"},
                "path": {"type": "array", "items": {"type": "string"}, "description": "pathspec filters"},
            }),
            &["pane_id"],
        ),
        &mut defs,
    );
    push(
        "git_log",
        "Git log for the repository containing a pane's cwd (rebuildup.git log).",
        schema(
            json!({
                "pane_id": {"type": "string"},
                "limit": {"type": "number"},
                "skip": {"type": "number"},
                "all": {"type": "boolean"},
                "first_parent": {"type": "boolean"},
                "author": {"type": "string"},
                "grep": {"type": "string"},
                "since": {"type": "string"},
                "until": {"type": "string"},
                "path": {"type": "array", "items": {"type": "string"}},
            }),
            &["pane_id"],
        ),
        &mut defs,
    );
    push(
        "projects_list",
        "List registered projects (rebuildup.projects list).",
        schema(
            json!({"all": {"type": "boolean", "description": "include archived"}}),
            &[],
        ),
        &mut defs,
    );
    push(
        "usage_report",
        "Provider-reported token usage totals over the rebuildup.conversations index (rebuildup.usage usage). Read-only; does not refresh the index.",
        schema(json!({
            "from": {"type": "string", "description": "ISO timestamp window start"},
            "to": {"type": "string", "description": "ISO timestamp window end"},
            "pane": {"type": "string", "description": "filter by pane_id"},
            "session_id": {"type": "string", "description": "filter by provider session id"},
            "provider": {"type": "string", "description": "filter by provider id"},
        }), &[]),
        &mut defs,
    );
    // --- Mutations ---------------------------------------------------------
    push(
        "agent_prompt",
        "Submit prompt text to an agent (rebuildup.controls send → agent.prompt; blocked agents are refused upstream_gap/requires_interactive_input). Optional wait_until/timeout_ms observe post-submit status. expect_* args pin the agent generation; stale targets fail stale_generation before any input is sent.",
        schema(merge_props(json!({
            "target": {"type": "string", "description": "herdr agent target (pane id or agent name)"},
            "text": {"type": "string", "description": "prompt text (must not start with '--')"},
            "wait": {"type": "boolean", "description": "wait for a post-submit status (controls --wait)"},
            "wait_until": {"type": "array", "items": {"type": "string", "enum": AGENT_STATUSES}, "description": "statuses to wait for after submission"},
            "timeout_ms": {"type": "number", "description": "wait timeout in ms"},
        }), expect_properties()), &["target", "text"]),
        &mut defs,
    );
    push(
        "agent_wait",
        "Block until an agent reaches one of until[] (default upstream idle/done/blocked) or timeout_ms elapses (rebuildup.controls wait → agent.wait). Read-level blocking observation; no mutation.",
        schema(merge_props(json!({
            "target": {"type": "string", "description": "herdr agent target (pane id or agent name)"},
            "until": {"type": "array", "items": {"type": "string", "enum": AGENT_STATUSES}, "description": "statuses to wait for"},
            "timeout_ms": {"type": "number", "description": "wait timeout in ms"},
        }), expect_properties()), &["target"]),
        &mut defs,
    );
    push(
        "agent_interrupt",
        "PTY-level key injection into an agent's terminal (rebuildup.controls interrupt → agent.send_keys; default esc). NOT a structured interrupt API — effect depends on the provider's keybindings.",
        schema(merge_props(json!({
            "target": {"type": "string", "description": "herdr agent target (pane id or agent name)"},
            "keys": {"type": "array", "items": {"type": "string"}, "description": "key names to inject (e.g. [\"esc\"], [\"ctrl+c\"]); default [\"esc\"]"},
        }), expect_properties()), &["target"]),
        &mut defs,
    );
    push(
        "agent_start",
        "Launch an agent in an existing shell pane (rebuildup.controls start → agent.start with the per-provider launch table). permission_mode is capped by the negotiated access level: supervised allows only 'supervised'; full allows all modes. extra_args are denylist-screened provider passthrough (no --unsafe-args equivalent).",
        schema(merge_props(json!({
            "pane_id": {"type": "string", "description": "existing pane at an interactive shell prompt"},
            "agent": {"type": "string", "description": "provider agent kind (e.g. claude, codex)"},
            "name": {"type": "string", "description": "agent name ([a-z][a-z0-9_-]{0,31})"},
            "model": {"type": "string"},
            "reasoning": {"type": "string"},
            "permission_mode": {"type": "string", "enum": CONTROLS_PERMISSION_MODES, "description": "provider permission mode; capped by access level"},
            "resume": {"type": "string", "description": "raw provider session value to resume"},
            "resume_from": {"type": "string", "description": "agent target whose reported agent_session to resume"},
            "extra_args": {"type": "array", "items": {"type": "string"}, "description": "provider CLI arg passthrough (--arg; denylist enforced, no unsafe opt-out)"},
            "timeout_ms": {"type": "number", "description": "startup readiness timeout (3000,300000]"},
            "wait": {"type": "boolean", "description": "post-launch agent.wait observation"},
            "wait_until": {"type": "array", "items": {"type": "string", "enum": AGENT_STATUSES}},
            "wait_timeout_ms": {"type": "number"},
        }), expect_properties()), &["pane_id", "agent"]),
        &mut defs,
    );
    push(
        "workspace_create",
        "Create a dedicated workspace+tab+root pane (herdr workspace.create). No env passthrough in v1 — pane environment is herdr's authority and tool arguments must never carry secrets.",
        schema(json!({
            "cwd": {"type": "string", "description": "working directory for the root pane"},
            "label": {"type": "string", "description": "workspace label"},
            "focus": {"type": "boolean", "description": "focus the new workspace (herdr default applies when omitted)"},
        }), &[]),
        &mut defs,
    );
    push(
        "handoff_invoke",
        "Invoke rebuildup.handoff execute/delegate/merge-back (ADR-0021 boundaries; same-session only, --remote is not exposed in v1). The handoff plugin owns record state and staleness gates; this tool only forwards the contract CLI call.",
        schema(json!({
            "operation": {"type": "string", "enum": ["execute", "delegate", "merge-back"], "description": "handoff operation"},
            "id": {"type": "string", "description": "handoff id (execute) / parent handoff id (delegate) / child handoff id (merge-back)"},
            "target_pane": {"type": "string"},
            "target_workspace": {"type": "string"},
            "new_workspace": {"type": "boolean"},
            "worktree": {"type": "boolean", "description": "execute/delegate: herdr worktree.create target"},
            "worktree_branch": {"type": "string"},
            "worktree_base": {"type": "string"},
            "provider": {"type": "string", "description": "opaque provider/route hint"},
            "model": {"type": "string"},
            "strategy": {"type": "string", "enum": ["native_resume", "portable_context"]},
            "task": {"type": "string", "description": "delegate/merge-back task text"},
            "note": {"type": "string"},
            "requirement": {"type": "array", "items": {"type": "string"}},
            "conversation": {"type": "array", "items": {"type": "string"}},
            "checkpoint": {"type": "array", "items": {"type": "string"}},
            "external": {"type": "array", "items": {"type": "string"}},
            "handoff": {"type": "array", "items": {"type": "string"}},
            "link_note": {"type": "string"},
            "wait_ms": {"type": "number"},
            "cleanup_on_failure": {"type": "boolean"},
            "no_execute": {"type": "boolean", "description": "delegate/merge-back: record intent only"},
            "dry_run": {"type": "boolean", "description": "preview without mutating"},
        }), &["operation", "id"]),
        &mut defs,
    );
    // --- Events -------------------------------------------------------------
    push(
        "events_subscribe",
        "Subscribe to herdr session events (events.subscribe surface) as an in-process MCP subscription. types[] selects subscription types (default pane.agent_status_changed); filters pane_id/workspace_id/agent_status/agent narrow delivery client-side; pane-parameterized types are expanded across the resolved pane set. Returns subscription_id, covered pane_ids, an initial session.snapshot baseline, and the reconnect policy. Read-only observation; events are pulled via events_poll/events_wait — a socket drop is always reported as gap+resync notices, never as 'no events'.",
        schema(json!({
            "types": {"type": "array", "items": {"type": "string"}, "description": "subscription types (e.g. pane.agent_status_changed, pane.output_matched, pane.scroll_changed, workspace.created, pane.closed, layout.updated); default [pane.agent_status_changed]"},
            "pane_id": {"type": "string", "description": "restrict to one pane (must exist live)"},
            "workspace_id": {"type": "string", "description": "restrict to panes in one workspace (must exist live)"},
            "agent_status": {"type": "string", "enum": AGENT_STATUSES, "description": "client-side + upstream filter on agent_status"},
            "agent": {"type": "string", "description": "client-side filter on event agent/display_agent"},
            "match": {"type": "object", "description": "required with pane.output_matched: {type: substring|regex, value}", "properties": {"type": {"type": "string", "enum": ["substring", "regex"]}, "value": {"type": "string"}}, "required": ["type", "value"], "additionalProperties": false},
            "source": {"type": "string", "enum": ["visible", "recent", "recent_unwrapped", "detection"], "description": "pane.output_matched read source (default recent)"},
            "lines": {"type": "number", "description": "pane.output_matched read window"},
            "strip_ansi": {"type": "boolean", "description": "pane.output_matched strip ANSI (default true upstream)"},
        }), &[]),
        &mut defs,
    );
    push(
        "events_poll",
        "Non-blocking read of a subscription's buffered events/notices newer than cursor (default 0 = whole retained buffer, capped at 1000 items). Returns events[], gap/resync notices[], next_cursor, status, reconnects.",
        schema(json!({
            "subscription_id": {"type": "string"},
            "cursor": {"type": "number", "description": "seq cursor from a previous next_cursor"},
        }), &["subscription_id"]),
        &mut defs,
    );
    push(
        "events_wait",
        "Block until an event newer than cursor arrives on the subscription (or timeout_ms, default 30000, cap 120000). types[] optionally narrows matching event names. Returns the same shape as events_poll plus timed_out; gap/resync notices never satisfy the wait but are returned.",
        schema(json!({
            "subscription_id": {"type": "string"},
            "cursor": {"type": "number"},
            "types": {"type": "array", "items": {"type": "string"}, "description": "canonical event names to wait for"},
            "timeout_ms": {"type": "number"},
        }), &["subscription_id"]),
        &mut defs,
    );
    push(
        "events_unsubscribe",
        "Tear down an event subscription; buffered items are discarded (counted in discarded_items).",
        schema(json!({"subscription_id": {"type": "string"}}), &["subscription_id"]),
        &mut defs,
    );

    // Planned tools still appear in tools/list but have no handler.
    for spec in TOOL_TABLE {
        if defs.iter().any(|d| d.name == spec.name) {
            continue;
        }
        let name = spec.name;
        let description: &'static str = Box::leak(
            format!(
                "{} — planned ({}); lands in a later ticket of #30.",
                name, spec.status
            )
            .into_boxed_str(),
        );
        defs.push(ToolDefinition {
            name,
            description,
            input_schema: schema(json!({}), &[]),
            spec_index: spec_for(name),
        });
    }
    defs
}

// --- Handlers -----------------------------------------------------------------------

fn handle_herdr_capability(ctx: &ToolContext) -> Result<Value, ToolError> {
    Ok(json!({
        "contract": CONTRACT,
        "contract_status": CONTRACT_STATUS,
        "surfaces": surface_status(),
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "access_level": ctx.access_level.as_str(),
        "access_levels": {"levels": ACCESS_LEVELS, "default": DEFAULT_ACCESS_LEVEL.as_str()},
        "resolved_session": {
            "socket": ctx.socket_path,
            "session": ctx.session_name,
            "resolved_via": ctx.resolved_via,
        },
        "tools": tool_definition_json(),
        "plugins": plugin_availability(ctx),
        "error_codes": ERROR_CODES,
        "upstream_gaps": upstream_gaps(),
        "remote": {
            "status": "excluded_v1",
            "tracking": "herdrdev/herdr#6199",
            "note": "no inbound HTTP/OAuth in herdr; local stdio only",
        },
    }))
}

fn handle_session_snapshot(ctx: &ToolContext) -> Result<Value, ToolError> {
    let snapshot = live_snapshot(ctx)?;
    Ok(json!({
        "snapshot": snapshot,
        "identity": identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    }))
}

fn handle_agent_list(ctx: &ToolContext) -> Result<Value, ToolError> {
    let snapshot = live_snapshot(ctx)?;
    let result =
        request(ctx, "agent.list", json!({})).map_err(|e| map_upstream_error(&e, "agent.list"))?;
    // TS agentList: `{agents}` envelope wins; otherwise the whole result.
    let list = if result.get("agents").is_some() {
        json!({"agents": result.get("agents").cloned().unwrap_or(Value::Null)})
    } else {
        result
    };
    let agents = list.get("agents").cloned().unwrap_or_else(|| json!([]));
    Ok(json!({
        "agents": agents,
        "identity": identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    }))
}

fn handle_agent_get(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let target = require_string(args, "target")?;
    let resolved = resolve_agent(ctx, &target, args)?;
    Ok(json!({
        "agent": resolved.agent,
        "identity": resolved.identity,
    }))
}

fn handle_agent_read(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let target = require_string(args, "target")?;
    let source = optional_string(args, "source")?.unwrap_or_else(|| "recent".into());
    if !["visible", "recent", "recent_unwrapped", "detection"].contains(&source.as_str()) {
        return Err(invalid_params(&format!("invalid source: {}", source)));
    }
    let format = optional_string(args, "format")?.unwrap_or_else(|| "text".into());
    if format != "text" && format != "ansi" {
        return Err(invalid_params(&format!("invalid format: {}", format)));
    }
    let lines = optional_number(args, "lines")?;
    let strip_ansi = optional_boolean(args, "strip_ansi")?.unwrap_or(true);
    let resolved = resolve_agent(ctx, &target, args)?;
    let mut wire = json!({"target": target, "source": source});
    if let Some(l) = lines {
        wire["lines"] = json!(l);
    }
    wire["format"] = json!(format);
    wire["strip_ansi"] = json!(strip_ansi);
    let result = request(ctx, "agent.read", wire)
        .map_err(|e| map_upstream_error(&e, &format!("agent.read {}", target)))?;
    // Tolerant unwrap: `{read: {...}}` envelope or a bare read object.
    let read = match result.get("read") {
        Some(v) if v.is_object() => v.clone(),
        Some(_) => json!({}),
        None => result.clone(),
    };
    Ok(json!({
        "read": read,
        "identity": resolved.identity,
    }))
}

fn handle_workspace_list(ctx: &ToolContext) -> Result<Value, ToolError> {
    let snapshot = live_snapshot(ctx)?;
    let workspaces = snapshot
        .get("workspaces")
        .cloned()
        .unwrap_or_else(|| json!([]));
    Ok(json!({
        "workspaces": workspaces,
        "identity": identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    }))
}

fn handle_pane_list(ctx: &ToolContext) -> Result<Value, ToolError> {
    let snapshot = live_snapshot(ctx)?;
    let panes = snapshot
        .get("panes")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let agents = snapshot
        .get("agents")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::with_capacity(panes.len());
    for pane in &panes {
        let pane_id = pane.get("pane_id").and_then(|v| v.as_str()).unwrap_or("");
        let agent = agents.get(pane_id);
        // The wire carries agent_status on the pane itself; the
        // normalized agents map may have no entry for agent-less panes.
        let pane_status = pane.get("agent_status").and_then(|v| v.as_str());
        let pane_seq = pane
            .get("state_change_seq")
            .filter(|v| v.is_number())
            .cloned();
        let mut item = pane.as_object().cloned().unwrap_or_default();
        let agent_status = agent
            .and_then(|a| a.get("agent_status"))
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| pane_status.map(|s| json!(s)))
            .unwrap_or(Value::Null);
        let agent_seq = agent
            .and_then(|a| a.get("state_change_seq"))
            .filter(|v| !v.is_null())
            .cloned()
            .or_else(|| pane_seq.clone())
            .unwrap_or(Value::Null);
        let agent_session = agent
            .and_then(|a| a.get("agent_session"))
            .cloned()
            .unwrap_or(Value::Null);
        item.insert("agent_status".into(), agent_status);
        item.insert("state_change_seq".into(), agent_seq);
        item.insert("agent_session".into(), agent_session);
        out.push(Value::Object(item));
    }
    Ok(json!({
        "panes": out,
        "identity": identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    }))
}

fn handle_conversations_search(
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let query = require_string(args, "query")?;
    let mut cli_args = vec!["search".to_string(), query];
    let pane = optional_string(args, "pane")?;
    let session_id = optional_string(args, "session_id")?;
    let provider = optional_string(args, "provider")?;
    let event_type = optional_string(args, "type")?;
    let limit = optional_number(args, "limit")?;
    let cursor = optional_string(args, "cursor")?;
    if let Some(v) = &pane {
        cli_args.push("--pane".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &session_id {
        cli_args.push("--session-id".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &provider {
        cli_args.push("--provider".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &event_type {
        cli_args.push("--type".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = limit {
        cli_args.push("--limit".into());
        cli_args.push((v.floor() as i64).to_string());
    }
    if let Some(v) = &cursor {
        cli_args.push("--cursor".into());
        cli_args.push(v.clone());
    }
    plugin_command(
        ctx,
        "rebuildup.conversations",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.conversations")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )
}

fn handle_conversations_show(
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let reference = require_string(args, "ref")?;
    let mut cli_args = vec!["show".to_string(), reference];
    let pane = optional_string(args, "pane")?;
    let session_id = optional_string(args, "session_id")?;
    let provider = optional_string(args, "provider")?;
    if let Some(v) = &pane {
        cli_args.push("--pane".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &session_id {
        cli_args.push("--session-id".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &provider {
        cli_args.push("--provider".into());
        cli_args.push(v.clone());
    }
    plugin_command(
        ctx,
        "rebuildup.conversations",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.conversations")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )
}

fn git_pane_identity(
    ctx: &ToolContext,
    args: &Map<String, Value>,
) -> Result<(String, Value), ToolError> {
    let pane_id = require_string(args, "pane_id")?;
    let snapshot = live_snapshot(ctx)?;
    let identity = pane_identity(ctx, &snapshot, &pane_id)?;
    Ok((pane_id, identity))
}

fn handle_git_status(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let (pane_id, identity) = git_pane_identity(ctx, args)?;
    let out = plugin_command(
        ctx,
        "rebuildup.git",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.git")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &["status".into(), pane_id],
    )?;
    let mut m = as_record(&out);
    m.insert("identity".into(), identity);
    Ok(Value::Object(m))
}

fn handle_git_files(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let paths = optional_string_array(args, "path")?;
    let (pane_id, identity) = git_pane_identity(ctx, args)?;
    let mut cli_args = vec!["files".to_string(), pane_id];
    for p in paths.unwrap_or_default() {
        cli_args.push("--path".into());
        cli_args.push(p);
    }
    let out = plugin_command(
        ctx,
        "rebuildup.git",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.git")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let mut m = as_record(&out);
    m.insert("identity".into(), identity);
    Ok(Value::Object(m))
}

fn handle_git_log(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let (pane_id, identity) = git_pane_identity(ctx, args)?;
    let mut cli_args = vec!["log".to_string(), pane_id];
    let limit = optional_number(args, "limit")?;
    let skip = optional_number(args, "skip")?;
    let all = optional_boolean(args, "all")?;
    let first_parent = optional_boolean(args, "first_parent")?;
    let author = optional_string(args, "author")?;
    let grep = optional_string(args, "grep")?;
    let since = optional_string(args, "since")?;
    let until = optional_string(args, "until")?;
    let paths = optional_string_array(args, "path")?;
    if let Some(v) = limit {
        cli_args.push("--limit".into());
        cli_args.push((v.floor() as i64).to_string());
    }
    if let Some(v) = skip {
        cli_args.push("--skip".into());
        cli_args.push((v.floor() as i64).to_string());
    }
    if all == Some(true) {
        cli_args.push("--all".into());
    }
    if first_parent == Some(true) {
        cli_args.push("--first-parent".into());
    }
    if let Some(v) = &author {
        cli_args.push("--author".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &grep {
        cli_args.push("--grep".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &since {
        cli_args.push("--since".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &until {
        cli_args.push("--until".into());
        cli_args.push(v.clone());
    }
    for p in paths.unwrap_or_default() {
        cli_args.push("--path".into());
        cli_args.push(p);
    }
    let out = plugin_command(
        ctx,
        "rebuildup.git",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.git")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let mut m = as_record(&out);
    m.insert("identity".into(), identity);
    Ok(Value::Object(m))
}

fn handle_projects_list(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let mut cli_args = vec!["list".to_string()];
    if optional_boolean(args, "all")? == Some(true) {
        cli_args.push("--all".into());
    }
    plugin_command(
        ctx,
        "rebuildup.projects",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.projects")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )
}

fn handle_usage_report(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let mut cli_args = vec!["usage".to_string()];
    let from = optional_string(args, "from")?;
    let to = optional_string(args, "to")?;
    let pane = optional_string(args, "pane")?;
    let session_id = optional_string(args, "session_id")?;
    let provider = optional_string(args, "provider")?;
    if let Some(v) = &from {
        cli_args.push("--from".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &to {
        cli_args.push("--to".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &pane {
        cli_args.push("--pane".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &session_id {
        cli_args.push("--session-id".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &provider {
        cli_args.push("--provider".into());
        cli_args.push(v.clone());
    }
    // Read-only surface: never pass --refresh.
    plugin_command(
        ctx,
        "rebuildup.usage",
        plugincli::READ_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.usage")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )
}

// --- Mutation handlers ---------------------------------------------------------------

fn handle_agent_prompt(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let target = require_string(args, "target")?;
    let text = require_string(args, "text")?;
    // controls parses `--*` argv as flags; prompt text must be a
    // positional, so a leading-dash text would be silently re-parsed.
    if text.starts_with("--") {
        return Err(invalid_params(
            "text must not start with '--' (controls CLI flag syntax)",
        ));
    }
    let wait = optional_boolean(args, "wait")?;
    let wait_until = optional_status_array(args, "wait_until")?;
    let timeout_ms = optional_number(args, "timeout_ms")?;
    // Resolve + generation-guard first: stale/reused identities are
    // refused before the controls CLI (and its agent.prompt) ever runs.
    let resolved = resolve_agent(ctx, &target, args)?;
    let mut cli_args = vec!["send".to_string(), target.clone(), text];
    if wait == Some(true) {
        cli_args.push("--wait".into());
    }
    cli_args.extend(status_cli_args("--wait-until", wait_until.as_deref()));
    if let Some(v) = timeout_ms {
        cli_args.push("--timeout-ms".into());
        cli_args.push(v.to_string());
    }
    cli_args.extend(expect_cli_args(args)?);
    let out = plugin_command(
        ctx,
        "rebuildup.controls",
        plugincli::MUTATION_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.controls")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let mut m = as_record(&out);
    m.insert("identity".into(), resolved.identity);
    m.insert(
        "effects".into(),
        json!([plugin_cli_effect(
            "rebuildup.controls",
            "send",
            Some(json!({
                "target": target,
                "waited": wait == Some(true) || wait_until.is_some() || timeout_ms.is_some(),
            })),
        )]),
    );
    Ok(Value::Object(m))
}

fn handle_agent_wait(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let target = require_string(args, "target")?;
    let until = optional_status_array(args, "until")?;
    let timeout_ms = optional_number(args, "timeout_ms")?;
    let resolved = resolve_agent(ctx, &target, args)?;
    let mut cli_args = vec!["wait".to_string(), target.clone()];
    cli_args.extend(status_cli_args("--until", until.as_deref()));
    if let Some(v) = timeout_ms {
        cli_args.push("--timeout-ms".into());
        cli_args.push(v.to_string());
    }
    cli_args.extend(expect_cli_args(args)?);
    let out = plugin_command(
        ctx,
        "rebuildup.controls",
        plugincli::MUTATION_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.controls")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let mut m = as_record(&out);
    m.insert("identity".into(), resolved.identity);
    m.insert(
        "effects".into(),
        json!([plugin_cli_effect(
            "rebuildup.controls",
            "wait",
            Some(json!({"target": target})),
        )]),
    );
    Ok(Value::Object(m))
}

fn handle_agent_interrupt(
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let target = require_string(args, "target")?;
    let keys = optional_string_array(args, "keys")?;
    let resolved = resolve_agent(ctx, &target, args)?;
    let mut cli_args = vec!["interrupt".to_string(), target.clone()];
    for key in keys.clone().unwrap_or_default() {
        cli_args.push("--key".into());
        cli_args.push(key);
    }
    cli_args.extend(expect_cli_args(args)?);
    let out = plugin_command(
        ctx,
        "rebuildup.controls",
        plugincli::MUTATION_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.controls")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let mut m = as_record(&out);
    m.insert("identity".into(), resolved.identity);
    m.insert(
        "effects".into(),
        json!([plugin_cli_effect(
            "rebuildup.controls",
            "interrupt",
            Some(json!({
                "target": target,
                "pty_level": true,
                "keys": keys.unwrap_or_else(|| vec!["esc".to_string()]),
            })),
        )]),
    );
    Ok(Value::Object(m))
}

fn handle_agent_start(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let pane_id = require_string(args, "pane_id")?;
    let kind = require_string(args, "agent")?;
    let name = optional_string(args, "name")?;
    let model = optional_string(args, "model")?;
    let reasoning = optional_string(args, "reasoning")?;
    let permission_mode_raw = optional_string(args, "permission_mode")?;
    let resume = optional_string(args, "resume")?;
    let resume_from = optional_string(args, "resume_from")?;
    let extra_args = optional_string_array(args, "extra_args")?;
    let timeout_ms = optional_number(args, "timeout_ms")?;
    let wait = optional_boolean(args, "wait")?;
    let wait_until = optional_status_array(args, "wait_until")?;
    let wait_timeout_ms = optional_number(args, "wait_timeout_ms")?;

    if resume.is_some() && resume_from.is_some() {
        return Err(invalid_params(
            "agent_start accepts at most one of resume / resume_from",
        ));
    }
    let mut permission_mode: Option<String> = None;
    if let Some(raw) = &permission_mode_raw {
        if !CONTROLS_PERMISSION_MODES.contains(&raw.as_str()) {
            return Err(invalid_params(&format!(
                "permission_mode must be one of {}, got: {}",
                CONTROLS_PERMISSION_MODES.join("|"),
                raw
            )));
        }
        permission_mode = Some(raw.clone());
    }

    // Access-level permission cap (ADR-0025 §2, issue #139): an agent
    // MCP starts must never run with more provider permission than the
    // negotiated level. Evaluated before any socket call.
    let cap = access_permission_cap(ctx.access_level);
    let mut effective_mode: Option<String> = None;
    if let Some(mode) = &permission_mode {
        if permission_mode_rank(mode) > permission_mode_rank(cap) {
            return Err(ToolError::new(
                McpErrorCode::CapabilityDenied,
                format!(
                    "permission_mode '{}' exceeds the '{}' access level (cap: '{}')",
                    mode,
                    ctx.access_level.as_str(),
                    cap
                ),
                Some(json!({
                    "tool": "agent_start",
                    "requested": mode,
                    "access_level": ctx.access_level.as_str(),
                    "cap": cap,
                })),
            ));
        }
        effective_mode = Some(mode.clone());
    } else if ctx.access_level != AccessLevel::Full {
        // No explicit mode: still pin the cap so the provider default can
        // never silently exceed the negotiated level.
        effective_mode = Some(cap.to_string());
    }

    // The pane must exist in the live snapshot before anything is
    // launched — a stale/reused pane id is refused, never started on.
    let snapshot = live_snapshot(ctx)?;
    let pane_ident = pane_identity(ctx, &snapshot, &pane_id)?;

    let mut cli_args = vec![
        "start".to_string(),
        pane_id.clone(),
        "--agent".to_string(),
        kind.clone(),
    ];
    if let Some(v) = &name {
        cli_args.push("--name".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &model {
        cli_args.push("--model".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &reasoning {
        cli_args.push("--reasoning".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &effective_mode {
        cli_args.push("--permission-mode".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &resume {
        cli_args.push("--resume".into());
        cli_args.push(v.clone());
    }
    if let Some(v) = &resume_from {
        cli_args.push("--resume-from".into());
        cli_args.push(v.clone());
    }
    for arg in extra_args.clone().unwrap_or_default() {
        cli_args.push("--arg".into());
        cli_args.push(arg);
    }
    if let Some(v) = timeout_ms {
        cli_args.push("--timeout-ms".into());
        cli_args.push(v.to_string());
    }
    if wait == Some(true) {
        cli_args.push("--wait".into());
    }
    cli_args.extend(status_cli_args("--wait-until", wait_until.as_deref()));
    if let Some(v) = wait_timeout_ms {
        cli_args.push("--wait-timeout-ms".into());
        cli_args.push(v.to_string());
    }
    cli_args.extend(expect_cli_args(args)?);

    let out = plugin_command(
        ctx,
        "rebuildup.controls",
        plugincli::MUTATION_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.controls")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let identity = launched_agent_identity(ctx, &pane_id)?;
    let mut m = as_record(&out);
    m.insert("identity".into(), identity);
    m.insert("target_pane".into(), pane_ident);
    m.insert(
        "effects".into(),
        json!([plugin_cli_effect(
            "rebuildup.controls",
            "start",
            Some(json!({
                "pane_id": pane_id,
                "agent": kind,
                "permission_mode": effective_mode,
                "permission_mode_capped": permission_mode != effective_mode,
            })),
        )]),
    );
    Ok(Value::Object(m))
}

fn handle_workspace_create(
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let cwd = optional_string(args, "cwd")?;
    let label = optional_string(args, "label")?;
    let focus = optional_boolean(args, "focus")?;
    let mut params = Map::new();
    if let Some(v) = &cwd {
        params.insert("cwd".into(), json!(v));
    }
    if let Some(v) = &label {
        params.insert("label".into(), json!(v));
    }
    if let Some(v) = focus {
        params.insert("focus".into(), json!(v));
    }
    let created = request(ctx, "workspace.create", Value::Object(params))
        .map_err(|e| map_upstream_error(&e, "workspace.create"))?;
    let snapshot = live_snapshot(ctx)?;
    let ws = as_record(created.get("workspace").unwrap_or(&Value::Null));
    let tab = as_record(created.get("tab").unwrap_or(&Value::Null));
    let root_pane = as_record(created.get("root_pane").unwrap_or(&Value::Null));
    let str_of =
        |m: &Map<String, Value>, k: &str| m.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    let fields = IdentityFields {
        workspace_id: str_of(&ws, "workspace_id"),
        tab_id: str_of(&tab, "tab_id"),
        pane_id: str_of(&root_pane, "pane_id"),
        ..Default::default()
    };
    let identity = identity_block(ctx, Some(&snapshot), &fields);
    Ok(json!({
        "created": {
            "workspace": created.get("workspace").cloned().unwrap_or_else(|| json!({})),
            "tab": created.get("tab").cloned().unwrap_or_else(|| json!({})),
            "root_pane": created.get("root_pane").cloned().unwrap_or_else(|| json!({})),
        },
        "identity": identity,
        "effects": [{
            "surface": "herdr",
            "method": "workspace.create",
            "detail": {
                "cwd": cwd,
                "label": label,
                "focus": focus,
            },
        }],
    }))
}

fn handle_handoff_invoke(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let operation = require_string(args, "operation")?;
    if !["execute", "delegate", "merge-back"].contains(&operation.as_str()) {
        return Err(invalid_params(&format!(
            "operation must be execute|delegate|merge-back, got: {}",
            operation
        )));
    }
    let id = require_string(args, "id")?;

    // Per-operation flag allowlist → handoff CLI flags.
    struct OpSpec {
        value: &'static [(&'static str, &'static str)],
        boolean: &'static [(&'static str, &'static str)],
        array: &'static [(&'static str, &'static str)],
        number: &'static [(&'static str, &'static str)],
    }
    let execute_spec = OpSpec {
        value: &[
            ("target_pane", "--target-pane"),
            ("target_workspace", "--target-workspace"),
            ("worktree_branch", "--worktree-branch"),
            ("worktree_base", "--worktree-base"),
            ("provider", "--provider"),
            ("model", "--model"),
        ],
        boolean: &[
            ("new_workspace", "--new-workspace"),
            ("worktree", "--worktree"),
            ("cleanup_on_failure", "--cleanup-on-failure"),
            ("dry_run", "--dry-run"),
        ],
        array: &[],
        number: &[("wait_ms", "--wait-ms")],
    };
    let delegate_spec = OpSpec {
        value: &[
            ("task", "--task"),
            ("strategy", "--strategy"),
            ("provider", "--provider"),
            ("model", "--model"),
            ("target_pane", "--target-pane"),
            ("target_workspace", "--target-workspace"),
            ("worktree_branch", "--worktree-branch"),
            ("worktree_base", "--worktree-base"),
            ("link_note", "--link-note"),
            ("note", "--note"),
        ],
        boolean: &[
            ("new_workspace", "--new-workspace"),
            ("worktree", "--worktree"),
            ("cleanup_on_failure", "--cleanup-on-failure"),
            ("no_execute", "--no-execute"),
            ("dry_run", "--dry-run"),
        ],
        array: &[
            ("requirement", "--requirement"),
            ("conversation", "--conversation"),
            ("checkpoint", "--checkpoint"),
            ("external", "--external"),
            ("handoff", "--handoff"),
        ],
        number: &[("wait_ms", "--wait-ms")],
    };
    let merge_spec = OpSpec {
        value: &[
            ("task", "--task"),
            ("link_note", "--link-note"),
            ("note", "--note"),
        ],
        boolean: &[("no_execute", "--no-execute"), ("dry_run", "--dry-run")],
        array: &[
            ("requirement", "--requirement"),
            ("conversation", "--conversation"),
            ("checkpoint", "--checkpoint"),
            ("external", "--external"),
            ("handoff", "--handoff"),
        ],
        number: &[("wait_ms", "--wait-ms")],
    };
    let spec = match operation.as_str() {
        "execute" => &execute_spec,
        "delegate" => &delegate_spec,
        _ => &merge_spec,
    };

    let mut allowed: Vec<&str> = Vec::new();
    for (arg, _) in spec
        .value
        .iter()
        .chain(spec.boolean)
        .chain(spec.array)
        .chain(spec.number)
    {
        allowed.push(arg);
    }
    let provided: Vec<&str> = args
        .keys()
        .map(|k| k.as_str())
        .filter(|k| *k != "operation" && *k != "id" && !args[*k].is_null())
        .collect();
    let rejected: Vec<&str> = provided
        .iter()
        .copied()
        .filter(|k| !allowed.contains(k))
        .collect();
    if !rejected.is_empty() {
        let mut sorted = allowed.clone();
        sorted.sort();
        return Err(invalid_params_d(
            &format!(
                "arguments not valid for handoff {}: {} (valid: {})",
                operation,
                rejected.join(", "),
                sorted.join(", ")
            ),
            json!({"operation": operation, "rejected": rejected}),
        ));
    }

    // --worktree-branch/--worktree-base without --worktree is a usage
    // error upstream; surface it here with the same honesty.
    if spec.boolean.iter().any(|(a, _)| *a == "worktree")
        && args.get("worktree") != Some(&json!(true))
        && (args.get("worktree_branch").is_some_and(|v| !v.is_null())
            || args.get("worktree_base").is_some_and(|v| !v.is_null()))
    {
        return Err(invalid_params(
            "worktree_branch/worktree_base require worktree: true",
        ));
    }

    let mut cli_args = vec![operation.clone(), id.clone()];
    for (arg, flag) in spec.value {
        if let Some(v) = optional_string(args, arg)? {
            cli_args.push(flag.to_string());
            cli_args.push(v);
        }
    }
    for (arg, flag) in spec.number {
        if let Some(v) = optional_number(args, arg)? {
            cli_args.push(flag.to_string());
            cli_args.push(v.to_string());
        }
    }
    for (arg, flag) in spec.boolean {
        if optional_boolean(args, arg)? == Some(true) {
            cli_args.push(flag.to_string());
        }
    }
    for (arg, flag) in spec.array {
        for v in optional_string_array(args, arg)?.unwrap_or_default() {
            cli_args.push(flag.to_string());
            cli_args.push(v);
        }
    }

    // Session-level identity echo: the record's own transfer identity
    // travels inside the handoff result; the MCP block pins the herdr
    // session this invocation targeted.
    let snapshot = live_snapshot(ctx)?;
    let out = plugin_command(
        ctx,
        "rebuildup.handoff",
        plugincli::MUTATION_PLUGIN_CONTRACTS
            .iter()
            .find(|(id, _)| *id == "rebuildup.handoff")
            .map(|(_, c)| *c)
            .unwrap_or(""),
        &cli_args,
    )?;
    let mut m = as_record(&out);
    m.insert(
        "identity".into(),
        identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    );
    m.insert(
        "effects".into(),
        json!([plugin_cli_effect(
            "rebuildup.handoff",
            &operation,
            Some(json!({"id": id})),
        )]),
    );
    Ok(Value::Object(m))
}

// --- Event handlers ------------------------------------------------------------------

fn handle_events_subscribe(
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let spec = crate::events::parse_subscribe_args(&Value::Object(args.clone()))
        .map_err(|e| map_event_error(e, "events_subscribe"))?;
    let result = ctx
        .events
        .subscribe(spec)
        .map_err(|e| map_event_error(e, "events_subscribe"))?;
    let snapshot = live_snapshot(ctx)?;
    let mut m = as_record(&result.value);
    m.insert(
        "identity".into(),
        identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    );
    Ok(Value::Object(m))
}

fn handle_events_poll(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let subscription_id = require_string(args, "subscription_id")?;
    let cursor = optional_number(args, "cursor")?;
    let result = ctx
        .events
        .poll(&subscription_id, cursor)
        .map_err(|e| map_event_error(e, "events_poll"))?;
    let snapshot = live_snapshot(ctx)?;
    let mut m = as_record(&result);
    m.insert(
        "identity".into(),
        identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    );
    Ok(Value::Object(m))
}

fn handle_events_wait(args: &Map<String, Value>, ctx: &ToolContext) -> Result<Value, ToolError> {
    let subscription_id = require_string(args, "subscription_id")?;
    let cursor = optional_number(args, "cursor")?;
    let types = optional_string_array(args, "types")?;
    let timeout_ms = optional_number(args, "timeout_ms")?;
    let result = ctx
        .events
        .wait(&subscription_id, cursor, types, timeout_ms)
        .map_err(|e| map_event_error(e, "events_wait"))?;
    let snapshot = live_snapshot(ctx)?;
    let mut m = as_record(&result);
    m.insert(
        "identity".into(),
        identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    );
    Ok(Value::Object(m))
}

fn handle_events_unsubscribe(
    args: &Map<String, Value>,
    ctx: &ToolContext,
) -> Result<Value, ToolError> {
    let subscription_id = require_string(args, "subscription_id")?;
    let result = ctx
        .events
        .unsubscribe(&subscription_id)
        .map_err(|e| map_event_error(e, "events_unsubscribe"))?;
    let snapshot = live_snapshot(ctx)?;
    let mut m = as_record(&result);
    m.insert(
        "identity".into(),
        identity_block(ctx, Some(&snapshot), &IdentityFields::default()),
    );
    Ok(Value::Object(m))
}

// --- Dispatch -------------------------------------------------------------------------

fn access_rank(level: AccessLevel) -> u8 {
    level.rank()
}

/// Dispatch one `tools/call`. Returns the MCP result object; contract
/// failures come back as `is_error` outcomes.
pub fn call_tool(name: &str, raw_args: Option<&Value>, ctx: &ToolContext) -> ToolOutcome {
    let defs = all_tool_definitions();
    let Some(def) = defs.iter().find(|d| d.name == name) else {
        return ToolOutcome {
            payload: Value::Null,
            is_error: true,
            error: Some(ToolError::new(
                McpErrorCode::InvalidParams,
                format!("unknown tool: {}", name),
                None,
            )),
        };
    };
    let spec = &TOOL_TABLE[def.spec_index];
    // Access-level enforcement before any dispatch: below-level calls
    // fail capability_denied and change nothing.
    if access_rank(spec.access) > access_rank(ctx.access_level) {
        return ToolOutcome {
            payload: Value::Null,
            is_error: true,
            error: Some(ToolError::new(
                McpErrorCode::CapabilityDenied,
                format!(
                    "tool {} requires access level '{}'; server runs at '{}'",
                    name,
                    spec.access.as_str(),
                    ctx.access_level.as_str()
                ),
                Some(json!({
                    "tool": name,
                    "required": spec.access.as_str(),
                    "negotiated": ctx.access_level.as_str(),
                })),
            )),
        };
    }
    if spec.status != "implemented" {
        return ToolOutcome {
            payload: Value::Null,
            is_error: true,
            error: Some(ToolError::new(
                McpErrorCode::Unsupported,
                format!(
                    "tool {} is planned but not implemented yet (status: {})",
                    name, spec.status
                ),
                Some(json!({"tool": name, "ticket": "#139/#140"})),
            )),
        };
    }
    // undefined/null arguments normalize to {} (TS: rawArgs == null → {}).
    let args_value = match raw_args {
        None | Some(Value::Null) => json!({}),
        Some(v) => v.clone(),
    };
    if !args_value.is_object() {
        return ToolOutcome {
            payload: Value::Null,
            is_error: true,
            error: Some(ToolError::new(
                McpErrorCode::InvalidParams,
                "tools/call arguments must be an object",
                None,
            )),
        };
    }
    // null arguments normalize to {} (TS: rawArgs == null → {}).
    let args = as_record(&args_value);
    let result: Result<Value, ToolError> = match name {
        "herdr_capability" => handle_herdr_capability(ctx),
        "session_snapshot" => handle_session_snapshot(ctx),
        "agent_list" => handle_agent_list(ctx),
        "agent_get" => handle_agent_get(&args, ctx),
        "agent_read" => handle_agent_read(&args, ctx),
        "workspace_list" => handle_workspace_list(ctx),
        "pane_list" => handle_pane_list(ctx),
        "conversations_search" => handle_conversations_search(&args, ctx),
        "conversations_show" => handle_conversations_show(&args, ctx),
        "git_status" => handle_git_status(&args, ctx),
        "git_files" => handle_git_files(&args, ctx),
        "git_log" => handle_git_log(&args, ctx),
        "projects_list" => handle_projects_list(&args, ctx),
        "usage_report" => handle_usage_report(&args, ctx),
        "agent_prompt" => handle_agent_prompt(&args, ctx),
        "agent_wait" => handle_agent_wait(&args, ctx),
        "agent_interrupt" => handle_agent_interrupt(&args, ctx),
        "agent_start" => handle_agent_start(&args, ctx),
        "workspace_create" => handle_workspace_create(&args, ctx),
        "handoff_invoke" => handle_handoff_invoke(&args, ctx),
        "events_subscribe" => handle_events_subscribe(&args, ctx),
        "events_poll" => handle_events_poll(&args, ctx),
        "events_wait" => handle_events_wait(&args, ctx),
        "events_unsubscribe" => handle_events_unsubscribe(&args, ctx),
        _ => unreachable!("spec status implemented implies handler"),
    };
    match result {
        Ok(payload) => ToolOutcome {
            payload: json!({
                "contract": CONTRACT,
                "ok": true,
                "tool": name,
                "result": payload,
            }),
            is_error: false,
            error: None,
        },
        Err(err) => ToolOutcome {
            payload: Value::Null,
            is_error: true,
            error: Some(err),
        },
    }
}
