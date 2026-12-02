//! Cross-machine handoff transport for `rebuildup.handoff` (#105, parent
//! #6 T3) — Rust port of `plugins/handoff/src/remote.ts`.
//!
//! Remote verdict (measured against herdr 0.9.5, protocol 22):
//!
//! - `herdr --remote <ssh-target>` is an interactive TUI attach path only —
//!   it cannot drive `agent.start`/`agent.prompt` headlessly.
//! - `server.ssh_agent.register` forwards the LOCAL ssh-agent socket into a
//!   remote session for agent CLIs; it is not a remote control surface.
//! - Saved machines ARE a programmatic remote path: `herdr machine list
//!   --json` enumerates profiles, and `herdr --machine <label-or-id>
//!   <command>` routes any CLI subcommand through an SSH bridge to the
//!   remote host's `herdr remote-api-bridge`, which forwards the remote
//!   API socket. Every API-backed CLI command (`api snapshot`,
//!   `workspace create`, `tab create`, `agent start|get|prompt|wait`,
//!   `pane close`, …) therefore works against the remote session and
//!   prints the same `{id, result|error}` JSON envelope as local calls.
//!
//! This module wraps that path: machine discovery/resolution, a
//! capability probe, a `HandoffTransport` implementation that shells out
//! per call (each invocation re-establishes the SSH bridge — correct but
//! not free), and the portable bundle writer. No Agent Router involvement
//! (ADR-0017); no socket-protocol reimplementation — the plugin speaks
//! only the official `herdr` CLI.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hoxay_herdr_client::dirs::plugin_dirs;
use hoxay_herdr_client::snapshot::{AgentInfo, PaneInfo, SessionSnapshot};
use serde::Serialize;
use serde_json::{json, Value};

use crate::execute::{
    AgentPromptWait, AgentStartParams, AgentWaitParams, HandoffTransport, SurfaceCreateParams,
    TabCreateParams, TransportError, WorktreeCreateParams, WorktreeCreatedResult,
};
use crate::model::{HandoffRecord, RemoteExecutionInfo, TransferIdentity, PLUGIN_ID};

// --- Errors -----------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RemoteError {
    pub message: String,
    pub kind: String,
    pub extra: Option<Value>,
}

impl RemoteError {
    pub fn new(message: impl Into<String>, kind: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: kind.into(),
            extra: None,
        }
    }
    pub fn with_extra(mut self, extra: Value) -> Self {
        self.extra = Some(extra);
        self
    }
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for RemoteError {}

// --- Process runner (injectable for tests) ------------------------------------

#[derive(Debug, Clone)]
pub struct RunResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// True when the runner killed the child at its timeout.
    pub timed_out: bool,
}

/// Injectable `herdr` CLI runner — tests substitute a fake.
pub trait HerdrRunner {
    fn run(&self, args: &[String], timeout_ms: u64) -> RunResult;
}

/// Ambient herdr vars that must never leak into remote CLI children.
const STRIPPED_ENV: &[&str] = &[
    "HERDR_SOCKET_PATH",
    "HERDR_CLIENT_SOCKET_PATH",
    "HERDR_PANE_ID",
    "HERDR_WORKSPACE_ID",
    "HERDR_TAB_ID",
    "HERDR_SESSION",
];

/// Default `herdr` binary; HERDR_BIN_PATH overrides (test/dev hook).
pub fn herdr_bin() -> String {
    std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".to_string())
}

/// Spawn the local `herdr` CLI. Each remote call is a fresh process: the
/// `--machine` bridge lifetime is bound to the CLI invocation upstream.
pub struct SpawnHerdr;

