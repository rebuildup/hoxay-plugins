//! rebuildup.projects CLI — project registry contract
//! (`herdr-plugins.projects/v1`) for agents and external clients —
//! Rust port of `plugins/projects/src/cli.ts`.
//!
//! Single JSON document on stdout; diagnostics on stderr.
//! Exit 0 success, 1 handled error, 2 usage.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use hoxay_herdr_client::commands::{session_snapshot, CallOptions};
use hoxay_herdr_client::dirs::plugin_dirs;
use hoxay_herdr_client::target::{session_key_for, ResolveTargetOptions};
use serde_json::{json, Map, Value};

use crate::git::{resolve_repo, repo_remote_identity, GitError, GitOptions, RepoInfo};
use crate::model::{
    canonical_repo_root, discover_repos, inspect_repo, project_id_from_root, repo_index,
    resolve_path, DiscoveredRepo, SkippedCwd,
};
use crate::plugincli::{resolve_git_plugin_root, GitPluginRootResolution};
use crate::runner::{
    list_runs, run_log, start_run, stop_runs, RunnerDeps, StartRunInput, TransportError,
    SHELL_OVERRIDE_VALUES,
};
use crate::runs::{load_runs, script_run_json, ScriptRun};
use crate::scripts::{resolve_scripts, ResolvedScript, ScriptLayers, BUILTIN_SCRIPTS};
use crate::state::{
    load_settings, load_state, now_iso, update_settings, update_state, Project, ProjectsState,
    StateError, PLUGIN_ID, SETTINGS_ALLOW_LIST,
};
use crate::t3json::{load_t3_project_file, T3ProjectFileScript};
use crate::triggers::{drain_settle_triggers, drain_worktree_triggers, DrainConfig};
use crate::worktrees::{associate_repo_worktrees, AssociateOptions, WorktreeAssociation};

pub const CONTRACT: &str = "herdr-plugins.projects/v1";
const PLUGIN_VERSION: &str = "0.4.0";
const DEFAULT_TIMEOUT_MS: u64 = 10_000;

// --- CLI failure surface ---------------------------------------------------

