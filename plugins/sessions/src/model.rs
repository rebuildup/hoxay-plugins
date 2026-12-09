//! Record model for `herdr-plugins.session/v1` (contract
//! docs/contracts/continuation/session-v1.md, spec docs/specs/continuation/session.md).
//!
//! A Session is the durable logical identity for one unit of agent work
//! or conversation. It owns no PTY, transcript, route decision, or
//! governance state — only identity, bindings, lineage, and migration
//! records. Vocabulary aligns with Mace NativeRef/Execution without
//! claiming Marker-grade governance.

use chrono::Utc;
use indexmap::IndexMap;
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CONTRACT: &str = "herdr-plugins.session/v1";
pub const PLUGIN_ID: &str = "rebuildup.sessions";
pub const PLUGIN_VERSION: &str = "0.1.0";

pub const SESSION_ID_PREFIX: &str = "ses_";
pub const BINDING_ID_PREFIX: &str = "bnb_";

pub const MAX_SESSIONS: usize = 2000;
pub const MAX_ARCHIVED: usize = 5000;
pub const MAX_BINDINGS_PER_SESSION: usize = 64;
pub const MAX_EXECUTIONS_PER_SESSION: usize = 512;
pub const MAX_EXTERNAL_REFS: usize = 32;
pub const MAX_OBJECTIVE_REFS: usize = 32;
pub const MAX_STRING_CHARS: usize = 500;

pub const STATUSES: [&str; 3] = ["active", "dormant", "closed"];
pub const ORIGINS: [&str; 4] = ["created", "adopted", "forked", "imported"];
pub const BINDING_KINDS: [&str; 3] = ["provider_session", "harness_session", "native_run"];
pub const BINDING_STATUSES: [&str; 2] = ["active", "superseded"];
pub const BINDING_SOURCES: [&str; 3] = ["declared", "observed", "adopted"];
pub const RELATIONSHIPS: [&str; 3] = ["fork", "branch", "continue"];
pub const EXTERNAL_REF_KINDS: [&str; 5] = [
    "agent_router_task",
    "agent_router_attempt",
    "handoff_record",
    "conversation_session",
    "external",
];

// --- ids ---------------------------------------------------------------------

const ULID_ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Crockford-base32 ULID: 48-bit ms timestamp + 80-bit randomness,
/// 26 chars (leading char is always `0`-`7`).
pub fn new_ulid() -> String {
    let mut bytes = [0u8; 16];
    let ms = Utc::now().timestamp_millis().max(0) as u64;
    bytes[0..6].copy_from_slice(&ms.to_be_bytes()[2..8]);
    rand::thread_rng().fill(&mut bytes[6..16]);
    // 128 bits fit in a u128; 26 base32 digits cover 130 bits, so the
    // top two bits of the first digit are always zero.
    let mut n = u128::from_be_bytes(bytes);
    let mut chars = ['0'; 26];
    for slot in chars.iter_mut().rev() {
        *slot = ULID_ALPHABET[(n & 0x1f) as usize] as char;
        n >>= 5;
    }
    chars.iter().collect()
}

pub fn new_session_id() -> String {
    format!("{}{}", SESSION_ID_PREFIX, new_ulid())
}

pub fn new_binding_id() -> String {
    format!("{}{}", BINDING_ID_PREFIX, new_ulid())
}

pub fn is_session_id(value: &str) -> bool {
    value
        .strip_prefix(SESSION_ID_PREFIX)
        .map(|rest| rest.len() == 26 && rest.chars().all(|c| ULID_ALPHABET.contains(&(c as u8))))
        .unwrap_or(false)
}

// --- validation ---------------------------------------------------------------

/// Bounded opaque string (contract: non-empty, ≤ MAX_STRING_CHARS).
pub fn check_bounded(value: &str, field: &str) -> Result<(), String> {
    if value.trim().is_empty() {
        return Err(format!("{field} must be a non-empty string"));
    }
    if value.chars().count() > MAX_STRING_CHARS {
        return Err(format!(
            "{field} exceeds {MAX_STRING_CHARS} chars ({} chars)",
            value.chars().count()
        ));
    }
    Ok(())
}

/// Optional bounded string.
pub fn check_optional_bounded(value: &Option<String>, field: &str) -> Result<(), String> {
    if let Some(v) = value {
        check_bounded(v, field)?;
    }
    Ok(())
}

/// Parse a `NS=REF` native binding spec: split on the FIRST `=` (namespaces
/// may contain `:`). Both sides must be non-empty bounded strings.
pub fn parse_native_spec(spec: &str) -> Result<(String, String), String> {
    let (ns, reference) = spec
        .split_once('=')
        .ok_or_else(|| format!("invalid --native spec {spec:?}: expected NS=REF"))?;
    check_bounded(ns, "session_namespace")?;
    check_bounded(reference, "session_ref")?;
    Ok((ns.to_string(), reference.to_string()))
}

/// Parse a `K=V` pair (surface-ref / external-ref flags).
pub fn parse_kv(spec: &str, flag: &str) -> Result<(String, String), String> {
    let (k, v) = spec
        .split_once('=')
        .ok_or_else(|| format!("invalid {flag} spec {spec:?}: expected K=V"))?;
    check_bounded(k, flag)?;
    check_bounded(v, flag)?;
    Ok((k.to_string(), v.to_string()))
}

