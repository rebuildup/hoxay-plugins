//! Plugin configuration for rebuildup.textgen (Issue #107, ADR-0018)
//! — native Rust port of `config.ts`.
//!
//! `config.json` lives under `HERDR_PLUGIN_CONFIG_DIR` (herdr-provided
//! plugin dir). It may hold endpoints, model names, provider ids, and
//! *names* of credential environment variables — never credential
//! values. API keys resolve per invocation from the named env var or
//! an optional key file under `<configDir>/keys/<id>.key`; neither is
//! copied into state, logs, or command output.

use std::fs;
use std::path::PathBuf;

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use hoxay_herdr_client::dirs::plugin_dirs;

use crate::input::DEFAULT_LIMITS;
use crate::input::TextgenLimits;
use crate::model::{Result, TextgenError, PLUGIN_ID};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiGeneratorKind {
    Openai,
    Anthropic,
    OpenaiCompatible,
}

impl ApiGeneratorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ApiGeneratorKind::Openai => "openai",
            ApiGeneratorKind::Anthropic => "anthropic",
            ApiGeneratorKind::OpenaiCompatible => "openai-compatible",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "openai" => ApiGeneratorKind::Openai,
            "anthropic" => ApiGeneratorKind::Anthropic,
            "openai-compatible" => ApiGeneratorKind::OpenaiCompatible,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ApiGeneratorConfig {
    pub id: String,
    pub kind: ApiGeneratorKind,
    /// Base URL; kind-specific path is appended (see api.rs).
    pub endpoint: String,
    pub model: Option<String>,
    /// Env var holding the API key. Never the key itself.
    pub key_env: Option<String>,
    /// Explicit opt-in: a generator without `enabled: true` is inert.
    pub enabled: bool,
    pub max_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct AgentProviderConfig {
    /// herdr agent kind override (e.g. "claude"); defaults to the id
    /// suffix.
    pub kind: Option<String>,
    /// Extra argv forwarded to `agent.start`.
    pub args: Option<Vec<String>>,
    pub model: Option<String>,
    pub enabled: Option<bool>,
}

///
/// Pre-execution guards for costly agent-pane generation (Issue #109).
/// All checks are cheap and read-only; a guard that cannot answer
/// degrades to a warning, never a silent pass or a hard failure.
#[derive(Debug, Clone)]
pub struct QuotaGuardConfig {
    /// When true, agent-path generation probes usage-quota signals
    /// first.
    pub enabled: bool,
    /// Explicit rebuildup.usage plugin root; default resolves like
    /// gitPluginRoot.
    pub usage_plugin_root: Option<String>,
    /// Block generation when any reported window is at/above this
    /// percent.
    pub max_used_percent: u64,
    /// Per-probe timeout (ms).
    pub timeout_ms: u64,
}

#[derive(Debug, Clone)]
pub struct TextgenGuardsConfig {
    ///
    /// Opt-in required for tasks flagged `requiresOptIn` in the
    /// registry (`review_guide` — multi-step read-only investigation
    /// bills against the provider subscription like any agent turn).
    pub expensive_task_opt_in: bool,
    pub quota: QuotaGuardConfig,
}

#[derive(Debug, Clone)]
pub struct TextgenConfig {
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    /// Override for the rebuildup.git plugin root (git-context
    /// adapter).
    pub git_plugin_root: Option<String>,
    pub api_generators: Vec<ApiGeneratorConfig>,
    /// agent-kind → overrides (key is the bare kind, e.g. "claude").
    /// IndexMap preserves config.json key order like the TS record.
    pub agent_providers: IndexMap<String, AgentProviderConfig>,
    pub agent_startup_timeout_ms: u64,
    pub agent_prompt_timeout_ms: u64,
    pub agent_read_lines: u64,
    pub guards: TextgenGuardsConfig,
    pub limits: TextgenLimits,
}

pub const DEFAULT_AGENT_STARTUP_TIMEOUT_MS: u64 = 60_000;
pub const DEFAULT_AGENT_PROMPT_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_AGENT_READ_LINES: u64 = 400;

fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn num(value: Option<&Value>, fallback: u64, min: u64, max: u64) -> u64 {
    match value {
        Some(Value::Number(n)) => {
            let v = n.as_f64().unwrap_or(fallback as f64);
            if !v.is_finite() {
                return fallback;
            }
            let v = v.floor() as i64;
            v.clamp(min as i64, max as i64) as u64
        }
        _ => fallback,
    }
}

fn str_field<'a>(value: Option<&'a Value>) -> Option<&'a str> {
    match value {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim()),
        _ => None,
    }
}

