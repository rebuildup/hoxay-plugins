//! Persistent project registry for rebuildup.projects — Rust port of
//! `plugins/projects/src/state.ts`.
//!
//! Stored as a single JSON document under the plugin state dir
//! (`HERDR_PLUGIN_STATE_DIR`, falling back to the platform state dir for
//! external clients). The registry is host-global — projects span herdr
//! sessions — so entries are NOT namespaced per session. Writes are
//! serialized through an exclusive lock file and committed via
//! tmp+rename (AGENTS §4), same shape as plugins/checkpoints.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use hoxay_herdr_client::dirs::plugin_dirs;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const PLUGIN_ID: &str = "rebuildup.projects";
pub const STATE_SCHEMA_VERSION: u64 = 1;
pub const SETTINGS_SCHEMA_VERSION: u64 = 1;

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRepo {
    /// Absolute repo root (worktree root for linked worktrees).
    pub root: String,
    /// Normalized remote identity (host/path), null when no remote.
    pub remote: Option<String>,
    pub added_at: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub title: String,
    pub repos: Vec<ProjectRepo>,
    pub pinned: bool,
    pub archived: bool,
    pub created_at: String,
    pub updated_at: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Pending auto-trigger mark recorded by the `worktree.created` hook
/// (#180). One mark per delivered event; drained lazily by the next
/// `scripts`-family CLI invocation (mark+drain, ADR-0002).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingTriggerMark {
    /// Canonical dotted event name; v1 only records `worktree.created`.
    pub event: String,
    pub received_at: String,
    ///
    /// Socket the emitting herdr session resolved to at hook time. The
    /// drain runs triggered scripts against THIS socket regardless of
    /// which session the draining CLI targets.
    pub socket_path: String,
    /// Absolute checkout path from the event's `worktree.path`.
    pub worktree_path: String,
    /// `workspace.workspace_id` from the event payload, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Raw event `data` payload, kept for audit/future triggers.
    #[serde(default)]
    pub data: Map<String, Value>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectsState {
    pub version: u64,
    pub projects: IndexMap<String, Project>,
    /// Undrained auto-trigger marks; optional on disk — registries
    /// written before #180 lack the fields and load as empty/zero.
    #[serde(default)]
    pub pending_triggers: Vec<PendingTriggerMark>,
    /// Count of marks dropped at the pending-triggers cap.
    #[serde(default)]
    pub pending_triggers_dropped: i64,
    /// Drained inbox organize-transition cursors (#182, ADR-0029), keyed
    /// by the inbox `session_key` verbatim. Value is the last `head_seq`
    /// fully processed.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub settle_cursors: IndexMap<String, f64>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

pub fn empty_state() -> ProjectsState {
    ProjectsState {
        version: STATE_SCHEMA_VERSION,
        projects: IndexMap::new(),
        pending_triggers: Vec::new(),
        pending_triggers_dropped: 0,
        settle_cursors: IndexMap::new(),
        extra: IndexMap::new(),
    }
}

/// Project-scoped settings override keys the plugin will store.
pub const SETTINGS_ALLOW_LIST: &[&str] = &[
    "defaultProjectScripts",
    "defaultThreadEnvMode",
    "worktreeSubmodules",
    "worktreeCleanup",
    "display.title",
    "display.iconPath",
];

pub fn allow_list() -> HashSet<&'static str> {
    SETTINGS_ALLOW_LIST.iter().copied().collect()
}

pub fn state_file_path() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None).state_dir.join("state.json")
}

