//! Infisical provider resolution for rebuildup.secrets (ADR-0027 §1/§3).
//!
//! Resolution shells out to the official `infisical` CLI per invocation:
//!   infisical secrets get <secret> --env <env> --path <path>
//!     --projectId <id> --domain <domain> -o json
//!
//! The plugin never stores Infisical tokens or credentials: the child
//! inherits the caller's environment (same trust domain as running the
//! CLI directly), plus an optional declared `tokenEnv` → `INFISICAL_TOKEN`
//! mapping. Values move only through the child's stdout into memory and
//! then to one of the two legal sinks — they are never written to
//! argv, files, logs, or CLI output.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::config::SecretsConfig;
use crate::model::InfisicalRef;

pub struct ResolveTarget {
    pub reference: InfisicalRef,
    /// Infisical project id (binding override already applied by caller).
    pub project_id: String,
}

pub enum ResolveOutcome {
    Ok { value: String },
    Err {
        status: ResolveStatus,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveStatus {
    Unresolved,
    ProviderUnreachable,
    AuthMissing,
    ProviderError,
}

impl ResolveStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ResolveStatus::Unresolved => "unresolved",
            ResolveStatus::ProviderUnreachable => "provider_unreachable",
            ResolveStatus::AuthMissing => "auth_missing",
            ResolveStatus::ProviderError => "provider_error",
        }
    }
}

#[derive(Default)]
pub struct ProviderOptions {
    /// Override the `infisical` binary (tests / non-PATH installs).
    pub bin: Option<String>,
    /// Per-call timeout; default 20_000 ms.
    pub timeout_ms: Option<u64>,
}

const DEFAULT_TIMEOUT_MS: u64 = 20_000;
/// Sentinel the CLI prints for a missing secret in `-o json` output.
const NOT_FOUND_SENTINEL: &str = "*not found*";
const STDOUT_CAP: usize = 1_000_000;
const STDERR_CAP: usize = 64_000;

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

fn classify_failure(
    exit_code: Option<i32>,
    stderr: &str,
) -> (ResolveStatus, String) {
    let text = stderr.to_lowercase();
    // Provider stderr is used ONLY to classify the failure — it is never
    // emitted. A failing provider can echo secret-shaped material
    // (tokens, values, request dumps) into stderr, and `detail` lands in
    // public CLI envelopes (issue #209, ADR-0027 §3). Detail therefore
    // carries only the exit/signal fact; the classification itself is
    // already expressed by `status`.
    let detail = match exit_code {
        None => "terminated by signal".to_string(),
        Some(code) => format!("exit code {}", code),
    };
    if contains_any(
        &text,
        &[
            "econnrefused",
            "enotfound",
            "eai_again",
            "etimedout",
            "timed out",
            "timedout",
            "time out",
            "network",
            "socket hang up",
            "getaddrinfo",
            "dns",
            "502",
            "503",
            "504",
        ],
    ) {
        return (ResolveStatus::ProviderUnreachable, detail);
    }
    if contains_any(
        &text,
        &[
            "unauthorized",
            "unauthenticated",
            "401",
            "403",
            "forbidden",
            "invalid token",
            "expired token",
            "login",
            "not authenticated",
            "permission denied",
        ],
    ) {
        return (ResolveStatus::AuthMissing, detail);
    }
    if exit_code.is_none() {
        return (
            ResolveStatus::ProviderUnreachable,
            format!("infisical CLI did not exit ({})", detail),
        );
    }
    (ResolveStatus::ProviderError, detail)
}