/// Structured CLI failure — the in-process equivalent of the TS
/// `fail()`/domain-error stderr envelope. `exit_code` 2 renders
/// `code:"usage"`; `kind`/`extra` map onto the error object verbatim.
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

    /// TS `fail` document:
    /// `{contract, ok:false, error:{code,message,kind?,...extra}}`.
    pub fn error_doc(&self) -> Value {
        let mut error = Map::new();
        error.insert(
            "code".to_string(),
            json!(if self.exit_code == 2 { "usage" } else { "error" }),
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

fn fail(
    message: impl Into<String>,
    code: i32,
    kind: Option<String>,
    extra: Option<Map<String, Value>>,
) -> CliFailure {
    let mut f = CliFailure::new(message, code);
    f.kind = kind;
    f.extra = extra;
    f
}

fn fail2(message: impl Into<String>) -> CliFailure {
    CliFailure::usage(message)
}

fn extra_map(pairs: &[(&str, Value)]) -> Option<Map<String, Value>> {
    let mut m = Map::new();
    for (k, v) in pairs {
        m.insert(k.to_string(), v.clone());
    }
    Some(m)
}

// --- options / args ---------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct CliOptions {
    pub command: String,
    pub args: Vec<String>,
    pub session: Option<String>,
    pub socket_path: Option<String>,
    pub timeout_ms: Option<u64>,
    /// Mutating operation flag (#83) — set by run/stop before deps build.
    pub mutation: bool,
}

impl CliOptions {
    fn call_options(&self) -> CallOptions {
        CallOptions {
            session: self.session.clone(),
            socket_path: self.socket_path.clone(),
            timeout_ms: self.timeout_ms,
            mutation: self.mutation,
        }
    }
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
        mutation: false,
    };
    let mut rest = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--session" {
            i += 1;
            if i < args.len() {
                options.session = Some(args[i].clone());
            }
        } else if arg == "--socket" {
            i += 1;
            if i < args.len() {
                options.socket_path = Some(args[i].clone());
            }
        } else if arg == "--timeout" {
            i += 1;
            if i < args.len() {
                if let Ok(value) = args[i].parse::<f64>() {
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

///
/// Split command args into positionals, `--name value`/`--name=value`
/// options, and bare boolean flags — port of TS `parseCommandArgs`.
#[derive(Debug, Default)]
struct ParsedArgs {
    positionals: Vec<String>,
    /// Last value per option name.
    values: HashMap<String, String>,
    /// All values per option name, for repeatable options.
    multi: HashMap<String, Vec<String>>,
    flags: HashSet<String>,
}

fn parse_command_args(args: &[String], value_flags: &HashSet<&str>) -> Result<ParsedArgs, CliFailure> {
    let mut out = ParsedArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if let Some(stripped) = arg.strip_prefix("--") {
            let _ = stripped;
            if let Some(eq) = arg.find('=') {
                if eq > 0 {
                    let name = arg[..eq].to_string();
                    let value = arg[eq + 1..].to_string();
                    out.values.insert(name.clone(), value.clone());
                    out.multi.entry(name).or_default().push(value);
                    i += 1;
                    continue;
                }
            }
            if value_flags.contains(arg.as_str()) {
                i += 1;
                if i >= args.len() {
                    return Err(fail2(format!("{arg} requires a value")));
                }
                let value = args[i].clone();
                out.values.insert(arg.clone(), value.clone());
                out.multi.entry(arg.clone()).or_default().push(value);
            } else {
                out.flags.insert(arg.clone());
            }
            i += 1;
            continue;
        }
        out.positionals.push(arg.clone());
        i += 1;
    }
    Ok(out)
}

fn value_flags(names: &[&'static str]) -> HashSet<&'static str> {
    names.iter().copied().collect()
}

/// TS `positionals`: naive filter — flag VALUES still count as
/// positionals (verbatim port, quirks included).
fn positionals(args: &[String]) -> Vec<String> {
    args.iter()
        .filter(|a| !a.starts_with("--"))
        .cloned()
        .collect()
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

// --- config ------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct PluginConfig {
    pub timeout_ms: Option<u64>,
    /// Env-default script list (`scripts list` layer 2); shape validated lazily.
    pub default_scripts: Option<Value>,
    /// `scripts run` marker-wait ceiling; default 600_000 (10 min).
    pub run_timeout_ms: Option<u64>,
    /// Byte cap for persisted run logs (tail kept); default 65_536.
    pub run_log_max_bytes: Option<usize>,
    /// ctrl+c→close grace on `scripts stop`; default 2_000.
    pub stop_grace_ms: Option<u64>,
    /// Bounded stop-exit confirmation window; default 5_000.
    pub stop_confirm_ms: Option<u64>,
    /// Override for the rebuildup.inbox plugin root used by the settle
    /// drain (#182).
    pub inbox_root: Option<String>,
}

fn load_config() -> PluginConfig {
    let file = plugin_dirs(PLUGIN_ID, None, None)
        .config_dir
        .join("config.json");
    let raw = match std::fs::read_to_string(&file) {
        Ok(r) => r,
        Err(_) => return PluginConfig::default(),
    };
    let parsed: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return PluginConfig::default(),
    };
    let num = |key: &str| -> Option<f64> {
        parsed.get(key).and_then(Value::as_f64)
    };
    PluginConfig {
        timeout_ms: num("timeoutMs")
            .filter(|v| *v > 0.0)
            .map(|v| v as u64),
        default_scripts: parsed.get("defaultScripts").cloned(),
        run_timeout_ms: num("runTimeoutMs")
            .filter(|v| *v > 0.0)
            .map(|v| v as u64),
        run_log_max_bytes: num("runLogMaxBytes")
            .filter(|v| *v > 0.0)
            .map(|v| v as usize),
        stop_grace_ms: num("stopGraceMs")
            .filter(|v| *v >= 0.0)
            .map(|v| v as u64),
        stop_confirm_ms: num("stopConfirmMs")
            .filter(|v| *v > 0.0)
            .map(|v| v as u64),
        inbox_root: parsed
            .get("inboxRoot")
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

fn effective_timeout_ms(options: &CliOptions, config: &PluginConfig) -> u64 {
    options.timeout_ms.or(config.timeout_ms).unwrap_or(DEFAULT_TIMEOUT_MS)
}

fn now() -> String {
    now_iso()
}

fn sorted_projects(state: &ProjectsState, include_archived: bool) -> Vec<Project> {
    let mut projects: Vec<Project> = state
        .projects
        .values()
        .filter(|p| include_archived || !p.archived)
        .cloned()
        .collect();
    // pinned desc, then title asc (localeCompare ≈ codepoint order for
    // the ASCII titles this registry produces).
    projects.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| a.title.cmp(&b.title))
    });
    projects
}

// --- per-invocation state -----------------------------------------------------

struct Cli {
    options: CliOptions,
    /// Merged drain report for the current invocation, emitted as
    /// `triggers` when non-empty (#180/#182).
    trigger_report: Option<Value>,
}

impl Cli {
    /// TS `emit`: merge the drain report into the payload as `triggers`
    /// when non-empty.
    fn emit_payload(&self, payload: Value) -> Value {
        let Some(report) = &self.trigger_report else {
            return payload;
        };
        let mut map = payload.as_object().cloned().unwrap_or_default();
        map.insert("triggers".to_string(), report.clone());
        Value::Object(map)
    }

    /// Drain pending `worktree.created` marks AND new inbox organize
    /// transitions. Best-effort by contract: unreachable sessions keep
    /// their marks/cursors and per-item failures land in
    /// `triggers.skipped` — the drain never fails the calling command.
    fn drain_triggers(&mut self, config: &PluginConfig) -> Result<(), CliFailure> {
        let call_options = self.options.call_options();
        let drain_config = DrainConfig {
            wait_timeout_ms: config.run_timeout_ms,
            log_max_bytes: config.run_log_max_bytes,
            stop_grace_ms: config.stop_grace_ms,
            stop_confirm_ms: None,
        };
        let worktree = drain_worktree_triggers(
            &call_options,
            &drain_config,
            config.default_scripts.as_ref(),
        )
        .map_err(|e| fail(e.message, 1, e.kind.clone(), None))?;
        // Settle drain (#182): `--inbox-root` flag wins over config.json
        // `inboxRoot`; consume the flag pair so subcommand parsers never
        // see it as a positional/unknown flag.
        let flag_index = self.options.args.iter().position(|a| a == "--inbox-root");
        let flag_root = flag_index.and_then(|i| self.options.args.get(i + 1).cloned());
        if let Some(i) = flag_index {
            // TS `args.filter((_, idx) => idx !== i && idx !== i + 1)`.
            let mut kept = Vec::with_capacity(self.options.args.len());
            for (idx, a) in self.options.args.iter().enumerate() {
                if idx != i && idx != i + 1 {
                    kept.push(a.clone());
                }
            }
            self.options.args = kept;
        }
        let settle = drain_settle_triggers(
            &call_options,
            &drain_config,
            config.default_scripts.as_ref(),
            flag_root.as_deref().or(config.inbox_root.as_deref()),
        )
        .map_err(|e| fail(e.message, 1, e.kind.clone(), None))?;

        // Merge per TS: `{...worktree, fired, skipped, ...conditional}`.
        let mut merged = serde_json::to_value(&worktree).unwrap_or_else(|_| json!({}));
        let obj = merged.as_object_mut();
        if let Some(o) = obj {
            let mut fired: Vec<Value> = o
                .get("fired")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            fired.extend(
                serde_json::to_value(&settle.fired)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default(),
            );
            o.insert("fired".into(), Value::Array(fired));
            let mut skipped: Vec<Value> = o
                .get("skipped")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            skipped.extend(
                serde_json::to_value(&settle.skipped)
                    .ok()
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default(),
            );
            o.insert("skipped".into(), Value::Array(skipped));
            if !settle.available {
                o.insert("inbox_unavailable".into(), json!(true));
            }
            if let Some(session_key) = &settle.session_key {
                let settle_active = !settle.fired.is_empty()
                    || !settle.skipped.is_empty()
                    || !settle.stopped.is_empty()
                    || settle.cursor_expired == Some(true);
                if settle_active {
                    o.insert(
                        "settle".into(),
                        json!({
                            "session_key": session_key,
                            "cursor_before": settle.cursor_before.unwrap_or(0.0),
                            "cursor_after": settle
                                .cursor_after
                                .or(settle.cursor_before)
                                .unwrap_or(0.0),
                            "cursor_expired": settle.cursor_expired == Some(true),
                        }),
                    );
                }
            }
            if !settle.stopped.is_empty() {
                o.insert(
                    "stopped".into(),
                    serde_json::to_value(&settle.stopped).unwrap_or(Value::Null),
                );
            }
        }
        // Non-empty check mirrors TS emit(): fired/skipped/duplicates
        // non-zero, stopped present, or either unavailability flag.
        let non_empty = merged
            .get("fired")
            .and_then(Value::as_array)
            .map(|a| !a.is_empty())
            .unwrap_or(false)
            || merged
                .get("skipped")
                .and_then(Value::as_array)
                .map(|a| !a.is_empty())
                .unwrap_or(false)
            || merged
                .get("duplicates")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                > 0
            || merged.get("stopped").is_some()
            || merged.get("inbox_unavailable") == Some(&json!(true))
            || merged.get("session_unreachable") == Some(&json!(true));
        if non_empty {
            self.trigger_report = Some(merged);
        }
        Ok(())
    }
}

// --- shared helpers ------------------------------------------------------------

fn git_fail(err: GitError) -> CliFailure {
    fail(err.message.clone(), 1, Some(err.kind.as_str().to_string()), None)
}

fn state_fail(err: StateError) -> CliFailure {
    fail(err.to_string(), 1, None, None)
}

fn runs_state_fail(err: crate::runs::StateError) -> CliFailure {
    fail(err.to_string(), 1, None, None)
}

fn runner_fail(err: TransportError) -> CliFailure {
    fail(err.message.clone(), 1, err.kind.clone(), None)
}

/// Structured failure thrown inside updateState mutates; mapped like
/// the TS `CommandError` → `fail(message, 1, kind, extra)`.
struct CommandError {
    message: String,
    kind: String,
    extra: Option<Map<String, Value>>,
}

impl CommandError {
    fn new(message: impl Into<String>, kind: &str, extra: Option<Map<String, Value>>) -> Self {
        CommandError {
            message: message.into(),
            kind: kind.to_string(),
            extra,
        }
    }
}

const PROJECT_ID_RE: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789._-";

fn valid_project_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter().all(|c| PROJECT_ID_RE.contains(c))
}

// --- commands ------------------------------------------------------------------

fn cmd_list(cli: &Cli) -> Result<Value, CliFailure> {
    let state = load_state().map_err(state_fail)?;
    let include_archived = has_flag(&cli.options.args, "--all");
    Ok(json!({
        "contract": CONTRACT,
        "command": "list",
        "projects": sorted_projects(&state, include_archived)
            .iter()
            .map(crate::state::project_json)
            .collect::<Vec<_>>(),
        "generated_at": now(),
    }))
}

fn cmd_show(cli: &Cli) -> Result<Value, CliFailure> {
    let id = positionals(&cli.options.args).into_iter().next();
    let Some(id) = id else {
        return Err(fail2("show requires a project id"));
    };
    let state = load_state().map_err(state_fail)?;
    let Some(project) = state.projects.get(&id) else {
        return Err(fail(
            format!("project not found: {id}"),
            1,
            Some("project_not_found".to_string()),
            None,
        ));
    };
    Ok(json!({
        "contract": CONTRACT,
        "command": "show",
        "project": crate::state::project_json(project),
        "generated_at": now(),
    }))
}

fn cmd_discover(cli: &Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let timeout_ms = effective_timeout_ms(&cli.options, config);
    let call = cli.options.call_options();
    let snapshot = session_snapshot(&call).map_err(|e| fail(e.to_string(), 1, None, None))?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut cwds: Vec<String> = Vec::new();
    for pane in &snapshot.panes {
        if let Some(cwd) = pane.cwd.clone().filter(|c| !c.is_empty()) {
            if seen.insert(cwd.clone()) {
                cwds.push(cwd);
            }
        }
    }
    let state = load_state().map_err(state_fail)?;
    let git_options = GitOptions {
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    };
    let (repos, skipped) = discover_repos(&cwds, &state, &git_options).map_err(git_fail)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "discover",
        "repos": repos.iter().map(discovered_repo_json).collect::<Vec<_>>(),
        "skipped": skipped.iter().map(skipped_cwd_json).collect::<Vec<_>>(),
        "generated_at": now(),
    }))
}

