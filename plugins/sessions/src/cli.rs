//! rebuildup.sessions CLI — `herdr-plugins.session/v1` command surface
//! for agents and external clients (contract docs/contracts/continuation/session-v1.md,
//! ADR-0040, program #472, ticket #474).
//!
//! Single JSON document on stdout; diagnostics on stderr.
//! Exit 0 success, 1 handled error, 2 usage.
//!
//! The layer owns identity/bindings/lineage only: no routing, no
//! execution, no herdr requirement. `--session`/`--socket` matter only
//! for `adopt --from herdr` session-key resolution.

use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_json::{json, Map, Value};

use crate::model::{
    self, check_bounded, check_optional_bounded, external_ref, external_ref_json, is_session_id,
    new_binding, new_execution, new_session, now_iso, one_of, parse_kv, parse_native_spec,
    session_json, summary_json, ExecutionRef, NativeBinding, Objective, ParentLink, Session,
    BINDING_KINDS, BINDING_SOURCES, EXTERNAL_REF_KINDS, MAX_ARCHIVED, MAX_BINDINGS_PER_SESSION,
    MAX_EXECUTIONS_PER_SESSION, MAX_EXTERNAL_REFS, MAX_OBJECTIVE_REFS, MAX_SESSIONS,
    MAX_STRING_CHARS, PLUGIN_ID, PLUGIN_VERSION, RELATIONSHIPS, STATUSES,
};
use crate::state::{
    active_binding_owner, archive_file_path, archived_total, is_archived, iter_archived,
    load_archive, load_archived_session, load_state, resolve_state_dir, update_state, ArchiveState,
    Mutation, SessionsState, StateError,
};

const CONTRACT: &str = model::CONTRACT;

// --- CLI failure surface ---------------------------------------------------------

/// Structured CLI failure — mirrors the TS `fail()` envelope used by
/// the other native plugins. `exit_code` 2 renders `code:"usage"`;
/// `kind` maps onto the error object verbatim.
#[derive(Debug)]
pub struct CliFailure {
    pub message: String,
    pub exit_code: i32,
    pub kind: Option<String>,
    pub extra: Option<Map<String, Value>>,
}

impl CliFailure {
    fn new(message: impl Into<String>, exit_code: i32) -> Self {
        CliFailure {
            message: message.into(),
            exit_code,
            kind: None,
            extra: None,
        }
    }

    fn usage(message: impl Into<String>) -> Self {
        CliFailure::new(message, 2)
    }

    fn kind(mut self, kind: &str) -> Self {
        self.kind = Some(kind.to_string());
        self
    }

    fn extra(mut self, key: &str, value: Value) -> Self {
        let map = self.extra.get_or_insert_with(Map::new);
        map.insert(key.to_string(), value);
        self
    }

    pub fn error_doc(&self) -> Value {
        let mut error = Map::new();
        error.insert(
            "code".to_string(),
            json!(if self.exit_code == 2 {
                "usage"
            } else {
                "error"
            }),
        );
        error.insert("message".to_string(), json!(self.message));
        if let Some(kind) = &self.kind {
            error.insert("kind".to_string(), json!(kind));
        }
        if let Some(extra) = &self.extra {
            for (k, v) in extra {
                error.insert(k.clone(), v.clone());
            }
        }
        json!({ "contract": CONTRACT, "ok": false, "error": Value::Object(error) })
    }
}

impl std::fmt::Display for CliFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for CliFailure {}

impl From<StateError> for CliFailure {
    fn from(err: StateError) -> Self {
        CliFailure::new(format!("sessions state error: {err}"), 1).kind("state_error")
    }
}

fn fail_kind(kind: &str, message: impl Into<String>) -> CliFailure {
    CliFailure::new(message, 1).kind(kind)
}

fn usage(message: impl Into<String>) -> CliFailure {
    CliFailure::usage(message)
}

fn not_found(what: impl Into<String>) -> CliFailure {
    fail_kind("not_found", format!("{} not found", what.into()))
}

fn invalid(message: impl Into<String>) -> CliFailure {
    fail_kind("invalid_argument", message)
}

// --- options ---------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct CliOptions {
    pub command: String,
    pub args: Vec<String>,
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
    pub state_dir: Option<String>,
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
        state_dir: None,
    };
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--session" => {
                i += 1;
                options.session = args.get(i).cloned();
            }
            "--socket" => {
                i += 1;
                options.socket_path = args.get(i).cloned();
            }
            "--timeout" => {
                i += 1;
                if let Some(raw) = args.get(i) {
                    if let Ok(value) = raw.parse::<f64>() {
                        if value.is_finite() && value > 0.0 {
                            options.timeout_ms = Some(value as u64);
                        }
                    }
                }
            }
            "--state-dir" => {
                i += 1;
                options.state_dir = args.get(i).cloned();
            }
            _ => rest.push(arg.clone()),
        }
        i += 1;
    }
    options.args = rest;
    options
}

// --- per-command flag helpers ------------------------------------------------------

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let index = args.iter().position(|a| a == name)?;
    args.get(index + 1).cloned()
}

fn flag_values(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == name {
            if let Some(value) = args.get(i + 1) {
                out.push(value.clone());
                i += 1;
            }
        }
        i += 1;
    }
    out
}

