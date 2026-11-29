//! Sibling-plugin CLI access for `rebuildup.mcp` (ADR-0025 §3,
//! ADR-0013 env-pin pattern). Port of `plugins/mcp/src/plugincli.ts`.
//!
//! Plugin contract surfaces (conversations/git/projects/usage, later
//! controls/handoff) are consumed by spawning the sibling plugin's CLI
//! — never by reading its state files. The plugin root resolves from:
//!   1. per-plugin env override (`HERDR_MCP_ROOT_<NAME>`),
//!   2. the sibling `plugins/<name>` directory (repo + managed layout),
//!   3. `herdr plugin list --json` discovery.
//!
//! The child env strips every ambient `HERDR_PLUGIN_*` value plus
//! pane-scoped env, pins `HERDR_PLUGIN_STATE_DIR`/`_CONFIG_DIR`/`_ID`
//! to the *target* plugin's dirs, and gets the resolved socket via
//! `--socket` + `HERDR_SOCKET_PATH`.

use hoxay_herdr_client::dirs::{herdr_config_dir, herdr_state_dir, plugin_path_component};
use hoxay_herdr_client::pluginroot::{
    discover_via_herdr, is_plugin_root, own_plugin_root, plugin_cli_path, plugin_dir_name,
};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Plugin contracts the MCP read surface consumes (T2, #138).
pub const READ_PLUGIN_CONTRACTS: &[(&str, &str)] = &[
    ("rebuildup.conversations", "herdr-plugins.conversations/v1"),
    ("rebuildup.git", "herdr-plugins.git/v1"),
    ("rebuildup.projects", "herdr-plugins.projects/v1"),
    ("rebuildup.usage", "herdr-plugins.usage/v1"),
];

/// Plugin contracts consumed by the MCP mutation surface (T3, #139).
pub const MUTATION_PLUGIN_CONTRACTS: &[(&str, &str)] = &[
    ("rebuildup.controls", "herdr-plugins.controls/v1"),
    ("rebuildup.handoff", "herdr-plugins.handoff/v1"),
];

pub fn contract_for(plugin_id: &str) -> Option<&'static str> {
    READ_PLUGIN_CONTRACTS
        .iter()
        .chain(MUTATION_PLUGIN_CONTRACTS.iter())
        .find(|(id, _)| *id == plugin_id)
        .map(|(_, c)| *c)
}

/// Env override for tests/managed installs: `HERDR_MCP_ROOT_GIT` etc.
fn override_env_var(plugin_id: &str) -> String {
    format!(
        "HERDR_MCP_ROOT_{}",
        plugin_dir_name(plugin_id).to_uppercase().replace('-', "_")
    )
}

/// This plugin's own root (plugins/mcp).
fn mcp_plugin_root() -> PathBuf {
    if let Ok(env_root) = std::env::var("HERDR_PLUGIN_ROOT") {
        if !env_root.is_empty() {
            return PathBuf::from(env_root);
        }
    }
    own_plugin_root(env!("CARGO_MANIFEST_DIR"))
}

fn default_state_dir(plugin_id: &str) -> PathBuf {
    herdr_state_dir()
        .join("plugins")
        .join(plugin_path_component(plugin_id))
}

fn default_config_dir(plugin_id: &str) -> PathBuf {
    herdr_config_dir()
        .join("plugins")
        .join("config")
        .join(plugin_path_component(plugin_id))
}

#[derive(Debug, Clone)]
pub struct PluginSource {
    pub plugin_root: String,
    pub cli_path: String,
    pub state_dir: String,
    pub config_dir: String,
    pub resolved_via: &'static str,
}

#[derive(Debug)]
pub enum ResolvePluginResult {
    Ok(PluginSource),
    Err { error: String },
}

impl ResolvePluginResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, ResolvePluginResult::Ok(_))
    }
    pub fn source(&self) -> Option<&PluginSource> {
        match self {
            ResolvePluginResult::Ok(s) => Some(s),
            _ => None,
        }
    }
    pub fn error(&self) -> Option<&str> {
        match self {
            ResolvePluginResult::Err { error } => Some(error),
            _ => None,
        }
    }
}

