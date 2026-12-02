//! Handoff record model — contract `herdr-plugins.handoff/v1`.
//! Rust port of `plugins/handoff/src/model.ts` (issues #103/#104/#105/#106).
//!
//! Pure types + validation + identity/staleness logic; no I/O.
//! Persistence lives in state.rs, ref resolution in refs.rs.

use std::collections::BTreeMap;

use hoxay_herdr_client::snapshot::{AgentInfo, AgentSessionInfo, PaneInfo, SessionSnapshot};
use rand::RngCore;
use serde::Serialize;
use serde_json::{json, Map, Value};

pub const CONTRACT: &str = "herdr-plugins.handoff/v1";
pub const PLUGIN_ID: &str = "rebuildup.handoff";
pub const STATE_SCHEMA_VERSION: i64 = 1;

/// Bounded excerpt cap (UTF-16 code units); contract-documented budget.
pub const MAX_EXCERPT_CHARS: usize = 8192;
pub const MAX_PAYLOAD_REFS: usize = 32;
pub const MAX_REQUIREMENTS: usize = 32;
pub const MAX_REQUIREMENT_CHARS: usize = 500;
pub const MAX_EXTERNAL_VALUE_CHARS: usize = 2048;

pub const HANDOFF_STATUSES: [&str; 6] = [
    "pending",
    "ready",
    "delivered",
    "done",
    "failed",
    "superseded",
];

/// Ported from T3 Code's ContextHandoff strategy set, simplified for herdr.
pub const HANDOFF_STRATEGIES: [&str; 4] = [
    "native_resume",
    "portable_context",
    "checkpoint_ref",
    "manual",
];

/// Lineage relationship kinds (T3 thread-relationship set mapped onto
/// handoff records). See model.ts for the per-kind semantics.
pub const LINEAGE_KINDS: [&str; 5] = [
    "fork",
    "provider_handoff",
    "merge_back",
    "subagent_spawn",
    "subagent_result",
];

// --- UTF-16 helpers -----------------------------------------------------------
//
// JS string length/slice operate on UTF-16 code units; Rust `str` is
// UTF-8. Every bounded-text operation below mirrors the UTF-16 semantics
// so excerpt/prompt budgets match the TS implementation exactly.

