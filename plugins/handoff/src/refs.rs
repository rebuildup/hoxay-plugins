//! Payload reference resolution for rebuildup.handoff (contract v1, #103)
//! — Rust port of `plugins/handoff/src/refs.ts`.
//!
//! Handoff payloads are reference bundles: they name objects owned by
//! other plugins' public contracts and never copy their content.
//! Resolution is read-side and honest:
//!
//!   resolved    — the owning plugin's public CLI confirms the object exists.
//!   missing_ref — the owning CLI answered successfully and the object is absent.
//!   unchecked   — the owner answered but the result cannot prove absence
//!                 (e.g. a truncated listing).
//!   error       — the owner plugin or its CLI could not be reached or
//!                 returned malformed output. Never reported as missing.
//!   external    — uri/path/issue refs are never fetched or verified.
//!
//! Owner plugins are consumed ONLY through their public CLI contract
//! (`sessions --offline`, `list --limit 1000`), located via the sibling
//! `plugins/<name>` directory or `herdr plugin list --json` — the same
//! discovery pattern as plugins/usage (ADR-0013). Owner state files are
//! never read directly.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hoxay_herdr_client::dirs::{herdr_config_dir, herdr_state_dir, plugin_path_component};
use hoxay_herdr_client::pluginroot::{discover_via_herdr, is_plugin_root, plugin_cli_path};
use serde_json::Value;

use crate::model::{HandoffPayload, PayloadRef};
use crate::state::load_state;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefResolutionState {
    Resolved,
    MissingRef,
    Unchecked,
    Error,
    External,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ResolvedRef {
    #[serde(rename = "ref")]
    pub ref_: PayloadRef,
    pub state: RefResolutionState,
    pub detail: String,
}

// --- owner plugin discovery --------------------------------------------------

struct OwnerSpec {
    /// Directory name under plugins/ (sibling lookup + toml id check).
    dir: &'static str,
    plugin_id: &'static str,
    /// CLI args that enumerate addressable objects (read-only commands).
    list_args: &'static [&'static str],
    /// Which extractor to apply to the CLI JSON.
    extract: ExtractKind,
}

#[derive(Debug, Clone, Copy)]
enum ExtractKind {
    Sessions,
    Checkpoints,
    /// `list --limit 500` → logical session ids + `total` completeness.
    SessionIds,
}

/// `sessions --offline` → set of session keys; complete when the list
/// field is an array.
fn extract_sessions(json: &Value) -> Option<(BTreeSet<String>, bool)> {
    let sessions = json.get("sessions")?.as_array()?;
    let mut ids = BTreeSet::new();
    for entry in sessions {
        if let Some(key) = entry.get("key").and_then(|k| k.as_str()) {
            ids.insert(key.to_string());
        }
    }
    Some((ids, true))
}

/// `list --limit 1000` → checkpoint ids; `total` counts all matching
/// entries while `checkpoints` is the page — a smaller page means
/// absence is unproven → incomplete.
fn extract_checkpoints(json: &Value) -> Option<(BTreeSet<String>, bool)> {
    let checkpoints = json.get("checkpoints")?.as_array()?;
    let mut ids = BTreeSet::new();
    for entry in checkpoints {
        if let Some(id) = entry.get("id").and_then(|k| k.as_str()) {
            ids.insert(id.to_string());
        }
    }
    let total = json
        .get("total")
        .and_then(|t| t.as_u64())
        .unwrap_or(checkpoints.len() as u64);
    Some((ids, checkpoints.len() as u64 >= total))
}

/// `list --limit 500` → session record ids; `total` counts all matching
/// sessions while `sessions` is the page — same completeness rule as
/// checkpoints (a smaller page means absence is unproven → unchecked).
fn extract_session_ids(json: &Value) -> Option<(BTreeSet<String>, bool)> {
    let sessions = json.get("sessions")?.as_array()?;
    let mut ids = BTreeSet::new();
    for entry in sessions {
        if let Some(id) = entry.get("id").and_then(|k| k.as_str()) {
            ids.insert(id.to_string());
        }
    }
    let total = json
        .get("total")
        .and_then(|t| t.as_u64())
        .unwrap_or(sessions.len() as u64);
    Some((ids, sessions.len() as u64 >= total))
}