impl HerdrRunner for SpawnHerdr {
    fn run(&self, args: &[String], timeout_ms: u64) -> RunResult {
        let mut command = Command::new(herdr_bin());
        for (key, value) in std::env::vars() {
            if STRIPPED_ENV.contains(&key.as_str()) {
                continue;
            }
            command.env(&key, &value);
        }
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                return RunResult {
                    code: None,
                    stdout: String::new(),
                    stderr: e.to_string(),
                    timed_out: false,
                }
            }
        };
        let mut out_pipe = child.stdout.take().expect("stdout piped");
        let mut err_pipe = child.stderr.take().expect("stderr piped");
        let (tx_out, rx_out) = std::sync::mpsc::channel::<Vec<u8>>();
        let (tx_err, rx_err) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = out_pipe.read_to_end(&mut buf);
            let _ = tx_out.send(buf);
        });
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = Vec::new();
            let _ = err_pipe.read_to_end(&mut buf);
            let _ = tx_err.send(buf);
        });
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut timed_out = false;
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break Some(s),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        timed_out = true;
                        break None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => break None,
            }
        };
        let stdout = rx_out
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default();
        let stderr = rx_err
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_default();
        RunResult {
            code: status.and_then(|s| s.code()),
            stdout: String::from_utf8_lossy(&stdout).to_string(),
            stderr: String::from_utf8_lossy(&stderr).to_string(),
            timed_out,
        }
    }
}

// --- Envelope parsing ---------------------------------------------------------

/// Extract the last JSON envelope line from stdout (or stderr for errors).
fn parse_envelope(run: &RunResult) -> Value {
    for text in [&run.stdout, &run.stderr] {
        let lines: Vec<&str> = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| l.starts_with('{') && l.ends_with('}'))
            .collect();
        for line in lines.iter().rev() {
            if let Ok(parsed) = serde_json::from_str::<Value>(line) {
                if parsed.is_object()
                    && (parsed.get("result").is_some() || parsed.get("error").is_some())
                {
                    return parsed;
                }
            }
        }
    }
    json!({})
}

fn as_record(value: &Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        json!({})
    }
}

/// Run a remote CLI command and return its `result` payload. Throws
/// RemoteError on transport failure, nonzero exit, or an `{error}`
/// envelope — the remote server's own error code/message is preserved.
fn run_remote(
    runner: &dyn HerdrRunner,
    selector: &str,
    cli_args: &[String],
    timeout_ms: u64,
) -> Result<Value, RemoteError> {
    let mut args = vec!["--machine".to_string(), selector.to_string()];
    args.extend(cli_args.iter().cloned());
    let run = runner.run(&args, timeout_ms);
    if run.timed_out {
        return Err(RemoteError::new(
            format!(
                "herdr --machine {} {} timed out after {}ms",
                selector,
                cli_args.join(" "),
                timeout_ms
            ),
            "remote_timeout",
        )
        .with_extra(json!({ "args": args })));
    }
    let envelope = parse_envelope(&run);
    if let Some(err) = envelope.get("error") {
        let code = err
            .get("code")
            .and_then(|c| c.as_str())
            .unwrap_or("remote_error");
        let message = err
            .get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("remote command failed");
        return Err(
            RemoteError::new(format!("{code}: {message}"), format!("remote_{code}"))
                .with_extra(json!({ "code": code, "message": message })),
        );
    }
    let code = run.code;
    if code != Some(0) {
        let detail = {
            let d = if !run.stderr.trim().is_empty() {
                run.stderr.trim()
            } else {
                run.stdout.trim()
            };
            utf16_prefix(d, 400)
        };
        let detail = if detail.is_empty() {
            "no output".to_string()
        } else {
            detail
        };
        return Err(RemoteError::new(
            format!(
                "herdr --machine {} exited {}: {}",
                selector,
                code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()),
                detail
            ),
            "remote_command_failed",
        )
        .with_extra(json!({
            "exit_code": code,
            "stderr": utf16_prefix(&run.stderr, 2000),
        })));
    }
    if envelope.get("result").is_none() {
        let shown = utf16_prefix(
            if !run.stdout.is_empty() {
                &run.stdout
            } else {
                &run.stderr
            },
            300,
        );
        return Err(RemoteError::new(
            format!(
                "herdr --machine {} returned no result envelope: {}",
                selector, shown
            ),
            "remote_malformed",
        ));
    }
    Ok(envelope.get("result").cloned().unwrap_or(Value::Null))
}

/// JS `String.prototype.slice(0, n)` — UTF-16 code units.
fn utf16_prefix(s: &str, max: usize) -> String {
    crate::model::utf16_truncate(s, max).to_string()
}

// --- Saved machines ------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct SavedMachine {
    pub id: String,
    pub label: String,
    /// SSH target (host alias / user@host).
    pub target: String,
    /// Remote herdr session name bound to the profile.
    pub session: String,
    pub enabled: bool,
}

