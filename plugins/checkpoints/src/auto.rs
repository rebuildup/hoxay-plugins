//! Auto-capture (work-unit checkpoints) for rebuildup.checkpoints —
//! Issue #74 / parent #4 T3. Rust port of `plugins/checkpoints/src/auto.ts`.
//!
//! herdr's `agent_status` is coarser than an upstream T3 Code turn
//! boundary (no per-message signal exists), so what this produces is a
//! **work-unit checkpoint**: one hidden-ref capture per observed
//! working→idle/done transition, drained lazily.
//!
//! Two halves, both daemon-free (ADR-0002):
//!
//! - Hook side (`record_agent_status`): the `pane.agent_status_changed`
//!   event hook only writes a capture-pending mark into plugin state —
//!   no git, no socket writes beyond one `session.snapshot`. Fast and
//!   non-blocking by contract.
//! - Drain side (`drain_pending_captures`): the next CLI invocation
//!   resolves each pending mark against a fresh snapshot, re-checks the
//!   generation guard (`state_change_seq` + `agent_session`, same
//!   convention as rebuildup.inbox), and runs the real
//!   `capture_checkpoint` for marks that still match. Stale marks are
//!   dropped, never captured under a wrong generation.
//!
//! `pane.closed` drops the pane's marks so a reused pane id cannot
//! inherit pending captures.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hoxay_herdr_client::commands::{self, CallOptions};
use hoxay_herdr_client::snapshot::{AgentInfo, PaneInfo};
use indexmap::IndexMap;
use serde_json::Value;

use crate::capture::{capture_checkpoint, resolve_checkpoint_repo, DomainError};
use crate::state::{
    auto_session_entries, load_state, session_key_for, update_state, AgentSessionRef,
    AutoCapturePending, CheckpointEntry, PaneAutoState, PLUGIN_ID,
};

/// Statuses that end a work unit and therefore pend a capture.
const SETTLE_STATUSES: [&str; 2] = ["idle", "done"];
/// A return to active work invalidates any outstanding pending mark.
const ACTIVE_STATUSES: [&str; 1] = ["working"];

// --- Generation guard (mirrors plugins/inbox/src/model.rs semantics) ---

pub fn agent_session_ref(agent: Option<&AgentInfo>) -> Option<AgentSessionRef> {
    let session = agent.and_then(|a| a.agent_session.as_ref())?;
    let mut r#ref = AgentSessionRef::default();
    if let Some(agent) = &session.agent {
        r#ref.agent = Some(agent.clone());
    }
    if let Some(kind) = &session.kind {
        r#ref.kind = Some(kind.clone());
    }
    if let Some(value) = &session.value {
        r#ref.value = Some(value.clone());
    }
    if r#ref.agent.is_some() || r#ref.kind.is_some() || r#ref.value.is_some() {
        Some(r#ref)
    } else {
        None
    }
}

fn same_agent_session(
    recorded: Option<&AgentSessionRef>,
    current: Option<&AgentSessionRef>,
) -> bool {
    // A mark recorded without a fingerprint matches only while the pane
    // still has none — an agent session appearing later is a generation
    // change (same rule as inbox organize marks).
    let Some(recorded) = recorded else {
        return current.is_none();
    };
    // A recorded fingerprint that temporarily disappears is not treated
    // as a mismatch; state_change_seq still guards real generation
    // advances.
    let Some(current) = current else {
        return true;
    };
    recorded.agent == current.agent && recorded.value == current.value
}

fn seq_of(agent: Option<&AgentInfo>) -> Option<f64> {
    agent.and_then(|a| a.state_change_seq)
}

///
/// True when the live agent still belongs to the generation the pending
/// mark was recorded against. A `state_change_seq` advance means the
/// agent did something after the settle transition — the pending mark is
/// stale and must not be captured. When either side lacks a seq the
/// agent_session fingerprint alone decides.
pub fn pending_matches_generation(
    pending: &AutoCapturePending,
    agent: Option<&AgentInfo>,
) -> bool {
    let Some(agent) = agent else {
        return false;
    };
    let live_seq = seq_of(Some(agent));
    if let (Some(pending_seq), Some(live_seq)) = (pending.seq, live_seq) {
        if live_seq != pending_seq {
            return false;
        }
    }
    same_agent_session(
        pending.agent_session.as_ref(),
        agent_session_ref(Some(agent)).as_ref(),
    )
}

// --- Hook side ------------------------------------------------------------

pub struct StatusTransitionResult {
    /// True when this delivery created/replaced a capture-pending mark.
    pub pending: bool,
    /// The agent_status the hook acted on (may differ from the event's).
    pub status: Option<String>,
}