pub fn one_of(value: &str, allowed: &[&str], field: &str) -> Result<String, String> {
    if allowed.contains(&value) {
        Ok(value.to_string())
    } else {
        Err(format!(
            "invalid {field} {value:?}: expected one of {}",
            allowed.join(", ")
        ))
    }
}

// --- records ------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Objective {
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParentLink {
    pub session_id: String,
    pub relationship: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeBinding {
    pub binding_id: String,
    pub kind: String,
    pub session_namespace: String,
    pub session_ref: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub first_seen_at: String,
    pub last_seen_at: String,
    pub status: String,
    pub source: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenerationRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<f64>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionSurface {
    pub kind: String,
    #[serde(default)]
    pub refs: IndexMap<String, String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalRef {
    pub kind: String,
    pub value: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionRef {
    pub seq: u64,
    pub observed_at: String,
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub surface: ExecutionSurface,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<GenerationRef>,
    #[serde(default)]
    pub external: Vec<ExternalRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub contract: String,
    pub id: String,
    pub revision: u64,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub origin: String,
    #[serde(default)]
    pub objective: Objective,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ParentLink>,
    #[serde(default)]
    pub bindings: Vec<NativeBinding>,
    #[serde(default)]
    pub executions: Vec<ExecutionRef>,
    #[serde(default)]
    pub external_refs: Vec<ExternalRef>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl Session {
    pub fn is_closed(&self) -> bool {
        self.status == "closed"
    }

    pub fn find_binding(&self, binding_id: &str) -> Option<usize> {
        self.bindings
            .iter()
            .position(|b| b.binding_id == binding_id)
    }
}

// --- construction ---------------------------------------------------------------

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub fn empty_objective() -> Objective {
    Objective::default()
}

pub fn new_session(origin: &str, objective: Objective, parent: Option<ParentLink>) -> Session {
    let now = now_iso();
    Session {
        contract: CONTRACT.to_string(),
        id: new_session_id(),
        revision: 1,
        status: "active".to_string(),
        created_at: now.clone(),
        updated_at: now,
        origin: origin.to_string(),
        objective,
        parent,
        bindings: Vec::new(),
        executions: Vec::new(),
        external_refs: Vec::new(),
        extra: IndexMap::new(),
    }
}

pub fn new_binding(
    kind: &str,
    session_namespace: &str,
    session_ref: &str,
    run_ref: Option<String>,
    cwd: Option<String>,
    source: &str,
) -> NativeBinding {
    let now = now_iso();
    NativeBinding {
        binding_id: new_binding_id(),
        kind: kind.to_string(),
        session_namespace: session_namespace.to_string(),
        session_ref: session_ref.to_string(),
        run_ref,
        cwd,
        first_seen_at: now.clone(),
        last_seen_at: now,
        status: "active".to_string(),
        source: source.to_string(),
        extra: IndexMap::new(),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn new_execution(
    runtime: &str,
    host: Option<String>,
    surface: ExecutionSurface,
    route: Option<String>,
    cwd: Option<String>,
    generation: Option<GenerationRef>,
    external: Vec<ExternalRef>,
    intent: &str,
    note: Option<String>,
) -> ExecutionRef {
    ExecutionRef {
        seq: 0, // assigned by the caller (per-session monotonic)
        observed_at: now_iso(),
        runtime: runtime.to_string(),
        host,
        surface,
        route,
        cwd,
        generation,
        external,
        intent: Some(intent.to_string()),
        note,
        extra: IndexMap::new(),
    }
}

pub fn external_ref(kind: &str, value: &str) -> ExternalRef {
    ExternalRef {
        kind: kind.to_string(),
        value: value.to_string(),
        extra: IndexMap::new(),
    }
}

// --- wire emission ---------------------------------------------------------------

fn opt_string(value: &Option<String>) -> Value {
    value.clone().map(Value::String).unwrap_or(Value::Null)
}

pub fn binding_json(binding: &NativeBinding) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("binding_id".into(), json_str(&binding.binding_id));
    map.insert("kind".into(), json_str(&binding.kind));
    map.insert(
        "session_namespace".into(),
        json_str(&binding.session_namespace),
    );
    map.insert("session_ref".into(), json_str(&binding.session_ref));
    map.insert("run_ref".into(), opt_string(&binding.run_ref));
    map.insert("cwd".into(), opt_string(&binding.cwd));
    map.insert("first_seen_at".into(), json_str(&binding.first_seen_at));
    map.insert("last_seen_at".into(), json_str(&binding.last_seen_at));
    map.insert("status".into(), json_str(&binding.status));
    map.insert("source".into(), json_str(&binding.source));
    for (k, v) in &binding.extra {
        map.insert(k.clone(), v.clone());
    }
    Value::Object(map)
}

pub fn execution_json(exec: &ExecutionRef) -> Value {
    let mut surface = serde_json::Map::new();
    surface.insert("kind".into(), json_str(&exec.surface.kind));
    surface.insert(
        "refs".into(),
        Value::Object(
            exec.surface
                .refs
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect(),
        ),
    );
    for (k, v) in &exec.surface.extra {
        surface.insert(k.clone(), v.clone());
    }

    let mut map = serde_json::Map::new();
    map.insert("seq".into(), Value::from(exec.seq));
    map.insert("observed_at".into(), json_str(&exec.observed_at));
    map.insert("runtime".into(), json_str(&exec.runtime));
    map.insert("host".into(), opt_string(&exec.host));
    map.insert("surface".into(), Value::Object(surface));
    map.insert("route".into(), opt_string(&exec.route));
    map.insert("cwd".into(), opt_string(&exec.cwd));
    if let Some(gen) = &exec.generation {
        let mut g = serde_json::Map::new();
        g.insert("agent_session".into(), opt_string(&gen.agent_session));
        g.insert(
            "seq".into(),
            gen.seq.map(Value::from).unwrap_or(Value::Null),
        );
        for (k, v) in &gen.extra {
            g.insert(k.clone(), v.clone());
        }
        map.insert("generation".into(), Value::Object(g));
    }
    map.insert(
        "external".into(),
        Value::Array(exec.external.iter().map(external_ref_json).collect()),
    );
    map.insert("intent".into(), opt_string(&exec.intent));
    map.insert("note".into(), opt_string(&exec.note));
    for (k, v) in &exec.extra {
        map.insert(k.clone(), v.clone());
    }
    Value::Object(map)
}

pub fn external_ref_json(reference: &ExternalRef) -> Value {
    let mut map = serde_json::Map::new();
    map.insert("kind".into(), json_str(&reference.kind));
    map.insert("value".into(), json_str(&reference.value));
    for (k, v) in &reference.extra {
        map.insert(k.clone(), v.clone());
    }
    Value::Object(map)
}

fn json_str(s: &str) -> Value {
    Value::String(s.to_string())
}

/// Full session record on the wire (contract §Model field order).
pub fn session_json(session: &Session) -> Value {
    let mut objective = serde_json::Map::new();
    objective.insert(
        "refs".into(),
        Value::Array(session.objective.refs.iter().map(|r| json_str(r)).collect()),
    );
    objective.insert("note".into(), opt_string(&session.objective.note));
    for (k, v) in &session.objective.extra {
        objective.insert(k.clone(), v.clone());
    }

    let mut map = serde_json::Map::new();
    map.insert("contract".into(), json_str(&session.contract));
    map.insert("id".into(), json_str(&session.id));
    map.insert("revision".into(), Value::from(session.revision));
    map.insert("status".into(), json_str(&session.status));
    map.insert("created_at".into(), json_str(&session.created_at));
    map.insert("updated_at".into(), json_str(&session.updated_at));
    map.insert("origin".into(), json_str(&session.origin));
    map.insert("objective".into(), Value::Object(objective));
    map.insert(
        "parent".into(),
        session
            .parent
            .as_ref()
            .map(|p| {
                let mut pm = serde_json::Map::new();
                pm.insert("session_id".into(), json_str(&p.session_id));
                pm.insert("relationship".into(), json_str(&p.relationship));
                for (k, v) in &p.extra {
                    pm.insert(k.clone(), v.clone());
                }
                Value::Object(pm)
            })
            .unwrap_or(Value::Null),
    );
    map.insert(
        "bindings".into(),
        Value::Array(session.bindings.iter().map(binding_json).collect()),
    );
    map.insert(
        "executions".into(),
        Value::Array(session.executions.iter().map(execution_json).collect()),
    );
    map.insert(
        "external_refs".into(),
        Value::Array(
            session
                .external_refs
                .iter()
                .map(external_ref_json)
                .collect(),
        ),
    );
    for (k, v) in &session.extra {
        map.insert(k.clone(), v.clone());
    }
    Value::Object(map)
}

/// Compact row for `list` (contract §list). `archived` is emitted
/// only when true — live summaries stay byte-identical to v1.
pub fn summary_json(session: &Session, archived: bool) -> Value {
    let last_runtime = session.executions.last().map(|e| e.runtime.clone());
    let mut map = serde_json::Map::new();
    map.insert("id".into(), json_str(&session.id));
    map.insert("status".into(), json_str(&session.status));
    map.insert("revision".into(), Value::from(session.revision));
    map.insert("origin".into(), json_str(&session.origin));
    map.insert(
        "parent".into(),
        session
            .parent
            .as_ref()
            .map(|p| json_str(&p.session_id))
            .unwrap_or(Value::Null),
    );
    map.insert("created_at".into(), json_str(&session.created_at));
    map.insert("updated_at".into(), json_str(&session.updated_at));
    map.insert(
        "bindings".into(),
        Value::from(session.bindings.len() as u64),
    );
    map.insert(
        "executions".into(),
        Value::from(session.executions.len() as u64),
    );
    map.insert(
        "last_runtime".into(),
        last_runtime.map(Value::String).unwrap_or(Value::Null),
    );
    if archived {
        map.insert("archived".into(), Value::Bool(true));
    }
    Value::Object(map)
}
