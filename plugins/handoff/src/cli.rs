//! rebuildup.handoff CLI — the versioned structured interface for the
//! handoff/delegation plugin (contract `herdr-plugins.handoff/v1`).
//! Rust port of `plugins/handoff/src/cli.ts`.
//!
//! Commands: create / list / status / execute / delegate / merge-back /
//! resume-info / remote-probe / capability / help.
//!
//! All commands emit a single JSON document on stdout; diagnostics go to
//! stderr. Exit code 0 on success, 1 on handled errors, 2 on usage.

use std::collections::BTreeMap;

use hoxay_herdr_client::commands::{session_snapshot, CallOptions};
use hoxay_herdr_client::dirs::plugin_dirs;
use hoxay_herdr_client::snapshot::SessionSnapshot;
use hoxay_herdr_client::target::{hostname, ResolveTargetOptions};
use serde_json::{json, Map, Value};

use crate::execute::{
    check_target, execute_handoff, reconcile_delivered, reconcile_remote_delivered, settle_handoff,
    ExecuteDeps, ExecuteFlags, ExecuteOutcome, HandoffExecError, HerdrTransport, RemoteDeps,
    SettleOutcome, MAX_PROMPT_CHARS,
};
use crate::lineage::{
    delegate_handoff, merge_back_handoff, DelegateDeps, DelegateInput, MergeBackDeps,
    MergeBackInput, MergeBackOutcome,
};
use crate::model::{
    bounded_excerpt, build_transfer_identity, check_transfer, create_record, guess_external_target,
    now_iso_chrono, record_json, utf16_len, CreateRecordInput, ExcerptSource, HandoffPayload,
    HandoffRecord, HandoffRelationship, HandoffStatus, HandoffStrategy, LineageKind, PayloadRef,
    TargetSpec, TransferCheck, TransferIdentityInput, CONTRACT, HANDOFF_STATUSES,
    HANDOFF_STRATEGIES, LINEAGE_KINDS, MAX_EXCERPT_CHARS, MAX_EXTERNAL_VALUE_CHARS,
    MAX_PAYLOAD_REFS, MAX_REQUIREMENTS, MAX_REQUIREMENT_CHARS, PLUGIN_ID,
};
use crate::refs::{missing_ref_count, resolve_payload_refs, RefDeps};
use crate::remote::{
    list_machines, probe_remote, RemoteCliTransport, RemoteError, RemoteProbe, SpawnHerdr,
};
use crate::resume::{list_resume_providers, resume_info};
use crate::state::{
    load_state, session_key_for_options, state_file_path, update_state, StateError,
};

// --- options / arg parsing -----------------------------------------------------

struct CliOptions {
    command: String,
    args: Vec<String>,
    session: Option<String>,
    socket_path: Option<String>,
    timeout_ms: Option<u64>,
}

fn parse_args(argv: &[String]) -> CliOptions {
    let mut args: Vec<String> = argv.to_vec();
    let command = if args.is_empty() {
        "help".to_string()
    } else {
        args.remove(0)
    };
    let mut options = CliOptions {
        command,
        args: Vec::new(),
        session: None,
        socket_path: None,
        timeout_ms: None,
    };
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--session" {
            i += 1;
            options.session = args.get(i).cloned();
        } else if arg == "--socket" {
            i += 1;
            options.socket_path = args.get(i).cloned();
        } else if arg == "--timeout" {
            i += 1;
            if let Some(raw) = args.get(i) {
                if let Ok(value) = raw.parse::<f64>() {
                    if value.is_finite() && value > 0.0 {
                        options.timeout_ms = Some(value as u64);
                    }
                }
            }
        } else {
            rest.push(arg.clone());
        }
        i += 1;
    }
    options.args = rest;
    options
}

fn call_options(options: &CliOptions) -> CallOptions {
    CallOptions {
        timeout_ms: options.timeout_ms,
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        mutation: false,
    }
}

fn resolve_options(options: &CliOptions) -> ResolveTargetOptions {
    ResolveTargetOptions {
        session: options.session.clone(),
        socket_path: options.socket_path.clone(),
        mutation: false,
    }
}

// --- error / emit plumbing -----------------------------------------------------

#[derive(Debug)]
pub struct CliFail {
    pub code: i32,
    pub kind: Option<String>,
    pub message: String,
    pub extra: Option<Value>,
}

fn cli_fail(code: i32, message: impl Into<String>) -> CliFail {
    CliFail {
        code,
        kind: None,
        message: message.into(),
        extra: None,
    }
}

fn usage_err(message: impl Into<String>) -> CliFail {
    cli_fail(2, message)
}

fn exec_fail(err: HandoffExecError) -> CliFail {
    CliFail {
        code: if err.kind == "usage" { 2 } else { 1 },
        kind: Some(err.kind),
        message: err.message,
        extra: err.extra,
    }
}

fn state_fail(err: StateError) -> CliFail {
    match err {
        StateError::Handoff(e) => exec_fail(e),
        StateError::Other(m) => cli_fail(1, m),
    }
}

fn flag_values(args: &[String], name: &str) -> Result<Vec<String>, CliFail> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            let value = args.get(i + 1);
            match value {
                None => return Err(usage_err(format!("missing value for {name}"))),
                Some(v) if v.starts_with("--") => {
                    return Err(usage_err(format!("missing value for {name}")))
                }
                Some(v) => out.push(v.clone()),
            }
            i += 1;
        }
        i += 1;
    }
    Ok(out)
}

