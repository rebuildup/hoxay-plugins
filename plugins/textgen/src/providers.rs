//! Provider resolution for rebuildup.textgen (Issue #107,
//! ADR-0017/0018) — native Rust port of `providers.ts`.
//!
//! Two live execution paths:
//!  - `agent` — a dedicated herdr pane running a provider agent CLI
//!    (`agent:<kind>`, e.g. `agent:claude`). herdr owns the PTY; the
//!    generation is visible and interruptible.
//!  - `api` — an opt-in HTTP text generator (`api:<id>`) configured
//!    under `apiGenerators[]` with `enabled: true` (ADR-0018).
//!
//! `cli` (headless provider CLI subprocess) is a reserved path:
//! ADR-0017 rejects it for v1 because it bypasses herdr's PTY
//! authority and inherits ambient credentials unsupervised.

use serde_json::{Map, Value};

use crate::config::{ApiGeneratorConfig, TextgenConfig};
use crate::model::{GenerationPath, Result, TaskSpec, TextgenError};

#[derive(Debug, Clone)]
pub struct AgentManifestEntry {
    pub agent: String,
    pub source: Option<String>,
    pub source_kind: Option<String>,
    pub warning: Option<Option<String>>,
}

impl AgentManifestEntry {
    /// Parse one `server.agent_manifests` entry tolerantly (mirrors
    /// the TS `fetchManifests` map).
    pub fn from_value(v: &Value) -> Option<Self> {
        let rec = v.as_object()?;
        let agent = rec.get("agent")?.as_str()?.to_string();
        Some(AgentManifestEntry {
            agent,
            source: rec.get("source").and_then(|s| s.as_str()).map(|s| s.to_string()),
            source_kind: rec
                .get("source_kind")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            warning: rec.get("warning").map(|w| w.as_str().map(|s| s.to_string())),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedProvider {
    /// Canonical id, e.g. "agent:claude" or "api:openai".
    pub id: String,
    pub path: GenerationPath,
    /// herdr agent kind when path === "agent".
    pub agent_kind: Option<String>,
    /// extra argv for agent.start (agent path only).
    pub agent_args: Option<Vec<String>>,
    /// configured API generator when path === "api".
    pub api: Option<ApiGeneratorConfig>,
    /// resolved default model for this provider (may be None).
    pub model: Option<String>,
}

///
/// herdr agent kinds known to `agent.start` (herdr 0.9.x possible
/// values). Availability is still verified against
/// `server.agent_manifests` at capability/execution time — this list
/// only bounds what we will attempt.
pub const KNOWN_AGENT_KINDS: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "grok",
    "opencode",
    "copilot",
    "cursor",
    "devin",
    "amp",
    "droid",
    "kimi",
    "kiro",
    "qwen",
];

pub fn is_known_agent_kind(kind: &str) -> bool {
    KNOWN_AGENT_KINDS.contains(&kind)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderRef {
    /// "agent" | "api" | None (bare name).
    pub path: Option<String>,
    pub name: String,
}

/// Parse a --provider value into {path, name}. Bare names resolve
/// later.
pub fn parse_provider_ref(reference: &str) -> Option<ProviderRef> {
    let trimmed = reference.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(sep) = trimmed.find(':') {
        if sep > 0 {
            let prefix = &trimmed[..sep];
            let name = &trimmed[sep + 1..];
            if (prefix == "agent" || prefix == "api") && !name.is_empty() {
                return Some(ProviderRef {
                    path: Some(prefix.to_string()),
                    name: name.to_string(),
                });
            }
        }
    }
    Some(ProviderRef {
        path: None,
        name: trimmed.to_string(),
    })
}

fn agent_provider_enabled(config: &TextgenConfig, kind: &str) -> bool {
    config
        .agent_providers
        .get(kind)
        .and_then(|o| o.enabled)
        .unwrap_or(true)
}

fn detail_map(pairs: &[(&str, Value)]) -> Map<String, Value> {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    m
}

///
/// Resolve the provider for a task. Throws TextgenError with
/// structured codes: `provider_unknown`, `provider_disabled`,
/// `provider_path_unsupported`, `no_provider`.
pub fn resolve_provider(
    spec: &TaskSpec,
    provider_ref: Option<&str>,
    model_override: Option<&str>,
    config: &TextgenConfig,
    manifests: Option<&[AgentManifestEntry]>,
) -> Result<ResolvedProvider> {
    let manifest_kinds: std::collections::HashSet<&str> = manifests
        .unwrap_or(&[])
        .iter()
        .map(|m| m.agent.as_str())
        .collect();
    // `reference` is the raw --provider value; messages echo it
    // verbatim like the TS implementation.
    let reference = provider_ref;
    let parsed_ref = match reference {
        Some(r) => match parse_provider_ref(r) {
            Some(p) => Some(p),
            None => {
                return Err(TextgenError::new(
                    "provider_unknown",
                    "bad_request",
                    format!("unparseable provider reference: {r}"),
                    detail_map(&[("provider", Value::String(r.to_string()))]),
                ));
            }
        },
        None => None,
    };

    let mut candidates: Vec<ResolvedProvider> = Vec::new();

    let push_agent = |kind: &str, candidates: &mut Vec<ResolvedProvider>| {
        if !agent_provider_enabled(config, kind) {
            return;
        }
        let override_cfg = config.agent_providers.get(kind);
        let model = override_cfg
            .and_then(|o| o.model.clone())
            .or_else(|| config.default_model.clone());
        candidates.push(ResolvedProvider {
            id: format!("agent:{kind}"),
            path: GenerationPath::Agent,
            agent_kind: Some(kind.to_string()),
            agent_args: override_cfg.and_then(|o| o.args.clone()),
            api: None,
            model,
        });
    };

    let push_api = |gen: &ApiGeneratorConfig, candidates: &mut Vec<ResolvedProvider>| {
        if !gen.enabled {
            return;
        }
        let model = gen
            .model
            .clone()
            .or_else(|| config.default_model.clone());
        candidates.push(ResolvedProvider {
            id: format!("api:{}", gen.id),
            path: GenerationPath::Api,
            agent_kind: None,
            agent_args: None,
            api: Some(gen.clone()),
            model,
        });
    };

    if let Some(r) = &parsed_ref {
        match r.path.as_deref() {
            Some("agent") => {
                // Explicit agent kinds must be known or
                // manifest-listed — herdr would reject them at
                // agent.start anyway; fail earlier and structured
                // instead.
                if is_known_agent_kind(&r.name) || manifest_kinds.contains(r.name.as_str()) {
                    push_agent(&r.name, &mut candidates);
                }
            }
            Some("api") => {
                if let Some(gen) = config.api_generators.iter().find(|g| g.id == r.name) {
                    push_api(gen, &mut candidates);
                }
            }
            _ => {
                // Bare name: agent kind first, then api generator id.
                if is_known_agent_kind(&r.name) || manifest_kinds.contains(r.name.as_str()) {
                    push_agent(&r.name, &mut candidates);
                }
                if let Some(gen) = config.api_generators.iter().find(|g| g.id == r.name) {
                    push_api(gen, &mut candidates);
                }
            }
        }
    } else {
        // Default resolution: config.defaultProvider first. An
        // explicitly configured default that resolves to nothing is
        // an error, not a silent fallback to every provider.
        if let Some(def) = &config.default_provider {
            if let Some(def_ref) = parse_provider_ref(def) {
                let is_agent_like = def_ref.path.as_deref() != Some("api")
                    && (is_known_agent_kind(&def_ref.name)
                        || manifest_kinds.contains(def_ref.name.as_str()));
                if is_agent_like {
                    push_agent(&def_ref.name, &mut candidates);
                } else if def_ref.path.as_deref() == Some("api")
                    || def_ref.path.is_none()
                {
                    if let Some(gen) =
                        config.api_generators.iter().find(|g| g.id == def_ref.name)
                    {
                        push_api(gen, &mut candidates);
                    }
                }
            }
            if candidates.is_empty() {
                return Err(TextgenError::new(
                    "provider_unknown",
                    "bad_request",
                    format!(
                        "configured defaultProvider \"{def}\" is not a known provider or is disabled"
                    ),
                    detail_map(&[("defaultProvider", Value::String(def.clone()))]),
                ));
            }
        }
        if candidates.is_empty() {
            if let Some(manifests) = manifests {
                if !manifests.is_empty() {
                    for m in manifests {
                        push_agent(&m.agent, &mut candidates);
                    }
                } else {
                    for kind in KNOWN_AGENT_KINDS {
                        push_agent(kind, &mut candidates);
                    }
                    for gen in &config.api_generators {
                        push_api(gen, &mut candidates);
                    }
                }
            } else {
                for kind in KNOWN_AGENT_KINDS {
                    push_agent(kind, &mut candidates);
                }
                for gen in &config.api_generators {
                    push_api(gen, &mut candidates);
                }
            }
        }
    }

    if candidates.is_empty() {
        if let Some(r) = provider_ref {
            let available: Vec<Value> = KNOWN_AGENT_KINDS
                .iter()
                .map(|k| Value::String(format!("agent:{k}")))
                .chain(
                    config
                        .api_generators
                        .iter()
                        .filter(|g| g.enabled)
                        .map(|g| Value::String(format!("api:{}", g.id))),
                )
                .collect();
            return Err(TextgenError::new(
                "provider_unknown",
                "bad_request",
                format!("provider \"{r}\" is not configured or not enabled"),
                detail_map(&[
                    ("provider", Value::String(r.to_string())),
                    ("available", Value::Array(available)),
                ]),
            ));
        }
        return Err(TextgenError::new(
            "no_provider",
            "unavailable",
            "no usable provider: configure apiGenerators (enabled) or a herdr agent kind",
            detail_map(&[
                ("task", Value::String(spec.kind.as_str().to_string())),
                (
                    "provider",
                    provider_ref
                        .map(|s| Value::String(s.to_string()))
                        .unwrap_or(Value::Null),
                ),
            ]),
        ));
    }

    // Task/path compatibility: agent-only tasks reject api
    // providers.
    let usable: Vec<ResolvedProvider> = candidates
        .iter()
        .filter(|c| spec.paths.contains(&c.path))
        .cloned()
        .collect();
    if usable.is_empty() {
        let paths: Vec<Value> =
            candidates.iter().map(|c| Value::String(c.id.clone())).collect();
        return Err(TextgenError::new(
            "provider_path_unsupported",
            "unsupported",
            format!(
                "task {} does not support the resolved provider path(s)",
                spec.kind.as_str()
            ),
            detail_map(&[
                ("task", Value::String(spec.kind.as_str().to_string())),
                ("paths", Value::Array(paths)),
                (
                    "supported",
                    Value::Array(
                        spec.paths.iter().map(|p| Value::String(p.as_str().to_string())).collect(),
                    ),
                ),
            ]),
        ));
    }

    // Explicit provider refs must match exactly one candidate kind
    // of path.
    if let Some(r) = &parsed_ref {
        let exact = usable.iter().find(|c| match &r.path {
            Some(p) => c.id == format!("{p}:{}", r.name),
            None => c.id.ends_with(&format!(":{}", r.name)),
        });
        let chosen = match exact {
            Some(c) => c.clone(),
            None => {
                let known: Vec<Value> =
                    usable.iter().map(|c| Value::String(c.id.clone())).collect();
                let looks_agent = r.path.as_deref() == Some("agent")
                    || is_known_agent_kind(&r.name);
                let looks_api = config.api_generators.iter().any(|g| g.id == r.name);
                let kind = if looks_api && !looks_agent {
                    "unavailable"
                } else {
                    "bad_request"
                };
                return Err(TextgenError::new(
                    "provider_unknown",
                    kind,
                    format!("provider \"{}\" is not configured or not enabled", reference.unwrap_or("")),
                    detail_map(&[
                        ("provider", Value::String(reference.unwrap_or("").to_string())),
                        ("available", Value::Array(known)),
                    ]),
                ));
            }
        };
        if let Some(m) = model_override {
            let mut c = chosen;
            c.model = Some(m.to_string());
            return Ok(c);
        }
        return Ok(chosen);
    }

    // Default order: prefer agent path (subscription CLI, no
    // per-call API billing — ADR-0017), then api. Within a path keep
    // candidate order.
    let resolved = usable
        .iter()
        .find(|c| c.path == GenerationPath::Agent)
        .cloned()
        .unwrap_or_else(|| usable[0].clone());
    if let Some(m) = model_override {
        let mut c = resolved;
        c.model = Some(m.to_string());
        return Ok(c);
    }
    Ok(resolved)
}
