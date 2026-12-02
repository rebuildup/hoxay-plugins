//! Same-host handoff execution for `rebuildup.handoff` (#104, parent #6 T2)
//! — Rust port of `plugins/handoff/src/execute.ts`.
//!
//! Pipeline: validate (snapshot + staleness gate) → decide strategy →
//! build bounded prompt → mark `ready` → create/reuse target surface via
//! herdr API only → `agent.start` → `agent.prompt` injection → `delivered`
//! → optional bounded `agent.wait` observation → `done`.
//!
//! Hard rules (AGENTS §4 / ADR-0017 / contract):
//! - Panes/workspaces are created ONLY through herdr's socket API
//!   (`workspace.create` / `tab.create`); the plugin never owns a PTY.
//! - `provider_hint` stays an opaque label: its first `.`-segment is used
//!   as the herdr agent `kind` for `agent.start`, nothing more. The Agent
//!   Router launcher is never invoked.
//! - A record whose `transfer_check` is not `ok` is refused BEFORE any
//!   mutation; the record stays `pending`/`ready`.
//! - Failures after `ready` persist `status: "failed"` with a structured
//!   `execution.error{step,message}` — success is never fabricated.
//!   `--cleanup-on-failure` closes only plugin-*created* panes; a reused
//!   `--target-pane` is never closed.
//! - `done` is an observed verdict, not an assumption: the target agent's
//!   raw `agent_status` must be `done`, or `idle` with
//!   `state_change_seq` advanced past the pre-prompt baseline. Anything
//!   else stays `delivered` with `execution.observed` reporting truth.

use hoxay_herdr_client::commands::{session_snapshot, CallOptions};
use hoxay_herdr_client::snapshot::{AgentInfo, PaneInfo, SessionSnapshot};
use hoxay_herdr_client::socket::{request, ClientError};
use hoxay_herdr_client::target::resolve_socket_path;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::model::{
    agent_session_ref, can_transition_status, check_transfer, now_iso_chrono, utf16_len,
    ExecutionAgent, ExecutionBundle, ExecutionError, ExecutionObservation, ExecutionStrategyUsed,
    ExecutionTarget, ExecutionWorktree, HandoffExecution, HandoffRecord, HandoffStatus,
    HandoffStrategy, PayloadRef, RemoteExecutionInfo,
};
use crate::remote::{
    build_portable_bundle, bundle_file_path, remote_info_of, write_bundle, RemoteProbe,
};
use crate::resume::{build_resume_args, resume_info, NativeResumeStatus};
use crate::state::{load_state, update_state, StateError};

// --- Errors -----------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct HandoffExecError {
    pub message: String,
    pub kind: String,
    pub extra: Option<Value>,
}

impl HandoffExecError {
    pub fn new(message: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: kind.into(),
            extra: None,
        }
    }
    pub fn with_extra(mut self, extra: Value) -> Self {
        self.extra = Some(extra);
        self
    }
}

impl std::fmt::Display for HandoffExecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for HandoffExecError {}

fn err_exec(message: impl Into<String>, kind: impl Into<String>) -> StateError {
    StateError::Handoff(HandoffExecError::new(message, kind))
}

// --- Transport ---------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct SurfaceCreateParams {
    pub cwd: Option<String>,
    pub label: Option<String>,
    pub focus: Option<bool>,
}

#[derive(Debug, Clone, Default)]
pub struct TabCreateParams {
    pub surface: SurfaceCreateParams,
    pub workspace_id: Option<String>,
}

/// Params for herdr `worktree.create` (#106). Maps onto the socket API
/// `WorktreeCreateParams`; `workspace_id` is only meaningful for
/// `worktree.open`-style calls and is unused here.
#[derive(Debug, Clone, Default)]
pub struct WorktreeCreateParams {
    pub cwd: Option<String>,
    pub label: Option<String>,
    pub focus: Option<bool>,
    pub branch: Option<String>,
    pub base: Option<String>,
    pub path: Option<String>,
}

/// `worktree.create` result (`type:"worktree_created"` envelope), kept
/// tolerant — fields the server omits stay Value::Null.
#[derive(Debug, Clone)]
pub struct WorktreeCreatedResult {
    pub workspace: Value,
    pub tab: Value,
    pub root_pane: Value,
    pub worktree: Value,
}

