//! Surface-injection sink for rebuildup.secrets (ADR-0027 §3, sink 2).
//!
//! Resolved binding values are placed into the `env` map of herdr
//! surface-creation calls (`workspace.create` / `tab.create` /
//! `pane.split`, protocol 22). `agent.start` accepts no env, so this is
//! the only herdr-side injection point. Only env *names* are reported —
//! never values.

use std::collections::BTreeMap;

use hoxay_herdr_client::commands::{CallOptions, CommandError};
use hoxay_herdr_client::socket::request;
use hoxay_herdr_client::target::{resolve_target, ResolveTargetOptions};
use serde_json::{json, Map, Value};

use crate::model::SecretsError;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceKind {
    #[default]
    Workspace,
    Tab,
    Pane,
}

impl SurfaceKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SurfaceKind::Workspace => "workspace",
            SurfaceKind::Tab => "tab",
            SurfaceKind::Pane => "pane",
        }
    }
}

#[derive(Debug, Default)]
pub struct InjectParams {
    pub surface: SurfaceKind,
    /// pane.split: split direction (default "right").
    pub direction: Option<String>,
    /// pane.split: existing pane to split.
    pub target_pane_id: Option<String>,
    /// tab.create / pane.split: existing workspace.
    pub workspace_id: Option<String>,
    pub cwd: Option<String>,
    pub label: Option<String>,
    pub focus: Option<bool>,
    pub ratio: Option<f64>,
}

pub struct InjectResult {
    pub surface: SurfaceKind,
    /// Created surface identifiers (pane always present; others when returned).
    pub pane_id: Option<String>,
    pub tab_id: Option<String>,
    pub workspace_id: Option<String>,
    /// Env names injected — never values.
    pub env_names: Vec<String>,
    /// Raw surface payload for callers that need it (contains no secrets).
    pub detail: Value,
}

/// Mirrors `panes.ts` `socketFor`: an explicit `--socket` wins verbatim
/// (session and ambient env are ignored entirely — no consistency
/// checks); otherwise the target resolves from `--session`/ambient env
/// with the default-session fallback allowed (`mutation` unset).
fn socket_for(options: &CallOptions) -> Result<String, CommandError> {
    if let Some(socket_path) = &options.socket_path {
        return Ok(socket_path.clone());
    }
    resolve_target(&ResolveTargetOptions {
        session: options.session.clone(),
        socket_path: None,
        mutation: false,
    })
    .map(|t| t.socket_path)
    .map_err(CommandError::from)
}

/// TS inject catch: `err instanceof SecretsError ? err.kind : undefined`
/// — herdr call failures are not SecretsError, so `kind` stays absent and
/// the message is the raw error message (TargetResolutionError.message
/// carries no `code:` prefix; its Display impl adds one).
fn call_error(e: CommandError) -> SecretsError {
    let message = match &e {
        CommandError::Target(t) => t.message.clone(),
        CommandError::Client(c) => c.to_string(),
    };
    SecretsError::new(message, "error", None)
}

fn call(options: &CallOptions, method: &str, params: Value) -> Result<Value, SecretsError> {
    let socket = socket_for(options).map_err(call_error)?;
    let timeout = options.timeout_ms.unwrap_or(10_000);
    request(&socket, method, params, timeout)
        .map_err(|e| call_error(CommandError::Client(e)))
}