/// Positional args, skipping values of known value-flags.
fn positionals(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if value_flags.contains(&arg.as_str()) {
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

fn absolute_path(p: &str) -> String {
    let path = Path::new(p);
    if path.is_absolute() {
        p.to_string()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(p).to_string_lossy().into_owned())
            .unwrap_or_else(|_| p.to_string())
    }
}

fn one_positional(
    args: &[String],
    value_flags: &[&str],
    command: &str,
) -> Result<String, CliFailure> {
    let pos = positionals(args, value_flags);
    match pos.len() {
        1 => Ok(pos[0].clone()),
        0 => Err(usage(format!("{command} requires a session id argument"))),
        _ => Err(usage(format!(
            "{command} takes exactly one session id (got {})",
            pos.len()
        ))),
    }
}

fn parse_u64_flag(args: &[String], name: &str) -> Result<Option<u64>, CliFailure> {
    match flag_value(args, name) {
        None => Ok(None),
        Some(raw) => raw.parse::<u64>().map(Some).map_err(|_| {
            invalid(format!(
                "{name} must be a non-negative integer, got {raw:?}"
            ))
        }),
    }
}

fn parse_usize_flag(args: &[String], name: &str) -> Result<Option<usize>, CliFailure> {
    parse_u64_flag(args, name).map(|v| v.map(|n| n as usize))
}

fn expected_revision(args: &[String]) -> Result<u64, CliFailure> {
    let value = flag_value(args, "--expected-revision").ok_or_else(|| {
        usage("mutation requires --expected-revision N (see `show` for the current revision)")
    })?;
    value.parse::<u64>().map_err(|_| {
        invalid(format!(
            "--expected-revision must be an integer, got {value:?}"
        ))
    })
}

// --- shared argument parsers -------------------------------------------------------

struct BindingArgs {
    kind: String,
    run_ref: Option<String>,
    cwd: Option<String>,
    source: String,
    specs: Vec<String>,
}

fn parse_binding_args(args: &[String], defaults_source: &str) -> Result<BindingArgs, CliFailure> {
    let kind = match flag_value(args, "--binding-kind") {
        Some(k) => one_of(&k, &BINDING_KINDS, "--binding-kind").map_err(invalid)?,
        None => "provider_session".to_string(),
    };
    let source = match flag_value(args, "--source") {
        Some(s) => one_of(&s, &BINDING_SOURCES, "--source").map_err(invalid)?,
        None => defaults_source.to_string(),
    };
    let run_ref = flag_value(args, "--native-run");
    check_optional_bounded(&run_ref, "run_ref").map_err(invalid)?;
    let cwd = flag_value(args, "--cwd");
    check_optional_bounded(&cwd, "cwd").map_err(invalid)?;
    let specs = flag_values(args, "--native");
    if specs.len() > MAX_BINDINGS_PER_SESSION {
        return Err(invalid(format!(
            "too many --native bindings ({} > {MAX_BINDINGS_PER_SESSION})",
            specs.len()
        )));
    }
    // Reject duplicate (ns, ref) pairs inside one invocation.
    let mut seen = std::collections::BTreeSet::new();
    for spec in &specs {
        let (ns, reference) = parse_native_spec(spec).map_err(invalid)?;
        if !seen.insert((ns, reference)) {
            return Err(invalid(format!("duplicate --native binding {spec:?}")));
        }
    }
    Ok(BindingArgs {
        kind,
        run_ref,
        cwd,
        source,
        specs,
    })
}

fn parse_objective(args: &[String]) -> Result<Objective, CliFailure> {
    let refs = flag_values(args, "--objective-ref");
    if refs.len() > MAX_OBJECTIVE_REFS {
        return Err(invalid(format!(
            "too many --objective-ref ({} > {MAX_OBJECTIVE_REFS})",
            refs.len()
        )));
    }
    for r in &refs {
        check_bounded(r, "objective.refs[]").map_err(invalid)?;
    }
    let note = flag_value(args, "--note");
    check_optional_bounded(&note, "objective.note").map_err(invalid)?;
    Ok(Objective {
        refs,
        note,
        extra: IndexMap::new(),
    })
}

fn build_bindings(binding_args: &BindingArgs) -> Result<Vec<NativeBinding>, CliFailure> {
    let mut out = Vec::new();
    for spec in &binding_args.specs {
        let (ns, reference) = parse_native_spec(spec).map_err(invalid)?;
        out.push(new_binding(
            &binding_args.kind,
            &ns,
            &reference,
            binding_args.run_ref.clone(),
            binding_args.cwd.clone(),
            &binding_args.source,
        ));
    }
    Ok(out)
}

/// Check every binding against the uniqueness fence; returns the
/// offending `(namespace, ref, owner_session_id)` on conflict.
fn check_binding_conflicts(
    state: &crate::state::SessionsState,
    bindings: &[NativeBinding],
    exclude_session: Option<&str>,
) -> Result<(), CliFailure> {
    for binding in bindings {
        if let Some((owner, _)) =
            active_binding_owner(state, &binding.session_namespace, &binding.session_ref)
        {
            if Some(owner) != exclude_session {
                return Err(fail_kind(
                    "binding_conflict",
                    format!(
                        "native ref {}={} is already actively bound to {}",
                        binding.session_namespace, binding.session_ref, owner
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Live/archived/missing classification for a session id (program
/// #491). Mutations resolve through `require_live_session` /
/// `require_parent_session`; reads use `resolve_read`.
enum TargetLookup<'a> {
    Live(&'a Session),
    Archived,
    Missing,
}

fn lookup_session<'a>(
    state_dir: &Path,
    state: &'a SessionsState,
    archive: &ArchiveState,
    id: &str,
) -> Result<TargetLookup<'a>, CliFailure> {
    if !is_session_id(id) {
        return Err(invalid(format!("malformed session id {id:?}")));
    }
    if let Some(session) = state.sessions.get(id) {
        return Ok(TargetLookup::Live(session));
    }
    if is_archived(state_dir, archive, id) {
        return Ok(TargetLookup::Archived);
    }
    Ok(TargetLookup::Missing)
}

/// Mutation target: live sessions only. Archived records are
/// read-only forever → `session_archived`; unknown ids → `not_found`.
fn require_live_session<'a>(
    state_dir: &Path,
    state: &'a SessionsState,
    archive: &ArchiveState,
    id: &str,
) -> Result<&'a Session, CliFailure> {
    match lookup_session(state_dir, state, archive, id)? {
        TargetLookup::Live(session) => Ok(session),
        TargetLookup::Archived => Err(fail_kind(
            "session_archived",
            format!(
                "session {id} is archived; archived sessions are read-only (see `list --archived`)"
            ),
        )),
        TargetLookup::Missing => Err(not_found(format!("session {id}"))),
    }
}

/// Lineage parent (`fork`, `create --parent`): an archived parent is
/// `not_found` — lineage links are records, not resurrection
/// (contract §Record cap).
fn require_parent_session<'a>(
    state_dir: &Path,
    state: &'a SessionsState,
    archive: &ArchiveState,
    id: &str,
) -> Result<&'a Session, CliFailure> {
    match lookup_session(state_dir, state, archive, id)? {
        TargetLookup::Live(session) => Ok(session),
        TargetLookup::Archived | TargetLookup::Missing => Err(not_found(format!("session {id}"))),
    }
}

/// Read-path resolution: live first, then archive. Returns the record
/// (cloned — archive lives in a separate file) and whether it is
/// archived. `state` must already be loaded by the caller.
fn resolve_read(
    state_dir: &Path,
    state: &SessionsState,
    id: &str,
) -> Result<(Session, bool), CliFailure> {
    if !is_session_id(id) {
        return Err(invalid(format!("malformed session id {id:?}")));
    }
    if let Some(session) = state.sessions.get(id) {
        return Ok((session.clone(), false));
    }
    let archive = load_archive(state_dir)?;
    if let Some(session) = load_archived_session(state_dir, &archive, id) {
        return Ok((session, true));
    }
    Err(not_found(format!("session {id}")))
}

fn require_mutable(session: &Session) -> Result<(), CliFailure> {
    if session.is_closed() {
        return Err(fail_kind(
            "session_closed",
            format!(
                "session {} is closed; no further mutations accepted",
                session.id
            ),
        ));
    }
    Ok(())
}

fn check_revision(session: &Session, expected: u64) -> Result<(), CliFailure> {
    if session.revision != expected {
        return Err(fail_kind(
            "stale_revision",
            format!(
                "expected revision {expected} but session {} is at revision {}",
                session.id, session.revision
            ),
        )
        .extra("current_revision", json!(session.revision))
        .extra("session_id", json!(session.id)));
    }
    Ok(())
}

fn touch(session: &mut Session) {
    session.revision += 1;
    session.updated_at = now_iso();
}

// --- commands ---------------------------------------------------------------------

fn cmd_capability(state_dir: &Path) -> Value {
    json!({
        "contract": CONTRACT,
        "ok": true,
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "build": hoxay_herdr_client::plugin_build_info!(),
        "commands": [
            "capability",
            "create",
            "adopt",
            "bind",
            "observe",
            "continue-plan",
            "fork",
            "transfer",
            "close",
            "list",
            "show",
            "history",
        ],
        "mutation_commands": ["create", "adopt", "bind", "observe", "fork", "transfer", "close"],
        "read_only_commands": ["capability", "continue-plan", "list", "show", "history"],
        "command_metadata": {
            "capability": {"kind": "read", "idempotent": true, "coalesce": true},
            "help": {"kind": "read", "idempotent": true, "coalesce": true},
            "create": {"kind": "mutation"},
            "adopt": {"kind": "mutation", "idempotent": true},
            "bind": {"kind": "mutation"},
            "observe": {"kind": "mutation"},
            "continue-plan": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "fork": {"kind": "mutation"},
            "transfer": {"kind": "mutation"},
            "close": {"kind": "mutation", "idempotent": true},
            "list": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "show": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "history": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
        },
        "requires": { "herdr": false },
        "herdr_required": false,
        "limits": {
            "max_sessions": MAX_SESSIONS,
            "max_archived": MAX_ARCHIVED,
            "max_bindings_per_session": MAX_BINDINGS_PER_SESSION,
            "max_executions_per_session": MAX_EXECUTIONS_PER_SESSION,
            "max_external_refs": MAX_EXTERNAL_REFS,
            "max_objective_refs": MAX_OBJECTIVE_REFS,
            "max_string_chars": MAX_STRING_CHARS,
        },
        "state_dir": state_dir.to_string_lossy(),
        "state_file": state_dir.join("state.json").to_string_lossy(),
        "archive_file": archive_file_path(state_dir).to_string_lossy(),
    })
}

fn cmd_create(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &[
        "--native",
        "--binding-kind",
        "--native-run",
        "--cwd",
        "--objective-ref",
        "--note",
        "--parent",
        "--relationship",
        "--source",
    ];
    let _pos = positionals(args, value_flags);
    if !_pos.is_empty() {
        return Err(usage(format!(
            "create takes no positional arguments (got {:?})",
            _pos
        )));
    }

    let binding_args = parse_binding_args(args, "declared")?;
    let bindings = build_bindings(&binding_args)?;
    let objective = parse_objective(args)?;

    let parent_flag = flag_value(args, "--parent");
    let relationship_flag = flag_value(args, "--relationship");
    let (origin, parent) = match (parent_flag, relationship_flag) {
        (Some(parent_id), Some(rel)) => {
            if !is_session_id(&parent_id) {
                return Err(invalid(format!(
                    "malformed parent session id {parent_id:?}"
                )));
            }
            let rel = one_of(&rel, &RELATIONSHIPS, "--relationship").map_err(invalid)?;
            ("forked".to_string(), Some((parent_id, rel)))
        }
        (None, None) => ("created".to_string(), None),
        (Some(_), None) => {
            return Err(usage(
                "--parent requires --relationship fork|branch|continue",
            ))
        }
        (None, Some(_)) => return Err(usage("--relationship requires --parent SES_ID")),
    };

    let (session, _evicted) = update_state(&cli.state_dir, |state, archive| {
        // Parent must exist live and be mutable-target (not closed);
        // an archived parent is not_found (lineage is not resurrection).
        let parent_link = if let Some((parent_id, rel)) = &parent {
            let parent_session = require_parent_session(&cli.state_dir, state, archive, parent_id)?;
            require_mutable(parent_session)?;
            Some(ParentLink {
                session_id: parent_session.id.clone(),
                relationship: rel.clone(),
                extra: IndexMap::new(),
            })
        } else {
            None
        };
        check_binding_conflicts(state, &bindings, None)?;
        let mut session = new_session(&origin, objective.clone(), parent_link);
        session.bindings = bindings.clone();
        state.sessions.insert(session.id.clone(), session.clone());
        Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(session))
    })?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "create",
        "ok": true,
        "session": session_json(&session),
        "generated_at": now_iso(),
    }))
}