#[derive(Debug, Clone, Default)]
pub struct AgentStartParams {
    pub name: String,
    pub kind: String,
    pub pane_id: String,
    pub args: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentPromptWait {
    pub until: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentWaitParams {
    pub until: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
}

/// Transport failure — `message` is what TS `errorMessage(err)` produced;
/// `timed_out` mirrors the timeout classification `isTimeoutError` used.
#[derive(Debug, Clone)]
pub struct TransportError {
    pub message: String,
    pub timed_out: bool,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for TransportError {}

fn transport_err(e: ClientError) -> TransportError {
    TransportError {
        timed_out: matches!(e, ClientError::Timeout(_)),
        message: e.to_string(),
    }
}

/// Injectable herdr surface. Mirrors the wrappers in
/// packages/herdr-client; tests substitute a fake. The trailing
/// `timeout_ms` on prompt/wait is the *client* request timeout (must
/// outlive any server-side wait), distinct from the server `timeout_ms`.
pub trait HandoffTransport {
    fn snapshot(&self) -> Result<SessionSnapshot, TransportError>;
    fn workspace_create(&self, params: &SurfaceCreateParams) -> Result<Value, TransportError>;
    fn tab_create(&self, params: &TabCreateParams) -> Result<Value, TransportError>;
    fn agent_start(&self, params: &AgentStartParams) -> Result<Value, TransportError>;
    /// Tolerant unwrap: returns the agent record Value (AgentInfo shape).
    fn agent_get(&self, target: &str) -> Result<Value, TransportError>;
    fn agent_prompt(
        &self,
        target: &str,
        text: &str,
        wait: Option<&AgentPromptWait>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError>;
    fn agent_wait(
        &self,
        target: &str,
        params: &AgentWaitParams,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError>;
    fn pane_close(&self, pane_id: &str) -> Result<Value, TransportError>;
    /// herdr `worktree.create` — optional so older/fake transports degrade
    /// honestly (`worktree_unsupported`) instead of pretending.
    fn worktree_supported(&self) -> bool {
        false
    }
    fn worktree_create(
        &self,
        _params: &WorktreeCreateParams,
    ) -> Result<WorktreeCreatedResult, TransportError> {
        Err(TransportError {
            message: "worktree.create unsupported".to_string(),
            timed_out: false,
        })
    }
}

/// Server-side `agent.start` startup timeout (upstream: >3000, <=300000).
pub const AGENT_START_TIMEOUT_MS: u64 = 60_000;
/// Client ceiling added on top of any server-side wait.
const CLIENT_MARGIN_MS: u64 = 30_000;

fn as_record(value: &Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        json!({})
    }
}

/// Adapt the typed herdr-client socket calls for one invocation.
pub struct HerdrTransport {
    options: CallOptions,
}

impl HerdrTransport {
    pub fn new(options: CallOptions) -> Self {
        Self { options }
    }

    fn socket(&self) -> Result<String, TransportError> {
        resolve_socket_path(&hoxay_herdr_client::target::ResolveTargetOptions {
            session: self.options.session.clone(),
            socket_path: self.options.socket_path.clone(),
            mutation: self.options.mutation,
        })
        .map_err(|e| TransportError {
            message: e.message,
            timed_out: false,
        })
    }

    fn call(
        &self,
        method: &str,
        params: Value,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError> {
        let socket = self.socket()?;
        let timeout = timeout_ms.unwrap_or_else(|| self.options.timeout_ms.unwrap_or(10_000));
        request(&socket, method, params, timeout).map_err(transport_err)
    }
}

impl HandoffTransport for HerdrTransport {
    fn snapshot(&self) -> Result<SessionSnapshot, TransportError> {
        session_snapshot(&self.options).map_err(|e| TransportError {
            timed_out: matches!(
                e,
                hoxay_herdr_client::commands::CommandError::Client(ClientError::Timeout(_))
            ),
            message: e.to_string(),
        })
    }

    fn workspace_create(&self, params: &SurfaceCreateParams) -> Result<Value, TransportError> {
        let mut wire = Map::new();
        if let Some(cwd) = &params.cwd {
            wire.insert("cwd".into(), json!(cwd));
        }
        if let Some(label) = &params.label {
            wire.insert("label".into(), json!(label));
        }
        if let Some(focus) = params.focus {
            wire.insert("focus".into(), json!(focus));
        }
        let result = self.call("workspace.create", Value::Object(wire), None)?;
        let r = as_record(&result);
        Ok(json!({
            "type": "workspace_created",
            "workspace": as_record(r.get("workspace").unwrap_or(&Value::Null)),
            "tab": as_record(r.get("tab").unwrap_or(&Value::Null)),
            "root_pane": as_record(r.get("root_pane").unwrap_or(&Value::Null)),
        }))
    }

    fn tab_create(&self, params: &TabCreateParams) -> Result<Value, TransportError> {
        let mut wire = Map::new();
        if let Some(ws) = &params.workspace_id {
            wire.insert("workspace_id".into(), json!(ws));
        }
        if let Some(cwd) = &params.surface.cwd {
            wire.insert("cwd".into(), json!(cwd));
        }
        if let Some(label) = &params.surface.label {
            wire.insert("label".into(), json!(label));
        }
        if let Some(focus) = params.surface.focus {
            wire.insert("focus".into(), json!(focus));
        }
        let result = self.call("tab.create", Value::Object(wire), None)?;
        let r = as_record(&result);
        Ok(json!({
            "type": "tab_created",
            "tab": as_record(r.get("tab").unwrap_or(&Value::Null)),
            "root_pane": as_record(r.get("root_pane").unwrap_or(&Value::Null)),
        }))
    }

    fn agent_start(&self, params: &AgentStartParams) -> Result<Value, TransportError> {
        let mut wire = Map::new();
        wire.insert("name".into(), json!(params.name));
        wire.insert("kind".into(), json!(params.kind));
        wire.insert("pane_id".into(), json!(params.pane_id));
        if let Some(args) = &params.args {
            wire.insert("args".into(), json!(args));
        }
        if let Some(t) = params.timeout_ms {
            wire.insert("timeout_ms".into(), json!(t));
        }
        // TS: client timeout = max(options.timeoutMs, serverTimeout + margin).
        let server = params.timeout_ms.unwrap_or(AGENT_START_TIMEOUT_MS);
        let client_timeout = self
            .options
            .timeout_ms
            .unwrap_or(0)
            .max(server + CLIENT_MARGIN_MS);
        let result = self.call("agent.start", Value::Object(wire), Some(client_timeout))?;
        let inner = result
            .get("agent_started")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| result.clone());
        let inner = as_record(&inner);
        let agent = inner
            .get("agent")
            .filter(|v| !v.is_null())
            .or_else(|| result.get("agent").filter(|v| !v.is_null()))
            .cloned()
            .unwrap_or(Value::Null);
        let argv: Vec<String> = inner
            .get("argv")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| a.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        Ok(json!({ "agent": agent, "argv": argv }))
    }

    fn agent_get(&self, target: &str) -> Result<Value, TransportError> {
        let result = self.call("agent.get", json!({ "target": target }), None)?;
        let r = as_record(&result);
        Ok(r.get("agent")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(result))
    }

    fn agent_prompt(
        &self,
        target: &str,
        text: &str,
        wait: Option<&AgentPromptWait>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError> {
        let mut params = json!({ "target": target, "text": text });
        if let Some(w) = wait {
            let mut wire = Map::new();
            if let Some(until) = &w.until {
                wire.insert("until".into(), json!(until));
            }
            if let Some(t) = w.timeout_ms {
                wire.insert("timeout_ms".into(), json!(t));
            }
            params
                .as_object_mut()
                .expect("params object")
                .insert("wait".into(), Value::Object(wire));
        }
        self.call("agent.prompt", params, timeout_ms)
    }

    fn agent_wait(
        &self,
        target: &str,
        params: &AgentWaitParams,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError> {
        let mut wire = Map::new();
        wire.insert("target".into(), json!(target));
        if let Some(until) = &params.until {
            wire.insert("until".into(), json!(until));
        }
        if let Some(t) = params.timeout_ms {
            wire.insert("timeout_ms".into(), json!(t));
        }
        let client_timeout = timeout_ms.unwrap_or_else(|| {
            self.options
                .timeout_ms
                .unwrap_or(0)
                .max(params.timeout_ms.unwrap_or(0) + CLIENT_MARGIN_MS)
        });
        self.call("agent.wait", Value::Object(wire), Some(client_timeout))
    }

    fn pane_close(&self, pane_id: &str) -> Result<Value, TransportError> {
        self.call("pane.close", json!({ "pane_id": pane_id }), None)
    }

    fn worktree_supported(&self) -> bool {
        true
    }

    fn worktree_create(
        &self,
        params: &WorktreeCreateParams,
    ) -> Result<WorktreeCreatedResult, TransportError> {
        let mut wire = Map::new();
        if let Some(cwd) = &params.cwd {
            wire.insert("cwd".into(), json!(cwd));
        }
        if let Some(label) = &params.label {
            wire.insert("label".into(), json!(label));
        }
        if let Some(focus) = params.focus {
            wire.insert("focus".into(), json!(focus));
        }
        if let Some(branch) = &params.branch {
            wire.insert("branch".into(), json!(branch));
        }
        if let Some(base) = &params.base {
            wire.insert("base".into(), json!(base));
        }
        if let Some(path) = &params.path {
            wire.insert("path".into(), json!(path));
        }
        let result = self.call("worktree.create", Value::Object(wire), None)?;
        let r = as_record(&result);
        Ok(WorktreeCreatedResult {
            workspace: r.get("workspace").cloned().unwrap_or(Value::Null),
            tab: r.get("tab").cloned().unwrap_or(Value::Null),
            root_pane: as_record(r.get("root_pane").unwrap_or(&Value::Null)),
            worktree: as_record(r.get("worktree").unwrap_or(&Value::Null)),
        })
    }
}

// --- Provider / strategy decision --------------------------------------------

/// Resolve the agent `kind` for `agent.start`. `provider_hint` /
/// `--provider` use the `harness.provider` route-id convention: the
/// first `.`-segment is the harness kind (e.g. `claude.openrouter` →
/// `claude`). Anything else is used verbatim. This is the ONLY thing the
/// plugin derives from the hint — route resolution stays with the Agent
/// Router boundary (ADR-0017).
pub fn resolve_provider_kind(
    record: &HandoffRecord,
    provider_override: Option<&str>,
) -> Option<String> {
    let hint = provider_override
        .map(String::from)
        .or_else(|| record.target.as_ref().and_then(|t| t.provider_hint.clone()));
    if let Some(hint) = hint {
        if !hint.is_empty() {
            let stem = hint.split('.').next().unwrap_or("");
            return if stem.is_empty() {
                None
            } else {
                Some(stem.to_string())
            };
        }
    }
    record.transfer.provider_kind.clone()
}

#[derive(Debug, Clone, Serialize)]
pub struct StrategyDecision {
    pub requested: HandoffStrategy,
    pub used: ExecutionStrategyUsed,
    pub provider_kind: String,
    pub reason: String,
    pub resume_args: Option<Vec<String>>,
}

/// Decide `native_resume` vs `portable_context`. `native_resume` requires
/// BOTH a provider whose resume capability is `supported` AND a recorded
/// `agent_session.value` to resume; anything else falls back to
/// `portable_context` with the reason recorded — resume is preferred but
/// never faked (provider-switching-and-context.md semantics).
pub fn decide_strategy(
    record: &HandoffRecord,
    provider_override: Option<&str>,
) -> Result<StrategyDecision, HandoffExecError> {
    if record.strategy == HandoffStrategy::CheckpointRef
        || record.strategy == HandoffStrategy::Manual
    {
        let s = record.strategy.as_str();
        return Err(HandoffExecError::new(
            format!(
                "strategy \"{s}\" is recorded intent only and is not executable in this version; recreate with --strategy portable_context or native_resume"
            ),
            "unsupported_strategy",
        )
        .with_extra(json!({ "strategy": s })));
    }
    let provider = resolve_provider_kind(record, provider_override).ok_or_else(|| {
        HandoffExecError::new(
            "no provider kind resolvable for agent.start; pass --provider or set target.provider_hint / a provider_kind on the source pane",
            "provider_unknown",
        )
    })?;
    if record.strategy == HandoffStrategy::NativeResume {
        let info = resume_info(Some(&provider));
        let session_id = record
            .transfer
            .agent_session
            .as_ref()
            .and_then(|s| s.value.clone());
        let has_session_id = session_id.as_ref().map(|s| !s.is_empty()).unwrap_or(false);
        if info.native_resume == NativeResumeStatus::Supported
            && info.resume_args_template.is_some()
            && has_session_id
        {
            let sid = session_id.clone().unwrap_or_default();
            let template: Vec<&str> = info.resume_args_template.as_deref().unwrap_or(&[]).to_vec();
            let args = build_resume_args(&template, &sid);
            return Ok(StrategyDecision {
                requested: record.strategy,
                used: ExecutionStrategyUsed::NativeResume,
                provider_kind: provider.clone(),
                reason: format!(
                    "provider \"{provider}\" supports native resume; resuming agent_session {sid} with args [{}]",
                    args.join(" ")
                ),
                resume_args: Some(args),
            });
        }
        let why = if info.native_resume != NativeResumeStatus::Supported {
            format!(
                "provider \"{provider}\" native_resume is {}",
                info.native_resume.as_str()
            )
        } else if has_session_id {
            "resume argv template missing".to_string()
        } else {
            "no agent_session.value recorded on the source identity".to_string()
        };
        return Ok(StrategyDecision {
            requested: record.strategy,
            used: ExecutionStrategyUsed::PortableContext,
            provider_kind: provider,
            reason: format!(
                "native_resume requested but {why}; falling back to portable_context (fresh session + bounded payload)"
            ),
            resume_args: None,
        });
    }
    Ok(StrategyDecision {
        requested: record.strategy,
        used: ExecutionStrategyUsed::PortableContext,
        provider_kind: provider,
        reason:
            "portable_context: fresh target session + bounded payload injected as the first prompt"
                .to_string(),
        resume_args: None,
    })
}

// --- Prompt construction -------------------------------------------------------

/// Hard safety bound on the injected prompt. The payload budgets
/// (excerpt ≤ 8192, refs ≤ 32, requirements ≤ 32×500) keep real prompts
/// near ~28k chars; exceeding this means the budgets were bypassed and
/// injection is refused rather than silently truncated.
pub const MAX_PROMPT_CHARS: usize = 65_536;

fn describe_ref(r: &PayloadRef) -> String {
    match r {
        PayloadRef::ConversationSession {
            plugin,
            session_key,
            event_refs,
        } => {
            let events = event_refs
                .as_ref()
                .filter(|e| !e.is_empty())
                .map(|e| format!(" (events: {})", e.join(", ")))
                .unwrap_or_default();
            format!("- conversation_session {plugin}: {session_key}{events}")
        }
        PayloadRef::Checkpoint { plugin, id } => format!("- checkpoint {plugin}: {id}"),
        PayloadRef::HandoffRecord { plugin, id } => format!("- handoff_record {plugin}: {id}"),
        PayloadRef::LogicalSession { plugin, id } => {
            format!("- logical_session {plugin}: {id}")
        }
        PayloadRef::External {
            target,
            value,
            label,
        } => {
            let label = label
                .as_ref()
                .map(|l| format!(" ({l})"))
                .unwrap_or_default();
            format!("- external {}: {value}{label}", target.as_str())
        }
    }
}

/// Build the first-prompt text carrying the bounded payload. References
/// are listed for the receiving agent to resolve on demand through the
/// owning plugins' public CLIs — the payload itself stays references +
/// excerpt, never a transcript copy.
pub fn build_handoff_prompt(
    record: &HandoffRecord,
    decision: &StrategyDecision,
    context: Option<&PromptContext>,
) -> Result<String, HandoffExecError> {
    let t = &record.transfer;
    let mut lines: Vec<String> = vec![
        format!("[herdr handoff {}]", record.id),
        "This session continues work transferred from another herdr agent session.".to_string(),
        format!(
            "Source: provider_kind={} pane={} workspace={} tab={} cwd={} host={} herdr_session={}.",
            t.provider_kind.as_deref().unwrap_or("unknown"),
            t.pane_id,
            t.workspace_id.as_deref().unwrap_or("?"),
            t.tab_id.as_deref().unwrap_or("?"),
            t.cwd.as_deref().unwrap_or("?"),
            t.host,
            t.herdr_session.as_deref().unwrap_or("default"),
        ),
    ];
    if decision.used == ExecutionStrategyUsed::NativeResume {
        lines.push(
            "Strategy native_resume: the provider session was resumed natively; the delta context for this transfer follows.".to_string(),
        );
    } else {
        lines.push(
            "Strategy portable_context: this is a fresh session; the bounded payload below is the initial context.".to_string(),
        );
    }
    if let Some(value) = t.agent_session.as_ref().and_then(|s| s.value.as_ref()) {
        if !value.is_empty() {
            lines.push(format!("Source agent_session: {value}"));
        }
    }
    lines.push(String::new());
    lines.push(
        "References (resolve via the owning plugin's public CLI for full detail):".to_string(),
    );
    if record.payload.refs.is_empty() {
        lines.push("- (none)".to_string());
    } else {
        for r in &record.payload.refs {
            lines.push(describe_ref(r));
        }
    }
    if let Some(reqs) = &record.payload.requirements {
        if !reqs.is_empty() {
            lines.push(String::new());
            lines.push("Requirements:".to_string());
            for req in reqs {
                lines.push(format!("- {req}"));
            }
        }
    }
    if let Some(excerpt) = &record.payload.excerpt {
        lines.push(String::new());
        lines.push(format!(
            "Excerpt (source: {}{}):",
            excerpt.source.as_str(),
            if excerpt.truncated { ", truncated" } else { "" }
        ));
        lines.push(excerpt.text.clone());
    }
    if let Some(ctx) = context {
        if let Some(remote) = &ctx.remote {
            lines.push(String::new());
            lines.push(format!(
                "Cross-machine transfer: target host is remote machine \"{}\" ({}, herdr session {}).",
                remote.label, remote.target, remote.session
            ));
            lines.push(
                "Payload refs of kind conversation_session/checkpoint resolve against rebuildup.* plugin state on the SOURCE host; on this host they are external_ref — do not assume the owning plugins or their state exist here.".to_string(),
            );
            if let Some(bundle_path) = &ctx.bundle_path {
                lines.push(format!(
                    "Portable bundle written at {bundle_path} (contract herdr-plugins.handoff/bundle/v1)."
                ));
            }
        }
    }
    let text = format!("{}\n", lines.join("\n"));
    // JS `text.length` is UTF-16 code units.
    let len = utf16_len(&text);
    if len > MAX_PROMPT_CHARS {
        return Err(HandoffExecError::new(
            format!(
                "handoff prompt exceeds {MAX_PROMPT_CHARS} chars ({len}); payload budgets exceeded"
            ),
            "payload_too_large",
        ));
    }
    Ok(text)
}

#[derive(Debug, Clone, Default)]
pub struct PromptContext {
    pub remote: Option<RemotePromptInfo>,
    pub bundle_path: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RemotePromptInfo {
    pub label: String,
    pub target: String,
    pub session: String,
}

// --- Target plan ---------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetPlan {
    ExistingPane { pane: PaneInfo },
    Tab { workspace_id: String },
    Workspace,
    Worktree,
}

#[derive(Debug, Clone, Default)]
pub struct ExecuteFlags {
    pub target_pane: Option<String>,
    pub target_workspace: Option<String>,
    pub new_workspace: Option<bool>,
    /// Create the target surface as a herdr-managed git worktree (#106).
    pub worktree: Option<bool>,
    pub worktree_branch: Option<String>,
    pub worktree_base: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub cleanup_on_failure: Option<bool>,
    pub wait_ms: Option<u64>,
    pub dry_run: Option<bool>,
    /// Saved-machine selector for cross-machine execution (#105).
    pub remote: Option<String>,
}

fn pane_busy(snapshot: &SessionSnapshot, pane_id: &str) -> bool {
    snapshot
        .agents
        .get(pane_id)
        .and_then(|a| a.agent.as_ref())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
}

fn require_usable_pane(
    snapshot: &SessionSnapshot,
    pane_id: &str,
) -> Result<PaneInfo, HandoffExecError> {
    let pane = snapshot
        .panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .cloned()
        .ok_or_else(|| {
            HandoffExecError::new(
                format!("target pane not found in session snapshot: {pane_id}"),
                "target_not_found",
            )
        })?;
    if pane_busy(snapshot, pane_id) {
        return Err(HandoffExecError::new(
            format!("target pane {pane_id} already runs an agent; refusing to start another"),
            "target_busy",
        )
        .with_extra(json!({ "pane_id": pane_id })));
    }
    Ok(pane)
}

/// Resolve WHERE the handoff lands. Precedence: explicit flags >
/// `record.target` hints > a dedicated new workspace (cwd inherited from
/// the source). All checks are read-only — nothing is created here.
pub fn resolve_target_plan(
    record: &HandoffRecord,
    snapshot: &SessionSnapshot,
    flags: &ExecuteFlags,
) -> Result<TargetPlan, HandoffExecError> {
    let explicit = [
        flags.target_pane.is_some(),
        flags.target_workspace.is_some(),
        flags.new_workspace == Some(true),
        flags.worktree == Some(true),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    if explicit > 1 {
        return Err(HandoffExecError::new(
            "choose at most one of --target-pane, --target-workspace, --new-workspace, --worktree",
            "usage",
        ));
    }
    if (flags.worktree_branch.is_some() || flags.worktree_base.is_some())
        && flags.worktree != Some(true)
    {
        return Err(HandoffExecError::new(
            "--worktree-branch/--worktree-base require --worktree",
            "usage",
        ));
    }

    // Explicit flags fully override the recorded target hints.
    let pane_id = flags.target_pane.clone().or_else(|| {
        if explicit == 0 {
            record.target.as_ref().and_then(|t| t.pane_id.clone())
        } else {
            None
        }
    });
    if let Some(pane_id) = pane_id {
        return Ok(TargetPlan::ExistingPane {
            pane: require_usable_pane(snapshot, &pane_id)?,
        });
    }
    let workspace_id = flags.target_workspace.clone().or_else(|| {
        if explicit == 0 {
            record.target.as_ref().and_then(|t| t.workspace_id.clone())
        } else {
            None
        }
    });
    if let Some(workspace_id) = workspace_id {
        return Ok(TargetPlan::Tab { workspace_id });
    }
    if flags.worktree == Some(true) {
        // Independent git worktree via herdr `worktree.create` — herdr owns
        // the checkout; merge-back to the source worktree stays a git/forge
        // concern (ADR-0021).
        return Ok(TargetPlan::Worktree);
    }
    // Default (and --new-workspace): a dedicated workspace inheriting the
    // source cwd. A bare provider_hint/note target also lands here.
    Ok(TargetPlan::Workspace)
}

// --- Observation / done verdict -------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetCheckState {
    Ok,
    PaneMissing,
    Unchecked,
}

#[derive(Debug, Clone, Serialize)]
pub struct TargetCheck {
    pub state: TargetCheckState,
    pub reason: Option<String>,
    pub agent_status: Option<String>,
    pub pane_present: Option<bool>,
    pub agent_session: Option<crate::model::AgentSessionRef>,
    pub state_change_seq: Option<f64>,
}

/// Locate the execution target inside a session snapshot. Same
/// session_key gating as `checkTransfer`: a foreign snapshot proves
/// nothing about this record's panes.
pub fn check_target(
    record: &HandoffRecord,
    snapshot: Option<&SessionSnapshot>,
    current_session_key: Option<&str>,
) -> TargetCheck {
    let empty = |state, reason: Option<&str>| TargetCheck {
        state,
        reason: reason.map(String::from),
        agent_status: None,
        pane_present: None,
        agent_session: None,
        state_change_seq: None,
    };
    let Some(target) = record.execution.as_ref().and_then(|e| e.target.as_ref()) else {
        return empty(TargetCheckState::Unchecked, Some("not_executed"));
    };
    let Some(snapshot) = snapshot else {
        return empty(TargetCheckState::Unchecked, Some("snapshot_unavailable"));
    };
    if let Some(key) = current_session_key {
        if record.transfer.session_key != key {
            return empty(TargetCheckState::Unchecked, Some("other_session"));
        }
    }
    let Some(pane) = snapshot.pane(&target.pane_id) else {
        return TargetCheck {
            state: TargetCheckState::PaneMissing,
            reason: Some("target_pane_missing".to_string()),
            agent_status: None,
            pane_present: Some(false),
            agent_session: None,
            state_change_seq: None,
        };
    };
    let _ = pane;
    let agent = snapshot.agent(&target.pane_id);
    TargetCheck {
        state: TargetCheckState::Ok,
        reason: None,
        agent_status: agent.and_then(|a| a.agent_status.clone()),
        pane_present: Some(true),
        agent_session: agent_session_ref(agent),
        state_change_seq: agent.and_then(|a| a.state_change_seq),
    }
}

/// `done` verdict: raw `agent_status === "done"`, or `idle` with
/// `state_change_seq` strictly beyond the pre-prompt baseline (evidence
/// the agent actually ran a turn after delivery). `blocked`, `working`,
/// missing panes, and unchanged seq all stay `delivered` — the observed
/// status is reported, never reinterpreted as success.
pub fn is_done_observation(
    agent_status: Option<&str>,
    live_seq: Option<f64>,
    baseline_seq: Option<f64>,
) -> bool {
    if agent_status == Some("done") {
        return true;
    }
    if agent_status == Some("idle")
        && baseline_seq.is_some()
        && live_seq.is_some()
        && live_seq.unwrap() > baseline_seq.unwrap()
    {
        return true;
    }
    false
}

// --- Execute --------------------------------------------------------------------

pub struct ExecuteDeps<'a> {
    /// LOCAL transport: source-identity snapshot + same-host execution.
    pub transport: &'a dyn HandoffTransport,
    /// `sessionKeyFor(options)` — gates staleness to the record's session.
    pub session_key: Option<String>,
    /// Test seam: `now` override (ms since epoch).
    pub now_ms: Option<i64>,
    /// Cross-machine execution (#105): a probed remote machine plus its
    /// transport. When present, target planning/creation/prompt/
    /// observation run against the REMOTE session snapshot+transport
    /// while the source staleness gate still reads the LOCAL snapshot.
    pub remote: Option<RemoteDeps<'a>>,
}

pub struct RemoteDeps<'a> {
    pub probe: &'a RemoteProbe,
    pub transport: &'a dyn HandoffTransport,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecuteOutcome {
    Delivered,
    Done,
    DryRun,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecuteResult {
    pub record: HandoffRecord,
    pub outcome: ExecuteOutcome,
    /// Present for dry_run: the resolved plan + prompt, nothing mutated.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<TargetPlan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decision: Option<StrategyDecision>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    /// Present for remote execution: probed machine identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteExecutionInfo>,
    /// Present for outcome "failed": the persisted execution error.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ExecutionError>,
}

fn now_iso(deps_now_ms: Option<i64>) -> String {
    deps_now_ms
        .map(crate::model::iso_now_ms)
        .unwrap_or_else(now_iso_chrono)
}

/// Execute a handoff record end-to-end. Throws `HandoffExecError` for
/// pre-mutation refusals (record untouched); returns `outcome:"failed"`
/// with the persisted `failed` record for post-`ready` failures.
pub fn execute_handoff(
    id: &str,
    flags: &ExecuteFlags,
    deps: &ExecuteDeps,
) -> Result<ExecuteResult, HandoffExecError> {
    let transport = deps.transport;
    let now_ms = deps.now_ms;

    let state = load_state().map_err(|e| match e {
        StateError::Handoff(h) => h,
        StateError::Other(m) => HandoffExecError::new(m, "state_error"),
    })?;
    let Some(record) = state.handoffs.get(id).cloned() else {
        return Err(HandoffExecError::new(
            format!("handoff not found: {id}"),
            "handoff_not_found",
        ));
    };
    if record.status != HandoffStatus::Pending && record.status != HandoffStatus::Ready {
        return Err(HandoffExecError::new(
            format!(
                "handoff {id} has status \"{}\"; only pending/ready records can execute",
                record.status.as_str()
            ),
            "invalid_state",
        )
        .with_extra(json!({ "status": record.status.as_str() })));
    }

    // Live snapshot is mandatory: the staleness gate and target planning
    // both read it. Unreachable → honest error, record untouched.
    let snapshot = transport.snapshot().map_err(|e| {
        HandoffExecError::new(
            format!("herdr session unreachable: {}", e.message),
            "session_unreachable",
        )
    })?;
    let transfer_check = check_transfer(&record, Some(&snapshot), deps.session_key.as_deref());
    if transfer_check != crate::model::TransferCheck::Ok {
        let (state_str, reason_str) = match &transfer_check {
            crate::model::TransferCheck::Stale { reason } => ("stale", reason.as_str()),
            crate::model::TransferCheck::Unchecked { reason } => ("unchecked", reason.as_str()),
            crate::model::TransferCheck::Ok => unreachable!(),
        };
        return Err(HandoffExecError::new(
            format!(
                "refusing to apply handoff {id}: source identity check is {state_str} ({reason_str})"
            ),
            "stale_source",
        )
        .with_extra(json!({
            "transfer_check": { "state": state_str, "reason": reason_str },
        })));
    }

    let remote = deps.remote.as_ref();
    let remote_info = remote.map(|r| remote_info_of(r.probe));

    let decision = decide_strategy(&record, flags.provider.as_deref())?;
    // The prompt may reference the bundle path before the file exists;
    // the path is deterministic, and the bundle is written before `ready`.
    let prompt_context = remote
        .zip(remote_info.as_ref())
        .map(|(_r, info)| PromptContext {
            remote: Some(RemotePromptInfo {
                label: info.label.clone(),
                target: info.target.clone(),
                session: info.session.clone(),
            }),
            bundle_path: Some(bundle_file_path(id).to_string_lossy().to_string()),
        });
    let prompt_text = build_handoff_prompt(&record, &decision, prompt_context.as_ref())?;
    // Target planning reads the REMOTE snapshot for cross-machine runs —
    // pane/workspace ids live in the remote session, not the local one.
    let plan_snapshot = remote.map(|r| &r.probe.snapshot).unwrap_or(&snapshot);
    let plan = resolve_target_plan(&record, plan_snapshot, flags)?;

    if flags.dry_run == Some(true) {
        return Ok(ExecuteResult {
            record,
            outcome: ExecuteOutcome::DryRun,
            plan: Some(plan),
            decision: Some(decision),
            prompt_text: Some(prompt_text),
            remote: remote_info,
            error: None,
        });
    }

    // Portable bundle (#105): written BEFORE the ready transition so a
    // bundle-write failure leaves the record pending — never a delivered
    // remote handoff without its portable payload on disk.
    let mut bundle_info: Option<ExecutionBundle> = None;
    if let (Some(_r), Some(info)) = (remote, remote_info.as_ref()) {
        let bundle = build_portable_bundle(&record, info, now_ms);
        write_bundle(&bundle, id).map_err(|e| {
            HandoffExecError::new(format!("portable bundle write failed: {e}"), "bundle_write")
        })?;
        let plugin_state_refs = bundle
            .payload
            .refs
            .iter()
            .filter(|r| r.portability == "plugin_state")
            .count();
        let total = bundle.payload.refs.len();
        bundle_info = Some(ExecutionBundle {
            contract: crate::remote::BUNDLE_CONTRACT.to_string(),
            path: bundle_file_path(id).to_string_lossy().to_string(),
            refs: total,
            plugin_state_refs,
            external_refs: total - plugin_state_refs,
        });
    }

    // Execution surface transport: remote CLI bridge for cross-machine,
    // the injected local transport otherwise.
    let exec_transport: &dyn HandoffTransport = remote.map(|r| r.transport).unwrap_or(transport);

    // Worktree targets need a transport that speaks `worktree.create`;
    // refuse BEFORE the ready transition rather than failing post-mutation.
    if matches!(plan, TargetPlan::Worktree) && !exec_transport.worktree_supported() {
        return Err(HandoffExecError::new(
            "transport does not support worktree.create (older herdr or fake transport)",
            "worktree_unsupported",
        ));
    }

    // --- pending|ready → ready -------------------------------------------------
    let mut execution = HandoffExecution {
        decided_at: now_iso(now_ms),
        strategy_used: decision.used,
        provider_kind: Some(decision.provider_kind.clone()),
        decision: decision.reason.clone(),
        resume_args: decision.resume_args.clone(),
        target: record.execution.as_ref().and_then(|e| e.target.clone()),
        agent: record.execution.as_ref().and_then(|e| e.agent.clone()),
        prompt: record.execution.as_ref().and_then(|e| e.prompt.clone()),
        error: None,
        cleaned_up: record
            .execution
            .as_ref()
            .map(|e| e.cleaned_up)
            .unwrap_or(false),
        observed: record.execution.as_ref().and_then(|e| e.observed.clone()),
        remote: remote_info.clone(),
        bundle: bundle_info,
        worktree: record.execution.as_ref().and_then(|e| e.worktree.clone()),
        delivery: record.execution.as_ref().and_then(|e| e.delivery.clone()),
    };
    let id_owned = id.to_string();
    update_state(|s| {
        let Some(r) = s.handoffs.get_mut(&id_owned) else {
            return Err(err_exec(
                format!("handoff not found: {id_owned}"),
                "handoff_not_found",
            ));
        };
        if !can_transition_status(r.status, HandoffStatus::Ready)
            && r.status != HandoffStatus::Ready
        {
            return Err(err_exec(
                format!(
                    "handoff {id_owned} cannot transition {} → ready",
                    r.status.as_str()
                ),
                "invalid_state",
            ));
        }
        r.status = HandoffStatus::Ready;
        r.execution = Some(execution.clone());
        r.updated_at = now_iso(now_ms);
        Ok(())
    })
    .map_err(|e| match e {
        StateError::Handoff(h) => h,
        StateError::Other(m) => HandoffExecError::new(m, "state_error"),
    })?;

    // --- surface creation --------------------------------------------------------
    macro_rules! fail {
        ($step:expr, $err:expr) => {{
            return fail_step(
                $step,
                $err,
                &execution,
                flags,
                exec_transport,
                &id_owned,
                now_ms,
            );
        }};
    }

    if execution.target.is_none() {
        let surface_result: Result<ExecutionTarget, TransportError> = (|| match &plan {
            TargetPlan::ExistingPane { pane } => Ok(ExecutionTarget {
                pane_id: pane.pane_id.clone(),
                workspace_id: pane.workspace_id.clone(),
                tab_id: pane.tab_id.clone(),
                created: false,
            }),
            TargetPlan::Tab { workspace_id } => {
                let created = exec_transport.tab_create(&TabCreateParams {
                    workspace_id: Some(workspace_id.clone()),
                    surface: SurfaceCreateParams {
                        cwd: record.transfer.cwd.clone(),
                        label: Some(format!("handoff {id}")),
                        focus: Some(false),
                    },
                })?;
                let r = as_record(&created);
                let tab = as_record(r.get("tab").unwrap_or(&Value::Null));
                let root_pane = as_record(r.get("root_pane").unwrap_or(&Value::Null));
                Ok(ExecutionTarget {
                    pane_id: root_pane
                        .get("pane_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    workspace_id: tab
                        .get("workspace_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .or_else(|| Some(workspace_id.clone())),
                    tab_id: tab.get("tab_id").and_then(|v| v.as_str()).map(String::from),
                    created: true,
                })
            }
            TargetPlan::Worktree => {
                if !exec_transport.worktree_supported() {
                    return Err(TransportError {
                        message: "worktree.create unsupported".to_string(),
                        timed_out: false,
                    });
                }
                let created = exec_transport.worktree_create(&WorktreeCreateParams {
                    cwd: record.transfer.cwd.clone(),
                    label: Some(format!("handoff {id}")),
                    focus: Some(false),
                    branch: flags.worktree_branch.clone(),
                    base: flags.worktree_base.clone(),
                    path: None,
                })?;
                let wt = as_record(&created.worktree);
                let wt_path = wt.get("path").and_then(|v| v.as_str()).map(String::from);
                let Some(wt_path) = wt_path else {
                    return Err(TransportError {
                        message: "worktree.create result missing worktree.path".to_string(),
                        timed_out: false,
                    });
                };
                let workspace = as_record(&created.workspace);
                let tab = as_record(&created.tab);
                let root_pane = as_record(&created.root_pane);
                execution.worktree = Some(ExecutionWorktree {
                    path: wt_path,
                    branch: wt.get("branch").and_then(|v| v.as_str()).map(String::from),
                    is_linked_worktree: wt.get("is_linked_worktree").and_then(|v| v.as_bool())
                        == Some(true),
                    workspace_id: wt
                        .get("open_workspace_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .or_else(|| {
                            workspace
                                .get("workspace_id")
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        }),
                });
                Ok(ExecutionTarget {
                    pane_id: root_pane
                        .get("pane_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    workspace_id: workspace
                        .get("workspace_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .or_else(|| {
                            root_pane
                                .get("workspace_id")
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        }),
                    tab_id: tab
                        .get("tab_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .or_else(|| {
                            root_pane
                                .get("tab_id")
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        }),
                    created: true,
                })
            }
            TargetPlan::Workspace => {
                let created = exec_transport.workspace_create(&SurfaceCreateParams {
                    cwd: record.transfer.cwd.clone(),
                    label: Some(format!("handoff {id}")),
                    focus: Some(false),
                })?;
                let r = as_record(&created);
                let workspace = as_record(r.get("workspace").unwrap_or(&Value::Null));
                let tab = as_record(r.get("tab").unwrap_or(&Value::Null));
                let root_pane = as_record(r.get("root_pane").unwrap_or(&Value::Null));
                Ok(ExecutionTarget {
                    pane_id: root_pane
                        .get("pane_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    workspace_id: workspace
                        .get("workspace_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .or_else(|| {
                            root_pane
                                .get("workspace_id")
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        }),
                    tab_id: tab
                        .get("tab_id")
                        .and_then(|v| v.as_str())
                        .map(String::from)
                        .or_else(|| {
                            root_pane
                                .get("tab_id")
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        }),
                    created: true,
                })
            }
        })();

        let surface = match surface_result {
            Ok(s) => s,
            Err(e) => {
                // worktree.create result-missing / unsupported errors in TS
                // carry HandoffExecError kinds; transport errors go to
                // step "surface" with their message.
                if e.message == "worktree.create unsupported" {
                    return Err(HandoffExecError::new(e.message, "worktree_unsupported"));
                }
                if e.message == "worktree.create result missing worktree.path" {
                    return Err(HandoffExecError::new(e.message, "worktree_failed"));
                }
                fail!("surface", e);
            }
        };
        execution.target = Some(surface.clone());
        let id2 = id_owned.clone();
        let surface_for_state = surface.clone();
        let worktree_for_state = execution.worktree.clone();
        let _ = update_state(|s| {
            if let Some(r) = s.handoffs.get_mut(&id2) {
                if let Some(exec) = r.execution.as_mut() {
                    exec.target = Some(surface_for_state.clone());
                    if let Some(wt) = &worktree_for_state {
                        exec.worktree = Some(wt.clone());
                    }
                }
            }
            Ok::<(), StateError>(())
        });
    }
    let Some(surface) = execution.target.clone() else {
        return Err(HandoffExecError::new(
            "target surface unresolved",
            "internal",
        ));
    };

    // --- agent.start ------------------------------------------------------------
    let mut start_args: Vec<String> = decision.resume_args.clone().unwrap_or_default();
    if let Some(model) = &flags.model {
        let model_flag = resume_info(Some(&decision.provider_kind))
            .model_flag
            .unwrap_or("--model")
            .to_string();
        start_args.push(model_flag);
        start_args.push(model.clone());
    }
    // herdr agent names must match [a-z][a-z0-9_-]{0,31} — the id is
    // already `ho-<base36>-<hex>` so `handoff-<id>` stays ≤ 32 chars.
    let agent_name = format!("handoff-{id}");
    let start_params = AgentStartParams {
        name: agent_name.clone(),
        kind: decision.provider_kind.clone(),
        pane_id: surface.pane_id.clone(),
        args: if start_args.is_empty() {
            None
        } else {
            Some(start_args)
        },
        timeout_ms: Some(AGENT_START_TIMEOUT_MS),
    };
    if let Err(e) = exec_transport.agent_start(&start_params) {
        fail!("agent_start", e);
    }

    // Post-start identity capture: generation signals BEFORE the prompt so
    // the done-verdict baseline is meaningful.
    let agent_info: ExecutionAgent = match exec_transport.agent_get(&surface.pane_id) {
        Ok(agent) => {
            let agent_value = as_record(&agent);
            let agent_info_typed: Option<AgentInfo> =
                serde_json::from_value(agent_value.clone()).ok();
            let session_ref = agent_info_typed
                .as_ref()
                .and_then(|a| agent_session_ref(Some(a)));
            ExecutionAgent {
                name: agent_name.clone(),
                kind: decision.provider_kind.clone(),
                pane_id: surface.pane_id.clone(),
                agent_session: session_ref,
                state_change_seq: agent_value.get("state_change_seq").and_then(|v| v.as_f64()),
                agent_status: agent_value
                    .get("agent_status")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            }
        }
        Err(e) => fail!("agent_start", e),
    };
    execution.agent = Some(agent_info.clone());

    // --- payload injection --------------------------------------------------------
    // `agent.start` returns on interactive readiness, but herdr's prompt
    // registry can lag a beat — `agent w9:p1 is not an active named
    // agent` immediately after a successful start is a transient
    // server-side race (observed live on herdr 0.9.5). Retry briefly;
    // every other error fails honestly at step "prompt".
    const PROMPT_REGISTRY_RETRIES: u32 = 10;
    const PROMPT_REGISTRY_DELAY_MS: u64 = 500;
    let mut prompt_err: Option<TransportError> = None;
    for attempt in 0..=PROMPT_REGISTRY_RETRIES {
        match exec_transport.agent_prompt(&surface.pane_id, &prompt_text, None, None) {
            Ok(_) => {
                prompt_err = None;
                break;
            }
            Err(e) => {
                let msg = e.message.to_lowercase();
                let transient = (msg.contains("not an active named agent")
                    || msg.contains("agent_not_ready"))
                    && attempt < PROMPT_REGISTRY_RETRIES;
                if !transient {
                    prompt_err = Some(e);
                    break;
                }
                prompt_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(PROMPT_REGISTRY_DELAY_MS));
            }
        }
    }
    if let Some(e) = prompt_err {
        fail!("prompt", e);
    }
    execution.prompt = Some(crate::model::ExecutionPrompt {
        delivered_at: now_iso(now_ms),
        chars: utf16_len(&prompt_text) as f64,
        waited: flags.wait_ms.is_some(),
    });

    // ready → delivered; sibling live records for the same source
    // identity are superseded in the same atomic write.
    let id3 = id_owned.clone();
    let surface3 = surface.clone();
    let agent3 = agent_info.clone();
    let prompt3 = execution.prompt.clone();
    let _ = update_state(|s| {
        let Some(r) = s.handoffs.get_mut(&id3) else {
            return Ok(());
        };
        if can_transition_status(r.status, HandoffStatus::Delivered) {
            r.status = HandoffStatus::Delivered;
        }
        if let Some(exec) = r.execution.as_mut() {
            exec.target = Some(surface3.clone());
            exec.agent = Some(agent3.clone());
            exec.prompt = prompt3.clone();
            exec.error = None;
        }
        r.updated_at = now_iso(now_ms);
        // Sibling supersede: same transfer identity, still live.
        let (sess_key, pane_id) = (r.transfer.session_key.clone(), r.transfer.pane_id.clone());
        for other in s.handoffs.values_mut() {
            if other.id == id3 {
                continue;
            }
            if (other.status == HandoffStatus::Pending || other.status == HandoffStatus::Ready)
                && other.transfer.session_key == sess_key
                && other.transfer.pane_id == pane_id
            {
                other.status = HandoffStatus::Superseded;
                other.updated_at = now_iso(now_ms);
            }
        }
        Ok::<(), StateError>(())
    });

    // --- optional bounded observation ----------------------------------------------
    let target_pane_id = execution.target.as_ref().map(|t| t.pane_id.clone());
    if let (Some(wait_ms), Some(pane_id)) = (flags.wait_ms, target_pane_id.clone()) {
        let _ = exec_transport.agent_wait(
            &pane_id,
            &AgentWaitParams {
                until: Some(vec![
                    "idle".to_string(),
                    "done".to_string(),
                    "blocked".to_string(),
                ]),
                timeout_ms: Some(wait_ms),
            },
            Some(wait_ms + CLIENT_MARGIN_MS),
        );
        // wait timeout → stays delivered; lazy `status` reconcile continues.
        // Post-delivery observation failure is NOT a delivery failure.
        let current = load_state()
            .ok()
            .and_then(|s| s.handoffs.get(&id_owned).cloned());
        if current
            .as_ref()
            .map(|c| c.status == HandoffStatus::Delivered)
            .unwrap_or(false)
        {
            let current = current.unwrap();
            let obs = observe_once(exec_transport, &current, now_ms);
            let id4 = id_owned.clone();
            let _ = update_state(|s| {
                let Some(r) = s.handoffs.get_mut(&id4) else {
                    return Ok(());
                };
                if let Some(exec) = r.execution.as_mut() {
                    exec.observed = Some(ExecutionObservation {
                        agent_status: obs.agent_status.clone(),
                        pane_present: obs.pane_present,
                        checked_at: obs.checked_at.clone(),
                    });
                }
                if r.status == HandoffStatus::Delivered
                    && obs.pane_present == Some(true)
                    && is_done_observation(
                        obs.agent_status.as_deref(),
                        obs.state_change_seq,
                        baseline_seq(r),
                    )
                {
                    r.status = HandoffStatus::Done;
                }
                r.updated_at = now_iso(now_ms);
                Ok::<(), StateError>(())
            });
        }
    }

    let final_record = load_state()
        .ok()
        .and_then(|s| s.handoffs.get(&id_owned).cloned())
        .unwrap_or(record);
    let outcome = match final_record.status {
        HandoffStatus::Done => ExecuteOutcome::Done,
        HandoffStatus::Delivered => ExecuteOutcome::Delivered,
        _ => ExecuteOutcome::Failed,
    };
    Ok(ExecuteResult {
        record: final_record,
        outcome,
        plan: None,
        decision: None,
        prompt_text: None,
        remote: None,
        error: None,
    })
}

/// Post-`ready` failure: persist `failed` + structured error, optionally
/// close a plugin-created pane, return the failed ExecuteResult.
fn fail_step(
    step: &str,
    err: TransportError,
    execution: &HandoffExecution,
    flags: &ExecuteFlags,
    exec_transport: &dyn HandoffTransport,
    id: &str,
    now_ms: Option<i64>,
) -> Result<ExecuteResult, HandoffExecError> {
    let exec_error = ExecutionError {
        step: step.to_string(),
        message: err.message.clone(),
        at: now_iso(now_ms),
    };
    // Cleanup only ever closes a pane THIS plugin created.
    let mut cleaned_up = false;
    if flags.cleanup_on_failure == Some(true)
        && execution
            .target
            .as_ref()
            .map(|t| t.created)
            .unwrap_or(false)
    {
        if let Some(target) = &execution.target {
            if exec_transport.pane_close(&target.pane_id).is_ok() {
                cleaned_up = true;
            }
        }
    }
    let id_owned = id.to_string();
    let _ = update_state(|s| {
        let Some(r) = s.handoffs.get_mut(&id_owned) else {
            return Ok(());
        };
        if let Some(exec) = r.execution.as_mut() {
            exec.error = Some(exec_error.clone());
            exec.cleaned_up = cleaned_up;
        }
        if r.status == HandoffStatus::Pending || r.status == HandoffStatus::Ready {
            r.status = HandoffStatus::Failed;
        }
        r.updated_at = now_iso(now_ms);
        Ok::<(), StateError>(())
    });
    let Some(fresh) = load_state().ok().and_then(|s| s.handoffs.get(id).cloned()) else {
        return Err(HandoffExecError::new(
            format!("handoff state lost after failure at step {step}"),
            "state_error",
        ));
    };
    Ok(ExecuteResult {
        record: fresh,
        outcome: ExecuteOutcome::Failed,
        plan: None,
        decision: None,
        prompt_text: None,
        remote: None,
        error: Some(exec_error),
    })
}

// --- Lazy reconciliation (status command) -----------------------------------------

#[derive(Debug, Clone)]
struct ObservedSnapshot {
    agent_status: Option<String>,
    pane_present: Option<bool>,
    checked_at: String,
    state_change_seq: Option<f64>,
}

fn baseline_seq(record: &HandoffRecord) -> Option<f64> {
    record
        .execution
        .as_ref()
        .and_then(|e| e.agent.as_ref())
        .and_then(|a| a.state_change_seq)
}

fn observe_once(
    transport: &dyn HandoffTransport,
    record: &HandoffRecord,
    now_ms: Option<i64>,
) -> ObservedSnapshot {
    let pane_id = record
        .execution
        .as_ref()
        .and_then(|e| e.target.as_ref())
        .map(|t| t.pane_id.clone());
    let Some(pane_id) = pane_id else {
        return ObservedSnapshot {
            agent_status: None,
            pane_present: None,
            state_change_seq: None,
            checked_at: now_iso(now_ms),
        };
    };
    match transport.agent_get(&pane_id) {
        Ok(agent) => {
            let agent_value = as_record(&agent);
            ObservedSnapshot {
                agent_status: agent_value
                    .get("agent_status")
                    .and_then(|v| v.as_str())
                    .map(String::from),
                pane_present: Some(true),
                state_change_seq: agent_value.get("state_change_seq").and_then(|v| v.as_f64()),
                checked_at: now_iso(now_ms),
            }
        }
        Err(e) => {
            let msg = e.message.to_lowercase();
            let gone = [
                "not_found",
                "no_such",
                "gone",
                "exited",
                "missing",
                "closed",
            ]
            .iter()
            .any(|p| msg.contains(p));
            ObservedSnapshot {
                agent_status: None,
                pane_present: if gone { Some(false) } else { None },
                state_change_seq: None,
                checked_at: now_iso(now_ms),
            }
        }
    }
}

/// Lazy `delivered → done` reconciliation driven by `status`: evaluates
/// the target pane inside the caller-provided snapshot (same session_key
/// gate) and persists `execution.observed` plus the transition when the
/// done verdict holds. Returns the (possibly updated) record, or null
/// when the record is not a delivered handoff with a target.
pub fn reconcile_delivered(
    id: &str,
    snapshot: Option<&SessionSnapshot>,
    session_key: Option<&str>,
    now_ms: Option<i64>,
) -> Result<Option<HandoffRecord>, StateError> {
    update_state(|s| {
        let Some(r) = s.handoffs.get(id) else {
            return Ok(None);
        };
        if r.status != HandoffStatus::Delivered
            || r.execution
                .as_ref()
                .and_then(|e| e.target.as_ref())
                .is_none()
        {
            return Ok(None);
        }
        // Re-borrow mutably after the read-only check.
        let r = s.handoffs.get_mut(id).expect("record present");
        let check = check_target(r, snapshot, session_key);
        let observed = ExecutionObservation {
            agent_status: check.agent_status.clone(),
            pane_present: check.pane_present,
            checked_at: now_iso(now_ms),
        };
        if let Some(exec) = r.execution.as_mut() {
            exec.observed = Some(observed);
        }
        if check.state == TargetCheckState::Ok
            && is_done_observation(
                check.agent_status.as_deref(),
                check.state_change_seq,
                baseline_seq(r),
            )
        {
            r.status = HandoffStatus::Done;
        }
        r.updated_at = now_iso(now_ms);
        Ok(Some(r.clone()))
    })
}

/// Remote variant of `reconcile_delivered` (#105): the target pane lives
/// in the remote herdr session, so observation goes through the remote
/// transport's `agent.get` — there is no local snapshot to gate on. The
/// caller MUST have verified `record.execution.remote.machine_id`
/// matches the probed machine before calling; this function trusts the
/// injected transport. Same done verdict, same honest `observed` record.
pub fn reconcile_remote_delivered(
    id: &str,
    transport: &dyn HandoffTransport,
    now_ms: Option<i64>,
) -> Result<Option<HandoffRecord>, StateError> {
    let record = load_state()?.handoffs.get(id).cloned();
    let Some(record) = record else {
        return Ok(None);
    };
    if record.status != HandoffStatus::Delivered
        || record
            .execution
            .as_ref()
            .and_then(|e| e.target.as_ref())
            .is_none()
        || record
            .execution
            .as_ref()
            .and_then(|e| e.remote.as_ref())
            .is_none()
    {
        return Ok(None);
    }
    let obs = observe_once(transport, &record, now_ms);
    update_state(|s| {
        let Some(r) = s.handoffs.get_mut(id) else {
            return Ok(None);
        };
        if r.status != HandoffStatus::Delivered || r.execution.is_none() {
            return Ok(None);
        }
        if let Some(exec) = r.execution.as_mut() {
            exec.observed = Some(ExecutionObservation {
                agent_status: obs.agent_status.clone(),
                pane_present: obs.pane_present,
                checked_at: obs.checked_at.clone(),
            });
        }
        if obs.pane_present == Some(true)
            && is_done_observation(
                obs.agent_status.as_deref(),
                obs.state_change_seq,
                baseline_seq(r),
            )
        {
            r.status = HandoffStatus::Done;
        }
        r.updated_at = now_iso(now_ms);
        Ok(Some(r.clone()))
    })
}

// --- settle (external delivery, program #491/#494) -----------------------------
//
// `execute` owns plugin-driven delivery. `settle` is the settlement path for
// callers that deliver through their OWN managed worker (Agent Router argv
// hardening, credential policy, task fencing): the plugin still owns the
// strategy decision, prompt materialization, and record lifecycle — the
// caller only reports the outcome. The plugin never creates surfaces,
// starts agents, or sends prompts here.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleOutcome {
    Delivered,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettleResult {
    pub record: HandoffRecord,
    pub outcome: SettleOutcome,
    /// Recomputed prompt text (never trusted from the caller). The external
    /// executor obtains it via `execute --dry-run` BEFORE injecting; settle
    /// returns it again so the record and the delivered bytes stay honest.
    pub prompt_text: String,
}

/// Settle a handoff record on behalf of an external executor. Same
/// source-identity gate and plan recomputation as `execute`; persists the
/// `ready` execution bundle (when absent) and the reported outcome in ONE
/// atomic write. `delivered` marks `execution.delivery = "external"`.
pub fn settle_handoff(
    id: &str,
    outcome: SettleOutcome,
    note: Option<&str>,
    target_pane: Option<&str>,
    deps: &ExecuteDeps,
) -> Result<SettleResult, HandoffExecError> {
    let transport = deps.transport;
    let now_ms = deps.now_ms;

    let state = load_state().map_err(|e| match e {
        StateError::Handoff(h) => h,
        StateError::Other(m) => HandoffExecError::new(m, "state_error"),
    })?;
    let Some(record) = state.handoffs.get(id).cloned() else {
        return Err(HandoffExecError::new(
            format!("handoff not found: {id}"),
            "handoff_not_found",
        ));
    };
    if record.status != HandoffStatus::Pending && record.status != HandoffStatus::Ready {
        return Err(HandoffExecError::new(
            format!(
                "handoff {id} has status \"{}\"; only pending/ready records can settle",
                record.status.as_str()
            ),
            "invalid_state",
        )
        .with_extra(json!({ "status": record.status.as_str() })));
    }

    // Same live-snapshot + staleness gate as execute: settling a stale
    // source would record delivery against the wrong identity.
    let snapshot = transport.snapshot().map_err(|e| {
        HandoffExecError::new(
            format!("herdr session unreachable: {}", e.message),
            "session_unreachable",
        )
    })?;
    let transfer_check = check_transfer(&record, Some(&snapshot), deps.session_key.as_deref());
    if transfer_check != crate::model::TransferCheck::Ok {
        let (state_str, reason_str) = match &transfer_check {
            crate::model::TransferCheck::Stale { reason } => ("stale", reason.as_str()),
            crate::model::TransferCheck::Unchecked { reason } => ("unchecked", reason.as_str()),
            crate::model::TransferCheck::Ok => unreachable!(),
        };
        return Err(HandoffExecError::new(
            format!(
                "refusing to settle handoff {id}: source identity check is {state_str} ({reason_str})"
            ),
            "stale_source",
        )
        .with_extra(json!({
            "transfer_check": { "state": state_str, "reason": reason_str },
        })));
    }

    // Recompute — the plugin owns the decision and the prompt bytes; the
    // caller's claim is only the outcome.
    let decision = decide_strategy(&record, None)?;
    let prompt_text = build_handoff_prompt(&record, &decision, None)?;
    let prompt_chars = utf16_len(&prompt_text) as f64;

    let delivered = outcome == SettleOutcome::Delivered;
    let id_owned = id.to_string();
    let note_owned = note.map(str::to_string);
    let pane_owned = target_pane.map(str::to_string);
    let decided_at = now_iso(now_ms);
    let settled_at = now_iso(now_ms);
    let strategy_used = decision.used;
    let provider_kind = Some(decision.provider_kind.clone());
    let decision_reason = decision.reason.clone();
    let resume_args = decision.resume_args.clone();

    update_state(|s| {
        let Some(r) = s.handoffs.get_mut(&id_owned) else {
            return Err(err_exec(
                format!("handoff not found: {id_owned}"),
                "handoff_not_found",
            ));
        };
        // Build on any existing ready execution (idempotent re-settle of
        // fields the caller does not own); a pending record gets the full
        // ready bundle in the same write — the persisted result is
        // identical to execute's pending→ready→outcome sequence.
        let mut exec = r.execution.clone().unwrap_or_else(|| HandoffExecution {
            decided_at: decided_at.clone(),
            strategy_used,
            provider_kind: provider_kind.clone(),
            decision: decision_reason.clone(),
            resume_args: resume_args.clone(),
            target: None,
            agent: None,
            prompt: None,
            error: None,
            cleaned_up: false,
            observed: None,
            remote: None,
            bundle: None,
            worktree: None,
            delivery: None,
        });
        exec.delivery = Some("external".to_string());
        if delivered {
            exec.prompt = Some(crate::model::ExecutionPrompt {
                delivered_at: settled_at.clone(),
                chars: prompt_chars,
                waited: false,
            });
            if let Some(pane) = &pane_owned {
                exec.target = Some(ExecutionTarget {
                    pane_id: pane.clone(),
                    workspace_id: None,
                    tab_id: None,
                    created: false,
                });
            }
            exec.error = None;
            // pending→delivered collapses the ready transition into this
            // write (the ready bundle above IS the persisted ready state);
            // ready→delivered is the legal edge.
            if r.status == HandoffStatus::Pending
                || can_transition_status(r.status, HandoffStatus::Delivered)
            {
                r.status = HandoffStatus::Delivered;
            }
        } else {
            exec.error = Some(ExecutionError {
                step: "external".to_string(),
                message: note_owned
                    .clone()
                    .unwrap_or_else(|| "external delivery failed".to_string()),
                at: settled_at.clone(),
            });
            exec.prompt = None;
            // pending|ready → failed is a legal edge for both.
            if can_transition_status(r.status, HandoffStatus::Failed) {
                r.status = HandoffStatus::Failed;
            }
        }
        r.execution = Some(exec);
        r.updated_at = settled_at.clone();

        // Sibling supersede on delivery — identical rule to execute.
        if delivered {
            let (sess_key, pane_id) = (r.transfer.session_key.clone(), r.transfer.pane_id.clone());
            for other in s.handoffs.values_mut() {
                if other.id == id_owned {
                    continue;
                }
                if (other.status == HandoffStatus::Pending || other.status == HandoffStatus::Ready)
                    && other.transfer.session_key == sess_key
                    && other.transfer.pane_id == pane_id
                {
                    other.status = HandoffStatus::Superseded;
                    other.updated_at = settled_at.clone();
                }
            }
        }
        Ok(())
    })
    .map_err(|e| match e {
        StateError::Handoff(h) => h,
        StateError::Other(m) => HandoffExecError::new(m, "state_error"),
    })?;

    let record = load_state()
        .map_err(|e| match e {
            StateError::Handoff(h) => h,
            StateError::Other(m) => HandoffExecError::new(m, "state_error"),
        })?
        .handoffs
        .get(id)
        .cloned()
        .unwrap_or(record);
    Ok(SettleResult {
        record,
        outcome,
        prompt_text,
    })
}