fn discovered_repo_json(r: &DiscoveredRepo) -> Value {
    json!({
        "cwd": r.cwd,
        "root": r.root,
        "remote": r.remote,
        "registered_project_id": r.registered_project_id,
    })
}

fn skipped_cwd_json(s: &SkippedCwd) -> Value {
    json!({
        "cwd": s.cwd,
        "reason": s.reason,
    })
}

struct ResolvedRepo {
    root: String,
    remote: Option<String>,
}

/// Resolve a user-supplied path to a canonical repo root + remote identity.
fn resolve_repo_path(input: &str, timeout_ms: u64) -> Result<ResolvedRepo, CliFailure> {
    let options = GitOptions {
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    };
    let info: RepoInfo = resolve_repo(input, &options).map_err(git_fail)?;
    let root = canonical_repo_root(&info.root);
    let remote = match repo_remote_identity(&info.root, &options) {
        Ok(r) => r,
        Err(e) => return Err(git_fail(e)),
    };
    Ok(ResolvedRepo { root, remote })
}

///
/// Repo-remove accepts either a live repo path (resolved to its
/// worktree root) or a stale/removed path canonicalized lexically, so
/// membership can be dropped after the checkout is gone.
fn resolve_removal_root(input: &str, timeout_ms: u64) -> Result<String, CliFailure> {
    let options = GitOptions {
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    };
    // resolve_repo only fails with GitError — every failure falls back
    // to lexical canonicalization (TS `err instanceof GitError` branch).
    match resolve_repo(input, &options) {
        Ok(info) => Ok(canonical_repo_root(&info.root)),
        Err(_) => Ok(canonical_repo_root(&resolve_path(input))),
    }
}

fn emit_project(command: &str, project: &Project) -> Value {
    json!({
        "contract": CONTRACT,
        "command": command,
        "project": crate::state::project_json(project),
        "generated_at": now(),
    })
}

/// Append resolved repos to `project.repos`, enforcing cross-project
/// ownership. Shared by `update --repo-add` and `repos add`.
fn add_repos_to_project(
    index: &mut HashMap<String, String>,
    project: &mut Project,
    additions: &[ResolvedRepo],
) -> Result<(), CommandError> {
    for add in additions {
        let existing = project
            .repos
            .iter()
            .find(|r| canonical_repo_root(&r.root) == add.root);
        if existing.is_some() {
            continue;
        }
        if let Some(owner) = index.get(&add.root) {
            if owner != &project.id {
                return Err(CommandError::new(
                    format!("repo already registered to project: {owner}"),
                    "repo_already_registered",
                    extra_map(&[("project_id", json!(owner))]),
                ));
            }
        }
        project.repos.push(crate::state::ProjectRepo {
            root: add.root.clone(),
            remote: add.remote.clone(),
            added_at: now(),
            extra: Default::default(),
        });
        index.insert(add.root.clone(), project.id.clone());
    }
    Ok(())
}

/// Drop canonical repo roots from `project.repos`. Shared by
/// `update --repo-remove` and `repos remove`.
fn remove_repos_from_project(
    index: &mut HashMap<String, String>,
    project: &mut Project,
    removals: &[String],
) -> Result<(), CommandError> {
    for root in removals {
        let before = project.repos.len();
        project
            .repos
            .retain(|r| canonical_repo_root(&r.root) != *root);
        if project.repos.len() == before {
            return Err(CommandError::new(
                format!("repo not registered to project: {root}"),
                "repo_not_found",
                extra_map(&[
                    ("project_id", json!(project.id)),
                    ("root", json!(root)),
                ]),
            ));
        }
        index.remove(root);
    }
    Ok(())
}

fn lookup_project<'a>(state: &'a mut ProjectsState, id: &str) -> Result<&'a mut Project, CommandError> {
    match state.projects.get_mut(id) {
        Some(p) => Ok(p),
        None => Err(CommandError::new(
            format!("project not found: {id}"),
            "project_not_found",
            extra_map(&[("project_id", json!(id))]),
        )),
    }
}