/// `text.length` in JS — UTF-16 code units.
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.slice(0, max)` in JS — truncate to at most `max` UTF-16 code
/// units, never splitting a surrogate pair.
pub fn utf16_truncate(text: &str, max: usize) -> &str {
    let mut units = 0usize;
    for (i, ch) in text.char_indices() {
        let w = ch.len_utf16();
        if units + w > max {
            return &text[..i];
        }
        units += w;
    }
    text
}

// --- enums (validated strings; serialize verbatim) ----------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStatus {
    Pending,
    Ready,
    Delivered,
    Done,
    Failed,
    Superseded,
}

impl HandoffStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            HandoffStatus::Pending => "pending",
            HandoffStatus::Ready => "ready",
            HandoffStatus::Delivered => "delivered",
            HandoffStatus::Done => "done",
            HandoffStatus::Failed => "failed",
            HandoffStatus::Superseded => "superseded",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => HandoffStatus::Pending,
            "ready" => HandoffStatus::Ready,
            "delivered" => HandoffStatus::Delivered,
            "done" => HandoffStatus::Done,
            "failed" => HandoffStatus::Failed,
            "superseded" => HandoffStatus::Superseded,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffStrategy {
    NativeResume,
    PortableContext,
    CheckpointRef,
    Manual,
}

impl HandoffStrategy {
    pub fn as_str(&self) -> &'static str {
        match self {
            HandoffStrategy::NativeResume => "native_resume",
            HandoffStrategy::PortableContext => "portable_context",
            HandoffStrategy::CheckpointRef => "checkpoint_ref",
            HandoffStrategy::Manual => "manual",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "native_resume" => HandoffStrategy::NativeResume,
            "portable_context" => HandoffStrategy::PortableContext,
            "checkpoint_ref" => HandoffStrategy::CheckpointRef,
            "manual" => HandoffStrategy::Manual,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageKind {
    Fork,
    ProviderHandoff,
    MergeBack,
    SubagentSpawn,
    SubagentResult,
}

impl LineageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LineageKind::Fork => "fork",
            LineageKind::ProviderHandoff => "provider_handoff",
            LineageKind::MergeBack => "merge_back",
            LineageKind::SubagentSpawn => "subagent_spawn",
            LineageKind::SubagentResult => "subagent_result",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "fork" => LineageKind::Fork,
            "provider_handoff" => LineageKind::ProviderHandoff,
            "merge_back" => LineageKind::MergeBack,
            "subagent_spawn" => LineageKind::SubagentSpawn,
            "subagent_result" => LineageKind::SubagentResult,
            _ => return None,
        })
    }
}

// --- status transitions ---------------------------------------------------------

/// Allowed status transitions (#104).
fn transitions(from: HandoffStatus) -> &'static [HandoffStatus] {
    match from {
        HandoffStatus::Pending => &[
            HandoffStatus::Ready,
            HandoffStatus::Failed,
            HandoffStatus::Superseded,
        ],
        HandoffStatus::Ready => &[
            HandoffStatus::Delivered,
            HandoffStatus::Failed,
            HandoffStatus::Superseded,
        ],
        HandoffStatus::Delivered => &[
            HandoffStatus::Done,
            HandoffStatus::Failed,
            HandoffStatus::Superseded,
        ],
        HandoffStatus::Done | HandoffStatus::Failed | HandoffStatus::Superseded => &[],
    }
}

pub fn can_transition_status(from: HandoffStatus, to: HandoffStatus) -> bool {
    transitions(from).contains(&to)
}

pub fn is_terminal_status(status: HandoffStatus) -> bool {
    transitions(status).is_empty()
}

// --- record types ---------------------------------------------------------------

/// agent_session fingerprint — same convention as rebuildup.inbox/checkpoints.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AgentSessionRef {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl AgentSessionRef {
    /// True when at least one field is set (TS `Object.keys(ref).length > 0`).
    pub fn is_empty(&self) -> bool {
        self.agent.is_none() && self.kind.is_none() && self.value.is_none()
    }
}

/// Source identity. `session_key` is the internal namespace discriminator
/// (`hostname + canonical socket path`, same convention as inbox state).
#[derive(Debug, Clone, Serialize)]
pub struct TransferIdentity {
    /// `hostname()` at create time.
    pub host: String,
    /// herdr session name when resolvable; null for the default socket.
    pub herdr_session: Option<String>,
    /// `hostname + canonical socket path` — internal namespacing only.
    pub session_key: String,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    pub pane_id: String,
    pub cwd: Option<String>,
    /// Opaque provider/harness kind hint; advisory only (ADR-0017).
    pub provider_kind: Option<String>,
    pub agent_session: Option<AgentSessionRef>,
    /// `state_change_seq` at create time; null when the agent reports none.
    pub state_change_seq: Option<f64>,
}

/// Desired destination. Recorded intent only; execute realizes it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct TargetSpec {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Opaque provider/route hint; never resolved by this plugin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// Payload references — references, not copies. Resolution is read-side
/// and reported per ref (see refs.rs).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PayloadRef {
    ConversationSession {
        plugin: String,
        session_key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        event_refs: Option<Vec<String>>,
    },
    Checkpoint {
        plugin: String,
        id: String,
    },
    HandoffRecord {
        plugin: String,
        id: String,
    },
    /// Logical session id (`ses_…`) owned by rebuildup.sessions
    /// (hoxay-plugins#477) — the harness-independent session layer.
    LogicalSession {
        plugin: String,
        id: String,
    },
    External {
        target: ExternalTarget,
        value: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExternalTarget {
    Uri,
    Path,
    Issue,
}

impl ExternalTarget {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExternalTarget::Uri => "uri",
            ExternalTarget::Path => "path",
            ExternalTarget::Issue => "issue",
        }
    }
}

impl PayloadRef {
    pub fn kind_str(&self) -> &'static str {
        match self {
            PayloadRef::ConversationSession { .. } => "conversation_session",
            PayloadRef::Checkpoint { .. } => "checkpoint",
            PayloadRef::HandoffRecord { .. } => "handoff_record",
            PayloadRef::LogicalSession { .. } => "logical_session",
            PayloadRef::External { .. } => "external",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PayloadExcerpt {
    pub text: String,
    /// True when `text` was truncated to MAX_EXCERPT_CHARS.
    pub truncated: bool,
    /// Where the excerpt came from; v1 supports `note` (--note).
    pub source: ExcerptSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ExcerptSource {
    Note,
}

impl ExcerptSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ExcerptSource::Note => "note",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HandoffPayload {
    pub refs: Vec<PayloadRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<PayloadExcerpt>,
    /// Explicit requirements/spec pointers (free text, bounded).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requirements: Option<Vec<String>>,
}

/// Execution record written by `execute` (#104). Absent on T1-era records.
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionTarget {
    pub pane_id: String,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
    /// True when the plugin created the surface; false for `--target-pane` reuse.
    pub created: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionAgent {
    /// Name passed to `agent.start`.
    pub name: String,
    /// herdr agent kind the provider hint resolved to (e.g. "claude").
    pub kind: String,
    pub pane_id: String,
    /// Generation signals captured right after `agent.start` (pre-prompt).
    pub agent_session: Option<AgentSessionRef>,
    pub state_change_seq: Option<f64>,
    pub agent_status: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionError {
    /// Pipeline step that failed: surface|agent_start|prompt|wait.
    pub step: String,
    pub message: String,
    pub at: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionObservation {
    /// Raw herdr `agent_status` on the target pane at `checked_at`.
    pub agent_status: Option<String>,
    pub pane_present: Option<bool>,
    pub checked_at: String,
}

/// Remote machine the execution targeted (#105).
#[derive(Debug, Clone, Serialize)]
pub struct RemoteExecutionInfo {
    /// Saved-machine profile id (`herdr machine list --json` `id`).
    pub machine_id: String,
    pub label: String,
    /// SSH target from the profile (host alias / user@host).
    pub target: String,
    /// Remote herdr session name bound to the profile.
    pub session: String,
    pub enabled: bool,
    pub probed_at: String,
    /// Remote herdr server version reported by `session.snapshot`.
    pub server_version: Option<String>,
    /// Remote API protocol reported by `session.snapshot`.
    pub protocol: Option<f64>,
}

/// Portable bundle written for cross-machine execution (#105).
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionBundle {
    /// `herdr-plugins.handoff/bundle/v1`.
    pub contract: String,
    /// Absolute path under the plugin state dir (`bundles/<id>.json`).
    pub path: String,
    pub refs: usize,
    pub plugin_state_refs: usize,
    pub external_refs: usize,
}

/// Worktree-backed target created via herdr `worktree.create` (#106).
#[derive(Debug, Clone, Serialize)]
pub struct ExecutionWorktree {
    /// Checkout path reported by herdr (`WorktreeInfo.path`).
    pub path: String,
    pub branch: Option<String>,
    pub is_linked_worktree: bool,
    /// Workspace herdr opened/created for the worktree.
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoffExecution {
    /// When the strategy decision + payload build completed (`ready`).
    pub decided_at: String,
    /// Strategy actually used; may differ from `record.strategy`.
    pub strategy_used: ExecutionStrategyUsed,
    /// Provider kind resolved for `agent.start` (opaque hint → kind).
    pub provider_kind: Option<String>,
    /// Human/machine-readable reason for `strategy_used`.
    pub decision: String,
    /// Resume argv actually passed to `agent.start` (native_resume only).
    pub resume_args: Option<Vec<String>>,
    pub target: Option<ExecutionTarget>,
    pub agent: Option<ExecutionAgent>,
    pub prompt: Option<ExecutionPrompt>,
    pub error: Option<ExecutionError>,
    /// Whether `--cleanup-on-failure` closed a plugin-created pane.
    pub cleaned_up: bool,
    pub observed: Option<ExecutionObservation>,
    /// Present for cross-machine execution (`execute --remote`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote: Option<RemoteExecutionInfo>,
    /// Portable bundle written for cross-machine execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle: Option<ExecutionBundle>,
    /// Present when the target surface is a herdr-managed git worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<ExecutionWorktree>,
    /// Who delivered the payload: `"external"` when an outside executor
    /// settled the record via `handoff settle` (program #491/#494);
    /// absent = plugin-driven `execute` delivery.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStrategyUsed {
    NativeResume,
    PortableContext,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionPrompt {
    pub delivered_at: String,
    /// UTF-16 length of the injected prompt text.
    pub chars: f64,
    /// Whether a post-delivery `agent.wait` observation was requested.
    pub waited: bool,
}

/// Parent/child lineage link (#106). `parent_id` is the id of the record
/// this one is linked to; children are derived by scanning records.
#[derive(Debug, Clone, Serialize)]
pub struct HandoffRelationship {
    pub kind: LineageKind,
    pub parent_id: String,
    /// Optional bounded free-text note about the link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoffRecord {
    pub contract: String,
    /// `ho-<base36-ms>-<8hex>` — unique per record.
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub status: HandoffStatus,
    pub strategy: HandoffStrategy,
    pub transfer: TransferIdentity,
    pub target: Option<TargetSpec>,
    pub payload: HandoffPayload,
    /// Present once `execute` has run (ready or later).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<HandoffExecution>,
    /// Lineage link (#106); absent for root records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relationship: Option<HandoffRelationship>,
}

// --- construction ---------------------------------------------------------------

/// `ho-<base36-ms>-<8hex>` — Date.now().toString(36) + 4 random bytes hex.
pub fn new_handoff_id() -> String {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    // JS Number.prototype.toString(36): lowercase digits, no leading zeros.
    fn base36(mut n: u64) -> String {
        const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
        if n == 0 {
            return "0".to_string();
        }
        let mut out = Vec::new();
        while n > 0 {
            out.push(DIGITS[(n % 36) as usize]);
            n /= 36;
        }
        out.iter().rev().map(|&b| b as char).collect()
    }
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("ho-{}-{}", base36(now_ms), hex)
}

/// Same fingerprint convention as rebuildup.inbox `agentSessionRef`.
pub fn agent_session_ref(agent: Option<&AgentInfo>) -> Option<AgentSessionRef> {
    let session = agent.and_then(|a| a.agent_session.as_ref())?;
    let agent_name = session.agent.clone();
    let kind = session.kind.clone();
    let value = session.value.clone();
    let mut ref_ = AgentSessionRef::default();
    if let Some(a) = agent_name {
        ref_.agent = Some(a);
    }
    if let Some(k) = kind {
        ref_.kind = Some(k);
    }
    if let Some(v) = value {
        ref_.value = Some(v);
    }
    if ref_.is_empty() {
        None
    } else {
        Some(ref_)
    }
}

/// Convert the wire `AgentSessionInfo` (which may carry `source`) into the
/// record's fingerprint shape — only agent/kind/value survive.
pub fn agent_session_ref_from_info(info: &AgentSessionInfo) -> AgentSessionRef {
    AgentSessionRef {
        agent: info.agent.clone(),
        kind: info.kind.clone(),
        value: info.value.clone(),
    }
}

pub struct TransferIdentityInput<'a> {
    pub host: String,
    pub herdr_session: Option<String>,
    pub session_key: String,
    pub pane: &'a PaneInfo,
    pub agent: Option<&'a AgentInfo>,
}

pub fn build_transfer_identity(input: TransferIdentityInput) -> TransferIdentity {
    let pane = input.pane;
    let agent = input.agent;
    let provider_kind = agent
        .and_then(|a| a.agent.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            agent
                .and_then(|a| a.agent_session.as_ref())
                .and_then(|s| s.agent.clone())
        });
    TransferIdentity {
        host: input.host,
        herdr_session: input.herdr_session,
        session_key: input.session_key,
        workspace_id: pane.workspace_id.clone(),
        tab_id: pane.tab_id.clone(),
        pane_id: pane.pane_id.clone(),
        cwd: pane
            .cwd
            .clone()
            .or_else(|| agent.and_then(|a| a.cwd.clone()))
            .or_else(|| agent.and_then(|a| a.foreground_cwd.clone())),
        provider_kind,
        agent_session: agent_session_ref(agent),
        state_change_seq: agent.and_then(|a| a.state_change_seq),
    }
}

pub fn bounded_excerpt(text: &str, source: ExcerptSource) -> PayloadExcerpt {
    let truncated = utf16_len(text) > MAX_EXCERPT_CHARS;
    PayloadExcerpt {
        text: if truncated {
            utf16_truncate(text, MAX_EXCERPT_CHARS).to_string()
        } else {
            text.to_string()
        },
        truncated,
        source,
    }
}

/// `/^[a-z][a-z0-9+.-]*:\/\//i` — scheme then `://`.
fn has_uri_scheme(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b':' {
            break;
        }
        if !(b.is_ascii_alphanumeric() || b == b'+' || b == b'.' || b == b'-') {
            return false;
        }
        i += 1;
    }
    i < bytes.len() && bytes[i] == b':' && value[i + 1..].starts_with("//")
}

