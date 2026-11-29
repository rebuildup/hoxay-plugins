//! Cross-plugin root resolution + sibling CLI invocation for
//! rebuildup.textgen (Issue #109, T3) — native Rust port of
//! `pluginroot.ts`.
//!
//! Sibling plugins (`rebuildup.git`, `rebuildup.usage`) are consumed
//! only through their public plugin-root CLI contracts — never their
//! state files (same pattern as usage→conversations, ADR-0013). The
//! root is resolved from an explicit override, the sibling `../<name>`
//! directory, or `herdr plugin list --json`; the entrypoint pick
//! (bin → src/cli.ts → cargo target) is the shared #337 logic in
//! `hoxay_herdr_client::pluginroot`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use hoxay_herdr_client::dirs::{env_nonempty, plugin_dirs};
use hoxay_herdr_client::pluginroot::{
    discover_via_herdr, is_plugin_root, own_plugin_root, plugin_cli_path, plugin_dir_name,
};

/// This plugin's own root (plugins/textgen).
pub fn plugin_root() -> PathBuf {
    own_plugin_root(env!("CARGO_MANIFEST_DIR"))
}

#[derive(Debug, Clone)]
pub enum PluginRootResolution {
    Ok { root: PathBuf, via: &'static str },
    Err { error: String },
}

impl PluginRootResolution {
    pub fn ok(&self) -> bool {
        matches!(self, PluginRootResolution::Ok { .. })
    }
    pub fn root(&self) -> Option<&Path> {
        match self {
            PluginRootResolution::Ok { root, .. } => Some(root),
            _ => None,
        }
    }
    pub fn error(&self) -> Option<&str> {
        match self {
            PluginRootResolution::Err { error } => Some(error),
            _ => None,
        }
    }
}

///
/// Resolve a sibling plugin's root. Never panics — failures are
/// reported structurally so callers can degrade to warnings.
pub fn resolve_plugin_root(plugin_id: &str, explicit: Option<&str>) -> PluginRootResolution {
    if let Some(explicit) = explicit {
        if !explicit.is_empty() {
            let candidate = PathBuf::from(explicit);
            let candidate = if candidate.is_absolute() {
                candidate
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(candidate)
            };
            // TS path.resolve(explicit) — normalize `.`/`..` lexically.
            let candidate = normalize_lexical(&candidate);
            if is_plugin_root(&candidate, plugin_id, true) {
                return PluginRootResolution::Ok {
                    root: candidate,
                    via: "override",
                };
            }
            return PluginRootResolution::Err {
                error: format!("plugin root {} is not a {plugin_id} plugin", candidate.display()),
            };
        }
    }
    let sibling = normalize_lexical(&plugin_root().join("..").join(plugin_dir_name(plugin_id)));
    if is_plugin_root(&sibling, plugin_id, true) {
        return PluginRootResolution::Ok {
            root: sibling,
            via: "sibling",
        };
    }
    if let Some(discovered) = discover_via_herdr(plugin_id) {
        let dir = PathBuf::from(&discovered);
        if is_plugin_root(&dir, plugin_id, true) {
            return PluginRootResolution::Ok {
                root: dir,
                via: "herdr-plugin-list",
            };
        }
    }
    PluginRootResolution::Err {
        error: format!(
            "{plugin_id} plugin not found; install it or pass an explicit root (resolution: override → sibling → herdr plugin list)"
        ),
    }
}

/// Lexical `path.resolve`-style normalization for `.`/`..` components
/// (no filesystem access, matching Node's resolve for existing paths).
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct PluginCliCallOptions {
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PluginCliRunResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    pub json: Option<Value>,
}

///
/// Run one sibling-plugin CLI command. The child env is scrubbed of
/// this plugin's HERDR_PLUGIN_* values (they belong to
/// rebuildup.textgen and must never redirect the child's state
/// resolution) and pinned to the *target* plugin's dirs — the same
/// cross-plugin pattern as usage→conversations (ADR-0013).
pub fn run_plugin_cli(
    root: &Path,
    plugin_id: &str,
    args: &[String],
    call: &PluginCliCallOptions,
) -> std::io::Result<PluginCliRunResult> {
    let cli_path = plugin_cli_path(root, plugin_id);
    let is_ts = cli_path.extension().is_some_and(|e| e == "ts");

    let mut cli_args: Vec<String> = Vec::new();
    if is_ts {
        cli_args.push(cli_path.to_string_lossy().to_string());
    }
    cli_args.extend(args.iter().cloned());
    if let Some(session) = &call.session {
        cli_args.push("--session".to_string());
        cli_args.push(session.clone());
    }
    if let Some(socket) = &call.socket_path {
        cli_args.push("--socket".to_string());
        cli_args.push(socket.clone());
    }
    if let Some(timeout) = call.timeout_ms {
        cli_args.push("--timeout".to_string());
        cli_args.push(timeout.to_string());
    }

    // Scrub this plugin's HERDR_PLUGIN_* values, then pin the
    // target plugin's dirs.
    let dirs = plugin_dirs(plugin_id, None, None);
    let mut cmd = if is_ts {
        let mut c = Command::new("bun");
        c.arg(&cli_path);
        c
    } else {
        let c = Command::new(&cli_path);
        c
    };
    // For the .ts path `cli_args` already contains cli_path first;
    // for native it does not — rebuild argv correctly.
    if is_ts {
        cmd.args(&cli_args[1..]);
    } else {
        cmd.args(&cli_args);
    }
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let scrubbed = [
        "HERDR_PLUGIN_STATE_DIR",
        "HERDR_PLUGIN_CONFIG_DIR",
        "HERDR_PLUGIN_ID",
        "HERDR_PLUGIN_ROOT",
        "HERDR_PLUGIN_CONTEXT_JSON",
        "HERDR_PANE_ID",
    ];
    for (key, value) in std::env::vars() {
        if scrubbed.contains(&key.as_str()) {
            continue;
        }
        cmd.env(&key, &value);
    }
    cmd.env("HERDR_PLUGIN_STATE_DIR", &dirs.state_dir)
        .env("HERDR_PLUGIN_CONFIG_DIR", &dirs.config_dir)
        .env("HERDR_PLUGIN_ID", plugin_id);

    let mut child = cmd.spawn()?;
    // Drain pipes concurrently — a child that fills a pipe buffer
    // would otherwise block forever and never reach try_wait.
    let stdout_handle = child.stdout.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.read_to_string(&mut s);
            s
        })
    });
    let stderr_handle = child.stderr.take().map(|mut p| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = p.read_to_string(&mut s);
            s
        })
    });
    let timeout = Duration::from_millis(call.timeout_ms.unwrap_or(30_000) + 15_000);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait()? {
            Some(status) => break status,
            None => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("plugin cli timed out after {}ms", timeout.as_millis()),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    // TS `JSON.parse(stdout)` accepts any JSON value (arrays,
    // primitives); contract checks downstream reject non-objects.
    let json = serde_json::from_str::<Value>(stdout.trim()).ok();
    Ok(PluginCliRunResult {
        status: status.code().unwrap_or(-1),
        stdout,
        stderr,
        json,
    })
}

/// env_nonempty re-export for callers that need ambient env checks.
pub fn env_flag(name: &str) -> Option<String> {
    env_nonempty(name)
}
