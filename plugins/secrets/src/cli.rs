//! rebuildup.secrets CLI — secret reference resolution and env injection
//! (`herdr-plugins.secrets/v1`, Issue #160, boundary ADR-0027).
//!
//! Single JSON document on stdout for `capability` / `resolve` / `inject`
//! / `config`; `run` inherits stdio for the wrapped command and reports
//! only structured errors on stderr. Exit 0 success, 1 handled error,
//! 2 usage.
//!
//! Secret values are never printed, persisted, placed in argv, or written
//! to logs. The only sinks are the wrapped child's environment (`run`)
//! and herdr surface-creation `env` params (`inject`).
//!
//! The command cores return `Result<Value, CliFailure>` so the TUI can
//! drive the same `herdr-plugins.secrets/v1` surface in-process
//! (ADR-0036 pattern — no self-respawn). `run` is the exception: it
//! spawns the wrapped command with inherited stdio and never returns,
//! so the TUI hands it off to a real subprocess after restoring the
//! terminal (same as the TS implementation).

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};

use chrono::Utc;
use hoxay_herdr_client::commands::CallOptions;
use serde_json::{json, Map, Value};

use crate::config::{config_file_path, load_config, write_initial_config, LoadedConfig};
use crate::inject::{inject_env, InjectParams, InjectResult, SurfaceKind};
use crate::model::{
    validate_binding, Binding, BindingValidation, SecretsError, CONTRACT, PLUGIN_ID,
    PLUGIN_VERSION,
};
use crate::provider::{probe_provider, resolve_secret, ProviderOptions, ResolveOutcome};

// --- CLI failure surface ---------------------------------------------------------

/// Structured CLI failure — the in-process equivalent of the TS
/// `fail()`/`SecretsError` stderr envelope. `exit_code` 2 renders
/// `code:"usage"`; `kind`/`extra` map onto the error object verbatim.
#[derive(Debug)]
pub struct CliFailure {
    pub message: String,
    pub exit_code: i32,
    pub kind: Option<String>,
    pub extra: Option<Map<String, Value>>,
}

impl CliFailure {
    fn new(message: impl Into<String>, exit_code: i32) -> Self {
        CliFailure {
            message: message.into(),
            exit_code,
            kind: None,
            extra: None,
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        CliFailure::new(message, 2)
    }

    fn handled(message: impl Into<String>, kind: impl Into<String>) -> Self {
        CliFailure {
            message: message.into(),
            exit_code: 1,
            kind: Some(kind.into()),
            extra: None,
        }
    }

    fn with_extra(mut self, extra: Map<String, Value>) -> Self {
        self.extra = Some(extra);
        self
    }

    /// TS `fail` document: `{contract, ok:false, error:{code,message,kind?,...extra}}`.
    pub fn error_doc(&self) -> Value {
        let mut error = Map::new();
        error.insert(
            "code".to_string(),
            json!(if self.exit_code == 2 { "usage" } else { "error" }),
        );
        error.insert("message".to_string(), json!(self.message));
        if let Some(kind) = &self.kind {
            error.insert("kind".to_string(), json!(kind));
        }
        if let Some(extra) = &self.extra {
            for (k, v) in extra {
                error.insert(k.clone(), v.clone());
            }
        }
        json!({ "contract": CONTRACT, "ok": false, "error": Value::Object(error) })
    }
}

impl std::fmt::Display for CliFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for CliFailure {}

fn secrets_failure(err: SecretsError) -> CliFailure {
    CliFailure {
        message: err.message,
        exit_code: 1,
        kind: err.kind,
        extra: None,
    }
}

// --- argument parsing ------------------------------------------------------------

#[derive(Default)]
struct CliOptions {
    command: String,
    args: Vec<String>,
    session: Option<String>,
    socket_path: Option<String>,
    timeout_ms: Option<u64>,
    config_dir: Option<String>,
    infisical_bin: Option<String>,
    bindings: Vec<String>,
    surface: Option<String>,
    direction: Option<String>,
    target_pane: Option<String>,
    workspace: Option<String>,
    cwd: Option<String>,
    label: Option<String>,
    focus: bool,
    ratio: Option<f64>,
    probe: bool,
    init: bool,
}

fn parse_args(argv: &[String]) -> CliOptions {
    let command = argv.first().cloned().unwrap_or_else(|| "help".to_string());
    let mut options = CliOptions {
        command: command.clone(),
        ..Default::default()
    };
    let mut rest: Vec<String> = Vec::new();
    let mut passthrough = false;
    let args: Vec<&String> = argv.iter().skip(1).collect();
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if passthrough {
            rest.push(arg.to_string());
            i += 1;
            continue;
        }
        let next = |i: &mut usize| -> Option<String> {
            *i += 1;
            args.get(*i).map(|s| s.to_string())
        };
        match arg {
            "--" => passthrough = true,
            "--session" => options.session = next(&mut i),
            "--socket" => options.socket_path = next(&mut i),
            "--timeout" => {
                if let Some(v) = next(&mut i) {
                    if let Ok(n) = v.parse::<f64>() {
                        if n.is_finite() && n > 0.0 {
                            options.timeout_ms = Some(n as u64);
                        }
                    }
                }
            }
            "--config-dir" => options.config_dir = next(&mut i),
            "--infisical-bin" => options.infisical_bin = next(&mut i),
            "--binding" | "-b" => options.bindings.push(next(&mut i).unwrap_or_default()),
            "--surface" => options.surface = next(&mut i),
            "--direction" => options.direction = next(&mut i),
            "--target-pane" => options.target_pane = next(&mut i),
            "--workspace" => options.workspace = next(&mut i),
            "--cwd" => options.cwd = next(&mut i),
            "--label" => options.label = next(&mut i),
            "--focus" => options.focus = true,
            "--ratio" => {
                if let Some(v) = next(&mut i) {
                    if let Ok(n) = v.parse::<f64>() {
                        if n.is_finite() {
                            options.ratio = Some(n);
                        }
                    }
                }
            }
            "--probe" => options.probe = true,
            "--init" => options.init = true,
            _ => rest.push(arg.to_string()),
        }
        i += 1;
    }
    options.args = rest;
    options
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn call_options(options: &CliOptions) -> CallOptions {
    CallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: options.timeout_ms,
        mutation: false,
    }
}

