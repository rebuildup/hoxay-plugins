//! stdio MCP server core for `rebuildup.mcp`. Port of
//! `plugins/mcp/src/server.ts`.
//!
//! MCP over stdio is newline-delimited JSON-RPC 2.0: one message per
//! line on stdin, one response per line on stdout. stdout is
//! protocol-only; all diagnostics go to stderr. The process lives for
//! one MCP client and exits when stdin closes.
//!
//! Protocol surface (contract `herdr-plugins.mcp/v1`):
//!   - `initialize` / `notifications/*` (ignored)
//!   - `ping`
//!   - `tools/list` / `tools/call` (access-level enforced, contract
//!     error model via `isError` results)
//!   - `resources/list` (empty) / `resources/read` (not found)
//!   - JSON-RPC errors: -32700 parse, -32600 invalid request,
//!     -32601 method not found, -32602 invalid params

use crate::model::{CONTRACT, PLUGIN_ID, PLUGIN_VERSION};
use crate::tools::{all_tool_definitions, call_tool, ToolContext, ToolError};
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};
use std::sync::mpsc;
use std::sync::Arc;

/// MCP protocol revisions this server can speak (newest first).
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

const LATEST_PROTOCOL_VERSION: &str = SUPPORTED_PROTOCOL_VERSIONS[0];

fn negotiate_protocol_version(requested: Option<&Value>) -> String {
    if let Some(s) = requested.and_then(|v| v.as_str()) {
        if SUPPORTED_PROTOCOL_VERSIONS.contains(&s) {
            return s.to_string();
        }
    }
    LATEST_PROTOCOL_VERSION.to_string()
}

fn ok(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: &Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = Map::new();
    error.insert("code".into(), json!(code));
    error.insert("message".into(), json!(message));
    if let Some(d) = data {
        error.insert("data".into(), d);
    }
    json!({"jsonrpc": "2.0", "id": id, "error": Value::Object(error)})
}

/// MCP tool result carrying structured content + text representation.
fn tool_result(payload: Value, is_error: bool, error: Option<&ToolError>) -> Value {
    let doc = if is_error {
        let err = error.expect("is_error implies error");
        let mut e = Map::new();
        e.insert("code".into(), json!(err.code.as_str()));
        e.insert("message".into(), json!(err.message));
        if let Some(d) = &err.details {
            e.insert("details".into(), d.clone());
        }
        json!({
            "contract": CONTRACT,
            "ok": false,
            "error": Value::Object(e),
        })
    } else {
        payload
    };
    let text = serde_json::to_string_pretty(&doc).unwrap_or_else(|_| doc.to_string());
    let mut result = Map::new();
    result.insert(
        "content".into(),
        json!([{"type": "text", "text": text}]),
    );
    result.insert("structuredContent".into(), doc);
    if is_error {
        result.insert("isError".into(), json!(true));
    }
    Value::Object(result)
}