fn flag_value(args: &[String], name: &str) -> Result<Option<String>, CliFail> {
    Ok(flag_values(args, name)?.into_iter().next())
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

const VALUE_FLAGS: &[&str] = &[
    "--strategy",
    "--provider",
    "--model",
    "--note",
    "--conversation",
    "--checkpoint",
    "--session-id",
    "--external",
    "--handoff",
    "--requirement",
    "--target-pane",
    "--target-workspace",
    "--wait-ms",
    "--status",
    "--limit",
    "--remote",
    "--parent",
    "--relationship",
    "--link-note",
    "--task",
    "--worktree-branch",
    "--worktree-base",
    "--outcome",
];

fn positional(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if VALUE_FLAGS.contains(&arg.as_str()) {
            i += 2;
            continue;
        }
        if arg.starts_with("--") {
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

fn snapshot_or_null(options: &CliOptions) -> Option<SessionSnapshot> {
    session_snapshot(&call_options(options)).ok()
}

// --- create -------------------------------------------------------------------

fn build_payload(args: &[String]) -> Result<HandoffPayload, CliFail> {
    let mut refs: Vec<PayloadRef> = Vec::new();
    for key in flag_values(args, "--conversation")? {
        refs.push(PayloadRef::ConversationSession {
            plugin: "rebuildup.conversations".to_string(),
            session_key: key,
            event_refs: None,
        });
    }
    for id in flag_values(args, "--checkpoint")? {
        refs.push(PayloadRef::Checkpoint {
            plugin: "rebuildup.checkpoints".to_string(),
            id,
        });
    }
    for id in flag_values(args, "--session-id")? {
        refs.push(PayloadRef::LogicalSession {
            plugin: "rebuildup.sessions".to_string(),
            id,
        });
    }
    for id in flag_values(args, "--handoff")? {
        refs.push(PayloadRef::HandoffRecord {
            plugin: "rebuildup.handoff".to_string(),
            id,
        });
    }
    for value in flag_values(args, "--external")? {
        if utf16_len(&value) > MAX_EXTERNAL_VALUE_CHARS {
            return Err(usage_err(format!(
                "--external value exceeds {MAX_EXTERNAL_VALUE_CHARS} chars"
            )));
        }
        refs.push(PayloadRef::External {
            target: guess_external_target(&value),
            value,
            label: None,
        });
    }
    if refs.len() > MAX_PAYLOAD_REFS {
        return Err(usage_err(format!(
            "payload exceeds {MAX_PAYLOAD_REFS} refs"
        )));
    }

    let mut payload = HandoffPayload {
        refs,
        excerpt: None,
        requirements: None,
    };

    if let Some(note) = flag_value(args, "--note")? {
        if note.is_empty() {
            return Err(usage_err("--note must not be empty"));
        }
        payload.excerpt = Some(bounded_excerpt(&note, ExcerptSource::Note));
    }

    let requirements = flag_values(args, "--requirement")?;
    if !requirements.is_empty() {
        if requirements.len() > MAX_REQUIREMENTS {
            return Err(usage_err(format!(
                "payload exceeds {MAX_REQUIREMENTS} requirements"
            )));
        }
        let mut out = Vec::new();
        for r in requirements {
            if utf16_len(&r) > MAX_REQUIREMENT_CHARS {
                return Err(usage_err(format!(
                    "requirement exceeds {MAX_REQUIREMENT_CHARS} chars"
                )));
            }
            out.push(r);
        }
        payload.requirements = Some(out);
    }
    Ok(payload)
}

fn build_target(args: &[String]) -> Result<Option<TargetSpec>, CliFail> {
    let pane_id = flag_value(args, "--target-pane")?;
    let workspace_id = flag_value(args, "--target-workspace")?;
    let provider_hint = flag_value(args, "--provider")?;
    if pane_id.is_none() && workspace_id.is_none() && provider_hint.is_none() {
        return Ok(None);
    }
    Ok(Some(TargetSpec {
        pane_id,
        workspace_id,
        provider_hint,
        note: None,
    }))
}

fn cmd_create(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() != 1 {
        return Err(usage_err("create requires exactly one <pane_id>"));
    }
    let pane_id = pos[0].clone();

    let strategy_raw =
        flag_value(&options.args, "--strategy")?.unwrap_or_else(|| "portable_context".to_string());
    let strategy = HandoffStrategy::parse(&strategy_raw).ok_or_else(|| {
        usage_err(format!(
            "invalid --strategy: {strategy_raw} (one of {})",
            HANDOFF_STRATEGIES.join(", ")
        ))
    })?;

    // The source identity comes from the live snapshot — a handoff can only
    // be created against a pane herdr actually reports. Unreachable socket
    // is a hard error here (unlike `status`, which degrades honestly).
    let snapshot =
        session_snapshot(&call_options(options)).map_err(|e| cli_fail(1, e.to_string()))?;
    let pane = snapshot
        .panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .ok_or_else(|| cli_fail(1, format!("pane not found in session snapshot: {pane_id}")))?;
    let agent = snapshot.agents.get(&pane_id);

    let key_for = session_key_for_options(&resolve_options(options)).map_err(state_fail)?;
    let herdr_session = options
        .session
        .clone()
        .or_else(|| std::env::var("HERDR_SESSION").ok())
        .or_else(|| {
            snapshot
                .session
                .as_ref()
                .and_then(|s| s.get("name"))
                .and_then(|n| n.as_str())
                .map(String::from)
        });
    let transfer = build_transfer_identity(TransferIdentityInput {
        host: hostname(),
        herdr_session,
        session_key: key_for,
        pane,
        agent,
    });

    let payload = build_payload(&options.args)?;
    let target = build_target(&options.args)?;

    // Lineage link: --parent + --relationship create a linked record; the
    // parent must exist in state (checked inside the write lock below).
    let parent_id = flag_value(&options.args, "--parent")?;
    let relationship_kind = flag_value(&options.args, "--relationship")?;
    let link_note = flag_value(&options.args, "--link-note")?;
    if relationship_kind.is_some() && parent_id.is_none() {
        return Err(usage_err("--relationship requires --parent <handoff-id>"));
    }
    if parent_id.is_some() && relationship_kind.is_none() {
        return Err(usage_err(format!(
            "--parent requires --relationship ({})",
            LINEAGE_KINDS.join("|")
        )));
    }
    let mut relationship: Option<HandoffRelationship> = None;
    if let (Some(parent), Some(kind_raw)) = (parent_id, relationship_kind) {
        let kind = LineageKind::parse(&kind_raw).ok_or_else(|| {
            usage_err(format!(
                "invalid --relationship: {kind_raw} (one of {})",
                LINEAGE_KINDS.join(", ")
            ))
        })?;
        relationship = Some(HandoffRelationship {
            kind,
            parent_id: parent,
            note: link_note,
        });
    }

    let record = create_record(CreateRecordInput {
        transfer,
        strategy,
        target,
        payload,
        relationship: relationship.clone(),
        now_ms: None,
    });

    if has_flag(&options.args, "--dry-run") {
        return Ok(json!({
            "contract": CONTRACT,
            "command": "create",
            "dry_run": true,
            "handoff": record_json(&record),
            "excerpt_budget": { "max_excerpt_chars": MAX_EXCERPT_CHARS },
        }));
    }

    update_state(|state| {
        if let Some(rel) = &relationship {
            if !state.handoffs.contains_key(&rel.parent_id) {
                return Err(StateError::Handoff(HandoffExecError::new(
                    format!("parent handoff not found: {}", rel.parent_id),
                    "handoff_not_found",
                )));
            }
        }
        state.handoffs.insert(record.id.clone(), record.clone());
        Ok(state.handoffs.len())
    })
    .map_err(state_fail)?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "create",
        "dry_run": false,
        "handoff": record_json(&record),
        "state_file": state_file_path().to_string_lossy(),
    }))
}

