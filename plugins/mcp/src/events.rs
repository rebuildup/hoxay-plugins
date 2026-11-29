//! Event subscription hub for `rebuildup.mcp` (T4, #140).
//! Port of `plugins/mcp/src/events.ts`.
//!
//! Contract `herdr-plugins.mcp/v1` exposes herdr's `events.subscribe`
//! surface as MCP *tools*: subscriptions live in-process and clients
//! pull buffered events via `events_poll`/`events_wait`.
//!
//! Honesty rules (inherited invariants):
//! - A dropped subscription socket is NEVER reported as "no events".
//!   Every disconnect emits a `gap` notice; every successful resubscribe
//!   emits a `resync` notice carrying a fresh `session.snapshot`
//!   baseline for the filtered panes.
//! - Upstream `events_lost` maps to gap reason `events_lost`; other
//!   stream ends map to `stream_closed`; failed (re)subscribe attempts
//!   map to `socket_unreachable` or `subscribe_failed`.
//! - Filters are applied client-side on event `data` fields; an event
//!   whose data lacks a filtered field is dropped.

use crate::model::McpErrorCode;
use hoxay_herdr_client::socket::{subscribe, Subscription};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

// --- Contract-facing errors ---------------------------------------------------

/// Contract error raised by the hub; tools.rs maps `code` to ToolError.
#[derive(Debug)]
pub struct EventError {
    pub code: McpErrorCode,
    pub message: String,
    pub details: Option<Value>,
}

impl EventError {
    pub fn new(code: McpErrorCode, message: impl Into<String>, details: Option<Value>) -> Self {
        EventError {
            code,
            message: message.into(),
            details,
        }
    }
}

impl std::fmt::Display for EventError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for EventError {}

fn invalid_params(message: &str) -> EventError {
    EventError::new(McpErrorCode::InvalidParams, message, None)
}

// --- Subscription types --------------------------------------------------------

/// Subscription types accepted by herdr `events.subscribe` (protocol 22).
/// Dotted names are canonical; the wire may emit snake_case — both are
/// normalized. `pane.output_changed` is an emitted EventKind but NOT
/// subscribable upstream, so it is deliberately absent here.
pub const SUBSCRIPTION_TYPES: &[&str] = &[
    "workspace.created",
    "workspace.updated",
    "workspace.metadata_updated",
    "workspace.renamed",
    "workspace.moved",
    "workspace.reordered",
    "workspace.closed",
    "workspace.focused",
    "worktree.created",
    "worktree.opened",
    "worktree.removed",
    "tab.created",
    "tab.closed",
    "tab.focused",
    "tab.renamed",
    "tab.moved",
    "pane.created",
    "pane.closed",
    "pane.updated",
    "pane.focused",
    "pane.moved",
    "pane.exited",
    "pane.agent_detected",
    "layout.updated",
    // Pane-parameterized upstream (pane_id required by the herdr schema;
    // the hub expands these across the resolved pane set).
    "pane.agent_status_changed",
    "pane.output_matched",
    "pane.scroll_changed",
];

/// Types that herdr requires a `pane_id` for; expanded per resolved pane.
pub const PARAMETERIZED_TYPES: &[&str] = &[
    "pane.agent_status_changed",
    "pane.output_matched",
    "pane.scroll_changed",
];

fn is_parameterized(t: &str) -> bool {
    PARAMETERIZED_TYPES.contains(&t)
}

fn subscription_type_set() -> std::collections::HashSet<&'static str> {
    SUBSCRIPTION_TYPES.iter().copied().collect()
}

/// Raw wire event name → canonical dotted subscription type.
fn canonical_event_name(raw: &str) -> String {
    for t in SUBSCRIPTION_TYPES {
        if *t == raw {
            return t.to_string();
        }
        if t.replace('.', "_") == raw {
            return t.to_string();
        }
    }
    raw.to_string()
}

// --- Normalized subscribe spec --------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct EventFilters {
    pub pane_id: Option<String>,
    pub workspace_id: Option<String>,
    pub agent_status: Option<String>,
    pub agent: Option<String>,
}

