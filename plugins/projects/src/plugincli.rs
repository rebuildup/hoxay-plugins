//! Sibling-plugin CLI access for rebuildup.projects (ADR-0029 §2,
//! ADR-0013 env-pin pattern) — Rust port of `plugincli.ts` +
//! `inbox-source.ts`.
//!
//! Two sibling consumers:
//! - `rebuildup.git` (`herdr-plugins.git/v1`) for pane-addressed `status`
//!   summaries on open worktrees (worktrees.rs);
//! - `rebuildup.inbox` `transitions` CLI for the settle-trigger drain
//!   (triggers.rs, #182).
//!
//! Roots resolve from an explicit override, the sibling `../<name>`
//! directory, or `herdr plugin list --json`. Child envs are scrubbed of
//! caller HERDR_* context before pinning the TARGET plugin's dirs —
//! ambient values belong to rebuildup.projects and must never redirect
//! the child's state/socket resolution.

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use hoxay_herdr_client::dirs::{herdr_config_dir, herdr_state_dir, plugin_dirs, plugin_path_component};
use hoxay_herdr_client::pluginroot::{
    discover_via_herdr, is_plugin_root, own_plugin_root, plugin_cli_path, plugin_dir_name,
};

pub const GIT_PLUGIN_ID: &str = "rebuildup.git";
pub const GIT_CONTRACT: &str = "herdr-plugins.git/v1";
pub const INBOX_PLUGIN_ID: &str = "rebuildup.inbox";

const GIT_ROOT_ENV: &str = "HERDR_PROJECTS_ROOT_GIT";

/// This plugin's own root (plugins/projects).
pub fn projects_plugin_root() -> PathBuf {
    own_plugin_root(env!("CARGO_MANIFEST_DIR"))
}