pub const DEFAULT_CALL_TIMEOUT_MS: u64 = 45_000;
/// Client ceiling added on top of server-side waits (mirrors execute.ts).
const CLIENT_MARGIN_MS: u64 = 30_000;

pub fn list_machines(runner: &dyn HerdrRunner) -> Result<Vec<SavedMachine>, RemoteError> {
    let run = runner.run(
        &["machine".into(), "list".into(), "--json".into()],
        DEFAULT_CALL_TIMEOUT_MS,
    );
    if run.code != Some(0) {
        let detail = {
            let d = if !run.stderr.trim().is_empty() {
                run.stderr.trim()
            } else {
                run.stdout.trim()
            };
            utf16_prefix(d, 300)
        };
        return Err(RemoteError::new(
            format!("herdr machine list failed: {detail}"),
            "machine_list_failed",
        ));
    }
    let parsed: Value = serde_json::from_str(run.stdout.trim()).map_err(|_| {
        RemoteError::new(
            "herdr machine list --json returned non-JSON output",
            "machine_list_failed",
        )
    })?;
    let entries = parsed.as_array().ok_or_else(|| {
        RemoteError::new(
            "herdr machine list --json returned a non-array",
            "machine_list_failed",
        )
    })?;
    let mut machines = Vec::new();
    for entry in entries {
        let e = as_record(entry);
        let (Some(id), Some(target)) = (
            e.get("id").and_then(|v| v.as_str()),
            e.get("target").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        machines.push(SavedMachine {
            id: id.to_string(),
            label: e
                .get("label")
                .and_then(|v| v.as_str())
                .unwrap_or(id)
                .to_string(),
            target: target.to_string(),
            session: e
                .get("session")
                .and_then(|v| v.as_str())
                .unwrap_or("default")
                .to_string(),
            enabled: e.get("enabled").and_then(|v| v.as_bool()) != Some(false),
        });
    }
    Ok(machines)
}

/// Resolve a `--remote` selector (machine id or label) against the saved
/// machine list. Labels match case-insensitively; ids match exactly.
pub fn resolve_machine(
    selector: &str,
    machines: &[SavedMachine],
) -> Result<SavedMachine, RemoteError> {
    if let Some(m) = machines.iter().find(|m| m.id == selector) {
        return Ok(m.clone());
    }
    let lower = selector.to_lowercase();
    let by_label: Vec<&SavedMachine> = machines
        .iter()
        .filter(|m| m.label.to_lowercase() == lower)
        .collect();
    if by_label.len() == 1 {
        return Ok(by_label[0].clone());
    }
    if by_label.len() > 1 {
        return Err(RemoteError::new(
            format!("remote selector \"{selector}\" matches multiple machines; use the machine id"),
            "machine_ambiguous",
        )
        .with_extra(json!({
            "matches": by_label.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        })));
    }
    Err(RemoteError::new(
        format!(
            "unknown remote machine \"{selector}\"; run `handoff remote-probe` to list saved machines"
        ),
        "machine_not_found",
    )
    .with_extra(json!({ "selector": selector })))
}

// --- Capability probe -----------------------------------------------------------

#[derive(Debug)]
pub struct RemoteProbe {
    pub machine: SavedMachine,
    /// Remote `session.snapshot` payload (agents normalized to a map).
    pub snapshot: SessionSnapshot,
    pub server_version: Option<String>,
    pub protocol: Option<f64>,
}

/// `session.snapshot` normalizes `agents` array → pane_id map (same as
/// herdr-client).
fn normalize_snapshot(raw: &Value) -> SessionSnapshot {
    SessionSnapshot {
        session: raw.get("session").cloned(),
        workspaces: raw
            .get("workspaces")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|w| {
                        serde_json::from_value::<hoxay_herdr_client::snapshot::WorkspaceInfo>(
                            w.clone(),
                        )
                        .ok()
                    })
                    .collect()
            })
            .unwrap_or_default(),
        tabs: raw
            .get("tabs")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        serde_json::from_value::<hoxay_herdr_client::snapshot::TabInfo>(t.clone())
                            .ok()
                    })
                    .collect()
            })
            .unwrap_or_default(),
        panes: raw
            .get("panes")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| serde_json::from_value::<PaneInfo>(p.clone()).ok())
                    .collect()
            })
            .unwrap_or_default(),
        agents: normalize_agents(raw.get("agents")),
        raw: raw.clone(),
    }
}