/// `http(s)://…` or any `scheme://` → uri; `#123`-style → issue; else path.
pub fn guess_external_target(value: &str) -> ExternalTarget {
    if has_uri_scheme(value) {
        return ExternalTarget::Uri;
    }
    // /^(issues?|gh|#)\//i or /^#\d+$/
    let lower = value.to_ascii_lowercase();
    if ["issue/", "issues/", "gh/", "#/"]
        .iter()
        .any(|p| lower.starts_with(p))
    {
        return ExternalTarget::Issue;
    }
    if value.starts_with('#') && value.len() > 1 && value[1..].chars().all(|c| c.is_ascii_digit()) {
        return ExternalTarget::Issue;
    }
    ExternalTarget::Path
}

pub struct CreateRecordInput {
    pub transfer: TransferIdentity,
    pub strategy: HandoffStrategy,
    pub target: Option<TargetSpec>,
    pub payload: HandoffPayload,
    pub relationship: Option<HandoffRelationship>,
    /// Millisecond timestamp override for tests; defaults to now.
    pub now_ms: Option<i64>,
}

/// ISO-8601 UTC with millisecond precision — `new Date().toISOString()`.
pub fn iso_now_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|d| {
            d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
                .replace("+00:00", "Z")
        })
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

pub fn now_iso() -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    iso_now_ms(ms)
}