fn normalize_lexical(path: &Path) -> PathBuf {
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

fn resolve_path(p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

#[derive(Debug, Clone)]
pub enum GitPluginRootResolution {
    Ok { root: PathBuf, via: &'static str },
    Err { error: String },
}

///
/// Resolve the rebuildup.git plugin root. Never panics — failures are
/// structured so the association surface can degrade honestly.
pub fn resolve_git_plugin_root() -> GitPluginRootResolution {
    if let Some(override_) = std::env::var(GIT_ROOT_ENV).ok().filter(|v| !v.is_empty()) {
        let candidate = normalize_lexical(&resolve_path(&override_));
        if is_plugin_root(&candidate, GIT_PLUGIN_ID, true) {
            return GitPluginRootResolution::Ok {
                root: candidate,
                via: "override",
            };
        }
        return GitPluginRootResolution::Err {
            error: format!(
                "{GIT_ROOT_ENV}={} is not a {GIT_PLUGIN_ID} plugin",
                candidate.display()
            ),
        };
    }
    let sibling = normalize_lexical(
        &projects_plugin_root()
            .join("..")
            .join(plugin_dir_name(GIT_PLUGIN_ID)),
    );
    if is_plugin_root(&sibling, GIT_PLUGIN_ID, true) {
        return GitPluginRootResolution::Ok {
            root: sibling,
            via: "sibling",
        };
    }
    if let Some(discovered) = discover_via_herdr(GIT_PLUGIN_ID) {
        let dir = PathBuf::from(&discovered);
        if is_plugin_root(&dir, GIT_PLUGIN_ID, true) {
            return GitPluginRootResolution::Ok {
                root: dir,
                via: "herdr-plugin-list",
            };
        }
    }
    GitPluginRootResolution::Err {
        error: format!(
            "{GIT_PLUGIN_ID} plugin not found; install it or set {GIT_ROOT_ENV} (resolution: override → sibling → herdr plugin list)"
        ),
    }
}

// --- sibling plugin CLI invocation ------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct GitPluginCliCall {
    pub socket_path: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct GitPluginCliResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    pub json: Option<Value>,
    /// Parsed `{error:{kind,message}}` from stderr, when present.
    pub error: Option<(String, String)>,
}

///
/// Spawn the git plugin CLI (platform-aware `bin/git` → `src/cli.ts` →
/// cargo target, #337) with a fully scrubbed env. Only read-only git-v1
/// commands may be passed.
pub fn run_git_plugin_cli(
    root: &Path,
    args: &[String],
    call: &GitPluginCliCall,
) -> std::io::Result<GitPluginCliResult> {
    let cli_path = plugin_cli_path(root, GIT_PLUGIN_ID);
    let is_ts = cli_path.extension().is_some_and(|e| e == "ts");

    let mut cli_args: Vec<String> = Vec::new();
    if is_ts {
        cli_args.push(cli_path.to_string_lossy().to_string());
    }
    cli_args.extend(args.iter().cloned());
    cli_args.push("--socket".to_string());
    cli_args.push(call.socket_path.clone());

    // Strip every ambient HERDR_* value, then pin the git plugin's own
    // dirs + id + the resolved socket (ADR-0013 env-pin pattern).
    let component = plugin_path_component(GIT_PLUGIN_ID);
    let state_dir = herdr_state_dir().join("plugins").join(&component);
    let config_dir = herdr_config_dir().join("plugins").join("config").join(&component);

    let mut cmd = if is_ts {
        let mut c = Command::new("bun");
        c.arg(&cli_path);
        c
    } else {
        Command::new(&cli_path)
    };
    if is_ts {
        cmd.args(&cli_args[1..]);
    } else {
        cmd.args(&cli_args);
    }
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (key, value) in std::env::vars() {
        if key.starts_with("HERDR_") {
            continue;
        }
        cmd.env(&key, &value);
    }
    cmd.env("HERDR_PLUGIN_STATE_DIR", &state_dir)
        .env("HERDR_PLUGIN_CONFIG_DIR", &config_dir)
        .env("HERDR_PLUGIN_ID", GIT_PLUGIN_ID)
        .env("HERDR_SOCKET_PATH", &call.socket_path);

    let mut child = cmd.spawn()?;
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
    let timeout = Duration::from_millis(call.timeout_ms + 15_000);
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

    let stdout = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();

    // TS `JSON.parse(stdout)` accepts any JSON value; contract checks
    // downstream reject non-objects.
    let json = serde_json::from_str::<Value>(stdout.trim()).ok();
    let error = serde_json::from_str::<Value>(stderr.trim())
        .ok()
        .and_then(|v| {
            let kind = v.get("error")?.get("kind")?.as_str()?.to_string();
            let message = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            Some((kind, message))
        });
    Ok(GitPluginCliResult {
        status: status.code().unwrap_or(-1),
        stdout,
        stderr,
        json,
        error,
    })
}

// --- inbox plugin source ----------------------------------------------------

#[derive(Debug, Clone)]
pub struct InboxSource {
    pub plugin_root: PathBuf,
    pub cli_path: PathBuf,
    pub state_dir: PathBuf,
    pub config_dir: PathBuf,
    pub resolved_via: &'static str, // "override" | "sibling" | "herdr-plugin-list"
}

#[derive(Debug, Clone)]
pub enum ResolveInboxResult {
    Ok { source: InboxSource },
    Err { error: String, kind: String },
}

fn default_inbox_state_dir() -> PathBuf {
    plugin_dirs(INBOX_PLUGIN_ID, None, None).state_dir
}

fn default_inbox_config_dir() -> PathBuf {
    plugin_dirs(INBOX_PLUGIN_ID, None, None).config_dir
}

///
/// Resolve the inbox plugin root + its state/config dirs. Never panics;
/// failures are structured so the drain can report `inbox_unavailable`.
pub fn resolve_inbox_source(override_root: Option<&str>) -> ResolveInboxResult {
    let mut root: Option<PathBuf> = None;
    let mut resolved_via: &'static str = "override";

    if let Some(ov) = override_root {
        if !ov.is_empty() {
            let candidate = normalize_lexical(&resolve_path(ov));
            // Manifest tolerated — the CLI entrypoint alone is enough
            // signal (same as TS isPluginRoot without requireManifest).
            if is_plugin_root(&candidate, INBOX_PLUGIN_ID, false) {
                root = Some(candidate);
            } else {
                return ResolveInboxResult::Err {
                    kind: "inbox_unavailable".to_string(),
                    error: format!(
                        "inbox root {} is not a rebuildup.inbox plugin root",
                        candidate.display()
                    ),
                };
            }
        }
    }
    if root.is_none() {
        let sibling = normalize_lexical(&projects_plugin_root().join("..").join("inbox"));
        if is_plugin_root(&sibling, INBOX_PLUGIN_ID, false) {
            root = Some(sibling);
            resolved_via = "sibling";
        } else if let Some(discovered) = discover_via_herdr(INBOX_PLUGIN_ID) {
            let dir = PathBuf::from(&discovered);
            if is_plugin_root(&dir, INBOX_PLUGIN_ID, false) {
                root = Some(dir);
                resolved_via = "herdr-plugin-list";
            }
        }
    }

    let root = match root {
        Some(r) => r,
        None => {
            return ResolveInboxResult::Err {
                kind: "inbox_unavailable".to_string(),
                error: "rebuildup.inbox plugin not found; install it or set inboxRoot in config.json / pass --inbox-root".to_string(),
            };
        }
    };

    ResolveInboxResult::Ok {
        source: InboxSource {
            cli_path: plugin_cli_path(&root, INBOX_PLUGIN_ID),
            plugin_root: root,
            state_dir: default_inbox_state_dir(),
            config_dir: default_inbox_config_dir(),
            resolved_via,
        },
    }
}

#[derive(Debug, Clone, Default)]
pub struct InboxCliCallOptions {
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct InboxCliResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    pub json: Option<Value>,
}

///
/// Run `inbox <args>` with plugin dirs pinned to the *inbox* plugin.
/// Never panics on non-zero exit — callers inspect `status`/`json`.
pub fn run_inbox_cli(
    source: &InboxSource,
    args: &[String],
    call: &InboxCliCallOptions,
) -> std::io::Result<InboxCliResult> {
    let cli_path = &source.cli_path;
    let is_ts = cli_path.extension().is_some_and(|e| e == "ts");

    let mut argv: Vec<String> = Vec::new();
    if is_ts {
        argv.push(cli_path.to_string_lossy().to_string());
    }
    argv.extend(args.iter().cloned());

    // Scrub the full plugin-context set (same six vars plugins/git
    // strips — defense in depth), then pin the inbox plugin's dirs.
    // Other HERDR_* values (socket/session) pass through.
    let scrubbed = [
        "HERDR_PLUGIN_STATE_DIR",
        "HERDR_PLUGIN_CONFIG_DIR",
        "HERDR_PLUGIN_ID",
        "HERDR_PLUGIN_ROOT",
        "HERDR_PLUGIN_CONTEXT_JSON",
        "HERDR_PANE_ID",
    ];

    let mut cmd = if is_ts {
        let mut c = Command::new("bun");
        c.arg(cli_path);
        c
    } else {
        Command::new(cli_path)
    };
    if is_ts {
        cmd.args(&argv[1..]);
    } else {
        cmd.args(&argv);
    }
    cmd.current_dir(&source.plugin_root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (key, value) in std::env::vars() {
        if scrubbed.contains(&key.as_str()) {
            continue;
        }
        cmd.env(&key, &value);
    }
    cmd.env("HERDR_PLUGIN_STATE_DIR", &source.state_dir)
        .env("HERDR_PLUGIN_CONFIG_DIR", &source.config_dir)
        .env("HERDR_PLUGIN_ID", INBOX_PLUGIN_ID);

    let mut child = cmd.spawn()?;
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
    let timeout = Duration::from_millis(call.timeout_ms.unwrap_or(30_000) + 10_000);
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
                        format!("inbox cli timed out after {}ms", timeout.as_millis()),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    };

    let stdout = stdout_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let stderr = stderr_handle.and_then(|h| h.join().ok()).unwrap_or_default();
    let json = serde_json::from_str::<Value>(stdout.trim()).ok();
    Ok(InboxCliResult {
        status: status.code().unwrap_or(-1),
        stdout,
        stderr,
        json,
    })
}

/// Session/target flags forwarded to the inbox CLI verbatim.
pub fn inbox_target_args(call: &InboxCliCallOptions) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(session) = &call.session {
        args.push("--session".to_string());
        args.push(session.clone());
    }
    if let Some(socket) = &call.socket_path {
        args.push("--socket".to_string());
        args.push(socket.clone());
    }
    if let Some(timeout) = call.timeout_ms {
        args.push("--timeout".to_string());
        args.push(timeout.to_string());
    }
    args
}
