//! rebuildup.secrets — model constants, reference grammar, and binding
//! validation for contract `herdr-plugins.secrets/v1` (Issue #160,
//! boundary ADR-0027).
//!
//! Secret values are never represented here: this module only handles
//! metadata (names, env names, references, statuses).

use serde_json::{json, Value};

pub const CONTRACT: &str = "herdr-plugins.secrets/v1";
pub const PLUGIN_ID: &str = "rebuildup.secrets";
pub const PLUGIN_VERSION: &str = "0.2.0";

/// Canonical self-hosted Infisical control plane (secrets-management skill).
pub const CANONICAL_INFISICAL_DOMAIN: &str = "https://secrets.rebuildup.dev/api";

/// Structured resolution statuses. `resolved` means the provider returned
/// a value for the reference during this invocation; the value itself is
/// never part of any report (ADR-0027 §3).
pub const RESOLUTION_STATUSES: [&str; 6] = [
    "resolved",
    "unresolved",
    "provider_unreachable",
    "auth_missing",
    "provider_error",
    "config_error",
];

#[derive(Debug)]
pub struct SecretsError {
    pub message: String,
    pub code: String,
    pub kind: Option<String>,
}

impl SecretsError {
    pub fn new(message: impl Into<String>, code: &str, kind: Option<&str>) -> Self {
        SecretsError {
            message: message.into(),
            code: code.to_string(),
            kind: kind.map(|k| k.to_string()),
        }
    }
}

impl std::fmt::Display for SecretsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SecretsError {}

// --- Reference grammar -------------------------------------------------------
//
// `infisical:<env>:<path>:<secret>` — exactly four colon-separated fields.
// `<env>` and `<secret>` are single path segments; `<path>` is an Infisical
// folder path that must start with `/` (`/` is the root) and must not
// contain `:`. `op://` and other providers are rejected in v1 (ADR-0027 §1).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InfisicalRef {
    pub env: String,
    pub path: String,
    pub secret: String,
}

fn segment_ok(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

fn path_ok(s: &str) -> bool {
    if !s.starts_with('/') || s.contains("//") {
        return false;
    }
    s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-' | '/' ))
}

/// Parse an Infisical reference. Returns None for anything that is not a
/// well-formed `infisical:` reference (including `op://` and bare names).
pub fn parse_infisical_ref(reference: &str) -> Option<InfisicalRef> {
    let rest = reference.strip_prefix("infisical:")?;
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let (env, path_part, secret) = (parts[0], parts[1], parts[2]);
    if !segment_ok(env) || !path_ok(path_part) || !segment_ok(secret) {
        return None;
    }
    let normalized = path_part.trim_end_matches('/');
    let normalized = if normalized.is_empty() { "/" } else { normalized };
    Some(InfisicalRef {
        env: env.to_string(),
        path: normalized.to_string(),
        secret: secret.to_string(),
    })
}

// --- Binding / env-name validation -------------------------------------------

fn env_name_ok(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn is_forbidden_env_name(env: &str) -> bool {
    env.len() >= 5 && env[..5].eq_ignore_ascii_case("herdr_")
}

#[derive(Debug, Clone)]
pub struct Binding {
    pub name: String,
    pub env: String,
    pub ref_: String,
    pub project_id: Option<String>,
}

impl Binding {
    pub fn to_json(&self) -> Value {
        let mut v = json!({ "name": self.name, "env": self.env, "ref": self.ref_ });
        if let Some(pid) = &self.project_id {
            v["projectId"] = json!(pid);
        }
        v
    }
}

pub enum BindingValidation {
    Ok { binding: Binding, reference: InfisicalRef },
    Err { name: String, error: String },
}

fn binding_name_ok(name: &str) -> bool {
    let len_ok = (1..=64).contains(&name.len());
    len_ok
        && name
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Validate one declared binding. The `env` target name is the user's
/// contract; `HERDR_*` collisions are rejected at declaration time.
pub fn validate_binding(raw: &Value) -> BindingValidation {
    let rec = raw.as_object();
    let name = rec
        .and_then(|r| r.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let env = rec
        .and_then(|r| r.get("env"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let ref_ = rec
        .and_then(|r| r.get("ref"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let fail = |error: String| BindingValidation::Err {
        name: name.clone(),
        error,
    };

    if !binding_name_ok(&name) {
        return fail(
            "binding name must be 1-64 chars of [A-Za-z0-9_.-] starting alphanumeric".into(),
        );
    }
    if env.is_empty() || !env_name_ok(&env) {
        return fail(format!(
            "env name {} is not a valid environment variable name",
            json!(env)
        ));
    }
    if is_forbidden_env_name(&env) {
        return fail(format!(
            "env name {} collides with the reserved HERDR_* prefix",
            json!(env)
        ));
    }
    let Some(parsed) = parse_infisical_ref(&ref_) else {
        return fail(format!(
            "ref {} is not a valid infisical:<env>:<path>:<secret> reference \
             (op:// and other providers are not resolved in v1, ADR-0027 §1)",
            json!(ref_)
        ));
    };
    let mut binding = Binding {
        name,
        env,
        ref_,
        project_id: None,
    };
    if let Some(pid) = rec
        .and_then(|r| r.get("projectId"))
        .and_then(Value::as_str)
    {
        if !pid.is_empty() {
            binding.project_id = Some(pid.to_string());
        }
    }
    BindingValidation::Ok {
        binding,
        reference: parsed,
    }
}
