//! Event-hook entrypoint for rebuildup.projects (#180) — Rust port of
//! `plugins/projects/src/hook.ts`.
//!
//! herdr invokes this command once per `[[events]]` manifest hook with
//! HERDR_PLUGIN_EVENT and HERDR_PLUGIN_EVENT_JSON set.
//!
//! v1 subscribes ONLY `worktree.created`: the hook appends a
//! `PendingTriggerMark` to `state.json` and does NO socket work, NO
//! git, NO script execution — it must stay fast and must never affect
//! herdr (ADR-0002, same contract as plugins/automations and
//! plugins/checkpoints):
//!
//! - `worktree.created` (`worktree_created` on the wire) with a
//!   resolvable `worktree.path` → one pending mark keyed by
//!   event+session socket+worktree path (duplicate deliveries collapse).
//! - Missing/invalid payloads and every other event name → exit 0,
//!   nothing recorded.
//!
//! Marks drain lazily inside the next `scripts`-family CLI call
//! (`scripts tick|run|stop|results|logs`) via `drain_worktree_triggers`.

use hoxay_herdr_client::target::{resolve_socket_path, ResolveTargetOptions};
use serde_json::Value;

use crate::state::update_state;
use crate::triggers::{build_trigger_mark, record_trigger_mark};

pub fn run_hook() -> i32 {
    let raw = match std::env::var("HERDR_PLUGIN_EVENT_JSON") {
        Ok(r) if !r.is_empty() => r,
        _ => return 0,
    };
    let envelope: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return 0,
    };

    // HERDR_PLUGIN_EVENT carries the dotted hook name; the JSON
    // envelope serializes EventKind snake_case (`worktree_created`) and
    // EventData `type` likewise. Accept either form.
    let env_event = std::env::var("HERDR_PLUGIN_EVENT").ok();
    let envelope_event = envelope.get("event").and_then(Value::as_str);
    let data_type = envelope
        .get("data")
        .and_then(|d| d.get("type"))
        .and_then(Value::as_str);
    let name = crate::triggers::canonical_trigger_event_name(env_event.as_deref())
        .or_else(|| crate::triggers::canonical_trigger_event_name(envelope_event))
        .or_else(|| crate::triggers::canonical_trigger_event_name(data_type));
    let Some(name) = name else { return 0 };

    let data_map = match envelope.get("data").and_then(Value::as_object) {
        Some(m) => m.clone(),
        None => Default::default(),
    };
    // The socket of the EMITTING session — plugin hook env carries
    // HERDR_SOCKET_PATH/HERDR_SESSION.
    let socket_path = match resolve_socket_path(&ResolveTargetOptions::default()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("projects hook failed: {e}");
            return 1;
        }
    };
    let Some(mark) = build_trigger_mark(name, &data_map, &socket_path, None) else {
        return 0;
    };

    match update_state(|state| {
        record_trigger_mark(state, mark);
    }) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("projects hook failed: {e}");
            1
        }
    }
}
