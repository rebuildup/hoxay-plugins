//! rebuildup.textgen CLI — text generation contract
//! (`herdr-plugins.textgen/v1`) for agents and external clients.
//! Single JSON document on stdout; diagnostics on stderr.
//! Exit 0 success, 1 handled error, 2 usage.
//!
//! Commands: capability / generate / git-context /
//! watch-next-prompt / config. Generation is strictly separated
//! from execution — the plugin returns validated candidate text;
//! adopting it (git, forge, composer) is the caller's job, and a
//! manual path always exists (Issue #107, ADR-0017/0018).

use std::io::{IsTerminal, Read, Write};

use serde_json::{json, Map, Value};

use hoxay_herdr_client::commands::CallOptions;

use crate::agent::SocketTransport;
use crate::agent::AgentTransport;
use crate::config::{
    config_file_path, load_config_with_warnings, normalize_config, parse_api_generator,
    redact_config, resolve_api_key, write_config_json,
};
use crate::generate::{generate, GenerateOptions};
use crate::gitcontext::{
    collect_git_context, is_git_task, resolve_git_plugin_root, GitContextResult, GIT_PLUGIN_ID,
};
use crate::input::{parse_input_json, validate_task_input};
use crate::model::{
    task_spec, tasks, PipelineError, TaskKind, TextgenError, CONTRACT, PLUGIN_ID,
    PLUGIN_VERSION,
};
use crate::providers::{AgentManifestEntry, KNOWN_AGENT_KINDS};
use crate::watch::{install_signal_handlers, watch_next_prompt, WatchDeps, WatchNextPromptOptions};

#[derive(Debug, Default)]
struct CliOptions {
    command: String,
    args: Vec<String>,
    session: Option<String>,
    socket_path: Option<String>,
    timeout_ms: Option<u64>,
    input_file: Option<String>,
    task: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    raw: bool,
    config_dir: Option<String>,
    cwd: Option<String>,
    git_pane: Option<String>,
    git_root: Option<String>,
    pane: Option<String>,
    once: bool,
    max_triggers: Option<u64>,
    debounce_ms: Option<u64>,
    read_lines: Option<u64>,
    allow_expensive: bool,
    /// In-process stdin payload (TUI bridge); behaves like piped
    /// stdin for `read_input_text`.
    stdin_text: Option<String>,
}

/// JS `Number(str)` → f64 (NaN when unparseable).
fn js_number(s: &str) -> f64 {
    // JS Number() trims whitespace and accepts "", "Infinity",
    // hex, etc. JSON-input flags only ever see decimal-ish text;
    // cover the common forms faithfully.
    let t = s.trim();
    if t.is_empty() {
        return f64::NAN;
    }
    if t.eq_ignore_ascii_case("infinity") || t == "+Infinity" {
        return f64::INFINITY;
    }
    if t.eq_ignore_ascii_case("-infinity") {
        return f64::NEG_INFINITY;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn parse_args(argv: &[String]) -> CliOptions {
    let mut iter = argv.iter();
    let command = iter.next().cloned().unwrap_or_else(|| "help".to_string());
    let args: Vec<String> = iter.cloned().collect();
    let mut options = CliOptions {
        command,
        ..Default::default()
    };
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        // `next()` in TS consumes the following arg unconditionally
        // (even when it looks like a flag).
        macro_rules! next {
            () => {{
                i += 1;
                args.get(i).cloned()
            }};
        }
        match arg.as_str() {
            "--session" => options.session = next!(),
            "--socket" => options.socket_path = next!(),
            "--timeout" => {
                if let Some(v) = next!() {
                    let n = js_number(&v);
                    if n.is_finite() && n > 0.0 {
                        options.timeout_ms = Some(n as u64);
                    }
                }
            }
            "--input" => options.input_file = next!(),
            "--task" => options.task = next!(),
            "--provider" => options.provider = next!(),
            "--model" => options.model = next!(),
            "--raw" => options.raw = true,
            "--config-dir" => options.config_dir = next!(),
            "--cwd" => options.cwd = next!(),
            "--git-pane" => options.git_pane = next!(),
            "--git-root" => options.git_root = next!(),
            "--pane" => options.pane = next!(),
            "--once" => options.once = true,
            "--allow-expensive" => options.allow_expensive = true,
            "--max-triggers" => {
                if let Some(v) = next!() {
                    let n = js_number(&v);
                    if n.is_finite() && n > 0.0 {
                        options.max_triggers = Some(n.floor() as u64);
                    }
                }
            }
            "--debounce-ms" => {
                if let Some(v) = next!() {
                    let n = js_number(&v);
                    if n.is_finite() && n >= 0.0 {
                        options.debounce_ms = Some(n.floor() as u64);
                    }
                }
            }
            "--read-lines" => {
                if let Some(v) = next!() {
                    let n = js_number(&v);
                    if n.is_finite() && n > 0.0 {
                        options.read_lines = Some(n.floor() as u64);
                    }
                }
            }
            _ => rest.push(arg.clone()),
        }
        i += 1;
    }
    options.args = rest;
    options
}

fn emit(payload: &Value) {
    // JSON.stringify(payload, null, 2) + "\n"
    let text = serde_json::to_string_pretty(payload).unwrap_or_default();
    println!("{text}");
}

fn emit_line(payload: &Value) {
    // JSON.stringify(payload) + "\n"
    let text = serde_json::to_string(payload).unwrap_or_default();
    println!("{text}");
}

/// Structured CLI failure — mirrors TS `fail()`: the error envelope
/// is printed to stderr and the process exits with `code`.
#[derive(Debug)]
pub struct CliFail {
    message: String,
    code: i32,
    kind: Option<String>,
    extra: Option<Map<String, Value>>,
}

impl CliFail {
    fn error(message: impl Into<String>) -> Self {
        CliFail {
            message: message.into(),
            code: 1,
            kind: None,
            extra: None,
        }
    }

}

type CliResult<T> = Result<T, CliFail>;

fn fail<T>(message: impl Into<String>, code: i32, kind: Option<&str>, extra: Option<Map<String, Value>>) -> CliResult<T> {
    let mut f = CliFail {
        message: message.into(),
        code,
        kind: kind.map(|s| s.to_string()),
        extra,
    };
    // `kind` only attaches when truthy in TS (`if (kind)`); empty
    // string is falsy there too.
    if f.kind.as_deref() == Some("") {
        f.kind = None;
    }
    Err(f)
}

fn usage_error<T>(message: impl Into<String>) -> CliResult<T> {
    fail(message, 2, None, None)
}

/// JS `new Date().toISOString()`.
fn now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let ms = now.as_millis() as i64;
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let dt = chrono::DateTime::from_timestamp(secs, 0).unwrap_or_default();
    format!("{}.{:03}Z", dt.format("%Y-%m-%dT%H:%M:%S"), millis)
}