// --- adopt ------------------------------------------------------------------------

/// Bindings + external refs produced by an `adopt --from` helper.
struct AdoptPlan {
    bindings: Vec<NativeBinding>,
    external_refs: Vec<crate::model::ExternalRef>,
    executions: Vec<ExecutionRef>,
}

fn adopt_from_conversations(cli: &Cli) -> Result<AdoptPlan, CliFailure> {
    let args = &cli.options.args;
    let provider = flag_value(args, "--provider")
        .ok_or_else(|| usage("adopt --from conversations requires --provider P"))?;
    let session_id = flag_value(args, "--session-id")
        .ok_or_else(|| usage("adopt --from conversations requires --session-id ID"))?;
    check_bounded(&provider, "--provider").map_err(invalid)?;
    check_bounded(&session_id, "--session-id").map_err(invalid)?;
    let binding = new_binding(
        "provider_session",
        &format!("conversations:{provider}"),
        &session_id,
        None,
        flag_value(args, "--cwd"),
        "adopted",
    );
    Ok(AdoptPlan {
        bindings: vec![binding],
        external_refs: vec![],
        executions: vec![],
    })
}

fn adopt_from_herdr(cli: &Cli) -> Result<AdoptPlan, CliFailure> {
    let args = &cli.options.args;
    let agent = flag_value(args, "--agent")
        .ok_or_else(|| usage("adopt --from herdr requires --agent A"))?;
    let kind =
        flag_value(args, "--kind").ok_or_else(|| usage("adopt --from herdr requires --kind K"))?;
    let value = flag_value(args, "--value")
        .ok_or_else(|| usage("adopt --from herdr requires --value V"))?;
    for (v, f) in [(&agent, "--agent"), (&kind, "--kind"), (&value, "--value")] {
        check_bounded(v, f).map_err(invalid)?;
    }
    // Session key: hostname + canonical socket path, same convention as
    // inbox/projects — an explicit --socket wins; otherwise --session /
    // ambient env resolve through the normal target precedence.
    let session_key = if let Some(sp) = &cli.options.socket_path {
        if !sp.trim().is_empty() {
            let canonical = std::fs::canonicalize(sp)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| absolute_path(sp));
            format!("{} {}", hoxay_herdr_client::target::hostname(), canonical)
        } else {
            herdr_session_key(cli)?
        }
    } else {
        herdr_session_key(cli)?
    };
    // agent_session{agent,kind,value} → composite ref keeps all three
    // fields collision-free inside the session_key-scoped namespace.
    let session_ref = format!("{agent}:{kind}:{value}");
    // Session-id-ish kinds map to provider_session; anything else is a
    // harness-level session handle. `id`/`path` are herdr's only emitted
    // AgentSessionRefKind values (agent_resume.rs): both are native
    // references into the provider's own session store.
    let binding_kind = match kind.as_str() {
        "session" | "session_id" | "sessionid" | "conversation" | "thread" | "id" | "path" => {
            "provider_session"
        }
        _ => "harness_session",
    };
    let binding = new_binding(
        binding_kind,
        &format!("herdr.agent_session:{session_key}"),
        &session_ref,
        None,
        flag_value(args, "--cwd"),
        "adopted",
    );
    Ok(AdoptPlan {
        bindings: vec![binding],
        external_refs: vec![],
        executions: vec![],
    })
}

fn herdr_session_key(cli: &Cli) -> Result<String, CliFailure> {
    hoxay_herdr_client::target::session_key_for(&hoxay_herdr_client::target::ResolveTargetOptions {
        session: cli.options.session.clone(),
        socket_path: None,
        mutation: false,
    })
    .map_err(|e| {
        fail_kind(
            "state_error",
            format!("herdr session key resolution failed: {e}"),
        )
    })
}

fn adopt_from_agent_router(cli: &Cli) -> Result<AdoptPlan, CliFailure> {
    let args = &cli.options.args;
    let task = flag_value(args, "--task");
    let attempt = flag_value(args, "--attempt");
    if task.is_none() && attempt.is_none() {
        return Err(usage(
            "adopt --from agent-router requires --task T and/or --attempt KEY",
        ));
    }
    for (v, f) in [(task.as_ref(), "--task"), (attempt.as_ref(), "--attempt")] {
        if let Some(v) = v {
            check_bounded(v, f).map_err(invalid)?;
        }
    }
    let runtime = flag_value(args, "--runtime").unwrap_or_else(|| "other".to_string());
    check_bounded(&runtime, "--runtime").map_err(invalid)?;

    let mut external_refs = Vec::new();
    let mut surface_refs = IndexMap::new();
    if let Some(t) = &task {
        external_refs.push(external_ref("agent_router_task", t));
        surface_refs.insert("task".to_string(), t.clone());
    }
    if let Some(a) = &attempt {
        external_refs.push(external_ref("agent_router_attempt", a));
        surface_refs.insert("attempt".to_string(), a.clone());
    }
    let mut surface_extra = IndexMap::new();
    let exec = new_execution(
        &runtime,
        flag_value(args, "--host"),
        crate::model::ExecutionSurface {
            kind: "agent_router".to_string(),
            refs: surface_refs,
            extra: std::mem::take(&mut surface_extra),
        },
        flag_value(args, "--route"),
        flag_value(args, "--cwd"),
        None,
        external_refs.clone(),
        "observe",
        flag_value(args, "--note"),
    );
    Ok(AdoptPlan {
        bindings: vec![],
        external_refs,
        executions: vec![exec],
    })
}

