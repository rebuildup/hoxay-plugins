//! Delegation lineage for `rebuildup.handoff` (#106, parent #6 T4)
//! — Rust port of `plugins/handoff/src/lineage.ts`.
//!
//! T3 Code models thread relationships (`fork` / `provider_handoff` /
//! `merge_back` / `subagent_spawn` / `subagent_result`) over persistent
//! threads. herdr has no equivalent durable thread object, so the handoff
//! record itself is the lineage node and `record.relationship` carries
//! the link (see model.rs `LINEAGE_KINDS`).
//!
//! Two operations live here:
//!
//! - `delegate` (subagent_spawn): create a CHILD handoff record whose
//!   transfer identity is the delegating agent's pane, then run the
//!   normal `execute` pipeline — the child is a NEW agent started via
//!   `agent.start` in a fresh surface (optionally a herdr worktree).
//! - `merge-back` (subagent_result / merge_back): create a RESULT record
//!   reporting the child's outcome back. Delivery is `agent.prompt` to
//!   the parent agent's EXISTING pane — never a second `agent.start`:
//!   the delegating agent is already running and herdr owns its PTY.
//!
//! Same invariants as execute.ts: live snapshot mandatory, stale source
//! refused before mutation, failures persist `failed` honestly, the
//! plugin never judges the source/child lifecycle.

use hoxay_herdr_client::snapshot::{AgentInfo, PaneInfo, SessionSnapshot};
use serde::Serialize;
use serde_json::{json, Value};

use crate::execute::{
    execute_handoff, is_done_observation, ExecuteDeps, ExecuteFlags, ExecuteResult,
    HandoffExecError, HandoffTransport, TransportError,
};
use crate::model::{
    agent_session_ref, build_transfer_identity, can_transition_status, create_record,
    now_iso_chrono, CreateRecordInput, ExecutionAgent, ExecutionError, ExecutionObservation,
    ExecutionPrompt, ExecutionTarget, HandoffExecution, HandoffPayload, HandoffRecord,
    HandoffRelationship, HandoffStatus, HandoffStrategy, LineageKind, TransferIdentityInput,
    MAX_PAYLOAD_REFS, PayloadRef, utf16_len,
};
use crate::state::{load_state, update_state, StateError};

fn now_iso(now_ms: Option<i64>) -> String {
    now_ms
        .map(crate::model::iso_now_ms)
        .unwrap_or_else(now_iso_chrono)
}

fn find_pane<'a>(snapshot: &'a SessionSnapshot, pane_id: &str) -> Option<&'a PaneInfo> {
    snapshot.panes.iter().find(|p| p.pane_id == pane_id)
}

/// The pane that "owns" a record's agent context: the executed target
/// when present, else the recorded source pane. Used to find the
/// delegating/reporting agent for lineage operations.
pub fn agent_pane_id_of(record: &HandoffRecord) -> String {
    record
        .execution
        .as_ref()
        .and_then(|e| e.target.as_ref())
        .map(|t| t.pane_id.clone())
        .unwrap_or_else(|| record.transfer.pane_id.clone())
}

/// Result kind for a merge-back: a `fork` child reports via `merge_back`;
/// a `subagent_spawn` child (or any other linked child) via
/// `subagent_result`. Unlinked records have no parent to report to.
pub fn result_kind_for(child: &HandoffRecord) -> LineageKind {
    match child
        .relationship
        .as_ref()
        .map(|r| r.kind)
    {
        Some(LineageKind::Fork) => LineageKind::MergeBack,
        _ => LineageKind::SubagentResult,
    }
}

fn require_record<'a>(
    state: &'a crate::state::HandoffsState,
    id: &str,
) -> Result<&'a HandoffRecord, HandoffExecError> {
    state
        .handoffs
        .get(id)
        .ok_or_else(|| HandoffExecError::new(format!("handoff not found: {id}"), "handoff_not_found"))
}

fn snapshot_or_unreachable(
    transport: &dyn HandoffTransport,
) -> Result<SessionSnapshot, HandoffExecError> {
    transport.snapshot().map_err(|e| {
        HandoffExecError::new(
            format!("herdr session unreachable: {}", e.message),
            "session_unreachable",
        )
    })
}