// --- list ---------------------------------------------------------------------

const DEFAULT_LIST_LIMIT: usize = 50;
const MAX_LIST_LIMIT: usize = 500;

fn cmd_list(options: &CliOptions) -> Result<Value, CliFail> {
    let status_filter = flag_value(&options.args, "--status")?;
    if let Some(filter) = &status_filter {
        if !HANDOFF_STATUSES.contains(&filter.as_str()) {
            return Err(usage_err(format!(
                "invalid --status: {filter} (one of {})",
                HANDOFF_STATUSES.join(", ")
            )));
        }
    }
    let limit_raw = flag_value(&options.args, "--limit")?;
    let mut limit = DEFAULT_LIST_LIMIT;
    if let Some(raw) = &limit_raw {
        let value = raw.trim().parse::<f64>().unwrap_or(f64::NAN);
        if !(value.is_finite()
            && value.fract() == 0.0
            && value >= 1.0
            && value <= MAX_LIST_LIMIT as f64)
        {
            return Err(usage_err(format!("invalid --limit: {raw}")));
        }
        limit = value as usize;
    }

    let state = load_state().map_err(state_fail)?;
    let snapshot = snapshot_or_null(options);
    let current_key = if snapshot.is_some() {
        Some(session_key_for_options(&resolve_options(options)).map_err(state_fail)?)
    } else {
        None
    };

    let mut records: Vec<HandoffRecord> = state.handoffs.values().cloned().collect();
    records.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let total = records.len();
    if let Some(filter) = &status_filter {
        records.retain(|r| r.status.as_str() == filter.as_str());
    }
    let page: Vec<_> = records.iter().take(limit).collect();

    let mut child_counts: BTreeMap<String, usize> = BTreeMap::new();
    for r in state.handoffs.values() {
        if let Some(parent_id) = r.relationship.as_ref().map(|rel| rel.parent_id.clone()) {
            *child_counts.entry(parent_id).or_insert(0) += 1;
        }
    }

    let items: Vec<Value> = page
        .iter()
        .map(|record| {
            let t = &record.transfer;
            let mut transfer = Map::new();
            transfer.insert("host".into(), json!(t.host));
            transfer.insert("herdr_session".into(), json!(t.herdr_session));
            transfer.insert("workspace_id".into(), json!(t.workspace_id));
            transfer.insert("tab_id".into(), json!(t.tab_id));
            transfer.insert("pane_id".into(), json!(t.pane_id));
            transfer.insert("provider_kind".into(), json!(t.provider_kind));
            transfer.insert(
                "agent_session".into(),
                serde_json::to_value(&t.agent_session).unwrap_or(Value::Null),
            );
            transfer.insert("state_change_seq".into(), json!(t.state_change_seq));

            let mut item = Map::new();
            item.insert("id".into(), json!(record.id));
            item.insert("status".into(), json!(record.status.as_str()));
            item.insert("strategy".into(), json!(record.strategy.as_str()));
            item.insert("created_at".into(), json!(record.created_at));
            item.insert("updated_at".into(), json!(record.updated_at));
            item.insert(
                "relationship".into(),
                serde_json::to_value(&record.relationship).unwrap_or(Value::Null),
            );
            item.insert(
                "child_count".into(),
                json!(child_counts.get(&record.id).copied().unwrap_or(0)),
            );
            item.insert("transfer".into(), Value::Object(transfer));
            item.insert(
                "target".into(),
                record
                    .target
                    .as_ref()
                    .and_then(|t| serde_json::to_value(t).ok())
                    .unwrap_or(Value::Null),
            );
            item.insert(
                "target_pane_id".into(),
                json!(record
                    .execution
                    .as_ref()
                    .and_then(|e| e.target.as_ref())
                    .map(|t| t.pane_id.clone())),
            );
            item.insert("ref_count".into(), json!(record.payload.refs.len()));
            item.insert(
                "has_excerpt".into(),
                json!(record.payload.excerpt.is_some()),
            );
            item.insert(
                "transfer_check".into(),
                transfer_check_value(check_transfer(
                    record,
                    snapshot.as_ref(),
                    current_key.as_deref(),
                )),
            );
            Value::Object(item)
        })
        .collect();

    Ok(json!({
        "contract": CONTRACT,
        "command": "list",
        "total": total,
        "count": items.len(),
        "truncated": records.len() > items.len(),
        "items": items,
        "state_file": state_file_path().to_string_lossy(),
        "generated_at": now_iso_chrono(),
    }))
}

fn transfer_check_value(check: TransferCheck) -> Value {
    match check {
        TransferCheck::Ok => json!({ "state": "ok" }),
        TransferCheck::Stale { reason } => {
            json!({ "state": "stale", "reason": reason.as_str() })
        }
        TransferCheck::Unchecked { reason } => {
            json!({ "state": "unchecked", "reason": reason.as_str() })
        }
    }
}

// --- status -------------------------------------------------------------------

fn unchecked_target_check(reason: &str) -> Value {
    json!({
        "state": "unchecked",
        "reason": reason,
        "agent_status": null,
        "pane_present": null,
        "agent_session": null,
        "state_change_seq": null,
    })
}

fn remote_check_unchecked(reason: &str) -> Value {
    json!({ "state": "unchecked", "reason": reason })
}

fn remote_check_ok(probe: &RemoteProbe, note: Option<&str>) -> Value {
    let mut m = Map::new();
    m.insert("state".into(), json!("ok"));
    m.insert("machine_id".into(), json!(probe.machine.id));
    m.insert("label".into(), json!(probe.machine.label));
    m.insert("target".into(), json!(probe.machine.target));
    m.insert("session".into(), json!(probe.machine.session));
    m.insert("server_version".into(), json!(probe.server_version));
    m.insert("protocol".into(), json!(probe.protocol));
    if let Some(n) = note {
        m.insert("note".into(), json!(n));
    }
    Value::Object(m)
}

fn remote_error_exit(err: RemoteError) -> CliFail {
    let code = if matches!(err.kind.as_str(), "machine_not_found" | "machine_ambiguous") {
        2
    } else {
        1
    };
    CliFail {
        code,
        kind: Some(err.kind),
        message: err.message,
        extra: err.extra,
    }
}