/// agents: array (wire) or object (already normalized) → map keyed by
/// pane_id, mirroring TS `normalizeSnapshot`.
fn normalize_agents(raw: Option<&Value>) -> BTreeMap<String, AgentInfo> {
    let mut agents = BTreeMap::new();
    match raw {
        Some(Value::Array(arr)) => {
            for agent in arr {
                if let Ok(info) = serde_json::from_value::<AgentInfo>(agent.clone()) {
                    if let Some(pid) = info.pane_id.clone() {
                        agents.insert(pid, info);
                    }
                }
            }
        }
        Some(Value::Object(map)) => {
            for (pid, agent) in map {
                if let Ok(info) = serde_json::from_value::<AgentInfo>(agent.clone()) {
                    agents.insert(pid.clone(), info);
                }
            }
        }
        _ => {}
    }
    agents
}

/// Probe a saved machine: resolve the selector, then fetch the remote
/// `session.snapshot` through `herdr --machine <sel> api snapshot`.
/// Any failure is classified — unreachable host, disabled machine, old
/// herdr without `remote-api-bridge`, or malformed output — and thrown
/// as RemoteError; success is never assumed.
pub fn probe_remote(
    selector: &str,
    runner: &dyn HerdrRunner,
    machines: Option<Vec<SavedMachine>>,
) -> Result<RemoteProbe, RemoteError> {
    let machines = match machines {
        Some(m) => m,
        None => list_machines(runner)?,
    };
    let machine = resolve_machine(selector, &machines)?;
    if !machine.enabled {
        return Err(RemoteError::new(
            format!(
                "remote machine \"{}\" is disabled; enable it with `herdr machine enable {}`",
                machine.label, machine.id
            ),
            "machine_disabled",
        )
        .with_extra(json!({ "machine_id": machine.id })));
    }
    let result = match run_remote(
        runner,
        &machine.id,
        &["api".into(), "snapshot".into()],
        DEFAULT_CALL_TIMEOUT_MS,
    ) {
        Ok(r) => r,
        Err(err) => {
            // A missing remote-api-bridge surfaces as a remote-side
            // failure; reclassify known herdr capability gaps honestly.
            let re = |message: String, kind: &str, extra: Value| RemoteError {
                message,
                kind: kind.to_string(),
                extra: Some(extra),
            };
            let msg_lower = err.message.to_lowercase();
            if msg_lower.contains("remote-api-bridge")
                || msg_lower.contains("machine api forwarding")
                || msg_lower.contains("does not support")
            {
                return Err(re(
                    format!(
                        "remote machine \"{}\" runs a herdr without machine API forwarding (needs remote-api-bridge, herdr ≥ the version that introduced it); upgrade herdr on {}",
                        machine.label, machine.target
                    ),
                    "unsupported_remote",
                    json!({ "machine_id": machine.id, "cause": err.message }),
                ));
            }
            if err.kind == "remote_command_failed" || err.kind == "remote_timeout" {
                return Err(re(
                    format!(
                        "remote machine \"{}\" ({}) unreachable: {}",
                        machine.label, machine.target, err.message
                    ),
                    "remote_unreachable",
                    json!({ "machine_id": machine.id, "cause": err.message }),
                ));
            }
            return Err(err);
        }
    };
    let record = as_record(&result);
    let raw_snapshot = record
        .get("snapshot")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| result.clone());
    let snapshot = normalize_snapshot(&raw_snapshot);
    let version = raw_snapshot
        .get("version")
        .and_then(|v| v.as_str())
        .map(String::from);
    let protocol = raw_snapshot.get("protocol").and_then(|v| v.as_f64());
    Ok(RemoteProbe {
        machine,
        snapshot,
        server_version: version,
        protocol,
    })
}

pub fn remote_info_of(probe: &RemoteProbe) -> RemoteExecutionInfo {
    RemoteExecutionInfo {
        machine_id: probe.machine.id.clone(),
        label: probe.machine.label.clone(),
        target: probe.machine.target.clone(),
        session: probe.machine.session.clone(),
        enabled: probe.machine.enabled,
        probed_at: crate::model::now_iso_chrono(),
        server_version: probe.server_version.clone(),
        protocol: probe.protocol,
    }
}

// --- CLI-backed remote transport -------------------------------------------------