fn read_capped(mut pipe: impl Read + Send + 'static, cap: usize) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if buf.len() < cap {
                        let room = cap - buf.len();
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Resolve one Infisical reference to its value. The returned `value` is
/// secret material: callers must keep it in memory only and route it to a
/// legal sink (ADR-0027 §3). Error details never contain secret values —
/// on success-path parse anomalies we report structure, not content.
pub fn resolve_secret(
    config: &SecretsConfig,
    target: &ResolveTarget,
    options: &ProviderOptions,
) -> ResolveOutcome {
    let bin = options.bin.clone().unwrap_or_else(|| "infisical".to_string());
    let timeout_ms = options.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    let reference = &target.reference;

    let args = [
        "secrets",
        "get",
        reference.secret.as_str(),
        "--env",
        reference.env.as_str(),
        "--path",
        reference.path.as_str(),
        "--projectId",
        target.project_id.as_str(),
        "--domain",
        config.domain.as_str(),
        "-o",
        "json",
        "--silent",
    ];

    // Optional declared token mapping: config names an env var holding a
    // token; we forward it to the CLI's INFISICAL_TOKEN env contract. The
    // value itself never appears in argv.
    let mut command = Command::new(&bin);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Child inherits the caller's environment by default (same trust
    // domain as running the CLI directly).
    if let Some(token_env) = &config.token_env {
        if !token_env.is_empty() {
            if let Ok(token_value) = std::env::var(token_env) {
                if !token_value.is_empty() {
                    command.env("INFISICAL_TOKEN", token_value);
                }
            }
        }
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ResolveOutcome::Err {
                status: ResolveStatus::ProviderUnreachable,
                detail: format!("failed to spawn infisical CLI: {}", err),
            };
        }
    };

    let stdout_pipe = child.stdout.take().expect("stdout piped");
    let stderr_pipe = child.stderr.take().expect("stderr piped");
    let stdout_reader = read_capped(stdout_pipe, STDOUT_CAP);
    let stderr_reader = read_capped(stderr_pipe, STDERR_CAP);

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break None,
        }
    };

    // Draining readers can block briefly; join with a bounded wait via
    // channel so a wedged provider cannot hang the plugin.
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let out = stdout_reader.join().unwrap_or_default();
        let err = stderr_reader.join().unwrap_or_default();
        let _ = tx.send((out, err));
    });
    let (stdout, stderr) = rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap_or_else(|_| (String::new(), String::new()));

    match status {
        None if Instant::now() >= deadline => ResolveOutcome::Err {
            status: ResolveStatus::ProviderUnreachable,
            detail: format!("infisical secrets get timed out after {}ms", timeout_ms),
        },
        None => ResolveOutcome::Err {
            status: ResolveStatus::ProviderUnreachable,
            detail: "infisical CLI did not exit (terminated by signal)".to_string(),
        },
        Some(exit) => {
            let code = exit.code();
            match code {
                Some(0) => parse_secret_output(&stdout, reference),
                _ => {
                    let (status, detail) = classify_failure(code, &stderr);
                    ResolveOutcome::Err { status, detail }
                }
            }
        }
    }
}

fn parse_secret_output(stdout: &str, reference: &InfisicalRef) -> ResolveOutcome {
    let entries: Value = match serde_json::from_str(stdout) {
        Ok(v) => v,
        Err(_) => {
            return ResolveOutcome::Err {
                status: ResolveStatus::ProviderError,
                detail: "infisical returned non-JSON output for secrets get -o json".to_string(),
            };
        }
    };
    let list: Vec<&Value> = match &entries {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    let match_entry = list
        .iter()
        .find(|e| e.is_object())
        .copied();
    let secret_value = match_entry.and_then(|e| e.get("secretValue")).and_then(Value::as_str);
    match secret_value {
        None => ResolveOutcome::Err {
            status: ResolveStatus::Unresolved,
            detail: "provider returned no secret entry".to_string(),
        },
        Some(value) if value == NOT_FOUND_SENTINEL => ResolveOutcome::Err {
            status: ResolveStatus::Unresolved,
            detail: format!(
                "secret {} not found at {}:{}",
                reference.secret, reference.env, reference.path
            ),
        },
        Some(value) => ResolveOutcome::Ok {
            value: value.to_string(),
        },
    }
}

pub struct ProbeResult {
    pub reachable: bool,
    pub status: &'static str,
    pub detail: Option<String>,
}

/// Cheap provider reachability/auth probe: resolve a guaranteed-absent
/// sentinel secret. `*not found*` proves server reachability + working
/// auth without touching a real value.
pub fn probe_provider(
    config: &SecretsConfig,
    target: &ResolveTarget,
    options: &ProviderOptions,
) -> ProbeResult {
    let probe_ref = InfisicalRef {
        env: target.reference.env.clone(),
        path: target.reference.path.clone(),
        secret: "__REBuildup_SECRETS_PROBE_000__".to_string(),
    };
    let probe_target = ResolveTarget {
        reference: probe_ref,
        project_id: target.project_id.clone(),
    };
    match resolve_secret(config, &probe_target, options) {
        ResolveOutcome::Ok { .. } | ResolveOutcome::Err { status: ResolveStatus::Unresolved, .. } => {
            // Any structured provider answer — including the `*not found*`
            // sentinel for our guaranteed-absent probe name — proves the server
            // is reachable and credentials work, without touching a real value.
            ProbeResult {
                reachable: true,
                status: "ok",
                detail: None,
            }
        }
        ResolveOutcome::Err { status, detail } => ProbeResult {
            reachable: status != ResolveStatus::ProviderUnreachable,
            status: status.as_str(),
            detail: if detail.is_empty() { None } else { Some(detail) },
        },
    }
}
