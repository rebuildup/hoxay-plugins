//! `watch-next-prompt` for rebuildup.textgen — native Rust port of
//! `watch.ts`.
//!
//! Subscribes to herdr's `pane.agent_status_changed` events over
//! `events.subscribe` and, on a `working → idle|done` transition of
//! the watched pane, generates one `next_prompt` candidate through
//! the same ADR-0017 agent-pane path as `generate` — dedicated
//! workspace, prompt, read, marker extraction, cleanup. The plugin's
//! job ends at generation + recording: the validated prompt is
//! reported back as pane metadata (`textgen_next_prompt`) and a
//! JSONL event; presenting it is the caller's side.
//!
//! Honesty rules (unchanged from TS):
//! - only a *observed* `working → idle|done` transition triggers —
//!   the watcher never guesses turn boundaries from pane text;
//! - per-trigger failures are emitted as `next_prompt.error` events
//!   and never kill the watch; transport/subscription failures end
//!   it;
//! - generations are sequential (one in-flight max) and debounced
//!   per pane, so a flapping status cannot spawn concurrent agent
//!   panes;
//! - interrupt (SIGINT/SIGTERM) closes the subscription; an
//!   in-flight generation is bounded by its own timeout and its
//!   workspace is always cleaned up by the agent executor.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Map, Value};

use crate::agent::AgentTransport;
use crate::generate::{GenerateOptions, GenerateSuccess};
use crate::input::js_len;
use crate::model::{PipelineError, PipelineResult, TaskKind, CONTRACT};
use crate::providers::AgentManifestEntry;
use hoxay_herdr_client::socket::Subscription;

/// Set by the SIGINT/SIGTERM handler installed by the CLI; the poll
/// loop observes it and closes the subscription (the TS handler
/// calls `source.close()` directly — the flag is the signal-safe
/// equivalent).
pub static WATCH_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Install the SIGINT/SIGTERM handlers once. Idempotent.
/// `low_level::register` is the cross-platform surface (libc::signal
/// is unix-only); actions run on the registry's dispatcher, so the
/// atomic store is safe.
pub fn install_signal_handlers() {
    unsafe {
        let _ = signal_hook::low_level::register(signal_hook::consts::SIGINT, || {
            WATCH_STOP_REQUESTED.store(true, Ordering::Relaxed);
        });
        let _ = signal_hook::low_level::register(signal_hook::consts::SIGTERM, || {
            WATCH_STOP_REQUESTED.store(true, Ordering::Relaxed);
        });
    }
}

#[derive(Debug, Clone)]
pub struct WatchNextPromptOptions<'a> {
    /// Pane whose agent_status transitions trigger generation.
    pub pane_id: String,
    pub config: &'a crate::config::TextgenConfig,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub timeout_ms: Option<u64>,
    pub manifests: Option<&'a [AgentManifestEntry]>,
    pub allow_expensive: bool,
    /// Static task input; when None each trigger reads the pane's
    /// recent terminal text as the context.
    pub input: Option<Value>,
    /// Lines of pane scrollback used as context.
    pub read_lines: Option<u64>,
    /// Minimum ms between generations for this pane.
    pub debounce_ms: Option<u64>,
    /// Stop after N handled triggers (None = unlimited).
    pub max_triggers: Option<u64>,
    /// Stop after the first handled trigger.
    pub once: bool,
    pub cwd: Option<String>,
    pub session: Option<String>,
    pub socket_path: Option<String>,
}

/// JSONL sink — the CLI prints compact JSON + newline.
pub type EmitFn<'a> = dyn Fn(&Value) + 'a;

/// Injectable generation seam (tests); production wraps
/// `generate()` with the watch's transport/manifests/session.
pub type GenerateFn<'a> =
    dyn Fn(&GenerateOptions) -> PipelineResult<GenerateSuccess> + 'a;

/// Injectable metadata reporter (tests); production calls
/// `pane.report_metadata` with source `rebuildup.textgen`.
pub type ReportMetadataFn<'a> =
    dyn Fn(&str, &Map<String, Value>) -> PipelineResult<()> + 'a;

/// Injectable context reader (tests); default = `pane.read` recent
/// text.
pub type ReadContextFn<'a> = dyn Fn(&str, u64) -> PipelineResult<String> + 'a;

/// Clock override for debounce/tests — epoch millis.
pub type NowFn<'a> = dyn Fn() -> i64 + 'a;