/// Resolve a sibling plugin's root + its state/config dirs. Never
/// panics; failures are structured (`plugin_unavailable`).
pub fn resolve_plugin_source(plugin_id: &str) -> ResolvePluginResult {
    let override_var = override_env_var(plugin_id);
    let mut root: Option<PathBuf> = None;
    let mut resolved_via: &'static str = "override";

    if let Ok(override_val) = std::env::var(&override_var) {
        if !override_val.is_empty() {
            let candidate = PathBuf::from(&override_val);
            if is_plugin_root(&candidate, plugin_id, false) {
                root = Some(candidate);
            } else {
                return ResolvePluginResult::Err {
                    error: format!(
                        "{}={} is not a {} plugin root",
                        override_var,
                        candidate.display(),
                        plugin_id
                    ),
                };
            }
        }
    }
    if root.is_none() {
        resolved_via = "sibling";
        let mcp_root = mcp_plugin_root();
        let sibling = mcp_root
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(plugin_dir_name(plugin_id));
        if is_plugin_root(&sibling, plugin_id, false) {
            root = Some(sibling);
        } else {
            if let Some(discovered) = discover_via_herdr(plugin_id) {
                let discovered = PathBuf::from(discovered);
                if is_plugin_root(&discovered, plugin_id, false) {
                    root = Some(discovered);
                    resolved_via = "herdr-plugin-list";
                }
            }
        }
    }

    let Some(root) = root else {
        return ResolvePluginResult::Err {
            error: format!(
                "{} plugin not found; install it or set {}",
                plugin_id, override_var
            ),
        };
    };

    ResolvePluginResult::Ok(PluginSource {
        plugin_root: root.to_string_lossy().to_string(),
        cli_path: plugin_cli_path(&root, plugin_id)
            .to_string_lossy()
            .to_string(),
        state_dir: default_state_dir(plugin_id).to_string_lossy().to_string(),
        config_dir: default_config_dir(plugin_id).to_string_lossy().to_string(),
        resolved_via,
    })
}

#[derive(Debug, Clone)]
pub struct PluginCliResult {
    /// Process exit code (None when the spawn itself failed).
    pub status: Option<i32>,
    /// Parsed stdout JSON document, or None when stdout was not JSON.
    pub json: Option<Value>,
    pub stderr: String,
}

#[derive(Debug)]
pub enum PluginRunResult {
    Ok {
        source: PluginSource,
        result: PluginCliResult,
    },
    Err {
        error: String,
    },
}

impl PluginRunResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, PluginRunResult::Ok { .. })
    }
    pub fn source(&self) -> Option<&PluginSource> {
        match self {
            PluginRunResult::Ok { source, .. } => Some(source),
            _ => None,
        }
    }
    pub fn result(&self) -> Option<&PluginCliResult> {
        match self {
            PluginRunResult::Ok { result, .. } => Some(result),
            _ => None,
        }
    }
    pub fn error(&self) -> Option<&str> {
        match self {
            PluginRunResult::Err { error } => Some(error),
            _ => None,
        }
    }
}

/// Run a sibling plugin CLI with env-pinned plugin dirs. The child
/// always receives `--socket <resolved>` appended to `args` plus
/// `HERDR_SOCKET_PATH` for consistency.
pub fn run_plugin_cli(
    plugin_id: &str,
    args: &[String],
    socket_path: &str,
    timeout_ms: Option<u64>,
) -> PluginRunResult {
    let resolved = match resolve_plugin_source(plugin_id) {
        ResolvePluginResult::Ok(s) => s,
        ResolvePluginResult::Err { error } => return PluginRunResult::Err { error },
    };
    let source = resolved;

    let cli_path = PathBuf::from(&source.cli_path);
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
    command.arg("--socket").arg(socket_path);
    command
        .current_dir(&source.plugin_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Child env: strip every ambient HERDR_PLUGIN_* value and
    // pane-scoped identity, then pin the target plugin's dirs + id and
    // the resolved socket (ADR-0013 env-pin pattern).
    for (key, _) in std::env::vars() {
        if key.starts_with("HERDR_PLUGIN_")
            || key == "HERDR_PANE_ID"
            || key == "HERDR_WORKSPACE_ID"
            || key == "HERDR_TAB_ID"
        {
            command.env_remove(&key);
        }
    }
    command.env("HERDR_PLUGIN_STATE_DIR", &source.state_dir);
    command.env("HERDR_PLUGIN_CONFIG_DIR", &source.config_dir);
    command.env("HERDR_PLUGIN_ID", plugin_id);
    command.env("HERDR_SOCKET_PATH", socket_path);

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(e) => {
            return PluginRunResult::Ok {
                source,
                result: PluginCliResult {
                    status: None,
                    json: None,
                    stderr: e.to_string(),
                },
            }
        }
    };

    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    let (tx_out, rx_out) = std::sync::mpsc::channel::<Vec<u8>>();
    let (tx_err, rx_err) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        let _ = tx_out.send(buf);
    });
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut buf);
        let _ = tx_err.send(buf);
    });

    // TS passes `timeout: timeoutMs + 10_000` to spawn — the child is
    // killed once that budget elapses.
    let budget = timeout_ms.unwrap_or(60_000) + 10_000;
    let deadline = Instant::now() + Duration::from_millis(budget);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };

    // Drain remaining output (pipes close on child exit; on kill the
    // reader threads finish promptly).
    let stdout = rx_out
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();
    let stderr = rx_err
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_default();
    let stdout_text = String::from_utf8_lossy(&stdout).to_string();
    let stderr_text = String::from_utf8_lossy(&stderr).to_string();

    let json = serde_json::from_str::<Value>(&stdout_text).ok();
    let json = json.and_then(|v| v.as_object().cloned().map(Value::Object));

    PluginRunResult::Ok {
        source,
        result: PluginCliResult {
            status: status.and_then(|s| s.code()),
            json,
            stderr: stderr_text,
        },
    }
}