fn call_options(options: &CliOptions) -> CallOptions {
    CallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: options.timeout_ms,
        mutation: false,
    }
}

/// herdr Socket transport; resolution failures are raw errors
/// (plain JS `Error` in TS → `{code:"error", message}`).
fn agent_transport(options: &CliOptions) -> CliResult<SocketTransport> {
    SocketTransport::new(&call_options(options)).map_err(CliFail::error)
}

/// Best-effort agent manifest list; None when herdr is unreachable.
fn fetch_manifests(transport: &SocketTransport) -> Option<Vec<AgentManifestEntry>> {
    let result = transport
        .call("server.agent_manifests", Value::Object(Map::new()))
        .ok()?;
    let manifests = result.get("manifests").and_then(|m| m.as_array())?;
    Some(manifests.iter().filter_map(AgentManifestEntry::from_value).collect())
}

// --- capability ---------------------------------------------------------------

fn cmd_capability(options: &CliOptions) -> CliResult<Value> {
    let (config, warnings) = load_config_with_warnings(options.config_dir.as_deref());
    let transport = agent_transport(options)?;
    let manifests = fetch_manifests(&transport);

    let manifest_by_kind: std::collections::HashMap<&str, &AgentManifestEntry> = manifests
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .map(|m| (m.agent.as_str(), m))
        .collect();
    let agent_providers: Vec<Value> = KNOWN_AGENT_KINDS
        .iter()
        .map(|kind| {
            let override_cfg = config.agent_providers.get(*kind);
            let manifest = manifest_by_kind.get(*kind).copied();
            let enabled = override_cfg.and_then(|o| o.enabled).unwrap_or(true);
            let mut entry = Map::new();
            entry.insert("id".into(), Value::String(format!("agent:{kind}")));
            entry.insert("path".into(), Value::String("agent".into()));
            entry.insert("kind".into(), Value::String((*kind).to_string()));
            entry.insert("enabled".into(), Value::Bool(enabled));
            entry.insert(
                "availability".into(),
                Value::String(match &manifests {
                    None => "unverified".to_string(),
                    Some(_) => {
                        if manifest.is_some() {
                            "manifest".to_string()
                        } else {
                            "not_in_manifests".to_string()
                        }
                    }
                }),
            );
            if let Some(m) = manifest {
                if let Some(Some(w)) = &m.warning {
                    if !w.is_empty() {
                        entry.insert("warning".into(), Value::String(w.clone()));
                    }
                }
            }
            if let Some(model) = override_cfg.and_then(|o| o.model.clone()) {
                entry.insert("model".into(), Value::String(model));
            }
            entry.insert(
                "cost_note".into(),
                Value::String(
                    "uses the provider's own subscription/CLI credentials via herdr".into(),
                ),
            );
            Value::Object(entry)
        })
        .collect();

    let api_providers: Vec<Value> = config
        .api_generators
        .iter()
        .map(|g| {
            let mut entry = Map::new();
            entry.insert("id".into(), Value::String(format!("api:{}", g.id)));
            entry.insert("path".into(), Value::String("api".into()));
            entry.insert("generator".into(), Value::String(g.id.clone()));
            entry.insert("kind".into(), Value::String(g.kind.as_str().to_string()));
            entry.insert("endpoint".into(), Value::String(g.endpoint.clone()));
            entry.insert(
                "model".into(),
                g.model.clone().map(Value::String).unwrap_or(Value::Null),
            );
            entry.insert("enabled".into(), Value::Bool(g.enabled));
            entry.insert(
                "credential_configured".into(),
                Value::Bool(g.enabled && resolve_api_key(g, options.config_dir.as_deref()).is_some()),
            );
            entry.insert(
                "cost_note".into(),
                Value::String("per-token API billing; opt-in only (ADR-0018)".into()),
            );
            Value::Object(entry)
        })
        .collect();

    let git_resolution = resolve_git_plugin_root(
        options
            .git_root
            .clone()
            .or_else(|| config.git_plugin_root.clone())
            .as_deref(),
    );

    let mut integrations_git = Map::new();
    match &git_resolution {
        crate::pluginroot::PluginRootResolution::Ok { root, via } => {
            integrations_git.insert("status".into(), Value::String("resolved".into()));
            integrations_git.insert("plugin_id".into(), Value::String(GIT_PLUGIN_ID.into()));
            integrations_git.insert(
                "plugin_root".into(),
                Value::String(root.to_string_lossy().to_string()),
            );
            integrations_git.insert("resolved_via".into(), Value::String((*via).to_string()));
            integrations_git.insert("contract".into(), Value::String("herdr-plugins.git/v1".into()));
            integrations_git.insert(
                "git_tasks".into(),
                Value::Array(
                    ["branch_name", "commit_message", "pr_content"]
                        .iter()
                        .map(|s| Value::String((*s).to_string()))
                        .collect(),
                ),
            );
        }
        crate::pluginroot::PluginRootResolution::Err { error } => {
            integrations_git.insert("status".into(), Value::String("unavailable".into()));
            integrations_git.insert("plugin_id".into(), Value::String(GIT_PLUGIN_ID.into()));
            integrations_git.insert("error".into(), Value::String(error.clone()));
        }
    }

    let task_values: Vec<Value> = tasks()
        .iter()
        .map(|t| {
            let mut entry = Map::new();
            entry.insert("kind".into(), Value::String(t.kind.as_str().to_string()));
            entry.insert("description".into(), Value::String(t.description.to_string()));
            entry.insert(
                "paths".into(),
                Value::Array(
                    t.paths
                        .iter()
                        .map(|p| Value::String(p.as_str().to_string()))
                        .collect(),
                ),
            );
            entry.insert(
                "input_fields".into(),
                Value::Array(
                    t.input_fields
                        .iter()
                        .map(|f| Value::String((*f).to_string()))
                        .collect(),
                ),
            );
            entry.insert(
                "required_input".into(),
                Value::Array(
                    t.required_input
                        .iter()
                        .map(|f| Value::String((*f).to_string()))
                        .collect(),
                ),
            );
            entry.insert("output".into(), Value::String(output_shape_str(&t.output).to_string()));
            entry.insert(
                "max_output_chars".into(),
                Value::from(t.max_output_chars as u64),
            );
            entry.insert(
                "requires_opt_in".into(),
                Value::Bool(t.requires_opt_in),
            );
            if t.requires_opt_in {
                entry.insert(
                    "opt_in".into(),
                    Value::String(
                        "guards.expensiveTaskOptIn in config.json or --allow-expensive; \
                         multi-step agent investigation bills like any agent turn"
                            .to_string(),
                    ),
                );
            }
            Value::Object(entry)
        })
        .collect();

    let mut guards = Map::new();
    guards.insert(
        "expensive_task_opt_in".into(),
        Value::Bool(config.guards.expensive_task_opt_in),
    );
    let mut quota_check = Map::new();
    quota_check.insert("enabled".into(), Value::Bool(config.guards.quota.enabled));
    quota_check.insert(
        "max_used_percent".into(),
        Value::from(config.guards.quota.max_used_percent),
    );
    quota_check.insert(
        "provider".into(),
        Value::String("rebuildup.usage quota (read-only, soft dependency)".into()),
    );
    guards.insert("quota_check".into(), Value::Object(quota_check));

    let mut providers = Map::new();
    providers.insert("agent".into(), Value::Array(agent_providers));
    providers.insert("api".into(), Value::Array(api_providers));
    let mut cli_provider = Map::new();
    cli_provider.insert("status".into(), Value::String("unsupported".into()));
    cli_provider.insert(
        "reason".into(),
        Value::String(
            "headless provider CLI subprocess rejected by ADR-0017 (bypasses herdr PTY authority)"
                .to_string(),
        ),
    );
    providers.insert("cli".into(), Value::Object(cli_provider));

    let mut integrations = Map::new();
    integrations.insert("git".into(), Value::Object(integrations_git));

    let mut credential_boundary = Map::new();
    credential_boundary.insert(
        "execution_path".into(),
        Value::String("docs/adr/0017-textgen-execution-path.md".into()),
    );
    credential_boundary.insert(
        "api_credentials".into(),
        Value::String("docs/adr/0018-textgen-api-credential-boundary.md".into()),
    );

    let mut root = Map::new();
    root.insert("contract".into(), Value::String(CONTRACT.into()));
    root.insert("command".into(), Value::String("capability".into()));
    root.insert("plugin".into(), Value::String(PLUGIN_ID.into()));
    root.insert("version".into(), Value::String(PLUGIN_VERSION.into()));
    root.insert("build".into(), hoxay_herdr_client::plugin_build_info!());
    root.insert("integrations".into(), Value::Object(integrations));
    root.insert(
        "credential_boundary".into(),
        Value::Object(credential_boundary),
    );
    root.insert("tasks".into(), Value::Array(task_values));
    root.insert("guards".into(), Value::Object(guards));
    root.insert("providers".into(), Value::Object(providers));
    root.insert(
        "agent_manifests".into(),
        Value::String(
            if manifests.is_some() {
                "queried".to_string()
            } else {
                "unreachable".to_string()
            },
        ),
    );
    root.insert("config".into(), redact_config(&config));
    root.insert(
        "config_warnings".into(),
        Value::Array(warnings.iter().map(|w| Value::String(w.clone())).collect()),
    );
    root.insert(
        "commands".into(),
        Value::Array(
            ["capability", "generate", "git-context", "watch-next-prompt", "config"]
                .iter()
                .map(|s| Value::String((*s).to_string()))
                .collect(),
        ),
    );
    root.insert(
        "mutation_commands".into(),
        Value::Array(
            [
                "generate",
                "watch-next-prompt",
                "config set-default-provider",
                "config set-default-model",
                "config add-api-generator",
                "config remove-api-generator",
            ]
            .iter()
            .map(|s| Value::String((*s).to_string()))
            .collect(),
        ),
    );
    // Additive per-command metadata (#263 shared policy,
    // docs/contracts/README.md). `config` bare is a settings read —
    // its mutating subcommands are keyed separately; `generate` calls
    // a provider API (cost per call → not idempotent);
    // `watch-next-prompt` is daemon-class and omits `idempotent`.
    let command_metadata = json!({
        "capability": {"kind": "read", "idempotent": true, "coalesce": true},
        "help": {"kind": "read", "idempotent": true, "coalesce": true},
        "git-context": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
        "config": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
        "generate": {"kind": "mutation", "idempotent": false},
        "watch-next-prompt": {"kind": "mutation"},
        "config set-default-provider": {"kind": "mutation", "idempotent": true},
        "config set-default-model": {"kind": "mutation", "idempotent": true},
        "config add-api-generator": {"kind": "mutation", "idempotent": true},
        "config remove-api-generator": {"kind": "mutation", "idempotent": true},
    });
    root.insert("command_metadata".into(), command_metadata);
    root.insert("generated_at".into(), Value::String(now()));
    Ok(Value::Object(root))
}

