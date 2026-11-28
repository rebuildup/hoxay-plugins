//! Persistent checkpoint registry for rebuildup.checkpoints — Rust port
//! of `plugins/checkpoints/src/state.ts`.
//!
//! Stored as a single JSON document under the plugin state dir
//! (`HERDR_PLUGIN_STATE_DIR`, falling back to the platform state dir for
//! external clients). Checkpoints are host-global records that reference
//! hidden git refs inside each repository's own object store — the state
//! file is only the index, never the payload. Writes are serialized
//! through an exclusive lock file and committed via tmp+rename
//! (AGENTS §4), same shape as rebuildup.projects.
//!
//! Maps are `IndexMap`s so iteration order matches the TS
//! `Record`/`Object.values` insertion-order semantics exactly (stable
//! sorts and drain ordering depend on it).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hoxay_herdr_client::dirs::plugin_dirs;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PLUGIN_ID: &str = "rebuildup.checkpoints";
pub const STATE_SCHEMA_VERSION: u64 = 1;

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

/// One captured worktree state. `ref` is the hidden git ref holding the
/// synthetic commit; `commit` is that commit's oid (verified against the
/// ref at read time — a ref that moved or vanished is reported, never
/// silently trusted).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointEntry {
    /// Short unique id, also the last ref path component.
    pub id: String,
    /// Canonical (realpath) repository root the checkpoint belongs to.
    pub repo_root: String,
    /// Deterministic repo key: sha256(repo_root) hex, first 16 chars.
    pub repo_key: String,
    /// Full hidden ref, e.g. refs/herdr-plugins/checkpoints/<key>/<id>.
    #[serde(rename = "ref")]
    pub ref_: String,
    /// Synthetic commit oid the ref pointed at capture time.
    pub commit: String,
    /// HEAD commit the checkpoint was parented to.
    pub head_sha: String,
    /// Branch name at capture; null when HEAD was detached.
    pub branch: Option<String>,
    /// ISO-8601 capture timestamp.
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    ///
    /// Bounded `git diff --name-status head commit` output captured at
    /// create time; null fields mean "not computed / truncated away".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_summary_truncated: Option<bool>,
    /// Paths of gitlinks (submodules) recorded in the checkpoint tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodules: Option<Vec<String>>,
    ///
    /// Who initiated the capture: `manual` (explicit `create`), `auto`
    /// (lazy work-unit capture from the agent-status hook), or
    /// `pre_restore` (mandatory safety capture before `restore`). Entries
    /// written before #74 have no `kind` and are treated as `manual`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    ///
    /// Shared id stamped on every entry captured by one `save` call —
    /// the unit `restore-group` restores together. Absent on entries
    /// written by `create`/auto-capture or before #75.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    /// Fields the TS interface does not declare but older/newer writers
    /// may have left; kept so round-trips never silently drop data.
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl CheckpointEntry {
    /// `ref` is a Rust keyword-adjacent name; expose the field under the
    /// wire name for payload construction.
    pub fn ref_name(&self) -> &str {
        &self.ref_
    }

    /// Serialize to the wire JSON object (field order follows the TS
    /// literal construction order in `captureCheckpoint`).
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("id".into(), Value::String(self.id.clone()));
        map.insert("repo_root".into(), Value::String(self.repo_root.clone()));
        map.insert("repo_key".into(), Value::String(self.repo_key.clone()));
        map.insert("ref".into(), Value::String(self.ref_.clone()));
        map.insert("commit".into(), Value::String(self.commit.clone()));
        map.insert("head_sha".into(), Value::String(self.head_sha.clone()));
        map.insert(
            "branch".into(),
            self.branch
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        map.insert(
            "created_at".into(),
            Value::String(self.created_at.clone()),
        );
        if let Some(label) = &self.label {
            map.insert("label".into(), Value::String(label.clone()));
        }
        if let Some(summary) = &self.files_summary {
            map.insert("files_summary".into(), Value::String(summary.clone()));
        }
        if let Some(truncated) = self.files_summary_truncated {
            map.insert("files_summary_truncated".into(), Value::Bool(truncated));
        }
        if let Some(submodules) = &self.submodules {
            map.insert(
                "submodules".into(),
                Value::Array(submodules.iter().cloned().map(Value::String).collect()),
            );
        }
        if let Some(kind) = &self.kind {
            map.insert("kind".into(), Value::String(kind.clone()));
        }
        if let Some(group_id) = &self.group_id {
            map.insert("group_id".into(), Value::String(group_id.clone()));
        }
        for (k, v) in &self.extra {
            map.insert(k.clone(), v.clone());
        }
        Value::Object(map)
    }
}

