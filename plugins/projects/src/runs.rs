//! Script run records for rebuildup.projects (#53) — Rust port of
//! `plugins/projects/src/runs.ts`.
//!
//! One JSON document at `<stateDir>/runs.json` holding every script run
//! the plugin has started, plus bounded per-run log files under
//! `<stateDir>/runs/<run_id>.log`. Same single-writer lock + tmp+rename
//! discipline as `state.rs`, but a dedicated lock file so registry
//! writes and run bookkeeping never contend.

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hoxay_herdr_client::dirs::plugin_dirs;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::state::{now_iso, PLUGIN_ID};

pub const RUNS_SCHEMA_VERSION: u64 = 2;
/// v1 records (pre-#66) load and are upgraded in memory; v3+ reads as empty.
const RUNS_READABLE_VERSIONS: &[u64] = &[1, 2];

const LOCK_STALE_MS: u64 = 30_000;
const LOCK_TIMEOUT_MS: u64 = 10_000;
const LOCK_RETRY_MS: u64 = 25;

/// Run lifecycle (see runs.ts for semantics).
pub type RunResult = &'static str; // running|stopping|stop_unconfirmed|success|failed|stopped|unknown

pub const RUN_RESULT_RUNNING: &str = "running";
pub const RUN_RESULT_STOPPING: &str = "stopping";
pub const RUN_RESULT_STOP_UNCONFIRMED: &str = "stop_unconfirmed";
pub const RUN_RESULT_SUCCESS: &str = "success";
pub const RUN_RESULT_FAILED: &str = "failed";
pub const RUN_RESULT_STOPPED: &str = "stopped";
pub const RUN_RESULT_UNKNOWN: &str = "unknown";

/// Results that still address a live (or possibly live) execution pane.
pub fn is_active_run_result(result: &str) -> bool {
    matches!(
        result,
        RUN_RESULT_RUNNING | RUN_RESULT_STOPPING | RUN_RESULT_STOP_UNCONFIRMED
    )
}