fn cmd_register(cli: &Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let timeout_ms = effective_timeout_ms(&cli.options, config);
    let parsed = parse_command_args(
        &cli.options.args,
        &value_flags(&["--path", "--title", "--id"]),
    )?;
    let repo_path = parsed
        .values
        .get("--path")
        .cloned()
        .or_else(|| parsed.positionals.first().cloned());
    let Some(repo_path) = repo_path else {
        return Err(fail2("register requires a repo path (positional or --path)"));
    };
    let explicit_id = parsed.values.get("--id").cloned();
    if let Some(id) = &explicit_id {
        if !valid_project_id(id) {
            return Err(fail(
                format!("invalid project id: {id}"),
                2,
                Some("invalid_project_id".to_string()),
                None,
            ));
        }
    }
    let resolved = resolve_repo_path(&repo_path, timeout_ms)?;
    let root = resolved.root;
    let remote = resolved.remote;

    let title_flag = parsed.values.get("--title").cloned();
    let explicit_id2 = explicit_id.clone();
    let project = update_state(|state| -> Result<Project, CommandError> {
        let owner = repo_index(state).get(&root).cloned();
        if let Some(owner) = owner {
            return Err(CommandError::new(
                format!("repo already registered to project: {owner}"),
                "repo_already_registered",
                extra_map(&[("project_id", json!(owner))]),
            ));
        }
        let mut id = explicit_id2.clone().unwrap_or_else(|| project_id_from_root(&root));
        if state.projects.contains_key(&id) {
            if explicit_id2.is_some() {
                return Err(CommandError::new(
                    format!("project id already exists: {id}"),
                    "project_exists",
                    extra_map(&[("project_id", json!(id))]),
                ));
            }
            let mut n = 2;
            while state.projects.contains_key(&format!("{id}-{n}")) && n < 100 {
                n += 1;
            }
            if n >= 100 {
                return Err(CommandError::new(
                    format!("could not derive a free project id for: {root}"),
                    "project_exists",
                    None,
                ));
            }
            id = format!("{id}-{n}");
        }
        let timestamp = now();
        let title = title_flag.clone().unwrap_or_else(|| {
            root.rsplit(['/', '\\'])
                .find(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| id.clone())
        });
        let created = Project {
            id: id.clone(),
            title,
            repos: vec![crate::state::ProjectRepo {
                root: root.clone(),
                remote: remote.clone(),
                added_at: timestamp.clone(),
                extra: Default::default(),
            }],
            pinned: false,
            archived: false,
            created_at: timestamp.clone(),
            updated_at: timestamp,
            extra: Default::default(),
        };
        state.projects.insert(id, created.clone());
        Ok(created)
    });
    let project = match project {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            return Err(fail(e.message, 1, Some(e.kind), e.extra));
        }
        Err(s) => return Err(state_fail(s)),
    };
    Ok(emit_project("register", &project))
}

fn cmd_update(cli: &Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let timeout_ms = effective_timeout_ms(&cli.options, config);
    let parsed = parse_command_args(
        &cli.options.args,
        &value_flags(&["--title", "--repo-add", "--repo-remove"]),
    )?;
    let id = parsed.positionals.first().cloned();
    let Some(id) = id else {
        return Err(fail2("update requires a project id"));
    };
    if parsed.flags.contains("--pinned") && parsed.flags.contains("--unpinned") {
        return Err(fail2("--pinned and --unpinned are mutually exclusive"));
    }
    if parsed.flags.contains("--archived") && parsed.flags.contains("--unarchived") {
        return Err(fail2("--archived and --unarchived are mutually exclusive"));
    }

    // Resolve repo paths outside the state lock; membership checks run inside.
    let mut additions: Vec<ResolvedRepo> = Vec::new();
    if let Some(paths) = parsed.multi.get("--repo-add") {
        for p in paths {
            additions.push(resolve_repo_path(p, timeout_ms)?);
        }
    }
    let mut removals: Vec<String> = Vec::new();
    if let Some(paths) = parsed.multi.get("--repo-remove") {
        for p in paths {
            removals.push(resolve_removal_root(p, timeout_ms)?);
        }
    }

    let title = parsed.values.get("--title").cloned();
    let pinned = if parsed.flags.contains("--pinned") {
        Some(true)
    } else if parsed.flags.contains("--unpinned") {
        Some(false)
    } else {
        None
    };
    let archived = if parsed.flags.contains("--archived") {
        Some(true)
    } else if parsed.flags.contains("--unarchived") {
        Some(false)
    } else {
        None
    };

    let project = update_state(|state| -> Result<Project, CommandError> {
        let mut index = repo_index(state);
        let project = lookup_project(state, &id)?;
        if let Some(t) = &title {
            project.title = t.clone();
        }
        if let Some(p) = pinned {
            project.pinned = p;
        }
        if let Some(a) = archived {
            project.archived = a;
        }
        add_repos_to_project(&mut index, project, &additions)?;
        remove_repos_from_project(&mut index, project, &removals)?;
        project.updated_at = now();
        Ok(project.clone())
    });
    let project = match project {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return Err(fail(e.message, 1, Some(e.kind), e.extra)),
        Err(s) => return Err(state_fail(s)),
    };
    Ok(emit_project("update", &project))
}

///
/// `repos list <project>` — registered members plus cheap live git
/// inspection (branch, dirty, submodules) plus worktree/diff
/// association (#184). Unreachable repos keep their stored identity
/// with null live fields and are reported in `skipped`.
fn cmd_repos_list(cli: &Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let timeout_ms = effective_timeout_ms(&cli.options, config);
    let parsed = parse_command_args(&cli.options.args, &value_flags(&[]))?;
    let id = parsed.positionals.first().cloned();
    if id.is_none() || parsed.positionals.len() > 1 {
        return Err(fail2("repos list requires exactly one <project> argument"));
    }
    let id = id.unwrap();
    let state = load_state().map_err(state_fail)?;
    let Some(project) = state.projects.get(&id) else {
        return Err(fail(
            format!("project not found: {id}"),
            1,
            Some("project_not_found".to_string()),
            extra_map(&[("project_id", json!(id))]),
        ));
    };
    let project = project.clone();

    // Worktree/diff association (#184): one session snapshot serves
    // every member; an unreachable socket degrades to honest per-member
    // `worktrees: null` + `worktrees_error`, never a failure.
    let call = cli.options.call_options();
    let snapshot = session_snapshot(&call).ok();
    // The git plugin root resolves lazily — only when a pane actually
    // needs a `status` fetch — and at most once per invocation.
    let git_root_cell: Mutex<Option<GitPluginRootResolution>> = Mutex::new(None);
    let resolve_git_root = || -> GitPluginRootResolution {
        let mut guard = git_root_cell.lock().unwrap();
        if guard.is_none() {
            *guard = Some(resolve_git_plugin_root());
        }
        guard.as_ref().unwrap().clone()
    };
    // Once the session socket proves unreachable, later members reuse
    // the same honest error instead of repeating a doomed socket call.
    let mut dead_socket_error: Option<Value> = None;
    let mut worktree_skips: Vec<Value> = Vec::new();

    let mut repos: Vec<Value> = Vec::new();
    let mut skipped: Vec<Value> = Vec::new();
    for member in &project.repos {
        let mut entry = Map::new();
        entry.insert("root".into(), json!(member.root));
        entry.insert("remote".into(), member.remote.clone().map(Value::from).unwrap_or(Value::Null));
        entry.insert("added_at".into(), json!(member.added_at));
        entry.insert("branch".into(), Value::Null);
        entry.insert("dirty".into(), Value::Null);
        entry.insert("has_submodules".into(), Value::Null);
        entry.insert("worktree_submodules".into(), Value::Null);
        entry.insert("worktrees".into(), Value::Null);
        entry.insert("worktrees_error".into(), Value::Null);
        let git_options = GitOptions {
            timeout_ms: Some(timeout_ms),
            ..Default::default()
        };
        match inspect_repo(&member.root, &git_options) {
            Ok(live) => {
                entry.insert("branch".into(), json!(live.branch));
                entry.insert("dirty".into(), json!(live.dirty));
                entry.insert("has_submodules".into(), live.has_submodules.map(Value::from).unwrap_or(Value::Null));
            }
            Err(err) => {
                skipped.push(json!({"root": member.root, "reason": err.kind.as_str()}));
            }
        }
        if let Ok(t3) = load_t3_project_file(&member.root) {
            entry.insert(
                "worktree_submodules".into(),
                t3.and_then(|t| t.worktree_submodules).map(Value::from).unwrap_or(Value::Null),
            );
        }
        if let Some(err) = &dead_socket_error {
            entry.insert("worktrees_error".into(), err.clone());
        } else {
            let association = associate_repo_worktrees(
                &member.root,
                &AssociateOptions {
                    call: &call,
                    timeout_ms,
                    snapshot: snapshot.as_ref(),
                    resolve_git_root: &resolve_git_root,
                },
            );
            match association {
                WorktreeAssociation::Ok { worktrees, skipped: skips, .. } => {
                    entry.insert(
                        "worktrees".into(),
                        serde_json::to_value(&worktrees).unwrap_or(Value::Null),
                    );
                    for s in skips {
                        worktree_skips.push(serde_json::to_value(&s).unwrap_or(Value::Null));
                    }
                }
                WorktreeAssociation::Err { error, .. } => {
                    let err_json = serde_json::to_value(&error).unwrap_or(Value::Null);
                    if error.reason == "session_unreachable" {
                        dead_socket_error = Some(err_json.clone());
                    }
                    entry.insert("worktrees_error".into(), err_json);
                }
            }
        }
        repos.push(Value::Object(entry));
    }
    Ok(json!({
        "contract": CONTRACT,
        "command": "repos list",
        "project_id": project.id,
        "repos": repos,
        "skipped": skipped,
        "worktrees_skipped": worktree_skips,
        "generated_at": now(),
    }))
}