/// `new Date().toISOString()` — chrono's `Z` suffix already matches.
pub fn now_iso_chrono() -> String {
    chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .replace("+00:00", "Z")
}

pub fn create_record(input: CreateRecordInput) -> HandoffRecord {
    let now = input.now_ms.map(iso_now_ms).unwrap_or_else(now_iso_chrono);
    HandoffRecord {
        contract: CONTRACT.to_string(),
        id: new_handoff_id(),
        created_at: now.clone(),
        updated_at: now,
        status: HandoffStatus::Pending,
        strategy: input.strategy,
        transfer: input.transfer,
        target: input.target,
        payload: input.payload,
        execution: None,
        relationship: input.relationship,
    }
}

// --- staleness / applicability ----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleReason {
    PaneMissing,
    AgentSessionChanged,
    GenerationRegressed,
}

impl StaleReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            StaleReason::PaneMissing => "pane_missing",
            StaleReason::AgentSessionChanged => "agent_session_changed",
            StaleReason::GenerationRegressed => "generation_regressed",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum TransferCheck {
    Ok,
    Stale { reason: StaleReason },
    Unchecked { reason: UncheckedReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UncheckedReason {
    SnapshotUnavailable,
    OtherSession,
}

impl UncheckedReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            UncheckedReason::SnapshotUnavailable => "snapshot_unavailable",
            UncheckedReason::OtherSession => "other_session",
        }
    }
}

