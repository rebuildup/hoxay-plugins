//! Persistent handoff state for rebuildup.handoff — Rust port of
//! `plugins/handoff/src/state.ts`.
//!
//! Stored as a single JSON document under the plugin state dir
//! (`HERDR_PLUGIN_STATE_DIR`, falling back to the platform state dir for
//! external clients). Writes are serialized through an exclusive lock
//! file and committed via tmp+rename so concurrent CLI invocations
//! cannot corrupt or interleave state — same discipline as plugins/inbox.
//!
//! Unlike inbox, records are NOT namespaced per session: a handoff's
//! whole purpose is to reference a source identity that may live in
//! another session (or host). Each record carries its own
//! `transfer.session_key`; staleness checks compare only within that
//! namespace.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use hoxay_herdr_client::dirs::plugin_dirs;
use hoxay_herdr_client::target::{session_key_for, ResolveTargetOptions};
use serde::Serialize;
use serde_json::{json, Value};

use crate::execute::HandoffExecError;
use crate::model::{
    is_terminal_status, parse_handoff_record, HandoffRecord, PLUGIN_ID, STATE_SCHEMA_VERSION,
};

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

/// Hard cap; oldest records are evicted first (terminal statuses preferred).
pub const MAX_HANDOFFS: usize = 500;

#[derive(Debug, Clone, Default)]
pub struct HandoffsState {
    pub handoffs: BTreeMap<String, HandoffRecord>,
}

#[derive(Debug)]
pub enum StateError {
    /// Structured plugin error (state_corrupt, lock_timeout, handoff_not_found, ...).
    Handoff(HandoffExecError),
    Other(String),
}

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StateError::Handoff(e) => write!(f, "{}", e.message),
            StateError::Other(m) => write!(f, "{m}"),
        }
    }
}
impl std::error::Error for StateError {}

impl From<HandoffExecError> for StateError {
    fn from(e: HandoffExecError) -> Self {
        StateError::Handoff(e)
    }
}

fn err_other(msg: impl Into<String>) -> StateError {
    StateError::Other(msg.into())
}

#[derive(Serialize)]
struct StateFile<'a> {
    version: i64,
    handoffs: &'a BTreeMap<String, HandoffRecord>,
}

pub fn state_file_path() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None)
        .state_dir
        .join("state.json")
}

fn lock_path() -> PathBuf {
    let mut p = state_file_path().into_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

/// Session discriminator for staleness checks: hostname plus the
/// canonical (symlink-resolved) socket path — the same convention as
/// plugins/inbox.
pub fn session_key_for_options(options: &ResolveTargetOptions) -> Result<String, StateError> {
    session_key_for(options).map_err(|e| err_other(e.message))
}

/// Evict oldest records until under `max`. Terminal-status records go
/// first; among equals, oldest `created_at` wins. Returns removed ids.
pub fn prune_handoffs(handoffs: &mut BTreeMap<String, HandoffRecord>, max: usize) -> Vec<String> {
    if handoffs.len() <= max {
        return Vec::new();
    }
    let mut ranked: Vec<(String, bool, String)> = handoffs
        .iter()
        .map(|(id, r)| {
            (
                id.clone(),
                is_terminal_status(r.status),
                r.created_at.clone(),
            )
        })
        .collect();
    // TS sort: terminal first (aTerm-bTerm), then created_at asc.
    ranked.sort_by(|a, b| {
        let a_term = if a.1 { 0 } else { 1 };
        let b_term = if b.1 { 0 } else { 1 };
        a_term
            .cmp(&b_term)
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    let remove_count = handoffs.len() - max;
    let mut removed = Vec::new();
    for (id, _, _) in ranked.into_iter().take(remove_count) {
        handoffs.remove(&id);
        removed.push(id);
    }
    removed
}

/// Read state.json; missing file → empty state. Parse errors propagate
/// (same as TS `loadState`).
pub fn load_state() -> Result<HandoffsState, StateError> {
    let path = state_file_path();
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HandoffsState::default()),
        Err(e) => return Err(err_other(format!("failed to read {}: {e}", path.display()))),
    };
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| err_other(format!("failed to parse {}: {e}", path.display())))?;
    let version_ok = parsed.get("version").and_then(|v| v.as_i64()) == Some(STATE_SCHEMA_VERSION);
    let handoffs_v = parsed.get("handoffs");
    let Some(obj) = handoffs_v.and_then(|v| v.as_object()) else {
        return Ok(HandoffsState::default());
    };
    if !version_ok {
        return Ok(HandoffsState::default());
    }
    let mut handoffs = BTreeMap::new();
    for (id, value) in obj {
        handoffs.insert(id.clone(), parse_handoff_record(value).map_err(err_other)?);
    }
    Ok(HandoffsState { handoffs })
}

struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn file_mtime_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn acquire_lock() -> Result<LockGuard, StateError> {
    let file = lock_path();
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| err_other(format!("failed to create {}: {e}", dir.display())))?;
    }
    let deadline = now_ms() + LOCK_TIMEOUT_MS;
    loop {
        match OpenOptions::new().write(true).create_new(true).open(&file) {
            Ok(mut handle) => {
                let body = json!({
                    "pid": std::process::id(),
                    "at": crate::model::now_iso_chrono(),
                });
                let _ = handle.write_all(body.to_string().as_bytes());
                return Ok(LockGuard { path: file });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Stale lock: older than LOCK_STALE_MS → remove and retry.
                match file_mtime_ms(&file) {
                    Some(mtime) if now_ms().saturating_sub(mtime) > LOCK_STALE_MS => {
                        let _ = fs::remove_file(&file);
                        continue;
                    }
                    Some(_) => {}
                    None => continue, // vanished between create and stat — retry
                }
                if now_ms() > deadline {
                    return Err(StateError::Handoff(HandoffExecError::new(
                        "handoff state lock timed out; another command may be running",
                        "lock_timeout",
                    )));
                }
                std::thread::sleep(Duration::from_millis(LOCK_RETRY_MS));
            }
            Err(e) => return Err(err_other(format!("failed to acquire state lock: {e}"))),
        }
    }
}

/// Read-modify-write under the exclusive lock.
pub fn update_state<T>(
    mutate: impl FnOnce(&mut HandoffsState) -> Result<T, StateError>,
) -> Result<T, StateError> {
    let _guard = acquire_lock()?;
    let mut state = load_state()?;
    let result = mutate(&mut state)?;
    prune_handoffs(&mut state.handoffs, MAX_HANDOFFS);
    let path = state_file_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)
            .map_err(|e| err_other(format!("failed to create {}: {e}", dir.display())))?;
    }
    let tmp = {
        let mut p = path.clone().into_os_string();
        p.push(format!(".tmp-{}", std::process::id()));
        PathBuf::from(p)
    };
    let doc = StateFile {
        version: STATE_SCHEMA_VERSION,
        handoffs: &state.handoffs,
    };
    let body = serde_json::to_string_pretty(&doc)
        .map_err(|e| err_other(format!("failed to serialize state: {e}")))?;
    fs::write(&tmp, format!("{body}\n"))
        .map_err(|e| err_other(format!("failed to write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, &path).map_err(|e| {
        err_other(format!(
            "failed to rename {} → {}: {e}",
            tmp.display(),
            path.display()
        ))
    })?;
    Ok(result)
}