pub struct WatchDeps<'a> {
    /// herdr Socket transport (pane.read, session.snapshot seeding).
    pub transport: &'a dyn AgentTransport,
    pub generate: &'a GenerateFn<'a>,
    pub report_metadata: Option<&'a ReportMetadataFn<'a>>,
    pub emit: &'a EmitFn<'a>,
    pub read_context: Option<&'a ReadContextFn<'a>>,
    pub now: &'a NowFn<'a>,
}

#[derive(Debug, Clone)]
pub struct WatchSummary {
    pub pane_id: String,
    pub triggers: u64,
    pub generated: u64,
    pub errors: u64,
    pub skipped: u64,
    pub stopped: &'static str, // "signal" | "stream_end" | "max_triggers" | "once"
}

const TRIGGER_STATUSES: &[&str] = &["idle", "done"];
const WORKING_STATUS: &str = "working";
const NEXT_PROMPT_METADATA_TOKEN: &str = "textgen_next_prompt";
const STATUS_CHANGED_EVENT: &str = "pane.agent_status_changed";
const DEFAULT_DEBOUNCE_MS: u64 = 5_000;

fn is_record(value: &Value) -> bool {
    value.is_object()
}

/// herdr emits both dotted and snake_case event names on the wire.
fn is_status_changed_event(raw: &str) -> bool {
    raw == STATUS_CHANGED_EVENT || raw == "pane_agent_status_changed"
}

/// Extract `{pane_id, agent_status}` from an event data payload.
fn status_change(data: &Value) -> Option<(String, String)> {
    if !is_record(data) {
        return None;
    }
    let pane_id = data.get("pane_id").and_then(|v| v.as_str())?;
    let status = data
        .get("agent_status")
        .and_then(|v| v.as_str())
        .or_else(|| data.get("status").and_then(|v| v.as_str()))?;
    Some((pane_id.to_string(), status.to_string()))
}

fn emit_line(emit: &EmitFn<'_>, mut fields: Map<String, Value>) {
    let mut obj = Map::new();
    obj.insert("contract".into(), Value::String(CONTRACT.to_string()));
    obj.append(&mut fields);
    emit(&Value::Object(obj));
}

fn event_line(
    emit: &EmitFn<'_>,
    kind: &str,
    pane_id: &str,
    extra: Map<String, Value>,
) {
    let mut fields = Map::new();
    fields.insert("type".into(), Value::String(kind.to_string()));
    fields.insert("pane_id".into(), Value::String(pane_id.to_string()));
    fields.extend(extra);
    emit_line(emit, fields);
}

///
/// Seed last-known statuses from `session.snapshot`. Tolerant of
/// both the normalized map shape and the raw array shape; failure →
/// empty seed (first observed transition still requires a prior
/// `working`, so a missed seed can only *delay* a trigger, never
/// invent one).
fn seed_statuses(transport: &dyn AgentTransport) -> HashMap<String, String> {
    let mut statuses = HashMap::new();
    let Ok(result) = transport.call("session.snapshot", Value::Object(Map::new())) else {
        return statuses;
    };
    let root = if is_record(&result) { &result } else { &Value::Null };
    let snapshot = root
        .get("snapshot")
        .filter(|v| v.is_object())
        .unwrap_or(root);
    let agents = snapshot.get("agents").cloned().unwrap_or(Value::Null);
    let mut entries: Vec<(String, Value)> = Vec::new();
    match &agents {
        Value::Array(arr) => {
            for a in arr {
                if is_record(a) {
                    if let Some(pid) = a.get("pane_id").and_then(|v| v.as_str()) {
                        entries.push((pid.to_string(), a.clone()));
                    }
                }
            }
        }
        Value::Object(map) => {
            for (pane_id, a) in map {
                entries.push((pane_id.clone(), a.clone()));
            }
        }
        _ => {}
    }
    for (pane_id, agent) in entries {
        if is_record(&agent) {
            if let Some(status) = agent.get("agent_status").and_then(|v| v.as_str()) {
                statuses.insert(pane_id, status.to_string());
            }
        }
    }
    statuses
}

