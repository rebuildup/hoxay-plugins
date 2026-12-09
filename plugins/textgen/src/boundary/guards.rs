//! Pre-execution guards for rebuildup.textgen — native Rust port of
//! `guards.ts`.
//!
//! Cheap read-only preconditions before the agent-pane path spawns a
//! dedicated workspace: expensive-task opt-in, provider availability
//! vs herdr manifests, and the opt-in usage-quota probe (soft
//! dependency on rebuildup.usage).

use serde_json::{Map, Value};

use crate::config::TextgenConfig;
use crate::model::{PipelineError, PipelineResult, TaskSpec, TextgenError};
use crate::providers::{AgentManifestEntry, ResolvedProvider};
use crate::quota::{make_usage_quota_probe, QuotaProbeResult};

#[derive(Debug, Clone)]
pub struct GuardOptions<'a> {
    pub spec: &'a TaskSpec,
    pub provider: &'a ResolvedProvider,
    pub config: &'a TextgenConfig,
    /// herdr agent manifests when reachable; None = unverified.
    pub manifests: Option<&'a [AgentManifestEntry]>,
    /// Per-call opt-in for `requiresOptIn` tasks (`--allow-expensive`).
    pub allow_expensive: bool,
    pub session: Option<String>,
    pub socket_path: Option<String>,
}

///
/// Run all guards. Returns warnings collected along the way; throws
/// PipelineError on policy/unavailable failures. The quota probe is
/// always the production usage-plugin CLI probe — the TS injectable
/// `quotaProbe` seam is test-only and covered by unit tests against
/// `probe_usage_quota`/`parse_usage_quota_payload` directly.
pub fn check_generation_guards(options: &GuardOptions) -> PipelineResult<Vec<String>> {
    let spec = options.spec;
    let provider = options.provider;
    let config = options.config;
    let mut warnings: Vec<String> = Vec::new();

    // 1. Expensive-task opt-in (policy). Applies to any path.
    if spec.requires_opt_in {
        let opted_in = config.guards.expensive_task_opt_in || options.allow_expensive;
        if !opted_in {
            let mut details = Map::new();
            details.insert("task".into(), Value::String(spec.kind.as_str().to_string()));
            return Err(PipelineError::Textgen(TextgenError::new(
                "task_not_opted_in",
                "policy",
                format!(
                    "task {} requires explicit opt-in: set guards.expensiveTaskOptIn \
                     in config.json or pass --allow-expensive (multi-step agent investigation)",
                    spec.kind.as_str()
                ),
                details,
            )));
        }
    }

    if provider.path != crate::model::GenerationPath::Agent {
        // API generators are single-shot; agent-only tasks never
        // reach here (resolve_provider rejects them), and the
        // availability/quota guards below are agent-path concerns.
        return Ok(warnings);
    }

    let kind = provider.agent_kind.clone().unwrap_or_default();

    // 2. Provider availability via herdr agent manifests.
    match options.manifests {
        Some(manifests) => {
            let manifest_kinds: std::collections::BTreeSet<&str> =
                manifests.iter().map(|m| m.agent.as_str()).collect();
            if !kind.is_empty() && !manifest_kinds.contains(kind.as_str()) {
                let mut details = Map::new();
                details.insert("provider".into(), Value::String(provider.id.clone()));
                details.insert("kind".into(), Value::String(kind.clone()));
                details.insert(
                    "available".into(),
                    Value::Array(
                        manifest_kinds
                            .iter()
                            .map(|k| Value::String((*k).to_string()))
                            .collect(),
                    ),
                );
                return Err(PipelineError::Textgen(TextgenError::new(
                    "provider_unavailable",
                    "unavailable",
                    format!(
                        "agent provider \"{}\" is not present in herdr agent manifests",
                        provider.id
                    ),
                    details,
                )));
            }
        }
        None => warnings.push("agent_availability_unverified".to_string()),
    }

    // 3. Optional usage-quota probe (soft dependency on
    //    rebuildup.usage).
    if config.guards.quota.enabled && !kind.is_empty() {
        let probe = make_usage_quota_probe(
            &config.guards.quota,
            options.session.as_deref(),
            options.socket_path.as_deref(),
        );
        match probe(&kind) {
            QuotaProbeResult::Ok {
                max_used_percent,
                window_ids,
            } => {
                if max_used_percent >= config.guards.quota.max_used_percent as f64 {
                    let mut details = Map::new();
                    // TS echoes `result.provider`, which the probe
                    // sets to the probed kind.
                    details.insert("provider".into(), Value::String(kind.clone()));
                    details.insert(
                        "used_percent".into(),
                        crate::input::js_num_value(max_used_percent),
                    );
                    details.insert(
                        "threshold_percent".into(),
                        Value::from(config.guards.quota.max_used_percent),
                    );
                    details.insert(
                        "windows".into(),
                        Value::Array(
                            window_ids.into_iter().map(Value::String).collect(),
                        ),
                    );
                    return Err(PipelineError::Textgen(TextgenError::new(
                        "quota_exceeded",
                        "unavailable",
                        format!(
                            "usage quota for {} is at {}% (threshold {}%); generation blocked",
                            kind,
                            fmt_percent(max_used_percent),
                            config.guards.quota.max_used_percent
                        ),
                        details,
                    )));
                }
            }
            QuotaProbeResult::Unavailable { reason, detail } => {
                warnings.push(format!("quota_check_unavailable: {reason} ({detail})"));
                return Ok(warnings);
            }
        }
    }

    Ok(warnings)
}

/// JS `${n}%` interpolation — integers print without a decimal part,
/// non-integers keep their shortest repr (f64 Display matches JS for
/// the values quota reports).
fn fmt_percent(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}
