//! Persistent session registry for rebuildup.sessions — single
//! `state.json` under the resolved state dir, exclusive lock file +
//! tmp+rename writes (inbox/projects/handoff/checkpoints discipline,
//! AGENTS §4). Reads are O(records); there is no daemon or index
//! service.
//!
//! State dir resolution (contract §State directory):
//! `--state-dir` → `SESSION_STATE_DIR` → platform default
//! (`$XDG_STATE_HOME/hoxay/session` or `~/.local/state/hoxay/session`;
//! `%LOCALAPPDATA%\hoxay\session` on Windows). `HERDR_PLUGIN_STATE_DIR`
//! is deliberately NOT honored: herdr sets it per plugin invocation,
//! which would split the ledger between plugin-runtime callers
//! (hoxay `plugin_call`) and direct CLI callers (Agent Router,
//! handoff, scripts). One caller-independent store is the contract.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hoxay_herdr_client::dirs::env_nonempty;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{now_iso, Session, MAX_SESSIONS, PLUGIN_ID};

pub const STATE_SCHEMA_VERSION: u64 = 1;

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionsState {
    pub version: u64,
    #[serde(default)]
    pub sessions: IndexMap<String, Session>,
    /// Cumulative count of sessions evicted by the record cap. Reads
    /// surface it as `dropped` so eviction is never silent (same
    /// honesty rule as handoff's 500-cap).
    #[serde(default)]
    pub evicted_total: u64,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

pub fn empty_state() -> SessionsState {
    SessionsState {
        version: STATE_SCHEMA_VERSION,
        sessions: IndexMap::new(),
        evicted_total: 0,
        extra: IndexMap::new(),
    }
}

/// Resolve the state directory. `flag` is the `--state-dir` CLI value.
pub fn resolve_state_dir(flag: Option<&str>) -> PathBuf {
    if let Some(dir) = flag.map(str::trim).filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = env_nonempty("SESSION_STATE_DIR") {
        return PathBuf::from(dir);
    }
    platform_default_state_dir()
}

fn platform_default_state_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(local) = env_nonempty("LOCALAPPDATA") {
            return Path::new(&local).join("hoxay").join("session");
        }
        if let Some(profile) = env_nonempty("USERPROFILE") {
            return Path::new(&profile)
                .join("AppData")
                .join("Local")
                .join("hoxay")
                .join("session");
        }
    }
    if let Some(xdg) = env_nonempty("XDG_STATE_HOME") {
        return Path::new(&xdg).join("hoxay").join("session");
    }
    if let Some(home) = env_nonempty("HOME") {
        return Path::new(&home)
            .join(".local")
            .join("state")
            .join("hoxay")
            .join("session");
    }
    env_nonempty("TMPDIR")
        .map(|t| Path::new(&t).join("hoxay-session"))
        .unwrap_or_else(|| PathBuf::from("/tmp/hoxay-session"))
}

pub fn state_file_path(state_dir: &Path) -> PathBuf {
    state_dir.join("state.json")
}

fn lock_path(state_dir: &Path) -> PathBuf {
    let mut p = state_file_path(state_dir).into_os_string();
    p.push(".lock");
    PathBuf::from(p)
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

pub fn load_state(state_dir: &Path) -> Result<SessionsState, StateError> {
    match fs::read_to_string(state_file_path(state_dir)) {
        Ok(raw) => {
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| StateError::Other(format!("state.json parse: {e}")))?;
            let version_ok =
                parsed.get("version").and_then(Value::as_u64) == Some(STATE_SCHEMA_VERSION);
            let sessions_ok = parsed
                .get("sessions")
                .map(|s| s.is_object())
                .unwrap_or(false);
            if !version_ok || !sessions_ok {
                return Ok(empty_state());
            }
            let mut state = empty_state();
            if let Ok(map) = serde_json::from_value::<IndexMap<String, Session>>(
                parsed.get("sessions").cloned().unwrap_or(Value::Null),
            ) {
                state.sessions = map;
            }
            state.evicted_total = parsed
                .get("evicted_total")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(state)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(empty_state()),
        Err(err) => Err(StateError::Other(err.to_string())),
    }
}

fn acquire_lock(file: &Path) -> Result<(), StateError> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    let deadline = Instant::now() + Duration::from_millis(LOCK_TIMEOUT_MS);
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)
        {
            Ok(mut handle) => {
                let body = format!(
                    "{}",
                    serde_json::json!({
                        "pid": std::process::id(),
                        "plugin": PLUGIN_ID,
                        "at": now_iso(),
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
                        "sessions state lock timed out; another command may be running".to_string(),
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

fn write_state(state: &SessionsState, state_dir: &Path) -> Result<(), StateError> {
    let file = state_file_path(state_dir);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(state).map_err(|e| StateError::Other(e.to_string()))?
    );
    let tmp = format!("{}.tmp-{}", file.to_string_lossy(), std::process::id());
    fs::write(&tmp, body).map_err(|e| StateError::Other(e.to_string()))?;
    fs::rename(&tmp, &file).map_err(|e| StateError::Other(e.to_string()))?;
    Ok(())
}

/// Evict down to MAX_SESSIONS: closed sessions by oldest `updated_at`
/// first, then any status by oldest `updated_at`. Returns the number
/// evicted. Caller holds the lock.
fn enforce_cap(state: &mut SessionsState) -> usize {
    let mut evicted = 0usize;
    while state.sessions.len() > MAX_SESSIONS {
        // Find the oldest updated_at among closed; fall back to oldest
        // overall when no closed session remains.
        let victim = state
            .sessions
            .iter()
            .filter(|(_, s)| s.is_closed())
            .min_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at))
            .map(|(id, _)| id.clone())
            .or_else(|| {
                state
                    .sessions
                    .iter()
                    .min_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at))
                    .map(|(id, _)| id.clone())
            });
        let Some(id) = victim else { break };
        state.sessions.shift_remove(&id);
        evicted += 1;
    }
    if evicted > 0 {
        state.evicted_total += evicted as u64;
    }
    evicted
}

/// Read-modify-write under the exclusive lock. `mutate` runs while the
/// lock is held; on `Ok` the cap is enforced and the file rewritten,
/// on `Err` nothing is written. Returns `(value, evicted_count)`.
/// `E: From<StateError>` lets callers fold lock/load/write failures
/// into their own error type.
pub fn update_state<T, E, F>(state_dir: &Path, mutate: F) -> Result<(T, usize), E>
where
    F: FnOnce(&mut SessionsState) -> Result<T, E>,
    E: From<StateError>,
{
    let lock = lock_path(state_dir);
    acquire_lock(&lock).map_err(E::from)?;
    let result = (|| -> Result<(T, usize), E> {
        let mut state = load_state(state_dir).map_err(E::from)?;
        let result = mutate(&mut state)?;
        let evicted = enforce_cap(&mut state);
        write_state(&state, state_dir).map_err(E::from)?;
        Ok((result, evicted))
    })();
    release_lock(&lock);
    result
}

/// Locate the session that actively owns a `(namespace, ref)` pair.
/// Superseded bindings do not own the pair (contract invariant 1).
pub fn active_binding_owner<'a>(
    state: &'a SessionsState,
    session_namespace: &str,
    session_ref: &str,
) -> Option<(&'a str, &'a crate::model::NativeBinding)> {
    for (id, session) in &state.sessions {
        for binding in &session.bindings {
            if binding.status == "active"
                && binding.session_namespace == session_namespace
                && binding.session_ref == session_ref
            {
                return Some((id.as_str(), binding));
            }
        }
    }
    None
}