fn default_read_context(
    transport: &dyn AgentTransport,
    pane_id: &str,
    lines: u64,
) -> PipelineResult<String> {
    let result = transport
        .call(
            "pane.read",
            serde_json::json!({
                "pane_id": pane_id,
                "source": "recent",
                "lines": lines,
                "strip_ansi": true,
            }),
        )
        .map_err(PipelineError::Raw)?;
    let root = if is_record(&result) { &result } else { &Value::Null };
    let read = root.get("read").filter(|v| v.is_object()).unwrap_or(root);
    Ok(read
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

/// JS `err.message` for the error emit paths.
fn err_message(err: &PipelineError) -> String {
    err.message().to_string()
}

/// ISO-8601 UTC timestamp for `at` fields (JS `new
/// Date(ms).toISOString()` — millisecond precision, `Z` suffix).
fn iso_now_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let dt = chrono::DateTime::from_timestamp(secs, 0).unwrap_or_default();
    format!("{}.{:03}Z", dt.format("%Y-%m-%dT%H:%M:%S"), millis)
}

///
/// Run the watch loop until the subscription ends, a stop condition
/// hits, or a signal closes the subscription. Per-event payloads are
/// emitted through `deps.emit` as JSONL objects.
pub fn watch_next_prompt(
    source: &Subscription,
    options: &WatchNextPromptOptions<'_>,
    deps: &WatchDeps<'_>,
) -> WatchSummary {
    let emit = deps.emit;
    let now = deps.now;
    let debounce_ms = options.debounce_ms.unwrap_or(DEFAULT_DEBOUNCE_MS);
    let max_triggers = options.max_triggers;

    let mut summary = WatchSummary {
        pane_id: options.pane_id.clone(),
        triggers: 0,
        generated: 0,
        errors: 0,
        skipped: 0,
        stopped: "stream_end",
    };

    // Await the subscription ack (TS `await source.started`).
    if let Err(err) = source.started() {
        let msg = match &err {
            hoxay_herdr_client::socket::ClientError::Rpc(rpc) => {
                format!("{}: {}", rpc.code, rpc.message)
            }
            other => other.to_string(),
        };
        emit_line(
            emit,
            {
                let mut m = Map::new();
                m.insert("type".into(), Value::String("watch.error".into()));
                m.insert("error".into(), Value::String(msg));
                m
            },
        );
        return summary;
    }

    let mut last_status = seed_statuses(deps.transport);
    // -Infinity sentinel: the first trigger always passes debounce.
    let mut last_fired_at: Option<i64> = None;
    let mut stop_requested = false;

    let loop_done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // A scoped thread watches the signal flag and closes the
        // subscription; the main loop blocks on recv() like the TS
        // async iterator (which interleaves signal delivery the same
        // way). `loop_done` lets the watcher exit on normal stream
        // end/once/max_triggers — otherwise scope join would deadlock.
        scope.spawn(|| {
            while !WATCH_STOP_REQUESTED.load(Ordering::Relaxed)
                && !loop_done.load(Ordering::Relaxed)
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            source.close();
        });

        while !stop_requested {
            let Some(event) = source.recv() else {
                // Channel closed → stream end.
                break;
            };
            let event = match event {
                Ok(e) => e,
                // Transport-level event error — the TS async
                // iterator surfaces it as a thrown error ending the
                // watch; treat as stream end.
                Err(_) => break,
            };

            if !is_status_changed_event(&event.event) {
                continue;
            }
            let Some((pane_id, status)) = status_change(&event.data) else {
                continue;
            };
            if pane_id != options.pane_id {
                continue;
            }

            let previous = last_status.get(&pane_id).cloned();
            last_status.insert(pane_id.clone(), status.clone());

            let is_trigger = TRIGGER_STATUSES.contains(&status.as_str())
                && previous.as_deref() == Some(WORKING_STATUS);
            if !is_trigger {
                continue;
            }

            let elapsed = match last_fired_at {
                Some(last) => now() - last,
                None => i64::MAX,
            };
            if elapsed < debounce_ms as i64 {
                summary.skipped += 1;
                event_line(
                    emit,
                    "next_prompt.skipped",
                    &options.pane_id,
                    {
                        let mut m = Map::new();
                        m.insert("reason".into(), Value::String("debounce".into()));
                        m.insert("debounce_ms".into(), Value::from(debounce_ms));
                        m
                    },
                );
                continue;
            }
            if let Some(max) = max_triggers {
                if summary.triggers >= max {
                    summary.stopped = "max_triggers";
                    stop_requested = true;
                    break;
                }
            }

            last_fired_at = Some(now());
            // Sequential: one generation in flight; the event queue
            // buffers.
            handle_trigger(options, deps, &mut summary);
            if options.once {
                summary.stopped = "once";
                stop_requested = true;
                break;
            }
        }
        loop_done.store(true, Ordering::Relaxed);
    });

    source.close();
    if WATCH_STOP_REQUESTED.load(Ordering::Relaxed) && summary.stopped == "stream_end" {
        summary.stopped = "signal";
    }
    summary
}