/// Decide whether a record's source identity still matches a live snapshot.
/// Mirrors `checkTransfer` — rules and order preserved (see TS doc).
pub fn check_transfer(
    record: &HandoffRecord,
    snapshot: Option<&SessionSnapshot>,
    current_session_key: Option<&str>,
) -> TransferCheck {
    let Some(snapshot) = snapshot else {
        return TransferCheck::Unchecked {
            reason: UncheckedReason::SnapshotUnavailable,
        };
    };
    if let Some(key) = current_session_key {
        if record.transfer.session_key != key {
            return TransferCheck::Unchecked {
                reason: UncheckedReason::OtherSession,
            };
        }
    }
    let pane = snapshot
        .panes
        .iter()
        .find(|p| p.pane_id == record.transfer.pane_id);
    let Some(_pane) = pane else {
        return TransferCheck::Stale {
            reason: StaleReason::PaneMissing,
        };
    };
    let agent = snapshot.agent(&record.transfer.pane_id);

    if let Some(recorded) = record
        .transfer
        .agent_session
        .as_ref()
        .and_then(|s| s.value.as_deref())
    {
        if !recorded.is_empty() {
            let live = agent
                .and_then(|a| a.agent_session.as_ref())
                .and_then(|s| s.value.as_deref());
            if live != Some(recorded) {
                return TransferCheck::Stale {
                    reason: StaleReason::AgentSessionChanged,
                };
            }
        }
    }

    if let (Some(recorded_seq), Some(live_seq)) = (
        record.transfer.state_change_seq,
        agent.and_then(|a| a.state_change_seq),
    ) {
        if live_seq < recorded_seq {
            return TransferCheck::Stale {
                reason: StaleReason::GenerationRegressed,
            };
        }
    }
    TransferCheck::Ok
}

// --- validation (read-side; writers construct via create_record) ------------------

fn is_obj(v: &Value) -> bool {
    v.is_object()
}

fn req_string(v: Option<&Value>, where_: &str) -> Result<String, String> {
    match v.and_then(|v| v.as_str()) {
        Some(s) if !s.is_empty() => Ok(s.to_string()),
        _ => Err(format!("invalid {where_}")),
    }
}

fn opt_string(v: Option<&Value>) -> Option<String> {
    v.and_then(|v| v.as_str()).map(|s| s.to_string())
}

/// TS `optNullableString`: string → Some, anything else (incl. null) → None.
/// Note TS returns `null` for non-strings AND for missing; serde Option
/// collapses both — same observable result.
fn opt_nullable_string(v: Option<&Value>) -> Option<String> {
    opt_string(v)
}

fn parse_agent_session_ref(v: Option<&Value>) -> Result<Option<AgentSessionRef>, String> {
    let Some(v) = v else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if !is_obj(v) {
        return Err("invalid agent_session".to_string());
    }
    let mut ref_ = AgentSessionRef::default();
    if let Some(a) = opt_string(v.get("agent")) {
        ref_.agent = Some(a);
    }
    if let Some(k) = opt_string(v.get("kind")) {
        ref_.kind = Some(k);
    }
    if let Some(val) = opt_string(v.get("value")) {
        ref_.value = Some(val);
    }
    Ok(Some(ref_))
}