fn provider_options(options: &CliOptions) -> ProviderOptions {
    ProviderOptions {
        bin: options.infisical_bin.clone(),
        timeout_ms: options.timeout_ms,
    }
}

// --- binding selection ---------------------------------------------------------

struct SelectedBinding {
    binding: Binding,
    project_id: String,
}

/// Resolve `--binding` names against declared config bindings. Unknown
/// names and invalid declared bindings are hard errors — never silently
/// skipped (ADR-0027 §2: every action names its bindings).
fn select_bindings(options: &CliOptions) -> Result<Vec<SelectedBinding>, CliFailure> {
    if options.bindings.is_empty() {
        return Err(CliFailure::usage(
            "at least one --binding <name> is required",
        ));
    }
    let loaded = load_config(options.config_dir.as_deref()).map_err(secrets_failure)?;
    let LoadedConfig {
        config,
        invalid_bindings,
        ..
    } = loaded;
    select_from_loaded(
        options,
        &config.bindings,
        &invalid_bindings,
        &config,
    )
}

fn select_from_loaded(
    options: &CliOptions,
    bindings: &[Binding],
    invalid_bindings: &[crate::config::InvalidBinding],
    config: &crate::config::SecretsConfig,
) -> Result<Vec<SelectedBinding>, CliFailure> {
    let invalid_names: std::collections::HashSet<&str> =
        invalid_bindings.iter().map(|b| b.name.as_str()).collect();
    let by_name: std::collections::HashMap<&str, &Binding> =
        bindings.iter().map(|b| (b.name.as_str(), b)).collect();
    let mut selected = Vec::new();
    for name in &options.bindings {
        match by_name.get(name.as_str()) {
            None => {
                if invalid_names.contains(name.as_str()) {
                    let detail = invalid_bindings
                        .iter()
                        .find(|b| b.name == *name)
                        .map(|b| b.error.clone())
                        .unwrap_or_else(|| "unknown".to_string());
                    return Err(CliFailure::handled(
                        format!(
                            "binding {} is declared but invalid: {}",
                            json!(name),
                            detail
                        ),
                        "config_error",
                    ));
                }
                // `declared` follows config declaration order (TS parity):
                // HashMap iteration order is not contract.
                let declared: Vec<Value> = bindings.iter().map(|b| json!(b.name)).collect();
                let mut extra = Map::new();
                extra.insert("declared".to_string(), json!(declared));
                let mut f = CliFailure::handled(
                    format!("unknown binding {}", json!(name)),
                    "config_error",
                );
                f.extra = Some(extra);
                return Err(f);
            }
            Some(binding) => {
                let project_id = binding
                    .project_id
                    .clone()
                    .or_else(|| config.project_id.clone());
                match project_id {
                    Some(pid) if !pid.is_empty() => {
                        selected.push(SelectedBinding {
                            binding: (*binding).clone(),
                            project_id: pid,
                        });
                    }
                    _ => {
                        return Err(CliFailure::handled(
                            format!(
                                "binding {} has no Infisical projectId \
                                 (set binding.projectId or infisical.projectId in config.json)",
                                json!(name)
                            ),
                            "config_error",
                        ));
                    }
                }
            }
        }
    }
    Ok(selected)
}