// --- delegate (subagent_spawn) ----------------------------------------------------

#[derive(Debug)]
pub struct DelegateInput {
    /// Parent/delegator record id.
    pub parent_id: String,
    pub payload: HandoffPayload,
    pub strategy: Option<HandoffStrategy>,
    /// Free-text note stored on the relationship link.
    pub relationship_note: Option<String>,
    /// When false, only the child record is created (no execution).
    pub execute: Option<bool>,
    /// Preview only: build the record, persist and execute nothing.
    pub dry_run: Option<bool>,
    /// Flags forwarded to `execute_handoff` when `execute` is not false.
    pub execute_flags: ExecuteFlags,
}

pub struct DelegateDeps<'a> {
    pub transport: &'a dyn HandoffTransport,
    pub session_key: Option<String>,
    pub now_ms: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct DelegateResult {
    pub record: HandoffRecord,
    pub parent: HandoffRecord,
    /// Present when execution ran.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecuteResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dry_run: Option<bool>,
}

/// Create + optionally execute a `subagent_spawn` child record.
///
/// The child's transfer identity is the DELEGATING agent's pane (the
/// parent record's executed target, falling back to its source pane) —
/// resolved live from the snapshot, never from stale ids. Delegation is
/// same-session only in v1: the parent record must belong to the
/// caller's session namespace and must not be a remote execution.
pub fn delegate_handoff(
    input: &DelegateInput,
    deps: &DelegateDeps,
) -> Result<DelegateResult, HandoffExecError> {
    let state = load_state().map_err(state_to_exec)?;
    let parent = require_record(&state, &input.parent_id)?.clone();
    if parent
        .execution
        .as_ref()
        .and_then(|e| e.remote.as_ref())
        .is_some()
    {
        return Err(HandoffExecError::new(
            format!(
                "handoff {} is a remote execution; cross-session delegation is not supported in v1",
                input.parent_id
            ),
            "unsupported_lineage",
        )
        .with_extra(json!({ "parent_id": input.parent_id })));
    }
    if let Some(key) = &deps.session_key {
        if parent.transfer.session_key != *key {
            return Err(HandoffExecError::new(
                format!(
                    "handoff {} belongs to a different herdr session; delegation is same-session only in v1",
                    input.parent_id
                ),
                "other_session",
            )
            .with_extra(json!({ "parent_id": input.parent_id })));
        }
    }

    let snapshot = snapshot_or_unreachable(deps.transport)?;

    let delegator_pane_id = agent_pane_id_of(&parent);
    let Some(pane) = find_pane(&snapshot, &delegator_pane_id) else {
        return Err(HandoffExecError::new(
            format!(
                "delegating pane {delegator_pane_id} (handoff {}) not found in session snapshot",
                input.parent_id
            ),
            "delegator_missing",
        )
        .with_extra(json!({
            "pane_id": delegator_pane_id,
            "parent_id": input.parent_id,
        })));
    };
    let agent = snapshot.agents.get(&delegator_pane_id);

    let relationship = HandoffRelationship {
        kind: LineageKind::SubagentSpawn,
        parent_id: parent.id.clone(),
        note: input.relationship_note.clone(),
    };
    let record = create_record(CreateRecordInput {
        transfer: build_transfer_identity(TransferIdentityInput {
            host: parent.transfer.host.clone(),
            herdr_session: parent.transfer.herdr_session.clone(),
            session_key: deps
                .session_key
                .clone()
                .unwrap_or_else(|| parent.transfer.session_key.clone()),
            pane,
            agent,
        }),
        strategy: input.strategy.unwrap_or(HandoffStrategy::PortableContext),
        target: None,
        payload: input.payload.clone(),
        relationship: Some(relationship),
        now_ms: deps.now_ms,
    });

    if input.dry_run == Some(true) {
        return Ok(DelegateResult {
            record,
            parent,
            execution: None,
            dry_run: Some(true),
        });
    }

    let record_id = record.id.clone();
    let parent_id = input.parent_id.clone();
    update_state(|s| {
        // Re-check inside the lock: the parent must still exist.
        require_record(s, &parent_id)?;
        s.handoffs.insert(record_id.clone(), record.clone());
        Ok::<(), StateError>(())
    })
    .map_err(state_to_exec)?;

    if input.execute == Some(false) {
        return Ok(DelegateResult {
            record,
            parent,
            execution: None,
            dry_run: None,
        });
    }
    let execution = execute_handoff(
        &record.id,
        &input.execute_flags,
        &ExecuteDeps {
            transport: deps.transport,
            session_key: deps.session_key.clone(),
            now_ms: deps.now_ms,
            remote: None,
        },
    )?;
    let fresh = load_state()
        .map_err(state_to_exec)?
        .handoffs
        .get(&record.id)
        .cloned()
        .unwrap_or(record);
    Ok(DelegateResult {
        record: fresh,
        parent,
        execution: Some(execution),
        dry_run: None,
    })
}