/// agent_session fingerprint recorded for generation guarding — same
/// convention as rebuildup.inbox (`{agent, kind, value}` subset).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentSessionRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// A capture-pending mark left by the `pane.agent_status_changed` event
/// hook on a working→idle/done transition. The hook never runs git; the
/// next CLI invocation drains pending marks lazily (ADR-0002).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoCapturePending {
    /// Settle status observed at hook time (`idle` or `done`).
    pub status: String,
    /// `state_change_seq` at hook time; null when the agent reported none.
    pub seq: Option<f64>,
    /// agent_session fingerprint at hook time (null when unavailable).
    pub agent_session: Option<AgentSessionRef>,
    /// ISO timestamp the pending mark was recorded.
    pub recorded_at: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Per-pane auto-capture bookkeeping inside one session namespace.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PaneAutoState {
    /// Last agent_status seen by the hook (transition detection).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_status: Option<String>,
    /// Outstanding work-unit capture, drained lazily by CLI commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<AutoCapturePending>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckpointsState {
    pub version: u64,
    pub checkpoints: IndexMap<String, CheckpointEntry>,
    ///
    /// Auto-capture marks, namespaced per herdr session
    /// (`hostname + canonical socket path`, same convention as inbox):
    /// `auto[sessionKey][paneId]`. Optional — absent until the first hook
    /// delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<IndexMap<String, IndexMap<String, PaneAutoState>>>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

pub fn empty_state() -> CheckpointsState {
    CheckpointsState {
        version: STATE_SCHEMA_VERSION,
        checkpoints: IndexMap::new(),
        auto: None,
        extra: IndexMap::new(),
    }
}

/// Session discriminator for auto-capture namespacing: hostname plus the
/// canonical (symlink-resolved) socket path — identical convention to
/// rebuildup.inbox. Pane ids repeat across sessions, so an unscoped key
/// would leak pending captures between sessions.
///
/// Mirrors TS `sessionKeyFor`: an explicit socket path wins verbatim;
/// otherwise the target resolves through the normal precedence
/// (`--session` flag → ambient env → default), which can fail with a
/// structured target error.
pub fn session_key_for(
    session: Option<&str>,
    socket_path: Option<&str>,
) -> Result<String, hoxay_herdr_client::target::TargetResolutionError> {
    if let Some(sp) = socket_path {
        if !sp.trim().is_empty() {
            let canonical = std::fs::canonicalize(sp)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| absolute_path(sp));
            return Ok(format!("{} {}", hoxay_herdr_client::target::hostname(), canonical));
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

/// Per-session auto-capture map, created on demand for writes.
pub fn auto_session_entries<'a>(
    state: &'a mut CheckpointsState,
    session_key: &str,
) -> &'a mut IndexMap<String, PaneAutoState> {
    state.auto.get_or_insert_with(IndexMap::new);
    let sessions = state.auto.as_mut().expect("auto initialized");
    sessions
        .entry(session_key.to_string())
        .or_insert_with(IndexMap::new)
}

pub fn state_file_path() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None).state_dir.join("state.json")
}