fn emit_failure_doc(f: &CliFailure) {
    let mut err = std::io::stderr();
    let _ = writeln!(err, "{}", serde_json::to_string(&f.error_doc()).unwrap_or_default());
}

struct BindingReport {
    name: String,
    env: String,
    ref_: String,
    status: String,
    detail: Option<String>,
}

impl BindingReport {
    fn to_json(&self) -> Value {
        let mut v = json!({
            "name": self.name,
            "env": self.env,
            "ref": self.ref_,
            "status": self.status,
        });
        if let Some(d) = &self.detail {
            v["detail"] = json!(d);
        }
        v
    }
}

struct ResolveAllResult {
    reports: Vec<BindingReport>,
    /// Resolved env map — secret values; memory only, never emitted.
    env: BTreeMap<String, String>,
    all_resolved: bool,
}

/// Resolve every selected binding against the provider. Values stay in the
/// returned `env` map; reports carry status metadata only.
fn resolve_all(
    options: &CliOptions,
    selected: &[SelectedBinding],
) -> Result<ResolveAllResult, CliFailure> {
    let loaded = load_config(options.config_dir.as_deref()).map_err(secrets_failure)?;
    let config = loaded.config;
    let provider_opts = provider_options(options);
    let mut reports = Vec::new();
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut all_resolved = true;
    for item in selected {
        let binding = &item.binding;
        let raw = binding.to_json();
        let parsed = validate_binding(&raw);
        let reference = match parsed {
            BindingValidation::Ok { reference, .. } => reference,
            BindingValidation::Err { error, .. } => {
                reports.push(BindingReport {
                    name: binding.name.clone(),
                    env: binding.env.clone(),
                    ref_: binding.ref_.clone(),
                    status: "config_error".to_string(),
                    detail: Some(error),
                });
                all_resolved = false;
                continue;
            }
        };
        let target = crate::provider::ResolveTarget {
            reference,
            project_id: item.project_id.clone(),
        };
        match resolve_secret(&config, &target, &provider_opts) {
            ResolveOutcome::Ok { value } => {
                if env.contains_key(&binding.env) {
                    reports.push(BindingReport {
                        name: binding.name.clone(),
                        env: binding.env.clone(),
                        ref_: binding.ref_.clone(),
                        status: "config_error".to_string(),
                        detail: Some(format!(
                            "env name {} already resolved by another binding",
                            binding.env
                        )),
                    });
                    all_resolved = false;
                    continue;
                }
                env.insert(binding.env.clone(), value);
                reports.push(BindingReport {
                    name: binding.name.clone(),
                    env: binding.env.clone(),
                    ref_: binding.ref_.clone(),
                    status: "resolved".to_string(),
                    detail: None,
                });
            }
            ResolveOutcome::Err { status, detail } => {
                all_resolved = false;
                reports.push(BindingReport {
                    name: binding.name.clone(),
                    env: binding.env.clone(),
                    ref_: binding.ref_.clone(),
                    status: status.as_str().to_string(),
                    detail: Some(detail),
                });
            }
        }
    }
    Ok(ResolveAllResult {
        reports,
        env,
        all_resolved,
    })
}

fn reports_json(reports: &[BindingReport]) -> Value {
    Value::Array(reports.iter().map(BindingReport::to_json).collect())
}

/// TS `resolution_failed` stderr envelope — a `CliFailure` carrying the
/// per-binding reports in `error.bindings`.
fn resolution_failed(reports: &[BindingReport], surface: bool) -> CliFailure {
    let message = if surface {
        "one or more bindings could not be resolved; surface not created"
    } else {
        "one or more bindings could not be resolved; command not started"
    };
    let mut extra = Map::new();
    extra.insert("bindings".to_string(), reports_json(reports));
    CliFailure::handled(message, "resolution_failed").with_extra(extra)
}