// --- merge-back (subagent_result / merge_back) ------------------------------------

#[derive(Debug)]
pub struct MergeBackInput {
    /// Child record id whose outcome is reported back.
    pub child_id: String,
    pub payload: HandoffPayload,
    pub relationship_note: Option<String>,
    pub wait_ms: Option<u64>,
    /// When false, only the result record is created (no delivery).
    pub execute: Option<bool>,
    /// Preview only: build the record + prompt, persist and deliver nothing.
    pub dry_run: Option<bool>,
}

pub struct MergeBackDeps<'a> {
    pub transport: &'a dyn HandoffTransport,
    pub session_key: Option<String>,
    pub now_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeBackOutcome {
    Delivered,
    Done,
    DryRun,
    Failed,
    Recorded,
}

#[derive(Debug, Serialize)]
pub struct MergeBackResult {
    pub record: HandoffRecord,
    pub child: HandoffRecord,
    pub parent: HandoffRecord,
    pub outcome: MergeBackOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ExecutionError>,
}

/// Build the first-prompt text for a result delivery. References stay
/// references; the receiving (parent) agent resolves them on demand.
pub fn build_result_prompt(
    record: &HandoffRecord,
    child: &HandoffRecord,
    parent: &HandoffRecord,
) -> String {
    let child_pane = child
        .execution
        .as_ref()
        .and_then(|e| e.target.as_ref())
        .map(|t| t.pane_id.clone())
        .unwrap_or_else(|| child.transfer.pane_id.clone());
    let child_ws = child
        .execution
        .as_ref()
        .and_then(|e| e.target.as_ref())
        .and_then(|t| t.workspace_id.clone())
        .or_else(|| child.transfer.workspace_id.clone())
        .unwrap_or_else(|| "?".to_string());
    let mut lines: Vec<String> = vec![
        format!("[herdr handoff {}]", record.id),
        format!(
            "Subagent result for handoff {} (relationship: {}).",
            child.id,
            record
                .relationship
                .as_ref()
                .map(|r| r.kind.as_str())
                .unwrap_or("result")
        ),
        format!(
            "The delegated work executed on pane={child_pane} workspace={child_ws} cwd={}; its outcome is reported below.",
            child.transfer.cwd.as_deref().unwrap_or("?")
        ),
        format!(
            "Parent context: handoff {} on pane={}.",
            parent.id,
            agent_pane_id_of(parent)
        ),
        String::new(),
        "References (resolve via the owning plugin's public CLI for full detail):".to_string(),
    ];
    if record.payload.refs.is_empty() {
        lines.push("- (none)".to_string());
    } else {
        for r in &record.payload.refs {
            lines.push(describe_result_ref(r));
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
            "Result excerpt (source: {}{}):",
            excerpt.source.as_str(),
            if excerpt.truncated { ", truncated" } else { "" }
        ));
        lines.push(excerpt.text.clone());
    }
    lines.push(String::new());
    lines.push(
        "This is a result report, not a new task assignment. Judge the child's outcome from the references above; do not assume success — the child record's status is the observed verdict.".to_string(),
    );
    format!("{}\n", lines.join("\n"))
}