fn cmd_status(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() != 1 {
        return Err(usage_err("status requires exactly one <handoff-id>"));
    }
    let id = pos[0].clone();

    let mut state = load_state().map_err(state_fail)?;
    let mut record = state
        .handoffs
        .get(&id)
        .cloned()
        .ok_or_else(|| cli_fail(1, format!("handoff not found: {id}")))?;

    let remote_selector = flag_value(&options.args, "--remote")?;
    let is_remote_record = record
        .execution
        .as_ref()
        .and_then(|e| e.remote.as_ref())
        .is_some();

    // Remote status: probe the saved machine, verify it matches the
    // recorded execution target, reconcile via the remote transport, and
    // evaluate target_check against the REMOTE snapshot.
    let runner = SpawnHerdr;
    let mut remote_probe: Option<RemoteProbe> = None;
    let mut remote_transport: Option<RemoteCliTransport<'_>> = None;
    if let Some(selector) = &remote_selector {
        let probe = probe_remote(selector, &runner, None).map_err(remote_error_exit)?;
        remote_probe = Some(probe);
        remote_transport = Some(RemoteCliTransport::new(
            &remote_probe.as_ref().expect("probe stored").machine,
            &runner,
        ));
    }

    let resolve_refs = !has_flag(&options.args, "--no-resolve-refs");
    let snapshot = snapshot_or_null(options);
    let current_key = if snapshot.is_some() {
        Some(session_key_for_options(&resolve_options(options)).map_err(state_fail)?)
    } else {
        None
    };

    // Lazy delivered→done reconciliation.
    if record.status == HandoffStatus::Delivered && !has_flag(&options.args, "--no-reconcile") {
        if is_remote_record {
            if let (Some(probe), Some(transport)) = (&remote_probe, &remote_transport) {
                if record
                    .execution
                    .as_ref()
                    .and_then(|e| e.remote.as_ref())
                    .map(|r| r.machine_id.as_str())
                    == Some(probe.machine.id.as_str())
                {
                    if let Some(updated) =
                        reconcile_remote_delivered(&id, transport, None).map_err(state_fail)?
                    {
                        record = updated;
                    }
                }
            }
        } else if let Some(updated) =
            reconcile_delivered(&id, snapshot.as_ref(), current_key.as_deref(), None)
                .map_err(state_fail)?
        {
            record = updated;
        }
        state = load_state().map_err(state_fail)?;
        if let Some(r) = state.handoffs.get(&id) {
            record = r.clone();
        }
    }

    let transfer_check = transfer_check_value(check_transfer(
        &record,
        snapshot.as_ref(),
        current_key.as_deref(),
    ));

    let target_check: Value;
    let mut remote_check: Option<Value> = None;
    if let Some(probe) = &remote_probe {
        let expected = record
            .execution
            .as_ref()
            .and_then(|e| e.remote.as_ref())
            .map(|r| r.machine_id.clone());
        if let Some(expected) = &expected {
            if *expected != probe.machine.id {
                remote_check = Some(json!({
                    "state": "unchecked",
                    "reason": "remote_mismatch",
                    "expected_machine_id": expected,
                    "actual_machine_id": probe.machine.id,
                }));
                target_check = unchecked_target_check("remote_mismatch");
            } else if is_remote_record {
                remote_check = Some(remote_check_ok(probe, None));
                // The remote snapshot IS the target session; machine
                // identity was verified above.
                target_check =
                    serde_json::to_value(check_target(&record, Some(&probe.snapshot), None))
                        .unwrap_or(Value::Null);
            } else {
                remote_check = Some(remote_check_ok(
                    probe,
                    Some("record has no remote execution; target_check evaluated locally"),
                ));
                target_check = serde_json::to_value(check_target(
                    &record,
                    snapshot.as_ref(),
                    current_key.as_deref(),
                ))
                .unwrap_or(Value::Null);
            }
        } else if is_remote_record {
            remote_check = Some(remote_check_ok(probe, None));
            target_check = serde_json::to_value(check_target(&record, Some(&probe.snapshot), None))
                .unwrap_or(Value::Null);
        } else {
            remote_check = Some(remote_check_ok(
                probe,
                Some("record has no remote execution; target_check evaluated locally"),
            ));
            target_check = serde_json::to_value(check_target(
                &record,
                snapshot.as_ref(),
                current_key.as_deref(),
            ))
            .unwrap_or(Value::Null);
        }
    } else if is_remote_record {
        target_check = unchecked_target_check("remote_target_requires_flag");
        remote_check = Some(remote_check_unchecked("remote_flag_missing"));
    } else {
        target_check = serde_json::to_value(check_target(
            &record,
            snapshot.as_ref(),
            current_key.as_deref(),
        ))
        .unwrap_or(Value::Null);
    }

    let resolved = if resolve_refs {
        Some(resolve_payload_refs(&record.payload, &RefDeps::default()))
    } else {
        None
    };

    // Lineage view: the record's own link plus derived children.
    let parent_id = record.relationship.as_ref().map(|r| r.parent_id.clone());
    let parent_record = parent_id
        .as_ref()
        .and_then(|pid| state.handoffs.get(pid).cloned());
    let mut children: Vec<Value> = state
        .handoffs
        .values()
        .filter(|r| {
            r.relationship
                .as_ref()
                .map(|rel| rel.parent_id == record.id)
                .unwrap_or(false)
        })
        .map(|r| {
            json!({
                "id": r.id,
                "status": r.status.as_str(),
                "kind": r.relationship.as_ref().map(|rel| rel.kind.as_str()),
                "created_at": r.created_at,
            })
        })
        .collect();
    children.sort_by(|a, b| {
        a.get("created_at")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .cmp(b.get("created_at").and_then(|v| v.as_str()).unwrap_or(""))
    });

    let parent_missing = parent_id.is_some() && parent_record.is_none();
    let payload = json!({
        "contract": CONTRACT,
        "command": "status",
        "handoff": record_json(&record),
        "lineage": {
            "relationship": record.relationship.as_ref().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).unwrap_or(Value::Null),
            "parent": parent_record.as_ref().map(|p| json!({
                "id": p.id,
                "status": p.status.as_str(),
                "missing": false,
            })).unwrap_or(Value::Null),
            "parent_missing": parent_missing,
            "children": children,
        },
        "transfer_check": transfer_check,
        "target_check": target_check,
        "remote_check": remote_check,
        "payload_resolution": resolved.as_ref().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).unwrap_or(Value::Null),
        "missing_refs": resolved
            .as_ref()
            .map(|r| json!(missing_ref_count(r)))
            .unwrap_or(Value::Null),
        "state_file": state_file_path().to_string_lossy(),
        "generated_at": now_iso_chrono(),
    });
    Ok(payload)
}