///
/// Fold one `pane.agent_status_changed` delivery into the per-session
/// auto-capture map. Called inside `update_state` by the hook; must stay
/// synchronous and free of I/O.
///
/// Transition rule: only an observed `working → idle|done` edge pends a
/// capture — the first status ever seen for a pane cannot prove the pane
/// was working, so it never pends (no fabricated work units). A return
/// to `working` clears any outstanding mark: the previous work unit is
/// superseded by new activity, and the next settle will re-pend.
pub fn record_agent_status(
    entries: &mut IndexMap<String, PaneAutoState>,
    pane_id: &str,
    agent: Option<&AgentInfo>,
    now: DateTime<Utc>,
) -> StatusTransitionResult {
    let status = agent.and_then(|a| a.agent_status.clone());
    let Some(status) = status else {
        return StatusTransitionResult {
            pending: false,
            status: None,
        };
    };

    let pane_state = entries
        .entry(pane_id.to_string())
        .or_insert_with(PaneAutoState::default);
    let previous = pane_state.last_status.clone();
    pane_state.last_status = Some(status.clone());

    if SETTLE_STATUSES.contains(&status.as_str()) && previous.as_deref() == Some("working") {
        pane_state.pending = Some(AutoCapturePending {
            status: status.clone(),
            seq: seq_of(agent),
            agent_session: agent_session_ref(agent),
            recorded_at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            extra: Default::default(),
        });
        return StatusTransitionResult {
            pending: true,
            status: Some(status),
        };
    }
    if ACTIVE_STATUSES.contains(&status.as_str()) {
        pane_state.pending = None;
    }
    StatusTransitionResult {
        pending: false,
        status: Some(status),
    }
}

/// `pane.closed`: drop all auto-capture bookkeeping for the pane.
pub fn clear_pane_auto(entries: &mut IndexMap<String, PaneAutoState>, pane_id: &str) {
    entries.shift_remove(pane_id);
}

// --- Drain side -----------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct AutoCaptureSkipped {
    pub pane_id: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct AutoCaptureReport {
    /// Checkpoint ids produced by this drain, in capture order.
    pub captured: Vec<String>,
    /// Pending marks evaluated and dropped without a capture.
    pub skipped: Vec<AutoCaptureSkipped>,
    /// True when the herdr snapshot was unreachable; marks stay pending.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_unreachable: Option<bool>,
}

struct DrainWorkItem {
    pane_id: String,
    cwd: String,
}