fn owner_spec(plugin_id: &str) -> Option<&'static OwnerSpec> {
    const OWNERS: &[OwnerSpec] = &[
        OwnerSpec {
            dir: "conversations",
            plugin_id: "rebuildup.conversations",
            list_args: &["sessions", "--offline"],
            extract: ExtractKind::Sessions,
        },
        OwnerSpec {
            dir: "checkpoints",
            plugin_id: "rebuildup.checkpoints",
            list_args: &["list", "--limit", "1000"],
            extract: ExtractKind::Checkpoints,
        },
        OwnerSpec {
            dir: "sessions",
            plugin_id: "rebuildup.sessions",
            // 500 is the sessions CLI's max --limit; a larger store yields
            // `unchecked`, never a false `missing_ref`.
            list_args: &["list", "--limit", "500"],
            extract: ExtractKind::SessionIds,
        },
    ];
    OWNERS.iter().find(|o| o.plugin_id == plugin_id)
}

/// This plugin's installed/source root — HERDR_PLUGIN_ROOT, the `bin/`
/// parent of the running exe, or the compile-time manifest dir.
fn own_root() -> PathBuf {
    hoxay_herdr_client::pluginroot::own_plugin_root("handoff")
}

/// Sibling plugins/<dir>, then `herdr plugin list --json` discovery.
/// TS resolves `import.meta.dir/../../<dir>`; the plugin root's parent
/// is the plugins/ directory in both source and installed layouts.
fn owner_root(spec: &OwnerSpec) -> Option<PathBuf> {
    let plugins_dir = own_root().parent().map(|p| p.to_path_buf())?;
    let sibling = plugins_dir.join(spec.dir);
    if is_plugin_root(&sibling, spec.plugin_id, true) {
        return Some(sibling);
    }
    let discovered = discover_via_herdr(spec.plugin_id)?;
    let discovered = PathBuf::from(discovered);
    if is_plugin_root(&discovered, spec.plugin_id, true) {
        return Some(discovered);
    }
    None
}

struct CliJson {
    ok: bool,
    json: Option<Value>,
    error: Option<String>,
}

/// Env vars scrubbed before invoking a sibling plugin CLI — they belong
/// to this plugin's runtime and must never redirect the child's state
/// resolution (same rule as plugins/usage source.ts).
const SCRUBBED_ENV_VARS: &[&str] = &[
    "HERDR_PLUGIN_STATE_DIR",
    "HERDR_PLUGIN_CONFIG_DIR",
    "HERDR_PLUGIN_ID",
    "HERDR_PLUGIN_ROOT",
    "HERDR_PLUGIN_CONTEXT_JSON",
    "HERDR_PANE_ID",
    // sessions CLI state-dir resolution: an ambient override belongs to the
    // caller's session store, never to the owner plugin's resolution.
    "SESSION_STATE_DIR",
];

/// Run an owner plugin's public CLI. The child env pins
/// HERDR_PLUGIN_STATE_DIR/_CONFIG_DIR/_ID to the *owner's* dirs — the
/// ambient values belong to rebuildup.handoff and must never leak in.
fn run_owner_cli(root: &Path, plugin_id: &str, args: &[&str]) -> CliJson {
    let cli_path = plugin_cli_path(root, plugin_id);
    let is_ts = cli_path.extension().map(|e| e == "ts").unwrap_or(false);

    let mut command = if is_ts {
        // TS-era plugin: `bun run <cli.ts> <args>`.
        let mut c = Command::new("bun");
        c.arg("run").arg(&cli_path);
        c
    } else {
        Command::new(&cli_path)
    };
    for arg in args {
        command.arg(arg);
    }
    command.current_dir(root);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for key in SCRUBBED_ENV_VARS {
        command.env_remove(key);
    }
    // rebuildup.sessions is the shared logical-session layer: its canonical
    // store for cross-plugin consumers is the platform default
    // (~/.local/state/hoxay/session — the same store the Agent Router
    // writes), NOT a per-plugin HERDR_PLUGIN_STATE_DIR. Pinning the owner
    // dirs here would query an empty plugin-local store and report every
    // logical_session ref missing.
    if plugin_id != "rebuildup.sessions" {
        let component = plugin_path_component(plugin_id);
        command.env(
            "HERDR_PLUGIN_STATE_DIR",
            herdr_state_dir().join("plugins").join(&component),
        );
        command.env(
            "HERDR_PLUGIN_CONFIG_DIR",
            herdr_config_dir()
                .join("plugins")
                .join("config")
                .join(&component),
        );
        command.env("HERDR_PLUGIN_ID", plugin_id);
    }

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CliJson {
                ok: false,
                json: None,
                error: Some(e.to_string()),
            }
        }
    };

    // Drain stdout/stderr concurrently, wait with a 30s timeout.
    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let (tx_out, rx_out) = std::sync::mpsc::channel::<Vec<u8>>();
    let (tx_err, rx_err) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        let _ = tx_out.send(buf);
    });
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        let _ = tx_err.send(buf);
    });

    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CliJson {
                        ok: false,
                        json: None,
                        error: Some("plugin CLI timed out after 30000ms".to_string()),
                    };
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };
    // EOF follows process exit; drain with a short grace period.
    let stdout = rx_out
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let stderr = rx_err
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();

    let stdout_text = String::from_utf8_lossy(&stdout).to_string();
    let stderr_text = String::from_utf8_lossy(&stderr).to_string();
    let json: Option<Value> = serde_json::from_str(stdout_text.trim()).ok();
    let code = status.and_then(|s| s.code());
    let ok = code == Some(0) && json.is_some();
    CliJson {
        ok,
        json: json.clone(),
        error: if code == Some(0) {
            None
        } else {
            let shown = if stderr_text.chars().count() > 300 {
                stderr_text.chars().take(300).collect::<String>()
            } else {
                stderr_text.clone()
            };
            Some(format!(
                "exit {}: {shown}",
                code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())
            ))
        },
    }
}