fn surface_args(params: &SurfaceCreateParams) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(cwd) = &params.cwd {
        args.push("--cwd".into());
        args.push(cwd.clone());
    }
    if let Some(label) = &params.label {
        args.push("--label".into());
        args.push(label.clone());
    }
    if params.focus == Some(true) {
        args.push("--focus".into());
    } else if params.focus == Some(false) {
        args.push("--no-focus".into());
    }
    args
}

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|a| a.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// `HandoffTransport` over `herdr --machine <id> <cli>`. Each method maps
/// to the official CLI subcommand that wraps the same socket-API method;
/// result envelopes are unwrapped with the same tolerant shapes as
/// packages/herdr-client. Every call re-opens the SSH bridge — slow but
/// stateless and honest.
pub struct RemoteCliTransport<'a> {
    machine: &'a SavedMachine,
    runner: &'a dyn HerdrRunner,
}

impl<'a> RemoteCliTransport<'a> {
    pub fn new(machine: &'a SavedMachine, runner: &'a dyn HerdrRunner) -> Self {
        Self { machine, runner }
    }

    fn call(&self, cli_args: &[String], timeout_ms: u64) -> Result<Value, TransportError> {
        run_remote(self.runner, &self.machine.id, cli_args, timeout_ms).map_err(|e| {
            TransportError {
                message: e.message,
                timed_out: e.kind == "remote_timeout",
            }
        })
    }
}