// --- capability -----------------------------------------------------------------

struct CliDetect {
    available: bool,
    version: Option<String>,
    detail: Option<String>,
    /// Unix seconds when this result was served from the detect cache.
    cached_at: Option<i64>,
}

/// `capability` runs on the daily path (plugin_list/pane open); spawning
/// `infisical --version` costs ~30 ms, over the simple-op budget. The
/// detection result is cached under the plugin state dir for 24 h —
/// `--probe` remains a live check and is never cached.
const CLI_DETECT_TTL_SECS: i64 = 24 * 60 * 60;

fn detect_infisical_cli_cached(bin: &str) -> CliDetect {
    let cache_path = hoxay_herdr_client::dirs::plugin_dirs(PLUGIN_ID, None, None)
        .state_dir
        .join("cli-detect.json");
    if let Ok(raw) = std::fs::read_to_string(&cache_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            let fresh = v
                .get("checked_at")
                .and_then(|t| t.as_i64())
                .map(|t| Utc::now().timestamp() - t < CLI_DETECT_TTL_SECS)
                .unwrap_or(false);
            if fresh && v.get("bin").and_then(|b| b.as_str()) == Some(bin) {
                return CliDetect {
                    available: v
                        .get("available")
                        .and_then(|a| a.as_bool())
                        .unwrap_or(false),
                    version: v
                        .get("version")
                        .and_then(|s| s.as_str())
                        .map(String::from),
                    detail: v
                        .get("detail")
                        .and_then(|s| s.as_str())
                        .map(String::from),
                    cached_at: v.get("checked_at").and_then(|t| t.as_i64()),
                };
            }
        }
    }
    let det = detect_infisical_cli(bin);
    if let Some(parent) = cache_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(
        &cache_path,
        json!({
            "bin": bin,
            "available": det.available,
            "version": det.version,
            "detail": det.detail,
            "checked_at": Utc::now().timestamp(),
        })
        .to_string(),
    );
    CliDetect {
        cached_at: None,
        ..det
    }
}

fn detect_infisical_cli(bin: &str) -> CliDetect {
    let mut child = match Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            return CliDetect {
                available: false,
                version: None,
                detail: Some(err.to_string()),
                cached_at: None,
            };
        }
    };
    let stdout_pipe = child.stdout.take();
    let reader = stdout_pipe.map(|mut p| {
        std::thread::spawn(move || {
            let mut buf = String::new();
            let _ = p.read_to_string(&mut buf);
            buf
        })
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(10_000);
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };
    let stdout = reader.and_then(|h| h.join().ok()).unwrap_or_default();
    match status {
        None => CliDetect {
            available: false,
            version: None,
            detail: Some("infisical --version did not exit within 10000ms".to_string()),
            cached_at: None,
        },
        Some(exit) => {
            let code = exit.code();
            if code != Some(0) {
                // Provider stdout/stderr are never echoed: `--version` failure
                // output is arbitrary provider text that could carry secret-shaped
                // material into the capability envelope (issue #209).
                let status_str = code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string());
                return CliDetect {
                    available: false,
                    version: None,
                    cached_at: None,
                    detail: Some(format!(
                        "infisical --version exited with code {}",
                        status_str
                    )),
                };
            }
            let first_line = stdout.trim().lines().next().unwrap_or("").to_string();
            CliDetect {
                available: true,
                cached_at: None,
                version: if first_line.is_empty() {
                    None
                } else {
                    Some(first_line)
                },
                detail: None,
            }
        }
    }
}

fn binding_decl_json(b: &Binding) -> Value {
    let mut v = json!({ "name": b.name, "env": b.env, "ref": b.ref_ });
    if let Some(pid) = &b.project_id {
        v["projectId"] = json!(pid);
    }
    v
}

