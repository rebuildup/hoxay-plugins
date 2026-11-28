//! Persistent task/run registry for rebuildup.automations — Rust port
//! of `src/state.ts`.
//!
//! Stored as a single JSON document under the plugin state dir
//! (`HERDR_PLUGIN_STATE_DIR`, falling back to the platform state dir for
//! external clients). Tasks and runs are namespaced per herdr session —
//! `hostname + canonical socket path` — so schedules never leak across
//! sessions/hosts (contract §State and identity).
//!
//! Writes are serialized through an exclusive lock file and committed
//! via tmp+rename (AGENTS §4). Maps are `IndexMap`s so iteration order
//! matches the TS `Record`/`Object.values` insertion-order semantics —
//! tick/fire ordering depends on it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hoxay_herdr_client::dirs::plugin_dirs;
use indexmap::IndexMap;
use serde_json::Value;

use crate::model::{
    parse_stored_driver, parse_stored_pending_event, parse_stored_run, parse_stored_task,
    AutomationsError, DriverRecord, PendingEventMark, RunRecord, TaskRecord, PLUGIN_ID,
    STATE_SCHEMA_VERSION,
};

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

/// Per-session registry: tasks by id, runs by id, drivers by id.
#[derive(Debug, Clone, Default)]
pub struct SessionRegistry {
    pub tasks: IndexMap<String, TaskRecord>,
    pub runs: IndexMap<String, RunRecord>,
    pub drivers: IndexMap<String, DriverRecord>,
    /// Undrained herdr event marks recorded by the hook, consumed lazily
    /// by the next `tick` (#146).
    pub pending_events: Vec<PendingEventMark>,
    /// Count of marks dropped at the `MAX_PENDING_EVENTS` cap.
    pub pending_events_dropped: i64,
}

#[derive(Debug, Clone, Default)]
pub struct AutomationsState {
    pub version: u64,
    pub sessions: IndexMap<String, SessionRegistry>,
}

impl AutomationsState {
    pub fn empty() -> Self {
        Self {
            version: STATE_SCHEMA_VERSION,
            sessions: IndexMap::new(),
        }
    }
}

/// Per-session registry, created on demand for writes.
pub fn session_registry<'a>(
    state: &'a mut AutomationsState,
    session_key: &str,
) -> &'a mut SessionRegistry {
    state
        .sessions
        .entry(session_key.to_string())
        .or_default()
}

/// Read-only lookup; `None` when the session has no registry yet.
pub fn peek_registry<'a>(
    state: &'a AutomationsState,
    session_key: &str,
) -> Option<&'a SessionRegistry> {
    state.sessions.get(session_key)
}

/// Session discriminator: hostname plus the canonical (symlink-resolved)
/// socket path — identical convention to rebuildup.inbox/checkpoints.
/// An explicit socket path wins verbatim; otherwise the target resolves
/// through the normal precedence (`--session` → ambient env → default).
pub fn session_key_for(
    session: Option<&str>,
    socket_path: Option<&str>,
) -> Result<String, hoxay_herdr_client::target::TargetResolutionError> {
    if let Some(sp) = socket_path {
        if !sp.trim().is_empty() {
            let canonical = std::fs::canonicalize(sp)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| absolute_path(sp));
            return Ok(format!(
                "{} {}",
                hoxay_herdr_client::target::hostname(),
                canonical
            ));
        }
    }
    hoxay_herdr_client::target::session_key_for(
        &hoxay_herdr_client::target::ResolveTargetOptions {
            session: session.map(str::to_string),
            socket_path: None,
            mutation: false,
        },
    )
}

fn absolute_path(p: &str) -> String {
    let path = Path::new(p);
    if path.is_absolute() {
        p.to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p).to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    }
}

pub fn state_file_path() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None).state_dir.join("state.json")
}

fn lock_path() -> PathBuf {
    let mut p = state_file_path().into_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

#[derive(Debug)]
pub enum StateError {
    /// Structured plugin error (state_corrupt, lock_timeout, ...).
    Automations(AutomationsError),
    Other(String),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateError::Automations(e) => write!(f, "{}", e.message),
            StateError::Other(m) => write!(f, "{m}"),
        }
    }
}
impl std::error::Error for StateError {}

impl From<AutomationsError> for StateError {
    fn from(e: AutomationsError) -> Self {
        StateError::Automations(e)
    }
}

fn err_other(msg: impl Into<String>) -> StateError {
    StateError::Other(msg.into())
}