fn describe_result_ref(r: &PayloadRef) -> String {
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

/// Create + deliver a result record back to the delegating agent.
///
/// The result record's `relationship.parent_id` is the CHILD record it
/// reports on; the delivery target is resolved through the child's own
/// `relationship.parent_id` (the delegator). Delivery is `agent.prompt`
/// to the parent agent's existing pane — `agent.start` is never called
/// on a pane that already runs an agent.
pub fn merge_back_handoff(
    input: &MergeBackInput,
    deps: &MergeBackDeps,
) -> Result<MergeBackResult, HandoffExecError> {
    let now_ms = deps.now_ms;

    let state = load_state().map_err(state_to_exec)?;
    let child = require_record(&state, &input.child_id)?.clone();
    if child
        .execution
        .as_ref()
        .and_then(|e| e.remote.as_ref())
        .is_some()
    {
        return Err(HandoffExecError::new(
            format!(
                "handoff {} is a remote execution; merge-back is same-session only in v1",
                input.child_id
            ),
            "unsupported_lineage",
        )
        .with_extra(json!({ "child_id": input.child_id })));
    }
    let Some(grandparent_id) = child
        .relationship
        .as_ref()
        .map(|r| r.parent_id.clone())
    else {
        return Err(HandoffExecError::new(
            format!(
                "handoff {} has no lineage parent; nothing to report back to",
                input.child_id
            ),
            "no_parent",
        )
        .with_extra(json!({ "child_id": input.child_id })));
    };
    let parent = require_record(&state, &grandparent_id)?.clone();
    if parent
        .execution
        .as_ref()
        .and_then(|e| e.remote.as_ref())
        .is_some()
    {
        return Err(HandoffExecError::new(
            format!(
                "parent handoff {grandparent_id} is a remote execution; merge-back is same-session only in v1"
            ),
            "unsupported_lineage",
        )
        .with_extra(json!({ "parent_id": grandparent_id })));
    }
    if let Some(key) = &deps.session_key {
        if child.transfer.session_key != *key {
            return Err(HandoffExecError::new(
                format!(
                    "handoff {} belongs to a different herdr session; merge-back is same-session only in v1",
                    input.child_id
                ),
                "other_session",
            )
            .with_extra(json!({ "child_id": input.child_id })));
        }
    }
    let child_pane_id = child
        .execution
        .as_ref()
        .and_then(|e| e.target.as_ref())
        .map(|t| t.pane_id.clone())
        .unwrap_or_else(|| child.transfer.pane_id.clone());
    if child
        .execution
        .as_ref()
        .and_then(|e| e.target.as_ref())
        .is_none()
    {
        return Err(HandoffExecError::new(
            format!(
                "handoff {} was never executed; there is no child agent outcome to report",
                input.child_id
            ),
            "child_not_executed",
        )
        .with_extra(json!({ "child_id": input.child_id })));
    }
    let parent_pane_id = agent_pane_id_of(&parent);

    let snapshot = snapshot_or_unreachable(deps.transport)?;

    // The reporting side (child pane) must still exist — its identity is
    // the result record's transfer. A gone child pane is reported, not
    // fabricated: the record can still be created but delivery of the
    // *report* only needs the parent pane.
    let child_pane = find_pane(&snapshot, &child_pane_id);
    let Some(parent_pane) = find_pane(&snapshot, &parent_pane_id) else {
        return Err(HandoffExecError::new(
            format!(
                "parent agent pane {parent_pane_id} (handoff {grandparent_id}) not found in session snapshot"
            ),
            "parent_missing",
        )
        .with_extra(json!({
            "pane_id": parent_pane_id,
            "parent_id": grandparent_id,
        })));
    };
    let parent_agent = snapshot.agents.get(&parent_pane_id);
    let parent_busy = parent_agent
        .and_then(|a| a.agent.clone())
        .filter(|a| !a.is_empty());
    let Some(_parent_busy) = parent_busy else {
        return Err(HandoffExecError::new(
            format!(
                "parent pane {parent_pane_id} runs no agent; a result report needs a live delegating agent (use execute for a fresh target)"
            ),
            "parent_agent_missing",
        )
        .with_extra(json!({
            "pane_id": parent_pane_id,
            "parent_id": grandparent_id,
        })));
    };

    // Payload: the child record ref is always included (bounded), then
    // caller-supplied refs. Cap is enforced, never silently exceeded.
    let mut refs: Vec<PayloadRef> = vec![PayloadRef::HandoffRecord {
        plugin: "rebuildup.handoff".to_string(),
        id: child.id.clone(),
    }];
    for r in &input.payload.refs {
        if refs.len() >= MAX_PAYLOAD_REFS {
            break;
        }
        refs.push(r.clone());
    }
    let payload = HandoffPayload {
        refs,
        excerpt: input.payload.excerpt.clone(),
        requirements: input.payload.requirements.clone(),
    };

    let kind = result_kind_for(&child);
    let relationship = HandoffRelationship {
        kind,
        parent_id: child.id.clone(),
        note: input.relationship_note.clone(),
    };

    // Transfer identity: prefer the live child pane; fall back to the
    // recorded child transfer when the pane is gone (reported honestly
    // via transfer_check on later reads).
    let record = if let Some(child_pane) = child_pane {
        let agent = snapshot.agents.get(&child_pane_id);
        create_record(CreateRecordInput {
            transfer: build_transfer_identity(TransferIdentityInput {
                host: child.transfer.host.clone(),
                herdr_session: child.transfer.herdr_session.clone(),
                session_key: deps
                    .session_key
                    .clone()
                    .unwrap_or_else(|| child.transfer.session_key.clone()),
                pane: child_pane,
                agent,
            }),
            strategy: HandoffStrategy::PortableContext,
            target: None,
            payload,
            relationship: Some(relationship),
            now_ms,
        })
    } else {
        create_record(CreateRecordInput {
            transfer: child.transfer.clone(),
            strategy: HandoffStrategy::PortableContext,
            target: None,
            payload,
            relationship: Some(relationship),
            now_ms,
        })
    };

    let prompt_text = build_result_prompt(&record, &child, &parent);

    if input.dry_run == Some(true) {
        return Ok(MergeBackResult {
            record,
            child,
            parent,
            outcome: MergeBackOutcome::DryRun,
            prompt_text: Some(prompt_text),
            error: None,
        });
    }

    if input.execute == Some(false) {
        let record_id = record.id.clone();
        let child_id = input.child_id.clone();
        let grandparent_id2 = grandparent_id.clone();
        update_state(|s| {
            require_record(s, &child_id)?;
            require_record(s, &grandparent_id2)?;
            s.handoffs.insert(record_id.clone(), record.clone());
            Ok::<(), StateError>(())
        })
        .map_err(state_to_exec)?;
        return Ok(MergeBackResult {
            record,
            child,
            parent,
            outcome: MergeBackOutcome::Recorded,
            prompt_text: Some(prompt_text),
            error: None,
        });
    }

    // --- deliver: agent.prompt to the parent's EXISTING agent pane ------------
    let mut execution = HandoffExecution {
        decided_at: now_iso(now_ms),
        strategy_used: crate::model::ExecutionStrategyUsed::PortableContext,
        provider_kind: parent_agent
            .and_then(|a| a.agent.clone())
            .or_else(|| parent.transfer.provider_kind.clone()),
        decision: if kind == LineageKind::MergeBack {
            format!(
                "merge_back: result of fork {} prompted back to parent agent pane {parent_pane_id} (no agent.start — parent agent already running)",
                child.id
            )
        } else {
            format!(
                "subagent_result: outcome of delegated handoff {} prompted back to parent agent pane {parent_pane_id} (no agent.start — parent agent already running)",
                child.id
            )
        },
        resume_args: None,
        target: Some(ExecutionTarget {
            pane_id: parent_pane_id.clone(),
            workspace_id: parent_pane.workspace_id.clone(),
            tab_id: parent_pane.tab_id.clone(),
            created: false,
        }),
        agent: None,
        prompt: None,
        error: None,
        cleaned_up: false,
        observed: None,
        remote: None,
        bundle: None,
        worktree: None,
    };

    macro_rules! fail {
        ($step:expr, $err:expr) => {{
            return merge_back_fail($step, $err, &record, &child, &parent, now_ms);
        }};
    }

    // ready → capture parent agent baseline → prompt → delivered.
    {
        let record_id = record.id.clone();
        let child_id = input.child_id.clone();
        let grandparent_id3 = grandparent_id.clone();
        let exec_for_state = execution.clone();
        update_state(|s| {
            require_record(s, &child_id)?;
            require_record(s, &grandparent_id3)?;
            // Insert the record if absent (it was built but not yet
            // persisted), mirroring TS createRecordRef.
            let r = s
                .handoffs
                .entry(record_id.clone())
                .or_insert_with(|| record.clone());
            r.status = HandoffStatus::Ready;
            r.execution = Some(exec_for_state.clone());
            r.updated_at = now_iso(now_ms);
            Ok::<(), StateError>(())
        })
        .map_err(state_to_exec)?;
    }

    let agent_info: ExecutionAgent = match deps.transport.agent_get(&parent_pane_id) {
        Ok(agent) => {
            let agent_value = as_record_value(&agent);
            let typed: Option<AgentInfo> = serde_json::from_value(agent_value.clone()).ok();
            ExecutionAgent {
                name: agent_value
                    .get("agent")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(String::from)
                    .unwrap_or_else(|| "parent agent".to_string()),
                kind: parent
                    .transfer
                    .provider_kind
                    .clone()
                    .or_else(|| parent_agent.and_then(|a| a.agent.clone()))
                    .unwrap_or_else(|| "unknown".to_string()),
                pane_id: parent_pane_id.clone(),
                agent_session: agent_session_ref(typed.as_ref()),
                state_change_seq: agent_value.get("state_change_seq").and_then(|v| v.as_f64()),
                agent_status: agent_value
                    .get("agent_status")
                    .and_then(|v| v.as_str())
                    .map(String::from),
            }
        }
        Err(e) => fail!("prompt", e),
    };
    execution.agent = Some(agent_info.clone());

    if let Err(e) = deps
        .transport
        .agent_prompt(&parent_pane_id, &prompt_text, None, None)
    {
        fail!("prompt", e);
    }
    execution.prompt = Some(ExecutionPrompt {
        delivered_at: now_iso(now_ms),
        chars: utf16_len(&prompt_text) as f64,
        waited: input.wait_ms.is_some(),
    });

    {
        let record_id = record.id.clone();
        let agent_for_state = agent_info.clone();
        let prompt_for_state = execution.prompt.clone();
        update_state(|s| {
            let Some(r) = s.handoffs.get_mut(&record_id) else {
                return Ok(());
            };
            if can_transition_status(r.status, HandoffStatus::Delivered) {
                r.status = HandoffStatus::Delivered;
            }
            if let Some(exec) = r.execution.as_mut() {
                exec.agent = Some(agent_for_state.clone());
                exec.prompt = prompt_for_state.clone();
                exec.error = None;
            }
            r.updated_at = now_iso(now_ms);
            Ok::<(), StateError>(())
        })
        .map_err(state_to_exec)?;
    }

    // Optional bounded observation → done verdict (same rule as execute).
    if let Some(wait_ms) = input.wait_ms {
        let _ = deps.transport.agent_wait(
            &parent_pane_id,
            &crate::execute::AgentWaitParams {
                until: Some(vec![
                    "idle".to_string(),
                    "done".to_string(),
                    "blocked".to_string(),
                ]),
                timeout_ms: Some(wait_ms),
            },
            Some(wait_ms + 30_000),
        );
        let current = load_state()
            .ok()
            .and_then(|s| s.handoffs.get(&record.id).cloned());
        if current
            .as_ref()
            .map(|c| c.status == HandoffStatus::Delivered)
            .unwrap_or(false)
        {
            // Observe the parent pane once.
            match deps.transport.agent_get(&parent_pane_id) {
                Ok(agent) => {
                    let agent_value = as_record_value(&agent);
                    let obs = ExecutionObservation {
                        agent_status: agent_value
                            .get("agent_status")
                            .and_then(|v| v.as_str())
                            .map(String::from),
                        pane_present: Some(true),
                        checked_at: now_iso(now_ms),
                    };
                    let live_seq = agent_value.get("state_change_seq").and_then(|v| v.as_f64());
                    let baseline = agent_info.state_change_seq;
                    let record_id = record.id.clone();
                    update_state(|s| {
                        let Some(r) = s.handoffs.get_mut(&record_id) else {
                            return Ok(());
                        };
                        if let Some(exec) = r.execution.as_mut() {
                            exec.observed = Some(obs.clone());
                        }
                        if r.status == HandoffStatus::Delivered
                            && is_done_observation(
                                obs.agent_status.as_deref(),
                                live_seq,
                                baseline,
                            )
                        {
                            r.status = HandoffStatus::Done;
                        }
                        r.updated_at = now_iso(now_ms);
                        Ok::<(), StateError>(())
                    })
                    .map_err(state_to_exec)?;
                }
                Err(_) => {
                    let obs = ExecutionObservation {
                        agent_status: None,
                        pane_present: None,
                        checked_at: now_iso(now_ms),
                    };
                    let record_id = record.id.clone();
                    update_state(|s| {
                        let Some(r) = s.handoffs.get_mut(&record_id) else {
                            return Ok(());
                        };
                        if let Some(exec) = r.execution.as_mut() {
                            exec.observed = Some(obs.clone());
                        }
                        r.updated_at = now_iso(now_ms);
                        Ok::<(), StateError>(())
                    })
                    .map_err(state_to_exec)?;
                }
            }
        }
    }

    let final_record = load_state()
        .map_err(state_to_exec)?
        .handoffs
        .get(&record.id)
        .cloned()
        .unwrap_or(record);
    let outcome = match final_record.status {
        HandoffStatus::Done => MergeBackOutcome::Done,
        HandoffStatus::Delivered => MergeBackOutcome::Delivered,
        HandoffStatus::Failed => MergeBackOutcome::Failed,
        _ => MergeBackOutcome::Recorded,
    };
    Ok(MergeBackResult {
        record: final_record,
        child,
        parent,
        outcome,
        prompt_text: None,
        error: None,
    })
}

fn as_record_value(value: &Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        json!({})
    }
}