/// `repos add|remove <project> --path DIR` (repeatable) — explicit repo
/// membership management. Thin aliases over the same locked helpers as
/// `update --repo-add/--repo-remove`; errors are identical.
fn cmd_repos_mutate(cli: &Cli, config: &PluginConfig, op: &str) -> Result<Value, CliFailure> {
    let timeout_ms = effective_timeout_ms(&cli.options, config);
    let parsed = parse_command_args(&cli.options.args, &value_flags(&["--path"]))?;
    let id = parsed.positionals.first().cloned();
    let paths = parsed.multi.get("--path").cloned().unwrap_or_default();
    if id.is_none() || parsed.positionals.len() > 1 || paths.is_empty() {
        return Err(fail2(format!(
            "repos {op} requires <project> and at least one --path DIR"
        )));
    }
    let id = id.unwrap();

    let project = if op == "add" {
        let mut additions = Vec::new();
        for p in &paths {
            additions.push(resolve_repo_path(p, timeout_ms)?);
        }
        update_state(|state| -> Result<Project, CommandError> {
            let mut index = repo_index(state);
            let project = lookup_project(state, &id)?;
            add_repos_to_project(&mut index, project, &additions)?;
            project.updated_at = now();
            Ok(project.clone())
        })
    } else {
        let mut removals = Vec::new();
        for p in &paths {
            removals.push(resolve_removal_root(p, timeout_ms)?);
        }
        update_state(|state| -> Result<Project, CommandError> {
            let mut index = repo_index(state);
            let project = lookup_project(state, &id)?;
            remove_repos_from_project(&mut index, project, &removals)?;
            project.updated_at = now();
            Ok(project.clone())
        })
    };
    let project = match project {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return Err(fail(e.message, 1, Some(e.kind), e.extra)),
        Err(s) => return Err(state_fail(s)),
    };
    Ok(emit_project(&format!("repos {op}"), &project))
}

fn cmd_repos(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let mut args = std::mem::take(&mut cli.options.args);
    let sub = if args.is_empty() { None } else { Some(args.remove(0)) };
    cli.options.args = args;
    match sub.as_deref() {
        Some("list") => cmd_repos_list(cli, config),
        Some("add") => cmd_repos_mutate(cli, config, "add"),
        Some("remove") => cmd_repos_mutate(cli, config, "remove"),
        _ => Err(fail2(format!(
            "unknown repos subcommand: {}",
            sub.unwrap_or_default()
        ))),
    }
}

fn flag_command(
    cli: &Cli,
    command: &str,
    field: &str,
    value: bool,
) -> Result<Value, CliFailure> {
    let id = positionals(&cli.options.args).into_iter().next();
    let Some(id) = id else {
        return Err(fail2(format!("{command} requires a project id")));
    };
    let project = update_state(|state| -> Result<Project, CommandError> {
        let project = lookup_project(state, &id)?;
        if field == "pinned" {
            project.pinned = value;
        } else {
            project.archived = value;
        }
        project.updated_at = now();
        Ok(project.clone())
    });
    let project = match project {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return Err(fail(e.message, 1, Some(e.kind), e.extra)),
        Err(s) => return Err(state_fail(s)),
    };
    Ok(emit_project(command, &project))
}

fn cmd_settings(cli: &Cli) -> Result<Value, CliFailure> {
    let mut rest = cli.options.args.clone();
    let op = if rest.is_empty() { None } else { Some(rest.remove(0)) };
    let op = match op.as_deref() {
        Some("get") | Some("set") | Some("unset") => op.unwrap(),
        _ => {
            return Err(fail2("settings requires a subcommand: get | set | unset"));
        }
    };
    let state = load_state().map_err(state_fail)?;

    if op == "get" {
        let id = rest.first().cloned();
        let Some(id) = id else {
            return Err(fail2("settings get requires a project id"));
        };
        if !state.projects.contains_key(&id) {
            return Err(fail(
                format!("project not found: {id}"),
                1,
                Some("project_not_found".to_string()),
                extra_map(&[("project_id", json!(id))]),
            ));
        }
        let key = rest.get(1).cloned();
        let settings = load_settings(&id).map_err(state_fail)?;
        let mut payload = Map::new();
        payload.insert("contract".into(), json!(CONTRACT));
        payload.insert("command".into(), json!("settings"));
        payload.insert("op".into(), json!("get"));
        payload.insert("project".into(), json!(id));
        if let Some(k) = &key {
            payload.insert("key".into(), json!(k));
            payload.insert(
                "value".into(),
                settings.get(k).cloned().unwrap_or(Value::Null),
            );
        } else {
            payload.insert(
                "settings".into(),
                Value::Object(settings.into_iter().collect()),
            );
        }
        payload.insert("generated_at".into(), json!(now()));
        return Ok(Value::Object(payload));
    }

    let id = rest.first().cloned();
    let key = rest.get(1).cloned();
    let value_parts: Vec<String> = rest.iter().skip(2).cloned().collect();
    if id.is_none()
        || key.is_none()
        || (op == "set" && value_parts.is_empty())
    {
        return Err(fail2(format!(
            "settings {op} requires <id> <key>{}",
            if op == "set" { " <value>" } else { "" }
        )));
    }
    let (id, key) = (id.unwrap(), key.unwrap());
    if !state.projects.contains_key(&id) {
        return Err(fail(
            format!("project not found: {id}"),
            1,
            Some("project_not_found".to_string()),
            extra_map(&[("project_id", json!(id))]),
        ));
    }
    if !SETTINGS_ALLOW_LIST.contains(&key.as_str()) {
        return Err(fail(
            format!("settings key not allowed: {key}"),
            1,
            Some("settings_key_not_allowed".to_string()),
            extra_map(&[("key", json!(key))]),
        ));
    }
    if op == "set" {
        let value = value_parts.join(" ");
        update_settings(&id, |settings| {
            settings.insert(key.clone(), Value::String(value));
        })
        .map_err(state_fail)?;
    } else {
        update_settings(&id, |settings| {
            settings.shift_remove(&key);
        })
        .map_err(state_fail)?;
    }
    let settings = load_settings(&id).map_err(state_fail)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "settings",
        "op": op,
        "project": id,
        "key": key,
        "settings": Value::Object(settings.into_iter().collect()),
        "generated_at": now(),
    }))
}

