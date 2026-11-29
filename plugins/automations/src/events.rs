//! Event-hook helpers for rebuildup.automations (#146) — Rust port of
//! `src/events.ts`. Pure functions: normalize herdr's wire event names
//! (dotted vs snake_case), extract flat identity dimensions used by
//! `event.filter`, and evaluate filter matches.

use serde_json::Value;

use crate::model::{PendingEventMark, HOOK_EVENT_NAMES};
use std::collections::HashMap;

fn snake_to_dotted(raw: &str) -> Option<&'static str> {
    HOOK_EVENT_NAMES
        .iter()
        .find(|name| name.replace('.', "_") == raw)
        .copied()
}

/// Resolve an event name to its canonical dotted hook name, accepting
/// both wire forms. `None` for anything outside `HOOK_EVENT_NAMES`.
pub fn canonical_event_name(raw: Option<&str>) -> Option<&'static str> {
    let raw = raw?;
    if raw.is_empty() {
        return None;
    }
    if HOOK_EVENT_NAMES.contains(&raw) {
        // SAFETY-free: find the static entry.
        return HOOK_EVENT_NAMES.iter().copied().find(|n| *n == raw);
    }
    snake_to_dotted(raw)
}

/// Flat identity dimensions extracted from an EventData payload.
#[derive(Debug, Clone, Default)]
pub struct EventDimensions {
    pub pane_id: Option<String>,
    pub tab_id: Option<String>,
    pub workspace_id: Option<String>,
    pub agent: Option<String>,
    pub agent_status: Option<String>,
    pub workspace_label: Option<String>,
}

fn is_record(v: &Value) -> bool {
    v.is_object()
}

fn sval<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(|x| x.as_str()).filter(|s| !s.is_empty())
}

fn rec<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).filter(|x| is_record(x))
}

/// Extract filterable dimensions from an event's `data` payload.
/// EventData variants nest identities differently; this merges every
/// known location — first non-empty wins per field.
pub fn event_dimensions(data: &Value) -> EventDimensions {
    let mut dims = EventDimensions::default();
    if !is_record(data) {
        return dims;
    }
    let pane = rec(data, "pane");
    let tab = rec(data, "tab");
    let workspace = rec(data, "workspace");

    dims.pane_id = sval(data, "pane_id")
        .map(String::from)
        .or_else(|| pane.and_then(|p| sval(p, "pane_id")).map(String::from))
        .or_else(|| sval(data, "previous_pane_id").map(String::from));
    dims.tab_id = sval(data, "tab_id")
        .map(String::from)
        .or_else(|| tab.and_then(|t| sval(t, "tab_id")).map(String::from))
        .or_else(|| pane.and_then(|p| sval(p, "tab_id")).map(String::from));
    dims.workspace_id = sval(data, "workspace_id")
        .map(String::from)
        .or_else(|| pane.and_then(|p| sval(p, "workspace_id")).map(String::from))
        .or_else(|| tab.and_then(|t| sval(t, "workspace_id")).map(String::from))
        .or_else(|| workspace.and_then(|w| sval(w, "workspace_id")).map(String::from));
    dims.workspace_label = workspace
        .and_then(|w| sval(w, "label"))
        .or_else(|| sval(data, "label"))
        .map(String::from);
    dims.agent_status = sval(data, "agent_status")
        .or_else(|| pane.and_then(|p| sval(p, "agent_status")))
        .or_else(|| workspace.and_then(|w| sval(w, "agent_status")))
        .map(String::from);
    dims.agent = sval(data, "agent")
        .or_else(|| sval(data, "display_agent"))
        .or_else(|| pane.and_then(|p| sval(p, "agent")))
        .or_else(|| pane.and_then(|p| sval(p, "display_agent")))
        .map(String::from);
    dims
}

fn dim_get<'a>(dims: &'a EventDimensions, key: &str) -> Option<&'a str> {
    match key {
        "pane_id" => dims.pane_id.as_deref(),
        "tab_id" => dims.tab_id.as_deref(),
        "workspace_id" => dims.workspace_id.as_deref(),
        "agent" => dims.agent.as_deref(),
        "agent_status" => dims.agent_status.as_deref(),
        "workspace_label" => dims.workspace_label.as_deref(),
        _ => None,
    }
}

/// `event.filter` match: every set field must equal the extracted
/// dimension. Unset filter fields never constrain.
pub fn event_matches_filter(
    dims: &EventDimensions,
    filter: Option<&HashMap<String, String>>,
) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    for (key, expected) in filter {
        match dim_get(dims, key) {
            Some(actual) if actual == expected => {}
            _ => return false,
        }
    }
    true
}

/// Does a pending mark satisfy an event schedule's `on` + `filter`?
pub fn mark_matches_schedule(
    mark: &PendingEventMark,
    schedule_on: &str,
    filter: Option<&HashMap<String, String>>,
) -> bool {
    if mark.event != schedule_on {
        return false;
    }
    event_matches_filter(&event_dimensions(&mark.data), filter)
}

/// Filter map from a schedule `filter` object (JSON) — only set fields.
pub fn filter_map(filter: &Option<crate::model::EventScheduleFilter>) -> Option<HashMap<String, String>> {
    let f = filter.as_ref()?;
    let mut m = HashMap::new();
    if let Some(v) = &f.pane_id {
        m.insert("pane_id".to_string(), v.clone());
    }
    if let Some(v) = &f.tab_id {
        m.insert("tab_id".to_string(), v.clone());
    }
    if let Some(v) = &f.workspace_id {
        m.insert("workspace_id".to_string(), v.clone());
    }
    if let Some(v) = &f.agent {
        m.insert("agent".to_string(), v.clone());
    }
    if let Some(v) = &f.agent_status {
        m.insert("agent_status".to_string(), v.clone());
    }
    Some(m)
}
