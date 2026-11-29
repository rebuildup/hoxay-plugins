//! Optional usage-quota guard for rebuildup.textgen (Issue #109, T3)
//! — native Rust port of `quota.ts`.
//!
//! `review_guide` is a multi-step read-only investigation: it
//! consumes a provider subscription like any agent turn, so before
//! spawning the dedicated pane the plugin may consult
//! `rebuildup.usage`'s read-only `quota` command
//! (`herdr-plugins.usage/v1`) for the resolved agent kind. This is a
//! *soft* dependency by contract:
//!
//! - the usage plugin is never required — an unresolvable root, a
//!   non-zero exit, a contract mismatch, or a non-`ok` provider
//!   status all degrade to a structured "unavailable" result that
//!   the caller turns into a warning, never a hard failure;
//! - only the public CLI contract is consumed (same cross-plugin
//!   pattern as gitcontext.ts, ADR-0013); the child's
//!   HERDR_PLUGIN_* env is scrubbed and pinned to the usage plugin
//!   dirs;
//! - quota *values* are used only for the threshold comparison —
//!   they are never persisted, and only provider/status/percent
//!   appear in errors and warnings.

use serde_json::{Map, Value};

use crate::config::QuotaGuardConfig;
use crate::pluginroot::{
    resolve_plugin_root, run_plugin_cli, PluginCliCallOptions, PluginCliRunResult,
};

pub const USAGE_PLUGIN_ID: &str = "rebuildup.usage";
pub const USAGE_CONTRACT: &str = "herdr-plugins.usage/v1";

/// Outcome of one quota probe; `unavailable` covers every soft
/// failure.
#[derive(Debug, Clone)]
pub enum QuotaProbeResult {
    Ok {
        /// Highest `used_percent` across the provider's reported
        /// windows.
        max_used_percent: f64,
        /// Window ids that reached the max (for error details).
        window_ids: Vec<String>,
    },
    Unavailable {
        /// Machine-stable reason: unsupported | no_credential | … |
        /// probe_failed.
        reason: String,
        detail: String,
    },
}

impl QuotaProbeResult {
    pub fn is_ok(&self) -> bool {
        matches!(self, QuotaProbeResult::Ok { .. })
    }
}

fn is_record(value: &Value) -> bool {
    value.is_object()
}

///
/// Extract the max `used_percent` for `kind` from a `quota` command
/// payload. Pure — separated from the spawn so tests can feed
/// fixtures. Returns None when the provider is absent; `Err(reason)`
/// when the provider reports a non-ok status.
pub fn parse_usage_quota_payload(
    json: &Value,
    kind: &str,
) -> Option<std::result::Result<(f64, Vec<String>), String>> {
    if json.get("contract").and_then(|c| c.as_str()) != Some(USAGE_CONTRACT) {
        return None;
    }
    let providers = json
        .get("providers")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    let entry = providers.iter().find(|p| {
        is_record(p)
            && (p.get("provider").and_then(|v| v.as_str()) == Some(kind)
                || p.get("provider").and_then(|v| v.as_str()) == Some(&format!("agent:{kind}")))
    })?;
    let status = entry
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("unknown")
        .to_string();
    if status != "ok" {
        return Some(Err(status));
    }
    let windows = entry
        .get("windows")
        .and_then(|w| w.as_array())
        .cloned()
        .unwrap_or_default();
    let mut max = 0.0f64;
    let mut window_ids: Vec<String> = Vec::new();
    for w in &windows {
        if !is_record(w) {
            continue;
        }
        let pct = match w.get("used_percent").and_then(|v| v.as_f64()) {
            Some(p) => p,
            None => continue,
        };
        if pct > max {
            max = pct;
            window_ids.clear();
            if let Some(id) = w.get("id").and_then(|v| v.as_str()) {
                window_ids.push(id.to_string());
            }
        } else if pct == max {
            if let Some(id) = w.get("id").and_then(|v| v.as_str()) {
                window_ids.push(id.to_string());
            }
        }
    }
    Some(Ok((max, window_ids)))
}

