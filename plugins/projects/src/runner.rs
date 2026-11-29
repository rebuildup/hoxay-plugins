//! Script execution engine for `rebuildup.projects` (#53, ADR-0010) —
//! Rust port of `plugins/projects/src/runner.ts`.
//!
//! Executes resolved project scripts in dedicated herdr panes created
//! via the Socket API (`workspace.create` → `pane.send_input` →
//! `pane.wait_for_output`). Completion is detected ONLY by a per-run
//! output marker (`__HERDR_DONE_<run-id>__=<exit code>`); exit status is
//! parsed from that marker's digits, never inferred from pane text,
//! process liveness, or pane close events. A run whose pane vanishes
//! before the marker is recorded `unknown` — never fabricated success.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hoxay_herdr_client::commands::CallOptions;
use hoxay_herdr_client::dirs::plugin_dirs;
use hoxay_herdr_client::socket::{request, ClientError};
use hoxay_herdr_client::target::{resolve_socket_path, ResolveTargetOptions};
use serde_json::{json, Map, Value};

use crate::runs::{
    is_active_run_result, load_runs, read_run_log, runs_dir, update_runs, write_run_log, RunScriptRef, RunTrigger, ScriptRun, RUN_RESULT_FAILED, RUN_RESULT_RUNNING,
    RUN_RESULT_STOP_UNCONFIRMED, RUN_RESULT_STOPPED, RUN_RESULT_STOPPING, RUN_RESULT_SUCCESS,
    RUN_RESULT_UNKNOWN,
};
use crate::state::{now_iso, PLUGIN_ID, Project};
use rand::Rng;

// --- Transport -------------------------------------------------------------

/// One pane record as returned by `pane.get` (only the fields the
/// ownership check reads).
#[derive(Debug, Clone, Default)]
pub struct PaneRecord {
    pub pane_id: String,
    pub workspace_id: Option<String>,
    pub tab_id: Option<String>,
}

/// `pane.process_info` subset used by shell detection and stop confirm.
#[derive(Debug, Clone, Default)]
pub struct PaneProcessInfo {
    pub shell_pid: Option<i64>,
    pub foreground_processes: Vec<PaneProcessProc>,
}

#[derive(Debug, Clone, Default)]
pub struct PaneProcessProc {
    pub pid: Option<i64>,
    pub name: Option<String>,
    pub argv0: Option<String>,
    pub cmdline: Option<String>,
}

/// Adapt the typed herdr-client socket calls for one invocation.
pub struct HerdrTransport {
    pub options: CallOptions,
}

impl HerdrTransport {
    pub fn new(options: CallOptions) -> Self {
        Self { options }
    }

    fn socket(&self) -> Result<String, TransportError> {
        resolve_socket_path(&ResolveTargetOptions {
            session: self.options.session.clone(),
            socket_path: self.options.socket_path.clone(),
            mutation: self.options.mutation,
        })
        .map_err(|e| TransportError {
            message: e.message,
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })
    }

    fn call(&self, method: &str, params: Value, timeout_ms: Option<u64>) -> Result<Value, TransportError> {
        let socket = self.socket()?;
        let timeout = timeout_ms
            .or(self.options.timeout_ms)
            .unwrap_or(10_000);
        request(&socket, method, params, timeout).map_err(map_client_error)
    }
}

#[derive(Debug)]
pub struct TransportError {
    pub message: String,
    pub timed_out: bool,
    pub gone: bool,
    pub is_rpc: bool,
    /// Structured error kind (`shell_unknown`, `not_a_shell`,
    /// `ambiguous_run`, `run_not_found`, ...) — the TS `err.kind`.
    pub kind: Option<String>,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for TransportError {}

fn map_client_error(e: ClientError) -> TransportError {
    match &e {
        ClientError::Timeout(_) => TransportError {
            message: e.to_string(),
            timed_out: true,
            gone: false,
            is_rpc: false,
            kind: None,
        },
        ClientError::Rpc(rpc) => TransportError {
            message: format!("{}: {}", rpc.code, rpc.message),
            timed_out: false,
            gone: is_pane_gone_message(&rpc.code) || is_pane_gone_message(&rpc.message),
            is_rpc: true,
            kind: None,
        },
        other => TransportError {
            message: other.to_string(),
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        },
    }
}

/// TS herdr-client wraps RPC errors as `HerdrRpcError` whose `code`
/// carries e.g. `not_found`; socket failures are raw errors. Mirror the
/// classification: `gone` marks pane-absence evidence.
fn is_pane_gone_message(s: &str) -> bool {
    let lower = s.to_lowercase();
    ["not_found", "no_such", "gone", "exited", "missing", "closed"]
        .iter()
        .any(|pat| lower.contains(pat))
}

pub fn herdr_transport(options: CallOptions) -> HerdrTransport {
    HerdrTransport::new(options)
}

impl HerdrTransport {
    /// `workspace.create` → normalized `{workspace, tab, root_pane}`.
    pub fn workspace_create(
        &self,
        cwd: Option<&str>,
        label: Option<&str>,
        focus: Option<bool>,
    ) -> Result<Value, TransportError> {
        let mut params = Map::new();
        if let Some(c) = cwd {
            params.insert("cwd".into(), Value::from(c));
        }
        if let Some(l) = label {
            params.insert("label".into(), Value::from(l));
        }
        if let Some(f) = focus {
            params.insert("focus".into(), Value::from(f));
        }
        let result = self.call("workspace.create", Value::Object(params), None)?;
        Ok(json!({
            "workspace": result.get("workspace").cloned().unwrap_or(Value::Null),
            "tab": result.get("tab").cloned().unwrap_or(Value::Null),
            "root_pane": result.get("root_pane").cloned().unwrap_or(Value::Null),
        }))
    }

    pub fn pane_send_input(
        &self,
        pane_id: &str,
        text: Option<&str>,
        keys: Option<&[String]>,
    ) -> Result<Value, TransportError> {
        let mut params = Map::new();
        params.insert("pane_id".into(), Value::from(pane_id));
        if let Some(t) = text {
            params.insert("text".into(), Value::from(t));
        }
        if let Some(k) = keys {
            params.insert(
                "keys".into(),
                Value::Array(k.iter().map(|s| Value::from(s.clone())).collect()),
            );
        }
        self.call("pane.send_input", Value::Object(params), None)
    }

    pub fn pane_send_keys(&self, pane_id: &str, keys: &[String]) -> Result<Value, TransportError> {
        self.call(
            "pane.send_keys",
            json!({
                "pane_id": pane_id,
                "keys": keys,
            }),
            None,
        )
    }

    /// `pane.wait_for_output` — the client timeout must outlive the
    /// server-side wait or the client gives up first.
    pub fn pane_wait_for_output(
        &self,
        pane_id: &str,
        source: &str,
        match_type: &str,
        match_value: &str,
        timeout_ms: Option<u64>,
        lines: Option<u64>,
        strip_ansi: Option<bool>,
    ) -> Result<Value, TransportError> {
        let mut params = Map::new();
        params.insert("pane_id".into(), Value::from(pane_id));
        params.insert("source".into(), Value::from(source));
        params.insert(
            "match".into(),
            json!({"type": match_type, "value": match_value}),
        );
        if let Some(t) = timeout_ms {
            params.insert("timeout_ms".into(), Value::from(t));
        }
        if let Some(l) = lines {
            params.insert("lines".into(), Value::from(l));
        }
        if let Some(s) = strip_ansi {
            params.insert("strip_ansi".into(), Value::from(s));
        }
        let client_timeout = timeout_ms.unwrap_or(0) + 30_000;
        self.call("pane.wait_for_output", Value::Object(params), Some(client_timeout))
    }