///
/// Resolve the effective script list for one repo root: project
/// settings override (when `project_id` is known) → plugin env default
/// → the repo's `t3.json` → builtin. Shared by `scripts list` and
/// `scripts run`.
fn resolve_scripts_for_repo(
    root: &str,
    project_id: Option<&str>,
    config: &PluginConfig,
) -> Result<Vec<ResolvedScript>, CliFailure> {
    let mut override_value: Option<Value> = None;
    if let Some(pid) = project_id {
        let settings = load_settings(pid).map_err(state_fail)?;
        if let Some(v) = settings.get("defaultProjectScripts") {
            if let Some(s) = v.as_str() {
                override_value = Some(Value::String(s.to_string()));
            }
        }
    }

    let t3 = match load_t3_project_file(root) {
        Ok(t) => t,
        Err(err) => {
            let mut extra = Map::new();
            extra.insert("path".into(), json!(err.file));
            extra.insert("reason".into(), json!(err.reason));
            return Err(fail(err.message.clone(), 1, Some("t3json_invalid".to_string()), Some(extra)));
        }
    };
    let t3_scripts: Option<&[T3ProjectFileScript]> = t3.as_ref().map(|t| t.scripts.as_slice());

    match resolve_scripts(&ScriptLayers {
        override_: override_value.as_ref(),
        env_default: config.default_scripts.as_ref(),
        t3_scripts,
        builtin: Some(BUILTIN_SCRIPTS),
    }) {
        Ok(scripts) => Ok(scripts),
        Err(err) => Err(fail(
            err.message.clone(),
            1,
            Some(err.reason.to_string()),
            extra_map(&[("layer", json!(err.layer))]),
        )),
    }
}

fn runner_deps(cli: &Cli, config: &PluginConfig) -> Result<RunnerDeps, CliFailure> {
    let call = cli.options.call_options();
    let session_key = session_key_for(&ResolveTargetOptions {
        session: call.session.clone(),
        socket_path: call.socket_path.clone(),
        mutation: call.mutation,
    })
    .map_err(|e| fail(e.to_string(), 1, None, None))?;
    Ok(RunnerDeps {
        options: call,
        wait_timeout_ms: config.run_timeout_ms,
        log_max_bytes: config.run_log_max_bytes,
        stop_grace_ms: config.stop_grace_ms,
        stop_confirm_ms: config.stop_confirm_ms,
        session_key: Some(session_key),
        host: None,
        platform: None,
    })
}

///
/// Pick the execution member repo for `scripts run`. `--repo` must
/// canonicalize to a registered member; without it a single-repo
/// project uses that repo, and a multi-repo project FAILS
/// `repo_ambiguous` — the runner never silently picks the first repo.
fn select_run_repo(
    project: &Project,
    repo_option: Option<&str>,
) -> Result<ResolvedRepo, CliFailure> {
    if project.repos.is_empty() {
        return Err(fail(
            format!("project has no registered repos: {}", project.id),
            1,
            Some("no_repos".to_string()),
            extra_map(&[("project_id", json!(project.id))]),
        ));
    }
    if let Some(repo_option) = repo_option {
        let wanted = canonical_repo_root(&resolve_path(repo_option));
        if let Some(member) = project
            .repos
            .iter()
            .find(|r| canonical_repo_root(&r.root) == wanted)
        {
            return Ok(ResolvedRepo {
                root: member.root.clone(),
                remote: member.remote.clone(),
            });
        }
        return Err(fail(
            format!("repo not registered to project: {repo_option}"),
            1,
            Some("repo_not_found".to_string()),
            extra_map(&[
                ("project_id", json!(project.id)),
                ("root", json!(repo_option)),
            ]),
        ));
    }
    if project.repos.len() > 1 {
        return Err(fail(
            format!(
                "project has {} repos; pass --repo PATH to choose the execution target",
                project.repos.len()
            ),
            1,
            Some("repo_ambiguous".to_string()),
            extra_map(&[
                ("project_id", json!(project.id)),
                (
                    "repos",
                    json!(project.repos.iter().map(|r| r.root.clone()).collect::<Vec<_>>()),
                ),
            ]),
        ));
    }
    let member = &project.repos[0];
    Ok(ResolvedRepo {
        root: member.root.clone(),
        remote: member.remote.clone(),
    })
}

/// Match a script by `name` or `id`; exact name wins over id collisions.
fn pick_script(scripts: &[ResolvedScript], wanted: &str) -> Result<ResolvedScript, CliFailure> {
    let matches: Vec<&ResolvedScript> = scripts
        .iter()
        .filter(|s| s.name == wanted || s.id == wanted)
        .collect();
    if matches.is_empty() {
        return Err(fail(
            format!("no script named: {wanted}"),
            1,
            Some("unknown_script".to_string()),
            extra_map(&[("name", json!(wanted))]),
        ));
    }
    let by_name: Vec<&&ResolvedScript> = matches.iter().filter(|s| s.name == wanted).collect();
    if by_name.len() == 1 {
        return Ok((*by_name[0]).clone());
    }
    if matches.len() == 1 {
        return Ok(matches[0].clone());
    }
    Err(fail(
        format!("ambiguous script name: {wanted}"),
        1,
        Some("ambiguous_script".to_string()),
        extra_map(&[
            ("name", json!(wanted)),
            (
                "matches",
                json!(matches.iter().map(|s| s.id.clone()).collect::<Vec<_>>()),
            ),
        ]),
    ))
}

fn cmd_scripts_list(cli: &Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let timeout_ms = effective_timeout_ms(&cli.options, config);
    let parsed = parse_command_args(&cli.options.args, &value_flags(&["--repo"]))?;
    let target = parsed.positionals.first().cloned();
    if target.is_none() || parsed.positionals.len() > 1 {
        return Err(fail2("scripts list requires exactly one <project|repo> argument"));
    }
    let target = target.unwrap();
    let repo_option = parsed.values.get("--repo").cloned();

    let state = load_state().map_err(state_fail)?;
    let (project_id, root): (Option<String>, String);

    if let Some(project) = state.projects.get(&target) {
        project_id = Some(project.id.clone());
        let mut member_root = project.repos.first().map(|r| r.root.clone());
        if let Some(repo_opt) = &repo_option {
            let wanted = canonical_repo_root(&resolve_path(repo_opt));
            member_root = project
                .repos
                .iter()
                .find(|r| canonical_repo_root(&r.root) == wanted)
                .map(|r| r.root.clone());
            if member_root.is_none() {
                return Err(fail(
                    format!("repo not registered to project: {repo_opt}"),
                    1,
                    Some("repo_not_found".to_string()),
                    extra_map(&[
                        ("project_id", json!(project.id)),
                        ("root", json!(repo_opt)),
                    ]),
                ));
            }
        }
        let Some(mr) = member_root else {
            return Err(fail(
                format!("project has no registered repos: {}", project_id.clone().unwrap_or_default()),
                1,
                Some("no_repos".to_string()),
                extra_map(&[("project_id", json!(project_id.clone().unwrap_or_default()))]),
            ));
        };
        root = mr;
    } else {
        if repo_option.is_some() {
            return Err(fail2("--repo requires a project id target, not a repo path"));
        }
        // Not a project id: treat as a repo path.
        let resolved = resolve_repo_path(&target, timeout_ms)?;
        root = resolved.root.clone();
        project_id = repo_index(&state)
            .get(&canonical_repo_root(&root))
            .cloned();
    }

    let scripts = resolve_scripts_for_repo(&root, project_id.as_deref(), config)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "scripts list",
        "project_id": project_id,
        "repo_root": root,
        "scripts": scripts.iter().map(crate::scripts::resolved_script_json).collect::<Vec<_>>(),
        "generated_at": now(),
    }))
}