fn cmd_adopt(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let from = flag_value(args, "--from");
    let into = flag_value(args, "--into");
    let expected = if into.is_some() {
        Some(expected_revision(args)?)
    } else {
        None
    };

    // Gather presented bindings: explicit --native plus the --from plan.
    let binding_args = parse_binding_args(args, "adopted")?;
    let explicit = build_bindings(&binding_args)?;

    let mut plan = AdoptPlan {
        bindings: explicit,
        external_refs: vec![],
        executions: vec![],
    };
    match from.as_deref() {
        None => {}
        Some("conversations") => {
            let p = adopt_from_conversations(cli)?;
            plan.bindings.extend(p.bindings);
            plan.external_refs.extend(p.external_refs);
            plan.executions.extend(p.executions);
        }
        Some("herdr") => {
            let p = adopt_from_herdr(cli)?;
            plan.bindings.extend(p.bindings);
            plan.external_refs.extend(p.external_refs);
            plan.executions.extend(p.executions);
        }
        Some("agent-router") => {
            let p = adopt_from_agent_router(cli)?;
            plan.bindings.extend(p.bindings);
            plan.external_refs.extend(p.external_refs);
            plan.executions.extend(p.executions);
        }
        Some(other) => {
            return Err(invalid(format!(
                "unknown --from {other:?}: expected conversations|herdr|agent-router"
            )))
        }
    }

    if plan.bindings.is_empty() && plan.external_refs.is_empty() {
        return Err(usage(
            "adopt requires at least one identity source: --native NS=REF, --from conversations|herdr|agent-router",
        ));
    }
    if plan.external_refs.len() > MAX_EXTERNAL_REFS {
        return Err(invalid(format!(
            "too many external refs ({} > {MAX_EXTERNAL_REFS})",
            plan.external_refs.len()
        )));
    }
    let objective = parse_objective(args)?;

    let into_id = into.clone();
    let (outcome, _evicted) = update_state(&cli.state_dir, |state, archive| {
        adopt_locked(
            &cli.state_dir,
            state,
            archive,
            &into_id,
            expected,
            &plan,
            &objective,
        )
    })?;

    let mut payload = json!({
        "contract": CONTRACT,
        "command": "adopt",
        "ok": true,
        "session": session_json(&outcome.session),
        "generated_at": now_iso(),
    });
    if outcome.deduplicated {
        payload["deduplicated"] = json!(true);
    }
    if outcome.archived {
        payload["archived"] = json!(true);
    }
    Ok(payload)
}

/// What adopt resolved to inside the lock.
struct AdoptOutcome {
    session: Session,
    /// True when the dedup match lives in the archive (read-only).
    archived: bool,
    deduplicated: bool,
}

/// Adopt classification — runs entirely inside the single-writer
/// lock (program #491): parallel adopts of identical refs converge on
/// one session because dedup detection and insert share the critical
/// section. `--into` is fail-closed: dedup/conflict are evaluated
/// against the target only; refs owned by any other session are
/// `binding_conflict`, never a silent substitute.
fn adopt_locked(
    state_dir: &Path,
    state: &mut SessionsState,
    archive: &ArchiveState,
    into: &Option<String>,
    expected: Option<u64>,
    plan: &AdoptPlan,
    objective: &Objective,
) -> Result<Mutation<AdoptOutcome>, CliFailure> {
    // --into: resolve the pinned target first (fail-closed).
    let mut pinned: Option<Session> = None;
    if let Some(id) = into {
        let target = require_live_session(state_dir, state, archive, id)?;
        require_mutable(target)?;
        // expected is guaranteed Some whenever --into is given.
        check_revision(target, expected.unwrap_or(0))?;
        pinned = Some(target.clone());
    }

    // Sessions carrying ALL presented external refs (live + archived).
    let carries_all = |s: &Session| {
        !plan.external_refs.is_empty()
            && plan.external_refs.iter().all(|wanted| {
                s.external_refs
                    .iter()
                    .any(|r| r.kind == wanted.kind && r.value == wanted.value)
            })
    };
    let live_ext: Vec<String> = state
        .sessions
        .values()
        .filter(|s| carries_all(s))
        .map(|s| s.id.clone())
        .collect();
    // Archived matches span the hot tier AND the spill tier
    // (`archive.d/`); iter_archived parses spill files on demand.
    let arch_sessions = iter_archived(state_dir, archive)?;
    let arch_ext: Vec<String> = arch_sessions
        .iter()
        .filter(|s| carries_all(s))
        .map(|s| s.id.clone())
        .collect();

    if let Some(target) = &pinned {
        let tid = target.id.clone();
        // Fail-closed: refs carried by ANY other session → conflict.
        if live_ext.iter().any(|id| *id != tid) || arch_ext.iter().any(|id| *id != tid) {
            return Err(fail_kind(
                "binding_conflict",
                format!(
                    "external refs already adopted by another session; cannot adopt --into {tid}"
                ),
            ));
        }
        // Bindings: each must be unowned or already active on target.
        let mut new_bindings: Vec<NativeBinding> = Vec::new();
        for binding in &plan.bindings {
            match active_binding_owner(state, &binding.session_namespace, &binding.session_ref) {
                Some((owner, _)) if owner != tid => {
                    return Err(fail_kind(
                        "binding_conflict",
                        format!(
                            "native ref {}={} is already actively bound to {owner}",
                            binding.session_namespace, binding.session_ref
                        ),
                    ));
                }
                Some(_) => {} // already active on target → dedup, skip
                None => new_bindings.push(binding.clone()),
            }
        }
        // External refs not already carried by the target.
        let new_ext: Vec<crate::model::ExternalRef> = plan
            .external_refs
            .iter()
            .filter(|wanted| {
                !target
                    .external_refs
                    .iter()
                    .any(|r| r.kind == wanted.kind && r.value == wanted.value)
            })
            .cloned()
            .collect();
        if new_bindings.is_empty() && new_ext.is_empty() {
            return Ok(Mutation::Unchanged(AdoptOutcome {
                session: target.clone(),
                archived: false,
                deduplicated: true,
            }));
        }
        if target.bindings.len() + new_bindings.len() > MAX_BINDINGS_PER_SESSION {
            return Err(invalid(format!(
                "bindings would exceed {MAX_BINDINGS_PER_SESSION}"
            )));
        }
        if target.external_refs.len() + new_ext.len() > MAX_EXTERNAL_REFS {
            return Err(invalid(format!(
                "external_refs would exceed {MAX_EXTERNAL_REFS}"
            )));
        }
        let mut target = target.clone();
        target.bindings.extend(new_bindings);
        target.external_refs.extend(new_ext);
        for mut exec in plan.executions.clone() {
            exec.seq = target.executions.len() as u64 + 1;
            target.executions.push(exec);
        }
        if !objective.refs.is_empty() {
            target.objective.refs.extend(objective.refs.clone());
            target.objective.refs.dedup();
        }
        if objective.note.is_some() && target.objective.note.is_none() {
            target.objective.note = objective.note.clone();
        }
        touch(&mut target);
        state.sessions.insert(target.id.clone(), target.clone());
        return Ok(Mutation::Changed(AdoptOutcome {
            session: target,
            archived: false,
            deduplicated: false,
        }));
    }

    // No --into: agent-router dedup matches anywhere (live first,
    // then archive — a pinned id recorded before archival still
    // resolves, honestly marked).
    if plan.bindings.is_empty() && !plan.external_refs.is_empty() {
        if let Some(id) = live_ext.first() {
            let session = state.sessions.get(id).expect("live match").clone();
            return Ok(Mutation::Unchanged(AdoptOutcome {
                session,
                archived: false,
                deduplicated: true,
            }));
        }
        if let Some(id) = arch_ext.first() {
            let session = load_archived_session(state_dir, archive, id).expect("archived match");
            return Ok(Mutation::Unchanged(AdoptOutcome {
                session,
                archived: true,
                deduplicated: true,
            }));
        }
    }

    // Native-binding classification: ALL presented pairs bound to the
    // SAME live session → idempotent dedup; any pair owned elsewhere →
    // conflict (partial coverage is never silently completed).
    let mut owners: Vec<&str> = Vec::new();
    for binding in &plan.bindings {
        if let Some((owner, _)) =
            active_binding_owner(state, &binding.session_namespace, &binding.session_ref)
        {
            if !owners.contains(&owner) {
                owners.push(owner);
            }
        }
    }
    match owners.len() {
        0 => {}
        1 => {
            let owner = owners[0];
            let all_bound = plan.bindings.iter().all(|b| {
                active_binding_owner(state, &b.session_namespace, &b.session_ref)
                    .map(|(o, _)| o == owner)
                    .unwrap_or(false)
            });
            if all_bound {
                let session = state.sessions.get(owner).expect("owner exists").clone();
                return Ok(Mutation::Unchanged(AdoptOutcome {
                    session,
                    archived: false,
                    deduplicated: true,
                }));
            }
            return Err(fail_kind(
                "binding_conflict",
                format!(
                    "native refs already bound to {owner}; use `bind`/`adopt --into` with --expected-revision to extend that session"
                ),
            ));
        }
        _ => {
            return Err(fail_kind(
                "binding_conflict",
                "presented native refs are bound to different sessions",
            ))
        }
    }

    // Mint a new session.
    let mut session = new_session("adopted", objective.clone(), None);
    session.bindings = plan.bindings.clone();
    session.external_refs = plan.external_refs.clone();
    for mut exec in plan.executions.clone() {
        exec.seq = session.executions.len() as u64 + 1;
        session.executions.push(exec);
    }
    state.sessions.insert(session.id.clone(), session.clone());
    Ok(Mutation::Changed(AdoptOutcome {
        session,
        archived: false,
        deduplicated: false,
    }))
}