fn lock_path() -> PathBuf {
    let mut p = state_file_path().into_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

pub fn load_state() -> Result<CheckpointsState, StateError> {
    match fs::read_to_string(state_file_path()) {
        Ok(raw) => {
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| StateError::Other(format!("state.json parse: {e}")))?;
            let version_ok = parsed.get("version").and_then(Value::as_u64)
                == Some(STATE_SCHEMA_VERSION);
            let checkpoints_ok = parsed
                .get("checkpoints")
                .map(|c| c.is_object())
                .unwrap_or(false);
            if !version_ok || !checkpoints_ok {
                return Ok(empty_state());
            }
            let mut state = empty_state();
            if let Ok(map) =
                serde_json::from_value::<IndexMap<String, CheckpointEntry>>(
                    parsed.get("checkpoints").cloned().unwrap_or(Value::Null),
                )
            {
                state.checkpoints = map;
            }
            if let Some(auto) = parsed.get("auto") {
                if auto.is_object() {
                    if let Ok(map) = serde_json::from_value::<
                        IndexMap<String, IndexMap<String, PaneAutoState>>,
                    >(auto.clone())
                    {
                        state.auto = Some(map);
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
                // Stale lock: mtime older than LOCK_STALE_MS is removed.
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
                        "checkpoints state lock timed out; another command may be running"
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
/// the lock (via `update_state`).
fn write_state(state: &CheckpointsState) -> Result<(), StateError> {
    let file = state_file_path();
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    let mut value = serde_json::to_value(state).map_err(|e| StateError::Other(e.to_string()))?;
    // serde `flatten` + skip rules already produce the TS field order for
    // entries via `to_json`; rebuild the checkpoints map explicitly so
    // each entry's key order matches the TS literal construction.
    if let Value::Object(ref mut map) = value {
        if let Some(Value::Object(checkpoints)) = map.remove("checkpoints") {
            let mut ordered = serde_json::Map::new();
            for (id, entry) in checkpoints {
                if let Ok(parsed) =
                    serde_json::from_value::<CheckpointEntry>(entry.clone())
                {
                    ordered.insert(id, parsed.to_json());
                }
            }
            map.insert("checkpoints".into(), Value::Object(ordered));
        }
    }
    let tmp = format!("{}.tmp-{}", file.to_string_lossy(), std::process::id());
    let body = format!(
        "{}\n",
        serde_json::to_string_pretty(&value).map_err(|e| StateError::Other(e.to_string()))?
    );
    fs::write(&tmp, body).map_err(|e| StateError::Other(e.to_string()))?;
    fs::rename(&tmp, &file).map_err(|e| StateError::Other(e.to_string()))?;
    Ok(())
}

/// Read-modify-write under the exclusive lock. `mutate` runs while the
/// lock is held; the state file is rewritten afterwards.
pub fn update_state<T, F>(mutate: F) -> Result<T, StateError>
where
    F: FnOnce(&mut CheckpointsState) -> T,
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

/// Serialize a `CheckpointEntry` for payload emission (same shape the
/// TS `emit` produces for `entry` objects).
pub fn entry_json(entry: &CheckpointEntry) -> Value {
    entry.to_json()
}

/// Parse an ISO-8601 timestamp to millis since epoch (NaN-equivalent:
/// returns None on parse failure — callers map to +inf like TS
/// `Number.isNaN(ageDays)`).
pub fn parse_iso_ms(s: &str) -> Option<f64> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|d| d.timestamp_millis() as f64)
}

/// Current time as ISO-8601 with milliseconds (JS `toISOString` shape:
/// `YYYY-MM-DDTHH:MM:SS.sssZ`).
pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `new Date().getTime().toString(36)` — ms timestamp in base36.
pub fn now_base36() -> String {
    let ms = Utc::now().timestamp_millis().max(0) as u64;
    let mut n = ms;
    let mut digits = Vec::new();
    loop {
        digits.push(std::char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}
