//! rebuildup.mcp CLI — discovery and the stdio MCP server entrypoint
//! for contract `herdr-plugins.mcp/v1`. Port of `plugins/mcp/src/cli.ts`.
//!
//! Discovery commands emit a single JSON document on stdout; `serve`
//! keeps stdout protocol-only (JSON-RPC) and logs to stderr. Exit code
//! 0 on success, 1 on handled errors, 2 on usage.

use crate::model::*;
use crate::plugincli;
use crate::server;
use crate::session::{resolve_target, ResolvedTarget, SessionTargetOptions};
use crate::tools::default_tool_context;
use hoxay_herdr_client::dirs::plugin_dirs;
use serde_json::{json, Value};
use std::io::Write;
use std::process::exit;

pub(crate) struct CliOptions {
    pub(crate) command: String,
    pub(crate) session: Option<String>,
    pub(crate) socket_path: Option<String>,
    pub(crate) access_level: AccessLevel,
}

fn fail(message: &str, code: i32) -> ! {
    let doc = json!({
        "contract": CONTRACT,
        "ok": false,
        "error": {"code": if code == 2 { "usage" } else { "error" }, "message": message},
    });
    eprintln!("{}", serde_json::to_string(&doc).unwrap_or_default());
    exit(code);
}

fn parse_args(argv: &[String]) -> CliOptions {
    let command = argv.first().cloned().unwrap_or_else(|| "help".into());
    let mut options = CliOptions {
        command,
        session: None,
        socket_path: None,
        access_level: DEFAULT_ACCESS_LEVEL,
    };
    let mut i = 1;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--session" {
            i += 1;
            options.session = argv.get(i).cloned();
        } else if arg == "--socket" {
            i += 1;
            options.socket_path = argv.get(i).cloned();
        } else if arg == "--access-level" {
            i += 1;
            let value = argv.get(i).map(|s| s.as_str()).unwrap_or("");
            match AccessLevel::parse(value) {
                Some(level) => options.access_level = level,
                None => fail(
                    &format!(
                        "unknown --access-level: {} (expected {})",
                        value,
                        ACCESS_LEVELS.join("|")
                    ),
                    2,
                ),
            }
        } else {
            fail(&format!("unknown argument: {}", arg), 2);
        }
        i += 1;
    }
    options
}

fn emit(document: &Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(document).unwrap_or_default()
    );
}

/// Contract-order resolution (ADR-0025 §4): --socket > --session > env > default.
fn resolved_target(options: &CliOptions) -> ResolvedTarget {
    resolve_target(&SessionTargetOptions {
        socket_path: options.socket_path.clone(),
        session: options.session.clone(),
    })
}

fn probe_session(options: &CliOptions) -> Value {
    let target = resolved_target(options);
    // TS probeSession goes through sessionSnapshot→socketFor→resolveTarget:
    // an explicit target contradicting ambient HERDR_* fails closed, and
    // String(err) renders "TargetResolutionError: <message>".
    let socket = match hoxay_herdr_client::target::resolve_target(
        &hoxay_herdr_client::target::ResolveTargetOptions {
            socket_path: Some(target.socket_path.clone()),
            session: None,
            mutation: false,
        },
    ) {
        Ok(t) => t.socket_path,
        Err(e) => {
            return json!({"reachable": false, "error": format!("TargetResolutionError: {}", e.message)})
        }
    };
    let result =
        hoxay_herdr_client::request(&socket, "session.snapshot", json!({}), 2000);
    match result {
        Ok(raw) => {
            let doc = crate::events::normalized_snapshot_doc(&raw);
            match doc
                .get("session")
                .and_then(|s| s.get("name"))
                .and_then(|v| v.as_str())
            {
                Some(name) => json!({"reachable": true, "session_name": name}),
                None => json!({"reachable": true}),
            }
        }
        Err(err) => json!({"reachable": false, "error": err.to_string()}),
    }
}

/// Sibling-plugin availability for the contracts this plugin consumes/plans.
fn plugin_availability_report() -> Vec<Value> {
    let mut entries = Vec::new();
    for (plugin_id, contract) in plugincli::READ_PLUGIN_CONTRACTS
        .iter()
        .chain(plugincli::MUTATION_PLUGIN_CONTRACTS.iter())
    {
        match plugincli::resolve_plugin_source(plugin_id) {
            plugincli::ResolvePluginResult::Ok(source) => entries.push(json!({
                "plugin": plugin_id,
                "contract": contract,
                "available": true,
                "resolved_via": source.resolved_via,
            })),
            plugincli::ResolvePluginResult::Err { error } => entries.push(json!({
                "plugin": plugin_id,
                "contract": contract,
                "available": false,
                "error": error,
            })),
        }
    }
    entries
}