fn cmd_capability(options: &CliOptions) -> Result<Value, CliFailure> {
    let loaded = load_config(options.config_dir.as_deref()).map_err(secrets_failure)?;
    let config = loaded.config;
    let bin = options
        .infisical_bin
        .clone()
        .unwrap_or_else(|| "infisical".to_string());
    let cli = detect_infisical_cli_cached(&bin);

    let mut reachability = json!({ "status": "not_checked" });
    if options.probe {
        let project_id = config
            .project_id
            .clone()
            .or_else(|| config.bindings.iter().find_map(|b| b.project_id.clone()));
        if let Some(pid) = project_id.filter(|p| !p.is_empty()) {
            let target = crate::provider::ResolveTarget {
                reference: crate::model::InfisicalRef {
                    env: "dev".to_string(),
                    path: "/".to_string(),
                    secret: "__probe__".to_string(),
                },
                project_id: pid,
            };
            let probe = probe_provider(&config, &target, &provider_options(options));
            let mut r = Map::new();
            r.insert("status".to_string(), json!(probe.status));
            if let Some(d) = probe.detail {
                r.insert("detail".to_string(), json!(d));
            }
            reachability = Value::Object(r);
        }
    }

    let mut cli_json = Map::new();
    cli_json.insert("bin".to_string(), json!(bin));
    cli_json.insert("available".to_string(), json!(cli.available));
    if let Some(v) = cli.version {
        cli_json.insert("version".to_string(), json!(v));
    }
    if let Some(d) = cli.detail {
        cli_json.insert("detail".to_string(), json!(d));
    }
    if let Some(t) = cli.cached_at {
        cli_json.insert("cached_at".to_string(), json!(t));
    }

    let bindings_json: Vec<Value> = config.bindings.iter().map(binding_decl_json).collect();
    let invalid_json: Vec<Value> = loaded
        .invalid_bindings
        .iter()
        .map(|b| {
            let mut v = json!({ "name": b.name, "error": b.error });
            if let Some(env) = &b.env {
                v["env"] = json!(env);
            }
            if let Some(r) = &b.ref_ {
                v["ref"] = json!(r);
            }
            v
        })
        .collect();

    Ok(json!({
        "contract": CONTRACT,
        "command": "capability",
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "build": hoxay_herdr_client::plugin_build_info!(),
        "provider": {
            "name": "infisical",
            "domain": config.domain,
            "cli": Value::Object(cli_json),
            "project_id_configured":
                config.project_id.is_some() ||
                config.bindings.iter().any(|b| b.project_id.is_some()),
            "reachability": reachability,
        },
        "bindings": bindings_json,
        "invalid_bindings": invalid_json,
        "config_warnings": loaded.warnings,
        "credential_boundary": {
            "adr": "docs/adr/0027-secrets-env-injection-boundary.md",
            "transit": "provider -> memory -> {child env (run), surface-create env params (inject)}",
            "never": "persisted / logged / argv / emitted",
        },
        "commands": ["capability", "resolve", "run", "inject", "config"],
        // Commands with side effects (#224): `run` spawns a child process
        // with resolved env, `inject` creates herdr surfaces, `config
        // --init` writes the starter config file (plain `config` is a
        // metadata read). `capability`/`resolve` are read-only.
        "mutation_commands": ["run", "inject", "config"],
        // Additive per-command metadata (#263 shared policy,
        // docs/contracts/README.md). `config` is declared mutation
        // conservatively (`config --init` writes the starter file;
        // plain `config` is a metadata read). `run` spawns a child with
        // resolved env and `inject` creates herdr surfaces — neither is
        // idempotent; `resolve` is the metadata-only read (ADR-0027).
        "command_metadata": {
            "capability": {"kind": "read", "idempotent": true, "coalesce": true},
            "help": {"kind": "read", "idempotent": true, "coalesce": true},
            "resolve": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "run": {"kind": "mutation", "idempotent": false},
            "inject": {"kind": "mutation", "idempotent": false},
            "config": {"kind": "mutation"},
        },
        "generated_at": now(),
    }))
}

// --- resolve ---------------------------------------------------------------------

fn cmd_resolve(options: &CliOptions) -> Result<Value, CliFailure> {
    let selected = select_bindings(options)?;
    let result = resolve_all(options, &selected)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "resolve",
        "plugin": PLUGIN_ID,
        "ok": result.all_resolved,
        "bindings": reports_json(&result.reports),
        // Deliberately no `env`/values section: resolve is metadata-only
        // (ADR-0027 §3 — there is no emit escape hatch in v1).
        "generated_at": now(),
    }))
}

// --- run -------------------------------------------------------------------------