/// What started a run (#180/#182, additive).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunTrigger {
    /// "manual" | "worktree.created" | "inbox.settled"
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_received_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_seq: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transition_at: Option<String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Serialize a `ScriptRun` to the wire object. Field order and null
/// emission match the TS `ScriptRun` interface (every declared field is
/// always emitted, `trigger` only when present, extras last).
pub fn script_run_json(run: &ScriptRun) -> Value {
    let mut map = Map::new();
    map.insert("run_id".into(), Value::from(run.run_id.clone()));
    map.insert("project_id".into(), Value::from(run.project_id.clone()));
    map.insert("script".into(), run.script.script_json());
    map.insert("repo".into(), run.repo.repo_json());
    map.insert("pane_id".into(), Value::from(run.pane_id.clone()));
    map.insert("workspace_id".into(), Value::from(run.workspace_id.clone()));
    map.insert(
        "tab_id".into(),
        run.tab_id.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert("cwd".into(), Value::from(run.cwd.clone()));
    map.insert("command_line".into(), Value::from(run.command_line.clone()));
    map.insert(
        "script_path".into(),
        run.script_path.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "shell_family".into(),
        run.shell_family.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "shell_source".into(),
        run.shell_source.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert("started_at".into(), Value::from(run.started_at.clone()));
    map.insert(
        "finished_at".into(),
        run.finished_at.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "exit_code".into(),
        run.exit_code.map(Value::from).unwrap_or(Value::Null),
    );
    map.insert("result".into(), Value::from(run.result.clone()));
    map.insert(
        "host".into(),
        run.host.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "session_key".into(),
        run.session_key.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "stop_requested_at".into(),
        run.stop_requested_at.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "log_path".into(),
        run.log_path.clone().map(Value::from).unwrap_or(Value::Null),
    );
    map.insert(
        "error".into(),
        run.error.clone().map(Value::from).unwrap_or(Value::Null),
    );
    if let Some(trigger) = &run.trigger {
        map.insert("trigger".into(), serde_json::to_value(trigger).unwrap_or(Value::Null));
    }
    for (k, v) in &run.extra {
        map.insert(k.clone(), v.clone());
    }
    // Sparse records: keys absent in storage stay absent on the wire
    // (TS emits records verbatim; it never materializes nulls).
    for k in &run.absent {
        map.shift_remove(k);
    }
    Value::Object(map)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunScriptRef {
    pub id: String,
    pub name: String,
    pub command: String,
    pub source: String,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl RunScriptRef {
    pub(crate) fn script_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".into(), Value::from(self.id.clone()));
        map.insert("name".into(), Value::from(self.name.clone()));
        map.insert("command".into(), Value::from(self.command.clone()));
        map.insert("source".into(), Value::from(self.source.clone()));
        for (k, v) in &self.extra {
            map.insert(k.clone(), v.clone());
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunRepoRef {
    pub root: String,
    pub remote: Option<String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

impl RunRepoRef {
    pub(crate) fn repo_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("root".into(), Value::from(self.root.clone()));
        map.insert(
            "remote".into(),
            self.remote.clone().map(Value::from).unwrap_or(Value::Null),
        );
        for (k, v) in &self.extra {
            map.insert(k.clone(), v.clone());
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScriptRun {
    pub run_id: String,
    pub project_id: String,
    pub script: RunScriptRef,
    pub repo: RunRepoRef,
    /// Dedicated execution surface created for this run.
    pub pane_id: String,
    pub workspace_id: String,
    pub tab_id: Option<String>,
    /// Working directory the pane shell started in (repo root).
    pub cwd: String,
    /// The exact lines injected into the pane (marker line included).
    pub command_line: String,
    /// Set when the command was too long for a single input line.
    pub script_path: Option<String>,
    /// Shell family the wrapper was built for (#67); null on v1 records.
    pub shell_family: Option<String>,
    /// How `shell_family` was chosen; null on v1 records.
    pub shell_source: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// Parsed from the completion marker only — never from pane text.
    pub exit_code: Option<i64>,
    pub result: String,
    /// Host identity of the machine whose herdr session owns the pane.
    pub host: Option<String>,
    /// Session discriminator (`sessionKeyFor`) the pane lives in.
    pub session_key: Option<String>,
    /// ISO timestamp of the last accepted stop request (`stopping`).
    pub stop_requested_at: Option<String>,
    /// Relative path under the plugin state dir, when a log was captured.
    pub log_path: Option<String>,
    /// Last structured error observed.
    pub error: Option<String>,
    /// Run origin (#180); absent on records predating the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<RunTrigger>,
    /// Sparse-record bookkeeping: names of `SPARSE_OPTION_FIELDS` keys
    /// that were absent in the stored JSON. TS emits run records
    /// verbatim — a v1 record without `error` stays without `error` —
    /// so the port must not materialize `null` for keys the record
    /// never had. Internal only: never serialized.
    #[serde(skip)]
    pub absent: BTreeSet<String>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

/// Option fields that TS does NOT normalize on load: emitted iff the
/// stored record carried the key (or a mutation set it since).
const SPARSE_OPTION_FIELDS: &[&str] = &[
    "tab_id",
    "script_path",
    "finished_at",
    "exit_code",
    "log_path",
    "error",
];

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunsState {
    pub version: u64,
    pub runs: IndexMap<String, ScriptRun>,
    #[serde(flatten)]
    pub extra: IndexMap<String, Value>,
}

pub fn empty_runs() -> RunsState {
    RunsState {
        version: RUNS_SCHEMA_VERSION,
        runs: IndexMap::new(),
        extra: IndexMap::new(),
    }
}

pub fn runs_file_path() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None).state_dir.join("runs.json")
}

pub fn runs_dir() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None).state_dir.join("runs")
}

pub fn run_log_path(run_id: &str) -> PathBuf {
    runs_dir().join(format!("{run_id}.log"))
}

fn lock_path() -> PathBuf {
    let mut p = runs_file_path().into_os_string();
    p.push(".lock");
    PathBuf::from(p)
}

pub fn load_runs() -> Result<RunsState, StateError> {
    let raw = match fs::read_to_string(runs_file_path()) {
        Ok(r) => r,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(empty_runs()),
        Err(err) => return Err(StateError::Other(err.to_string())),
    };
    // Run records are audit data: a corrupt file reads as empty.
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(empty_runs()),
    };
    let version = parsed.get("version").and_then(Value::as_u64);
    let runs_ok = parsed.get("runs").map(|r| r.is_object()).unwrap_or(false);
    match version {
        Some(v) if RUNS_READABLE_VERSIONS.contains(&v) && runs_ok => {}
        _ => return Ok(empty_runs()),
    }
    // Normalize on load: v1 records lack the v2 ownership/stop fields;
    // fill them with null so every consumer sees the full shape.
    let mut state = empty_runs();
    if let Some(obj) = parsed.get("runs").and_then(Value::as_object) {
        for (id, run_val) in obj {
            if !run_val.is_object() {
                continue;
            }
            // Merge normalization defaults into the raw object before
            // deserializing so `...record` extras survive.
            let mut obj2 = run_val.as_object().cloned().unwrap_or_default();
            for key in ["host", "session_key", "stop_requested_at"] {
                if !obj2.get(key).map(|v| v.is_string()).unwrap_or(false) {
                    obj2.insert(key.to_string(), Value::Null);
                }
            }
            for (key, allowed) in [
                ("shell_family", &["sh", "cmd", "powershell"][..]),
                ("shell_source", &["flag", "process_info", "host_default"][..]),
            ] {
                let ok = obj2
                    .get(key)
                    .and_then(Value::as_str)
                    .map(|s| allowed.contains(&s))
                    .unwrap_or(false);
                if !ok {
                    obj2.insert(key.to_string(), Value::Null);
                }
            }
            let absent: BTreeSet<String> = SPARSE_OPTION_FIELDS
                .iter()
                .filter(|k| !obj2.contains_key(**k))
                .map(|k| k.to_string())
                .collect();
            if let Ok(mut run) = serde_json::from_value::<ScriptRun>(Value::Object(obj2)) {
                run.absent = absent;
                state.runs.insert(id.clone(), run);
            }
        }
    }
    Ok(state)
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
                        "projects runs lock timed out; another command may be running"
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

fn write_runs(state: &RunsState) -> Result<(), StateError> {
    let file = runs_file_path();
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    let mut map = serde_json::Map::new();
    map.insert("version".into(), Value::from(RUNS_SCHEMA_VERSION));
    let mut runs = serde_json::Map::new();
    for (id, run) in &state.runs {
        runs.insert(id.clone(), script_run_json(run));
    }
    map.insert("runs".into(), Value::Object(runs));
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
pub fn update_runs<T, F>(mutate: F) -> Result<T, StateError>
where
    F: FnOnce(&mut RunsState) -> T,
{
    let lock = lock_path();
    acquire_lock(&lock)?;
    let result = (|| {
        let mut state = load_runs()?;
        // Snapshot sparse-key bookkeeping so mutations that SET a
        // previously-absent field surface the key on the wire exactly
        // like the TS verbatim-record semantics (a mutation assigning
        // `run.error = …` adds the `error` key even on v1 records).
        let before = state.runs.clone();
        let result = mutate(&mut state);
        for (id, run) in state.runs.iter_mut() {
            let Some(prev) = before.get(id) else { continue };
            let mut absent = prev.absent.clone();
            if run.tab_id.is_some() {
                absent.remove("tab_id");
            }
            if run.script_path.is_some() {
                absent.remove("script_path");
            }
            if run.finished_at.is_some() {
                absent.remove("finished_at");
            }
            if run.exit_code.is_some() {
                absent.remove("exit_code");
            }
            if run.log_path.is_some() {
                absent.remove("log_path");
            }
            if run.error.is_some() {
                absent.remove("error");
            }
            run.absent = absent;
        }
        write_runs(&state)?;
        Ok::<T, StateError>(result)
    })();
    release_lock(&lock);
    result
}

///
/// Write a bounded log tail for a run. Keeps at most `max_bytes` from
/// the END of `text`; the file always starts on a line boundary when
/// possible. Byte-level slicing mirrors the TS `Buffer.subarray` —
/// invalid UTF-8 boundaries decode as U+FFFD via `from_utf8_lossy`.
pub fn write_run_log(run_id: &str, text: &str, max_bytes: usize) -> Result<PathBuf, StateError> {
    let mut body: Vec<u8> = text.as_bytes().to_vec();
    if body.len() > max_bytes {
        let tail = &body[body.len() - max_bytes..];
        let nl = tail.iter().position(|&b| b == b'\n');
        let sliced: &[u8] = match nl {
            Some(i) if i < tail.len() - 1 => &tail[i + 1..],
            _ => tail,
        };
        // TS round-trips the slice through Buffer.toString("utf8"),
        // which emits U+FFFD for split sequences — mirror that.
        let decoded = String::from_utf8_lossy(sliced);
        let mut out = format!("… [truncated to last {max_bytes} bytes]\n").into_bytes();
        out.extend_from_slice(decoded.as_bytes());
        body = out;
    }
    let file = run_log_path(run_id);
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent).map_err(|e| StateError::Other(e.to_string()))?;
    }
    fs::write(&file, &body).map_err(|e| StateError::Other(e.to_string()))?;
    Ok(file)
}

pub fn read_run_log(run_id: &str) -> Result<Option<String>, StateError> {
    match fs::read_to_string(run_log_path(run_id)) {
        Ok(s) => Ok(Some(s)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(StateError::Other(err.to_string())),
    }
}