// --- execute / resume-info -------------------------------------------------------

fn parse_non_negative_ms(raw: Option<String>, flag: &str) -> Result<Option<u64>, CliFail> {
    let Some(raw) = raw else { return Ok(None) };
    let value = raw.trim().parse::<f64>().unwrap_or(f64::NAN);
    if !(value.is_finite() && value >= 0.0) {
        return Err(usage_err(format!(
            "{flag} must be a non-negative number, got: {raw}"
        )));
    }
    Ok(Some(value as u64))
}

fn parse_execute_flags(args: &[String]) -> Result<ExecuteFlags, CliFail> {
    Ok(ExecuteFlags {
        target_pane: flag_value(args, "--target-pane")?,
        target_workspace: flag_value(args, "--target-workspace")?,
        new_workspace: Some(has_flag(args, "--new-workspace")),
        worktree: Some(has_flag(args, "--worktree")),
        worktree_branch: flag_value(args, "--worktree-branch")?,
        worktree_base: flag_value(args, "--worktree-base")?,
        provider: flag_value(args, "--provider")?,
        model: flag_value(args, "--model")?,
        cleanup_on_failure: Some(has_flag(args, "--cleanup-on-failure")),
        wait_ms: parse_non_negative_ms(flag_value(args, "--wait-ms")?, "--wait-ms")?,
        dry_run: Some(has_flag(args, "--dry-run")),
        remote: flag_value(args, "--remote")?,
    })
}