/// `run` spawns the wrapped command with inherited stdio and exits with
/// the child's status — it can never return a JSON payload, so it is
/// handled outside `run_args` (the TUI uses a real subprocess hand-off
/// for the same reason: the terminal must be restored first).
fn cmd_run(options: &CliOptions) -> ! {
    if options.args.is_empty() {
        emit_failure_doc(&CliFailure::usage(
            "run requires a command after --binding <name> -- <cmd> [args...]",
        ));
        std::process::exit(2);
    }
    let selected = match select_bindings(options) {
        Ok(s) => s,
        Err(f) => {
            emit_failure_doc(&f);
            std::process::exit(f.exit_code);
        }
    };
    let result = match resolve_all(options, &selected) {
        Ok(r) => r,
        Err(f) => {
            emit_failure_doc(&f);
            std::process::exit(f.exit_code);
        }
    };
    if !result.all_resolved {
        let f = resolution_failed(&result.reports, false);
        emit_failure_doc(&f);
        std::process::exit(f.exit_code);
    }

    let cmd = &options.args[0];
    let cmd_rest = &options.args[1..];
    let mut child = match Command::new(cmd)
        .args(cmd_rest)
        .envs(&result.env)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => {
            let f = CliFailure::handled(err.to_string(), "spawn_failed");
            emit_failure_doc(&f);
            std::process::exit(f.exit_code);
        }
    };
    let status = child.wait().unwrap_or_else(|_| std::process::exit(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            // Re-raise the signal so the exit status reflects the child's fate.
            unsafe {
                libc::kill(libc::getpid(), signal);
            }
            std::process::exit(128 + signal);
        }
    }
    std::process::exit(status.code().unwrap_or(1));
}

// --- inject ----------------------------------------------------------------------

const SURFACES: [&str; 3] = ["workspace", "tab", "pane"];

fn cmd_inject(options: &CliOptions) -> Result<Value, CliFailure> {
    let surface_str = match options.surface.as_deref() {
        None | Some("") => {
            return Err(CliFailure::usage(
                "inject requires --surface <workspace|tab|pane>",
            ))
        }
        Some(s) => s,
    };
    if !SURFACES.contains(&surface_str) {
        return Err(CliFailure::usage(format!(
            "unknown surface {}; expected one of {}",
            json!(surface_str),
            SURFACES.join(", ")
        )));
    }
    let surface = match surface_str {
        "workspace" => SurfaceKind::Workspace,
        "tab" => SurfaceKind::Tab,
        _ => SurfaceKind::Pane,
    };
    if surface == SurfaceKind::Pane {
        if let Some(d) = options.direction.as_deref() {
            if d != "right" && d != "down" {
                return Err(CliFailure::usage("--direction must be right or down"));
            }
        }
    }

    let selected = select_bindings(options)?;
    let result = resolve_all(options, &selected)?;
    if !result.all_resolved {
        return Err(resolution_failed(&result.reports, true));
    }

    let params = InjectParams {
        surface,
        direction: options.direction.clone(),
        target_pane_id: options.target_pane.clone(),
        workspace_id: options.workspace.clone(),
        cwd: options.cwd.clone(),
        label: options.label.clone(),
        focus: if options.focus { Some(true) } else { None },
        ratio: options.ratio,
    };

    // TS inject catch: `kind` is emitted only for SecretsError; herdr
    // call failures (SecretsError with kind=None here) omit it entirely.
    let injected = inject_env(&result.env, &params, &call_options(options)).map_err(|e| {
        CliFailure {
            message: e.message,
            exit_code: 1,
            kind: e.kind,
            extra: None,
        }
    })?;

    Ok(inject_success_payload(&result.reports, &injected))
}

fn inject_success_payload(reports: &[BindingReport], injected: &InjectResult) -> Value {
    let mut injected_json = Map::new();
    injected_json.insert("surface".to_string(), json!(injected.surface.as_str()));
    if let Some(p) = &injected.pane_id {
        injected_json.insert("pane_id".to_string(), json!(p));
    }
    if let Some(t) = &injected.tab_id {
        injected_json.insert("tab_id".to_string(), json!(t));
    }
    if let Some(w) = &injected.workspace_id {
        injected_json.insert("workspace_id".to_string(), json!(w));
    }
    injected_json.insert("env_names".to_string(), json!(injected.env_names));
    json!({
        "contract": CONTRACT,
        "command": "inject",
        "plugin": PLUGIN_ID,
        "ok": true,
        "bindings": reports_json(reports),
        "injected": Value::Object(injected_json),
        "generated_at": now(),
    })
}

// --- config ------------------------------------------------------------------------