#[allow(clippy::too_many_lines)]
fn handle_trigger(
    options: &WatchNextPromptOptions<'_>,
    deps: &WatchDeps<'_>,
    summary: &mut WatchSummary,
) {
    let emit = deps.emit;
    summary.triggers += 1;
    event_line(
        emit,
        "next_prompt.triggered",
        &options.pane_id,
        {
            let mut m = Map::new();
            m.insert("at".into(), Value::String(iso_now_ms((deps.now)())));
            m
        },
    );

    // Build task input: static override or pane-read context.
    let input_value: Value = if let Some(static_input) = &options.input {
        static_input.clone()
    } else {
        let lines = options
            .read_lines
            .unwrap_or(options.config.agent_read_lines);
        let context = match if let Some(rc) = deps.read_context {
            rc(&options.pane_id, lines)
        } else {
            default_read_context(deps.transport, &options.pane_id, lines)
        } {
            Ok(c) => c,
            Err(err) => {
                summary.errors += 1;
                event_line(
                    emit,
                    "next_prompt.error",
                    &options.pane_id,
                    {
                        let mut m = Map::new();
                        m.insert("stage".into(), Value::String("context".into()));
                        m.insert("error".into(), Value::String(err_message(&err)));
                        m
                    },
                );
                return;
            }
        };
        // Bound the context to the input budget; the tail (most
        // recent turn) is what matters for prediction.
        let cap = options.config.limits.max_input_chars as usize;
        let context = if js_len(&context) > cap {
            // JS `context.slice(context.length - cap + 30)` — UTF-16
            // tail slice.
            let units: Vec<u16> = context.encode_utf16().collect();
            let start = units.len().saturating_sub(cap.saturating_sub(30));
            let tail = String::from_utf16_lossy(&units[start..]);
            format!("[earlier context truncated]\n{tail}")
        } else {
            context
        };
        serde_json::json!({ "context": context })
    };

    let gen_options = GenerateOptions {
        task: TaskKind::NextPrompt,
        input: input_value,
        provider: options.provider.clone(),
        model: options.model.clone(),
        config: options.config,
        agent_transport: None,
        fetch: None,
        manifests: options.manifests,
        cwd: options.cwd.clone(),
        agent_name: None,
        config_dir: None,
        timeout_ms: options.timeout_ms,
        allow_expensive: options.allow_expensive,
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
    };

    match (deps.generate)(&gen_options) {
        Ok(result) => {
            let prompt_text = match &result.result {
                crate::model::GenerationResult::Text(s) => s.clone(),
                _ => String::new(),
            };
            if let Some(report) = deps.report_metadata {
                if !prompt_text.is_empty() {
                    let mut tokens = Map::new();
                    tokens.insert(
                        NEXT_PROMPT_METADATA_TOKEN.to_string(),
                        Value::String(prompt_text.clone()),
                    );
                    if let Err(err) = report(&options.pane_id, &tokens) {
                        event_line(
                            emit,
                            "next_prompt.warning",
                            &options.pane_id,
                            {
                                let mut m = Map::new();
                                m.insert("stage".into(), Value::String("metadata".into()));
                                m.insert(
                                    "error".into(),
                                    Value::String(err_message(&err)),
                                );
                                m
                            },
                        );
                    }
                }
            }
            summary.generated += 1;
            event_line(
                emit,
                "next_prompt.generated",
                &options.pane_id,
                {
                    let mut m = Map::new();
                    m.insert("result".into(), Value::String(prompt_text));
                    m.insert("provider".into(), Value::String(result.provider.clone()));
                    m.insert("path".into(), Value::String(result.path.as_str().to_string()));
                    m.insert(
                        "elapsed_ms".into(),
                        Value::from(result.elapsed_ms),
                    );
                    m.insert(
                        "warnings".into(),
                        Value::Array(
                            result
                                .warnings
                                .iter()
                                .map(|w| Value::String(w.clone()))
                                .collect(),
                        ),
                    );
                    m
                },
            );
        }
        Err(err) => {
            summary.errors += 1;
            let mut m = Map::new();
            m.insert("stage".into(), Value::String("generate".into()));
            m.insert("error".into(), Value::String(err.message().to_string()));
            if let PipelineError::Textgen(e) = &err {
                m.insert("code".into(), Value::String(e.code.clone()));
                m.insert(
                    "kind".into(),
                    if e.kind.is_empty() {
                        Value::Null
                    } else {
                        Value::String(e.kind.clone())
                    },
                );
                m.insert("details".into(), Value::Object(e.details.clone()));
            }
            event_line(emit, "next_prompt.error", &options.pane_id, m);
        }
    }
}