fn cmd_execute(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() != 1 {
        return Err(usage_err("execute requires exactly one <handoff-id>"));
    }
    let id = pos[0].clone();

    let flags = parse_execute_flags(&options.args)?;

    let transport = HerdrTransport::new(call_options(options));
    let session_key = session_key_for_options(&resolve_options(options)).map_err(state_fail)?;

    // Cross-machine execution: resolve + probe the saved machine BEFORE
    // any mutation.
    let runner = SpawnHerdr;
    let mut remote_probe: Option<RemoteProbe> = None;
    let mut remote_transport: Option<RemoteCliTransport<'_>> = None;
    if let Some(selector) = &flags.remote {
        let probe = probe_remote(selector, &runner, None).map_err(remote_error_exit)?;
        remote_probe = Some(probe);
        remote_transport = Some(RemoteCliTransport::new(
            &remote_probe.as_ref().expect("probe stored").machine,
            &runner,
        ));
    }

    let remote_deps = match (&remote_probe, &remote_transport) {
        (Some(p), Some(t)) => Some(RemoteDeps {
            probe: p,
            transport: t,
        }),
        _ => None,
    };
    let deps = ExecuteDeps {
        transport: &transport,
        session_key: Some(session_key),
        now_ms: None,
        remote: remote_deps,
    };
    let result = execute_handoff(&id, &flags, &deps).map_err(exec_fail)?;

    match result.outcome {
        ExecuteOutcome::DryRun => Ok(json!({
            "contract": CONTRACT,
            "command": "execute",
            "dry_run": true,
            "handoff": record_json(&result.record),
            "plan": result.plan,
            "decision": result.decision,
            "prompt_text": result.prompt_text,
            "generated_at": now_iso_chrono(),
        })),
        ExecuteOutcome::Failed => {
            let error = result.error.clone();
            let step = error.as_ref().map(|e| e.step.clone());
            let message = error
                .as_ref()
                .map(|e| e.message.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let step_label = step.clone().unwrap_or_else(|| "?".to_string());
            Err(CliFail {
                code: 1,
                kind: Some("execution_failed".to_string()),
                message: format!("handoff execution failed at step \"{step_label}\": {message}"),
                extra: Some(json!({
                    "handoff": record_json(&result.record),
                    "step": step,
                })),
            })
        }
        _ => {
            let mut m = Map::new();
            m.insert("contract".into(), json!(CONTRACT));
            m.insert("command".into(), json!("execute"));
            m.insert("outcome".into(), json!(result.outcome));
            m.insert("handoff".into(), record_json(&result.record));
            if let Some(remote) = &result.remote {
                m.insert(
                    "remote".into(),
                    serde_json::to_value(remote).unwrap_or(Value::Null),
                );
            }
            m.insert(
                "state_file".into(),
                json!(state_file_path().to_string_lossy()),
            );
            m.insert("generated_at".into(), json!(now_iso_chrono()));
            Ok(Value::Object(m))
        }
    }
}

// --- settle (external delivery, program #491/#494) -------------------------------

fn cmd_settle(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() != 1 {
        return Err(usage_err("settle requires exactly one <handoff-id>"));
    }
    let id = pos[0].clone();

    let outcome_raw = flag_value(&options.args, "--outcome")?
        .ok_or_else(|| usage_err("settle requires --outcome delivered|failed"))?;
    let outcome = match outcome_raw.as_str() {
        "delivered" => SettleOutcome::Delivered,
        "failed" => SettleOutcome::Failed,
        other => {
            return Err(usage_err(format!(
                "invalid --outcome '{other}'; expected delivered|failed"
            )))
        }
    };
    let note = flag_value(&options.args, "--note")?;
    if let Some(n) = &note {
        if utf16_len(n) > MAX_PROMPT_CHARS {
            return Err(usage_err(format!(
                "--note exceeds {MAX_PROMPT_CHARS} chars"
            )));
        }
    }
    let target_pane = flag_value(&options.args, "--target-pane")?;

    let transport = HerdrTransport::new(call_options(options));
    let session_key = session_key_for_options(&resolve_options(options)).map_err(state_fail)?;
    let deps = ExecuteDeps {
        transport: &transport,
        session_key: Some(session_key),
        now_ms: None,
        remote: None,
    };
    let result = settle_handoff(&id, outcome, note.as_deref(), target_pane.as_deref(), &deps)
        .map_err(exec_fail)?;

    let mut m = Map::new();
    m.insert("contract".into(), json!(CONTRACT));
    m.insert("command".into(), json!("settle"));
    m.insert("outcome".into(), json!(result.outcome));
    m.insert("handoff".into(), record_json(&result.record));
    m.insert("prompt_text".into(), json!(result.prompt_text));
    m.insert("generated_at".into(), json!(now_iso_chrono()));
    Ok(Value::Object(m))
}

// --- delegate / merge-back -------------------------------------------------------

fn cmd_delegate(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() != 1 {
        return Err(usage_err(
            "delegate requires exactly one <parent-handoff-id>",
        ));
    }
    let parent_id = pos[0].clone();

    let strategy_raw = flag_value(&options.args, "--strategy")?;
    if let Some(raw) = &strategy_raw {
        if HandoffStrategy::parse(raw).is_none() {
            return Err(usage_err(format!(
                "invalid --strategy: {raw} (one of {})",
                HANDOFF_STRATEGIES.join(", ")
            )));
        }
    }

    let mut payload = build_payload(&options.args)?;
    let task = flag_value(&options.args, "--task")?;
    if let Some(task) = task {
        if payload.excerpt.is_none() {
            payload.excerpt = Some(bounded_excerpt(&task, ExcerptSource::Note));
        } else {
            let mut reqs = vec![format!("task: {task}")];
            if let Some(existing) = payload.requirements.take() {
                reqs.extend(existing);
            }
            reqs.truncate(MAX_REQUIREMENTS);
            payload.requirements = Some(reqs);
        }
    }

    let exec_flags = parse_execute_flags(&options.args)?;
    if exec_flags.remote.is_some() {
        return Err(usage_err(
            "delegate is same-session only in v1; --remote is not supported",
        ));
    }
    let no_execute = has_flag(&options.args, "--no-execute");
    let transport = HerdrTransport::new(call_options(options));
    let session_key = session_key_for_options(&resolve_options(options)).map_err(state_fail)?;

    let input = DelegateInput {
        parent_id,
        payload,
        strategy: strategy_raw.and_then(|s| HandoffStrategy::parse(&s)),
        relationship_note: flag_value(&options.args, "--link-note")?,
        execute: Some(!no_execute),
        dry_run: exec_flags.dry_run,
        execute_flags: exec_flags,
    };
    let deps = DelegateDeps {
        transport: &transport,
        session_key: Some(session_key),
        now_ms: None,
    };
    let result = delegate_handoff(&input, &deps).map_err(exec_fail)?;

    if result.dry_run == Some(true) {
        return Ok(json!({
            "contract": CONTRACT,
            "command": "delegate",
            "dry_run": true,
            "handoff": record_json(&result.record),
            "parent": result.parent.id,
            "generated_at": now_iso_chrono(),
        }));
    }
    if no_execute {
        return Ok(json!({
            "contract": CONTRACT,
            "command": "delegate",
            "outcome": "recorded",
            "handoff": record_json(&result.record),
            "parent": result.parent.id,
            "state_file": state_file_path().to_string_lossy(),
            "generated_at": now_iso_chrono(),
        }));
    }
    let exec = result.execution.as_ref();
    if let Some(e) = exec {
        if e.outcome == ExecuteOutcome::Failed {
            let error = e.error.clone();
            let step = error.as_ref().map(|x| x.step.clone());
            let message = error
                .as_ref()
                .map(|x| x.message.clone())
                .unwrap_or_else(|| "unknown".to_string());
            let step_label = step.clone().unwrap_or_else(|| "?".to_string());
            return Err(CliFail {
                code: 1,
                kind: Some("execution_failed".to_string()),
                message: format!("delegation execution failed at step \"{step_label}\": {message}"),
                extra: Some(json!({
                    "handoff": record_json(&result.record),
                    "step": step,
                })),
            });
        }
    }
    let outcome = exec
        .map(|e| serde_json::to_value(e.outcome).unwrap_or(json!("recorded")))
        .unwrap_or_else(|| json!("recorded"));
    Ok(json!({
        "contract": CONTRACT,
        "command": "delegate",
        "outcome": outcome,
        "handoff": record_json(&result.record),
        "parent": result.parent.id,
        "state_file": state_file_path().to_string_lossy(),
        "generated_at": now_iso_chrono(),
    }))
}

fn cmd_merge_back(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() != 1 {
        return Err(usage_err(
            "merge-back requires exactly one <child-handoff-id>",
        ));
    }
    let child_id = pos[0].clone();

    let mut payload = build_payload(&options.args)?;
    let task = flag_value(&options.args, "--task")?;
    if let Some(task) = task {
        if payload.excerpt.is_none() {
            payload.excerpt = Some(bounded_excerpt(&task, ExcerptSource::Note));
        } else {
            let mut reqs = vec![format!("task: {task}")];
            if let Some(existing) = payload.requirements.take() {
                reqs.extend(existing);
            }
            reqs.truncate(MAX_REQUIREMENTS);
            payload.requirements = Some(reqs);
        }
    }

    let transport = HerdrTransport::new(call_options(options));
    let session_key = session_key_for_options(&resolve_options(options)).map_err(state_fail)?;
    let no_execute = has_flag(&options.args, "--no-execute");

    let input = MergeBackInput {
        child_id,
        payload,
        relationship_note: flag_value(&options.args, "--link-note")?,
        wait_ms: parse_non_negative_ms(flag_value(&options.args, "--wait-ms")?, "--wait-ms")?,
        execute: Some(!no_execute),
        dry_run: Some(has_flag(&options.args, "--dry-run")),
    };
    let deps = MergeBackDeps {
        transport: &transport,
        session_key: Some(session_key),
        now_ms: None,
    };
    let result = merge_back_handoff(&input, &deps).map_err(exec_fail)?;

    if result.outcome == MergeBackOutcome::DryRun {
        return Ok(json!({
            "contract": CONTRACT,
            "command": "merge-back",
            "dry_run": true,
            "handoff": record_json(&result.record),
            "child": result.child.id,
            "parent": result.parent.id,
            "prompt_text": result.prompt_text,
            "generated_at": now_iso_chrono(),
        }));
    }
    if result.outcome == MergeBackOutcome::Failed {
        let error = result.error.clone();
        let step = error.as_ref().map(|e| e.step.clone());
        let message = error
            .as_ref()
            .map(|e| e.message.clone())
            .unwrap_or_else(|| "unknown".to_string());
        let step_label = step.clone().unwrap_or_else(|| "?".to_string());
        return Err(CliFail {
            code: 1,
            kind: Some("execution_failed".to_string()),
            message: format!("merge-back delivery failed at step \"{step_label}\": {message}"),
            extra: Some(json!({
                "handoff": record_json(&result.record),
                "step": step,
            })),
        });
    }
    Ok(json!({
        "contract": CONTRACT,
        "command": "merge-back",
        "outcome": serde_json::to_value(result.outcome).unwrap_or(json!("recorded")),
        "handoff": record_json(&result.record),
        "child": result.child.id,
        "parent": result.parent.id,
        "state_file": state_file_path().to_string_lossy(),
        "generated_at": now_iso_chrono(),
    }))
}

// --- remote-probe -----------------------------------------------------------------

fn cmd_remote_probe(options: &CliOptions) -> Result<Value, CliFail> {
    let pos = positional(&options.args);
    if pos.len() > 1 {
        return Err(usage_err("remote-probe accepts at most one [selector]"));
    }
    let selector = pos.first().cloned();
    let probe_all = has_flag(&options.args, "--all");
    if selector.is_some() && probe_all {
        return Err(usage_err(
            "remote-probe accepts either a selector or --all, not both",
        ));
    }

    let runner = SpawnHerdr;
    let machines = list_machines(&runner).map_err(remote_error_exit)?;
    if selector.is_none() && !probe_all {
        let machine_values: Vec<Value> = machines
            .iter()
            .map(|m| {
                json!({
                    "id": m.id,
                    "label": m.label,
                    "target": m.target,
                    "session": m.session,
                    "enabled": m.enabled,
                })
            })
            .collect();
        return Ok(json!({
            "contract": CONTRACT,
            "command": "remote-probe",
            "mode": "list",
            "machines": machine_values,
            "hint": "pass a label-or-id (or --all) to probe remote herdr capability",
            "generated_at": now_iso_chrono(),
        }));
    }

    let targets: Vec<String> = if probe_all {
        machines
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.id.clone())
            .collect()
    } else {
        vec![selector.unwrap()]
    };

    let mut results = Vec::new();
    for target in &targets {
        match probe_remote(target, &runner, Some(machines.clone())) {
            Ok(probe) => {
                let panes = probe.snapshot.panes.len();
                let agents = probe.snapshot.agents.len();
                results.push(json!({
                    "selector": target,
                    "state": "reachable",
                    "machine_id": probe.machine.id,
                    "label": probe.machine.label,
                    "target_host": probe.machine.target,
                    "session": probe.machine.session,
                    "server_version": probe.server_version,
                    "protocol": probe.protocol,
                    "panes": panes,
                    "agents": agents,
                }));
            }
            Err(err) => {
                results.push(json!({
                    "selector": target,
                    "state": "error",
                    "kind": err.kind,
                    "message": err.message,
                }));
            }
        }
    }

    Ok(json!({
        "contract": CONTRACT,
        "command": "remote-probe",
        "mode": if probe_all { "probe_all" } else { "probe" },
        "results": results,
        "generated_at": now_iso_chrono(),
    }))
}