fn cmd_config(options: &CliOptions) -> Result<Value, CliFailure> {
    if options.init {
        let file = write_initial_config(options.config_dir.as_deref()).map_err(secrets_failure)?;
        return Ok(json!({
            "contract": CONTRACT,
            "command": "config",
            "ok": true,
            "action": "init",
            "file": file,
            "note": "edit bindings under the 'bindings' array; see docs/specs/access/secrets.md",
        }));
    }
    let loaded = load_config(options.config_dir.as_deref()).map_err(secrets_failure)?;
    let config = loaded.config;
    let mut infisical_json = Map::new();
    infisical_json.insert("domain".to_string(), json!(config.domain));
    if let Some(pid) = &config.project_id {
        infisical_json.insert("projectId".to_string(), json!(pid));
    }
    if let Some(te) = &config.token_env {
        infisical_json.insert("tokenEnv".to_string(), json!(te));
    }
    let bindings_json: Vec<Value> = config.bindings.iter().map(binding_decl_json).collect();
    Ok(json!({
        "contract": CONTRACT,
        "command": "config",
        "ok": true,
        "file": config_file_path(options.config_dir.as_deref()).display().to_string(),
        // Metadata only: binding refs and env names are declarations, never
        // secret values.
        "config": {
            "infisical": Value::Object(infisical_json),
            "bindings": bindings_json,
        },
        "invalid_bindings": loaded
            .invalid_bindings
            .iter()
            .map(|b| {
                let mut v = json!({ "name": b.name, "error": b.error });
                if let Some(env) = &b.env {
                    v["env"] = json!(env);
                }
                if let Some(r) = &b.ref_ {
                    v["ref"] = json!(r);
                }
                v
            })
            .collect::<Vec<_>>(),
        "warnings": loaded.warnings,
        "generated_at": now(),
    }))
}

// --- entry -------------------------------------------------------------------------

const USAGE: &str = "rebuildup.secrets — herdr-plugins.secrets/v1 (ADR-0027)

Usage:
  secrets capability [--probe] [--infisical-bin <path>]
  secrets resolve  --binding <name>... [--config-dir <dir>]
  secrets run      --binding <name>... -- <cmd> [args...]
  secrets inject   --binding <name>... --surface <workspace|tab|pane>
                              [--workspace <id>] [--target-pane <id>]
                              [--direction right|down] [--cwd <dir>]
                              [--label <text>] [--focus] [--ratio <n>]
  secrets config   [--init] [--config-dir <dir>]

Common: --session <name> --socket <path> --timeout <ms>
Secret values are never printed or persisted; resolve reports status only.
";

fn dispatch(options: &CliOptions) -> Result<Value, CliFailure> {
    match options.command.as_str() {
        "capability" => cmd_capability(options),
        "resolve" => cmd_resolve(options),
        "run" => {
            // `run` inherits stdio and exits with the child — unreachable
            // for in-process callers (the TUI spawns a real subprocess).
            cmd_run(options)
        }
        "inject" => cmd_inject(options),
        "config" => cmd_config(options),
        "help" | "--help" | "-h" => Err(CliFailure {
            message: "__help__".to_string(),
            exit_code: 0,
            kind: None,
            extra: None,
        }),
        other => Err(CliFailure::usage(format!(
            "unknown command {}",
            json!(other)
        ))),
    }
}

/// In-process CLI entry — the same argv the TS TUI passed to its
/// `src/cli.ts` subprocess. Returns the JSON payload on success;
/// `run` never returns (see `cmd_run`).
pub fn run_args(args: &[String]) -> Result<Value, CliFailure> {
    let options = parse_args(args);
    dispatch(&options)
}

/// Binary entry: prints the JSON payload / error envelope and maps to
/// the documented exit codes.
pub fn run_cli(args: &[String]) -> i32 {
    match run_args(args) {
        Ok(payload) => {
            let mut out = std::io::stdout();
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_default()
            );
            // `resolve` exits 1 on partial resolution AFTER emitting the
            // payload (TS `process.exit(1)` post-emit).
            if args.first().map(|s| s.as_str()) == Some("resolve")
                && payload.get("ok").and_then(Value::as_bool) == Some(false)
            {
                return 1;
            }
            0
        }
        Err(f) if f.exit_code == 0 && f.message == "__help__" => {
            print!("{}", USAGE);
            0
        }
        Err(f) => {
            emit_failure_doc(&f);
            f.exit_code
        }
    }
}