/// Handle one JSON-RPC request; returns the response or None for
/// notifications. Mirrors TS `handleRequest`.
fn handle_request(message: &Value, ctx: &ToolContext) -> Option<Value> {
    let has_id = message.get("id").is_some_and(|v| !v.is_null());
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let method = message.get("method").and_then(|v| v.as_str());

    // Notifications (no id) never get a response.
    if !has_id {
        return None;
    }
    let Some(method) = method else {
        return Some(rpc_error(&id, -32600, "missing method", None));
    };
    let params = message
        .get("params")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    match method {
        "initialize" => {
            let protocol_version = negotiate_protocol_version(params.get("protocolVersion"));
            Some(ok(
                &id,
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {"listChanged": false},
                    },
                    "serverInfo": {"name": PLUGIN_ID, "version": PLUGIN_VERSION},
                    "instructions": "herdr session/plugin read surface (contract herdr-plugins.mcp/v1). Session target was fixed at server start; use herdr_capability to inspect it.",
                }),
            ))
        }
        "ping" => Some(ok(&id, json!({}))),
        "tools/list" => {
            let tools: Vec<Value> = all_tool_definitions()
                .iter()
                .map(|def| {
                    let spec = &crate::model::TOOL_TABLE[def.spec_index];
                    let mut annotations = Map::new();
                    annotations.insert("readOnlyHint".into(), json!(spec.read_only));
                    // Mutations additionally require a non-default access
                    // level; clients can read the floor from the
                    // description/table.
                    if spec.access != crate::model::AccessLevel::ReadOnly {
                        annotations.insert("destructiveHint".into(), json!(true));
                        annotations.insert("openWorldHint".into(), json!(false));
                    }
                    json!({
                        "name": def.name,
                        "description": def.description,
                        "inputSchema": def.input_schema,
                        "annotations": annotations,
                    })
                })
                .collect();
            Some(ok(&id, json!({"tools": tools})))
        }
        "tools/call" => {
            let name = params.get("name").and_then(|v| v.as_str());
            match name {
                Some(n) if !n.is_empty() => {
                    let args = params.get("arguments").cloned();
                    let outcome = call_tool(n, args.as_ref(), ctx);
                    Some(ok(
                        &id,
                        tool_result(
                            outcome.payload,
                            outcome.is_error,
                            outcome.error.as_ref(),
                        ),
                    ))
                }
                _ => Some(rpc_error(
                    &id,
                    -32602,
                    "tools/call requires params.name (string)",
                    None,
                )),
            }
        }
        "resources/list" => Some(ok(&id, json!({"resources": []}))),
        "resources/read" => Some(rpc_error(
            &id,
            -32602,
            "resource not found: rebuildup.mcp exposes no resources in v1",
            None,
        )),
        _ => Some(rpc_error(
            &id,
            -32601,
            &format!("method not found: {}", method),
            None,
        )),
    }
}

/// Run the stdio server until stdin closes. Resolves when the client
/// disconnects — the process then exits normally.
pub fn serve(ctx: ToolContext) {
    eprintln!(
        "[rebuildup.mcp] serve start: contract={} access={} socket={} session={} via={}",
        CONTRACT,
        ctx.access_level.as_str(),
        ctx.socket_path,
        ctx.session_name.as_deref().unwrap_or("(resolved live)"),
        ctx.resolved_via,
    );

    let ctx = Arc::new(ctx);
    let (tx, rx) = mpsc::channel::<String>();

    // Writer thread: stdout is protocol-only.
    let writer = std::thread::spawn(move || {
        let stdout = std::io::stdout();
        let mut out = stdout.lock();
        for line in rx {
            let _ = writeln!(out, "{}", line);
            let _ = out.flush();
        }
    });

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let mut line = String::new();
    let mut pending: Vec<std::thread::JoinHandle<()>> = Vec::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let _ = tx.send(
                    serde_json::to_string(&rpc_error(
                        &Value::Null,
                        -32700,
                        "parse error: invalid JSON",
                        None,
                    ))
                    .unwrap_or_default(),
                );
                continue;
            }
        };
        if !message.is_object() {
            let _ = tx.send(
                serde_json::to_string(&rpc_error(
                    &Value::Null,
                    -32600,
                    "invalid request: expected a JSON-RPC object",
                    None,
                ))
                .unwrap_or_default(),
            );
            continue;
        }
        // Requests are handled concurrently; JSON-RPC ids keep responses
        // matched. Notifications resolve to no output.
        let ctx = Arc::clone(&ctx);
        let tx = tx.clone();
        let request = message.clone();
        pending.push(std::thread::spawn(move || {
            let response = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_request(&request, &ctx)
            }));
            match response {
                Ok(Some(resp)) => {
                    let _ = tx.send(serde_json::to_string(&resp).unwrap_or_default());
                }
                Ok(None) => {}
                Err(_) => {
                    eprintln!("[rebuildup.mcp] handler panic");
                    let id = request.get("id").cloned().unwrap_or(Value::Null);
                    let _ = tx.send(
                        serde_json::to_string(&rpc_error(
                            &id,
                            -32603,
                            "internal error",
                            Some(json!({"cause": "handler panic"})),
                        ))
                        .unwrap_or_default(),
                    );
                }
            }
        }));
    }

    // Close event subscriptions so their sockets don't keep the process
    // alive after the MCP client disconnects (T4, #140).
    ctx.events.close_all();
    // Wait for in-flight handlers (TS awaits all pending tasks), then let
    // the writer thread drain and exit.
    for handle in pending {
        let _ = handle.join();
    }
    drop(tx);
    // Drain remaining queued responses before exiting.
    let _ = writer.join();
    eprintln!("[rebuildup.mcp] serve stop: stdin closed");
}
