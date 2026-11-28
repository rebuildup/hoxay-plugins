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

fn emit(payload: &Value) {
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{}", serde_json::to_string_pretty(payload).unwrap_or_default());
}

fn fail(message: &str, code: i32, kind: Option<&str>, extra: Option<Value>) -> ! {
    let mut error = Map::new();
    error.insert(
        "code".into(),
        json!(if code == 2 { "usage" } else { "error" }),
    );
    error.insert("message".into(), json!(message));
    if let Some(k) = kind {
        error.insert("kind".into(), json!(k));
    }
    if let Some(Value::Object(map)) = extra {
        for (k, v) in map {
            error.insert(k, v);
        }
    }
    let payload = json!({ "contract": CONTRACT, "ok": false, "error": Value::Object(error) });
    let mut err = std::io::stderr();
    let _ = writeln!(err, "{}", serde_json::to_string(&payload).unwrap_or_default());
    std::process::exit(code);
}

fn usage_error(message: &str) -> ! {
    fail(message, 2, None, None)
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
fn select_bindings(options: &CliOptions) -> (Vec<SelectedBinding>, String) {
    if options.bindings.is_empty() {
        usage_error("at least one --binding <name> is required");
    }
    let loaded = match load_config(options.config_dir.as_deref()) {
        Ok(l) => l,
        Err(e) => fail(&e.message, 1, e.kind.as_deref(), None),
    };
    let LoadedConfig {
        config,
        invalid_bindings,
        ..
    } = loaded;
    let selected = select_from_loaded(options, &config.bindings, &invalid_bindings, &config);
    let config_dir = options
        .config_dir
        .clone()
        .unwrap_or_else(|| {
            hoxay_herdr_client::dirs::plugin_dirs(PLUGIN_ID, None, None)
                .config_dir
                .display()
                .to_string()
        });
    (selected, config_dir)
}

fn select_from_loaded(
    options: &CliOptions,
    bindings: &[Binding],
    invalid_bindings: &[crate::config::InvalidBinding],
    config: &crate::config::SecretsConfig,
) -> Vec<SelectedBinding> {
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
                    fail(
                        &format!(
                            "binding {} is declared but invalid: {}",
                            json!(name),
                            detail
                        ),
                        1,
                        Some("config_error"),
                        None,
                    );
                }
                let declared: Vec<Value> = by_name.keys().map(|k| json!(k)).collect();
                fail(
                    &format!("unknown binding {}", json!(name)),
                    1,
                    Some("config_error"),
                    Some(json!({ "declared": declared })),
                );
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
                    _ => fail(
                        &format!(
                            "binding {} has no Infisical projectId \
                             (set binding.projectId or infisical.projectId in config.json)",
                            json!(name)
                        ),
                        1,
                        Some("config_error"),
                        None,
                    ),
                }
            }
        }
    }
    selected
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
) -> Result<ResolveAllResult, SecretsError> {
    let loaded = load_config(options.config_dir.as_deref())?;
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

fn resolution_failed_exit(reports: &[BindingReport], surface: bool) -> ! {
    let message = if surface {
        "one or more bindings could not be resolved; surface not created"
    } else {
        "one or more bindings could not be resolved; command not started"
    };
    let payload = json!({
        "contract": CONTRACT,
        "ok": false,
        "error": {
            "code": "error",
            "kind": "resolution_failed",
            "message": message,
            "bindings": reports_json(reports),
        },
    });
    let mut err = std::io::stderr();
    let _ = writeln!(err, "{}", serde_json::to_string(&payload).unwrap_or_default());
    std::process::exit(1);
}

// --- capability -----------------------------------------------------------------

struct CliDetect {
    available: bool,
    version: Option<String>,
    detail: Option<String>,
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
    let stdout = reader
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    match status {
        None => CliDetect {
            available: false,
            version: None,
            detail: Some("infisical --version did not exit within 10000ms".to_string()),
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
                    detail: Some(format!(
                        "infisical --version exited with code {}",
                        status_str
                    )),
                };
            }
            let first_line = stdout.trim().lines().next().unwrap_or("").to_string();
            CliDetect {
                available: true,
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

fn cmd_capability(options: &CliOptions) -> Result<(), SecretsError> {
    let loaded = load_config(options.config_dir.as_deref())?;
    let config = loaded.config;
    let bin = options
        .infisical_bin
        .clone()
        .unwrap_or_else(|| "infisical".to_string());
    let cli = detect_infisical_cli(&bin);

    let mut reachability = json!({ "status": "not_checked" });
    if options.probe {
        let project_id = config
            .project_id
            .clone()
            .or_else(|| config.bindings.iter().find_map(|b| b.project_id.clone()));
        match project_id {
            Some(pid) if !pid.is_empty() => {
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
                r.insert("status".into(), json!(probe.status));
                if let Some(d) = probe.detail {
                    r.insert("detail".into(), json!(d));
                }
                reachability = Value::Object(r);
            }
            _ => {}
        }
    }

    let mut cli_json = Map::new();
    cli_json.insert("bin".into(), json!(bin));
    cli_json.insert("available".into(), json!(cli.available));
    if let Some(v) = cli.version {
        cli_json.insert("version".into(), json!(v));
    }
    if let Some(d) = cli.detail {
        cli_json.insert("detail".into(), json!(d));
    }

    let bindings_json: Vec<Value> = config
        .bindings
        .iter()
        .map(|b| {
            let mut v = json!({ "name": b.name, "env": b.env, "ref": b.ref_ });
            if let Some(pid) = &b.project_id {
                v["projectId"] = json!(pid);
            }
            v
        })
        .collect();

    let invalid_json: Vec<Value> = loaded
        .invalid_bindings
        .iter()
        .map(|b| json!({ "name": b.name, "error": b.error }))
        .collect();

    emit(&json!({
        "contract": CONTRACT,
        "command": "capability",
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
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
        "generated_at": now(),
    }));
    Ok(())
}

// --- resolve ---------------------------------------------------------------------

fn cmd_resolve(options: &CliOptions) -> Result<(), SecretsError> {
    let (selected, _) = select_bindings(options);
    let result = resolve_all(options, &selected)?;
    emit(&json!({
        "contract": CONTRACT,
        "command": "resolve",
        "plugin": PLUGIN_ID,
        "ok": result.all_resolved,
        "bindings": reports_json(&result.reports),
        // Deliberately no `env`/values section: resolve is metadata-only
        // (ADR-0027 §3 — there is no emit escape hatch in v1).
        "generated_at": now(),
    }));
    if !result.all_resolved {
        std::process::exit(1);
    }
    Ok(())
}

// --- run -------------------------------------------------------------------------

fn cmd_run(options: &CliOptions) -> Result<(), SecretsError> {
    if options.args.is_empty() {
        usage_error("run requires a command after --binding <name> -- <cmd> [args...]");
    }
    let (selected, _) = select_bindings(options);
    let result = match resolve_all(options, &selected) {
        Ok(r) => r,
        Err(e) => fail(&e.message, 1, e.kind.as_deref(), None),
    };
    if !result.all_resolved {
        resolution_failed_exit(&result.reports, false);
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
            let payload = json!({
                "contract": CONTRACT,
                "ok": false,
                "error": { "code": "error", "kind": "spawn_failed", "message": err.to_string() },
            });
            let mut e = std::io::stderr();
            let _ = writeln!(e, "{}", serde_json::to_string(&payload).unwrap_or_default());
            std::process::exit(1);
        }
    };
    let status = child.wait().unwrap_or_else(|_| {
        // Wait failure: report as a handled error rather than panicking.
        std::process::exit(1);
    });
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

fn cmd_inject(options: &CliOptions) -> Result<(), SecretsError> {
    let surface_str = match options.surface.as_deref() {
        None | Some("") => usage_error("inject requires --surface <workspace|tab|pane>"),
        Some(s) => s,
    };
    if !SURFACES.contains(&surface_str) {
        usage_error(&format!(
            "unknown surface {}; expected one of {}",
            json!(surface_str),
            SURFACES.join(", ")
        ));
    }
    let surface = match surface_str {
        "workspace" => SurfaceKind::Workspace,
        "tab" => SurfaceKind::Tab,
        _ => SurfaceKind::Pane,
    };
    if surface == SurfaceKind::Pane {
        if let Some(d) = options.direction.as_deref() {
            if d != "right" && d != "down" {
                usage_error("--direction must be right or down");
            }
        }
    }

    let (selected, _) = select_bindings(options);
    let result = match resolve_all(options, &selected) {
        Ok(r) => r,
        Err(e) => fail(&e.message, 1, e.kind.as_deref(), None),
    };
    if !result.all_resolved {
        resolution_failed_exit(&result.reports, true);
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

    match inject_env(&result.env, &params, &call_options(options)) {
        Ok(injected) => {
            emit_inject_success(&result.reports, &injected);
            Ok(())
        }
        Err(err) => {
            let mut error = Map::new();
            error.insert("code".into(), json!("error"));
            if let Some(k) = err.kind {
                error.insert("kind".into(), json!(k));
            }
            error.insert("message".into(), json!(err.message));
            let payload = json!({
                "contract": CONTRACT,
                "ok": false,
                "error": Value::Object(error),
            });
            let mut e = std::io::stderr();
            let _ = writeln!(e, "{}", serde_json::to_string(&payload).unwrap_or_default());
            std::process::exit(1);
        }
    }
}

fn emit_inject_success(reports: &[BindingReport], injected: &InjectResult) {
    let mut injected_json = Map::new();
    injected_json.insert("surface".into(), json!(injected.surface.as_str()));
    if let Some(p) = &injected.pane_id {
        injected_json.insert("pane_id".into(), json!(p));
    }
    if let Some(t) = &injected.tab_id {
        injected_json.insert("tab_id".into(), json!(t));
    }
    if let Some(w) = &injected.workspace_id {
        injected_json.insert("workspace_id".into(), json!(w));
    }
    injected_json.insert("env_names".into(), json!(injected.env_names));
    emit(&json!({
        "contract": CONTRACT,
        "command": "inject",
        "plugin": PLUGIN_ID,
        "ok": true,
        "bindings": reports_json(reports),
        "injected": Value::Object(injected_json),
        "generated_at": now(),
    }));
}

// --- config ------------------------------------------------------------------------

fn cmd_config(options: &CliOptions) -> Result<(), SecretsError> {
    if options.init {
        let file = write_initial_config(options.config_dir.as_deref())?;
        emit(&json!({
            "contract": CONTRACT,
            "command": "config",
            "ok": true,
            "action": "init",
            "file": file,
            "note": "edit bindings under the 'bindings' array; see docs/specs/secrets.md",
        }));
        return Ok(());
    }
    let loaded = load_config(options.config_dir.as_deref())?;
    let config = loaded.config;
    let mut infisical_json = Map::new();
    infisical_json.insert("domain".into(), json!(config.domain));
    if let Some(pid) = &config.project_id {
        infisical_json.insert("projectId".into(), json!(pid));
    }
    if let Some(te) = &config.token_env {
        infisical_json.insert("tokenEnv".into(), json!(te));
    }
    let bindings_json: Vec<Value> = config
        .bindings
        .iter()
        .map(|b| {
            let mut v = json!({ "name": b.name, "env": b.env, "ref": b.ref_ });
            if let Some(pid) = &b.project_id {
                v["projectId"] = json!(pid);
            }
            v
        })
        .collect();
    emit(&json!({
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
            .map(|b| json!({ "name": b.name, "error": b.error }))
            .collect::<Vec<_>>(),
        "warnings": loaded.warnings,
        "generated_at": now(),
    }));
    Ok(())
}

// --- entry -------------------------------------------------------------------------

const USAGE: &str = "rebuildup.secrets — herdr-plugins.secrets/v1 (ADR-0027)\n\
\n\
Usage:\n\
  secrets capability [--probe] [--infisical-bin <path>]\n\
  secrets resolve  --binding <name>... [--config-dir <dir>]\n\
  secrets run      --binding <name>... -- <cmd> [args...]\n\
  secrets inject   --binding <name>... --surface <workspace|tab|pane>\n\
                  [--workspace <id>] [--target-pane <id>]\n\
                  [--direction right|down] [--cwd <dir>]\n\
                  [--label <text>] [--focus] [--ratio <n>]\n\
  secrets config   [--init] [--config-dir <dir>]\n\
\n\
Common: --session <name> --socket <path> --timeout <ms>\n\
Secret values are never printed or persisted; resolve reports status only.\n";

pub fn run_cli(args: &[String]) -> i32 {
    let options = parse_args(args);
    let result: Result<(), SecretsError> = (|| {
        match options.command.as_str() {
            "capability" => cmd_capability(&options),
            "resolve" => cmd_resolve(&options),
            "run" => cmd_run(&options),
            "inject" => cmd_inject(&options),
            "config" => cmd_config(&options),
            "help" | "--help" | "-h" => {
                print!("{}", USAGE);
                Ok(())
            }
            other => usage_error(&format!("unknown command {}", json!(other))),
        }
    })();
    match result {
        Ok(()) => 0,
        Err(err) => {
            let kind = err.kind.clone();
            fail(&err.message, 1, kind.as_deref(), None);
        }
    }
}
