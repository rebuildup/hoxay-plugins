//! Event-hook entrypoint for rebuildup.checkpoints — Rust port of
//! `plugins/checkpoints/src/hook.ts`. herdr invokes `checkpoints hook`
//! with HERDR_PLUGIN_EVENT and HERDR_PLUGIN_EVENT_JSON set.
//!
//! - `pane.agent_status_changed`: fold the transition into the
//!   per-session auto-capture map — a `working → idle|done` edge records
//!   a capture-pending mark (generation-guarded by `state_change_seq` +
//!   `agent_session`). The hook performs **no git work**: the real
//!   capture runs lazily on the next CLI invocation (ADR-0002).
//! - `pane.closed`: drop the pane's auto-capture bookkeeping.
//!
//! Contract: exits 0 on success; failures are logged to stderr and
//! surfaced in the plugin command log — they must never affect herdr
//! itself, and the hook must stay fast (one `session.snapshot` request,
//! no subprocesses).

use hoxay_herdr_client::commands::{self, CallOptions};
use hoxay_herdr_client::snapshot::AgentInfo;
use serde_json::Value;

use crate::auto::{clear_pane_auto, record_agent_status};
use crate::state::{auto_session_entries, session_key_for, update_state};

struct EventEnvelope {
    event: Option<String>,
    pane_id: Option<String>,
}

fn parse_envelope(raw: &str) -> Option<EventEnvelope> {
    let parsed: Value = serde_json::from_str(raw).ok()?;
    let data = parsed.get("data");
    Some(EventEnvelope {
        event: parsed
            .get("event")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        pane_id: data
            .and_then(|d| d.get("pane_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
    })
}

// HERDR_PLUGIN_EVENT carries the dotted hook name ("pane.closed"); the
// JSON envelope serializes EventKind in snake_case ("pane_closed").
// Accept both (same normalization as rebuildup.inbox).
fn event_name(envelope: &EventEnvelope) -> String {
    if let Ok(env) = std::env::var("HERDR_PLUGIN_EVENT") {
        if !env.is_empty() {
            return env;
        }
    }
    match envelope.event.as_deref() {
        Some("pane_closed") => "pane.closed".to_string(),
        Some("pane_agent_status_changed") => "pane.agent_status_changed".to_string(),
        other => other.unwrap_or("").to_string(),
    }
}

fn run_hook() -> Result<(), String> {
    let Some(raw) = std::env::var("HERDR_PLUGIN_EVENT_JSON")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        return Ok(());
    };
    let Some(envelope) = parse_envelope(&raw) else {
        return Ok(());
    };
    let Some(pane_id) = envelope.pane_id.clone() else {
        return Ok(());
    };
    let name = event_name(&envelope);
    if name != "pane.agent_status_changed" && name != "pane.closed" {
        return Ok(());
    }

    let session_key = session_key_for(None, None)
        .map_err(|e| format!("session key resolution failed: {e}"))?;

    if name == "pane.closed" {
        update_state(|state| {
            if let Some(sessions) = state.auto.as_mut() {
                if let Some(entries) = sessions.get_mut(&session_key) {
                    clear_pane_auto(entries, &pane_id);
                }
            }
        })
        .map_err(|e| e.to_string())?;
        return Ok(());
    }

    // Re-read the snapshot for generation signals: the hook payload
    // carries only pane_id + agent_status (verified herdr 0.9.5).
    // An unreachable session must not fail the hook — the mark is simply
    // not recorded this time.
    let snapshot = match commands::session_snapshot(&CallOptions::default()) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            eprintln!("checkpoints hook: snapshot unavailable, skipping: {err}");
            return Ok(());
        }
    };
    let agent: Option<&AgentInfo> = snapshot.agents.get(&pane_id);

    let now = chrono::Utc::now();
    update_state(|state| {
        record_agent_status(auto_session_entries(state, &session_key), &pane_id, agent, now);
    })
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// `checkpoints hook` entrypoint; exits 0 on success, 1 on failure.
pub fn run(_args: &[String]) -> i32 {
    match run_hook() {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("checkpoints hook failed: {err}");
            1
        }
    }
}