// --- bind / observe ---------------------------------------------------------------

fn cmd_bind(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &[
        "--native",
        "--binding-kind",
        "--native-run",
        "--cwd",
        "--source",
        "--expected-revision",
    ];
    let id = one_positional(args, value_flags, "bind")?;
    let expected = expected_revision(args)?;
    let binding_args = parse_binding_args(args, "declared")?;
    if binding_args.specs.len() != 1 {
        return Err(usage("bind takes exactly one --native NS=REF"));
    }
    let binding = build_bindings(&binding_args)?.remove(0);

    let (session, _evicted) = update_state(&cli.state_dir, |state, archive| {
        let target = require_live_session(&cli.state_dir, state, archive, &id)?;
        require_mutable(target)?;
        check_revision(target, expected)?;
        check_binding_conflicts(state, std::slice::from_ref(&binding), Some(&id))?;
        // Idempotent re-bind: a pair already active on THIS session is
        // refreshed in place (last_seen_at/cwd) instead of minting a
        // duplicate binding row. Cross-session conflicts were already
        // rejected by check_binding_conflicts above.
        let refresh_idx = target.bindings.iter().position(|b| {
            b.status == "active"
                && b.session_namespace == binding.session_namespace
                && b.session_ref == binding.session_ref
        });
        let mut target = target.clone();
        if let Some(idx) = refresh_idx {
            target.bindings[idx].last_seen_at = now_iso();
            if binding.cwd.is_some() {
                target.bindings[idx].cwd = binding.cwd.clone();
            }
            touch(&mut target);
            state.sessions.insert(target.id.clone(), target.clone());
            return Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(target));
        }
        if target.bindings.len() >= MAX_BINDINGS_PER_SESSION {
            return Err(fail_kind(
                "limit_exceeded",
                format!("bindings would exceed {MAX_BINDINGS_PER_SESSION}"),
            ));
        }
        target.bindings.push(binding.clone());
        touch(&mut target);
        state.sessions.insert(target.id.clone(), target.clone());
        Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(target))
    })?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "bind",
        "ok": true,
        "session": session_json(&session),
        "generated_at": now_iso(),
    }))
}

/// Parsed `--surface`/`--surface-ref`/`--external` flag group shared by
/// `observe` and `transfer`.
struct SurfaceArgs {
    kind: Option<String>,
    refs: IndexMap<String, String>,
    externals: Vec<crate::model::ExternalRef>,
}

fn parse_surface_and_externals(args: &[String]) -> Result<SurfaceArgs, CliFailure> {
    let surface_kind = flag_value(args, "--surface");
    if let Some(k) = &surface_kind {
        check_bounded(k, "--surface").map_err(invalid)?;
    }
    let mut surface_refs = IndexMap::new();
    for spec in flag_values(args, "--surface-ref") {
        let (k, v) = parse_kv(&spec, "--surface-ref").map_err(invalid)?;
        if surface_refs.len() >= MAX_EXTERNAL_REFS {
            return Err(invalid("too many --surface-ref"));
        }
        surface_refs.insert(k, v);
    }
    let mut externals = Vec::new();
    for spec in flag_values(args, "--external") {
        let (kind, value) = parse_kv(&spec, "--external").map_err(invalid)?;
        one_of(&kind, &EXTERNAL_REF_KINDS, "--external kind").map_err(invalid)?;
        externals.push(external_ref(&kind, &value));
    }
    Ok(SurfaceArgs {
        kind: surface_kind,
        refs: surface_refs,
        externals,
    })
}