    pub fn pane_process_info(&self, pane_id: &str) -> Result<PaneProcessInfo, TransportError> {
        let result = self.call(
            "pane.process_info",
            json!({"pane_id": pane_id}),
            None,
        )?;
        let info = result.get("process_info").cloned().unwrap_or(Value::Null);
        let procs = info
            .get("foreground_processes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|p| PaneProcessProc {
                        pid: p.get("pid").and_then(Value::as_i64),
                        name: p.get("name").and_then(Value::as_str).map(str::to_string),
                        argv0: p.get("argv0").and_then(Value::as_str).map(str::to_string),
                        cmdline: p.get("cmdline").and_then(Value::as_str).map(str::to_string),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(PaneProcessInfo {
            shell_pid: info.get("shell_pid").and_then(Value::as_i64),
            foreground_processes: procs,
        })
    }

    pub fn pane_get(&self, pane_id: &str) -> Result<PaneRecord, TransportError> {
        let result = self.call("pane.get", json!({"pane_id": pane_id}), None)?;
        let pane = result.get("pane").cloned().unwrap_or(Value::Null);
        Ok(PaneRecord {
            pane_id: pane
                .get("pane_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            workspace_id: pane
                .get("workspace_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            tab_id: pane.get("tab_id").and_then(Value::as_str).map(str::to_string),
        })
    }

    pub fn pane_read(
        &self,
        pane_id: &str,
        source: &str,
        lines: Option<u64>,
    ) -> Result<String, TransportError> {
        let mut params = Map::new();
        params.insert("pane_id".into(), Value::from(pane_id));
        params.insert("source".into(), Value::from(source));
        if let Some(l) = lines {
            params.insert("lines".into(), Value::from(l));
        }
        params.insert("strip_ansi".into(), Value::from(true));
        let result = self.call("pane.read", Value::Object(params), None)?;
        let read = result.get("read").cloned().unwrap_or(Value::Null);
        Ok(read
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string())
    }

    pub fn pane_close(&self, pane_id: &str) -> Result<Value, TransportError> {
        self.call("pane.close", json!({"pane_id": pane_id}), None)
    }

    pub fn report_metadata(
        &self,
        pane_id: &str,
        tokens: &HashMap<String, Option<String>>,
    ) -> Result<Value, TransportError> {
        let socket = self.socket()?;
        let mut wire = Map::new();
        wire.insert("pane_id".into(), Value::from(pane_id));
        let mut token_map = Map::new();
        for (k, v) in tokens {
            token_map.insert(
                k.clone(),
                v.clone().map(Value::from).unwrap_or(Value::Null),
            );
        }
        wire.insert("tokens".into(), Value::Object(token_map));
        wire.insert("source".into(), Value::from(PLUGIN_ID));
        // `seq` orders reports from the same source; keep it monotonic
        // even when two invocations land in the same millisecond.
        wire.insert("seq".into(), Value::from(next_metadata_seq()));
        let timeout = self.options.timeout_ms.unwrap_or(10_000);
        request(&socket, "pane.report_metadata", Value::Object(wire), timeout)
            .map_err(map_client_error)
    }
}

fn next_metadata_seq() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = chrono::Utc::now().timestamp_millis();
    let mut last = LAST.load(Ordering::Relaxed);
    loop {
        let next = now.max(last + 1);
        match LAST.compare_exchange_weak(last, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return next,
            Err(actual) => last = actual,
        }
    }
}

// --- Error classification --------------------------------------------------

const TIMEOUT_HINTS: &[&str] = &["timeout", "timed out"];
const PANE_GONE_HINTS: &[&str] = &[
    "not_found", "no_such", "gone", "exited", "missing", "closed",
];

pub fn is_wait_timeout_error(err: &TransportError) -> bool {
    if err.timed_out {
        return true;
    }
    let lower = err.message.to_lowercase();
    TIMEOUT_HINTS.iter().any(|h| lower.contains(h))
}

pub fn is_pane_gone_error(err: &TransportError) -> bool {
    if err.gone {
        return true;
    }
    let lower = err.message.to_lowercase();
    PANE_GONE_HINTS.iter().any(|h| lower.contains(h))
}

fn structured_error(message: &str, kind: &str) -> TransportError {
    TransportError {
        message: message.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: Some(kind.to_string()),
    }
}

// --- Command line / marker -------------------------------------------------

pub const MARKER_PREFIX: &str = "__HERDR_DONE_";
/// Inline input cap; longer or multi-line commands go through a script file.
pub const MAX_INLINE_COMMAND_CHARS: usize = 4_000;
pub const DEFAULT_RUN_TIMEOUT_MS: u64 = 600_000;
pub const DEFAULT_LOG_MAX_BYTES: usize = 65_536;
pub const DEFAULT_STOP_GRACE_MS: u64 = 2_000;
/// Bounded window to confirm a stop request actually ended the process.
pub const DEFAULT_STOP_CONFIRM_MS: u64 = 5_000;
/// Hard cap on stop-confirmation polls regardless of configured timings.
const MAX_STOP_CONFIRM_ATTEMPTS: u64 = 20;
///
/// Scrollback window for the lazy completion re-scan (#68). The marker
/// is echoed immediately after the command exits, so it sits at the
/// tail of scrollback.
const RESCAN_SCROLLBACK_LINES: u64 = 2_000;

pub fn run_marker_token(run_id: &str) -> String {
    format!("{MARKER_PREFIX}{run_id}__")
}

/// Regex matching ONLY the marker's echoed output (`=digits`).
pub fn run_marker_regex(run_id: &str) -> String {
    format!("{MARKER_PREFIX}{run_id}__=(-?\\d+)")
}

/// Extract the LAST marker exit code from pane text; None when absent.
pub fn parse_marker_exit_code(text: &str, run_id: &str) -> Option<i64> {
    // Manual scan avoids the regex crate's leftmost-longest semantics —
    // find every `PREFIX<run_id>__=` occurrence followed by optional `-`
    // and digits; keep the last.
    let needle = format!("{MARKER_PREFIX}{run_id}__=");
    let bytes = text.as_bytes();
    let mut last: Option<i64> = None;
    let mut pos = 0;
    while let Some(found) = find_subslice(&bytes[pos..], needle.as_bytes()) {
        let start = pos + found + needle.len();
        let mut end = start;
        if end < bytes.len() && bytes[end] == b'-' {
            end += 1;
        }
        let digits_start = end;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        if end > digits_start {
            if let Ok(slice) = std::str::from_utf8(&bytes[start..end]) {
                if let Ok(code) = slice.parse::<i64>() {
                    last = Some(code);
                }
            }
        }
        pos = start.max(pos + 1);
        if pos >= bytes.len() {
            break;
        }
    }
    last
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

// --- Shell family detection (#67) ------------------------------------------

/// `--shell` values accepted by `scripts run`.
pub const SHELL_OVERRIDE_VALUES: &[&str] = &["auto", "sh", "cmd", "powershell"];

const SH_SHELL_NAMES: &[&str] = &[
    "sh", "bash", "zsh", "dash", "ash", "ksh", "mksh", "ksh93", "yash",
];
const CMD_SHELL_NAMES: &[&str] = &["cmd"];
const POWERSHELL_NAMES: &[&str] = &["powershell", "pwsh"];
const UNSUPPORTED_SHELL_NAMES: &[&str] = &[
    "fish", "nu", "xonsh", "elvish", "tcsh", "csh",
];

/// Bounded retries while a fresh pane's shell reaches the foreground.
const SHELL_DETECT_ATTEMPTS: u64 = 3;
const SHELL_DETECT_DELAY_MS: u64 = 150;

fn base_name(value: &str) -> String {
    let tail = value.rsplit(['/', '\\']).next().unwrap_or(value);
    let lower = tail.to_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// Candidate executable names for one foreground process entry.
fn process_name_candidates(proc: &PaneProcessProc) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(name) = &proc.name {
        if !name.is_empty() {
            out.push(base_name(name));
        }
    }
    if let Some(argv0) = &proc.argv0 {
        if !argv0.is_empty() {
            out.push(base_name(argv0));
        }
    }
    if let Some(cmdline) = &proc.cmdline {
        if !cmdline.is_empty() {
            let first = cmdline.trim().split_whitespace().next().unwrap_or("");
            out.push(base_name(first));
        }
    }
    out.into_iter().filter(|n| !n.is_empty()).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameVerdict {
    Sh,
    Cmd,
    Powershell,
    UnsupportedShell,
    Unknown,
}

fn classify_shell_name(name: &str) -> NameVerdict {
    if SH_SHELL_NAMES.contains(&name) {
        NameVerdict::Sh
    } else if CMD_SHELL_NAMES.contains(&name) {
        NameVerdict::Cmd
    } else if POWERSHELL_NAMES.contains(&name) {
        NameVerdict::Powershell
    } else if UNSUPPORTED_SHELL_NAMES.contains(&name) {
        NameVerdict::UnsupportedShell
    } else {
        NameVerdict::Unknown
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFamily {
    Sh,
    Cmd,
    Powershell,
}

impl ShellFamily {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShellFamily::Sh => "sh",
            ShellFamily::Cmd => "cmd",
            ShellFamily::Powershell => "powershell",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellSource {
    Flag,
    ProcessInfo,
    HostDefault,
}

impl ShellSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            ShellSource::Flag => "flag",
            ShellSource::ProcessInfo => "process_info",
            ShellSource::HostDefault => "host_default",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ShellDetection {
    pub family: ShellFamily,
    pub source: ShellSource,
}

///
/// Determine the pane's shell family. Returns a structured TransportError
/// (`shell_unknown` / `not_a_shell`) when the foreground process is
/// positively identified as an unsupported shell or a non-shell; falls
/// back to the host-OS default only when detection is inconclusive.
pub fn detect_shell_family(
    transport: &HerdrTransport,
    pane_id: &str,
    shell_override: Option<&str>,
    platform: &str,
) -> Result<ShellDetection, TransportError> {
    if let Some(ov) = shell_override {
        if ov != "auto" {
            let family = match ov {
                "sh" => ShellFamily::Sh,
                "cmd" => ShellFamily::Cmd,
                "powershell" => ShellFamily::Powershell,
                _ => ShellFamily::Sh, // unreachable: validated upstream
            };
            return Ok(ShellDetection {
                family,
                source: ShellSource::Flag,
            });
        }
    }
    for attempt in 0..SHELL_DETECT_ATTEMPTS {
        let info = match transport.pane_process_info(pane_id) {
            Ok(i) => i,
            Err(_) => break, // inconclusive → host default
        };
        if info.foreground_processes.is_empty() {
            if attempt + 1 < SHELL_DETECT_ATTEMPTS {
                std::thread::sleep(Duration::from_millis(SHELL_DETECT_DELAY_MS));
            }
            continue;
        }
        // Prefer `shell_pid`, then scan the rest of the foreground group.
        let mut ordered: Vec<&PaneProcessProc> = info.foreground_processes.iter().collect();
        ordered.sort_by_key(|p| {
            if info.shell_pid.is_some() && p.pid == info.shell_pid {
                0
            } else {
                1
            }
        });
        let mut unsupported: Option<String> = None;
        for proc in &ordered {
            for candidate in process_name_candidates(proc) {
                match classify_shell_name(&candidate) {
                    NameVerdict::Sh => {
                        return Ok(ShellDetection {
                            family: ShellFamily::Sh,
                            source: ShellSource::ProcessInfo,
                        })
                    }
                    NameVerdict::Cmd => {
                        return Ok(ShellDetection {
                            family: ShellFamily::Cmd,
                            source: ShellSource::ProcessInfo,
                        })
                    }
                    NameVerdict::Powershell => {
                        return Ok(ShellDetection {
                            family: ShellFamily::Powershell,
                            source: ShellSource::ProcessInfo,
                        })
                    }
                    NameVerdict::UnsupportedShell => {
                        if unsupported.is_none() {
                            unsupported = Some(candidate);
                        }
                    }
                    NameVerdict::Unknown => {}
                }
            }
        }
        if let Some(name) = unsupported {
            return Err(structured_error(
                &format!(
                    "pane shell is not supported by scripts run: {name} (supported: sh-family, cmd, powershell; override with --shell)"
                ),
                "shell_unknown",
            ));
        }
        let names: Vec<String> = info
            .foreground_processes
            .iter()
            .flat_map(process_name_candidates)
            .take(3)
            .collect();
        return Err(structured_error(
            &format!(
                "pane foreground is not a supported shell (processes: {}); refusing to guess a wrapper — pass --shell to override",
                if names.is_empty() {
                    "unknown".to_string()
                } else {
                    names.join(", ")
                }
            ),
            "not_a_shell",
        ));
    }
    Ok(ShellDetection {
        family: if platform == "win32" {
            ShellFamily::Cmd
        } else {
            ShellFamily::Sh
        },
        source: ShellSource::HostDefault,
    })
}

// --- Command line / marker -------------------------------------------------

pub struct CommandLine {
    /// Lines sent via `pane.send_input` (Enter appended per line).
    pub lines: Vec<String>,
    /// Absolute script-file path when the command could not be inlined.
    pub script_path: Option<String>,
}

/// Marker echo line per shell family.
pub fn marker_line(family: ShellFamily, run_id: &str) -> String {
    let token = run_marker_token(run_id);
    match family {
        ShellFamily::Cmd => format!("echo {token}=%ERRORLEVEL%"),
        ShellFamily::Powershell => format!(
            "echo \"{token}=$( if ($null -ne $LASTEXITCODE) {{ $LASTEXITCODE }} elseif ($?) {{ 0 }} else {{ 1 }} )\""
        ),
        ShellFamily::Sh => format!("echo {token}=$?"),
    }
}

fn script_file_for(family: ShellFamily, run_id: &str, dir: &Path) -> PathBuf {
    let ext = match family {
        ShellFamily::Cmd => "cmd",
        ShellFamily::Powershell => "ps1",
        ShellFamily::Sh => "sh",
    };
    dir.join(format!("{run_id}.{ext}"))
}

fn script_content(family: ShellFamily, command: &str) -> String {
    match family {
        ShellFamily::Cmd => {
            // .cmd batch files are line-oriented; CRLF is the safe encoding.
            format!("{}\r\n", command.replace("\r\n", "\n").replace('\r', "\n").replace('\n', "\r\n"))
        }
        ShellFamily::Powershell => format!("{command}\n"),
        ShellFamily::Sh => format!("#!/bin/sh\n{command}\n"),
    }
}

/// Short invocation line that runs the script file under its family.
fn script_invoke_line(family: ShellFamily, script_path: &Path) -> String {
    let p = script_path.to_string_lossy();
    match family {
        ShellFamily::Cmd => format!("call \"{p}\""),
        ShellFamily::Powershell => format!("& {}", ps_quote(&p)),
        ShellFamily::Sh => format!("sh {}", sh_quote(&p)),
    }
}

///
/// Build the injected input lines for one shell family. The user command
/// (or a script-file invocation for newline/>`MAX_INLINE_COMMAND_CHARS`
/// commands) is line 1; the family-specific marker echo is line 2.
pub fn build_command_line(
    run_id: &str,
    command: &str,
    dir: &Path,
    family: ShellFamily,
) -> Result<CommandLine, TransportError> {
    let marker = marker_line(family, run_id);
    if !command.contains('\n') && command.chars().count() + marker.chars().count() + 1 <= MAX_INLINE_COMMAND_CHARS {
        return Ok(CommandLine {
            lines: vec![command.to_string(), marker],
            script_path: None,
        });
    }
    std::fs::create_dir_all(dir).map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let script_path = script_file_for(family, run_id, dir);
    std::fs::write(&script_path, script_content(family, command)).map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    #[cfg(unix)]
    if family == ShellFamily::Sh {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755));
    }
    Ok(CommandLine {
        lines: vec![script_invoke_line(family, &script_path), marker],
        script_path: Some(script_path.to_string_lossy().into_owned()),
    })
}

// --- Run record helpers ----------------------------------------------------

pub fn new_run_id() -> String {
    let ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    // Date.now().toString(36)
    let mut n = ms;
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit((n % 36) as u32, 36).unwrap());
        n /= 36;
        if n == 0 {
            break;
        }
    }
    let ts36: String = digits.iter().rev().collect();
    let bytes: [u8; 3] = rand::thread_rng().gen();
    format!("run-{ts36}-{}", hex3(bytes))
}

fn hex3(bytes: [u8; 3]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Metadata token name `script_<slug>`, capped at herdr's 32-char limit.
pub fn script_token_name(script_name: &str) -> String {
    let lower = script_name.to_lowercase();
    let mut slug = String::new();
    let mut last_dash = true;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            slug.push(ch);
            last_dash = ch == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    let base = if slug.is_empty() {
        "script_unnamed".to_string()
    } else {
        format!("script_{slug}")
    };
    let truncated: String = base.chars().take(32).collect();
    truncated.trim_end_matches('-').to_string()
}

fn state_dir() -> PathBuf {
    plugin_dirs(PLUGIN_ID, None, None).state_dir
}

/// Store paths in run records relative to the plugin state dir.
fn relative_to_state_dir(file: &Path) -> String {
    let rel = pathdiff(file, &state_dir());
    rel.replace('\\', "/")
}

fn pathdiff(path: &Path, base: &Path) -> String {
    // Minimal relative-path computation (both absolute in practice).
    let p: Vec<_> = path.components().collect();
    let b: Vec<_> = base.components().collect();
    let mut i = 0;
    while i < p.len() && i < b.len() && p[i] == b[i] {
        i += 1;
    }
    let mut out = PathBuf::new();
    for _ in i..b.len() {
        out.push("..");
    }
    for comp in &p[i..] {
        out.push(comp.as_os_str());
    }
    out.to_string_lossy().into_owned()
}

// --- Runner deps ------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct RunnerDeps {
    /// Socket/session targeting for the transport.
    pub options: CallOptions,
    /// Wait ceiling for the completion marker (server-side + client).
    pub wait_timeout_ms: Option<u64>,
    /// Byte cap for persisted run logs (tail kept).
    pub log_max_bytes: Option<usize>,
    /// Grace period between ctrl+c and pane.close on stop.
    pub stop_grace_ms: Option<u64>,
    /// Bounded window confirming the process actually exited after stop.
    pub stop_confirm_ms: Option<u64>,
    ///
    /// Session discriminator (`sessionKeyFor`) of the socket this
    /// transport talks to; recorded on new runs and checked before every
    /// pane action.
    pub session_key: Option<String>,
    /// Hostname recorded on new runs; defaults to `hostname()`.
    pub host: Option<String>,
    /// Host platform (`os.platform()`) for the shell-family fallback.
    pub platform: Option<String>,
}

impl RunnerDeps {
    /// Merge a socket-path override (used by the trigger drain, which
    /// targets the mark's emitting socket, not the caller's).
    pub fn with_socket(&self, socket_path: &str) -> RunnerDeps {
        let mut options = self.options.clone();
        options.socket_path = Some(socket_path.to_string());
        RunnerDeps {
            options,
            wait_timeout_ms: self.wait_timeout_ms,
            log_max_bytes: self.log_max_bytes,
            stop_grace_ms: self.stop_grace_ms,
            stop_confirm_ms: self.stop_confirm_ms,
            session_key: self.session_key.clone(),
            host: self.host.clone(),
            platform: self.platform.clone(),
        }
    }

    fn call_options(&self) -> CallOptions {
        self.options.clone()
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedDeps {
    pub wait_timeout_ms: u64,
    pub log_max_bytes: usize,
    pub stop_grace_ms: u64,
    pub stop_confirm_ms: u64,
    pub session_key: String,
    pub host: String,
    pub platform: String,
}

pub fn resolve_deps(deps: &RunnerDeps) -> Result<ResolvedDeps, TransportError> {
    let session_key = match &deps.session_key {
        Some(k) => k.clone(),
        // TS `sessionKeyFor({})` — ambient resolution, mutation:false,
        // independent of the transport's own target options.
        None => hoxay_herdr_client::target::session_key_for(&ResolveTargetOptions {
            session: None,
            socket_path: None,
            mutation: false,
        })
        .map_err(|e| TransportError {
            message: e.message,
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })?,
    };
    Ok(ResolvedDeps {
        wait_timeout_ms: deps.wait_timeout_ms.unwrap_or(DEFAULT_RUN_TIMEOUT_MS),
        log_max_bytes: deps.log_max_bytes.unwrap_or(DEFAULT_LOG_MAX_BYTES),
        stop_grace_ms: deps.stop_grace_ms.unwrap_or(DEFAULT_STOP_GRACE_MS),
        stop_confirm_ms: deps.stop_confirm_ms.unwrap_or(DEFAULT_STOP_CONFIRM_MS),
        session_key,
        host: deps
            .host
            .clone()
            .unwrap_or_else(hoxay_herdr_client::target::hostname),
        platform: deps.platform.clone().unwrap_or_else(|| {
            if cfg!(windows) {
                "win32".to_string()
            } else if cfg!(target_os = "macos") {
                "darwin".to_string()
            } else {
                "linux".to_string()
            }
        }),
    })
}

fn iso_now() -> String {
    now_iso()
}

fn capture_log(
    d: &ResolvedDeps,
    run: &mut ScriptRun,
    text: &str,
) -> Result<(), TransportError> {
    if text.is_empty() {
        return Ok(());
    }
    let file = write_run_log(&run.run_id, text, d.log_max_bytes).map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    run.log_path = Some(relative_to_state_dir(&file));
    Ok(())
}

fn mark_run(run_id: &str, patch: RunPatch) -> Result<(), TransportError> {
    update_runs(|state| {
        if let Some(existing) = state.runs.get_mut(run_id) {
            patch.apply(existing);
        }
    })
    .map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })
}

/// Field-level patch applied inside `update_runs` (mirrors TS
/// `{...existing, ...patch}` — absent fields stay untouched).
#[derive(Default)]
pub struct RunPatch {
    pub result: Option<String>,
    pub finished_at: Option<Option<String>>,
    pub exit_code: Option<Option<i64>>,
    pub error: Option<Option<String>>,
    pub log_path: Option<Option<String>>,
    pub stop_requested_at: Option<Option<String>>,
}

impl RunPatch {
    fn apply(self, run: &mut ScriptRun) {
        if let Some(r) = self.result {
            run.result = r;
        }
        if let Some(v) = self.finished_at {
            run.finished_at = v;
        }
        if let Some(v) = self.exit_code {
            run.exit_code = v;
        }
        if let Some(v) = self.error {
            run.error = v;
        }
        if let Some(v) = self.log_path {
            run.log_path = v;
        }
        if let Some(v) = self.stop_requested_at {
            run.stop_requested_at = v;
        }
    }
}

// --- Pane ownership re-validation (#66) ------------------------------------

#[derive(Debug)]
pub enum PaneOwnership {
    Owned(PaneRecord),
    Gone,
    Foreign { detail: String },
    PaneMismatch { detail: String },
    Unreachable { error: TransportError },
}

fn pane_context_mismatch(run: &ScriptRun, pane: &PaneRecord) -> Option<String> {
    if !pane.pane_id.is_empty() && pane.pane_id != run.pane_id {
        return Some(format!(
            "pane_id mismatch: recorded {}, got {}",
            run.pane_id, pane.pane_id
        ));
    }
    if !run.workspace_id.is_empty()
        && pane.workspace_id.is_some()
        && pane.workspace_id.as_deref() != Some(run.workspace_id.as_str())
    {
        return Some(format!(
            "workspace mismatch: recorded {}, got {}",
            run.workspace_id,
            pane.workspace_id.as_deref().unwrap_or("")
        ));
    }
    if !run.workspace_id.is_empty() && pane.workspace_id.is_none() {
        return Some(format!(
            "workspace unverifiable: recorded {}, pane.get returned none",
            run.workspace_id
        ));
    }
    if let Some(tab_id) = &run.tab_id {
        if pane.tab_id.is_some() && pane.tab_id.as_deref() != Some(tab_id.as_str()) {
            return Some(format!(
                "tab mismatch: recorded {tab_id}, got {}",
                pane.tab_id.as_deref().unwrap_or("")
            ));
        }
        if pane.tab_id.is_none() {
            return Some(format!(
                "tab unverifiable: recorded {tab_id}, pane.get returned none"
            ));
        }
    }
    None
}

///
/// Verify that `run`'s recorded pane is still the pane this transport's
/// session owns. `foreign` short-circuits BEFORE any socket call.
pub fn check_pane_ownership(
    run: &ScriptRun,
    d: &ResolvedDeps,
    transport: &HerdrTransport,
) -> PaneOwnership {
    if let Some(host) = &run.host {
        if host != &d.host {
            return PaneOwnership::Foreign {
                detail: format!("host mismatch: recorded {host}, current {}", d.host),
            };
        }
    }
    if let Some(session_key) = &run.session_key {
        if session_key != &d.session_key {
            return PaneOwnership::Foreign {
                detail: "session mismatch: run belongs to a different herdr session/socket"
                    .to_string(),
            };
        }
    }
    let pane = match transport.pane_get(&run.pane_id) {
        Ok(p) => p,
        Err(err) => {
            if is_pane_gone_error(&err) {
                return PaneOwnership::Gone;
            }
            return PaneOwnership::Unreachable { error: err };
        }
    };
    if let Some(detail) = pane_context_mismatch(run, &pane) {
        return PaneOwnership::PaneMismatch { detail };
    }
    PaneOwnership::Owned(pane)
}

// --- Lazy completion recovery via scrollback re-scan (#68) ------------------

#[derive(Debug)]
pub enum ScrollbackScan {
    Marker { exit_code: i64, text: String },
    NoMarker { text: String },
    Gone,
    Unreachable,
}

///
/// Read the tail of an OWNED pane's scrollback and look for this run's
/// completion marker. Callers must run `check_pane_ownership` FIRST.
pub fn rescan_scrollback(run: &ScriptRun, transport: &HerdrTransport) -> ScrollbackScan {
    let text = match transport.pane_read(&run.pane_id, "recent_unwrapped", Some(RESCAN_SCROLLBACK_LINES)) {
        Ok(t) => t,
        Err(err) => {
            if is_pane_gone_error(&err) {
                return ScrollbackScan::Gone;
            }
            return ScrollbackScan::Unreachable;
        }
    };
    match parse_marker_exit_code(&text, &run.run_id) {
        Some(code) => ScrollbackScan::Marker {
            exit_code: code,
            text,
        },
        None => ScrollbackScan::NoMarker { text },
    }
}

///
/// Finalize an active run from a recovered marker exit code. The write
/// is guarded to still-ACTIVE records so a concurrent `scripts stop`
/// is never clobbered.
pub fn finalize_completed_run(
    run: &ScriptRun,
    exit_code: i64,
    text: &str,
    d: &ResolvedDeps,
    deps: &RunnerDeps,
) -> Result<ScriptRun, TransportError> {
    let result = if exit_code == 0 {
        RUN_RESULT_SUCCESS
    } else {
        RUN_RESULT_FAILED
    };
    let mut run_mut = run.clone();
    capture_log(d, &mut run_mut, text)?;
    update_runs(|state| {
        if let Some(existing) = state.runs.get_mut(&run.run_id) {
            if is_active_run_result(&existing.result) {
                existing.result = result.to_string();
                existing.finished_at = Some(iso_now());
                existing.exit_code = Some(exit_code);
                existing.error = None;
                existing.log_path = run_mut.log_path.clone().or(existing.log_path.clone());
            }
        }
    })
    .map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let stored = load_runs()
        .map_err(|e| TransportError {
            message: e.to_string(),
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })?
        .runs
        .get(&run.run_id)
        .cloned()
        .unwrap_or_else(|| {
            let mut r = run.clone();
            r.result = result.to_string();
            r.finished_at = Some(iso_now());
            r.exit_code = Some(exit_code);
            r
        });
    report_run_state_sync(deps, &stored, &stored.result);
    Ok(stored)
}

/// Persist the "pane vanished" outcome for an active run during lazy
/// reconciliation.
pub fn mark_pane_gone(
    run: &ScriptRun,
    _d: &ResolvedDeps,
    error_fallback: &str,
) -> Result<ScriptRun, TransportError> {
    let result = if run.result == RUN_RESULT_RUNNING {
        RUN_RESULT_UNKNOWN
    } else {
        RUN_RESULT_STOPPED
    };
    mark_run(
        &run.run_id,
        RunPatch {
            result: Some(result.to_string()),
            finished_at: Some(Some(iso_now())),
            error: Some(if result == RUN_RESULT_UNKNOWN {
                run.error.clone().or_else(|| Some(error_fallback.to_string()))
            } else {
                None
            }),
            ..Default::default()
        },
    )?;
    Ok(load_runs()
        .map_err(|e| TransportError {
            message: e.to_string(),
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })?
        .runs
        .get(&run.run_id)
        .cloned()
        .unwrap_or_else(|| {
            let mut r = run.clone();
            r.result = result.to_string();
            r
        }))
}

fn report_run_state_sync(deps: &RunnerDeps, run: &ScriptRun, state: &str) {
    let transport = herdr_transport(deps.call_options());
    let mut tokens = HashMap::new();
    tokens.insert(script_token_name(&run.script.name), Some(state.to_string()));
    let _ = transport.report_metadata(&run.pane_id, &tokens);
}

// --- start -----------------------------------------------------------------

pub struct StartRunInput<'a> {
    pub project: &'a Project,
    pub script: RunScriptRef,
    /// Canonical member repo root the script executes against.
    pub repo_root: String,
    pub remote: Option<String>,
    /// Run origin (#180); defaults to `{kind:"manual"}`.
    pub trigger: Option<RunTrigger>,
    /// `--shell` override: `auto`/`sh`/`cmd`/`powershell`.
    pub shell: Option<String>,
}

///
/// Create the execution surface, persist the run record, inject the
/// command, and wait for the completion marker up to `wait_timeout_ms`.
pub fn start_run(input: StartRunInput, deps: &RunnerDeps) -> Result<ScriptRun, TransportError> {
    let d = resolve_deps(deps)?;
    let run_id = new_run_id();
    let regex = run_marker_regex(&run_id);
    let transport = herdr_transport(deps.call_options());

    let created = transport.workspace_create(
        Some(&input.repo_root),
        Some(&format!(
            "script: {} ({})",
            input.script.name, input.project.id
        )),
        Some(false),
    )?;
    let root_pane = created.get("root_pane").cloned().unwrap_or(Value::Null);
    let pane_id = root_pane
        .get("pane_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let workspace = created.get("workspace").cloned().unwrap_or(Value::Null);
    let workspace_id = workspace
        .get("workspace_id")
        .and_then(Value::as_str)
        .or_else(|| root_pane.get("workspace_id").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let tab = created.get("tab").cloned().unwrap_or(Value::Null);
    let tab_id = tab
        .get("tab_id")
        .and_then(Value::as_str)
        .or_else(|| root_pane.get("tab_id").and_then(Value::as_str))
        .map(str::to_string);

    // Shell family must be known before composing the marker line (#67).
    // A structured detection failure closes the fresh pane and aborts.
    let detection = match detect_shell_family(
        &transport,
        &pane_id,
        input.shell.as_deref(),
        &d.platform,
    ) {
        Ok(det) => det,
        Err(err) => {
            let _ = transport.pane_close(&pane_id);
            return Err(err);
        }
    };

    let cmd_line = build_command_line(&run_id, &input.script.command, &runs_dir(), detection.family)?;

    let mut run = ScriptRun {
        run_id: run_id.clone(),
        project_id: input.project.id.clone(),
        script: input.script.clone(),
        repo: crate::runs::RunRepoRef {
            root: input.repo_root.clone(),
            remote: input.remote.clone(),
            extra: Default::default(),
        },
        pane_id: pane_id.clone(),
        workspace_id,
        tab_id,
        cwd: input.repo_root.clone(),
        command_line: cmd_line.lines.join("\n"),
        script_path: cmd_line
            .script_path
            .as_deref()
            .map(|p| relative_to_state_dir(Path::new(p))),
        shell_family: Some(detection.family.as_str().to_string()),
        shell_source: Some(detection.source.as_str().to_string()),
        started_at: iso_now(),
        finished_at: None,
        exit_code: None,
        result: RUN_RESULT_RUNNING.to_string(),
        host: Some(d.host.clone()),
        session_key: Some(d.session_key.clone()),
        stop_requested_at: None,
        log_path: None,
        error: None,
        trigger: Some(input.trigger.clone().unwrap_or_else(|| RunTrigger {
            kind: "manual".to_string(),
            ..Default::default()
        })),
        extra: Default::default(),
    };

    // Persist BEFORE injecting.
    let run_for_store = run.clone();
    update_runs(|state| {
        state.runs.insert(run_id.clone(), run_for_store);
    })
    .map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;

    let stored_run = || -> Result<ScriptRun, TransportError> {
        Ok(load_runs()
            .map_err(|e| TransportError {
                message: e.to_string(),
                timed_out: false,
                gone: false,
                is_rpc: false,
                kind: None,
            })?
            .runs
            .get(&run_id)
            .cloned()
            .unwrap_or_else(|| run.clone()))
    };

    // Two input lines per run: the command (or script invocation), then
    // the marker echo.
    for text in &cmd_line.lines {
        if let Err(err) = transport.pane_send_input(&pane_id, Some(text), Some(&["Enter".to_string()])) {
            let gone = is_pane_gone_error(&err);
            return finish_run(
                &mut run,
                &d,
                deps,
                RunPatch {
                    result: Some(if gone { RUN_RESULT_UNKNOWN } else { RUN_RESULT_RUNNING }.to_string()),
                    finished_at: Some(if gone { Some(iso_now()) } else { None }),
                    error: Some(Some(format!(
                        "inject failed: {}",
                        err.message
                    ))),
                    ..Default::default()
                },
                None,
            );
        }
    }

    report_run_state_sync(deps, &run, RUN_RESULT_RUNNING);

    let matched = match transport.pane_wait_for_output(
        &pane_id,
        "recent_unwrapped",
        "regex",
        &regex,
        Some(d.wait_timeout_ms),
        None,
        None,
    ) {
        Ok(m) => m,
        Err(err) => {
            if is_wait_timeout_error(&err) {
                // Bounded wait elapsed: leave the run `running`.
                return stored_run();
            }
            if is_pane_gone_error(&err) {
                let stored = stored_run()?;
                if stored.result != RUN_RESULT_RUNNING {
                    return Ok(stored);
                }
                return finish_run(
                    &mut run,
                    &d,
                    deps,
                    RunPatch {
                        result: Some(RUN_RESULT_UNKNOWN.to_string()),
                        finished_at: Some(Some(iso_now())),
                        error: Some(Some(err.message.clone())),
                        ..Default::default()
                    },
                    None,
                );
            }
            mark_run(
                &run_id,
                RunPatch {
                    error: Some(Some(err.message.clone())),
                    ..Default::default()
                },
            )?;
            return stored_run();
        }
    };

    let text = matched
        .get("read")
        .and_then(|r| r.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let exit_code = parse_marker_exit_code(&text, &run_id);
    let result = match exit_code {
        None => RUN_RESULT_UNKNOWN,
        Some(0) => RUN_RESULT_SUCCESS,
        Some(_) => RUN_RESULT_FAILED,
    };
    finish_run(
        &mut run,
        &d,
        deps,
        RunPatch {
            result: Some(result.to_string()),
            finished_at: Some(Some(iso_now())),
            exit_code: Some(exit_code),
            error: Some(if exit_code.is_none() {
                Some("marker matched but exit code unparsable".to_string())
            } else {
                None
            }),
            ..Default::default()
        },
        Some(&text),
    )
}

/// Merge `patch` onto the latest stored record (concurrent `scripts
/// stop` is never clobbered) and report the pane metadata state.
fn finish_run(
    run: &mut ScriptRun,
    d: &ResolvedDeps,
    deps: &RunnerDeps,
    patch: RunPatch,
    log_text: Option<&str>,
) -> Result<ScriptRun, TransportError> {
    if let Some(text) = log_text {
        capture_log(d, run, text)?;
    }
    let run_id = run.run_id.clone();
    let log_path = run.log_path.clone();
    update_runs(|state| {
        if let Some(existing) = state.runs.get_mut(&run_id) {
            patch.apply(existing);
            // TS: `log_path: run.log_path ?? existing.log_path` — the
            // freshly captured path wins when set.
            existing.log_path = log_path.clone().or(existing.log_path.clone());
        }
    })
    .map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let fresh = load_runs()
        .map_err(|e| TransportError {
            message: e.to_string(),
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })?
        .runs
        .get(&run_id)
        .cloned()
        .unwrap_or_else(|| run.clone());
    report_run_state_sync(deps, &fresh, &fresh.result);
    Ok(fresh)
}

// --- stop ------------------------------------------------------------------

#[derive(Debug)]
pub struct StopOutcome {
    pub run: ScriptRun,
    /// "stopped" | "already_finished" | "pane_gone" | "stale_pane" | "stop_unconfirmed"
    pub action: &'static str,
}

/// Results `scripts stop` will still act on.
fn is_stoppable(result: &str) -> bool {
    is_active_run_result(result)
}

///
/// Confirm a stop request actually ended the process, bounded by
/// `stop_confirm_ms`. Evidence accepted: the pane is gone OR
/// `pane.process_info` reports an empty foreground process list.
fn confirm_stop(
    d: &ResolvedDeps,
    run: &ScriptRun,
    transport: &HerdrTransport,
) -> Result<bool, TransportError> {
    let interval = d.stop_grace_ms.max(1);
    let attempts = MAX_STOP_CONFIRM_ATTEMPTS.min(
        (d.stop_confirm_ms + interval - 1) / interval.max(1),
    )
    .max(1);
    for i in 0..attempts {
        match transport.pane_get(&run.pane_id) {
            Err(err) if is_pane_gone_error(&err) => return Ok(true),
            _ => {}
        }
        match transport.pane_process_info(&run.pane_id) {
            Ok(info) if info.foreground_processes.is_empty() => return Ok(true),
            Err(err) if is_pane_gone_error(&err) => return Ok(true),
            _ => {}
        }
        if i + 1 < attempts {
            std::thread::sleep(Duration::from_millis(interval));
        }
    }
    Ok(false)
}

///
/// Stop every active run matched by `target`. `target` is a run_id
/// (exact or unique prefix) or a project id (all its stoppable runs).
pub fn stop_runs(target: &str, deps: &RunnerDeps) -> Result<Vec<StopOutcome>, TransportError> {
    let d = resolve_deps(deps)?;
    let state = load_runs().map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let all: Vec<ScriptRun> = state.runs.values().cloned().collect();

    let exact = all.iter().find(|r| r.run_id == target).cloned();
    let matched: Vec<ScriptRun> = if let Some(exact) = exact {
        vec![exact]
    } else {
        let by_prefix: Vec<ScriptRun> = all
            .iter()
            .filter(|r| r.run_id.starts_with(target))
            .cloned()
            .collect();
        if by_prefix.len() > 1 {
            return Err(structured_error(
                &format!("ambiguous run id prefix: {target}"),
                "ambiguous_run",
            ));
        }
        if by_prefix.len() == 1 {
            by_prefix
        } else {
            all.iter()
                .filter(|r| r.project_id == target)
                .cloned()
                .collect()
        }
    };
    if matched.is_empty() {
        return Err(structured_error(
            &format!("no runs found for: {target}"),
            "run_not_found",
        ));
    }

    let transport = herdr_transport(deps.call_options());
    let mut outcomes: Vec<StopOutcome> = Vec::new();
    for record in matched {
        if !is_stoppable(&record.result) {
            outcomes.push(StopOutcome {
                run: record,
                action: "already_finished",
            });
            continue;
        }

        // Ownership gate: no input/close/read may reach a pane whose
        // recorded host/session/pane context does not verify.
        match check_pane_ownership(&record, &d, &transport) {
            PaneOwnership::Foreign { detail } => {
                mark_run(
                    &record.run_id,
                    RunPatch {
                        error: Some(Some(detail)),
                        ..Default::default()
                    },
                )?;
                if let Some(fresh) = load_runs()
                    .map_err(|e| TransportError {
                        message: e.to_string(),
                        timed_out: false,
                        gone: false,
                        is_rpc: false,
                        kind: None,
                    })?
                    .runs
                    .get(&record.run_id)
                    .cloned()
                {
                    outcomes.push(StopOutcome {
                        run: fresh,
                        action: "stale_pane",
                    });
                }
                continue;
            }
            PaneOwnership::PaneMismatch { detail } => {
                mark_run(
                    &record.run_id,
                    RunPatch {
                        result: Some(RUN_RESULT_UNKNOWN.to_string()),
                        finished_at: Some(Some(iso_now())),
                        error: Some(Some(format!("stale_pane: {detail}"))),
                        ..Default::default()
                    },
                )?;
                if let Some(fresh) = load_runs()
                    .map_err(|e| TransportError {
                        message: e.to_string(),
                        timed_out: false,
                        gone: false,
                        is_rpc: false,
                        kind: None,
                    })?
                    .runs
                    .get(&record.run_id)
                    .cloned()
                {
                    outcomes.push(StopOutcome {
                        run: fresh,
                        action: "stale_pane",
                    });
                }
                continue;
            }
            PaneOwnership::Unreachable { error } => return Err(error),
            PaneOwnership::Gone => {
                let result = if record.result == RUN_RESULT_RUNNING {
                    RUN_RESULT_UNKNOWN
                } else {
                    RUN_RESULT_STOPPED
                };
                mark_run(
                    &record.run_id,
                    RunPatch {
                        result: Some(result.to_string()),
                        finished_at: Some(Some(iso_now())),
                        error: Some(if result == RUN_RESULT_UNKNOWN {
                            Some("pane gone before stop could be confirmed".to_string())
                        } else {
                            None
                        }),
                        ..Default::default()
                    },
                )?;
                if let Some(fresh) = load_runs()
                    .map_err(|e| TransportError {
                        message: e.to_string(),
                        timed_out: false,
                        gone: false,
                        is_rpc: false,
                        kind: None,
                    })?
                    .runs
                    .get(&record.run_id)
                    .cloned()
                {
                    if result == RUN_RESULT_STOPPED {
                        report_run_state_sync(deps, &fresh, RUN_RESULT_STOPPED);
                    }
                    outcomes.push(StopOutcome {
                        run: fresh,
                        action: if result == RUN_RESULT_STOPPED {
                            "stopped"
                        } else {
                            "pane_gone"
                        },
                    });
                }
                continue;
            }
            PaneOwnership::Owned(_) => {}
        }

        let run = record.clone();
        // Only `running` needs the interrupt; stopping/stop_unconfirmed
        // retries go straight to close+confirm.
        if record.result == RUN_RESULT_RUNNING {
            if let Err(err) = transport.pane_send_keys(&run.pane_id, &["ctrl+c".to_string()]) {
                if is_pane_gone_error(&err) {
                    let result = if run.result == RUN_RESULT_RUNNING {
                        RUN_RESULT_UNKNOWN
                    } else {
                        RUN_RESULT_STOPPED
                    };
                    mark_run(
                        &run.run_id,
                        RunPatch {
                            result: Some(result.to_string()),
                            finished_at: Some(Some(iso_now())),
                            error: Some(Some(err.message.clone())),
                            ..Default::default()
                        },
                    )?;
                    if let Some(fresh) = load_runs()
                        .map_err(|e| TransportError {
                            message: e.to_string(),
                            timed_out: false,
                            gone: false,
                            is_rpc: false,
                            kind: None,
                        })?
                        .runs
                        .get(&run.run_id)
                        .cloned()
                    {
                        let action = if fresh.result == RUN_RESULT_STOPPED {
                            "stopped"
                        } else {
                            "pane_gone"
                        };
                        if action == "stopped" {
                            report_run_state_sync(deps, &fresh, "stopped");
                        }
                        outcomes.push(StopOutcome { run: fresh, action });
                    }
                    continue;
                }
                return Err(err);
            }
            mark_run(
                &run.run_id,
                RunPatch {
                    result: Some(RUN_RESULT_STOPPING.to_string()),
                    stop_requested_at: Some(Some(iso_now())),
                    error: Some(None),
                    ..Default::default()
                },
            )?;
            let stopping = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned();
            if let Some(s) = &stopping {
                report_run_state_sync(deps, s, RUN_RESULT_STOPPING);
            }
        }

        std::thread::sleep(Duration::from_millis(d.stop_grace_ms));
        // Best-effort log capture before closing the pane.
        if let Ok(text) = transport.pane_read(&run.pane_id, "recent", Some(500)) {
            if !text.is_empty() {
                let mut run_mut = run.clone();
                if capture_log(&d, &mut run_mut, &text).is_ok() {
                    let _ = mark_run(
                        &run.run_id,
                        RunPatch {
                            log_path: Some(run_mut.log_path.clone()),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        let _ = transport.pane_close(&run.pane_id);

        let confirmed = confirm_stop(&d, &run, &transport)?;
        if confirmed {
            mark_run(
                &run.run_id,
                RunPatch {
                    result: Some(RUN_RESULT_STOPPED.to_string()),
                    finished_at: Some(Some(iso_now())),
                    error: Some(None),
                    ..Default::default()
                },
            )?;
            if let Some(fresh) = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned()
            {
                report_run_state_sync(deps, &fresh, RUN_RESULT_STOPPED);
                outcomes.push(StopOutcome {
                    run: fresh,
                    action: "stopped",
                });
            }
        } else {
            // Never claim stopped without evidence.
            let error = "stop_unconfirmed: no pane-exit or foreground-process evidence within the confirmation window";
            mark_run(
                &run.run_id,
                RunPatch {
                    result: Some(RUN_RESULT_STOP_UNCONFIRMED.to_string()),
                    error: Some(Some(error.to_string())),
                    ..Default::default()
                },
            )?;
            if let Some(fresh) = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned()
            {
                report_run_state_sync(deps, &fresh, RUN_RESULT_STOP_UNCONFIRMED);
                outcomes.push(StopOutcome {
                    run: fresh,
                    action: "stop_unconfirmed",
                });
            }
        }
    }
    Ok(outcomes)
}

// --- results / logs --------------------------------------------------------

///
/// Promote a `stopping`/`stop_unconfirmed` record to `stopped` when exit
/// evidence appears. Returns the result to persist, or None to leave
/// unchanged.
fn reconcile_stop_state(
    run: &ScriptRun,
    transport: &HerdrTransport,
) -> Option<&'static str> {
    match transport.pane_get(&run.pane_id) {
        Err(err) => {
            if is_pane_gone_error(&err) {
                return Some(RUN_RESULT_STOPPED);
            }
            return None; // unreachable: liveness unknown
        }
        Ok(_) => {}
    }
    match transport.pane_process_info(&run.pane_id) {
        Ok(info) => {
            if info.foreground_processes.is_empty() {
                return Some(RUN_RESULT_STOPPED);
            }
            None
        }
        Err(err) => {
            if is_pane_gone_error(&err) {
                return Some(RUN_RESULT_STOPPED);
            }
            None
        }
    }
}

///
/// List run records, optionally filtered by project. Active records are
/// reconciled lazily AFTER ownership re-validation (#66/#68).
pub fn list_runs(
    deps: &RunnerDeps,
    filter_project_id: Option<&str>,
) -> Result<Vec<ScriptRun>, TransportError> {
    let d = resolve_deps(deps)?;
    let state = load_runs().map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let mut runs: Vec<ScriptRun> = state
        .runs
        .values()
        .filter(|r| {
            filter_project_id.map(|f| r.project_id == f).unwrap_or(true)
        })
        .cloned()
        .collect();
    // Sort by started_at descending (localeCompare on ISO strings).
    runs.sort_by(|a, b| b.started_at.cmp(&a.started_at));

    let transport = herdr_transport(deps.call_options());
    let mut reconciled: Vec<ScriptRun> = Vec::new();
    for run in runs {
        if !is_active_run_result(&run.result) {
            reconciled.push(run);
            continue;
        }
        match check_pane_ownership(&run, &d, &transport) {
            PaneOwnership::Foreign { detail } => {
                if run.error.as_deref() != Some(detail.as_str()) {
                    let _ = mark_run(
                        &run.run_id,
                        RunPatch {
                            error: Some(Some(detail.clone())),
                            ..Default::default()
                        },
                    );
                }
                let fresh = load_runs()
                    .map_err(|e| TransportError {
                        message: e.to_string(),
                        timed_out: false,
                        gone: false,
                        is_rpc: false,
                        kind: None,
                    })?
                    .runs
                    .get(&run.run_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        let mut r = run.clone();
                        r.error = Some(detail.clone());
                        r
                    });
                reconciled.push(fresh);
                continue;
            }
            PaneOwnership::Unreachable { .. } => {
                reconciled.push(run);
                continue;
            }
            PaneOwnership::PaneMismatch { detail } => {
                let _ = mark_run(
                    &run.run_id,
                    RunPatch {
                        result: Some(RUN_RESULT_UNKNOWN.to_string()),
                        finished_at: Some(Some(iso_now())),
                        error: Some(Some(format!("stale_pane: {detail}"))),
                        ..Default::default()
                    },
                );
                let fresh = load_runs()
                    .map_err(|e| TransportError {
                        message: e.to_string(),
                        timed_out: false,
                        gone: false,
                        is_rpc: false,
                        kind: None,
                    })?
                    .runs
                    .get(&run.run_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        let mut r = run.clone();
                        r.result = RUN_RESULT_UNKNOWN.to_string();
                        r
                    });
                reconciled.push(fresh);
                continue;
            }
            PaneOwnership::Gone => {
                let updated = mark_pane_gone(&run, &d, "pane gone before completion marker")?;
                reconciled.push(updated);
                continue;
            }
            PaneOwnership::Owned(_) => {}
        }
        // owned: lazily re-scan the pane's scrollback for the durable
        // completion marker (#68).
        match rescan_scrollback(&run, &transport) {
            ScrollbackScan::Gone => {
                let updated = mark_pane_gone(&run, &d, "pane gone before completion marker")?;
                reconciled.push(updated);
                continue;
            }
            ScrollbackScan::Unreachable => {
                reconciled.push(run);
                continue;
            }
            ScrollbackScan::Marker { exit_code, text } => {
                let fresh = finalize_completed_run(&run, exit_code, &text, &d, deps)?;
                reconciled.push(fresh);
                continue;
            }
            ScrollbackScan::NoMarker { .. } => {}
        }
        if run.result == RUN_RESULT_RUNNING {
            reconciled.push(run);
            continue;
        }
        if let Some(promoted) = reconcile_stop_state(&run, &transport) {
            let _ = mark_run(
                &run.run_id,
                RunPatch {
                    result: Some(promoted.to_string()),
                    finished_at: Some(Some(iso_now())),
                    error: Some(None),
                    ..Default::default()
                },
            );
            let fresh = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned()
                .unwrap_or_else(|| {
                    let mut r = run.clone();
                    r.result = promoted.to_string();
                    r
                });
            reconciled.push(fresh);
        } else {
            reconciled.push(run);
        }
    }
    Ok(reconciled)
}

pub struct RunLogResult {
    pub run: ScriptRun,
    /// Log text (bounded tail) or None when nothing could be captured.
    pub log: Option<String>,
    pub log_path: Option<String>,
}

///
/// Return the stored log for a run. For ACTIVE runs the pane's
/// scrollback is re-scanned once for the durable completion marker
/// (#68); non-active runs only ever serve the stored log.
pub fn run_log(run_id: &str, deps: &RunnerDeps) -> Result<RunLogResult, TransportError> {
    let d = resolve_deps(deps)?;
    let state = load_runs().map_err(|e| TransportError {
        message: e.to_string(),
        timed_out: false,
        gone: false,
        is_rpc: false,
        kind: None,
    })?;
    let run = match state.runs.get(run_id) {
        Some(r) => r.clone(),
        None => {
            return Err(structured_error(
                &format!("run not found: {run_id}"),
                "run_not_found",
            ))
        }
    };
    let run_log_path = run.log_path.clone();

    if !is_active_run_result(&run.result) {
        let stored = read_run_log(&run.run_id).map_err(|e| TransportError {
            message: e.to_string(),
            timed_out: false,
            gone: false,
            is_rpc: false,
            kind: None,
        })?;
        return Ok(RunLogResult {
            run,
            log: stored,
            log_path: run_log_path,
        });
    }

    let transport = herdr_transport(deps.call_options());
    match check_pane_ownership(&run, &d, &transport) {
        PaneOwnership::Foreign { detail } => {
            let _ = mark_run(
                &run.run_id,
                RunPatch {
                    error: Some(Some(detail.clone())),
                    ..Default::default()
                },
            );
            let updated = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned()
                .unwrap_or_else(|| {
                    let mut r = run.clone();
                    r.error = Some(detail.clone());
                    r
                });
            return Ok(RunLogResult {
                run: updated.clone(),
                log: None,
                log_path: updated.log_path.clone(),
            });
        }
        PaneOwnership::PaneMismatch { detail } => {
            let error = format!("stale_pane: {detail}");
            let _ = mark_run(
                &run.run_id,
                RunPatch {
                    result: Some(RUN_RESULT_UNKNOWN.to_string()),
                    finished_at: Some(Some(iso_now())),
                    error: Some(Some(error.clone())),
                    ..Default::default()
                },
            );
            let updated = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned()
                .unwrap_or_else(|| {
                    let mut r = run.clone();
                    r.result = RUN_RESULT_UNKNOWN.to_string();
                    r.error = Some(error.clone());
                    r
                });
            return Ok(RunLogResult {
                run: updated.clone(),
                log: None,
                log_path: updated.log_path.clone(),
            });
        }
        PaneOwnership::Gone => {
            let updated = mark_pane_gone(&run, &d, "pane gone before log capture")?;
            return Ok(RunLogResult {
                run: updated.clone(),
                log: None,
                log_path: updated.log_path.clone(),
            });
        }
        PaneOwnership::Unreachable { .. } => {
            let stored = read_run_log(&run.run_id).map_err(|e| TransportError {
                message: e.to_string(),
                timed_out: false,
                gone: false,
                is_rpc: false,
                kind: None,
            })?;
            return Ok(RunLogResult {
                run,
                log: stored,
                log_path: run_log_path.clone(),
            });
        }
        PaneOwnership::Owned(_) => {}
    }

    // owned: one bounded scrollback re-scan serves BOTH completion
    // recovery (#68) and the on-demand log tail.
    match rescan_scrollback(&run, &transport) {
        ScrollbackScan::Marker { exit_code, text } => {
            let fresh = finalize_completed_run(&run, exit_code, &text, &d, deps)?;
            let log = read_run_log(&fresh.run_id)
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .or(Some(text));
            return Ok(RunLogResult {
                run: fresh.clone(),
                log,
                log_path: fresh.log_path.clone(),
            });
        }
        ScrollbackScan::Gone => {
            let updated = mark_pane_gone(&run, &d, "pane gone before log capture")?;
            return Ok(RunLogResult {
                run: updated.clone(),
                log: None,
                log_path: updated.log_path.clone(),
            });
        }
        ScrollbackScan::Unreachable => {
            let stored = read_run_log(&run.run_id).map_err(|e| TransportError {
                message: e.to_string(),
                timed_out: false,
                gone: false,
                is_rpc: false,
                kind: None,
            })?;
            return Ok(RunLogResult {
                run,
                log: stored,
                log_path: run_log_path.clone(),
            });
        }
        ScrollbackScan::NoMarker { text } => {
            let stored = read_run_log(&run.run_id).map_err(|e| TransportError {
                message: e.to_string(),
                timed_out: false,
                gone: false,
                is_rpc: false,
                kind: None,
            })?;
            if stored.is_some() {
                let fresh = load_runs()
                    .map_err(|e| TransportError {
                        message: e.to_string(),
                        timed_out: false,
                        gone: false,
                        is_rpc: false,
                        kind: None,
                    })?
                    .runs
                    .get(&run.run_id)
                    .cloned()
                    .unwrap_or(run.clone());
                return Ok(RunLogResult {
                    run: fresh.clone(),
                    log: stored,
                    log_path: fresh.log_path.clone(),
                });
            }
            if !text.is_empty() {
                let mut run_mut = run.clone();
                let _ = capture_log(&d, &mut run_mut, &text);
                let _ = mark_run(
                    &run.run_id,
                    RunPatch {
                        log_path: Some(run_mut.log_path.clone()),
                        ..Default::default()
                    },
                );
            }
            let fresh_log = read_run_log(&run.run_id).map_err(|e| TransportError {
                message: e.to_string(),
                timed_out: false,
                gone: false,
                is_rpc: false,
                kind: None,
            })?;
            let updated = load_runs()
                .map_err(|e| TransportError {
                    message: e.to_string(),
                    timed_out: false,
                    gone: false,
                    is_rpc: false,
                    kind: None,
                })?
                .runs
                .get(&run.run_id)
                .cloned()
                .unwrap_or(run);
            return Ok(RunLogResult {
                run: updated.clone(),
                log: fresh_log,
                log_path: updated.log_path.clone(),
            });
        }
    }
}