fn cmd_scripts_run(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_triggers(config)?;
    let parsed = parse_command_args(
        &cli.options.args,
        &value_flags(&["--repo", "--shell"]),
    )?;
    let project_id = parsed.positionals.first().cloned();
    let name = parsed.positionals.get(1).cloned();
    if project_id.is_none() || name.is_none() || parsed.positionals.len() > 2 {
        return Err(fail2(
            "scripts run requires <project> <name> [--repo PATH] [--shell auto|sh|cmd|powershell]",
        ));
    }
    let (project_id, name) = (project_id.unwrap(), name.unwrap());
    let shell_opt = parsed.values.get("--shell").cloned();
    if let Some(s) = &shell_opt {
        if !SHELL_OVERRIDE_VALUES.contains(&s.as_str()) {
            return Err(fail(
                format!(
                    "invalid --shell value: {s} (expected {})",
                    SHELL_OVERRIDE_VALUES.join("|")
                ),
                1,
                Some("invalid_shell".to_string()),
                None,
            ));
        }
    }

    let state = load_state().map_err(state_fail)?;
    let Some(project) = state.projects.get(&project_id).cloned() else {
        return Err(fail(
            format!("project not found: {project_id}"),
            1,
            Some("project_not_found".to_string()),
            extra_map(&[("project_id", json!(project_id))]),
        ));
    };

    let member = select_run_repo(&project, parsed.values.get("--repo").map(|s| s.as_str()))?;
    let scripts = resolve_scripts_for_repo(&member.root, Some(&project.id), config)?;
    let script = pick_script(&scripts, &name)?;

    // scripts run creates a workspace/pane and submits input — a
    // herdr-state mutation; fail closed when no explicit/ambient target
    // resolves (#83).
    cli.options.mutation = true;
    let run_script = crate::runs::RunScriptRef {
        id: script.id.clone(),
        name: script.name.clone(),
        command: script.command.clone(),
        source: script.source.to_string(),
        extra: Default::default(),
    };
    let deps = runner_deps(cli, config)?;
    let run = start_run(
        StartRunInput {
            project: &project,
            script: run_script,
            repo_root: member.root,
            remote: member.remote,
            trigger: None,
            shell: shell_opt,
        },
        &deps,
    )
    .map_err(runner_fail)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "scripts run",
        "run": script_run_json(&run),
        "generated_at": now(),
    }))
}

fn cmd_scripts_stop(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_triggers(config)?;
    let parsed = parse_command_args(&cli.options.args, &value_flags(&[]))?;
    let target = parsed.positionals.first().cloned();
    if target.is_none() || parsed.positionals.len() > 1 {
        return Err(fail2("scripts stop requires <run-id|project>"));
    }
    let target = target.unwrap();
    // scripts stop closes/signals panes — a herdr-state mutation (#83).
    cli.options.mutation = true;
    let deps = runner_deps(cli, config)?;
    let outcomes = stop_runs(&target, &deps).map_err(runner_fail)?;
    const HANDLED: &[&str] = &["stopped", "stop_unconfirmed", "stale_pane", "pane_gone"];
    if !outcomes.iter().any(|o| HANDLED.contains(&o.action)) {
        return Err(fail(
            format!("no running runs matched: {target}"),
            1,
            Some("no_running_runs".to_string()),
            extra_map(&[("target", json!(target))]),
        ));
    }
    Ok(json!({
        "contract": CONTRACT,
        "command": "scripts stop",
        "outcomes": outcomes.iter().map(|o| json!({
            "run": script_run_json(&o.run),
            "action": o.action,
        })).collect::<Vec<_>>(),
        "generated_at": now(),
    }))
}

/// `scripts results [project]` — run records, lazily reconciling panes.
fn cmd_scripts_results(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_triggers(config)?;
    let parsed = parse_command_args(&cli.options.args, &value_flags(&[]))?;
    let project_id = parsed.positionals.first().cloned();
    if parsed.positionals.len() > 1 {
        return Err(fail2("scripts results accepts at most one <project> argument"));
    }
    if let Some(pid) = &project_id {
        let state = load_state().map_err(state_fail)?;
        if !state.projects.contains_key(pid) {
            return Err(fail(
                format!("project not found: {pid}"),
                1,
                Some("project_not_found".to_string()),
                extra_map(&[("project_id", json!(pid))]),
            ));
        }
    }
    let deps = runner_deps(cli, config)?;
    let runs = list_runs(&deps, project_id.as_deref()).map_err(runner_fail)?;
    let mut payload = Map::new();
    payload.insert("contract".into(), json!(CONTRACT));
    payload.insert("command".into(), json!("scripts results"));
    if let Some(pid) = &project_id {
        payload.insert("project_id".into(), json!(pid));
    }
    payload.insert(
        "runs".into(),
        Value::Array(runs.iter().map(script_run_json).collect()),
    );
    payload.insert("generated_at".into(), json!(now()));
    Ok(Value::Object(payload))
}

/// `scripts logs <run-id>` — bounded stored/captured log for one run.
fn cmd_scripts_logs(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_triggers(config)?;
    let parsed = parse_command_args(&cli.options.args, &value_flags(&[]))?;
    let wanted = parsed.positionals.first().cloned();
    if wanted.is_none() || parsed.positionals.len() > 1 {
        return Err(fail2("scripts logs requires <run-id>"));
    }
    let wanted = wanted.unwrap();
    // Accept a unique run-id prefix, matching `scripts stop` ergonomics.
    let state = load_runs().map_err(runs_state_fail)?;
    let all: Vec<ScriptRun> = state.runs.values().cloned().collect();
    let exact = all.iter().find(|r| r.run_id == wanted).cloned();
    let by_prefix: Vec<ScriptRun> = match &exact {
        Some(e) => vec![e.clone()],
        None => all
            .iter()
            .filter(|r| r.run_id.starts_with(&wanted))
            .cloned()
            .collect(),
    };
    if by_prefix.is_empty() {
        return Err(fail(
            format!("run not found: {wanted}"),
            1,
            Some("run_not_found".to_string()),
            extra_map(&[("run_id", json!(wanted))]),
        ));
    }
    if by_prefix.len() > 1 {
        return Err(fail(
            format!("ambiguous run id prefix: {wanted}"),
            1,
            Some("ambiguous_run".to_string()),
            extra_map(&[("run_id", json!(wanted))]),
        ));
    }
    let run_id = by_prefix[0].run_id.clone();
    let deps = runner_deps(cli, config)?;
    let result = run_log(&run_id, &deps).map_err(runner_fail)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "scripts logs",
        "run_id": run_id,
        "run": script_run_json(&result.run),
        "log_path": result.log_path,
        "log": result.log,
        "generated_at": now(),
    }))
}

/// `scripts tick` — explicit lazy drain for pending trigger marks.
fn cmd_scripts_tick(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    cli.drain_triggers(config)?;
    Ok(json!({
        "contract": CONTRACT,
        "command": "scripts tick",
        "generated_at": now(),
    }))
}