fn lock_path() -> PathBuf {
    let mut p = state_file_path().into_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

pub fn load_state() -> Result<ProjectsState, StateError> {
    match fs::read_to_string(state_file_path()) {
        Ok(raw) => {
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| StateError::Other(format!("state.json parse: {e}")))?;
            let version_ok = parsed.get("version").and_then(Value::as_u64)
                == Some(STATE_SCHEMA_VERSION);
            let projects_ok = parsed.get("projects").map(|p| p.is_object()).unwrap_or(false);
            if !version_ok || !projects_ok {
                return Ok(empty_state());
            }
            let mut state = empty_state();
            if let Ok(map) = serde_json::from_value::<IndexMap<String, Project>>(
                parsed.get("projects").cloned().unwrap_or(Value::Null),
            ) {
                state.projects = map;
            }
            // Pending marks: malformed entries drop individually rather
            // than failing the whole registry.
            if let Some(arr) = parsed.get("pending_triggers").and_then(Value::as_array) {
                for item in arr {
                    let valid = item
                        .get("event")
                        .map(|v| v.is_string())
                        .unwrap_or(false)
                        && item
                            .get("worktree_path")
                            .map(|v| v.is_string())
                            .unwrap_or(false)
                        && item
                            .get("socket_path")
                            .map(|v| v.is_string())
                            .unwrap_or(false);
                    if valid {
                        if let Ok(mark) = serde_json::from_value::<PendingTriggerMark>(
                            item.clone(),
                        ) {
                            state.pending_triggers.push(mark);
                        }
                    }
                }
            }
            if let Some(dropped) = parsed.get("pending_triggers_dropped").and_then(Value::as_i64)
            {
                if dropped >= 0 {
                    state.pending_triggers_dropped = dropped;
                }
            }
            if let Some(cursors) = parsed.get("settle_cursors") {
                if let Some(obj) = cursors.as_object() {
                    for (key, value) in obj {
                        if let Some(n) = value.as_f64() {
                            if n.fract() == 0.0 && n >= 0.0 {
                                state.settle_cursors.insert(key.clone(), n);
                            }
                        }
                    }
                }
            }
            Ok(state)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(empty_state()),
        Err(err) => Err(StateError::Other(err.to_string())),
    }
}

#[derive(Debug)]
pub enum StateError {
    Other(String),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateError::Other(m) => write!(f, "{m}"),
        }
    }
}
impl std::error::Error for StateError {}

fn acquire_lock(file: &Path) -> Result<(), StateError> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    let deadline = Instant::now() + Duration::from_millis(LOCK_TIMEOUT_MS);
    loop {
        match fs::OpenOptions::new().write(true).create_new(true).open(file) {
            Ok(mut handle) => {
                let body = format!(
                    "{}",
                    serde_json::json!({
                        "pid": std::process::id(),
                        "at": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    })
                );
                let _ = handle.write_all(body.as_bytes());
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(file)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .map(|age| age > Duration::from_millis(LOCK_STALE_MS))
                    .unwrap_or(false);
                if stale {
                    let _ = fs::remove_file(file);
                    continue;
                }
                if Instant::now() > deadline {
                    return Err(StateError::Other(
                        "projects state lock timed out; another command may be running"
                            .to_string(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(LOCK_RETRY_MS));
            }
            Err(err) => return Err(StateError::Other(err.to_string())),
        }
    }
}

fn release_lock(file: &Path) {
    let _ = fs::remove_file(file);
}

/// Serialize `state` to the state file (tmp+rename). Caller must hold
/// the lock.
fn write_state(state: &ProjectsState) -> Result<(), StateError> {
    let file = state_file_path();
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    // Field order must match the TS literal order in `loadState`'s return:
    // version, projects, pending_triggers, pending_triggers_dropped,
    // settle_cursors (when non-empty), then extras.
    let mut map = serde_json::Map::new();
    map.insert("version".into(), Value::from(state.version));
    let mut projects = serde_json::Map::new();
    for (id, p) in &state.projects {
        projects.insert(id.clone(), serde_json::to_value(p).unwrap_or(Value::Null));
    }
    map.insert("projects".into(), Value::Object(projects));
    map.insert(
        "pending_triggers".into(),
        serde_json::to_value(&state.pending_triggers)
            .unwrap_or_else(|_| Value::Array(vec![])),
    );
    map.insert(
        "pending_triggers_dropped".into(),
        Value::from(state.pending_triggers_dropped),
    );
    if !state.settle_cursors.is_empty() {
        let mut cursors = serde_json::Map::new();
        for (k, v) in &state.settle_cursors {
            cursors.insert(k.clone(), Value::from(*v));
        }
        map.insert("settle_cursors".into(), Value::Object(cursors));
    }
    for (k, v) in &state.extra {
        map.insert(k.clone(), v.clone());
    }
    let tmp = format!("{}.tmp-{}", file.to_string_lossy(), std::process::id());
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&Value::Object(map))
            .map_err(|e| StateError::Other(e.to_string()))?
    );
    fs::write(&tmp, body).map_err(|e| StateError::Other(e.to_string()))?;
    fs::rename(&tmp, &file).map_err(|e| StateError::Other(e.to_string()))?;
    Ok(())
}

