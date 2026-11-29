//! Generation orchestration for rebuildup.textgen — native Rust
//! port of `generate.ts`.
//!
//! Pipeline: task lookup → input validation + secret guard →
//! provider resolution → prompt build → path execution (agent pane
//! / API) → output validation → typed result. Generation is
//! strictly separated from execution: callers adopt or discard the
//! result; nothing here touches git, forge, or the agent being
//! described.

use serde_json::Value;

use crate::agent::{execute_agent_prompt, AgentTransport};
use crate::api::{execute_api_prompt, HttpFetch, UreqFetch};
use crate::config::TextgenConfig;
use crate::guards::{check_generation_guards, GuardOptions};
use crate::input::validate_task_input;
use crate::model::{
    task_spec, GenerationPath, GenerationResult, PipelineError, PipelineResult, TaskKind,
    TextgenError, CONTRACT,
};
use crate::output::validate_generated_output;
use crate::prompts::build_prompt;
use crate::providers::{resolve_provider, AgentManifestEntry};
use indexmap::IndexMap;
use std::time::Instant;

pub struct GenerateOptions<'a> {
    pub task: TaskKind,
    /// Raw JSON input object (already parsed).
    pub input: Value,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub config: &'a TextgenConfig,
    /// Injectable herdr transport (agent path); None → the CLI
    /// builds a SocketTransport before calling.
    pub agent_transport: Option<&'a dyn AgentTransport>,
    /// Injectable fetch (api path); tests stub this.
    pub fetch: Option<&'a dyn HttpFetch>,
    /// herdr agent manifests for provider resolution hints.
    pub manifests: Option<&'a [AgentManifestEntry]>,
    /// cwd forwarded to the agent workspace.
    pub cwd: Option<String>,
    pub agent_name: Option<String>,
    pub config_dir: Option<String>,
    /// Per-call timeout override (ms) for the provider wait/request.
    pub timeout_ms: Option<u64>,
    /// Per-call opt-in for `requiresOptIn` tasks.
    pub allow_expensive: bool,
    /// Session/socket routing for the default quota probe.
    pub session: Option<String>,
    pub socket_path: Option<String>,
}

#[derive(Debug)]
pub struct GenerateSuccess {
    pub task: TaskKind,
    pub provider: String,
    pub path: GenerationPath,
    /// Resolved model, or None (emitted as `null`).
    pub model: Option<String>,
    pub result: GenerationResult,
    pub elapsed_ms: u64,
    pub warnings: Vec<String>,
}

impl GenerateSuccess {
    /// Serialize to the `generate` command payload (the `ok:true`
    /// envelope fields are added by the CLI layer).
    pub fn to_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("contract".into(), Value::String(CONTRACT.to_string()));
        obj.insert("command".into(), Value::String("generate".into()));
        obj.insert("ok".into(), Value::Bool(true));
        obj.insert("task".into(), Value::String(self.task.as_str().to_string()));
        obj.insert("provider".into(), Value::String(self.provider.clone()));
        obj.insert("path".into(), Value::String(self.path.as_str().to_string()));
        obj.insert(
            "model".into(),
            self.model
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        obj.insert("result".into(), self.result.to_value());
        obj.insert("elapsed_ms".into(), Value::from(self.elapsed_ms));
        obj.insert(
            "warnings".into(),
            Value::Array(
                self.warnings
                    .iter()
                    .map(|w| Value::String(w.clone()))
                    .collect(),
            ),
        );
        Value::Object(obj)
    }
}

/// JS `Date.now().toString(36)` — epoch millis in base36, used for
/// the default agent name suffix.
fn js_base36_epoch_millis() -> String {
    let mut n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if n == 0 {
        return "0".to_string();
    }
    let mut digits = Vec::new();
    while n > 0 {
        let d = (n % 36) as u8;
        digits.push(if d < 10 {
            (b'0' + d) as char
        } else {
            (b'a' + d - 10) as char
        });
        n /= 36;
    }
    digits.iter().rev().collect()
}

fn input_candidates_count(input: &IndexMap<String, Value>, spec: &crate::model::TaskSpec) -> u64 {
    match input.get("candidates") {
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(f64::NAN);
            if v.is_finite() {
                // Math.min(maxListItems, Math.max(1, Math.floor(v)))
                let floored = v.floor();
                let clamped = floored.max(1.0).min(spec.max_list_items as f64);
                clamped as u64
            } else {
                3
            }
        }
        _ => 3,
    }
}

