//! Event-hook entrypoint for rebuildup.automations (#146) — Rust port
//! of `src/hook.ts`.
//!
//! herdr invokes this command once per `[[events]]` manifest hook with
//! HERDR_PLUGIN_EVENT and HERDR_PLUGIN_EVENT_JSON set. The hook does NO
//! socket work and NO delivery — it must stay fast and must never
//! affect herdr (ADR-0002):
//!
//! - Every recognized lifecycle event is appended to the session
//!   registry's `pending_events` marks (capped; overflow counted).
//! - `pane.agent_status_changed` additionally folds the observed
//!   `agent_status` into the latest delivered run targeting that pane.
//!
//! Marks drain lazily: the next `tick` evaluates `event` schedules
//! against them and delivers through the same run path as clock fires.

use serde_json::Value;

use crate::events::{canonical_event_name, event_dimensions};
use crate::model::PendingEventMark;
use crate::registry::{observe_run_agent_status, record_pending_events};
use crate::state::{session_key_for, session_registry, update_state};

/// Returns the process exit code (0 success / 1 failure).
pub fn run(args: &[String]) -> i32 {
    let _ = args;
    match main_hook() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("automations hook failed: {}", e);
            1
        }
    }
}

fn main_hook() -> Result<(), String> {
    let Some(raw) = std::env::var("HERDR_PLUGIN_EVENT_JSON").ok() else {
        return Ok(());
    };
    if raw.is_empty() {
        return Ok(());
    }
    let envelope: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(()),
    };
    // HERDR_PLUGIN_EVENT carries the dotted hook name; the JSON envelope
    // serializes EventKind snake_case and EventData `type` likewise.
    // Accept either form.
    let env_event = std::env::var("HERDR_PLUGIN_EVENT").ok();
    let name = canonical_event_name(env_event.as_deref())
        .or_else(|| canonical_event_name(envelope.get("event").and_then(|v| v.as_str())))
        .or_else(|| {
            canonical_event_name(
                envelope
                    .get("data")
                    .and_then(|d| d.get("type"))
                    .and_then(|v| v.as_str()),
            )
        });
    let Some(name) = name else {
        return Ok(());
    };
    let data = envelope
        .get("data")
        .filter(|d| d.is_object())
        .cloned()
        .unwrap_or(Value::Null);
    let data = if data.is_object() { data } else { Value::Object(serde_json::Map::new()) };

    let session_key = session_key_for(None, None)
        .map_err(|e| format!("session key resolution failed: {}", e.message))?;
    let received_at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mark = PendingEventMark {
        event: name.to_string(),
        received_at,
        data: data.clone(),
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let pane_id = event_dimensions(&data).pane_id;
    let agent_status = data.get("agent_status").and_then(|v| v.as_str()).map(String::from);

    update_state(|state| {
        let registry = session_registry(state, &session_key);
        record_pending_events(registry, vec![mark]);
        if name == "pane.agent_status_changed" {
            if let (Some(pid), Some(status)) = (pane_id.clone(), agent_status.clone()) {
                observe_run_agent_status(registry, &pid, &status, now_ms);
            }
        }
        Ok::<(), crate::state::StateError>(())
    })
    .map_err(|e| e.to_string())
}