fn output_shape_str(shape: &crate::model::OutputShape) -> &'static str {
    match shape {
        crate::model::OutputShape::Text => "text",
        crate::model::OutputShape::TextList => "text_list",
        crate::model::OutputShape::PrContent => "pr_content",
    }
}

// --- generate ------------------------------------------------------------------

fn read_stdin() -> String {
    let mut buf = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

/// Read the --input payload source: FILE, '-' (stdin), or piped
/// stdin.
fn read_input_text(options: &CliOptions) -> CliResult<String> {
    if let Some(file) = &options.input_file {
        if file != "-" {
            return match std::fs::read_to_string(file) {
                Ok(t) => Ok(t),
                Err(e) => fail(
                    format!("cannot read --input file: {e}"),
                    1,
                    Some("bad_request"),
                    None,
                ),
            };
        }
    }
    if options.input_file.as_deref() == Some("-")
        || options.stdin_text.is_some()
        || !std::io::stdin().is_terminal()
    {
        if let Some(text) = &options.stdin_text {
            return Ok(text.clone());
        }
        return Ok(read_stdin());
    }
    Ok(String::new())
}

fn cmd_generate(options: &CliOptions) -> CliResult<CliOutput> {
    let task_str = options.task.as_deref().unwrap_or("");
    if task_str.is_empty() {
        return usage_error("generate requires --task <kind>");
    }
    let Some(task) = TaskKind::parse(task_str) else {
        let mut extra = Map::new();
        extra.insert(
            "known".into(),
            Value::Array(tasks().iter().map(|t| Value::String(t.kind.as_str().to_string())).collect()),
        );
        return fail(
            format!("unknown task kind: {task_str}"),
            2,
            Some("bad_request"),
            Some(extra),
        );
    };
    let spec = task_spec(task);
    let git_pane = options
        .git_pane
        .as_deref()
        .filter(|p| !p.is_empty())
        .map(|s| s.to_string());
    if git_pane.is_some() && !is_git_task(spec.kind) {
        return usage_error(format!(
            "--git-pane is only supported for git tasks (branch_name, commit_message, pr_content); got {}",
            spec.kind.as_str()
        ));
    }

    // Input: --input FILE | --input - | stdin (when piped) |
    // required error. With --git-pane the payload may be empty: the
    // git adapter supplies the task fields and explicit input only
    // overrides them.
    let input_text = read_input_text(options)?;
    let mut raw_input: Value = if input_text.trim().is_empty() && git_pane.is_some() {
        Value::Object(Map::new())
    } else {
        parse_input_json(&input_text, spec).map_err(textgen_error_to_cli)?
    };
    let (config, config_warnings) = load_config_with_warnings(options.config_dir.as_deref());

    // Git/forge context adapter (Issue #108): gather diff/commits/
    // conventions through the rebuildup.git plugin's read-only
    // git-v1 CLI. Explicit input fields win over collected ones;
    // collection is read-only and never mutates the repository or
    // the forge.
    let mut git_context: Option<(String, GitContextResult)> = None;
    if let Some(pane) = &git_pane {
        let explicit_root = options
            .git_root
            .clone()
            .or_else(|| config.git_plugin_root.clone());
        let resolution = resolve_git_plugin_root(explicit_root.as_deref());
        let git_root = match resolution {
            crate::pluginroot::PluginRootResolution::Ok { root, .. } => {
                root.to_string_lossy().to_string()
            }
            crate::pluginroot::PluginRootResolution::Err { error } => {
                return fail(error, 1, Some("git_unavailable"), None);
            }
        };
        let collected = collect_git_context(&crate::gitcontext::GitContextOptions {
            task: spec.kind,
            pane: pane.clone(),
            git_root,
            diff_max_bytes: None,
            session: options.session.clone(),
            socket_path: options.socket_path.clone(),
            timeout_ms: options.timeout_ms,
        })
        .map_err(pipeline_to_cli)?;
        git_context = Some((pane.clone(), collected));
        // Merge: collected fields first, explicit non-null input
        // overrides.
        let mut merged = git_context.as_ref().unwrap().1.input.clone();
        if let Value::Object(input_obj) = &raw_input {
            for (key, value) in input_obj {
                if !value.is_null() {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
        raw_input = Value::Object(merged);
    }

    validate_task_input(spec, &raw_input, config.limits)
        .map_err(textgen_error_to_cli)?;

    // Agent manifests improve default provider choice when herdr
    // is up.
    let transport = agent_transport(options)?;
    let manifests = fetch_manifests(&transport);

    let cwd = options.cwd.clone().or_else(|| {
        git_context
            .as_ref()
            .and_then(|(_, r)| r.repo_root.clone())
    });

    let mut result = generate(&GenerateOptions {
        task,
        input: raw_input,
        provider: options.provider.clone(),
        model: options.model.clone(),
        config: &config,
        agent_transport: Some(&transport),
        fetch: None,
        manifests: manifests.as_deref(),
        cwd,
        agent_name: None,
        config_dir: options.config_dir.clone(),
        timeout_ms: options.timeout_ms,
        allow_expensive: options.allow_expensive,
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
    })
    .map_err(pipeline_to_cli)?;

    result.warnings.extend(config_warnings.iter().cloned());
    if let Some((_, gc)) = &git_context {
        result.warnings.extend(gc.warnings.iter().cloned());
    }

    if options.raw {
        return match &result.result {
            crate::model::GenerationResult::Text(s) => {
                Ok(CliOutput::Raw(format!("{s}\n")))
            }
            other => Ok(CliOutput::Raw(format!(
                "{}\n",
                serde_json::to_string(&other.to_value()).unwrap_or_default()
            ))),
        };
    }

    let mut payload = result.to_value();
    if let Some((pane, gc)) = &git_context {
        if let Value::Object(obj) = &mut payload {
            let mut git_ctx = Map::new();
            git_ctx.insert("pane_id".into(), Value::String(pane.clone()));
            git_ctx.insert(
                "repo_root".into(),
                gc.repo_root.clone().map(Value::String).unwrap_or(Value::Null),
            );
            git_ctx.insert(
                "branch".into(),
                gc.branch.clone().map(Value::String).unwrap_or(Value::Null),
            );
            git_ctx.insert(
                "sources".into(),
                Value::Array(gc.sources.iter().map(|s| Value::String(s.clone())).collect()),
            );
            obj.insert("git_context".into(), Value::Object(git_ctx));
        }
    }
    Ok(CliOutput::Json(payload))
}

// --- git-context -----------------------------------------------------------------

fn cmd_git_context(options: &CliOptions) -> CliResult<CliOutput> {
    let task_str = options.task.as_deref().unwrap_or("");
    if task_str.is_empty() {
        return usage_error("git-context requires --task <kind>");
    }
    let Some(task) = TaskKind::parse(task_str) else {
        let mut extra = Map::new();
        extra.insert(
            "known".into(),
            Value::Array(tasks().iter().map(|t| Value::String(t.kind.as_str().to_string())).collect()),
        );
        return fail(
            format!("unknown task kind: {task_str}"),
            2,
            Some("bad_request"),
            Some(extra),
        );
    };
    let spec = task_spec(task);
    if !is_git_task(spec.kind) {
        return usage_error(format!(
            "git-context only supports git tasks (branch_name, commit_message, pr_content); got {}",
            spec.kind.as_str()
        ));
    }
    let pane = options.git_pane.as_deref().unwrap_or("");
    if pane.is_empty() {
        return usage_error("git-context requires --git-pane <pane_id>");
    }
    let (config, _warnings) = load_config_with_warnings(options.config_dir.as_deref());
    let explicit_root = options
        .git_root
        .clone()
        .or_else(|| config.git_plugin_root.clone());
    let resolution = resolve_git_plugin_root(explicit_root.as_deref());
    let (git_root, resolved_via) = match resolution {
        crate::pluginroot::PluginRootResolution::Ok { root, via } => {
            (root.to_string_lossy().to_string(), via.to_string())
        }
        crate::pluginroot::PluginRootResolution::Err { error } => {
            return fail(error, 1, Some("git_unavailable"), None);
        }
    };
    let collected = collect_git_context(&crate::gitcontext::GitContextOptions {
        task: spec.kind,
        pane: pane.to_string(),
        git_root: git_root.clone(),
        diff_max_bytes: None,
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: options.timeout_ms,
    })
    .map_err(pipeline_to_cli)?;

    let mut root = Map::new();
    root.insert("contract".into(), Value::String(CONTRACT.into()));
    root.insert("command".into(), Value::String("git-context".into()));
    root.insert("ok".into(), Value::Bool(true));
    root.insert("task".into(), Value::String(spec.kind.as_str().to_string()));
    root.insert("pane_id".into(), Value::String(pane.to_string()));
    let mut git_plugin = Map::new();
    git_plugin.insert("plugin_id".into(), Value::String(GIT_PLUGIN_ID.into()));
    git_plugin.insert("plugin_root".into(), Value::String(git_root.clone()));
    git_plugin.insert("resolved_via".into(), Value::String(resolved_via));
    root.insert("git_plugin".into(), Value::Object(git_plugin));
    root.insert(
        "repo_root".into(),
        collected.repo_root.clone().map(Value::String).unwrap_or(Value::Null),
    );
    root.insert(
        "branch".into(),
        collected.branch.clone().map(Value::String).unwrap_or(Value::Null),
    );
    root.insert("input".into(), Value::Object(collected.input.clone()));
    root.insert(
        "sources".into(),
        Value::Array(collected.sources.iter().map(|s| Value::String(s.clone())).collect()),
    );
    root.insert(
        "warnings".into(),
        Value::Array(collected.warnings.iter().map(|w| Value::String(w.clone())).collect()),
    );
    root.insert("generated_at".into(), Value::String(now()));
    Ok(CliOutput::Json(Value::Object(root)))
}

// --- watch-next-prompt -----------------------------------------------------------

///
/// Long-running next-prompt watcher (Issue #109). Subscribes to
/// `pane.agent_status_changed` for `--pane` and generates a
/// `next_prompt` candidate on each observed `working → idle|done`
/// transition — through the same agent-pane path as `generate`.
/// stdout is JSONL; stops on SIGINT/SIGTERM, stream end, --once, or
/// --max-triggers.
fn cmd_watch_next_prompt(options: &CliOptions) -> CliResult<()> {
    let pane_id = options.pane.as_deref().unwrap_or("");
    if pane_id.is_empty() {
        return usage_error("watch-next-prompt requires --pane <pane_id>");
    }
    let (config, config_warnings) = load_config_with_warnings(options.config_dir.as_deref());
    for w in &config_warnings {
        emit_line(&{
            let mut m = Map::new();
            m.insert("contract".into(), Value::String(CONTRACT.into()));
            m.insert("type".into(), Value::String("watch.warning".into()));
            m.insert("warning".into(), Value::String(w.clone()));
            Value::Object(m)
        });
    }

    // Optional static input overrides the per-trigger pane read.
    let mut static_input: Option<Value> = None;
    let input_text = read_input_text(options)?;
    if !input_text.trim().is_empty() {
        let spec = task_spec(TaskKind::NextPrompt);
        static_input = Some(parse_input_json(&input_text, spec).map_err(textgen_error_to_cli)?);
    }

    let transport = agent_transport(options)?;
    let manifests = fetch_manifests(&transport);
    let call = call_options(options);
    // TS `subscribeAgentEvents` resolves the target synchronously via
    // `socketFor` — resolution errors are immediate CLI failures,
    // while subscription ack errors surface later as a `watch.error`
    // event inside `watchNextPrompt`. Resolve eagerly here, then
    // defer subscribe failures into the same emit path.
    hoxay_herdr_client::target::resolve_target(
        &hoxay_herdr_client::target::ResolveTargetOptions {
            session: call.session.clone(),
            socket_path: call.socket_path.clone(),
            mutation: call.mutation,
        },
    )
    .map_err(|e| CliFail::error(e.message.clone()))?;
    let subscribe_result = hoxay_herdr_client::commands::subscribe_agent_events(&call);

    install_signal_handlers();

    emit_line(&{
        let mut m = Map::new();
        m.insert("contract".into(), Value::String(CONTRACT.into()));
        m.insert("type".into(), Value::String("watch.started".into()));
        m.insert("pane_id".into(), Value::String(pane_id.to_string()));
        m.insert("at".into(), Value::String(now()));
        Value::Object(m)
    });

    let source = match subscribe_result {
        Ok(source) => source,
        Err(err) => {
            emit_line(&{
                let mut m = Map::new();
                m.insert("contract".into(), Value::String(CONTRACT.into()));
                m.insert("type".into(), Value::String("watch.error".into()));
                m.insert("error".into(), Value::String(command_error_message(&err)));
                Value::Object(m)
            });
            emit_line(&{
                let mut m = Map::new();
                m.insert("contract".into(), Value::String(CONTRACT.into()));
                m.insert("type".into(), Value::String("watch.stopped".into()));
                m.insert("pane_id".into(), Value::String(pane_id.to_string()));
                m.insert("triggers".into(), Value::from(0));
                m.insert("generated".into(), Value::from(0));
                m.insert("errors".into(), Value::from(0));
                m.insert("skipped".into(), Value::from(0));
                m.insert("stopped".into(), Value::String("stream_end".into()));
                m.insert("at".into(), Value::String(now()));
                Value::Object(m)
            });
            return Ok(());
        }
    };

    let manifests_ref = manifests.as_deref();

    let gen_transport = &transport;
    let gen_manifests = manifests_ref;
    let gen_session = options.session.clone();
    let gen_socket = options.socket_path.clone();
    let generate_fn = move |gen_options: &GenerateOptions| {
        // The watch supplies task/input/etc.; the CLI layer pins
        // transport + manifests + session/socket like the TS wrapper.
        let mut merged = GenerateOptions {
            task: gen_options.task,
            input: gen_options.input.clone(),
            provider: gen_options.provider.clone(),
            model: gen_options.model.clone(),
            config: gen_options.config,
            agent_transport: Some(gen_transport),
            fetch: None,
            manifests: gen_manifests,
            cwd: gen_options.cwd.clone(),
            agent_name: None,
            config_dir: None,
            timeout_ms: gen_options.timeout_ms,
            allow_expensive: gen_options.allow_expensive,
            session: gen_session.clone(),
            socket_path: gen_socket.clone(),
        };
        let _ = &mut merged;
        generate(&merged)
    };

    let report_transport = &transport;
    let report_call = call.clone();
    let report_fn = move |pane: &str, tokens: &Map<String, Value>| -> Result<(), PipelineError> {
        // tokens: Record<string, string|null> → BTreeMap<String,
        // Option<String>>
        let mut btokens = std::collections::BTreeMap::new();
        for (k, v) in tokens {
            btokens.insert(
                k.clone(),
                v.as_str().map(|s| s.to_string()),
            );
        }
        let mut opts = report_call.clone();
        opts.mutation = true;
        hoxay_herdr_client::commands::report_pane_metadata_as(
            pane,
            &btokens,
            PLUGIN_ID,
            None,
            &opts,
        )
        .map(|_| ())
        .map_err(|e| PipelineError::Raw(command_error_message(&e)))
    };
    let _ = report_transport;

    let emit_fn = |line: &Value| emit_line(line);
    let now_fn = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    };

    let watch_options = WatchNextPromptOptions {
        pane_id: pane_id.to_string(),
        config: &config,
        provider: options.provider.clone(),
        model: options.model.clone(),
        timeout_ms: options.timeout_ms,
        manifests: manifests_ref,
        allow_expensive: options.allow_expensive,
        input: static_input,
        read_lines: options.read_lines,
        debounce_ms: options.debounce_ms,
        max_triggers: options.max_triggers,
        once: options.once,
        cwd: options.cwd.clone(),
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
    };

    let deps = WatchDeps {
        transport: &transport,
        generate: &generate_fn,
        report_metadata: Some(&report_fn),
        emit: &emit_fn,
        read_context: None,
        now: &now_fn,
    };

    let summary = watch_next_prompt(&source, &watch_options, &deps);

    emit_line(&{
        let mut m = Map::new();
        m.insert("contract".into(), Value::String(CONTRACT.into()));
        m.insert("type".into(), Value::String("watch.stopped".into()));
        m.insert("pane_id".into(), Value::String(summary.pane_id.clone()));
        m.insert("triggers".into(), Value::from(summary.triggers));
        m.insert("generated".into(), Value::from(summary.generated));
        m.insert("errors".into(), Value::from(summary.errors));
        m.insert("skipped".into(), Value::from(summary.skipped));
        m.insert("stopped".into(), Value::String(summary.stopped.to_string()));
        m.insert("at".into(), Value::String(now()));
        Value::Object(m)
    });
    Ok(())
}

// --- config --------------------------------------------------------------------

fn read_raw_config(config_dir: Option<&str>) -> Value {
    let path = config_file_path(config_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(v) if v.is_object() => v,
            _ => Value::Object(Map::new()),
        },
        Err(_) => Value::Object(Map::new()),
    }
}

fn config_subcommand(options: &CliOptions) -> CliResult<CliOutput> {
    let sub = options.args.first().map(|s| s.as_str()).unwrap_or("");
    let rest = &options.args[1.min(options.args.len())..];
    match sub {
        "show" => {
            let (config, warnings) = load_config_with_warnings(options.config_dir.as_deref());
            let mut root = Map::new();
            root.insert("contract".into(), Value::String(CONTRACT.into()));
            root.insert("command".into(), Value::String("config show".into()));
            root.insert("config".into(), redact_config(&config));
            root.insert(
                "config_file".into(),
                Value::String(config_file_path(options.config_dir.as_deref()).to_string_lossy().to_string()),
            );
            root.insert(
                "config_warnings".into(),
                Value::Array(warnings.iter().map(|w| Value::String(w.clone())).collect()),
            );
            root.insert("generated_at".into(), Value::String(now()));
            Ok(CliOutput::Json(Value::Object(root)))
        }
        "set-default-provider" | "set-default-model" => {
            let value = rest.first().map(|s| s.as_str()).unwrap_or("");
            if value.is_empty() {
                return usage_error(format!("{sub} requires a value"));
            }
            let mut raw = read_raw_config(options.config_dir.as_deref());
            let key = if sub == "set-default-provider" {
                "defaultProvider"
            } else {
                "defaultModel"
            };
            if let Value::Object(obj) = &mut raw {
                obj.insert(key.to_string(), Value::String(value.to_string()));
            }
            write_config_json(options.config_dir.as_deref(), &raw).map_err(textgen_error_to_cli)?;
            let mut root = Map::new();
            root.insert("contract".into(), Value::String(CONTRACT.into()));
            root.insert("command".into(), Value::String(format!("config {sub}")));
            root.insert("ok".into(), Value::Bool(true));
            root.insert("key".into(), Value::String(key.to_string()));
            root.insert("value".into(), Value::String(value.to_string()));
            root.insert(
                "config_file".into(),
                Value::String(config_file_path(options.config_dir.as_deref()).to_string_lossy().to_string()),
            );
            Ok(CliOutput::Json(Value::Object(root)))
        }
        "add-api-generator" => {
            // Flags: --id --kind --endpoint --model --key-env
            // --enable --max-tokens
            let mut kv: std::collections::HashMap<String, String> = std::collections::HashMap::new();
            let mut enable = false;
            let mut i = 0;
            while i < rest.len() {
                let arg = &rest[i];
                if arg == "--enable" {
                    enable = true;
                    i += 1;
                    continue;
                }
                if let Some(stripped) = arg.strip_prefix("--") {
                    i += 1;
                    let v = rest.get(i).cloned().unwrap_or_default();
                    kv.insert(stripped.to_string(), v);
                }
                i += 1;
            }
            let mut entry = Map::new();
            entry.insert(
                "id".into(),
                kv.get("id").map(|s| Value::String(s.clone())).unwrap_or(Value::Null),
            );
            entry.insert(
                "kind".into(),
                kv.get("kind").map(|s| Value::String(s.clone())).unwrap_or(Value::Null),
            );
            entry.insert(
                "endpoint".into(),
                kv.get("endpoint").map(|s| Value::String(s.clone())).unwrap_or(Value::Null),
            );
            entry.insert("enabled".into(), Value::Bool(enable));
            if let Some(m) = kv.get("model") {
                entry.insert("model".into(), Value::String(m.clone()));
            }
            if let Some(k) = kv.get("key-env") {
                entry.insert("keyEnv".into(), Value::String(k.clone()));
            }
            if let Some(mt) = kv.get("max-tokens") {
                let n = js_number(mt);
                // JS Number() → NaN serializes as null in JSON.
                entry.insert(
                    "maxTokens".into(),
                    if n.is_finite() {
                        crate::input::js_num_value(n)
                    } else {
                        Value::Null
                    },
                );
            }
            let parsed = parse_api_generator(&Value::Object(entry.clone()));
            let Some(parsed) = parsed else {
                return fail(
                    "invalid api generator entry: need --id, --kind (openai|anthropic|openai-compatible), --endpoint; --enable opts in",
                    2,
                    None,
                    None,
                );
            };
            let mut raw = read_raw_config(options.config_dir.as_deref());
            let list_value = raw
                .as_object()
                .and_then(|o| o.get("apiGenerators"))
                .cloned()
                .unwrap_or(Value::Null);
            let mut list = list_value.as_array().cloned().unwrap_or_default();
            let idx = list.iter().position(|e| {
                e.as_object()
                    .and_then(|o| o.get("id"))
                    .and_then(|i| i.as_str())
                    == Some(parsed.id.as_str())
            });
            let entry_value = Value::Object(entry);
            match idx {
                Some(i) => list[i] = entry_value,
                None => list.push(entry_value),
            }
            if let Value::Object(obj) = &mut raw {
                obj.insert("apiGenerators".into(), Value::Array(list));
            }
            write_config_json(options.config_dir.as_deref(), &raw).map_err(textgen_error_to_cli)?;
            let (normalized, _w) = normalize_config(Some(&raw));
            let redacted = redact_config(&normalized);
            let generator = redacted
                .get("apiGenerators")
                .and_then(|g| g.as_array())
                .and_then(|arr| {
                    arr.iter().find(|g| {
                        g.as_object()
                            .and_then(|o| o.get("id"))
                            .and_then(|i| i.as_str())
                            == Some(parsed.id.as_str())
                    })
                    .cloned()
                });
            let mut root = Map::new();
            root.insert("contract".into(), Value::String(CONTRACT.into()));
            root.insert(
                "command".into(),
                Value::String("config add-api-generator".into()),
            );
            root.insert("ok".into(), Value::Bool(true));
            root.insert(
                "generator".into(),
                generator.unwrap_or(Value::Null),
            );
            root.insert(
                "note".into(),
                Value::String(if enable {
                    "generator enabled — API calls will be billed per token".into()
                } else {
                    "generator stored DISABLED; re-run with --enable to opt in (ADR-0018)".into()
                }),
            );
            root.insert(
                "config_file".into(),
                Value::String(config_file_path(options.config_dir.as_deref()).to_string_lossy().to_string()),
            );
            Ok(CliOutput::Json(Value::Object(root)))
        }
        "remove-api-generator" => {
            let id = rest.first().map(|s| s.as_str()).unwrap_or("");
            if id.is_empty() {
                return usage_error("remove-api-generator requires an id");
            }
            let mut raw = read_raw_config(options.config_dir.as_deref());
            let list = raw
                .as_object()
                .and_then(|o| o.get("apiGenerators"))
                .and_then(|l| l.as_array())
                .cloned()
                .unwrap_or_default();
            let filtered: Vec<Value> = list
                .into_iter()
                .filter(|e| {
                    !(e.as_object()
                        .and_then(|o| o.get("id"))
                        .and_then(|i| i.as_str())
                        == Some(id))
                })
                .collect();
            if let Value::Object(obj) = &mut raw {
                obj.insert("apiGenerators".into(), Value::Array(filtered));
            }
            write_config_json(options.config_dir.as_deref(), &raw).map_err(textgen_error_to_cli)?;
            let mut root = Map::new();
            root.insert("contract".into(), Value::String(CONTRACT.into()));
            root.insert(
                "command".into(),
                Value::String("config remove-api-generator".into()),
            );
            root.insert("ok".into(), Value::Bool(true));
            root.insert("removed".into(), Value::String(id.to_string()));
            root.insert(
                "config_file".into(),
                Value::String(config_file_path(options.config_dir.as_deref()).to_string_lossy().to_string()),
            );
            Ok(CliOutput::Json(Value::Object(root)))
        }
        _ => usage_error(
            "config requires a subcommand: show | set-default-provider <id> | set-default-model <m> | add-api-generator ... | remove-api-generator <id>",
        ),
    }
}

// --- entry ---------------------------------------------------------------------

/// Map a pipeline error to the CLI failure envelope. Structured
/// TextgenErrors keep kind/details; raw transport errors surface as
/// `{code:"error", message}` only.
fn pipeline_to_cli(err: PipelineError) -> CliFail {
    match err {
        PipelineError::Textgen(e) => {
            let TextgenError {
                code,
                kind,
                message,
                details,
            } = e;
            let mut extra = Map::new();
            extra.insert("code".into(), Value::String(code));
            // details spread into the error object (TS
            // `{code, ...details}`); details keys overwrite on
            // collision, matching Object.assign.
            for (k, v) in details {
                extra.insert(k, v);
            }
            CliFail {
                message,
                code: 1,
                kind: Some(kind),
                extra: Some(extra),
            }
        }
        PipelineError::Raw(m) => CliFail::error(m),
    }
}

fn textgen_error_to_cli(e: TextgenError) -> CliFail {
    pipeline_to_cli(PipelineError::Textgen(e))
}

fn print_fail(fail: &CliFail) {
    let mut error = Map::new();
    error.insert(
        "code".into(),
        Value::String(if fail.code == 2 { "usage" } else { "error" }.to_string()),
    );
    error.insert("message".into(), Value::String(fail.message.clone()));
    if let Some(kind) = &fail.kind {
        error.insert("kind".into(), Value::String(kind.clone()));
    }
    if let Some(extra) = &fail.extra {
        for (k, v) in extra {
            error.insert(k.clone(), v.clone());
        }
    }
    let mut root = Map::new();
    root.insert("contract".into(), Value::String(CONTRACT.into()));
    root.insert("ok".into(), Value::Bool(false));
    root.insert("error".into(), Value::Object(error));
    let text = serde_json::to_string(&Value::Object(root)).unwrap_or_default();
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// CLI output: a JSON payload document, or raw text for `--raw`.
pub enum CliOutput {
    Json(Value),
    Raw(String),
}

fn run_cli_inner(args: &[String], stdin_text: Option<String>) -> CliResult<CliOutput> {
    let mut options = parse_args(args);
    options.stdin_text = stdin_text;
    match options.command.as_str() {
        "capability" => cmd_capability(&options).map(CliOutput::Json),
        "generate" => cmd_generate(&options),
        "git-context" => cmd_git_context(&options),
        "watch-next-prompt" => {
            cmd_watch_next_prompt(&options)?;
            Ok(CliOutput::Json(Value::Null))
        }
        "config" => config_subcommand(&options),
        "help" | "--help" | "-h" => {
            let task_kinds: Vec<String> =
                tasks().iter().map(|t| t.kind.as_str().to_string()).collect();
            print!(
                "rebuildup.textgen — herdr-plugins.textgen/v1\n\
                 \x20 capability\n\
                 \x20 generate --task <kind> [--provider <id>] [--model <m>] [--input <file|->] [--raw]\n\
                 \x20         [--git-pane <pane>] [--git-root <dir>] [--cwd DIR] [--allow-expensive]\n\
                 \x20 git-context --task <kind> --git-pane <pane> [--git-root <dir>]\n\
                 \x20 watch-next-prompt --pane <pane> [--once] [--max-triggers N] [--debounce-ms MS]\n\
                 \x20         [--input <file|->] [--provider <id>] [--model <m>] [--allow-expensive]\n\
                 \x20 config show | set-default-provider | set-default-model | add-api-generator | remove-api-generator\n\
                 tasks: {}\n",
                task_kinds.join(", ")
            );
            Ok(CliOutput::Json(Value::Null))
        }
        other => usage_error(format!("unknown command: {other}")),
    }
}

/// In-process CLI entry for the TUI bridge: same argv parsing and
/// command dispatch as the process entry, returning the payload
/// instead of printing it. `stdin_text` plays the role of piped
/// stdin (the TS TUI feeds the child's stdin the same way).
pub fn run_args(args: &[String], stdin_text: Option<String>) -> Result<CliOutput, CliFail> {
    run_cli_inner(args, stdin_text)
}

/// TS `err.message` equivalent for `CommandError`: target-resolution
/// failures carry the bare message (the code travels separately);
/// client errors keep their `code: message` display.
fn command_error_message(e: &hoxay_herdr_client::commands::CommandError) -> String {
    match e {
        hoxay_herdr_client::commands::CommandError::Target(t) => t.message.clone(),
        hoxay_herdr_client::commands::CommandError::Client(c) => c.to_string(),
    }
}

/// One-line error text for the TUI status line (TS `errorLine`):
/// `kind: message`, where kind is the envelope's `kind` or `code`.
pub fn cli_error_line(fail: &CliFail) -> String {
    let kind = fail
        .kind
        .clone()
        .or_else(|| fail.extra.as_ref().and_then(|e| e.get("code")).and_then(|c| c.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| if fail.code == 2 { "usage".to_string() } else { "error".to_string() });
    format!("{kind}: {}", fail.message)
}

/// CLI entry — returns the process exit code.
pub fn run_cli(args: &[String]) -> i32 {
    match run_cli_inner(args, None) {
        Ok(CliOutput::Json(v)) if !v.is_null() => {
            emit(&v);
            0
        }
        Ok(CliOutput::Raw(text)) => {
            print!("{text}");
            0
        }
        Ok(CliOutput::Json(_)) => 0,
        Err(f) => {
            print_fail(&f);
            f.code
        }
    }
}