impl HandoffTransport for RemoteCliTransport<'_> {
    fn snapshot(&self) -> Result<SessionSnapshot, TransportError> {
        let result = self.call(&["api".into(), "snapshot".into()], DEFAULT_CALL_TIMEOUT_MS)?;
        let record = as_record(&result);
        let raw = record
            .get("snapshot")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(result);
        Ok(normalize_snapshot(&raw))
    }

    fn workspace_create(&self, params: &SurfaceCreateParams) -> Result<Value, TransportError> {
        let mut args = vec!["workspace".into(), "create".into()];
        args.extend(surface_args(params));
        let result = self.call(&args, DEFAULT_CALL_TIMEOUT_MS)?;
        let r = as_record(&result);
        Ok(json!({
            "type": "workspace_created",
            "workspace": as_record(r.get("workspace").unwrap_or(&Value::Null)),
            "tab": as_record(r.get("tab").unwrap_or(&Value::Null)),
            "root_pane": as_record(r.get("root_pane").unwrap_or(&Value::Null)),
        }))
    }

    fn tab_create(&self, params: &TabCreateParams) -> Result<Value, TransportError> {
        let mut args = vec!["tab".into(), "create".into()];
        if let Some(ws) = &params.workspace_id {
            args.push("--workspace".into());
            args.push(ws.clone());
        }
        args.extend(surface_args(&params.surface));
        let result = self.call(&args, DEFAULT_CALL_TIMEOUT_MS)?;
        let r = as_record(&result);
        Ok(json!({
            "type": "tab_created",
            "tab": as_record(r.get("tab").unwrap_or(&Value::Null)),
            "root_pane": as_record(r.get("root_pane").unwrap_or(&Value::Null)),
        }))
    }

    fn agent_start(&self, params: &AgentStartParams) -> Result<Value, TransportError> {
        let mut args = vec![
            "agent".into(),
            "start".into(),
            params.name.clone(),
            "--kind".into(),
            params.kind.clone(),
            "--pane".into(),
            params.pane_id.clone(),
        ];
        if let Some(t) = params.timeout_ms {
            args.push("--timeout".into());
            args.push(t.to_string());
        }
        if let Some(a) = &params.args {
            if !a.is_empty() {
                args.push("--".into());
                args.extend(a.iter().cloned());
            }
        }
        let client_timeout =
            params.timeout_ms.unwrap_or(30_000) + CLIENT_MARGIN_MS + DEFAULT_CALL_TIMEOUT_MS;
        let result = self.call(&args, client_timeout)?;
        // Tolerant unwrap mirrors agents.ts: `{type:"agent_started",agent,argv}`.
        let r = as_record(&result);
        let inner = r
            .get("agent_started")
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or_else(|| result.clone());
        let inner = as_record(&inner);
        Ok(json!({
            "agent": inner.get("agent").cloned().unwrap_or_else(|| r.get("agent").cloned().unwrap_or(Value::Null)),
            "argv": strings(inner.get("argv")),
        }))
    }

    fn agent_get(&self, target: &str) -> Result<Value, TransportError> {
        let result = self.call(
            &["agent".into(), "get".into(), target.to_string()],
            DEFAULT_CALL_TIMEOUT_MS,
        )?;
        let r = as_record(&result);
        Ok(r.get("agent").cloned().unwrap_or(result))
    }

    fn agent_prompt(
        &self,
        target: &str,
        text: &str,
        wait: Option<&AgentPromptWait>,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError> {
        let mut args = vec![
            "agent".into(),
            "prompt".into(),
            target.to_string(),
            text.to_string(),
        ];
        if let Some(w) = wait {
            if let Some(until) = &w.until {
                for status in until {
                    args.push("--until".into());
                    args.push(status.clone());
                }
            }
            if let Some(t) = w.timeout_ms {
                args.push("--timeout".into());
                args.push(t.to_string());
            }
            // wait implies --wait upstream; without it the CLI submits only.
            // TS: args.splice(3, 0, "--wait") — inserted before `text`.
            args.insert(3, "--wait".into());
        }
        self.call(&args, timeout_ms.unwrap_or(DEFAULT_CALL_TIMEOUT_MS))
    }

    fn agent_wait(
        &self,
        target: &str,
        params: &AgentWaitParams,
        timeout_ms: Option<u64>,
    ) -> Result<Value, TransportError> {
        let mut args = vec!["agent".into(), "wait".into(), target.to_string()];
        if let Some(until) = &params.until {
            for status in until {
                args.push("--until".into());
                args.push(status.clone());
            }
        }
        if let Some(t) = params.timeout_ms {
            args.push("--timeout".into());
            args.push(t.to_string());
        }
        let client_timeout = timeout_ms.unwrap_or_else(|| {
            params.timeout_ms.unwrap_or(0) + CLIENT_MARGIN_MS + DEFAULT_CALL_TIMEOUT_MS
        });
        self.call(&args, client_timeout)
    }

    fn pane_close(&self, pane_id: &str) -> Result<Value, TransportError> {
        self.call(
            &["pane".into(), "close".into(), pane_id.to_string()],
            DEFAULT_CALL_TIMEOUT_MS,
        )
    }

    fn worktree_create(
        &self,
        params: &WorktreeCreateParams,
    ) -> Result<WorktreeCreatedResult, TransportError> {
        let mut args = vec!["worktree".into(), "create".into()];
        if let Some(cwd) = &params.cwd {
            args.push("--cwd".into());
            args.push(cwd.clone());
        }
        if let Some(label) = &params.label {
            args.push("--label".into());
            args.push(label.clone());
        }
        if let Some(branch) = &params.branch {
            args.push("--branch".into());
            args.push(branch.clone());
        }
        if let Some(base) = &params.base {
            args.push("--base".into());
            args.push(base.clone());
        }
        if let Some(path) = &params.path {
            args.push("--path".into());
            args.push(path.clone());
        }
        if params.focus == Some(true) {
            args.push("--focus".into());
        } else if params.focus == Some(false) {
            args.push("--no-focus".into());
        }
        let result = self.call(&args, DEFAULT_CALL_TIMEOUT_MS)?;
        let r = as_record(&result);
        Ok(WorktreeCreatedResult {
            workspace: r.get("workspace").cloned().unwrap_or(Value::Null),
            tab: r.get("tab").cloned().unwrap_or(Value::Null),
            root_pane: as_record(r.get("root_pane").unwrap_or(&Value::Null)),
            worktree: as_record(r.get("worktree").unwrap_or(&Value::Null)),
        })
    }
}

// --- Portable bundle -------------------------------------------------------------

pub const BUNDLE_CONTRACT: &str = "herdr-plugins.handoff/bundle/v1";

