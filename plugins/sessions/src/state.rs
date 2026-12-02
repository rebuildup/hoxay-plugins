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

use crate::model::{now_iso, Session, MAX_ARCHIVED, MAX_SESSIONS, PLUGIN_ID};

pub const STATE_SCHEMA_VERSION: u64 = 1;
pub const ARCHIVE_SCHEMA_VERSION: u64 = 1;

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionsState {
    pub version: u64,
    #[serde(default)]
    pub sessions: IndexMap<String, Session>,
    /// Cumulative count of sessions permanently lost BEFORE the
    /// archive tier existed (program #491). New live-cap evictions
    /// move to `archive.json` instead of incrementing this; permanent
    /// losses after that count in `ArchiveState::dropped_total`.
    /// Reads surface `evicted_total + dropped_total` as `dropped`.
    #[serde(default)]
    pub evicted_total: u64,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Cold tier for sessions evicted from the live set by the record
/// cap (contract §Record cap, archive, and retention). Same envelope
/// discipline as `state.json`; written only inside the same
/// critical section. Archived records are read-only forever.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchiveState {
    pub version: u64,
    #[serde(default)]
    pub sessions: IndexMap<String, Session>,
    /// Sessions truly dropped because the archive itself exceeded
    /// `max_archived` — frozen legacy counter from before the spill
    /// tier (program #503); nothing is dropped anymore, so this stays
    /// at its historical value. Reads surface
    /// `evicted_total + dropped_total` as `dropped`.
    ///
    /// Since #503 the hot tier spills to `archive.d/` instead of
    /// dropping; spilled sessions are NOT counted here — they remain
    /// resolvable and are included in `archived_total`.
    #[serde(default)]
    pub dropped_total: u64,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Outcome of a locked mutation. `Changed` commits state (and the
/// archive when the cap moved records); `Unchanged` returns the value
/// without writing — the idempotent-dedup path must not touch files.
pub enum Mutation<T> {
    Changed(T),
    Unchanged(T),
}

pub fn empty_state() -> SessionsState {
    SessionsState {
        version: STATE_SCHEMA_VERSION,
        sessions: IndexMap::new(),
        evicted_total: 0,
        extra: IndexMap::new(),
    }
}

pub fn empty_archive() -> ArchiveState {
    ArchiveState {
        version: ARCHIVE_SCHEMA_VERSION,
        sessions: IndexMap::new(),
        dropped_total: 0,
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

pub fn archive_file_path(state_dir: &Path) -> PathBuf {
    state_dir.join("archive.json")
}

/// Spill tier (program #503): `archive.json` stays the bounded hot tier
/// (`MAX_ARCHIVED`); sessions beyond it are written one-per-file under
/// `archive.d/<session-id>.json` — never dropped, so persistent ids
/// cannot be lost to a storage cap. Files are immutable (archived
/// sessions are read-only), written atomically, and resolved on demand.
pub fn archive_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("archive.d")
}

fn archived_file_path(state_dir: &Path, id: &str) -> PathBuf {
    archive_dir(state_dir).join(format!("{id}.json"))
}

/// Point lookup across both archive tiers: hot map first, then the
/// spill file. Missing/corrupt spill files resolve to `None` — the
/// record is then honestly `not_found` rather than a parse failure
/// bricking unrelated reads.
pub fn load_archived_session(
    state_dir: &Path,
    archive: &ArchiveState,
    id: &str,
) -> Option<Session> {
    if let Some(session) = archive.sessions.get(id) {
        return Some(session.clone());
    }
    let path = archived_file_path(state_dir, id);
    let body = fs::read_to_string(&path).ok()?;
    serde_json::from_str(&body).ok()
}

/// Whether `id` names an archived session in either tier. Callers must
/// validate `id` with `is_session_id` first — the spill path is derived
/// from it.
pub fn is_archived(state_dir: &Path, archive: &ArchiveState, id: &str) -> bool {
    archive.sessions.contains_key(id) || archived_file_path(state_dir, id).exists()
}

/// Total archived sessions across hot + spill tiers.
pub fn archived_total(state_dir: &Path, archive: &ArchiveState) -> usize {
    let spilled = fs::read_dir(archive_dir(state_dir))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .strip_suffix(".json")
                        .is_some()
                })
                .count()
        })
        .unwrap_or(0);
    archive.sessions.len() + spilled
}