fn parse_payload_ref(v: &Value) -> Result<PayloadRef, String> {
    if !is_obj(v) {
        return Err("invalid payload ref".to_string());
    }
    let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    match kind {
        "conversation_session" => {
            if v.get("plugin").and_then(|p| p.as_str()) != Some("rebuildup.conversations") {
                return Err("invalid ref plugin".to_string());
            }
            let session_key = req_string(v.get("session_key"), "session_key")?;
            let event_refs = match v.get("event_refs") {
                Some(Value::Array(arr)) => Some(
                    arr.iter()
                        .map(|e| req_string(Some(e), "event_ref"))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                _ => None,
            };
            Ok(PayloadRef::ConversationSession {
                plugin: "rebuildup.conversations".to_string(),
                session_key,
                event_refs,
            })
        }
        "checkpoint" => {
            if v.get("plugin").and_then(|p| p.as_str()) != Some("rebuildup.checkpoints") {
                return Err("invalid ref plugin".to_string());
            }
            Ok(PayloadRef::Checkpoint {
                plugin: "rebuildup.checkpoints".to_string(),
                id: req_string(v.get("id"), "id")?,
            })
        }
        "handoff_record" => {
            if v.get("plugin").and_then(|p| p.as_str()) != Some("rebuildup.handoff") {
                return Err("invalid ref plugin".to_string());
            }
            Ok(PayloadRef::HandoffRecord {
                plugin: "rebuildup.handoff".to_string(),
                id: req_string(v.get("id"), "id")?,
            })
        }
        "logical_session" => {
            if v.get("plugin").and_then(|p| p.as_str()) != Some("rebuildup.sessions") {
                return Err("invalid ref plugin".to_string());
            }
            Ok(PayloadRef::LogicalSession {
                plugin: "rebuildup.sessions".to_string(),
                id: req_string(v.get("id"), "id")?,
            })
        }
        "external" => {
            let target = match v.get("target").and_then(|t| t.as_str()) {
                Some("uri") => ExternalTarget::Uri,
                Some("path") => ExternalTarget::Path,
                Some("issue") => ExternalTarget::Issue,
                _ => return Err("invalid external target".to_string()),
            };
            Ok(PayloadRef::External {
                target,
                value: req_string(v.get("value"), "value")?,
                label: opt_string(v.get("label")),
            })
        }
        other => Err(format!("unknown payload ref kind: {other}")),
    }
}

fn parse_payload(v: Option<&Value>) -> Result<HandoffPayload, String> {
    let v = v.ok_or("invalid payload")?;
    if !is_obj(v) {
        return Err("invalid payload".to_string());
    }
    let refs_v = v.get("refs").ok_or("payload.refs must be an array")?;
    let Value::Array(refs_arr) = refs_v else {
        return Err("payload.refs must be an array".to_string());
    };
    let refs = refs_arr
        .iter()
        .map(parse_payload_ref)
        .collect::<Result<Vec<_>, _>>()?;
    let mut payload = HandoffPayload {
        refs,
        excerpt: None,
        requirements: None,
    };
    if let Some(ex) = v.get("excerpt") {
        if is_obj(ex) {
            payload.excerpt = Some(PayloadExcerpt {
                text: req_string(ex.get("text"), "excerpt.text")?,
                truncated: ex.get("truncated").and_then(|t| t.as_bool()) == Some(true),
                source: ExcerptSource::Note,
            });
        }
    }
    if let Some(Value::Array(reqs)) = v.get("requirements") {
        payload.requirements = Some(
            reqs.iter()
                .map(|r| req_string(Some(r), "requirement"))
                .collect::<Result<Vec<_>, _>>()?,
        );
    }
    Ok(payload)
}

fn parse_transfer(v: Option<&Value>) -> Result<TransferIdentity, String> {
    let v = v.ok_or("invalid transfer")?;
    if !is_obj(v) {
        return Err("invalid transfer".to_string());
    }
    let seq = v.get("state_change_seq");
    Ok(TransferIdentity {
        host: req_string(v.get("host"), "transfer.host")?,
        herdr_session: opt_nullable_string(v.get("herdr_session")),
        session_key: req_string(v.get("session_key"), "transfer.session_key")?,
        workspace_id: opt_nullable_string(v.get("workspace_id")),
        tab_id: opt_nullable_string(v.get("tab_id")),
        pane_id: req_string(v.get("pane_id"), "transfer.pane_id")?,
        cwd: opt_nullable_string(v.get("cwd")),
        provider_kind: opt_nullable_string(v.get("provider_kind")),
        agent_session: parse_agent_session_ref(v.get("agent_session"))?,
        state_change_seq: seq.and_then(|s| s.as_f64()),
    })
}

fn parse_target(v: Option<&Value>) -> Result<Option<TargetSpec>, String> {
    let Some(v) = v else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if !is_obj(v) {
        return Err("invalid target".to_string());
    }
    let mut target = TargetSpec::default();
    if let Some(p) = opt_string(v.get("pane_id")) {
        target.pane_id = Some(p);
    }
    if let Some(w) = opt_string(v.get("workspace_id")) {
        target.workspace_id = Some(w);
    }
    if let Some(h) = opt_string(v.get("provider_hint")) {
        target.provider_hint = Some(h);
    }
    if let Some(n) = opt_string(v.get("note")) {
        target.note = Some(n);
    }
    Ok(Some(target))
}

fn parse_relationship(v: Option<&Value>) -> Result<Option<HandoffRelationship>, String> {
    let Some(v) = v else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if !is_obj(v) {
        return Err("invalid relationship".to_string());
    }
    let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
    let kind =
        LineageKind::parse(kind).ok_or_else(|| format!("invalid relationship.kind: {kind}"))?;
    let mut rel = HandoffRelationship {
        kind,
        parent_id: req_string(v.get("parent_id"), "relationship.parent_id")?,
        note: None,
    };
    if let Some(n) = opt_string(v.get("note")) {
        rel.note = Some(n);
    }
    Ok(Some(rel))
}

fn parse_execution_worktree(v: &Value) -> Result<ExecutionWorktree, String> {
    if !is_obj(v) {
        return Err("invalid execution.worktree".to_string());
    }
    Ok(ExecutionWorktree {
        path: req_string(v.get("path"), "execution.worktree.path")?,
        branch: opt_nullable_string(v.get("branch")),
        is_linked_worktree: v.get("is_linked_worktree").and_then(|b| b.as_bool()) == Some(true),
        workspace_id: opt_nullable_string(v.get("workspace_id")),
    })
}

fn parse_num(v: Option<&Value>) -> Option<f64> {
    v.and_then(|v| v.as_f64())
}

fn parse_execution(v: &Value) -> Result<HandoffExecution, String> {
    if !is_obj(v) {
        return Err("invalid execution".to_string());
    }
    let strategy_used = match v.get("strategy_used").and_then(|s| s.as_str()) {
        Some("native_resume") => ExecutionStrategyUsed::NativeResume,
        Some("portable_context") => ExecutionStrategyUsed::PortableContext,
        other => {
            return Err(format!(
                "invalid execution.strategy_used: {}",
                other.unwrap_or("")
            ))
        }
    };
    let mut exec = HandoffExecution {
        decided_at: req_string(v.get("decided_at"), "execution.decided_at")?,
        strategy_used,
        provider_kind: opt_nullable_string(v.get("provider_kind")),
        decision: req_string(v.get("decision"), "execution.decision")?,
        resume_args: match v.get("resume_args") {
            Some(Value::Array(arr)) => Some(
                arr.iter()
                    .map(|a| req_string(Some(a), "resume_arg"))
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            _ => None,
        },
        target: None,
        agent: None,
        prompt: None,
        error: None,
        cleaned_up: v.get("cleaned_up").and_then(|b| b.as_bool()) == Some(true),
        observed: None,
        remote: None,
        bundle: None,
        worktree: None,
        delivery: opt_nullable_string(v.get("delivery")),
    };
    if let Some(t) = v.get("target") {
        if is_obj(t) {
            exec.target = Some(ExecutionTarget {
                pane_id: req_string(t.get("pane_id"), "execution.target.pane_id")?,
                workspace_id: opt_nullable_string(t.get("workspace_id")),
                tab_id: opt_nullable_string(t.get("tab_id")),
                created: t.get("created").and_then(|b| b.as_bool()) == Some(true),
            });
        }
    }
    if let Some(a) = v.get("agent") {
        if is_obj(a) {
            exec.agent = Some(ExecutionAgent {
                name: req_string(a.get("name"), "execution.agent.name")?,
                kind: req_string(a.get("kind"), "execution.agent.kind")?,
                pane_id: req_string(a.get("pane_id"), "execution.agent.pane_id")?,
                agent_session: parse_agent_session_ref(a.get("agent_session"))?,
                state_change_seq: parse_num(a.get("state_change_seq")),
                agent_status: opt_nullable_string(a.get("agent_status")),
            });
        }
    }
    if let Some(p) = v.get("prompt") {
        if is_obj(p) {
            exec.prompt = Some(ExecutionPrompt {
                delivered_at: req_string(p.get("delivered_at"), "execution.prompt.delivered_at")?,
                chars: p.get("chars").and_then(|c| c.as_f64()).unwrap_or(0.0),
                waited: p.get("waited").and_then(|b| b.as_bool()) == Some(true),
            });
        }
    }
    if let Some(e) = v.get("error") {
        if is_obj(e) {
            exec.error = Some(ExecutionError {
                step: req_string(e.get("step"), "execution.error.step")?,
                message: req_string(e.get("message"), "execution.error.message")?,
                at: req_string(e.get("at"), "execution.error.at")?,
            });
        }
    }
    if let Some(o) = v.get("observed") {
        if is_obj(o) {
            exec.observed = Some(ExecutionObservation {
                agent_status: opt_nullable_string(o.get("agent_status")),
                pane_present: o.get("pane_present").and_then(|b| b.as_bool()),
                checked_at: req_string(o.get("checked_at"), "execution.observed.checked_at")?,
            });
        }
    }
    if let Some(r) = v.get("remote") {
        if is_obj(r) {
            exec.remote = Some(RemoteExecutionInfo {
                machine_id: req_string(r.get("machine_id"), "execution.remote.machine_id")?,
                label: req_string(r.get("label"), "execution.remote.label")?,
                target: req_string(r.get("target"), "execution.remote.target")?,
                session: req_string(r.get("session"), "execution.remote.session")?,
                enabled: r.get("enabled").and_then(|b| b.as_bool()) == Some(true),
                probed_at: req_string(r.get("probed_at"), "execution.remote.probed_at")?,
                server_version: opt_nullable_string(r.get("server_version")),
                protocol: parse_num(r.get("protocol")),
            });
        }
    }
    if let Some(b) = v.get("bundle") {
        if is_obj(b) {
            exec.bundle = Some(ExecutionBundle {
                contract: req_string(b.get("contract"), "execution.bundle.contract")?,
                path: req_string(b.get("path"), "execution.bundle.path")?,
                refs: b.get("refs").and_then(|n| n.as_u64()).unwrap_or(0) as usize,
                plugin_state_refs: b
                    .get("plugin_state_refs")
                    .and_then(|n| n.as_u64())
                    .unwrap_or(0) as usize,
                external_refs: b.get("external_refs").and_then(|n| n.as_u64()).unwrap_or(0)
                    as usize,
            });
        }
    }
    if let Some(w) = v.get("worktree") {
        if is_obj(w) {
            exec.worktree = Some(parse_execution_worktree(w)?);
        }
    }
    Ok(exec)
}

/// Strict-ish parser for state.json records; errors on malformed data.
/// Mirrors `parseHandoffRecord` — same required fields, same tolerance
/// for optional numeric/string coercions.
pub fn parse_handoff_record(raw: &Value) -> Result<HandoffRecord, String> {
    if !is_obj(raw) {
        return Err("handoff record must be an object".to_string());
    }
    let contract = raw.get("contract").and_then(|c| c.as_str()).unwrap_or("");
    if contract != CONTRACT {
        return Err(format!("unsupported contract: {contract}"));
    }
    let id = raw.get("id").and_then(|i| i.as_str()).unwrap_or("");
    if id.is_empty() {
        return Err("invalid id".to_string());
    }
    let status = raw.get("status").and_then(|s| s.as_str()).unwrap_or("");
    let status = HandoffStatus::parse(status).ok_or_else(|| format!("invalid status: {status}"))?;
    let strategy = raw.get("strategy").and_then(|s| s.as_str()).unwrap_or("");
    let strategy =
        HandoffStrategy::parse(strategy).ok_or_else(|| format!("invalid strategy: {strategy}"))?;

    let mut record = HandoffRecord {
        contract: CONTRACT.to_string(),
        id: id.to_string(),
        created_at: req_string(raw.get("created_at"), "created_at")?,
        updated_at: req_string(raw.get("updated_at"), "updated_at")?,
        status,
        strategy,
        transfer: parse_transfer(raw.get("transfer"))?,
        target: parse_target(raw.get("target"))?,
        payload: parse_payload(raw.get("payload"))?,
        execution: None,
        relationship: None,
    };
    if let Some(ex) = raw.get("execution") {
        if !ex.is_null() {
            record.execution = Some(parse_execution(ex)?);
        }
    }
    if let Some(rel) = raw.get("relationship") {
        if !rel.is_null() {
            record.relationship = parse_relationship(Some(rel))?;
        }
    }
    Ok(record)
}

// --- Value → typed helpers used by cli/tui -----------------------------------------

/// Serialize a record to its state.json/CLI JSON value.
pub fn record_to_value(record: &HandoffRecord) -> Value {
    serde_json::to_value(record).unwrap_or(Value::Null)
}

/// Parse a `status`/`list` item back into a record (CLI payloads embed
/// the full record object under `handoff`).
pub fn record_from_value(v: &Value) -> Result<HandoffRecord, String> {
    parse_handoff_record(v)
}

/// Convenience: object-map view of a record for ad-hoc field access.
pub fn record_map(record: &HandoffRecord) -> Map<String, Value> {
    match serde_json::to_value(record) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

/// `json!(record)` shorthand used across cli emit sites.
pub fn record_json(record: &HandoffRecord) -> Value {
    json!(record)
}

/// Agents map iteration helper — TS `snapshot.agents?.[pane_id]`.
pub fn agent_lookup<'a>(
    agents: &'a BTreeMap<String, AgentInfo>,
    pane_id: &str,
) -> Option<&'a AgentInfo> {
    agents.get(pane_id)
}