/// The `capability` document as a Value — shared by the CLI emit path
/// and the in-process TUI load (ADR-0036 pattern).
pub(crate) fn capability_document(options: &CliOptions) -> Value {
    let session = probe_session(options);
    let target = resolved_target(options);
    json!({
        "contract": CONTRACT,
        "contract_status": CONTRACT_STATUS,
        "surfaces": surface_status(),
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "build": hoxay_herdr_client::plugin_build_info!(),
        "commands": ["capability", "serve", "help"],
        "actions": [],
        "events": [],
        "startup": [],
        "state_file": Value::Null,
        "config_dir": plugin_dirs(PLUGIN_ID, None, None).config_dir.to_string_lossy(),
        "socket": target.socket_path,
        "session_resolution": {
            "resolved_via": target.resolved_via,
            "session_name_flag": target.session_name,
            "rule": "--socket > --session/HERDR_SESSION > HERDR_SOCKET_PATH > default; pane env ignored",
        },
        "session": session,
        "access_levels": {
            "levels": ACCESS_LEVELS,
            "default": DEFAULT_ACCESS_LEVEL.as_str(),
            "semantics": "read-only: read tools only; supervised: + mutations with identity echo and stale guards (provider permission mode capped); full: + environment-level operations. Below-level mutation calls fail capability_denied.",
            "t3_mapping": {
                "read-only": "read-only",
                "supervised": "approval-required..auto band",
                "full": "full-access",
            },
        },
        "negotiated_access_level": options.access_level.as_str(),
        "tools": tool_definition_json(),
        "plugins": plugin_availability_report(),
        "error_codes": ERROR_CODES,
        "upstream_gaps": upstream_gaps(),
        "remote": {
            "status": "excluded_v1",
            "tracking": "herdrdev/herdr#6199",
            "note": "no inbound HTTP/OAuth in herdr; local stdio only, no bespoke public server",
        },
        "state": "no durable state in v1 (per-client stdio process; ADR-0025 §5)",
    })
}

fn cmd_capability(options: &CliOptions) {
    emit(&capability_document(options));
}

/// TUI entry: capability document with default resolution (no flags).
pub(crate) fn capability_payload() -> Value {
    capability_document(&CliOptions {
        command: "capability".to_string(),
        session: None,
        socket_path: None,
        access_level: DEFAULT_ACCESS_LEVEL,
    })
}

fn cmd_serve(options: &CliOptions) {
    let target = resolved_target(options);
    let ctx = default_tool_context(&target, options.access_level);
    server::serve(ctx);
}

const USAGE: &str = "rebuildup.mcp — outside-agent MCP surface (contract herdr-plugins.mcp/v1, stable)\n\nUsage:\n  mcp capability [--session NAME] [--socket PATH] [--access-level L]\n  mcp serve [--session NAME] [--socket PATH] [--access-level L]\n  mcp help\n\nAccess levels: read-only | supervised | full (default read-only)\n\nSession resolution: --socket > --session/HERDR_SESSION > HERDR_SOCKET_PATH\n> default session socket. Pane env vars are ignored (ADR-0025 §4).\nAn MCP client with no ambient herdr env must pass --session/--socket\n(or set HERDR_SESSION/HERDR_SOCKET_PATH) in its server config.\n\nserve is a per-client stdio MCP server (newline-delimited JSON-RPC);\nstdout is protocol-only, diagnostics go to stderr. Event subscriptions\nare in-process tools (events_subscribe/poll/wait/unsubscribe) that die\nwith the client process; disconnects surface as gap+resync notices.\nRemote HTTP/OAuth is an upstream gap (herdrdev/herdr#6199), out of v1.\n";

pub fn run_cli(args: &[String]) -> i32 {
    let options = parse_args(args);
    match options.command.as_str() {
        "capability" => cmd_capability(&options),
        "serve" => cmd_serve(&options),
        "help" | "--help" | "-h" => {
            print!("{}", USAGE);
            let _ = std::io::stdout().flush();
        }
        other => fail(&format!("unknown command: {}\n\n{}", other, USAGE), 2),
    }
    0
}