/// Every archived session (hot values + all spill files parsed), for
/// `list --archived` and reverse lookups that must span the whole
/// archive. Propagates spill parse errors — a corrupt spill file must
/// not silently shrink the archived set.
pub fn iter_archived(state_dir: &Path, archive: &ArchiveState) -> Result<Vec<Session>, StateError> {
    let mut out: Vec<Session> = archive.sessions.values().cloned().collect();
    let dir = archive_dir(state_dir);
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(err) => return Err(StateError::Other(err.to_string())),
    };
    for entry in entries {
        let entry = entry.map_err(|e| StateError::Other(e.to_string()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(".json") {
            continue;
        }
        let body =
            fs::read_to_string(entry.path()).map_err(|e| StateError::Other(e.to_string()))?;
        let session: Session =
            serde_json::from_str(&body).map_err(|e| StateError::Other(e.to_string()))?;
        out.push(session);
    }
    Ok(out)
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

/// Load the archive tier. Missing file or a foreign/missing-version
/// envelope resolves to an empty archive — same tolerance rule as
/// `load_state` (a corrupt archive must not brick the live ledger;
/// sessions simply read as not-found until repaired).
pub fn load_archive(state_dir: &Path) -> Result<ArchiveState, StateError> {
    match fs::read_to_string(archive_file_path(state_dir)) {
        Ok(raw) => {
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| StateError::Other(format!("archive.json parse: {e}")))?;
            let version_ok =
                parsed.get("version").and_then(Value::as_u64) == Some(ARCHIVE_SCHEMA_VERSION);
            let sessions_ok = parsed
                .get("sessions")
                .map(|s| s.is_object())
                .unwrap_or(false);
            if !version_ok || !sessions_ok {
                return Ok(empty_archive());
            }
            let mut archive = empty_archive();
            if let Ok(map) = serde_json::from_value::<IndexMap<String, Session>>(
                parsed.get("sessions").cloned().unwrap_or(Value::Null),
            ) {
                archive.sessions = map;
            }
            archive.dropped_total = parsed
                .get("dropped_total")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            Ok(archive)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(empty_archive()),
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
    write_json_file(&state_file_path(state_dir), state)
}

fn write_archive(archive: &ArchiveState, state_dir: &Path) -> Result<(), StateError> {
    write_json_file(&archive_file_path(state_dir), archive)
}

fn write_json_file<T: Serialize>(file: &Path, value: &T) -> Result<(), StateError> {
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(value).map_err(|e| StateError::Other(e.to_string()))?
    );
    let tmp = format!("{}.tmp-{}", file.to_string_lossy(), std::process::id());
    fs::write(&tmp, body).map_err(|e| StateError::Other(e.to_string()))?;
    fs::rename(&tmp, file).map_err(|e| StateError::Other(e.to_string()))?;
    Ok(())
}

/// Evict down to MAX_SESSIONS: closed sessions by oldest `updated_at`
/// first, then any status by oldest `updated_at`. Evicted records are
/// MOVED to the archive — never deleted (program #491: persistent ids
/// must not dangle). The hot archive tier is bounded by MAX_ARCHIVED;
/// beyond it the oldest archived records SPILL to `archive.d/<id>.json`
/// (program #503: storage caps must never lose a persistent id — the
/// spill tier is unbounded and read-only like the hot tier).
/// Returns `(evicted_from_live, archive_dirty)`. Caller holds the lock.
fn enforce_cap(
    state_dir: &Path,
    state: &mut SessionsState,
    archive: &mut ArchiveState,
) -> Result<(usize, bool), StateError> {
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
        if let Some(session) = state.sessions.shift_remove(&id) {
            archive.sessions.insert(id, session);
            evicted += 1;
        }
    }
    let mut spilled = false;
    while archive.sessions.len() > MAX_ARCHIVED {
        let victim = archive
            .sessions
            .iter()
            .min_by(|a, b| a.1.updated_at.cmp(&b.1.updated_at))
            .map(|(id, _)| id.clone());
        let Some(id) = victim else { break };
        if let Some(session) = archive.sessions.shift_remove(&id) {
            write_json_file(&archived_file_path(state_dir, &id), &session)?;
            spilled = true;
        }
    }
    Ok((evicted, evicted > 0 || spilled))
}

/// Read-modify-write under the exclusive lock. `mutate` runs while the
/// lock is held and receives the live state plus a read view of the
/// archive (for `session_archived` checks). Returning
/// `Mutation::Unchanged` skips the write entirely — idempotent dedup
/// must not touch files. On `Mutation::Changed` the cap is enforced
/// (live → archive hot tier → archive.d spill tier) and both files are
/// rewritten; the archive
/// is written BEFORE state.json so a lock-free reader never observes
/// a session that is in neither file. `E: From<StateError>` lets
/// callers fold lock/load/write failures into their own error type.
pub fn update_state<T, E, F>(state_dir: &Path, mutate: F) -> Result<(T, usize), E>
where
    F: FnOnce(&mut SessionsState, &ArchiveState) -> Result<Mutation<T>, E>,
    E: From<StateError>,
{
    let lock = lock_path(state_dir);
    acquire_lock(&lock).map_err(E::from)?;
    let result = (|| -> Result<(T, usize), E> {
        let mut state = load_state(state_dir).map_err(E::from)?;
        let mut archive = load_archive(state_dir).map_err(E::from)?;
        let value = match mutate(&mut state, &archive)? {
            Mutation::Unchanged(value) => return Ok((value, 0)),
            Mutation::Changed(value) => value,
        };
        let (evicted, archive_dirty) = enforce_cap(state_dir, &mut state, &mut archive)?;
        if archive_dirty {
            write_archive(&archive, state_dir).map_err(E::from)?;
        }
        write_state(&state, state_dir).map_err(E::from)?;
        Ok((value, evicted))
    })();
    release_lock(&lock);
    result
}

/// Locate the session that actively owns a `(namespace, ref)` pair.
/// Superseded bindings do not own the pair (contract invariant 1).
/// Scans the LIVE set only — archived sessions are read-only history
/// and their frozen bindings must not block re-binding (program #491).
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
