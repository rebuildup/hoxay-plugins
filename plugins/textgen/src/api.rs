//! API-generator execution path for rebuildup.textgen (ADR-0018) —
//! native Rust port of `api.ts`.
//!
//! Opt-in HTTP text generation against OpenAI, Anthropic, or any
//! OpenAI-compatible endpoint. The API key is resolved per
//! invocation (env var or config-dir key file), used only as a
//! request credential, and never appears in output, errors, state,
//! or logs.

use serde_json::{Map, Value};

use crate::config::{resolve_api_key, ApiGeneratorConfig};
use crate::model::{PipelineError, PipelineResult, TextgenError};
use crate::prompts::BuiltPrompt;

const DEFAULT_TIMEOUT_MS: u64 = 60_000;

///
/// Endpoint policy (ADR-0018): https everywhere; plain http is
/// allowed only for loopback hosts (local OpenAI-compatible servers
/// such as Ollama/LM Studio). Anything else is rejected before a key
/// is read.
pub fn endpoint_allowed(endpoint: &str) -> (bool, Option<String>) {
    // Minimal URL parse: scheme://host[:port]/path — enough for the
    // policy check without a full URL crate.
    let Some(scheme_end) = endpoint.find("://") else {
        return (false, Some("endpoint is not a valid URL".to_string()));
    };
    let scheme = &endpoint[..scheme_end];
    let rest = &endpoint[scheme_end + 3..];
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    // Strip userinfo and port for the host check.
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(bracket_end) = hostport.find(']') {
        // [v6]:port or [v6]
        if hostport.starts_with('[') {
            &hostport[1..bracket_end]
        } else {
            hostport.split(':').next().unwrap_or(hostport)
        }
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    let _ = scheme_end;

    // TS uses `new URL(endpoint)` — invalid URLs throw. Require a
    // non-empty host for http(s).
    if host.is_empty() {
        return (false, Some("endpoint is not a valid URL".to_string()));
    }
    if scheme.eq_ignore_ascii_case("https") {
        return (true, None);
    }
    if scheme.eq_ignore_ascii_case("http") {
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host == "127.0.0.1"
            || host == "::1"
            || host == "[::1]";
        if loopback {
            return (true, None);
        }
        return (
            false,
            Some("plain http is only allowed for loopback endpoints".to_string()),
        );
    }
    (
        false,
        Some(format!("unsupported URL scheme \"{scheme}:\"")),
    )
}

/// Build the request URL for a generator kind from its base
/// endpoint.
pub fn api_request_url(generator: &ApiGeneratorConfig) -> String {
    let base = generator.endpoint.trim_end_matches('/');
    if generator.kind == crate::config::ApiGeneratorKind::Anthropic {
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    } else {
        // openai / openai-compatible
        if base.ends_with("/v1") {
            format!("{base}/chat/completions")
        } else {
            format!("{base}/v1/chat/completions")
        }
    }
}

fn build_request_body(
    generator: &ApiGeneratorConfig,
    model: &str,
    prompt: &BuiltPrompt,
    api_key: &str,
) -> (String, Vec<(String, String)>, String) {
    let url = api_request_url(generator);
    if generator.kind == crate::config::ApiGeneratorKind::Anthropic {
        let body = serde_json::json!({
            "model": model,
            "max_tokens": generator.max_tokens.unwrap_or(4096),
            "system": prompt.system,
            "messages": [{"role": "user", "content": prompt.user}],
        });
        (
            url,
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("x-api-key".to_string(), api_key.to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
            ],
            serde_json::to_string(&body).unwrap_or_default(),
        )
    } else {
        let body = serde_json::json!({
            "model": model,
            "messages": [
                {"role": "system", "content": prompt.system},
                {"role": "user", "content": prompt.user},
            ],
        });
        (
            url,
            vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("authorization".to_string(), format!("Bearer {api_key}")),
            ],
            serde_json::to_string(&body).unwrap_or_default(),
        )
    }
}