fn cmd_observe(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &[
        "--runtime",
        "--host",
        "--surface",
        "--surface-ref",
        "--route",
        "--cwd",
        "--agent-session",
        "--seq",
        "--external",
        "--note",
        "--expected-revision",
    ];
    let id = one_positional(args, value_flags, "observe")?;
    let expected = expected_revision(args)?;
    let runtime =
        flag_value(args, "--runtime").ok_or_else(|| usage("observe requires --runtime R"))?;
    check_bounded(&runtime, "--runtime").map_err(invalid)?;
    let host = flag_value(args, "--host");
    check_optional_bounded(&host, "--host").map_err(invalid)?;
    let route = flag_value(args, "--route");
    check_optional_bounded(&route, "--route").map_err(invalid)?;
    let cwd = flag_value(args, "--cwd");
    check_optional_bounded(&cwd, "--cwd").map_err(invalid)?;
    let note = flag_value(args, "--note");
    check_optional_bounded(&note, "--note").map_err(invalid)?;
    let agent_session = flag_value(args, "--agent-session");
    check_optional_bounded(&agent_session, "--agent-session").map_err(invalid)?;
    let seq_flag = parse_u64_flag(args, "--seq")?;

    let surface_args = parse_surface_and_externals(args)?;
    let generation = if agent_session.is_some() || seq_flag.is_some() {
        Some(crate::model::GenerationRef {
            agent_session,
            seq: seq_flag.map(|n| n as f64),
            extra: IndexMap::new(),
        })
    } else {
        None
    };
    let surface = crate::model::ExecutionSurface {
        kind: surface_args
            .kind
            .clone()
            .unwrap_or_else(|| "unspecified".to_string()),
        refs: surface_args.refs.clone(),
        extra: IndexMap::new(),
    };

    let (session, _evicted) = update_state(&cli.state_dir, |state, archive| {
        let target = require_live_session(&cli.state_dir, state, archive, &id)?;
        require_mutable(target)?;
        check_revision(target, expected)?;
        if target.executions.len() >= MAX_EXECUTIONS_PER_SESSION {
            return Err(fail_kind(
                "limit_exceeded",
                format!("executions would exceed {MAX_EXECUTIONS_PER_SESSION}"),
            ));
        }
        if target.external_refs.len() + surface_args.externals.len() > MAX_EXTERNAL_REFS {
            return Err(fail_kind(
                "limit_exceeded",
                format!("external_refs would exceed {MAX_EXTERNAL_REFS}"),
            ));
        }
        let mut target = target.clone();
        let mut exec = new_execution(
            &runtime,
            host.clone(),
            crate::model::ExecutionSurface {
                kind: surface.kind.clone(),
                refs: surface.refs.clone(),
                extra: IndexMap::new(),
            },
            route.clone(),
            cwd.clone(),
            generation.clone(),
            surface_args.externals.clone(),
            "observe",
            note.clone(),
        );
        exec.seq = target.executions.len() as u64 + 1;
        target.executions.push(exec);
        target.external_refs.extend(surface_args.externals.clone());
        touch(&mut target);
        state.sessions.insert(target.id.clone(), target.clone());
        Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(target))
    })?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "observe",
        "ok": true,
        "session": session_json(&session),
        "generated_at": now_iso(),
    }))
}

// --- continue-plan ------------------------------------------------------------------

fn cmd_continue_plan(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &["--target-runtime", "--target-host"];
    let id = one_positional(args, value_flags, "continue-plan")?;
    let target_runtime = flag_value(args, "--target-runtime");
    let target_host = flag_value(args, "--target-host");

    let state = load_state(&cli.state_dir)?;
    let (session, archived) = resolve_read(&cli.state_dir, &state, &id)?;

    let mut resume = Vec::new();
    let mut warnings = Vec::new();
    for binding in &session.bindings {
        if binding.status != "active" {
            continue;
        }
        let portable: Vec<Value> = session
            .external_refs
            .iter()
            .filter(|r| matches!(r.kind.as_str(), "handoff_record" | "conversation_session"))
            .map(external_ref_json)
            .collect();
        resume.push(json!({
            "binding_id": binding.binding_id,
            "kind": binding.kind,
            "session_namespace": binding.session_namespace,
            "session_ref": binding.session_ref,
            "run_ref": binding.run_ref,
            "cwd": binding.cwd,
            "resume_hint": {
                "strategy": "native_resume",
                "argv_hint": Value::Null,
                "notes": "caller maps session_ref to the provider's resume mechanism; this layer never launches",
            },
            "portable_context_refs": portable,
        }));
    }
    if resume.is_empty() && !session.bindings.is_empty() {
        warnings.push(json!(
            "all native bindings are superseded; no active resume target"
        ));
    }
    if session.is_closed() {
        warnings.push(json!(
            "session is closed; continuing requires a new session or explicit reopen policy"
        ));
    }

    // Suggested target: latest transfer intent, else latest observation.
    let latest_transfer = session
        .executions
        .iter()
        .rev()
        .find(|e| e.intent.as_deref() == Some("transfer"));
    let latest_observe = session
        .executions
        .iter()
        .rev()
        .find(|e| e.intent.as_deref() != Some("transfer"));
    let suggested = latest_transfer.or(latest_observe).map(|e| {
        json!({
            "runtime": e.runtime,
            "host": e.host,
            "observed_at": e.observed_at,
            "intent": e.intent,
            "note": "latest recorded execution signal; liveness is NOT verified",
        })
    });
    let _ = (target_runtime, target_host); // accepted for forward-compat; v1 ignores

    // Portable context refs are ALSO surfaced at top level: a session
    // with zero bindings emits `resume: []`, and per-entry refs alone
    // would make cross-harness transfer unreachable exactly when it is
    // needed (program #491 / dotfiles#281).
    let portable_top: Vec<Value> = session
        .external_refs
        .iter()
        .filter(|r| matches!(r.kind.as_str(), "handoff_record" | "conversation_session"))
        .map(external_ref_json)
        .collect();
    let mut payload = json!({
        "contract": CONTRACT,
        "command": "continue-plan",
        "ok": true,
        "session_id": session.id,
        "revision": session.revision,
        "status": session.status,
        "resume": resume,
        "portable_context_refs": portable_top,
        "suggested_target": suggested,
        "external_refs": session.external_refs.iter().map(external_ref_json).collect::<Vec<_>>(),
        "warnings": warnings,
        "generated_at": now_iso(),
    });
    if archived {
        payload["archived"] = json!(true);
    }
    Ok(payload)
}

// --- fork / transfer / close ---------------------------------------------------------

fn cmd_fork(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &[
        "--relationship",
        "--native",
        "--binding-kind",
        "--native-run",
        "--cwd",
        "--objective-ref",
        "--note",
        "--source",
        "--runtime",
        "--host",
    ];
    let parent_id = one_positional(args, value_flags, "fork")?;
    if !is_session_id(&parent_id) {
        return Err(invalid(format!("malformed session id {parent_id:?}")));
    }
    let relationship = match flag_value(args, "--relationship") {
        Some(r) => one_of(&r, &RELATIONSHIPS, "--relationship").map_err(invalid)?,
        None => "fork".to_string(),
    };
    let binding_args = parse_binding_args(args, "declared")?;
    let bindings = build_bindings(&binding_args)?;
    let objective = parse_objective(args)?;
    let runtime_flag = flag_value(args, "--runtime");
    if let Some(r) = &runtime_flag {
        check_bounded(r, "--runtime").map_err(invalid)?;
    }

    let (session, _evicted) = update_state(&cli.state_dir, |state, archive| {
        let parent = require_parent_session(&cli.state_dir, state, archive, &parent_id)?;
        require_mutable(parent)?;
        check_binding_conflicts(state, &bindings, None)?;
        let mut child = new_session(
            "forked",
            objective.clone(),
            Some(ParentLink {
                session_id: parent.id.clone(),
                relationship: relationship.clone(),
                extra: IndexMap::new(),
            }),
        );
        child.bindings = bindings.clone();
        // An opening observation is recorded only when the caller
        // names a runtime; the layer never assumes where the fork runs.
        if let Some(runtime) = &runtime_flag {
            let mut exec = new_execution(
                runtime,
                flag_value(args, "--host"),
                crate::model::ExecutionSurface {
                    kind: "fork".to_string(),
                    refs: IndexMap::new(),
                    extra: IndexMap::new(),
                },
                None,
                flag_value(args, "--cwd"),
                None,
                vec![],
                "observe",
                objective.note.clone(),
            );
            exec.seq = 1;
            child.executions.push(exec);
        }
        state.sessions.insert(child.id.clone(), child.clone());
        Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(child))
    })?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "fork",
        "ok": true,
        "session": session_json(&session),
        "generated_at": now_iso(),
    }))
}