impl EventFilters {
    fn to_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(v) = &self.pane_id {
            m.insert("pane_id".into(), json!(v));
        }
        if let Some(v) = &self.workspace_id {
            m.insert("workspace_id".into(), json!(v));
        }
        if let Some(v) = &self.agent_status {
            m.insert("agent_status".into(), json!(v));
        }
        if let Some(v) = &self.agent {
            m.insert("agent".into(), json!(v));
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone)]
pub struct OutputMatchSpec {
    pub source: String,
    pub match_type: String,
    pub match_value: String,
    pub lines: Option<f64>,
    pub strip_ansi: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct SubscribeSpec {
    /// Canonical subscription types (validated, deduplicated).
    pub types: Vec<String>,
    pub filters: EventFilters,
    /// Required when `pane.output_matched` is among `types`.
    pub output_match: Option<OutputMatchSpec>,
}

const AGENT_STATUS_VALUES: &[&str] = &["idle", "working", "blocked", "done", "unknown"];
const READ_SOURCES: &[&str] = &["visible", "recent", "recent_unwrapped", "detection"];
const MATCH_TYPES: &[&str] = &["substring", "regex"];

fn is_record(v: &Value) -> bool {
    v.is_object()
}

/// Validate raw `events_subscribe` tool arguments into a SubscribeSpec.
/// Returns EventError("invalid_params") on any contract violation.
pub fn parse_subscribe_args(args: &Value) -> Result<SubscribeSpec, EventError> {
    let args = args.as_object().cloned().unwrap_or_default();

    let mut types: Vec<String> = Vec::new();
    match args.get("types") {
        None | Some(Value::Null) => types.push("pane.agent_status_changed".to_string()),
        Some(Value::Array(arr)) => {
            if arr.is_empty() {
                return Err(invalid_params(
                    "types must be a non-empty array of subscription type strings",
                ));
            }
            for t in arr {
                match t.as_str() {
                    Some(s) => {
                        if !types.contains(&s.to_string()) {
                            types.push(s.to_string());
                        }
                    }
                    None => {
                        return Err(invalid_params("types must contain only strings"));
                    }
                }
            }
        }
        Some(_) => {
            return Err(invalid_params(
                "types must be a non-empty array of subscription type strings",
            ));
        }
    }
    let type_set = subscription_type_set();
    for t in &types {
        if !type_set.contains(t.as_str()) {
            return Err(EventError::new(
                McpErrorCode::InvalidParams,
                format!(
                    "unknown subscription type: {} (expected one of {})",
                    t,
                    SUBSCRIPTION_TYPES.join(", ")
                ),
                Some(json!({"type": t})),
            ));
        }
    }

    let mut filters = EventFilters::default();
    for key in ["pane_id", "workspace_id", "agent_status", "agent"] {
        let value = args.get(key);
        let Some(value) = value else { continue };
        if value.is_null() {
            continue;
        }
        match value.as_str() {
            Some(s) if !s.is_empty() => {
                let slot = match key {
                    "pane_id" => &mut filters.pane_id,
                    "workspace_id" => &mut filters.workspace_id,
                    "agent_status" => &mut filters.agent_status,
                    _ => &mut filters.agent,
                };
                *slot = Some(s.to_string());
            }
            _ => {
                return Err(invalid_params(&format!(
                    "filter {} must be a non-empty string",
                    key
                )))
            }
        }
    }
    if let Some(status) = &filters.agent_status {
        if !AGENT_STATUS_VALUES.contains(&status.as_str()) {
            return Err(invalid_params(&format!(
                "filter agent_status must be one of {}, got: {}",
                AGENT_STATUS_VALUES.join("|"),
                status
            )));
        }
    }

    let mut output_match: Option<OutputMatchSpec> = None;
    if types.iter().any(|t| t == "pane.output_matched") {
        let raw_match = args.get("match").cloned().unwrap_or(Value::Null);
        if !is_record(&raw_match) {
            return Err(invalid_params(
                "pane.output_matched requires match: {type: substring|regex, value: string}",
            ));
        }
        let match_type = raw_match.get("type").and_then(|v| v.as_str());
        let match_value = raw_match.get("value").and_then(|v| v.as_str());
        match (match_type, match_value) {
            (Some(mt), Some(mv)) if MATCH_TYPES.contains(&mt) && !mv.is_empty() => {}
            _ => {
                return Err(invalid_params(
                    "match must be {type: substring|regex, value: non-empty string}",
                ));
            }
        }
        let mut source = "recent".to_string();
        if let Some(source_raw) = args.get("source") {
            if source_raw.is_null() {
            } else {
                match source_raw.as_str() {
                    Some(s) if READ_SOURCES.contains(&s) => source = s.to_string(),
                    _ => {
                        return Err(invalid_params(&format!(
                            "source must be one of {}",
                            READ_SOURCES.join("|")
                        )));
                    }
                }
            }
        }
        let mut lines: Option<f64> = None;
        if let Some(l) = args.get("lines") {
            if !l.is_null() {
                match l.as_f64() {
                    Some(n) if n.is_finite() && n > 0.0 => lines = Some(n.floor()),
                    _ => return Err(invalid_params("lines must be a positive number")),
                }
            }
        }
        let mut strip_ansi: Option<bool> = None;
        if let Some(sa) = args.get("strip_ansi") {
            if !sa.is_null() {
                match sa.as_bool() {
                    Some(b) => strip_ansi = Some(b),
                    None => return Err(invalid_params("strip_ansi must be a boolean")),
                }
            }
        }
        output_match = Some(OutputMatchSpec {
            source,
            match_type: match_type.unwrap().to_string(),
            match_value: match_value.unwrap().to_string(),
            lines,
            strip_ansi,
        });
    } else if args.get("match").is_some_and(|v| !v.is_null())
        || args.get("source").is_some_and(|v| !v.is_null())
        || args.get("lines").is_some_and(|v| !v.is_null())
        || args.get("strip_ansi").is_some_and(|v| !v.is_null())
    {
        return Err(invalid_params(
            "match/source/lines/strip_ansi are only valid with pane.output_matched",
        ));
    }

    Ok(SubscribeSpec {
        types,
        filters,
        output_match,
    })
}

// --- Hub internals ---------------------------------------------------------------

const MAX_BUFFERED_ITEMS: usize = 1000;
const BASELINE_PANE_CAP: usize = 200;
const RECONNECT_BASE_MS: u64 = 500;
const RECONNECT_MAX_MS: u64 = 5000;
const WAIT_TIMEOUT_CAP_MS: u64 = 120_000;

#[derive(Debug, Clone)]
enum BufferedItem {
    Event {
        seq: u64,
        event: String,
        data: Value,
        at: String,
    },
    Notice {
        seq: u64,
        notice: &'static str,
        reason: String,
        at: String,
        detail: Option<Value>,
    },
}

impl BufferedItem {
    fn seq(&self) -> u64 {
        match self {
            BufferedItem::Event { seq, .. } => *seq,
            BufferedItem::Notice { seq, .. } => *seq,
        }
    }
    fn to_json(&self) -> Value {
        match self {
            BufferedItem::Event {
                seq,
                event,
                data,
                at,
            } => json!({
                "seq": seq,
                "kind": "event",
                "event": event,
                "data": data,
                "at": at,
            }),
            BufferedItem::Notice {
                seq,
                notice,
                reason,
                at,
                detail,
            } => {
                let mut m = Map::new();
                m.insert("seq".into(), json!(seq));
                m.insert("kind".into(), json!("notice"));
                m.insert("notice".into(), json!(notice));
                m.insert("reason".into(), json!(reason));
                m.insert("at".into(), json!(at));
                if let Some(d) = detail {
                    m.insert("detail".into(), d.clone());
                }
                Value::Object(m)
            }
        }
    }
    fn is_event(&self) -> bool {
        matches!(self, BufferedItem::Event { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionStatus {
    Starting,
    Live,
    Reconnecting,
    Closed,
}

impl SubscriptionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SubscriptionStatus::Starting => "starting",
            SubscriptionStatus::Live => "live",
            SubscriptionStatus::Reconnecting => "reconnecting",
            SubscriptionStatus::Closed => "closed",
        }
    }
}

struct SubscriptionEntry {
    id: String,
    spec: SubscribeSpec,
    status: SubscriptionStatus,
    /// Monotonic sequence shared by events and notices (cursor space).
    seq: u64,
    items: Vec<BufferedItem>,
    overflow_dropped: u64,
    reconnects: u64,
    closed: bool,
    /// Panes the parameterized upstream subscriptions cover.
    pane_ids: Vec<String>,
    waiters: Vec<mpsc::Sender<()>>,
}

struct HubInner {
    socket_path: String,
    timeout_ms: u64,
    entries: HashMap<String, Arc<Mutex<SubscriptionEntry>>>,
    next_id: u64,
}

/// Injectable seams matching TS `HubOptions` (tests drive the binary, so
/// production always uses the real socket/snapshot paths).
pub struct EventHub {
    inner: Arc<Mutex<HubInner>>,
}

pub struct SubscribeResult {
    pub value: Value,
}

fn is_socket_failure_msg(message: &str) -> bool {
    let m = message.to_lowercase();
    [
        "timed out",
        "socket closed",
        "econnrefused",
        "enoent",
        "econnreset",
        "epipe",
    ]
    .iter()
    .any(|needle| m.contains(needle))
}

/// Gap reason + detail for a failed (re)subscribe attempt.
fn subscribe_failure(err: &hoxay_herdr_client::ClientError) -> (String, Value) {
    if let hoxay_herdr_client::ClientError::Rpc(rpc) = err {
        return (
            "subscribe_failed".to_string(),
            json!({"upstream_code": rpc.code, "message": rpc.message}),
        );
    }
    let message = err.to_string();
    if is_socket_failure_msg(&message) {
        return (
            "socket_unreachable".to_string(),
            json!({"message": message}),
        );
    }
    ("subscribe_failed".to_string(), json!({"message": message}))
}

/// Gap reason for a subscription stream that ended or errored mid-flight.
fn stream_gap_reason(sub: &Subscription) -> (String, Option<Value>) {
    match sub.terminal_error() {
        Some(terminal) if terminal.code == "events_lost" => (
            "events_lost".to_string(),
            Some(json!({"upstream": {"code": terminal.code, "message": terminal.message}})),
        ),
        Some(terminal) => (
            "stream_closed".to_string(),
            Some(json!({"upstream": {"code": terminal.code, "message": terminal.message}})),
        ),
        None => ("stream_closed".to_string(), None),
    }
}

fn as_record(v: &Value) -> Map<String, Value> {
    v.as_object().cloned().unwrap_or_default()
}

fn snapshot_request(socket_path: &str, timeout_ms: u64) -> Result<Value, String> {
    // TS routes sessionSnapshot through socketFor→resolveTarget: the
    // resolved socket is re-validated against ambient HERDR_* env and
    // contradictions fail closed (TargetResolutionError.message).
    let resolved = hoxay_herdr_client::target::resolve_target(
        &hoxay_herdr_client::target::ResolveTargetOptions {
            socket_path: Some(socket_path.to_string()),
            session: None,
            mutation: false,
        },
    )
    .map_err(|e| e.message.clone())?;
    hoxay_herdr_client::request(&resolved.socket_path, "session.snapshot", json!({}), timeout_ms)
        .map_err(|e| e.to_string())
}

/// Normalize a `session.snapshot` wire doc the way TS sessionSnapshot
/// does: unwrap `{snapshot: …}` envelope and fold an agents array into
/// a pane_id-keyed map (raw items preserved).
pub fn normalized_snapshot_doc(result: &Value) -> Value {
    let snapshot = result
        .get("snapshot")
        .cloned()
        .unwrap_or_else(|| result.clone());
    let mut doc = snapshot.as_object().cloned().unwrap_or_default();
    if let Some(Value::Array(arr)) = doc.get("agents") {
        let mut map = Map::new();
        for item in arr {
            if let Some(pane_id) = item.get("pane_id").and_then(|v| v.as_str()) {
                if !pane_id.is_empty() {
                    map.insert(pane_id.to_string(), item.clone());
                }
            }
        }
        doc.insert("agents".to_string(), Value::Object(map));
    }
    Value::Object(doc)
}

impl EventHub {
    pub fn new(socket_path: &str, timeout_ms: u64) -> Self {
        EventHub {
            inner: Arc::new(Mutex::new(HubInner {
                socket_path: socket_path.to_string(),
                timeout_ms,
                entries: HashMap::new(),
                next_id: 0,
            })),
        }
    }