/// Read-modify-write under the exclusive lock.
pub fn update_state<T, F>(mutate: F) -> Result<T, StateError>
where
    F: FnOnce(&mut ProjectsState) -> T,
{
    let lock = lock_path();
    acquire_lock(&lock)?;
    let result = (|| {
        let mut state = load_state()?;
        let result = mutate(&mut state);
        write_state(&state)?;
        Ok::<T, StateError>(result)
    })();
    release_lock(&lock);
    result
}

// --- Project settings overrides -------------------------------------------
//
// One JSON document per project under `<stateDir>/settings/<id>.json`,
// same single-writer lock + tmp+rename discipline as the registry.
// Values are stored verbatim as strings.

pub type ProjectSettings = IndexMap<String, Value>;

pub fn settings_file_path(project_id: &str) -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None)
        .state_dir
        .join("settings")
        .join(format!("{project_id}.json"))
}

fn settings_lock_path() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None)
        .state_dir
        .join("settings.lock")
}

pub fn load_settings(project_id: &str) -> Result<ProjectSettings, StateError> {
    let raw = match fs::read_to_string(settings_file_path(project_id)) {
        Ok(r) => r,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(IndexMap::new()),
        Err(err) => return Err(StateError::Other(err.to_string())),
    };
    // Overrides are non-authoritative: a corrupt file reads as empty.
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(IndexMap::new()),
    };
    if !parsed.get("settings").map(|s| s.is_object()).unwrap_or(false) {
        return Ok(IndexMap::new());
    }
    let mut out = IndexMap::new();
    if let Some(obj) = parsed.get("settings").and_then(Value::as_object) {
        for (k, v) in obj {
            out.insert(k.clone(), v.clone());
        }
    }
    Ok(out)
}

pub fn update_settings<T, F>(project_id: &str, mutate: F) -> Result<T, StateError>
where
    F: FnOnce(&mut ProjectSettings) -> T,
{
    let lock = settings_lock_path();
    acquire_lock(&lock)?;
    let result = (|| {
        let mut settings = load_settings(project_id)?;
        let result = mutate(&mut settings);
        let target = settings_file_path(project_id);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
        }
        let file = serde_json::json!({
            "version": SETTINGS_SCHEMA_VERSION,
            "settings": settings,
        });
        let tmp = format!("{}.tmp-{}", target.to_string_lossy(), std::process::id());
        let body = format!(
            "{}\n",
            serde_json::to_string_pretty(&file).map_err(|e| StateError::Other(e.to_string()))?
        );
        fs::write(&tmp, body).map_err(|e| StateError::Other(e.to_string()))?;
        fs::rename(&tmp, &target).map_err(|e| StateError::Other(e.to_string()))?;
        Ok::<T, StateError>(result)
    })();
    release_lock(&lock);
    result
}

/// Serialize a `Project` for payload emission.
pub fn project_json(p: &Project) -> Value {
    serde_json::to_value(p).unwrap_or(Value::Null)
}

/// Current time as ISO-8601 with milliseconds (`toISOString` shape).
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