fn cmd_resume_info(options: &CliOptions) -> Result<Value, CliFail> {
    let provider = flag_value(&options.args, "--provider")?;
    let providers: Vec<Value> = if let Some(p) = &provider {
        vec![serde_json::to_value(resume_info(Some(p))).unwrap_or(Value::Null)]
    } else {
        list_resume_providers()
            .iter()
            .map(|p| serde_json::to_value(p).unwrap_or(Value::Null))
            .collect()
    };
    Ok(json!({
        "contract": CONTRACT,
        "command": "resume-info",
        "providers": providers,
        "notes": [
            "native_resume=supported means the provider CLI documents session resume via agent.start args; the session id comes from transfer.agent_session.value.",
            "unknown/unsupported providers fall back to portable_context at execute time — resume is never guessed.",
            "agent_session_path-dependent providers are a known upstream gap (#5 survey, #89); they report unsupported until the path is public.",
        ],
        "generated_at": now_iso_chrono(),
    }))
}

// --- capability / help ------------------------------------------------------------

fn cmd_capability(options: &CliOptions) -> Result<Value, CliFail> {
    Ok(json!({
        "contract": CONTRACT,
        "plugin": PLUGIN_ID,
        "version": "0.7.0",
        "build": hoxay_herdr_client::plugin_build_info!(),
        "commands": [
            "create", "list", "status", "execute", "settle", "resume-info",
            "remote-probe", "delegate", "merge-back", "capability",
        ],
        "mutation_commands": ["create", "status", "execute", "settle", "delegate", "merge-back"],
        // Additive per-command metadata (#263 shared policy,
        // docs/contracts/README.md). `status` reconciles delivered
        // records (declared mutation, convergent → idempotent);
        // execute/delegate/merge-back spawn agents or deliver prompts —
        // never idempotent; remote-probe is a remote SSH read that is
        // not coalesce-marked.
        "command_metadata": {
            "capability": {"kind": "read", "idempotent": true, "coalesce": true},
            "help": {"kind": "read", "idempotent": true, "coalesce": true},
            "list": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "resume-info": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "remote-probe": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "create": {"kind": "mutation"},
            "status": {"kind": "mutation", "idempotent": true},
            "execute": {"kind": "mutation", "idempotent": false},
            "settle": {"kind": "mutation", "idempotent": true},
            "delegate": {"kind": "mutation", "idempotent": false},
            "merge-back": {"kind": "mutation", "idempotent": false},
        },
        "actions": [],
        "events": [],
        "startup": [],
        "state_file": state_file_path().to_string_lossy(),
        "config_dir": plugin_dirs(PLUGIN_ID, None, None).config_dir.to_string_lossy(),
        "socket": options.socket_path,
        "execution": "same_host_and_remote_saved_machines",
        "lineage": {
            "kinds": LINEAGE_KINDS,
            "model": "record.relationship{kind,parent_id}; children derived by scan",
            "delegate": "subagent_spawn child record + normal execute pipeline",
            "merge_back": "subagent_result/merge_back record delivered via agent.prompt to the parent's existing pane (never agent.start)",
            "scope": "same-session only in v1; remote lineage refused (unsupported_lineage)",
        },
        "remote": {
            "mechanism": "herdr saved machines + `herdr --machine <label-or-id>` CLI bridge (SSH → remote-api-bridge)",
            "machine_source": "`herdr machine list --json` profiles (id/label/target/session)",
            "probe": "remote-probe [selector|--all]; execute --remote <label-or-id>",
            "portable_bundle": "herdr-plugins.handoff/bundle/v1 written to <state>/bundles/<id>.json",
            "unsupported": "herdr --remote (TUI-only) and server.ssh_agent.register (agent forwarding) are NOT remote control surfaces",
        },
        "execution_surface": {
            "strategies": ["native_resume", "portable_context"],
            "target_selection": [
                "--target-pane",
                "--target-workspace",
                "--new-workspace",
                "--worktree [--worktree-branch B] [--worktree-base R]",
                "--remote <machine>",
            ],
            "agent_api": [
                "workspace.create",
                "tab.create",
                "worktree.create",
                "agent.start",
                "agent.prompt",
                "agent.wait",
                "remote: same surface via `herdr --machine` CLI",
            ],
            "failure_cleanup_flag": "--cleanup-on-failure",
            "observation_flag": "--wait-ms",
            "provider_hint": "opaque label; first '.'-segment is used as the agent.start kind only",
        },
        "limits": {
            "max_excerpt_chars": MAX_EXCERPT_CHARS,
            "max_payload_refs": MAX_PAYLOAD_REFS,
            "max_requirements": MAX_REQUIREMENTS,
            "max_prompt_chars": MAX_PROMPT_CHARS,
        },
    }))
}