    /// Resolve the pane set covered by pane-parameterized upstream
    /// subscriptions. Explicit `pane_id` must exist in the live
    /// snapshot; `workspace_id` must name a live workspace; with
    /// neither, every live pane is covered.
    fn resolve_pane_ids(
        &self,
        entry: &Arc<Mutex<SubscriptionEntry>>,
    ) -> Result<Vec<String>, EventError> {
        let (needs_panes, filters, socket_path, timeout_ms) = {
            let e = entry.lock().unwrap();
            let inner = self.inner.lock().unwrap();
            (
                e.spec.types.iter().any(|t| is_parameterized(t)),
                e.spec.filters.clone(),
                inner.socket_path.clone(),
                inner.timeout_ms,
            )
        };
        if !needs_panes && filters.pane_id.is_none() && filters.workspace_id.is_none() {
            entry.lock().unwrap().pane_ids = Vec::new();
            return Ok(Vec::new());
        }
        let snap = match snapshot_request(&socket_path, timeout_ms) {
            Ok(raw) => normalized_snapshot_doc(&raw),
            Err(err) => {
                return Err(EventError::new(
                    McpErrorCode::SessionUnreachable,
                    format!("events.subscribe: session.snapshot failed: {}", err),
                    None,
                ));
            }
        };
        let panes = snap
            .get("panes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        fn pane_id_of(p: &Value) -> Option<String> {
            p.get("pane_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        }
        fn ws_id_of(p: &Value) -> Option<&str> {
            p.get("workspace_id").and_then(|v| v.as_str())
        }

        let result: Vec<String> = if let Some(want) = &filters.pane_id {
            let found = panes
                .iter()
                .any(|p| pane_id_of(p).as_deref() == Some(want.as_str()));
            if !found {
                return Err(EventError::new(
                    McpErrorCode::NotFound,
                    format!("pane not found in live session snapshot: {}", want),
                    Some(json!({"pane_id": want})),
                ));
            }
            vec![want.clone()]
        } else if let Some(want_ws) = &filters.workspace_id {
            let workspaces = snap
                .get("workspaces")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let exists = workspaces
                .iter()
                .any(|w| w.get("workspace_id").and_then(|v| v.as_str()) == Some(want_ws.as_str()));
            if !exists {
                return Err(EventError::new(
                    McpErrorCode::NotFound,
                    format!("workspace not found in live session snapshot: {}", want_ws),
                    Some(json!({"workspace_id": want_ws})),
                ));
            }
            panes
                .iter()
                .filter(|p| ws_id_of(p) == Some(want_ws.as_str()))
                .filter_map(pane_id_of)
                .collect()
        } else {
            panes.iter().filter_map(pane_id_of).collect()
        };
        entry.lock().unwrap().pane_ids = result.clone();
        Ok(result)
    }

    /// Fresh snapshot-derived state for the covered panes (resync baseline).
    fn build_baseline(&self, entry: &Arc<Mutex<SubscriptionEntry>>) -> Value {
        let (pane_ids, socket_path, timeout_ms) = {
            let e = entry.lock().unwrap();
            let inner = self.inner.lock().unwrap();
            (
                e.pane_ids.clone(),
                inner.socket_path.clone(),
                inner.timeout_ms,
            )
        };
        let snap = match snapshot_request(&socket_path, timeout_ms) {
            Ok(raw) => normalized_snapshot_doc(&raw),
            Err(err) => {
                return json!({
                    "captured_at": crate::time::now_iso(),
                    "error": err.to_string(),
                    "note": "baseline snapshot failed; resync state unknown — treat pane state as stale",
                });
            }
        };
        let wanted: std::collections::HashSet<&str> = pane_ids.iter().map(|s| s.as_str()).collect();
        let all_panes = snap
            .get("panes")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let agents = snap
            .get("agents")
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let selected: Vec<&Value> = all_panes
            .iter()
            .filter(|p| {
                wanted.is_empty()
                    || p.get("pane_id")
                        .and_then(|v| v.as_str())
                        .map(|s| wanted.contains(s))
                        .unwrap_or(false)
            })
            .collect();
        let panes: Vec<Value> = selected
            .iter()
            .take(BASELINE_PANE_CAP)
            .map(|p| {
                let pane_id = p.get("pane_id").and_then(|v| v.as_str()).unwrap_or("");
                let agent = agents.get(pane_id);
                let pane_status = p.get("agent_status").and_then(|v| v.as_str());
                let pane_seq = p.get("state_change_seq").filter(|v| !v.is_null());
                let agent_status = agent
                    .and_then(|a| a.get("agent_status"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| pane_status.map(|s| s.to_string()));
                // TS passes the raw wire number through; keep the JSON
                // value so integer seqs serialize as `7`, not `7.0`.
                let agent_seq = agent
                    .and_then(|a| a.get("state_change_seq"))
                    .filter(|v| !v.is_null())
                    .or(pane_seq);
                json!({
                    "pane_id": pane_id,
                    "workspace_id": p.get("workspace_id").cloned().unwrap_or(Value::Null),
                    "tab_id": p.get("tab_id").cloned().unwrap_or(Value::Null),
                    "agent_status": agent_status.map(Value::String).unwrap_or(Value::Null),
                    "state_change_seq": agent_seq.cloned().unwrap_or(Value::Null),
                    "agent": agent.and_then(|a| a.get("agent").cloned()).unwrap_or(Value::Null),
                })
            })
            .collect();
        json!({
            "captured_at": crate::time::now_iso(),
            "pane_count": panes.len(),
            "truncated": selected.len() > BASELINE_PANE_CAP,
            "panes": panes,
            "note": "current state only — events missed during the gap are not reconstructable",
        })
    }

    fn push_item(entry: &Arc<Mutex<SubscriptionEntry>>, item: BufferedItem) {
        let waiters = {
            let mut e = entry.lock().unwrap();
            e.seq += 1;
            let mut item = item;
            match &mut item {
                BufferedItem::Event { seq, .. } | BufferedItem::Notice { seq, .. } => *seq = e.seq,
            }
            e.items.push(item);
            while e.items.len() > MAX_BUFFERED_ITEMS {
                e.items.remove(0);
                e.overflow_dropped += 1;
            }
            if e.overflow_dropped > 0 {
                let dropped = e.overflow_dropped;
                e.overflow_dropped = 0;
                e.seq += 1;
                let notice_seq = e.seq;
                e.items.push(BufferedItem::Notice {
                    seq: notice_seq,
                    notice: "gap",
                    reason: "buffer_overflow".to_string(),
                    at: crate::time::now_iso(),
                    detail: Some(json!({"dropped_events": dropped})),
                });
            }
            std::mem::take(&mut e.waiters)
        };
        for wake in waiters {
            let _ = wake.send(());
        }
    }

    fn push_event(entry: &Arc<Mutex<SubscriptionEntry>>, raw_event: &str, data: &Value) {
        let event = canonical_event_name(raw_event);
        let filters = entry.lock().unwrap().spec.filters.clone();
        let record = as_record(data);
        // Client-side filters: a missing field never satisfies a set filter.
        if let Some(want) = &filters.pane_id {
            if record.get("pane_id").and_then(|v| v.as_str()) != Some(want.as_str()) {
                return;
            }
        }
        if let Some(want) = &filters.workspace_id {
            if record.get("workspace_id").and_then(|v| v.as_str()) != Some(want.as_str()) {
                return;
            }
        }
        if let Some(want) = &filters.agent_status {
            if record.get("agent_status").and_then(|v| v.as_str()) != Some(want.as_str()) {
                return;
            }
        }
        if let Some(want) = &filters.agent {
            let agent = record.get("agent").and_then(|v| v.as_str());
            let display = record.get("display_agent").and_then(|v| v.as_str());
            if agent != Some(want.as_str()) && display != Some(want.as_str()) {
                return;
            }
        }
        Self::push_item(
            entry,
            BufferedItem::Event {
                seq: 0,
                event,
                data: data.clone(),
                at: crate::time::now_iso(),
            },
        );
    }

    fn push_notice(
        entry: &Arc<Mutex<SubscriptionEntry>>,
        notice: &'static str,
        reason: &str,
        detail: Option<Value>,
    ) {
        Self::push_item(
            entry,
            BufferedItem::Notice {
                seq: 0,
                notice,
                reason: reason.to_string(),
                at: crate::time::now_iso(),
                detail,
            },
        );
    }

    fn is_closed(entry: &Arc<Mutex<SubscriptionEntry>>) -> bool {
        entry.lock().unwrap().closed
    }

    /// Consume the current upstream subscription until it ends.
    fn drain(&self, entry: &Arc<Mutex<SubscriptionEntry>>, sub: Arc<Subscription>) {
        loop {
            if Self::is_closed(entry) {
                break;
            }
            match sub.recv() {
                Some(Ok(ev)) => {
                    Self::push_event(entry, &ev.event, &ev.data);
                }
                Some(Err(err)) => {
                    if !Self::is_closed(entry) {
                        match err {
                            // EOF and terminal error frames end the TS
                            // events iterator; streamGapReason classifies
                            // them via terminalError (events_lost →
                            // events_lost, other terminal → stream_closed +
                            // upstream detail, clean EOF → bare
                            // stream_closed).
                            hoxay_herdr_client::ClientError::Closed(_)
                            | hoxay_herdr_client::ClientError::Rpc(_) => {
                                let (reason, detail) = stream_gap_reason(&sub);
                                Self::push_notice(entry, "gap", &reason, detail);
                            }
                            _ => {
                                Self::push_notice(
                                    entry,
                                    "gap",
                                    "stream_closed",
                                    Some(json!({"message": err.to_string()})),
                                );
                            }
                        }
                    }
                    break;
                }
                None => {
                    if !Self::is_closed(entry) {
                        let (reason, detail) = stream_gap_reason(&sub);
                        Self::push_notice(entry, "gap", &reason, detail);
                    }
                    break;
                }
            }
        }
        sub.close();
    }

    /// Reconnect loop: retries with capped exponential backoff until the
    /// entry closes or a resubscribe succeeds.
    fn reconnect(&self, entry: &Arc<Mutex<SubscriptionEntry>>) -> Option<Arc<Subscription>> {
        {
            let mut e = entry.lock().unwrap();
            e.status = SubscriptionStatus::Reconnecting;
        }
        let mut attempt: u32 = 0;
        while !Self::is_closed(entry) {
            attempt += 1;
            let delay = RECONNECT_BASE_MS
                .saturating_mul(1u64 << attempt.saturating_sub(1).min(20))
                .min(RECONNECT_MAX_MS);
            // Sleep in slices so unsubscribe is responsive.
            let mut remaining = delay;
            while remaining > 0 && !Self::is_closed(entry) {
                let slice = remaining.min(50);
                std::thread::sleep(Duration::from_millis(slice));
                remaining -= slice;
            }
            if Self::is_closed(entry) {
                return None;
            }
            enum AttemptError {
                Hub(EventError),
                Wire(hoxay_herdr_client::ClientError),
            }
            let result = (|| -> Result<(Vec<Value>, Arc<Subscription>), AttemptError> {
                // Pane resolution failures are hub EventErrors (TS
                // resolvePaneIds); socket failures are wire ClientErrors.
                let subs = self
                    .build_upstream_subscriptions_sync(entry)
                    .map_err(AttemptError::Hub)?;
                let (socket_path, timeout_ms) = {
                    let inner = self.inner.lock().unwrap();
                    (inner.socket_path.clone(), inner.timeout_ms)
                };
                let sub = subscribe(&socket_path, Value::Array(subs.clone()), timeout_ms)
                    .map_err(AttemptError::Wire)?;
                if let Err(e) = sub.started() {
                    return Err(AttemptError::Wire(e));
                }
                Ok((subs, Arc::new(sub)))
            })();
            match result {
                Ok((subs, next)) => {
                    if Self::is_closed(entry) {
                        next.close();
                        return None;
                    }
                    {
                        let mut e = entry.lock().unwrap();
                        e.reconnects += 1;
                    }
                    let baseline = self.build_baseline(entry);
                    if Self::is_closed(entry) {
                        next.close();
                        return None;
                    }
                    {
                        let mut e = entry.lock().unwrap();
                        e.status = SubscriptionStatus::Live;
                    }
                    Self::push_notice(
                        entry,
                        "resync",
                        "reconnect",
                        Some(json!({
                            "baseline": baseline,
                            "upstream_subscriptions": subs.len(),
                        })),
                    );
                    return Some(next);
                }
                Err(AttemptError::Hub(err)) => {
                    if Self::is_closed(entry) {
                        return None;
                    }
                    // Any hub EventError (e.g. explicit pane_id vanished
                    // while disconnected) degrades honestly instead of
                    // retrying forever.
                    Self::push_notice(
                        entry,
                        "gap",
                        "target_gone",
                        Some(json!({"code": err.code.as_str(), "message": err.message})),
                    );
                    let mut e = entry.lock().unwrap();
                    e.status = SubscriptionStatus::Closed;
                    e.closed = true;
                    return None;
                }
                Err(AttemptError::Wire(err)) => {
                    if Self::is_closed(entry) {
                        return None;
                    }
                    let (reason, detail) = subscribe_failure(&err);
                    Self::push_notice(entry, "gap", &reason, Some(detail));
                }
            }
        }
        None
    }

    /// Synchronous variant of build_upstream_subscriptions (the TS
    /// version is async only because snapshot calls are async there).
    fn build_upstream_subscriptions_sync(
        &self,
        entry: &Arc<Mutex<SubscriptionEntry>>,
    ) -> Result<Vec<Value>, EventError> {
        // resolvePaneIds + expansion are already synchronous here.
        // Reuse the same code path via a block_on-free implementation:
        // both helpers are sync in this port.
        let pane_ids = self.resolve_pane_ids(entry)?;
        let spec = entry.lock().unwrap().spec.clone();
        let mut subscriptions: Vec<Value> = Vec::new();
        for t in &spec.types {
            if !is_parameterized(t) {
                subscriptions.push(json!({"type": t}));
                continue;
            }
            for pane_id in &pane_ids {
                if t == "pane.agent_status_changed" {
                    let mut sub = json!({"type": t, "pane_id": pane_id});
                    if let Some(status) = &spec.filters.agent_status {
                        sub["agent_status"] = json!(status);
                    }
                    subscriptions.push(sub);
                } else if t == "pane.scroll_changed" {
                    subscriptions.push(json!({"type": t, "pane_id": pane_id}));
                } else {
                    let om = spec.output_match.as_ref().expect("output_match validated");
                    let mut sub = json!({
                        "type": t,
                        "pane_id": pane_id,
                        "source": om.source,
                        "match": {"type": om.match_type, "value": om.match_value},
                    });
                    if let Some(lines) = om.lines {
                        sub["lines"] = json!(lines);
                    }
                    if let Some(strip) = om.strip_ansi {
                        sub["strip_ansi"] = json!(strip);
                    }
                    subscriptions.push(sub);
                }
            }
        }
        Ok(subscriptions)
    }

    /// Pump loop: drain → reconnect → drain, until unsubscribe/closeAll.
    fn pump(&self, entry: Arc<Mutex<SubscriptionEntry>>, first: Arc<Subscription>) {
        let mut sub: Option<Arc<Subscription>> = Some(first);
        while !Self::is_closed(&entry) {
            let Some(current) = sub.take() else { break };
            self.drain(&entry, current.clone());
            if Self::is_closed(&entry) {
                break;
            }
            sub = self.reconnect(&entry);
        }
        entry.lock().unwrap().status = SubscriptionStatus::Closed;
    }

    /// Register a subscription. The first upstream connect is awaited
    /// eagerly: subscribe/ack failures surface to the caller.
    pub fn subscribe(&self, spec: SubscribeSpec) -> Result<SubscribeResult, EventError> {
        let (socket_path, timeout_ms) = {
            let inner = self.inner.lock().unwrap();
            (inner.socket_path.clone(), inner.timeout_ms)
        };
        let id = {
            let mut inner = self.inner.lock().unwrap();
            inner.next_id += 1;
            format!("sub-{}-{}", inner.next_id, uuidish())
        };
        let entry = Arc::new(Mutex::new(SubscriptionEntry {
            id: id.clone(),
            spec: spec.clone(),
            status: SubscriptionStatus::Starting,
            seq: 0,
            items: Vec::new(),
            overflow_dropped: 0,
            reconnects: 0,
            closed: false,
            pane_ids: Vec::new(),
            waiters: Vec::new(),
        }));

        // First connect attempt inline so failures reach the caller.
        let subscriptions = self.build_upstream_subscriptions_sync(&entry)?;
        let sub = subscribe(
            &socket_path,
            Value::Array(subscriptions.clone()),
            timeout_ms,
        )
        .map_err(|e| self.map_subscribe_error(&e))?;
        if let Err(e) = sub.started() {
            return Err(self.map_subscribe_started_error(&e));
        }
        let sub = Arc::new(sub);
        {
            let mut e = entry.lock().unwrap();
            e.status = SubscriptionStatus::Live;
        }
        let baseline = self.build_baseline(&entry);
        let (pane_ids, upstream_count, status) = {
            let mut inner = self.inner.lock().unwrap();
            inner.entries.insert(id.clone(), entry.clone());
            let e = entry.lock().unwrap();
            (e.pane_ids.clone(), subscriptions.len(), e.status.as_str())
        };

        // Pump in the background on a shared view of the same hub state.
        let pump_hub = EventHub {
            inner: self.inner.clone(),
        };
        let pump_entry = entry.clone();
        std::thread::spawn(move || {
            pump_hub.pump(pump_entry, sub);
        });

        Ok(SubscribeResult {
            value: json!({
                "id": id,
                "status": status,
                "types": spec.types,
                "filters": spec.filters.to_json(),
                "pane_ids": pane_ids,
                "pane_count": pane_ids.len(),
                "upstream_subscriptions": upstream_count,
                "baseline": baseline,
                "reconnect_policy": "auto-resubscribe with capped backoff; gap+resync notices bracket every disconnect",
            }),
        })
    }

    fn map_subscribe_error(&self, err: &hoxay_herdr_client::ClientError) -> EventError {
        if let hoxay_herdr_client::ClientError::Rpc(rpc) = err {
            let code = rpc.code.to_lowercase();
            if code.contains("not_found") || code.contains("unknown") {
                return EventError::new(
                    McpErrorCode::NotFound,
                    format!("events.subscribe rejected: {}", rpc.message),
                    Some(json!({"upstream_code": rpc.code})),
                );
            }
        }
        let (_reason, detail) = subscribe_failure(err);
        EventError::new(
            McpErrorCode::SessionUnreachable,
            format!("events.subscribe failed: {}", err),
            Some(detail),
        )
    }

    fn map_subscribe_started_error(&self, err: &hoxay_herdr_client::ClientError) -> EventError {
        self.map_subscribe_error(err)
    }

    fn get_entry(&self, id: &str) -> Result<Arc<Mutex<SubscriptionEntry>>, EventError> {
        self.inner
            .lock()
            .unwrap()
            .entries
            .get(id)
            .cloned()
            .ok_or_else(|| {
                EventError::new(
                    McpErrorCode::NotFound,
                    format!("unknown event subscription: {}", id),
                    Some(json!({"subscription_id": id})),
                )
            })
    }

    fn poll_entry(&self, entry: &Arc<Mutex<SubscriptionEntry>>, cursor: Option<f64>) -> Value {
        let after = cursor.unwrap_or(0.0);
        let e = entry.lock().unwrap();
        let mut events: Vec<Value> = Vec::new();
        let mut notices: Vec<Value> = Vec::new();
        for item in &e.items {
            if (item.seq() as f64) <= after {
                continue;
            }
            if item.is_event() {
                events.push(item.to_json());
            } else {
                notices.push(item.to_json());
            }
        }
        json!({
            "subscription_id": e.id,
            "status": e.status.as_str(),
            "next_cursor": e.seq,
            "events": events,
            "notices": notices,
            "reconnects": e.reconnects,
        })
    }

    /// Non-blocking read of buffered items newer than `cursor`.
    pub fn poll(&self, id: &str, cursor: Option<f64>) -> Result<Value, EventError> {
        let entry = self.get_entry(id)?;
        if let Some(c) = cursor {
            if !c.is_finite() || c < 0.0 {
                return Err(invalid_params("cursor must be a non-negative number"));
            }
        }
        Ok(self.poll_entry(&entry, cursor))
    }

    /// Block until at least one event newer than `cursor` arrives (or
    /// `timeout_ms` elapses, capped at 120s). Notices do not satisfy the
    /// wait but are returned.
    pub fn wait(
        &self,
        id: &str,
        cursor: Option<f64>,
        types: Option<Vec<String>>,
        timeout_ms: Option<f64>,
    ) -> Result<Value, EventError> {
        let entry = self.get_entry(id)?;
        if let Some(c) = cursor {
            if !c.is_finite() || c < 0.0 {
                return Err(invalid_params("cursor must be a non-negative number"));
            }
        }
        let timeout = timeout_ms.unwrap_or(30_000.0);
        if !timeout.is_finite() || timeout <= 0.0 {
            return Err(invalid_params("timeout_ms must be a positive number"));
        }
        let wanted: Option<std::collections::HashSet<String>> =
            types.map(|ts| ts.iter().map(|t| canonical_event_name(t)).collect());
        if let Some(w) = &wanted {
            let type_set = subscription_type_set();
            for t in w {
                if !type_set.contains(t.as_str()) {
                    return Err(invalid_params(&format!("unknown event type filter: {}", t)));
                }
            }
        }
        let deadline =
            Instant::now() + Duration::from_millis((timeout as u64).min(WAIT_TIMEOUT_CAP_MS));
        let has_match = |e: &SubscriptionEntry| -> bool {
            e.items.iter().any(|item| match item {
                BufferedItem::Event { seq, event, .. } => {
                    (*seq as f64) > cursor.unwrap_or(0.0)
                        && wanted.as_ref().map(|w| w.contains(event)).unwrap_or(true)
                }
                _ => false,
            })
        };
        loop {
            {
                let e = entry.lock().unwrap();
                if e.closed || has_match(&e) || Instant::now() >= deadline {
                    break;
                }
            }
            let (tx, rx) = mpsc::channel::<()>();
            {
                let mut e = entry.lock().unwrap();
                if e.closed || has_match(&e) || Instant::now() >= deadline {
                    continue;
                }
                e.waiters.push(tx);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait_slice = remaining.min(Duration::from_millis(250));
            let _ = rx.recv_timeout(if wait_slice.is_zero() {
                Duration::from_millis(1)
            } else {
                wait_slice
            });
        }
        let mut result = self.poll_entry(&entry, cursor);
        let timed_out = {
            let e = entry.lock().unwrap();
            !has_match(&e)
        };
        result["timed_out"] = json!(timed_out);
        Ok(result)
    }

    /// Tear down one subscription; buffered items are discarded honestly.
    pub fn unsubscribe(&self, id: &str) -> Result<Value, EventError> {
        let entry = self.get_entry(id)?;
        let discarded = {
            let mut e = entry.lock().unwrap();
            e.closed = true;
            e.status = SubscriptionStatus::Closed;
            let waiters = std::mem::take(&mut e.waiters);
            for w in waiters {
                let _ = w.send(());
            }
            e.items.len()
        };
        {
            let mut inner = self.inner.lock().unwrap();
            inner.entries.remove(id);
        }
        // Close upstream subscription if tracked — the pump notices
        // `closed` and exits; upstream close happens via drain loop end.
        Ok(json!({
            "subscription_id": id,
            "closed": true,
            "discarded_items": discarded,
        }))
    }

    /// Close every subscription (server shutdown / stdin EOF).
    pub fn close_all(&self) {
        let entries: Vec<Arc<Mutex<SubscriptionEntry>>> = {
            let mut inner = self.inner.lock().unwrap();
            let entries: Vec<_> = inner.entries.values().cloned().collect();
            inner.entries.clear();
            entries
        };
        for entry in entries {
            let waiters = {
                let mut e = entry.lock().unwrap();
                e.closed = true;
                e.status = SubscriptionStatus::Closed;
                std::mem::take(&mut e.waiters)
            };
            for w in waiters {
                let _ = w.send(());
            }
        }
    }
}

fn uuidish() -> String {
    // Math.random().toString(36).slice(2,8)-ish: 6 base36 chars.
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let mut x = nanos ^ 0x9e3779b97f4a7c15;
    let mut out = String::with_capacity(6);
    for _ in 0..6 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let digit = (x >> 33) % 36;
        out.push(std::char::from_digit(digit as u32, 36).unwrap());
    }
    out
}

// Re-export for tools.rs error mapping.
pub fn event_error_parts(err: &EventError) -> (String, Option<Value>) {
    (err.code.as_str().to_string(), err.details.clone())
}