#[derive(Debug, Clone, Default)]
pub struct UsageQuotaProbeOptions {
    /// Explicit usage plugin root (config
    /// `guards.quota.usagePluginRoot`).
    pub usage_plugin_root: Option<String>,
    /// Guard timeout; also bounds the child process.
    pub timeout_ms: u64,
    pub session: Option<String>,
    pub socket_path: Option<String>,
}

fn unavailable(reason: &str, detail: impl Into<String>) -> QuotaProbeResult {
    QuotaProbeResult::Unavailable {
        reason: reason.to_string(),
        detail: detail.into(),
    }
}

///
/// Probe the usage plugin's `quota` command for one agent kind.
/// Every failure path returns `Unavailable` — the guard treats
/// "cannot check" as "proceed with a warning", never as a block.
pub fn probe_usage_quota(kind: &str, options: &UsageQuotaProbeOptions) -> QuotaProbeResult {
    let resolved = resolve_plugin_root(USAGE_PLUGIN_ID, options.usage_plugin_root.as_deref());
    let root = match resolved.root() {
        Some(r) => r.to_path_buf(),
        None => {
            return unavailable(
                "plugin_unresolved",
                resolved.error().unwrap_or("plugin not found"),
            );
        }
    };

    let args = vec!["quota".to_string(), "--provider".to_string(), kind.to_string()];
    let call = PluginCliCallOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        timeout_ms: Some(options.timeout_ms),
    };
    let result: PluginCliRunResult = match run_plugin_cli(&root, USAGE_PLUGIN_ID, &args, &call) {
        Ok(r) => r,
        Err(e) => return unavailable("probe_failed", e.to_string()),
    };

    let json = match (&result.json, result.status == 0) {
        (Some(j), true) => j.clone(),
        _ => {
            let detail = {
                let t = result.stderr.trim();
                if t.is_empty() {
                    format!("exit {}", result.status)
                } else {
                    t.chars().take(200).collect::<String>()
                }
            };
            return unavailable("probe_failed", detail);
        }
    };

    match parse_usage_quota_payload(&json, kind) {
        None => unavailable(
            "contract_mismatch",
            format!(
                "usage plugin returned unexpected payload (contract {})",
                match json.get("contract") {
                    None => "undefined".to_string(),
                    Some(v) => js_string_value(v),
                }
            ),
        ),
        Some(Err(reason)) => unavailable(
            &reason,
            format!("usage plugin reports {reason} for {kind}"),
        ),
        Some(Ok((max_used_percent, window_ids))) => QuotaProbeResult::Ok {
            max_used_percent,
            window_ids,
        },
    }
}

/// JS `String(value)` for arbitrary JSON — used where the TS code
/// interpolates `String(json.contract)`.
fn js_string_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => crate::input::js_string(&Value::Number(n.clone())),
        Value::Array(_) | Value::Object(_) => "[object Object]".to_string(),
    }
}

/// Build the default probe bound to guard config + call options.
pub fn make_usage_quota_probe<'a>(
    config: &'a QuotaGuardConfig,
    session: Option<&'a str>,
    socket_path: Option<&'a str>,
) -> impl Fn(&str) -> QuotaProbeResult + 'a {
    let config = config.clone();
    let session = session.map(|s| s.to_string());
    let socket_path = socket_path.map(|s| s.to_string());
    move |kind: &str| {
        probe_usage_quota(
            kind,
            &UsageQuotaProbeOptions {
                usage_plugin_root: config.usage_plugin_root.clone(),
                timeout_ms: config.timeout_ms,
                session: session.clone(),
                socket_path: socket_path.clone(),
            },
        )
    }
}

/// Serialize a probe result for error details (windows/provider only,
/// never raw quota payloads).
pub fn quota_probe_error_fields(result: &QuotaProbeResult) -> Map<String, Value> {
    let mut m = Map::new();
    match result {
        QuotaProbeResult::Unavailable { reason, detail } => {
            m.insert("reason".into(), Value::String(reason.clone()));
            m.insert("detail".into(), Value::String(detail.clone()));
        }
        QuotaProbeResult::Ok { .. } => {}
    }
    m
}