fn cmd_scripts(cli: &mut Cli, config: &PluginConfig) -> Result<Value, CliFailure> {
    let mut args = std::mem::take(&mut cli.options.args);
    let sub = if args.is_empty() { None } else { Some(args.remove(0)) };
    cli.options.args = args;
    match sub.as_deref() {
        Some("list") => cmd_scripts_list(cli, config),
        Some("run") => cmd_scripts_run(cli, config),
        Some("stop") => cmd_scripts_stop(cli, config),
        Some("results") => cmd_scripts_results(cli, config),
        Some("logs") => cmd_scripts_logs(cli, config),
        Some("tick") => cmd_scripts_tick(cli, config),
        _ => Err(fail2(format!(
            "unknown scripts subcommand: {}",
            sub.unwrap_or_default()
        ))),
    }
}

fn cmd_capability(config: &PluginConfig) -> Value {
    json!({
        "contract": CONTRACT,
        "plugin": PLUGIN_ID,
        "version": PLUGIN_VERSION,
        "build": hoxay_herdr_client::plugin_build_info!(),
        "commands": [
            "capability", "list", "show", "discover", "register", "update",
            "archive", "unarchive", "pin", "unpin", "settings", "scripts", "repos",
        ],
        "read_only": false,
        "mutation_commands": [
            "register", "update", "repos add", "repos remove", "archive",
            "unarchive", "pin", "unpin", "settings set", "settings unset",
            "scripts run", "scripts stop", "scripts tick",
        ],
        // Additive per-command metadata (#263 shared policy,
        // docs/contracts/README.md). `settings`/`scripts`/`repos` are
        // command groups multiplexing read and mutation subcommands —
        // the group key stays `read` (bare invocations are reads or
        // usage errors) and is not coalesce-marked because `scripts
        // results|logs` drain pending trigger marks. Flag-style
        // mutations converge on repeat; `scripts run` spawns a process.
        "command_metadata": {
            "capability": {"kind": "read", "idempotent": true, "coalesce": true},
            "help": {"kind": "read", "idempotent": true, "coalesce": true},
            "list": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "show": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "discover": {"kind": "read", "idempotent": true, "coalesce": true, "freshness": "snapshot-consistent"},
            "settings": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "scripts": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "repos": {"kind": "read", "idempotent": true, "freshness": "snapshot-consistent"},
            "register": {"kind": "mutation"},
            "update": {"kind": "mutation", "idempotent": true},
            "archive": {"kind": "mutation", "idempotent": true},
            "unarchive": {"kind": "mutation", "idempotent": true},
            "pin": {"kind": "mutation", "idempotent": true},
            "unpin": {"kind": "mutation", "idempotent": true},
            "repos add": {"kind": "mutation", "idempotent": true},
            "repos remove": {"kind": "mutation", "idempotent": true},
            "settings set": {"kind": "mutation", "idempotent": true},
            "settings unset": {"kind": "mutation", "idempotent": true},
            "scripts run": {"kind": "mutation", "idempotent": false},
            "scripts stop": {"kind": "mutation"},
            "scripts tick": {"kind": "mutation"},
        },
        "triggers": [
            {
                "event": "worktree.created",
                "script_flag": "runOnWorktreeCreate",
                "mechanism": "manifest [[events]] hook → pending mark → lazy drain on scripts tick|run|stop|results|logs",
            },
            {
                "event": "inbox.settled",
                "script_flags": ["runOnSettle", "stopOnSettle"],
                "mechanism": "rebuildup.inbox transitions CLI (ADR-0013) → per-session seq cursor → lazy drain on scripts tick|run|stop|results|logs",
            },
        ],
        "requires": {
            "git": true,
            "bun": true,
            "herdr": "session snapshot (discover + trigger drain preflight + repos list worktree panes); worktree.list (repos list association, read-only); pane execution (scripts run/stop/results/logs)",
            "git_plugin": "optional sibling rebuildup.git CLI (herdr-plugins.git/v1) for pane-addressed status summaries on open worktrees; absent → status_error plugin_unavailable, pointers still emitted",
        },
        "defaults": { "timeoutMs": config.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS) },
    })
}

const USAGE: &str = "rebuildup.projects — project registry (contract herdr-plugins.projects/v1)\n\nUsage:\n  projects list [--all]\n  projects show <id>\n  projects discover [--session NAME] [--timeout MS]\n  projects register <repo-path> [--title T] [--id ID]\n  projects update <id> [--title T] [--pinned|--unpinned]\n      [--archived|--unarchived] [--repo-add PATH]... [--repo-remove PATH]...\n  projects archive <id> | unarchive <id> | pin <id> | unpin <id>\n  projects settings get <id> [key]\n  projects settings set <id> <key> <value>\n  projects settings unset <id> <key>\n  projects scripts list <project|repo> [--repo PATH]\n  projects scripts run <project> <name> [--repo PATH] [--shell auto|sh|cmd|powershell]\n  projects scripts stop <run-id|project>\n  projects scripts results [project]\n  projects scripts logs <run-id>\n  projects scripts tick\n  projects repos list <project>\n  projects repos add <project> --path DIR [--path DIR]...\n  projects repos remove <project> --path DIR [--path DIR]...\n  projects capability\n";

fn dispatch(cli: &mut Cli) -> Result<Value, CliFailure> {
    let config = load_config();
    let command = cli.options.command.clone();
    match command.as_str() {
        "list" => cmd_list(cli),
        "show" => cmd_show(cli),
        "discover" => cmd_discover(cli, &config),
        "register" => cmd_register(cli, &config),
        "update" => cmd_update(cli, &config),
        "archive" => flag_command(cli, "archive", "archived", true),
        "unarchive" => flag_command(cli, "unarchive", "archived", false),
        "pin" => flag_command(cli, "pin", "pinned", true),
        "unpin" => flag_command(cli, "unpin", "pinned", false),
        "settings" => cmd_settings(cli),
        "scripts" => cmd_scripts(cli, &config),
        "repos" => cmd_repos(cli, &config),
        "capability" => Ok(cmd_capability(&config)),
        "help" | "--help" | "-h" => Err(CliFailure {
            message: "__help__".to_string(),
            exit_code: 0,
            kind: None,
            extra: None,
        }),
        other => Err(CliFailure::usage(format!(
            "unknown command: {other}\n{USAGE}"
        ))),
    }
}

/// Process-level output: TS writes `JSON.stringify(body, null, 2)`.
pub struct CliOutput {
    pub payload: Value,
    pub exit_code: i32,
}

/// In-process CLI entry — the same argv external consumers pass to the
/// `projects` binary. TUI callers read `.payload`.
pub fn run_args(args: &[String]) -> Result<CliOutput, CliFailure> {
    let options = parse_args(args);
    let mut cli = Cli {
        options,
        trigger_report: None,
    };
    dispatch(&mut cli).map(|payload| CliOutput {
        payload: cli.emit_payload(payload),
        exit_code: 0,
    })
}

/// Binary entry: prints the JSON payload / error envelope and maps to
/// the documented exit codes.
pub fn run_cli(args: &[String]) -> i32 {
    match run_args(args) {
        Ok(out) => {
            let mut stdout = std::io::stdout();
            use std::io::Write;
            let _ = writeln!(
                stdout,
                "{}",
                serde_json::to_string_pretty(&out.payload).unwrap_or_default()
            );
            out.exit_code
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