fn usage_text() -> String {
    format!(
        "rebuildup.handoff — handoff/delegation records (contract {CONTRACT})

Usage:
  handoff create <pane_id> [--strategy STRATEGY] [--provider HINT]
                 [--note TEXT] [--requirement TEXT]...
                 [--conversation KEY]... [--checkpoint ID]...
                 [--session-id SES]... [--external VALUE]... [--handoff ID]...
                 [--target-pane ID] [--target-workspace ID]
                 [--parent ID --relationship KIND [--link-note TEXT]]
                 [--dry-run] [--session NAME] [--socket PATH]
  handoff list [--status STATUS] [--limit N] [--session NAME]
  handoff execute <handoff-id> [--target-pane ID | --target-workspace ID
                 | --new-workspace | --worktree [--worktree-branch B]
                 [--worktree-base R]] [--provider HINT] [--model M]
                 [--wait-ms MS] [--cleanup-on-failure] [--dry-run]
                 [--remote MACHINE] [--session NAME] [--socket PATH]
  handoff settle <handoff-id> --outcome delivered|failed [--note TEXT]
                 [--target-pane ID] [--session NAME] [--socket PATH]
  handoff status <handoff-id> [--no-resolve-refs] [--no-reconcile]
                 [--remote MACHINE] [--session NAME]
  handoff delegate <parent-handoff-id> [--task TEXT] [--strategy STRATEGY]
                 [--provider HINT] [--model M] [--worktree]
                 [--target-pane ID | --target-workspace ID | --new-workspace]
                 [--wait-ms MS] [--cleanup-on-failure]
                 [--no-execute] [--dry-run] [payload flags as create]
                 [--session NAME] [--socket PATH]
  handoff merge-back <child-handoff-id> [--task TEXT] [--wait-ms MS]
                 [--no-execute] [--dry-run] [payload flags as create]
                 [--session NAME] [--socket PATH]
  handoff resume-info [--provider KIND]
  handoff remote-probe [MACHINE | --all]
  handoff capability [--session NAME]

Strategies: {}
Statuses:   {}
Lineage:    {}

execute runs the handoff: target surface via herdr API only, agent.start,
payload prompt injection, then pending→ready→delivered→done/failed
tracking. --remote MACHINE executes on a saved SSH machine (herdr
--machine bridge): a portable bundle (bundle/v1) is written under the
state dir, plugin-state payload refs are marked non-resolvable remotely,
and unreachable/disabled/unsupported machines fail structurally before
any mutation. native_resume falls back to portable_context when the
provider cannot resume; failures persist status=failed honestly.

--worktree creates the target as a herdr-managed git worktree
(worktree.create) for isolated parallel work; merging the checkout
back stays a git/forge concern. delegate spawns a subagent_spawn child
record bound to the delegating pane and executes it; merge-back
reports a child's outcome back to the delegating agent via
agent.prompt on its existing pane (never a second agent.start).
Delegation/merge-back are same-session only in v1.
",
        HANDOFF_STRATEGIES.join(" | "),
        HANDOFF_STATUSES.join(" | "),
        LINEAGE_KINDS.join(" | "),
    )
}

// --- dispatch ---------------------------------------------------------------------

fn dispatch(options: &CliOptions) -> Result<Value, CliFail> {
    match options.command.as_str() {
        "create" => cmd_create(options),
        "list" => cmd_list(options),
        "status" => cmd_status(options),
        "execute" => cmd_execute(options),
        "settle" => cmd_settle(options),
        "delegate" => cmd_delegate(options),
        "merge-back" => cmd_merge_back(options),
        "resume-info" => cmd_resume_info(options),
        "remote-probe" => cmd_remote_probe(options),
        "capability" => cmd_capability(options),
        "help" | "--help" | "-h" => Err(cli_fail(0, "help")),
        other => Err(usage_err(format!(
            "unknown command: {other}\n\n{}",
            usage_text()
        ))),
    }
}

/// Run the CLI; returns the process exit code. Emits the JSON envelope
/// on stdout, diagnostics on stderr (mirrors `main()` in cli.ts).
/// In-process entry for the TUI: argv → JSON payload (no printing).
/// `help` is not a JSON command and reports a usage failure.
pub fn run_args(argv: &[String]) -> Result<Value, CliFail> {
    let options = parse_args(argv);
    dispatch(&options)
}

/// Run the CLI; returns the process exit code. Emits the JSON envelope
/// on stdout, diagnostics on stderr (mirrors `main()` in cli.ts).
pub fn run_cli(argv: &[String]) -> i32 {
    let options = parse_args(argv);
    if matches!(options.command.as_str(), "help" | "--help" | "-h") {
        print!("{}", usage_text());
        return 0;
    }
    match dispatch(&options) {
        Ok(payload) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "null".to_string())
            );
            0
        }
        Err(fail) => {
            let mut error = Map::new();
            error.insert(
                "code".into(),
                json!(if fail.code == 2 { "usage" } else { "error" }),
            );
            error.insert("message".into(), json!(fail.message));
            if let Some(kind) = fail.kind {
                error.insert("kind".into(), json!(kind));
            }
            if let Some(Value::Object(extra)) = fail.extra {
                for (k, v) in extra {
                    error.insert(k, v);
                }
            }
            let payload = json!({
                "contract": CONTRACT,
                "ok": false,
                "error": Value::Object(error),
            });
            eprintln!(
                "{}",
                serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string())
            );
            fail.code
        }
    }
}