// --- resolution ---------------------------------------------------------------

/// Injectable seam shapes for tests (kept as aliases for readability).
type IdSetFn = Box<dyn Fn() -> Option<BTreeSet<String>> + Send + Sync>;
type CheckpointIdsFn = Box<dyn Fn() -> Option<(BTreeSet<String>, bool)> + Send + Sync>;

/// Injectable seams for tests; defaults hit the real owner CLIs/state.
#[derive(Default)]
pub struct RefDeps {
    /// Addressable conversation session keys; None = index unavailable.
    pub conversation_keys: Option<IdSetFn>,
    /// Checkpoint ids + listing completeness; None = unavailable.
    pub checkpoint_ids: Option<CheckpointIdsFn>,
    /// Logical session ids + listing completeness; None = unavailable.
    pub session_ids: Option<CheckpointIdsFn>,
    /// Handoff record ids in this plugin's own state (#106
    /// `handoff_record` refs); None = state unreadable.
    pub handoff_ids: Option<IdSetFn>,
}

/// Result of asking an owner plugin for its addressable id set.
enum OwnerSet {
    /// ids + whether the listing is provably complete.
    Set {
        ids: BTreeSet<String>,
        complete: bool,
    },
    /// Owner reachable but the answer cannot prove the id set.
    Error(String),
}

fn owner_id_set(plugin_id: &str, args: &[&str]) -> Option<OwnerSet> {
    let spec = owner_spec(plugin_id)?;
    let root = owner_root(spec)?;
    let result = run_owner_cli(&root, plugin_id, args);
    if !result.ok {
        return Some(OwnerSet::Error(
            result
                .error
                .unwrap_or_else(|| "owner CLI returned no JSON".to_string()),
        ));
    }
    let json = result.json?;
    let (ids, complete) = match spec.extract {
        ExtractKind::Sessions => extract_sessions(&json),
        ExtractKind::Checkpoints => extract_checkpoints(&json),
        ExtractKind::SessionIds => extract_session_ids(&json),
    }?;
    Some(OwnerSet::Set { ids, complete })
}

/// Per-call memoization of owner id sets — mirrors the TS `defaultRefDeps`
/// cache so N refs to the same owner cost one CLI invocation.
struct OwnerCache {
    map: Mutex<std::collections::HashMap<String, Option<OwnerSet>>>,
}