pub fn load_state() -> Result<AutomationsState, StateError> {
    let file = state_file_path();
    let raw = match fs::read_to_string(&file) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(AutomationsState::empty())
        }
        Err(e) => return Err(err_other(e.to_string())),
    };
    let parsed: Value = serde_json::from_str(&raw).map_err(|e| err_other(e.to_string()))?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| err_other("state file is not an object"))?;
    let version = obj.get("version").and_then(|v| v.as_u64()).unwrap_or(0);
    let sessions_v = obj.get("sessions");
    let sessions_obj = match sessions_v {
        Some(v) if v.is_object() => v.as_object().unwrap(),
        _ => return Ok(AutomationsState::empty()),
    };
    if version != STATE_SCHEMA_VERSION {
        return Ok(AutomationsState::empty());
    }
    let mut sessions = IndexMap::new();
    for (key, value) in sessions_obj {
        let v = value.as_object().ok_or_else(|| {
            AutomationsError::new(
                "state_corrupt",
                format!("session '{}' registry is not an object", key),
            )
        })?;
        let tasks_raw = v.get("tasks").filter(|t| t.is_object()).cloned().unwrap_or(Value::Object(serde_json::Map::new()));
        let runs_raw = v.get("runs").filter(|t| t.is_object()).cloned().unwrap_or(Value::Object(serde_json::Map::new()));
        let drivers_raw = v.get("drivers").filter(|t| t.is_object()).cloned().unwrap_or(Value::Object(serde_json::Map::new()));
        let pending_raw = match v.get("pending_events") {
            Some(p) if p.is_array() => p.as_array().unwrap().clone(),
            Some(Value::Null) | None => Vec::new(),
            _ => {
                return Err(AutomationsError::new(
                    "state_corrupt",
                    format!("session '{}' registry pending_events is not an array", key),
                )
                .into())
            }
        };
        let dropped = v.get("pending_events_dropped");
        let pending_events_dropped = match dropped {
            None | Some(Value::Null) => 0,
            Some(d) => match d.as_f64() {
                Some(n) if n.fract() == 0.0 && n >= 0.0 => n as i64,
                _ => {
                    return Err(AutomationsError::new(
                        "state_corrupt",
                        format!(
                            "session '{}' registry pending_events_dropped invalid",
                            key
                        ),
                    )
                    .into())
                }
            },
        };
        let mut registry = SessionRegistry {
            pending_events_dropped,
            ..SessionRegistry::default()
        };
        if let Some(map) = tasks_raw.as_object() {
            for (id, task) in map {
                registry.tasks.insert(id.clone(), parse_stored_task(task)?);
            }
        }
        if let Some(map) = runs_raw.as_object() {
            for (id, run) in map {
                registry.runs.insert(id.clone(), parse_stored_run(run)?);
            }
        }
        if let Some(map) = drivers_raw.as_object() {
            for (id, driver) in map {
                registry
                    .drivers
                    .insert(id.clone(), parse_stored_driver(driver)?);
            }
        }
        for mark in pending_raw {
            registry.pending_events.push(parse_stored_pending_event(&mark)?);
        }
        sessions.insert(key.clone(), registry);
    }
    Ok(AutomationsState {
        version: STATE_SCHEMA_VERSION,
        sessions,
    })
}

fn acquire_lock(file: &Path) -> Result<(), StateError> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| err_other(e.to_string()))?;
    }
    let deadline = Instant::now() + Duration::from_millis(LOCK_TIMEOUT_MS);
    loop {
        match fs::OpenOptions::new().write(true).create_new(true).open(file) {
            Ok(mut handle) => {
                let body = format!(
                    "{}",
                    serde_json::json!({
                        "pid": std::process::id(),
                        "at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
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
                    return Err(StateError::Automations(AutomationsError::new(
                        "lock_timeout",
                        "automations state lock timed out; another command may be running",
                    )));
                }
                std::thread::sleep(Duration::from_millis(LOCK_RETRY_MS));
            }
            Err(err) => return Err(err_other(err.to_string())),
        }
    }
}

fn release_lock(file: &Path) {
    let _ = fs::remove_file(file);
}

fn registry_json(registry: &SessionRegistry) -> Value {
    let tasks: serde_json::Map<String, Value> = registry
        .tasks
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect();
    let runs: serde_json::Map<String, Value> = registry
        .runs
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect();
    let drivers: serde_json::Map<String, Value> = registry
        .drivers
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::to_value(v).unwrap_or(Value::Null)))
        .collect();
    let pending: Vec<Value> = registry
        .pending_events
        .iter()
        .map(|m| serde_json::to_value(m).unwrap_or(Value::Null))
        .collect();
    serde_json::json!({
        "tasks": Value::Object(tasks),
        "runs": Value::Object(runs),
        "drivers": Value::Object(drivers),
        "pending_events": pending,
        "pending_events_dropped": registry.pending_events_dropped,
    })
}

fn write_state(state: &AutomationsState) -> Result<(), StateError> {
    let file = state_file_path();
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| err_other(e.to_string()))?;
    }
    let mut sessions = serde_json::Map::new();
    for (key, registry) in &state.sessions {
        sessions.insert(key.clone(), registry_json(registry));
    }
    let value = serde_json::json!({
        "version": STATE_SCHEMA_VERSION,
        "sessions": Value::Object(sessions),
    });
    let tmp = format!("{}.tmp-{}", file.to_string_lossy(), std::process::id());
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&value).map_err(|e| err_other(e.to_string()))?
    );
    fs::write(&tmp, body).map_err(|e| err_other(e.to_string()))?;
    fs::rename(&tmp, &file).map_err(|e| err_other(e.to_string()))?;
    Ok(())
}

/// Read-modify-write under the exclusive lock; the mutation runs against
/// the freshly loaded state and the result is committed via tmp+rename.
/// `mutate` is synchronous — keep it short (same convention as TS).
pub fn update_state<T, F>(mutate: F) -> Result<T, StateError>
where
    F: FnOnce(&mut AutomationsState) -> Result<T, StateError>,
{
    let lock = lock_path();
    acquire_lock(&lock)?;
    let result = (|| {
        let mut state = load_state()?;
        let result = mutate(&mut state)?;
        write_state(&state)?;
        Ok::<T, StateError>(result)
    })();
    release_lock(&lock);
    result
}