///
/// Run the full generation pipeline. Errors propagate as
/// PipelineError — structured TextgenErrors map to the typed error
/// envelope, Raw errors to `{code:"error", message}`.
pub fn generate(options: &GenerateOptions) -> PipelineResult<GenerateSuccess> {
    let spec = task_spec(options.task);
    let started = Instant::now();
    let mut warnings: Vec<String> = Vec::new();

    let input = validate_task_input(spec, &options.input, options.config.limits.clone())?;
    let requested_candidates = input_candidates_count(&input, spec);

    let provider = resolve_provider(
        spec,
        options.provider.as_deref(),
        options.model.as_deref(),
        options.config,
        options.manifests,
    )?;

    // Cheap pre-execution guards: expensive-task opt-in,
    // agent-kind availability vs herdr manifests, optional
    // usage-quota probe. All run before any pane is spawned.
    let guard = check_generation_guards(&GuardOptions {
        spec,
        provider: &provider,
        config: options.config,
        manifests: options.manifests,
        allow_expensive: options.allow_expensive,
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
    })?;
    warnings.extend(guard);

    // Model resolution: explicit --model > provider default >
    // config default.
    let model: Option<String> = options
        .model
        .clone()
        .or_else(|| {
            if provider.path == GenerationPath::Api {
                provider.api.as_ref().and_then(|a| a.model.clone())
            } else {
                None
            }
        })
        .or_else(|| provider.model.clone())
        .or_else(|| options.config.default_model.clone());

    let prompt = build_prompt(
        spec,
        &input,
        provider.path == GenerationPath::Agent,
    );

    let raw_text: String;
    if provider.path == GenerationPath::Agent {
        let transport = match options.agent_transport {
            Some(t) => t,
            None => {
                return Err(PipelineError::Textgen(TextgenError::simple(
                    "agent_transport_missing",
                    "internal",
                    "agent path requires an agent transport",
                )));
            }
        };
        let kind = match &provider.agent_kind {
            Some(k) if !k.is_empty() => k.clone(),
            _ => {
                return Err(PipelineError::Textgen(TextgenError::simple(
                    "provider_unknown",
                    "internal",
                    "agent provider has no kind",
                )));
            }
        };
        // herdr agent names: lowercase letters/digits/'-'/'_', 1-32
        // chars.
        let agent_name = options.agent_name.clone().unwrap_or_else(|| {
            format!(
                "textgen-{}-{}",
                spec.kind.as_str().replace('_', "-"),
                js_base36_epoch_millis()
            )
            .chars()
            .take(32)
            .collect()
        });
        let cwd = options.cwd.clone().or_else(|| {
            input
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        });
        let agent_only =
            spec.paths.len() == 1 && spec.paths[0] == GenerationPath::Agent;
        let prompt_timeout_ms = options.timeout_ms.unwrap_or(if agent_only {
            spec.default_timeout_ms
        } else {
            options.config.agent_prompt_timeout_ms
        });
        let exec = execute_agent_prompt(
            transport,
            &crate::agent::AgentExecParams {
                kind,
                name: agent_name,
                args: provider.agent_args.clone(),
                prompt,
                startup_timeout_ms: options.config.agent_startup_timeout_ms,
                prompt_timeout_ms,
                read_lines: options.config.agent_read_lines,
                cwd,
                label: Some(format!("textgen:{}", spec.kind.as_str())),
            },
        )?;
        for w in exec.cleanup_warnings {
            warnings.push(w);
        }
        match exec.marked_text {
            Some(t) => raw_text = t,
            None => {
                let mut details = serde_json::Map::new();
                details.insert(
                    "agent".into(),
                    Value::String(exec.agent_name.clone()),
                );
                return Err(PipelineError::Textgen(TextgenError::new(
                    "output_unmarked",
                    "invalid_output",
                    "agent output did not contain the TEXTGEN result markers",
                    details,
                )));
            }
        }
    } else {
        let (api, model_ref) = match (&provider.api, &model) {
            (Some(a), Some(m)) => (a.clone(), m.clone()),
            _ => {
                let mut details = serde_json::Map::new();
                details.insert("provider".into(), Value::String(provider.id.clone()));
                return Err(PipelineError::Textgen(TextgenError::new(
                    "provider_misconfigured",
                    "bad_request",
                    "api provider requires a configured generator and model",
                    details,
                )));
            }
        };
        let ureq = UreqFetch;
        let fetch: &dyn HttpFetch = options.fetch.unwrap_or(&ureq);
        let exec = execute_api_prompt(
            &crate::api::ApiExecParams {
                generator: api,
                model: model_ref,
                prompt,
                timeout_ms: options.timeout_ms,
                config_dir: options.config_dir.clone(),
            },
            fetch,
        )?;
        raw_text = exec.text;
    }

    if provider.path == GenerationPath::Agent && options.model.is_some() {
        // Agent CLIs own model selection; per-provider argv lives in
        // config agentProviders[].args. Report, don't pretend it
        // applied.
        warnings.push("model_flag_ignored_on_agent_path".to_string());
    }

    let result = validate_generated_output(spec, &raw_text, requested_candidates as usize)?;

    Ok(GenerateSuccess {
        task: options.task,
        provider: provider.id.clone(),
        path: provider.path,
        model,
        result,
        elapsed_ms: started.elapsed().as_millis() as u64,
        warnings,
    })
}