fn as_record(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

/// Extract generated text from a provider response; None when
/// absent.
pub fn extract_api_text(generator: &ApiGeneratorConfig, body: &Value) -> Option<String> {
    let root = as_record(body);
    if generator.kind == crate::config::ApiGeneratorKind::Anthropic {
        let content = root.get("content").and_then(|c| c.as_array());
        let texts: Vec<String> = content
            .map(|arr| {
                arr.iter()
                    .filter_map(|part| {
                        let rec = as_record(part);
                        if rec.get("type").and_then(|t| t.as_str()) == Some("text") {
                            rec.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        return if texts.is_empty() {
            None
        } else {
            Some(texts.join("\n"))
        };
    }
    let choices = root.get("choices").and_then(|c| c.as_array());
    let first = choices.and_then(|c| c.first()).cloned().unwrap_or(Value::Null);
    let message = as_record(&first["message"]);
    match message.get("content") {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Array(parts)) => {
            let texts: Vec<String> = parts
                .iter()
                .filter_map(|part| {
                    let rec = as_record(part);
                    if rec.get("type").and_then(|t| t.as_str()) == Some("text") {
                        rec.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            if texts.is_empty() {
                None
            } else {
                Some(texts.join("\n"))
            }
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub struct ApiExecParams {
    pub generator: ApiGeneratorConfig,
    pub model: String,
    pub prompt: BuiltPrompt,
    pub timeout_ms: Option<u64>,
    pub config_dir: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ApiExecResult {
    pub text: String,
    pub model: String,
    pub endpoint: String,
}

/// Injectable HTTP caller — the TS `fetchImpl` seam. Tests stub
/// this; production uses `ureq`.
pub trait HttpFetch {
    /// POST `body` to `url` with `headers`; returns (status, body
    /// text). Errors are transport-level (mapped to
    /// api_request_failed by the caller).
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
        timeout_ms: u64,
    ) -> std::result::Result<(u16, String), String>;
}

/// Default fetch via ureq (already a workspace dep for usage).
pub struct UreqFetch;

impl HttpFetch for UreqFetch {
    fn post(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
        timeout_ms: u64,
    ) -> std::result::Result<(u16, String), String> {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_millis(timeout_ms))
            .build();
        let mut req = agent.post(url);
        for (k, v) in headers {
            req = req.set(k, v);
        }
        match req.send_string(body) {
            Ok(resp) => {
                let status = resp.status();
                let text = resp.into_string().unwrap_or_default();
                Ok((status, text))
            }
            Err(ureq::Error::Status(code, resp)) => {
                // ureq returns Err for non-2xx — the TS code checks
                // response.status itself, so surface status+body the
                // same way.
                let text = resp.into_string().unwrap_or_default();
                Ok((code, text))
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

use std::time::Duration;

fn api_err_details(
    code: &str,
    kind: &str,
    message: impl Into<String>,
    details: Map<String, Value>,
) -> PipelineError {
    PipelineError::Textgen(TextgenError::new(code, kind, message, details))
}

///
/// Run one generation against an API generator. Throws
/// TextgenError with codes: `provider_endpoint_insecure`,
/// `no_credential`, `api_request_failed`, `api_bad_response`.
/// Error details never contain the API key or response bodies.
pub fn execute_api_prompt<F: HttpFetch + ?Sized>(
    params: &ApiExecParams,
    fetch: &F,
) -> PipelineResult<ApiExecResult> {
    let generator = &params.generator;
    let (allowed, reason) = endpoint_allowed(&generator.endpoint);
    if !allowed {
        return Err(api_err_details(
            "provider_endpoint_insecure",
            "policy",
            format!(
                "api generator \"{}\" endpoint rejected: {}",
                generator.id,
                reason.unwrap_or_default()
            ),
            {
                let mut d = Map::new();
                d.insert("generator".into(), Value::String(generator.id.clone()));
                d
            },
        ));
    }

    let api_key = match resolve_api_key(generator, params.config_dir.as_deref()) {
        Some(k) => k,
        None => {
            return Err(api_err_details(
                "no_credential",
                "unavailable",
                format!(
                    "api generator \"{}\" has no credential: set env {} or <config>/keys/{}.key",
                    generator.id,
                    generator.key_env.as_deref().unwrap_or("(default key env)"),
                    generator.id
                ),
                {
                    let mut d = Map::new();
                    d.insert("generator".into(), Value::String(generator.id.clone()));
                    d
                },
            ));
        }
    };

    let (url, headers, body) =
        build_request_body(generator, &params.model, &params.prompt, &api_key);
    let timeout_ms = params.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);

    let (status, text) = fetch.post(&url, &headers, &body, timeout_ms).map_err(|e| {
        let msg: String = e.chars().take(200).collect();
        api_err_details(
            "api_request_failed",
            "provider_error",
            format!("api generator \"{}\" request failed: {msg}", generator.id),
            {
                let mut d = Map::new();
                d.insert("generator".into(), Value::String(generator.id.clone()));
                d
            },
        )
    })?;

    if !(200..300).contains(&status) {
        // Status only — provider error bodies can echo request
        // context.
        return Err(api_err_details(
            "api_request_failed",
            "provider_error",
            format!("api generator \"{}\" returned HTTP {status}", generator.id),
            {
                let mut d = Map::new();
                d.insert("generator".into(), Value::String(generator.id.clone()));
                d.insert("status".into(), Value::from(status as u64));
                d
            },
        ));
    }

    let body_json: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            return Err(api_err_details(
                "api_bad_response",
                "provider_error",
                format!(
                    "api generator \"{}\" returned a non-JSON response",
                    generator.id
                ),
                {
                    let mut d = Map::new();
                    d.insert("generator".into(), Value::String(generator.id.clone()));
                    d
                },
            ));
        }
    };

    let extracted = extract_api_text(generator, &body_json);
    match extracted {
        Some(t) if !t.trim().is_empty() => Ok(ApiExecResult {
            text: t,
            model: params.model.clone(),
            endpoint: generator.endpoint.clone(),
        }),
        _ => Err(api_err_details(
            "api_bad_response",
            "provider_error",
            format!(
                "api generator \"{}\" response contained no text",
                generator.id
            ),
            {
                let mut d = Map::new();
                d.insert("generator".into(), Value::String(generator.id.clone()));
                d
            },
        )),
    }
}