impl OwnerCache {
    fn new() -> Self {
        Self {
            map: Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn get(&self, plugin_id: &str, args: &[&'static str]) -> Option<OwnerSet> {
        let key = format!("{plugin_id} {}", args.join(" "));
        let mut map = self.map.lock().ok()?;
        if let Some(hit) = map.get(&key) {
            return hit.clone();
        }
        let value = owner_id_set(plugin_id, args);
        map.insert(key, value.clone());
        value
    }
}

impl Clone for OwnerSet {
    fn clone(&self) -> Self {
        match self {
            OwnerSet::Set { ids, complete } => OwnerSet::Set {
                ids: ids.clone(),
                complete: *complete,
            },
            OwnerSet::Error(e) => OwnerSet::Error(e.clone()),
        }
    }
}

fn default_conversation_keys(cache: &OwnerCache) -> Option<BTreeSet<String>> {
    let spec = owner_spec("rebuildup.conversations");
    let args: &[&'static str] = spec.map(|s| s.list_args).unwrap_or(&[]);
    match cache.get("rebuildup.conversations", args) {
        Some(OwnerSet::Set { ids, .. }) => Some(ids),
        _ => None,
    }
}

fn default_checkpoint_ids(cache: &OwnerCache) -> Option<(BTreeSet<String>, bool)> {
    let spec = owner_spec("rebuildup.checkpoints");
    let args: &[&'static str] = spec.map(|s| s.list_args).unwrap_or(&[]);
    match cache.get("rebuildup.checkpoints", args) {
        Some(OwnerSet::Set { ids, complete }) => Some((ids, complete)),
        _ => None,
    }
}

fn default_session_ids(cache: &OwnerCache) -> Option<(BTreeSet<String>, bool)> {
    let spec = owner_spec("rebuildup.sessions");
    let args: &[&'static str] = spec.map(|s| s.list_args).unwrap_or(&[]);
    match cache.get("rebuildup.sessions", args) {
        Some(OwnerSet::Set { ids, complete }) => Some((ids, complete)),
        _ => None,
    }
}

fn default_handoff_ids() -> Option<BTreeSet<String>> {
    load_state()
        .ok()
        .map(|state| state.handoffs.keys().cloned().collect())
}

/// Resolve every payload ref; order and content of `payload.refs` preserved.
pub fn resolve_payload_refs(payload: &HandoffPayload, deps: &RefDeps) -> Vec<ResolvedRef> {
    let cache = OwnerCache::new();
    let mut out = Vec::new();
    for payload_ref in &payload.refs {
        match payload_ref {
            PayloadRef::External { target, value, .. } => {
                out.push(ResolvedRef {
                    ref_: payload_ref.clone(),
                    state: RefResolutionState::External,
                    detail: format!("{}: {value} (not fetched or verified)", target.as_str()),
                });
            }
            PayloadRef::ConversationSession { session_key, .. } => {
                let keys = deps
                    .conversation_keys
                    .as_ref()
                    .map(|f| f())
                    .unwrap_or_else(|| default_conversation_keys(&cache));
                match keys {
                    None => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Error,
                        detail: "rebuildup.conversations index unavailable".to_string(),
                    }),
                    Some(keys) if keys.contains(session_key) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Resolved,
                        detail: format!("session {session_key} present in conversations index"),
                    }),
                    Some(_) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::MissingRef,
                        detail: format!("session {session_key} absent from conversations index"),
                    }),
                }
            }
            PayloadRef::HandoffRecord { id, .. } => {
                // Self-owned ref (#106): resolved against this plugin's
                // state.json — no external CLI involved.
                let ids = deps
                    .handoff_ids
                    .as_ref()
                    .map(|f| f())
                    .unwrap_or_else(default_handoff_ids);
                match ids {
                    None => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Error,
                        detail: "handoff state unreadable".to_string(),
                    }),
                    Some(ids) if ids.contains(id) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Resolved,
                        detail: format!("handoff record {id} present"),
                    }),
                    Some(_) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::MissingRef,
                        detail: format!("handoff record {id} absent from handoff state"),
                    }),
                }
            }
            PayloadRef::LogicalSession { id, .. } => {
                // rebuildup.sessions owner (#477): resolved against the
                // shared platform-default store via the public `list`
                // command — never by reading state.json directly.
                let listing = deps
                    .session_ids
                    .as_ref()
                    .map(|f| f())
                    .unwrap_or_else(|| default_session_ids(&cache));
                match listing {
                    None => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Error,
                        detail: "rebuildup.sessions listing unavailable".to_string(),
                    }),
                    Some((ids, _)) if ids.contains(id) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Resolved,
                        detail: format!("logical session {id} present"),
                    }),
                    Some((_, false)) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Unchecked,
                        detail: format!(
                            "logical session {id} not in first page; listing truncated"
                        ),
                    }),
                    Some(_) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::MissingRef,
                        detail: format!("logical session {id} absent from sessions state"),
                    }),
                }
            }
            PayloadRef::Checkpoint { id, .. } => {
                let listing = deps
                    .checkpoint_ids
                    .as_ref()
                    .map(|f| f())
                    .unwrap_or_else(|| default_checkpoint_ids(&cache));
                match listing {
                    None => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Error,
                        detail: "rebuildup.checkpoints listing unavailable".to_string(),
                    }),
                    Some((ids, _)) if ids.contains(id) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Resolved,
                        detail: format!("checkpoint {id} present"),
                    }),
                    Some((_, false)) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::Unchecked,
                        detail: format!("checkpoint {id} not in first page; listing truncated"),
                    }),
                    Some(_) => out.push(ResolvedRef {
                        ref_: payload_ref.clone(),
                        state: RefResolutionState::MissingRef,
                        detail: format!("checkpoint {id} absent from checkpoints state"),
                    }),
                }
            }
        }
    }
    out
}

/// Count refs reported `missing_ref` (TS `missingRefCount`).
pub fn missing_ref_count(resolved: &[ResolvedRef]) -> usize {
    resolved
        .iter()
        .filter(|r| r.state == RefResolutionState::MissingRef)
        .count()
}