/// Parse one apiGenerators[] entry; returns None when malformed.
pub fn parse_api_generator(raw: &Value) -> Option<ApiGeneratorConfig> {
    if !is_record(raw) {
        return None;
    }
    let obj = raw.as_object()?;
    let id = str_field(obj.get("id"))?.to_string();
    let kind_str = str_field(obj.get("kind"))?;
    let kind = ApiGeneratorKind::parse(kind_str)?;
    let endpoint = str_field(obj.get("endpoint"))?.to_string();
    let model = str_field(obj.get("model")).map(|s| s.to_string());
    let key_env = str_field(obj.get("keyEnv")).map(|s| s.to_string());
    let max_tokens = match obj.get("maxTokens") {
        Some(Value::Number(n)) => n.as_f64().map(|v| v.floor() as u64),
        _ => None,
    };
    Some(ApiGeneratorConfig {
        id,
        kind,
        endpoint,
        model,
        key_env,
        enabled: obj.get("enabled") == Some(&Value::Bool(true)),
        max_tokens,
    })
}

///
/// Load and normalize config.json. A missing file yields defaults; a
/// malformed file yields defaults plus a warning surfaced via
/// `load_config_with_warnings` (capability must never hard-fail on
/// config).
pub fn normalize_config(raw: Option<&Value>) -> (TextgenConfig, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let empty = Value::Null;
    let root = match raw {
        Some(v) if v.is_object() => v,
        Some(v) if !v.is_null() => {
            warnings.push("config.json is not a JSON object; using defaults".to_string());
            &empty
        }
        _ => &empty,
    };
    let obj = root.as_object().cloned().unwrap_or_default();

    let mut api_generators: Vec<ApiGeneratorConfig> = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    match obj.get("apiGenerators") {
        Some(Value::Array(entries)) => {
            for entry in entries {
                match parse_api_generator(entry) {
                    None => warnings.push("dropped malformed apiGenerators entry".to_string()),
                    Some(parsed) => {
                        if !seen_ids.insert(parsed.id.clone()) {
                            warnings.push(format!(
                                "duplicate apiGenerators id \"{}\" dropped",
                                parsed.id
                            ));
                            continue;
                        }
                        api_generators.push(parsed);
                    }
                }
            }
        }
        Some(_) => warnings.push("apiGenerators is not an array; ignored".to_string()),
        None => {}
    }

    let mut agent_providers: IndexMap<String, AgentProviderConfig> = IndexMap::new();
    if let Some(Value::Object(providers)) = obj.get("agentProviders") {
        for (key, value) in providers {
            if !value.is_object() {
                continue;
            }
            let v = value.as_object().unwrap();
            let args = match v.get("args") {
                Some(Value::Array(list)) => Some(
                    list.iter()
                        .filter_map(|a| a.as_str().map(|s| s.to_string()))
                        .collect::<Vec<_>>(),
                ),
                _ => None,
            };
            agent_providers.insert(
                key.clone(),
                AgentProviderConfig {
                    kind: str_field(v.get("kind")).map(|s| s.to_string()),
                    args,
                    model: str_field(v.get("model")).map(|s| s.to_string()),
                    enabled: match v.get("enabled") {
                        Some(Value::Bool(b)) => Some(*b),
                        _ => None,
                    },
                },
            );
        }
    }

    let agent = obj.get("agent").filter(|v| v.is_object());
    let agent_obj = agent.and_then(|v| v.as_object());
    let limits_raw = obj.get("limits").filter(|v| v.is_object());
    let limits_obj = limits_raw.and_then(|v| v.as_object());
    let guards_raw = obj.get("guards").filter(|v| v.is_object());
    let guards_obj = guards_raw.and_then(|v| v.as_object());
    let quota_raw = guards_obj
        .and_then(|g| g.get("quota"))
        .filter(|v| v.is_object());
    let quota_obj = quota_raw.and_then(|v| v.as_object());

    let config = TextgenConfig {
        default_provider: str_field(obj.get("defaultProvider")).map(|s| s.to_string()),
        default_model: str_field(obj.get("defaultModel")).map(|s| s.to_string()),
        git_plugin_root: str_field(obj.get("gitPluginRoot")).map(|s| s.to_string()),
        api_generators,
        agent_providers,
        agent_startup_timeout_ms: num(
            agent_obj.and_then(|a| a.get("startupTimeoutMs")),
            DEFAULT_AGENT_STARTUP_TIMEOUT_MS,
            3_000,
            300_000,
        ),
        agent_prompt_timeout_ms: num(
            agent_obj.and_then(|a| a.get("promptTimeoutMs")),
            DEFAULT_AGENT_PROMPT_TIMEOUT_MS,
            1_000,
            3_600_000,
        ),
        agent_read_lines: num(
            agent_obj.and_then(|a| a.get("readLines")),
            DEFAULT_AGENT_READ_LINES,
            50,
            5_000,
        ),
        guards: TextgenGuardsConfig {
            expensive_task_opt_in: guards_obj
                .and_then(|g| g.get("expensiveTaskOptIn"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            quota: QuotaGuardConfig {
                enabled: quota_obj
                    .and_then(|q| q.get("enabled"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                usage_plugin_root: quota_obj
                    .and_then(|q| q.get("usagePluginRoot"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                max_used_percent: num(
                    quota_obj.and_then(|q| q.get("maxUsedPercent")),
                    95,
                    1,
                    100,
                ),
                timeout_ms: num(quota_obj.and_then(|q| q.get("timeoutMs")), 10_000, 1_000, 120_000),
            },
        },
        limits: TextgenLimits {
            max_input_chars: num(
                limits_obj.and_then(|l| l.get("maxInputChars")),
                DEFAULT_LIMITS.max_input_chars,
                1_000,
                2_000_000,
            ),
        },
    };
    (config, warnings)
}

pub fn config_file_path(config_dir: Option<&str>) -> PathBuf {
    match config_dir {
        Some(dir) => PathBuf::from(dir).join("config.json"),
        None => plugin_dirs(PLUGIN_ID, None, None).config_dir.join("config.json"),
    }
}

/// Read config.json → (config, warnings). Missing file → defaults.
pub fn load_config_with_warnings(config_dir: Option<&str>) -> (TextgenConfig, Vec<String>) {
    let path = config_file_path(config_dir);
    match fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(raw) => normalize_config(Some(&raw)),
            Err(_) => (
                normalize_config(None).0,
                vec!["config.json is not valid JSON; using defaults".to_string()],
            ),
        },
        Err(_) => (normalize_config(None).0, Vec::new()),
    }
}

/// Atomic write of an arbitrary JSON value as config.json.
pub fn write_config_json(config_dir: Option<&str>, value: &Value) -> Result<PathBuf> {
    let dir = match config_dir {
        Some(d) => PathBuf::from(d),
        None => plugin_dirs(PLUGIN_ID, None, None).config_dir,
    };
    fs::create_dir_all(&dir).map_err(|e| {
        TextgenError::simple("config_write_failed", "error", format!("cannot create config dir: {e}"))
    })?;
    let file = dir.join("config.json");
    let tmp = dir.join(format!("config.json.tmp-{}", std::process::id()));
    let text = format!("{}\n", serde_json::to_string_pretty(value).unwrap_or_default());
    fs::write(&tmp, text).map_err(|e| {
        TextgenError::simple("config_write_failed", "error", format!("cannot write config: {e}"))
    })?;
    fs::rename(&tmp, &file).map_err(|e| {
        TextgenError::simple("config_write_failed", "error", format!("cannot rename config: {e}"))
    })?;
    Ok(file)
}

///
/// Resolve the API key for a generator (ADR-0018): env var named by
/// `keyEnv` first, then `<configDir>/keys/<id>.key`. The value is
/// returned to the caller for immediate use as a request credential
/// only — it is never logged, persisted, or embedded in errors.
pub fn resolve_api_key(generator: &ApiGeneratorConfig, config_dir: Option<&str>) -> Option<String> {
    let env_name = generator.key_env.clone().unwrap_or_else(|| {
        // TS: id.toUpperCase().replace(/[^A-Z0-9]+/g, "_") — collapse
        // runs of non-alphanumerics into a single underscore.
        let mut collapsed = String::new();
        let mut last_underscore = false;
        for c in generator.id.to_uppercase().chars() {
            if c.is_ascii_uppercase() || c.is_ascii_digit() {
                collapsed.push(c);
                last_underscore = false;
            } else if !last_underscore {
                collapsed.push('_');
                last_underscore = true;
            }
        }
        format!("HERDR_TEXTGEN_{}_API_KEY", collapsed)
    });
    if let Ok(v) = std::env::var(&env_name) {
        let t = v.trim().to_string();
        if !t.is_empty() {
            return Some(t);
        }
    }
    let dir = match config_dir {
        Some(d) => PathBuf::from(d),
        None => plugin_dirs(PLUGIN_ID, None, None).config_dir,
    };
    let file = dir.join("keys").join(format!("{}.key", generator.id));
    match fs::read_to_string(file) {
        Ok(v) => {
            let t = v.trim().to_string();
            if t.is_empty() {
                None
            } else {
                Some(t)
            }
        }
        Err(_) => None,
    }
}

/// Redacted view of the config for `config show` / capability output.
pub fn redact_config(config: &TextgenConfig) -> Value {
    let api_generators: Vec<Value> = config
        .api_generators
        .iter()
        .map(|g| {
            let mut m = Map::new();
            m.insert("id".into(), json!(g.id));
            m.insert("kind".into(), json!(g.kind.as_str()));
            m.insert("endpoint".into(), json!(g.endpoint));
            m.insert(
                "model".into(),
                g.model.clone().map(Value::String).unwrap_or(Value::Null),
            );
            m.insert("enabled".into(), json!(g.enabled));
            m.insert(
                "keyEnv".into(),
                g.key_env.clone().map(Value::String).unwrap_or(Value::Null),
            );
            m.insert("keyConfigured".into(), json!("see capability"));
            m.insert(
                "maxTokens".into(),
                g.max_tokens.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            Value::Object(m)
        })
        .collect();

    let mut agent_providers = Map::new();
    for (key, p) in &config.agent_providers {
        let mut m = Map::new();
        if let Some(kind) = &p.kind {
            m.insert("kind".into(), json!(kind));
        }
        if let Some(args) = &p.args {
            m.insert(
                "args".into(),
                Value::Array(args.iter().map(|a| json!(a)).collect()),
            );
        }
        if let Some(model) = &p.model {
            m.insert("model".into(), json!(model));
        }
        if let Some(enabled) = p.enabled {
            m.insert("enabled".into(), json!(enabled));
        }
        agent_providers.insert(key.clone(), Value::Object(m));
    }

    let mut root = Map::new();
    root.insert(
        "defaultProvider".into(),
        config
            .default_provider
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    root.insert(
        "defaultModel".into(),
        config
            .default_model
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    root.insert(
        "gitPluginRoot".into(),
        config
            .git_plugin_root
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    root.insert("apiGenerators".into(), Value::Array(api_generators));
    root.insert("agentProviders".into(), Value::Object(agent_providers));
    root.insert(
        "agent".into(),
        json!({
            "startupTimeoutMs": config.agent_startup_timeout_ms,
            "promptTimeoutMs": config.agent_prompt_timeout_ms,
            "readLines": config.agent_read_lines,
        }),
    );
    // `guards` is emitted verbatim from the normalized config: optional
    // keys (usagePluginRoot) are present only when configured.
    let mut quota = Map::new();
    quota.insert("enabled".into(), json!(config.guards.quota.enabled));
    if let Some(root) = &config.guards.quota.usage_plugin_root {
        quota.insert("usagePluginRoot".into(), json!(root));
    }
    quota.insert(
        "maxUsedPercent".into(),
        json!(config.guards.quota.max_used_percent),
    );
    quota.insert("timeoutMs".into(), json!(config.guards.quota.timeout_ms));
    let mut guards = Map::new();
    guards.insert(
        "expensiveTaskOptIn".into(),
        json!(config.guards.expensive_task_opt_in),
    );
    guards.insert("quota".into(), Value::Object(quota));
    root.insert("guards".into(), Value::Object(guards));
    root.insert(
        "limits".into(),
        json!({ "maxInputChars": config.limits.max_input_chars }),
    );
    root.insert(
        "credential_boundary".into(),
        json!("docs/adr/0018-textgen-api-credential-boundary.md"),
    );
    Value::Object(root)
}

pub fn config_error(message: impl Into<String>) -> TextgenError {
    TextgenError::new("config_invalid", "bad_request", message, Map::new())
}