fn cmd_transfer(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &[
        "--runtime",
        "--host",
        "--surface",
        "--surface-ref",
        "--route",
        "--cwd",
        "--release-binding",
        "--note",
        "--expected-revision",
    ];
    let id = one_positional(args, value_flags, "transfer")?;
    let expected = expected_revision(args)?;
    let runtime =
        flag_value(args, "--runtime").ok_or_else(|| usage("transfer requires --runtime R"))?;
    check_bounded(&runtime, "--runtime").map_err(invalid)?;
    let host = flag_value(args, "--host");
    check_optional_bounded(&host, "--host").map_err(invalid)?;
    let route = flag_value(args, "--route");
    check_optional_bounded(&route, "--route").map_err(invalid)?;
    let cwd = flag_value(args, "--cwd");
    check_optional_bounded(&cwd, "--cwd").map_err(invalid)?;
    let note = flag_value(args, "--note");
    check_optional_bounded(&note, "--note").map_err(invalid)?;
    let release_ids = flag_values(args, "--release-binding");
    let surface_args = parse_surface_and_externals(args)?;

    let (session, _evicted) = update_state(&cli.state_dir, |state, archive| {
        let target = require_live_session(&cli.state_dir, state, archive, &id)?;
        require_mutable(target)?;
        check_revision(target, expected)?;
        if target.executions.len() >= MAX_EXECUTIONS_PER_SESSION {
            return Err(fail_kind(
                "limit_exceeded",
                format!("executions would exceed {MAX_EXECUTIONS_PER_SESSION}"),
            ));
        }
        let mut target = target.clone();
        for binding_id in &release_ids {
            let idx = target
                .find_binding(binding_id)
                .ok_or_else(|| not_found(format!("binding {binding_id} on session {id}")))?;
            if target.bindings[idx].status == "superseded" {
                continue; // idempotent re-release
            }
            target.bindings[idx].status = "superseded".to_string();
            target.bindings[idx].last_seen_at = now_iso();
        }
        let mut exec = new_execution(
            &runtime,
            host.clone(),
            crate::model::ExecutionSurface {
                kind: surface_args
                    .kind
                    .clone()
                    .unwrap_or_else(|| "transfer".to_string()),
                refs: surface_args.refs.clone(),
                extra: IndexMap::new(),
            },
            route.clone(),
            cwd.clone(),
            None,
            vec![],
            "transfer",
            note.clone(),
        );
        exec.seq = target.executions.len() as u64 + 1;
        target.executions.push(exec);
        touch(&mut target);
        state.sessions.insert(target.id.clone(), target.clone());
        Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(target))
    })?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "transfer",
        "ok": true,
        "session": session_json(&session),
        "generated_at": now_iso(),
    }))
}

fn cmd_close(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &["--note", "--expected-revision"];
    let id = one_positional(args, value_flags, "close")?;
    let expected = expected_revision(args)?;
    let note = flag_value(args, "--note");
    check_optional_bounded(&note, "--note").map_err(invalid)?;

    let (session, _evicted) = update_state(&cli.state_dir, |state, archive| {
        let target = require_live_session(&cli.state_dir, state, archive, &id)?;
        if target.is_closed() {
            // Idempotent close: same revision already terminal — report
            // honestly rather than erroring on a repeated close.
            check_revision(target, expected)?;
            return Ok::<Mutation<Session>, CliFailure>(Mutation::Unchanged(target.clone()));
        }
        check_revision(target, expected)?;
        let mut target = target.clone();
        target.status = "closed".to_string();
        if note.is_some() {
            target.extra.insert(
                "close_note".to_string(),
                Value::String(note.clone().unwrap()),
            );
        }
        touch(&mut target);
        state.sessions.insert(target.id.clone(), target.clone());
        Ok::<Mutation<Session>, CliFailure>(Mutation::Changed(target))
    })?;

    Ok(json!({
        "contract": CONTRACT,
        "command": "close",
        "ok": true,
        "session": session_json(&session),
        "generated_at": now_iso(),
    }))
}

// --- reads -------------------------------------------------------------------------

fn cmd_list(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let value_flags: &[&str] = &["--status", "--limit", "--external", "--binding"];
    let _pos = positionals(args, value_flags);
    if !_pos.is_empty() {
        return Err(usage("list takes no positional arguments".to_string()));
    }
    let status_filter = flag_value(args, "--status");
    if let Some(s) = &status_filter {
        one_of(s, &STATUSES, "--status").map_err(invalid)?;
    }
    // Reverse lookup (#476): --external KIND=VALUE filters to sessions
    // carrying every given external ref — the task/attempt → session
    // direction for Agent Router interop.
    let mut external_filters: Vec<(String, String)> = Vec::new();
    for spec in flag_values(args, "--external") {
        let (kind, value) = parse_kv(&spec, "--external").map_err(invalid)?;
        one_of(&kind, &EXTERNAL_REF_KINDS, "--external kind").map_err(invalid)?;
        external_filters.push((kind, value));
    }
    // Reverse lookup by binding (#477): --binding NS=REF filters to
    // sessions holding a binding with that session_namespace+session_ref —
    // the conversation/herdr adopted-session → logical session direction.
    let mut binding_filters: Vec<(String, String)> = Vec::new();
    for spec in flag_values(args, "--binding") {
        let (ns, value) = parse_kv(&spec, "--binding").map_err(invalid)?;
        binding_filters.push((ns, value));
    }
    let limit = parse_usize_flag(args, "--limit")?
        .unwrap_or(100)
        .clamp(1, 500);
    // --archived is a boolean flag (no value); positionals already
    // skips "--"-prefixed args.
    let archived_only = args.iter().any(|a| a == "--archived");

    let state = load_state(&cli.state_dir)?;
    // The archive is read when listing it directly or when a reverse
    // lookup must span live + archived (pinned ids recorded before
    // archival must still resolve — contract §list).
    let needs_archive =
        archived_only || !external_filters.is_empty() || !binding_filters.is_empty();
    let archive = if needs_archive {
        load_archive(&cli.state_dir)?
    } else {
        crate::state::empty_archive()
    };

    let matches = |s: &Session| {
        status_filter
            .as_deref()
            .map(|f| s.status == f)
            .unwrap_or(true)
            && external_filters.iter().all(|(kind, value)| {
                s.external_refs
                    .iter()
                    .any(|r| r.kind == *kind && r.value == *value)
            })
            && binding_filters.iter().all(|(ns, value)| {
                s.bindings
                    .iter()
                    .any(|b| b.session_namespace == *ns && b.session_ref == *value)
            })
    };

    // (session, archived) rows, newest updated_at first. Archived rows
    // span the hot tier and the `archive.d/` spill tier (#503).
    let mut rows: Vec<(Session, bool)> = Vec::new();
    if archived_only || !external_filters.is_empty() || !binding_filters.is_empty() {
        for s in iter_archived(&cli.state_dir, &archive)? {
            rows.push((s, true));
        }
    }
    if !archived_only {
        rows.extend(state.sessions.values().cloned().map(|s| (s, false)));
    }
    rows.retain(|(s, _)| matches(s));
    rows.sort_by(|a, b| b.0.updated_at.cmp(&a.0.updated_at));
    let total = rows.len();
    let page: Vec<Value> = rows
        .iter()
        .take(limit)
        .map(|(s, archived)| summary_json(s, *archived))
        .collect();

    // `dropped` = permanent losses only: pre-archive evictions
    // (state.evicted_total, frozen) + pre-spill archive overflow
    // (archive.dropped_total, frozen since #503 — spill loses nothing).
    // Archived-but-retained sessions (hot + spill) are recoverable and
    // NOT counted.
    let dropped = state.evicted_total + archive.dropped_total;
    let mut payload = json!({
        "contract": CONTRACT,
        "command": "list",
        "ok": true,
        "sessions": page,
        "total": total,
        "generated_at": now_iso(),
    });
    let archived_n = archived_total(&cli.state_dir, &archive);
    if archived_n > 0 {
        payload["archived_total"] = json!(archived_n);
    }
    if dropped > 0 {
        payload["dropped"] = json!(dropped);
    }
    Ok(payload)
}