/// Post-failure path for merge-back: persist `failed` + structured error.
fn merge_back_fail(
    step: &str,
    err: TransportError,
    record: &HandoffRecord,
    child: &HandoffRecord,
    parent: &HandoffRecord,
    now_ms: Option<i64>,
) -> Result<MergeBackResult, HandoffExecError> {
    let exec_error = ExecutionError {
        step: step.to_string(),
        message: err.message.clone(),
        at: now_iso(now_ms),
    };
    let record_id = record.id.clone();
    update_state(|s| {
        let Some(r) = s.handoffs.get_mut(&record_id) else {
            return Ok(());
        };
        if let Some(exec) = r.execution.as_mut() {
            exec.error = Some(exec_error.clone());
        }
        if r.status == HandoffStatus::Pending || r.status == HandoffStatus::Ready {
            r.status = HandoffStatus::Failed;
        }
        r.updated_at = now_iso(now_ms);
        Ok::<(), StateError>(())
    })
    .map_err(state_to_exec)?;
    let fresh = load_state()
        .map_err(state_to_exec)?
        .handoffs
        .get(&record_id)
        .cloned()
        .unwrap_or_else(|| record.clone());
    Ok(MergeBackResult {
        record: fresh,
        child: child.clone(),
        parent: parent.clone(),
        outcome: MergeBackOutcome::Failed,
        prompt_text: None,
        error: Some(exec_error),
    })
}

fn state_to_exec(e: StateError) -> HandoffExecError {
    match e {
        StateError::Handoff(h) => h,
        StateError::Other(m) => HandoffExecError::new(m, "state_error"),
    }
}