fn pane_cwd(pane: &PaneInfo, agent: Option<&AgentInfo>) -> Option<String> {
    pane.cwd
        .clone()
        .or_else(|| {
            pane.extra
                .get("foreground_cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| agent.and_then(|a| a.cwd.clone()))
        .or_else(|| agent.and_then(|a| a.foreground_cwd.clone()))
        .filter(|c| !c.is_empty())
}

///
/// Drain capture-pending marks for one herdr session. Safe to call from
/// every CLI command: it is a no-op (one state read) when nothing is
/// pending, leaves marks untouched when the session is unreachable, and
/// never throws for per-pane capture failures — those are reported in
/// `skipped` and the pending mark is dropped (auto-capture is
/// best-effort; `create` remains the explicit path).
pub fn drain_pending_captures(
    options: &CallOptions,
    timeout_ms: Option<u64>,
) -> Result<AutoCaptureReport, DrainError> {
    let mut report = AutoCaptureReport::default();
    let session_key = session_key_for(options.session.as_deref(), options.socket_path.as_deref())
        .map_err(DrainError::Target)?;

    // Phase 0: is anything pending for this session?
    let pending_ids: Option<Vec<String>> = {
        let state = load_state().map_err(DrainError::State)?;
        state.auto.as_ref().and_then(|sessions| {
            sessions.get(&session_key).and_then(|entries| {
                let ids: Vec<String> = entries
                    .iter()
                    .filter(|(_, e)| e.pending.is_some())
                    .map(|(id, _)| id.clone())
                    .collect();
                if ids.is_empty() {
                    None
                } else {
                    Some(ids)
                }
            })
        })
    };
    let Some(pending_ids) = pending_ids else {
        return Ok(report);
    };

    let call_options = CallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: timeout_ms.or(options.timeout_ms),
        mutation: false,
    };

    let snapshot = match commands::session_snapshot(&call_options) {
        Ok(snapshot) => snapshot,
        Err(_) => {
            report.session_unreachable = Some(true);
            return Ok(report);
        }
    };

    let agents = &snapshot.agents;
    let panes = &snapshot.panes;
    let mut work: Vec<DrainWorkItem> = Vec::new();

    // Phase 1 (locked): classify every pending mark. Capturable marks
    // have their pending flag cleared up front — a capture failure drops
    // the mark rather than retrying forever (bounded cost per call).
    update_state(|state| {
        let entries = auto_session_entries(state, &session_key);
        for pane_id in &pending_ids {
            let pane_state = entries.get_mut(pane_id);
            let Some(pane_state) = pane_state else { continue };
            let Some(mark) = pane_state.pending.clone() else {
                continue;
            };

            let pane = panes.iter().find(|p| &p.pane_id == pane_id);
            let agent = agents.get(pane_id);
            let (Some(pane), Some(agent)) = (pane, agent) else {
                // Pane or agent generation is gone; the mark can never fire.
                pane_state.pending = None;
                if pane_state.last_status.is_none() {
                    entries.shift_remove(pane_id);
                }
                report.skipped.push(AutoCaptureSkipped {
                    pane_id: pane_id.clone(),
                    reason: "pane_or_agent_gone".to_string(),
                });
                continue;
            };
            if !pending_matches_generation(&mark, Some(agent)) {
                pane_state.pending = None;
                report.skipped.push(AutoCaptureSkipped {
                    pane_id: pane_id.clone(),
                    reason: "stale_generation".to_string(),
                });
                continue;
            }
            let cwd = pane_cwd(pane, Some(agent));
            let Some(cwd) = cwd else {
                pane_state.pending = None;
                report.skipped.push(AutoCaptureSkipped {
                    pane_id: pane_id.clone(),
                    reason: "no_pane_cwd".to_string(),
                });
                continue;
            };
            pane_state.last_status = agent.agent_status.clone();
            pane_state.pending = None;
            work.push(DrainWorkItem {
                pane_id: pane_id.clone(),
                cwd,
            });
        }
    })
    .map_err(DrainError::State)?;

    // Phase 2 (unlocked): real captures. Git work must not hold the
    // state lock.
    let mut captured_entries: Vec<(String, CheckpointEntry)> = Vec::new();
    let git_options = crate::git::GitOptions {
        timeout_ms,
        ..Default::default()
    };
    for item in &work {
        match resolve_checkpoint_repo(&item.cwd, &git_options)
            .and_then(|resolved| {
                capture_checkpoint(
                    &resolved,
                    &crate::capture::CaptureOptions {
                        timeout_ms,
                        kind: Some("auto".to_string()),
                        ..Default::default()
                    },
                )
                .map(|entry| (resolved, entry))
            }) {
            Ok((_resolved, entry)) => {
                report.captured.push(entry.id.clone());
                captured_entries.push((item.pane_id.clone(), entry));
            }
            Err(err) => {
                let reason = match &err {
                    DomainError::Git(e) => e.kind.as_str().to_string(),
                    DomainError::Checkpoint(e) => e.kind.clone(),
                };
                report.skipped.push(AutoCaptureSkipped {
                    pane_id: item.pane_id.clone(),
                    reason,
                });
            }
        }
    }

    if captured_entries.is_empty() {
        return Ok(report);
    }

    // Phase 3 (locked): persist captured entries, then project metadata.
    let repo_counts: BTreeMap<String, usize> = update_state(|state| {
        for (_pane_id, entry) in &captured_entries {
            state
                .checkpoints
                .insert(entry.id.clone(), entry.clone());
        }
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for entry in state.checkpoints.values() {
            *counts.entry(entry.repo_root.clone()).or_insert(0) += 1;
        }
        counts
    })
    .map_err(DrainError::State)?;

    for (pane_id, entry) in &captured_entries {
        let mut tokens: BTreeMap<String, Option<String>> = BTreeMap::new();
        tokens.insert(
            "checkpoint_latest".to_string(),
            Some(entry.id.clone()),
        );
        tokens.insert(
            "checkpoint_count".to_string(),
            Some(
                repo_counts
                    .get(&entry.repo_root)
                    .copied()
                    .unwrap_or(1)
                    .to_string(),
            ),
        );
        let mut meta_options = call_options.clone();
        meta_options.timeout_ms = timeout_ms.or(options.timeout_ms);
        let _ = commands::report_pane_metadata_as(
            pane_id,
            &tokens,
            PLUGIN_ID,
            None,
            &meta_options,
        );
        // Metadata projection is display-only; a failure must not fail
        // the CLI command or lose the captured checkpoint.
    }

    Ok(report)
}

#[derive(Debug)]
pub enum DrainError {
    Target(hoxay_herdr_client::target::TargetResolutionError),
    State(crate::state::StateError),
}

impl std::fmt::Display for DrainError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DrainError::Target(e) => write!(f, "{e}"),
            DrainError::State(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for DrainError {}

/// Report → JSON value for payload embedding (`auto_captures`).
pub fn report_json(report: &AutoCaptureReport) -> Value {
    serde_json::to_value(report).unwrap_or(Value::Null)
}

/// True when the report is non-empty (drives `auto_captures` emission).
pub fn report_is_empty(report: &AutoCaptureReport) -> bool {
    report.captured.is_empty()
        && report.skipped.is_empty()
        && report.session_unreachable != Some(true)
}