fn cmd_show(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let id = one_positional(args, &[], "show")?;
    let state = load_state(&cli.state_dir)?;
    let (session, archived) = resolve_read(&cli.state_dir, &state, &id)?;

    // Per-binding resolution: conflict = same (namespace, ref) actively
    // owned by a DIFFERENT session (reported, never auto-resolved).
    // Liveness of the native session is never verified by this layer.
    let mut resolved = Vec::new();
    for binding in &session.bindings {
        let mut entry = Map::new();
        entry.insert("binding_id".into(), json!(binding.binding_id));
        entry.insert("status".into(), json!(binding.status));
        let conflict = if binding.status == "active" {
            active_binding_owner(&state, &binding.session_namespace, &binding.session_ref)
                .map(|(owner, _)| owner != session.id)
                .unwrap_or(false)
        } else {
            false
        };
        entry.insert("conflict".into(), json!(conflict));
        entry.insert("liveness".into(), json!("unchecked"));
        resolved.push(Value::Object(entry));
    }

    let mut payload = json!({
        "contract": CONTRACT,
        "command": "show",
        "ok": true,
        "session": session_json(&session),
        "resolution": {
            "state": "unchecked",
            "note": "identity/binding resolution only; native-session liveness is not verified by this layer",
            "bindings": resolved,
        },
        "generated_at": now_iso(),
    });
    if archived {
        payload["archived"] = json!(true);
    }
    Ok(payload)
}

fn cmd_history(cli: &Cli) -> Result<Value, CliFailure> {
    let args = &cli.options.args;
    let id = one_positional(args, &[], "history")?;
    let state = load_state(&cli.state_dir)?;
    let (session, archived) = resolve_read(&cli.state_dir, &state, &id)?;

    // Derived chronological view: binding sightings + execution
    // observations. Binding status transitions other than current
    // status are not tracked (documented limitation).
    let mut events: Vec<Value> = Vec::new();
    for binding in &session.bindings {
        events.push(json!({
            "at": binding.first_seen_at,
            "kind": "binding_added",
            "binding_id": binding.binding_id,
            "binding_kind": binding.kind,
            "session_namespace": binding.session_namespace,
            "session_ref": binding.session_ref,
            "source": binding.source,
        }));
        if binding.last_seen_at != binding.first_seen_at {
            events.push(json!({
                "at": binding.last_seen_at,
                "kind": "binding_seen",
                "binding_id": binding.binding_id,
                "status": binding.status,
            }));
        }
    }
    for exec in &session.executions {
        events.push(json!({
            "at": exec.observed_at,
            "kind": "execution",
            "seq": exec.seq,
            "intent": exec.intent,
            "runtime": exec.runtime,
            "host": exec.host,
            "surface": exec.surface.kind,
            "note": exec.note,
        }));
    }
    events.push(json!({
        "at": session.created_at,
        "kind": "session_created",
        "origin": session.origin,
    }));
    events.push(json!({
        "at": session.updated_at,
        "kind": "session_updated",
        "revision": session.revision,
        "status": session.status,
    }));
    events.sort_by(|a, b| {
        let ka = (
            a["at"].as_str().unwrap_or(""),
            a["seq"].as_u64().unwrap_or(0),
        );
        let kb = (
            b["at"].as_str().unwrap_or(""),
            b["seq"].as_u64().unwrap_or(0),
        );
        ka.cmp(&kb)
    });

    let mut payload = json!({
        "contract": CONTRACT,
        "command": "history",
        "ok": true,
        "session_id": session.id,
        "events": events,
        "generated_at": now_iso(),
    });
    if archived {
        payload["archived"] = json!(true);
    }
    Ok(payload)
}

// --- dispatch ------------------------------------------------------------------------

struct Cli {
    options: CliOptions,
    state_dir: PathBuf,
}

const USAGE: &str = "rebuildup.sessions — harness-independent logical session identity (contract herdr-plugins.session/v1)\n\nUsage:\n  sessions create [--native NS=REF ...] [--binding-kind KIND]\n      [--native-run RUN] [--cwd PATH] [--objective-ref REF ...]\n      [--note TEXT] [--parent SES --relationship fork|branch|continue]\n      [--source declared|observed|adopted]\n  sessions adopt (--native NS=REF ... | --from conversations|herdr|agent-router ...)
      [--into SES --expected-revision N] [--objective-ref REF ...]\n      [--note TEXT] [--session NAME] [--socket PATH]\n  sessions bind SES --native NS=REF [--binding-kind KIND] [--native-run RUN]\n      [--cwd PATH] [--source S] --expected-revision N\n  sessions observe SES --runtime R [--host H] [--surface KIND]\n      [--surface-ref K=V ...] [--route R] [--cwd PATH]\n      [--agent-session V] [--seq N] [--external KIND=VALUE ...]\n      [--note TEXT] --expected-revision N\n  sessions continue-plan SES [--target-runtime R] [--target-host H]\n  sessions fork PARENT [--relationship fork|branch|continue]\n      [--native NS=REF ...] [--objective-ref REF ...] [--note TEXT]\n      [--runtime R] [--host H] [--cwd PATH]\n  sessions transfer SES --runtime R [--host H] [--surface KIND]\n      [--surface-ref K=V ...] [--route R] [--cwd PATH]\n      [--release-binding BINDING_ID ...] [--note TEXT]\n      --expected-revision N\n  sessions close SES [--note TEXT] --expected-revision N\n  sessions list [--status active|dormant|closed] [--external KIND=VALUE ...]\n      [--binding NS=REF ...] [--archived] [--limit N]\n  sessions show SES\n  sessions history SES\n  sessions capability\n\nState dir: --state-dir > SESSION_STATE_DIR > platform default\n(~/.local/state/hoxay/session). HERDR_PLUGIN_STATE_DIR is ignored\ndeliberately — the ledger must be caller-independent. No herdr required.\nMutations on existing sessions require --expected-revision (see `show`).\nSee docs/contracts/continuation/session-v1.md.\n";

fn run_args(args: &[String]) -> Result<Value, CliFailure> {
    let options = parse_args(args);
    let state_dir = resolve_state_dir(options.state_dir.as_deref());
    let cli = Cli { options, state_dir };

    let command = cli.options.command.clone();
    match command.as_str() {
        "capability" => Ok(cmd_capability(&cli.state_dir)),
        "create" => cmd_create(&cli),
        "adopt" => cmd_adopt(&cli),
        "bind" => cmd_bind(&cli),
        "observe" => cmd_observe(&cli),
        "continue-plan" => cmd_continue_plan(&cli),
        "fork" => cmd_fork(&cli),
        "transfer" => cmd_transfer(&cli),
        "close" => cmd_close(&cli),
        "list" => cmd_list(&cli),
        "show" => cmd_show(&cli),
        "history" => cmd_history(&cli),
        "help" | "--help" | "-h" => Err(CliFailure {
            message: "__help__".to_string(),
            exit_code: 0,
            kind: None,
            extra: None,
        }),
        other => Err(usage(format!("unknown command {other:?}"))),
    }
}

/// Binary entry: prints the JSON payload / error envelope and maps to
/// the documented exit codes.
pub fn run_cli(args: &[String]) -> i32 {
    match run_args(args) {
        Ok(payload) => {
            let mut stdout = std::io::stdout();
            use std::io::Write;
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&payload).unwrap_or_default()
            );
            0
        }
        Err(f) if f.exit_code == 0 && f.message == "__help__" => {
            print!("{USAGE}");
            0
        }
        Err(f) => {
            let mut stderr = std::io::stderr();
            use std::io::Write;
            let _ = writeln!(
                stderr,
                "{}",
                serde_json::to_string(&f.error_doc()).unwrap_or_default()
            );
            f.exit_code
        }
    }
}