fn str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// Create a herdr surface with the resolved env map. The env map contains
/// secret values in memory; it is forwarded to herdr exactly once inside
/// the API params and is never logged or persisted by this plugin.
pub fn inject_env(
    env: &BTreeMap<String, String>,
    params: &InjectParams,
    call_options: &CallOptions,
) -> Result<InjectResult, SecretsError> {
    let env_names: Vec<String> = env.keys().cloned().collect();
    let mut surface_params = Map::new();
    if let Some(cwd) = &params.cwd {
        surface_params.insert("cwd".into(), json!(cwd));
    }
    if let Some(label) = &params.label {
        surface_params.insert("label".into(), json!(label));
    }
    if let Some(focus) = params.focus {
        surface_params.insert("focus".into(), json!(focus));
    }
    surface_params.insert("env".into(), env_to_json(env));

    let result = match params.surface {
        SurfaceKind::Workspace => {
            let result = call(call_options, "workspace.create", Value::Object(surface_params))
                ?;
            InjectResult {
                surface: SurfaceKind::Workspace,
                pane_id: result
                    .get("root_pane")
                    .and_then(|p| str_field(p, "pane_id"))
                    .map(str::to_string),
                tab_id: result
                    .get("tab")
                    .and_then(|t| str_field(t, "tab_id"))
                    .map(str::to_string),
                workspace_id: result
                    .get("workspace")
                    .and_then(|w| str_field(w, "workspace_id"))
                    .map(str::to_string),
                env_names,
                detail: json!({
                    "workspace": result.get("workspace").cloned().unwrap_or(Value::Null),
                    "tab": result.get("tab").cloned().unwrap_or(Value::Null),
                    "root_pane": result.get("root_pane").cloned().unwrap_or(Value::Null),
                }),
            }
        }
        SurfaceKind::Tab => {
            let mut p = surface_params.clone();
            if let Some(ws) = &params.workspace_id {
                p.insert("workspace_id".into(), json!(ws));
            }
            let result = call(call_options, "tab.create", Value::Object(p))
                ?;
            let workspace_id = result
                .get("tab")
                .and_then(|t| str_field(t, "workspace_id"))
                .map(str::to_string)
                .or_else(|| params.workspace_id.clone());
            InjectResult {
                surface: SurfaceKind::Tab,
                pane_id: result
                    .get("root_pane")
                    .and_then(|p| str_field(p, "pane_id"))
                    .map(str::to_string),
                tab_id: result
                    .get("tab")
                    .and_then(|t| str_field(t, "tab_id"))
                    .map(str::to_string),
                workspace_id,
                env_names,
                detail: json!({
                    "tab": result.get("tab").cloned().unwrap_or(Value::Null),
                    "root_pane": result.get("root_pane").cloned().unwrap_or(Value::Null),
                }),
            }
        }
        SurfaceKind::Pane => {
            let mut p = surface_params.clone();
            p.insert(
                "direction".into(),
                json!(params.direction.clone().unwrap_or_else(|| "right".to_string())),
            );
            if let Some(tp) = &params.target_pane_id {
                p.insert("target_pane_id".into(), json!(tp));
            }
            if let Some(ws) = &params.workspace_id {
                p.insert("workspace_id".into(), json!(ws));
            }
            if let Some(ratio) = params.ratio {
                p.insert("ratio".into(), json!(ratio));
            }
            let result = call(call_options, "pane.split", Value::Object(p))
                ?;
            // pane.split may return `{pane}` or `{split: {pane}}`.
            let pane = result
                .get("pane")
                .filter(|v| v.is_object())
                .or_else(|| {
                    result
                        .get("split")
                        .and_then(|s| s.get("pane"))
                        .filter(|v| v.is_object())
                });
            InjectResult {
                surface: SurfaceKind::Pane,
                pane_id: pane
                    .and_then(|p| str_field(p, "pane_id"))
                    .map(str::to_string),
                tab_id: None,
                workspace_id: pane
                    .and_then(|p| str_field(p, "workspace_id"))
                    .map(str::to_string)
                    .or_else(|| params.workspace_id.clone()),
                env_names,
                detail: json!({
                    "pane": pane.cloned().unwrap_or(Value::Null),
                }),
            }
        }
    };
    Ok(result)
}

fn env_to_json(env: &BTreeMap<String, String>) -> Value {
    let mut map = Map::new();
    for (k, v) in env {
        map.insert(k.clone(), json!(v));
    }
    Value::Object(map)
}