#[derive(Debug, Clone, Serialize)]
pub struct BundleRefEntry {
    #[serde(rename = "ref")]
    pub ref_: crate::model::PayloadRef,
    /// `plugin_state` refs resolve against rebuildup.* plugin state on
    /// the SOURCE host only — the remote host has no access unless the
    /// same plugins+state exist there. `external` refs carry their value
    /// inline.
    pub portability: &'static str,
    pub resolvable_on_remote: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PortableBundle {
    pub contract: &'static str,
    pub generated_at: String,
    pub generator: &'static str,
    pub handoff_id: String,
    pub remote: RemoteExecutionInfo,
    pub source: TransferIdentity,
    pub strategy: crate::model::HandoffStrategy,
    pub target_hint: Option<crate::model::TargetSpec>,
    pub payload: BundlePayload,
    /// Human/agent-facing transfer instructions.
    pub instructions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BundlePayload {
    pub refs: Vec<BundleRefEntry>,
    pub excerpt: Option<crate::model::PayloadExcerpt>,
    pub requirements: Vec<String>,
}

/// Build the portable bundle for a cross-machine handoff. The payload is
/// already references + bounded excerpt; the bundle makes portability
/// explicit: plugin-state refs are marked `plugin_state` /
/// `resolvable_on_remote: false` (they are external_ref on the remote
/// host), external refs keep their inline value, and the excerpt +
/// requirements travel inline. No transcript copies, no fabricated
/// remote resolution.
pub fn build_portable_bundle(
    record: &HandoffRecord,
    remote: &RemoteExecutionInfo,
    now_ms: Option<i64>,
) -> PortableBundle {
    let refs: Vec<BundleRefEntry> = record
        .payload
        .refs
        .iter()
        .map(|r| {
            let external = matches!(r, crate::model::PayloadRef::External { .. });
            BundleRefEntry {
                ref_: r.clone(),
                portability: if external { "external" } else { "plugin_state" },
                resolvable_on_remote: external,
            }
        })
        .collect();
    let plugin_state_refs = refs
        .iter()
        .filter(|r| r.portability == "plugin_state")
        .count();
    let mut instructions = vec![
        format!(
            "Handoff {} was transferred to remote herdr machine \"{}\" ({}, session {}).",
            record.id, remote.label, remote.target, remote.session
        ),
        "Source identity (host/session/workspace/pane/agent_session/state_change_seq) is recorded under `source`; it describes the ORIGIN agent, not this session.".to_string(),
        "Payload refs of portability `plugin_state` name objects in rebuildup.* plugin state on the SOURCE host; treat them as external_ref here — do not assume the owning plugins or their state exist on this host.".to_string(),
        "The bounded excerpt and requirements under `payload` are the inline context for this transfer; resolve external refs on demand.".to_string(),
    ];
    if plugin_state_refs > 0 {
        instructions.push(format!(
            "{plugin_state_refs} plugin_state ref(s) cannot be resolved on the remote host; if their content is required, re-create equivalent refs locally or ask the operator to transfer the underlying objects."
        ));
    }
    PortableBundle {
        contract: BUNDLE_CONTRACT,
        generated_at: now_ms
            .map(crate::model::iso_now_ms)
            .unwrap_or_else(crate::model::now_iso_chrono),
        generator: PLUGIN_ID,
        handoff_id: record.id.clone(),
        remote: remote.clone(),
        source: record.transfer.clone(),
        strategy: record.strategy,
        target_hint: record.target.clone(),
        payload: BundlePayload {
            refs,
            excerpt: record.payload.excerpt.clone(),
            requirements: record.payload.requirements.clone().unwrap_or_default(),
        },
        instructions,
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecutionBundleInfo {
    pub contract: &'static str,
    pub path: String,
    pub refs: usize,
    pub plugin_state_refs: usize,
    pub external_refs: usize,
}

pub fn bundle_file_path(handoff_id: &str) -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None)
        .state_dir
        .join("bundles")
        .join(format!("{handoff_id}.json"))
}

/// Atomic tmp+rename write, same discipline as state.ts.
pub fn write_bundle(bundle: &PortableBundle, handoff_id: &str) -> Result<String, String> {
    let file = bundle_file_path(handoff_id);
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    }
    let tmp = {
        let mut p = file.clone().into_os_string();
        p.push(format!(".tmp-{}", std::process::id()));
        PathBuf::from(p)
    };
    let body = serde_json::to_string_pretty(bundle)
        .map_err(|e| format!("failed to serialize bundle: {e}"))?;
    fs::write(&tmp, format!("{body}\n"))
        .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, &file).map_err(|e| {
        format!(
            "failed to rename {} → {}: {e}",
            tmp.display(),
            file.display()
        )
    })?;
    Ok(file.to_string_lossy().to_string())
}
