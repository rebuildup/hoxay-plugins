//! rebuildup.projects registry interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui/v1.md, issue #240;
//! native Rust port of `tui.ts` + `tui-support.ts` + `tui-views.ts`).
//!
//! Two entry modes, both argv-only (no shell):
//!
//!   `projects tui open`  `open` action helper: pins the origin context
//!                        and calls `plugin.pane.open` (placement "tab"),
//!                        then exits promptly.
//!   `projects tui main`  pane entrypoint (`[[panes]] id="main"`): the
//!                        interactive registry browser.
//!
//! Unlike the TS implementation (which spawned `src/cli.ts` per op),
//! every read/mutation runs the CLI core IN-PROCESS via `cli::run_args`
//! — same argv → same payload/failure, no self-respawn (ADR-0036
//! pattern, same as the checkpoints/handoff ports). Long ops run on a
//! worker thread so the UI stays responsive; the CLI's own per-RPC
//! timeouts bound the work.
//!
//! Safety contract (ADR-0033 §3 / tui-v1 §5):
//! - read-only open: `list`/`show`/`repos list`/`settings get`/
//!   `scripts list` are pure reads; `scripts results`/`logs`-family
//!   drains only run on explicit user keys, never implicitly.
//! - explicit target: every mutation names the project id (+ repo path
//!   / script name / run id) resolved from the pinned context or in-UI
//!   selection; `HERDR_PANE_ID` (the UI pane) is never a target.
//! - stale generation: `revalidate` re-reads `show <id>` before every
//!   project mutation; a vanished project aborts `stale`, a changed
//!   `updated_at` asks before applying.
//! - mutation gating: `mutation_allowed` against the `capability`
//!   document; denied ops render disabled-with-reason or refuse with
//!   the reason in the status line.
//! - irreversible confirmation: every mutation confirms with exact
//!   target + consequence; repo removal and script stop are `danger`.
//! - honest unsupported: CLI/socket/git failures render their real
//!   `kind: message`, never a fabricated success.

use std::io::{self, IsTerminal, Write};
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::{json, Value};
use hoxay_tui::console::{
    console_bands, context_strip, fit_hint_text as fit_console_hint_text, master_detail,
    resize_hint, Badge, ListRow, RowAction, WidthMode,
};
use hoxay_tui::elements::{dialog_header, HitId, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize};
use hoxay_tui::theme::Theme;

use crate::cli;
use crate::state::{Project, SETTINGS_ALLOW_LIST};
use crate::tui_support::{
    self, as_array_records, chip_row, as_project, as_projects, capability_doc, failure_line,
    format_discover_payload, format_repos_payload, format_runs_payload,
    format_target_label, loading_error_lines, mutation_allowed, plain_char,
    project_header_lines, project_select_item, render_scroll_body, scroll_key, wrap_all,
    CapabilityDoc, PinnedTarget, Phase, ScrollScreen, SelectItem, SelectList,
    ListKeyResult,
};

const PLUGIN_VERSION: &str = "0.4.0";

// --- v2 console hit ids (tui-surfaces/v2, ADR-0039) ----------------------

/// Console chips use ids 1..; list rows use `HIT_ITEM_BASE + filtered
/// position`; detail-overlay chips use 10..; modal regions use 200+.
const HIT_REGISTER: HitId = 1;
const HIT_DISCOVER: HitId = 2;
const HIT_ARCHIVED: HitId = 3;
const HIT_REFRESH: HitId = 4;
const HIT_DETAIL_EDIT: HitId = 10;
const HIT_DETAIL_PIN: HitId = 11;
const HIT_DETAIL_ARCHIVE: HitId = 12;
const HIT_DETAIL_ADD_REPO: HitId = 13;
const HIT_DETAIL_REMOVE_REPO: HitId = 14;
const HIT_DETAIL_SCRIPTS: HitId = 15;
const HIT_DETAIL_SETTINGS: HitId = 16;
const HIT_DETAIL_RELOAD: HitId = 17;
const HIT_SCRIPTS_RUN: HitId = 18;
const HIT_SCRIPTS_RUNS: HitId = 19;
const HIT_ITEM_BASE: HitId = 100;
const HIT_CONFIRM_YES: HitId = 200;
const HIT_CONFIRM_NO: HitId = 201;
const HIT_SELECT_BASE: HitId = 300;

// --- screens ---------------------------------------------------------------------

struct ProjectListScreen {
    list: SelectList<Project>,
    phase: Phase,
    error_text: String,
    include_archived: bool,
    projects: Vec<Project>,
}

impl ProjectListScreen {
    fn new() -> Self {
        ProjectListScreen {
            list: SelectList::new("registry empty — n register · d discover from session"),
            phase: Phase::Loading,
            error_text: String::new(),
            include_archived: false,
            projects: Vec::new(),
        }
    }

    fn list_args(&self) -> Vec<String> {
        if self.include_archived {
            vec!["list".to_string(), "--all".to_string()]
        } else {
            vec!["list".to_string()]
        }
    }
}

struct ProjectDetailScreen {
    project_id: String,
    project: Option<Project>,
    repos_payload: Option<Value>,
    repos_error: Option<String>,
    phase: Phase,
    error_text: String,
    scroll: usize,
}

impl ProjectDetailScreen {
    fn new(project_id: &str) -> Self {
        ProjectDetailScreen {
            project_id: project_id.to_string(),
            project: None,
            repos_payload: None,
            repos_error: None,
            phase: Phase::Loading,
            error_text: String::new(),
            scroll: 0,
        }
    }
}

#[derive(Clone)]
struct SettingsItem {
    key: String,
    value: Option<String>,
}

struct SettingsScreen {
    project_id: String,
    list: SelectList<SettingsItem>,
    /// string-valued entries from `settings get`.
    values: Vec<(String, String)>,
    phase: Phase,
    error_text: String,
}

impl SettingsScreen {
    fn new(project_id: &str) -> Self {
        SettingsScreen {
            project_id: project_id.to_string(),
            list: SelectList::new("no settings keys"),
            values: Vec::new(),
            phase: Phase::Loading,
            error_text: String::new(),
        }
    }
}

#[derive(Clone)]
struct ScriptItem {
    name: String,
    id: String,
    command: String,
    source: String,
    flags: Vec<String>,
}

fn script_item_from(raw: &serde_json::Map<String, Value>) -> ScriptItem {
    let mut flags: Vec<String> = Vec::new();
    if raw.get("runOnWorktreeCreate").and_then(Value::as_bool) == Some(true) {
        flags.push("runOnWorktreeCreate".to_string());
    }
    if raw.get("runOnSettle").and_then(Value::as_bool) == Some(true) {
        flags.push("runOnSettle".to_string());
    }
    if raw.get("stopOnSettle").and_then(Value::as_bool) == Some(true) {
        flags.push("stopOnSettle".to_string());
    }
    ScriptItem {
        name: tui_support::jstr(raw.get("name")).unwrap_or_else(|| "?".to_string()),
        id: tui_support::jstr(raw.get("id")).unwrap_or_else(|| "?".to_string()),
        command: tui_support::jstr(raw.get("command")).unwrap_or_default(),
        source: tui_support::jstr(raw.get("source")).unwrap_or_else(|| "?".to_string()),
        flags,
    }
}

struct ScriptsScreen {
    project_id: String,
    list: SelectList<ScriptItem>,
    phase: Phase,
    error_text: String,
    /// `repo_root` from the last `scripts list` payload.
    repo_root: Option<String>,
}

impl ScriptsScreen {
    fn new(project_id: &str) -> Self {
        ScriptsScreen {
            project_id: project_id.to_string(),
            list: SelectList::new("no scripts resolved for this project"),
            phase: Phase::Loading,
            error_text: String::new(),
            repo_root: None,
        }
    }
}

enum Screen {
    ProjectList(ProjectListScreen),
    ProjectDetail(ProjectDetailScreen),
    Settings(SettingsScreen),
    Scripts(ScriptsScreen),
    Scroll(ScrollScreen),
}

// --- tasks ------------------------------------------------------------------------

/// What a finished CLI task should do with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Route the payload to the screen that issued the load.
    ScreenLoad,
    /// After a top-screen reload: reload the root registry list.
    ThenRootLoad,
    /// `discover` payload → repo picker or honest empty detail.
    DiscoverRepos,
    /// `register` payload → status + reloads.
    RegisterDone { fallback: String },
    /// Project mutation payload → status + reloads.
    MutationDone { status: String },
    /// Settings mutation payload → status + reloads.
    SettingsDone { status: String },
    /// `show` revalidation payload → pending mutation resolution.
    Revalidate,
    /// `show` for the scripts-run repo check → picker or confirm.
    RunScriptShow {
        script: ScriptItem,
        project_id: String,
        repo_display: String,
    },
    /// `scripts run` payload → started status.
    ScriptRunStarted,
    /// `scripts results` payload → empty detail or run picker.
    RunsListed,
    /// `scripts stop` payload → outcome summary status.
    StopDone,
}

#[derive(Clone, Copy, PartialEq)]
enum TaskKind {
    /// Root registry list (`list [--all]`).
    ProjectListLoad,
    /// Detail `show` + `repos list` combined read.
    ProjectDetailLoad,
    /// `settings get <id>`.
    SettingsLoad,
    /// `scripts list <id>`.
    ScriptsLoad,
    /// Mutation/other op with TaskDone routing.
    Op,
}

/// The CLI work a task performs on its worker thread.
enum TaskJob {
    /// Single `cli::run_args(argv)` call.
    Cli(Vec<String>),
    /// `show <id>` then `repos list <id>`; synthesizes
    /// `{project, repos, repos_error}` — the repos failure is data,
    /// never a task failure (TS `Promise.all` + `.catch`).
    DetailLoad(String),
}

struct Task {
    rx: mpsc::Receiver<Result<Value, String>>,
    kind: TaskKind,
    done: TaskDone,
    cancelled: bool,
}

// --- modals -----------------------------------------------------------------------

/// What a confirmed mutation runs.
enum ConfirmAction {
    /// Run CLI argv as a task with the given done-routing.
    Run {
        args: Vec<String>,
        label: String,
        done: TaskDone,
    },
    /// Re-read `show <id>` before applying a pending project mutation
    /// (stale-generation gate, tui-v1 §3.3).
    BeginRevalidate(PendingRevalidate),
    /// The "project changed" confirm accepted — run the pending
    /// mutation directly against the fresh state.
    BeginRevalidateRun,
}

/// Project mutation awaiting its post-revalidate run.
#[derive(Clone)]
enum PendingRevalidate {
    Title { title: String },
    Pin { unpin: bool },
    Archive { unarchive: bool },
    RepoAdd { path: String },
    RepoRemove { root: String },
}

impl PendingRevalidate {
    /// argv for the mutation (project id appended by caller).
    fn args(&self, project_id: &str) -> Vec<String> {
        match self {
            PendingRevalidate::Title { title } => vec![
                "update".to_string(),
                project_id.to_string(),
                "--title".to_string(),
                title.clone(),
            ],
            PendingRevalidate::Pin { unpin } => vec![
                if *unpin { "unpin" } else { "pin" }.to_string(),
                project_id.to_string(),
            ],
            PendingRevalidate::Archive { unarchive } => vec![
                if *unarchive {
                    "unarchive"
                } else {
                    "archive"
                }
                .to_string(),
                project_id.to_string(),
            ],
            PendingRevalidate::RepoAdd { path } => vec![
                "repos".to_string(),
                "add".to_string(),
                project_id.to_string(),
                "--path".to_string(),
                path.clone(),
            ],
            PendingRevalidate::RepoRemove { root } => vec![
                "repos".to_string(),
                "remove".to_string(),
                project_id.to_string(),
                "--path".to_string(),
                root.clone(),
            ],
        }
    }

    fn status(&self) -> String {
        match self {
            PendingRevalidate::Title { title } => format!("title updated → {title}"),
            PendingRevalidate::Pin { unpin } => {
                format!("{} ok", if *unpin { "unpin" } else { "pin" })
            }
            PendingRevalidate::Archive { unarchive } => {
                format!("{} ok", if *unarchive { "unarchive" } else { "archive" })
            }
            PendingRevalidate::RepoAdd { path } => format!("repo added: {path}"),
            PendingRevalidate::RepoRemove { root } => format!("repo removed: {root}"),
        }
    }
}

#[derive(Clone)]
enum PromptKind {
    /// Repo path for `register` — confirm, then title prompt.
    RegisterRepoPath,
    /// Optional project title; submit opens the register confirm.
    RegisterTitle {
        repo_path: String,
        discovered: bool,
    },
    /// New title for `update --title` — submit starts revalidation.
    EditTitle { current: String },
    /// Repo path for `repos add` — submit opens the add confirm.
    AddRepoPath,
    /// Settings value editor (empty = unset).
    SettingsValue { key: String, current: Option<String> },
}

#[derive(Clone)]
enum SelectPurpose {
    /// Pick a discovered repo to register (value = repo record).
    DiscoverRepo,
    /// Pick a member repo to remove (value = repo root string).
    RemoveRepo,
    /// Pick the execution repo for a multi-repo `scripts run`
    /// (value = repo root string).
    RunRepoPick {
        script: ScriptItem,
        project_id: String,
        repo_display: String,
    },
    /// Pick a run record for `scripts stop` (value = run record).
    PickRun,
}

struct SelectModal {
    purpose: SelectPurpose,
    list: SelectList<Value>,
    title: String,
}

/// What cancelling a confirm does (only the stale-generation confirm
/// has a non-trivial cancel: refresh the view instead of applying).
#[derive(Clone, Copy)]
enum CancelAct {
    ReloadTop,
}

struct ConfirmModal {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    danger: bool,
    confirm_label: String,
    cancel_label: String,
    focus_confirm: bool,
    action: ConfirmAction,
    on_cancel: Option<CancelAct>,
}

enum Modal {
    Prompt {
        kind: PromptKind,
        draft: String,
        placeholder: String,
        label: String,
    },
    Select(SelectModal),
    Confirm(Box<ConfirmModal>),
}

// --- app ---------------------------------------------------------------------------

struct App {
    target: PinnedTarget,
    capability: Option<CapabilityDoc>,
    /// Screen stack; index 0 is always the project list (root).
    stack: Vec<Screen>,
    modal: Option<Modal>,
    status_left: String,
    status_right: String,
    task: Option<Task>,
    task_label: String,
    quit: bool,
    /// Project mutation awaiting its post-revalidate run (set when a
    /// confirm is accepted; consumed by `revalidate_result`).
    pending_revalidate: Option<PendingRevalidate>,
    /// Mouse hit regions recorded during the last render
    /// (tui-surfaces/v2 §5).
    hits: HitMap,
    /// Semantic theme for `tui-visual-v1` surfaces (#545).
    theme: Theme,
}

impl App {
    fn new(target: PinnedTarget, capability: Option<CapabilityDoc>) -> Self {
        App {
            target,
            capability,
            stack: vec![Screen::ProjectList(ProjectListScreen::new())],
            modal: None,
            status_left: String::new(),
            status_right: String::new(),
            task: None,
            task_label: String::new(),
            quit: false,
            pending_revalidate: None,
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        }
    }

    fn top(&self) -> &Screen {
        self.stack.last().expect("stack never empty")
    }

    fn top_mut(&mut self) -> &mut Screen {
        self.stack.last_mut().expect("stack never empty")
    }

    fn push(&mut self, screen: Screen) {
        self.stack.push(screen);
    }

    fn pop(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
        }
    }

    fn set_status_left(&mut self, left: &str) {
        self.status_left = left.to_string();
        self.status_right.clear();
    }

    // --- task runner ---------------------------------------------------------

    /// Spawn the CLI job on a worker thread. Cancellation is
    /// cooperative: the result is dropped and the status reads
    /// "cancelled"; the CLI's own timeouts bound the work.
    fn start_task(&mut self, kind: TaskKind, label: &str, job: TaskJob, done: TaskDone) {
        if self.task.is_some() {
            // One op at a time (TS TaskRunner reports "another task is
            // already running" as an error result to the caller).
            self.set_status_left(&format!("busy: {} still running", self.task_label));
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = match job {
                TaskJob::Cli(argv) => cli::run_args(&argv)
                    .map(|out| out.payload)
                    .map_err(|e| failure_line(&e)),
                TaskJob::DetailLoad(id) => {
                    let show_argv = vec!["show".to_string(), id.clone()];
                    match cli::run_args(&show_argv) {
                        Err(e) => Err(failure_line(&e)),
                        Ok(show) => {
                            let repos_argv =
                                vec!["repos".to_string(), "list".to_string(), id];
                            let (repos, repos_error) = match cli::run_args(&repos_argv) {
                                Ok(out) => (Some(out.payload), None),
                                Err(e) => (None, Some(failure_line(&e))),
                            };
                            Ok(json!({
                                "project": show.payload.get("project").cloned().unwrap_or(Value::Null),
                                "repos": repos,
                                "repos_error": repos_error,
                            }))
                        }
                    }
                }
            };
            let _ = tx.send(result);
        });
        self.task = Some(Task {
            rx,
            kind,
            done,
            cancelled: false,
        });
        self.task_label = label.to_string();
        self.status_right = "running…".to_string();
    }

    fn cancel_task(&mut self) {
        if let Some(task) = self.task.as_mut() {
            task.cancelled = true;
        }
    }

    fn poll_task(&mut self) {
        let Some(task) = self.task.as_mut() else {
            return;
        };
        let result = match task.rx.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err("cli worker disconnected".to_string()))
            }
        };
        let Some(result) = result else {
            return;
        };
        let task = self.task.take().expect("task present");
        let label = self.task_label.clone();
        let done = task.done.clone();
        let kind = task.kind;
        if task.cancelled {
            self.set_status_left(&format!("{label} cancelled"));
            self.status_right.clear();
            return;
        }
        self.status_right.clear();
        match result {
            Ok(payload) => self.handle_task_payload(kind, &done, &payload),
            Err(err) => self.handle_task_error(kind, &done, &label, &err),
        }
    }

    fn handle_task_error(&mut self, kind: TaskKind, done: &TaskDone, label: &str, err: &str) {
        match kind {
            TaskKind::ProjectListLoad => {
                if let Screen::ProjectList(s) = &mut self.stack[0] {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::ProjectDetailLoad => {
                if let Screen::ProjectDetail(s) = self.top_mut() {
                    // project_not_found → missing phase (stale honesty).
                    if err.starts_with("project_not_found") {
                        s.phase = Phase::Missing;
                    } else {
                        s.phase = Phase::Error;
                        s.error_text = err.to_string();
                    }
                }
            }
            TaskKind::SettingsLoad => {
                if let Screen::Settings(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::ScriptsLoad => {
                if let Screen::Scripts(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = err.to_string();
                }
            }
            TaskKind::Op => match done {
                // `currentProject()` in TS catches ANY error and reports
                // the stale message — never a raw CLI error.
                TaskDone::RunScriptShow { project_id, .. } => {
                    self.set_status_left(&format!(
                        "stale: project {project_id} no longer exists"
                    ));
                }
                TaskDone::Revalidate => {
                    self.set_status_left(&format!("revalidate failed: {err}"));
                }
                // TS `runOp`/`tasks.run` handlers surface
                // `{label} {status}: {error}` → `{label} error: …`.
                _ => self.set_status_left(&format!("{label} error: {err}")),
            },
        }
    }

    fn handle_task_payload(&mut self, kind: TaskKind, done: &TaskDone, payload: &Value) {
        match kind {
            TaskKind::ProjectListLoad => {
                if let Screen::ProjectList(s) = &mut self.stack[0] {
                    s.projects = as_projects(payload.get("projects"));
                    let mut items: Vec<SelectItem<Project>> = s
                        .projects
                        .iter()
                        .map(|p| {
                            let item = project_select_item(p);
                            SelectItem::new(p.clone(), item.label, item.detail)
                        })
                        .collect();
                    // §3.4.1 group order: pinned → active → archived
                    // (stable within each group; the CLI pre-sorts
                    // pinned/title).
                    items.sort_by_key(|i| project_group_rank(&i.value));
                    s.list.set_items(items);
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::ProjectDetailLoad => {
                if let Screen::ProjectDetail(s) = self.top_mut() {
                    match as_project(payload.get("project").unwrap_or(&Value::Null)) {
                        Some(project) => {
                            s.project = Some(project);
                            s.repos_payload = payload
                                .get("repos")
                                .filter(|v| !v.is_null())
                                .cloned();
                            s.repos_error = payload
                                .get("repos_error")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            s.phase = Phase::Ready;
                            s.error_text.clear();
                        }
                        None => {
                            s.phase = Phase::Error;
                            s.error_text =
                                "show returned no project payload".to_string();
                        }
                    }
                    s.scroll = 0;
                }
            }
            TaskKind::SettingsLoad => {
                let cap = self.capability.clone();
                if let Screen::Settings(s) = self.top_mut() {
                    s.values = as_record_map_strings(payload.get("settings"));
                    s.list.set_items(settings_items(&s.values, cap.as_ref()));
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::ScriptsLoad => {
                if let Screen::Scripts(s) = self.top_mut() {
                    s.repo_root = tui_support::jstr(payload.get("repo_root"));
                    let scripts = as_array_records(payload.get("scripts"));
                    s.list.set_items(
                        scripts
                            .iter()
                            .map(|raw| {
                                let item = script_item_from(raw);
                                let detail = format!(
                                    "command: {}\nsource: {}{}",
                                    item.command,
                                    item.source,
                                    if item.flags.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" · {}", item.flags.join(", "))
                                    }
                                );
                                SelectItem::new(item.clone(), item.name.clone(), detail)
                            })
                            .collect(),
                    );
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::Op => self.handle_op_payload(done, payload),
        }
    }

    fn handle_op_payload(&mut self, done: &TaskDone, payload: &Value) {
        match done {
            TaskDone::ThenRootLoad => self.reload_root_list(),
            TaskDone::DiscoverRepos => self.discover_result(payload),
            TaskDone::RegisterDone { fallback } => {
                let project = as_project(payload.get("project").unwrap_or(&Value::Null));
                let id = project
                    .as_ref()
                    .map(|p| p.id.clone())
                    .unwrap_or_else(|| "?".to_string());
                let title = project
                    .as_ref()
                    .map(|p| p.title.clone())
                    .unwrap_or_else(|| fallback.clone());
                self.set_status_left(&format!("registered {id} — {title}"));
                self.reload_top_then_root();
            }
            TaskDone::MutationDone { status } | TaskDone::SettingsDone { status } => {
                self.set_status_left(status);
                self.reload_top_then_root();
            }
            TaskDone::Revalidate => self.revalidate_result(payload),
            TaskDone::RunScriptShow {
                script,
                project_id,
                repo_display,
            } => self.run_script_show(script, project_id, repo_display, payload),
            TaskDone::ScriptRunStarted => {
                let run = payload.get("run").cloned().unwrap_or(Value::Null);
                let run_id = tui_support::jstr(run.get("run_id")).unwrap_or_else(|| "?".into());
                let result =
                    tui_support::jstr(run.get("result")).unwrap_or_else(|| "running".into());
                self.set_status_left(&format!("run {run_id} started — result: {result}"));
            }
            TaskDone::RunsListed => self.runs_listed(payload),
            TaskDone::StopDone => {
                let outcomes = as_array_records(payload.get("outcomes"));
                let summary = outcomes
                    .iter()
                    .map(|o| {
                        format!(
                            "{}: {}",
                            tui_support::fmt_value(
                                as_record_value(o.get("run")).and_then(|r| r.get("run_id"))
                            ),
                            tui_support::fmt_value(o.get("action"))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                self.set_status_left(&format!(
                    "scripts stop: {}",
                    if summary.is_empty() {
                        "no handled outcome".to_string()
                    } else {
                        summary
                    }
                ));
            }
            TaskDone::ScreenLoad => {}
        }
    }

    // --- reload helpers --------------------------------------------------------

    /// Reload the top screen with `done` routing (used after mutations so
    /// the follow-up root reload chains correctly).
    fn reload_top(&mut self, done: TaskDone) {
        enum Reload {
            Task(TaskKind, &'static str, TaskJob),
            None,
        }
        let reload = match self.top() {
            Screen::ProjectList(s) => {
                let args = s.list_args();
                Reload::Task(
                    TaskKind::ProjectListLoad,
                    "list",
                    TaskJob::Cli(args),
                )
            }
            Screen::ProjectDetail(s) => {
                let id = s.project_id.clone();
                Reload::Task(
                    TaskKind::ProjectDetailLoad,
                    "show",
                    TaskJob::DetailLoad(id),
                )
            }
            Screen::Settings(s) => {
                let id = s.project_id.clone();
                Reload::Task(
                    TaskKind::SettingsLoad,
                    "settings get",
                    TaskJob::Cli(vec![
                        "settings".to_string(),
                        "get".to_string(),
                        id,
                    ]),
                )
            }
            Screen::Scripts(s) => {
                let id = s.project_id.clone();
                Reload::Task(
                    TaskKind::ScriptsLoad,
                    "scripts list",
                    TaskJob::Cli(vec![
                        "scripts".to_string(),
                        "list".to_string(),
                        id,
                    ]),
                )
            }
            Screen::Scroll(_) => Reload::None,
        };
        match reload {
            Reload::Task(kind, label, job) => self.start_task(kind, label, job, done),
            Reload::None => {
                if matches!(done, TaskDone::ThenRootLoad) {
                    self.reload_root_list();
                }
            }
        }
    }

    /// After a successful mutation: reload the issuing view, then the
    /// root registry list (`deps.onChanged` + `await this.load()`).
    fn reload_top_then_root(&mut self) {
        self.reload_top(TaskDone::ThenRootLoad);
    }

    fn reload_root_list(&mut self) {
        // The root list lives at stack[0]; its `include_archived` flag
        // is captured here so the reload matches what the user sees.
        let args = match self.stack.first() {
            Some(Screen::ProjectList(s)) => s.list_args(),
            _ => vec!["list".to_string()],
        };
        // Mark the root screen loading for an honest repaint.
        if let Some(Screen::ProjectList(s)) = self.stack.first_mut() {
            s.phase = Phase::Loading;
        }
        self.start_task(
            TaskKind::ProjectListLoad,
            "list",
            TaskJob::Cli(args),
            TaskDone::ScreenLoad,
        );
    }

    // --- mutation gating ------------------------------------------------------

    fn gate(&mut self, command: &str) -> bool {
        let gate = mutation_allowed(self.capability.as_ref(), command);
        if !gate.allowed {
            self.set_status_left(&format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| command.to_string())
            ));
            return false;
        }
        true
    }

    // --- confirm / prompt / select ----------------------------------------------

    fn open_confirm(&mut self, modal: ConfirmModal) {
        self.modal = Some(Modal::Confirm(Box::new(modal)));
    }

    fn open_prompt(&mut self, kind: PromptKind, label: &str, placeholder: &str, draft: &str) {
        self.modal = Some(Modal::Prompt {
            kind,
            draft: draft.to_string(),
            placeholder: placeholder.to_string(),
            label: label.to_string(),
        });
    }

    fn open_select(&mut self, purpose: SelectPurpose, items: Vec<SelectItem<Value>>, title: &str) {
        let mut list = SelectList::new("no items");
        list.set_items(items);
        self.modal = Some(Modal::Select(SelectModal {
            purpose,
            list,
            title: title.to_string(),
        }));
    }

    fn confirm_accepted(&mut self, action: ConfirmAction) {
        self.modal = None;
        match action {
            ConfirmAction::Run {
                args,
                label,
                done,
            } => {
                self.start_task(TaskKind::Op, &label, TaskJob::Cli(args), done);
            }
            ConfirmAction::BeginRevalidate(pending) => {
                self.pending_revalidate = Some(pending);
                self.begin_revalidate();
            }
            ConfirmAction::BeginRevalidateRun => {
                let pending = self.pending_revalidate.take();
                let project_id = match self.top() {
                    Screen::ProjectDetail(s) => s.project_id.clone(),
                    _ => String::new(),
                };
                if let Some(p) = pending {
                    self.run_pending_mutation(&p, &project_id);
                }
            }
        }
    }

    /// Start the stale-generation re-read for the pending mutation.
    fn begin_revalidate(&mut self) {
        let id = match self.stack.last() {
            Some(Screen::ProjectDetail(s)) => s.project_id.clone(),
            _ => {
                // Not on a detail view — drop the pending mutation
                // rather than letting it leak into a later flow.
                self.pending_revalidate = None;
                return;
            }
        };
        self.start_task(
            TaskKind::Op,
            "revalidate",
            TaskJob::Cli(vec!["show".to_string(), id]),
            TaskDone::Revalidate,
        );
    }

    fn prompt_submit(&mut self, kind: PromptKind, draft: String) {
        self.modal = None;
        match kind {
            PromptKind::RegisterRepoPath => {
                let repo_path = draft.trim().to_string();
                if repo_path.is_empty() {
                    self.set_status_left("empty repo path — cancelled");
                    return;
                }
                self.open_prompt(
                    PromptKind::RegisterTitle {
                        repo_path,
                        discovered: false,
                    },
                    "Project title (optional — Enter for default)",
                    "",
                    "",
                );
            }
            PromptKind::RegisterTitle {
                repo_path,
                discovered,
            } => {
                let title = draft.trim().to_string();
                let mut target = vec![format!("repo path: {repo_path}")];
                if !title.is_empty() {
                    target.push(format!("title: {title}"));
                }
                target.push(format!(
                    "target: {}",
                    format_target_label(&self.target)
                ));
                let mut args = vec!["register".to_string(), repo_path.clone()];
                if !title.is_empty() {
                    args.push("--title".to_string());
                    args.push(title);
                }
                self.open_confirm(ConfirmModal {
                    title: if discovered {
                        "Register discovered repo?".to_string()
                    } else {
                        "Register repo as project?".to_string()
                    },
                    target_lines: target,
                    consequence:
                        "adds the repo to the projects registry (plugin state)".to_string(),
                    danger: false,
                    confirm_label: "Register".to_string(),
                    cancel_label: "Cancel".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::Run {
                        args,
                        label: "register".to_string(),
                        done: TaskDone::RegisterDone {
                            fallback: repo_path,
                        },
                    },
                    on_cancel: None,
                });
            }
            PromptKind::EditTitle { current } => {
                let title = draft.trim().to_string();
                if title.is_empty() || title == current {
                    return;
                }
                // editTitle has no confirm in TS — the prompt submit
                // goes straight to revalidation.
                self.pending_revalidate = Some(PendingRevalidate::Title { title });
                self.begin_revalidate();
            }
            PromptKind::AddRepoPath => {
                let path = draft.trim().to_string();
                if path.is_empty() {
                    self.set_status_left("empty repo path — cancelled");
                    return;
                }
                let Some(Screen::ProjectDetail(s)) = self.stack.last() else {
                    return;
                };
                let project_id = s.project_id.clone();
                self.open_confirm(ConfirmModal {
                    title: "Add repo to project?".to_string(),
                    target_lines: vec![
                        format!("project: {project_id}"),
                        format!("repo path: {path}"),
                    ],
                    consequence:
                        "registers the repo under this project; fails if another project owns it"
                            .to_string(),
                    danger: false,
                    confirm_label: "Add".to_string(),
                    cancel_label: "Cancel".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::BeginRevalidate(PendingRevalidate::RepoAdd {
                        path,
                    }),
                    on_cancel: None,
                });
            }
            PromptKind::SettingsValue { key, current } => {
                self.settings_value_submit(&key, &current, &draft);
            }
        }
    }

    /// Settings edit submit — the values live on the top Settings screen.
    fn settings_value_submit(&mut self, key: &str, current: &Option<String>, draft: &str) {
        let value = draft.trim().to_string();
        let unsetting = value.is_empty() && current.is_some();
        let unchanged = value == current.clone().unwrap_or_default();
        if unchanged {
            return;
        }
        let command = if unsetting { "settings unset" } else { "settings set" };
        let gate = mutation_allowed(self.capability.as_ref(), command);
        if !gate.allowed {
            self.set_status_left(&format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| command.to_string())
            ));
            return;
        }
        let Some(Screen::Settings(s)) = self.stack.last() else {
            return;
        };
        let project_id = s.project_id.clone();
        let mut target = vec![
            format!("project: {project_id}"),
            format!("key: {key}"),
        ];
        if !unsetting {
            target.push(format!("value: {value}"));
        }
        let args = if unsetting {
            vec![
                "settings".to_string(),
                "unset".to_string(),
                project_id,
                key.to_string(),
            ]
        } else {
            vec![
                "settings".to_string(),
                "set".to_string(),
                s.project_id.clone(),
                key.to_string(),
                value,
            ]
        };
        self.open_confirm(ConfirmModal {
            title: if unsetting {
                format!("Unset {key}?")
            } else {
                format!("Set {key}?")
            },
            target_lines: target,
            consequence: "writes the project settings override (plugin state)".to_string(),
            danger: false,
            confirm_label: if unsetting { "Unset" } else { "Set" }.to_string(),
            cancel_label: "Cancel".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Run {
                args,
                label: format!("{command} {key}"),
                done: TaskDone::SettingsDone {
                    status: format!("{command} {key} ok"),
                },
            },
            on_cancel: None,
        });
    }

    fn resolve_select(&mut self, purpose: SelectPurpose, value: Value) {
        match purpose {
            SelectPurpose::DiscoverRepo => {
                let Some(root) = tui_support::jstr(value.get("root")) else {
                    return;
                };
                if !self.gate("register") {
                    return;
                }
                self.open_prompt(
                    PromptKind::RegisterTitle {
                        repo_path: root,
                        discovered: true,
                    },
                    "Project title (optional — Enter for default)",
                    "",
                    "",
                );
            }
            SelectPurpose::RemoveRepo => {
                let Some(root) = value.as_str().map(str::to_string) else {
                    return;
                };
                let Some(Screen::ProjectDetail(s)) = self.stack.last() else {
                    return;
                };
                let project_id = s.project_id.clone();
                self.open_confirm(ConfirmModal {
                    title: "Remove repo from project?".to_string(),
                    target_lines: vec![
                        format!("project: {project_id}"),
                        format!("repo: {root}"),
                    ],
                    consequence: "drops the repo membership; the checkout itself is untouched and the repo can be re-added".to_string(),
                    danger: true,
                    confirm_label: "Remove".to_string(),
                    cancel_label: "Cancel".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::BeginRevalidate(PendingRevalidate::RepoRemove {
                        root,
                    }),
                    on_cancel: None,
                });
            }
            SelectPurpose::RunRepoPick {
                script,
                project_id,
                repo_display,
            } => {
                let Some(root) = value.as_str().map(str::to_string) else {
                    return;
                };
                self.run_script_confirm(&script, &project_id, Some(root), &repo_display);
            }
            SelectPurpose::PickRun => {
                let run_id = tui_support::jstr(value.get("run_id")).unwrap_or_default();
                if run_id.is_empty() {
                    return;
                }
                if !self.gate("scripts stop") {
                    return;
                }
                let script_name = value
                    .get("script")
                    .and_then(|s| tui_support::jstr(s.get("name")))
                    .unwrap_or_else(|| "?".to_string());
                let pane_id = tui_support::jstr(value.get("pane_id"))
                    .unwrap_or_else(|| "?".to_string());
                self.open_confirm(ConfirmModal {
                    title: "Stop script run?".to_string(),
                    target_lines: vec![
                        format!("run: {run_id}"),
                        format!("script: {script_name}"),
                        format!("pane: {pane_id}"),
                    ],
                    consequence: "sends ctrl+c to the run's dedicated pane and confirms exit; unconfirmed stops are reported honestly".to_string(),
                    danger: true,
                    confirm_label: "Stop".to_string(),
                    cancel_label: "Cancel".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::Run {
                        args: vec!["scripts".to_string(), "stop".to_string(), run_id],
                        label: "scripts stop".to_string(),
                        done: TaskDone::StopDone,
                    },
                    on_cancel: None,
                });
            }
        }
    }

    // --- flows (ports of tui-views.ts handlers) -----------------------------------

    /// `n` — register the hinted/entered repo path as a project.
    fn register_flow(&mut self) {
        if !self.gate("register") {
            return;
        }
        let hint = self.target.origin_cwd.clone();
        let (label, draft) = match &hint {
            Some(h) => (
                format!("Repo path to register (origin cwd: {h})"),
                h.clone(),
            ),
            None => ("Repo path to register".to_string(), String::new()),
        };
        self.open_prompt(PromptKind::RegisterRepoPath, &label, "", &draft);
    }

    /// `d` — discover repos from session pane cwds (read-only), then
    /// register the picked one.
    fn discover_flow(&mut self) {
        self.start_task(
            TaskKind::Op,
            "discover",
            TaskJob::Cli(vec!["discover".to_string()]),
            TaskDone::DiscoverRepos,
        );
    }

    fn discover_result(&mut self, payload: &Value) {
        let repos = as_array_records(payload.get("repos"));
        if repos.is_empty() {
            self.set_status_left("discover: no repos found in session pane cwds");
            self.push(Screen::Scroll(ScrollScreen::new(
                "discover".to_string(),
                format_discover_payload(payload),
            )));
            return;
        }
        let items: Vec<SelectItem<Value>> = repos
            .iter()
            .map(|repo| {
                let root = tui_support::jstr(repo.get("root")).unwrap_or_else(|| "?".into());
                let owner = repo.get("registered_project_id");
                let registered = owner
                    .and_then(Value::as_str)
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                let remote = match owner {
                    None | Some(Value::Null) => "none".to_string(),
                    _ => tui_support::fmt_value(repo.get("remote")),
                };
                let cwd = tui_support::fmt_value(repo.get("cwd"));
                let mut item = SelectItem::new(
                    Value::Object((**repo).clone()),
                    root,
                    format!("remote: {remote}\ndiscovered from: {cwd}"),
                );
                if registered {
                    let owner_str = owner.and_then(Value::as_str).unwrap_or("?");
                    item.detail = format!(
                        "remote: {remote}\ndiscovered from: {cwd}\nalready registered → {owner_str}"
                    );
                    item = item.disabled(Some(format!("registered → {owner_str}")));
                } else {
                    item.detail = format!(
                        "remote: {remote}\ndiscovered from: {cwd}\nunregistered"
                    );
                }
                item
            })
            .collect();
        self.open_select(SelectPurpose::DiscoverRepo, items, "pick repo to register");
    }

    /// Detail `e` — edit title (gate → prompt → revalidate → update).
    fn edit_title_flow(&mut self) {
        if !self.gate("update") {
            return;
        }
        let current = match self.top() {
            Screen::ProjectDetail(s) => s.project.as_ref().map(|p| p.title.clone()),
            _ => None,
        };
        self.open_prompt(
            PromptKind::EditTitle {
                current: current.clone().unwrap_or_default(),
            },
            "New project title",
            "",
            &current.unwrap_or_default(),
        );
    }

    /// Detail `p`/`c` — pin/archive toggles (gate → confirm → revalidate).
    fn toggle_flow(&mut self, kind: ToggleKind) {
        let (command, pending, title_q, consequence, confirm_label) = match kind {
            ToggleKind::Pin => {
                let pinned = matches!(self.top(), Screen::ProjectDetail(s) if s.project.as_ref().map(|p| p.pinned).unwrap_or(false));
                let cmd = if pinned { "unpin" } else { "pin" };
                (
                    cmd,
                    PendingRevalidate::Pin { unpin: pinned },
                    if pinned { "Unpin project?" } else { "Pin project?" }.to_string(),
                    if pinned {
                        "removes the pin; sort order returns to title order".to_string()
                    } else {
                        "pins the project to the top of the list".to_string()
                    },
                    if pinned { "Unpin" } else { "Pin" }.to_string(),
                )
            }
            ToggleKind::Archive => {
                let archived = matches!(self.top(), Screen::ProjectDetail(s) if s.project.as_ref().map(|p| p.archived).unwrap_or(false));
                let cmd = if archived { "unarchive" } else { "archive" };
                (
                    cmd,
                    PendingRevalidate::Archive { unarchive: archived },
                    if archived { "Unarchive project?" } else { "Archive project?" }.to_string(),
                    if archived {
                        "restores the project to the active list".to_string()
                    } else {
                        "hides the project from the default list (repos/settings kept)".to_string()
                    },
                    if archived { "Unarchive" } else { "Archive" }.to_string(),
                )
            }
        };
        if !self.gate(command) {
            return;
        }
        let Some(Screen::ProjectDetail(s)) = self.stack.last() else {
            return;
        };
        let project_id = s.project_id.clone();
        let ptitle = s.project.as_ref().map(|p| p.title.clone()).unwrap_or_else(|| "?".into());
        self.open_confirm(ConfirmModal {
            title: title_q,
            target_lines: vec![
                format!("project: {project_id}"),
                format!("title: {ptitle}"),
            ],
            consequence,
            danger: false,
            confirm_label,
            cancel_label: "Cancel".to_string(),
            focus_confirm: true,
            action: ConfirmAction::BeginRevalidate(pending),
            on_cancel: None,
        });
    }

    /// Detail `a` — add repo (gate → prompt → confirm → revalidate).
    fn add_repo_flow(&mut self) {
        if !self.gate("repos add") {
            return;
        }
        let hint = self.target.origin_cwd.clone();
        let (label, draft) = match &hint {
            Some(h) => (
                format!("Repo path to add (origin cwd: {h})"),
                h.clone(),
            ),
            None => ("Repo path to add".to_string(), String::new()),
        };
        self.open_prompt(PromptKind::AddRepoPath, &label, "", &draft);
    }

    /// Detail `r` — remove repo (gate → pick → confirm → revalidate).
    fn remove_repo_flow(&mut self) {
        let repos: Vec<crate::state::ProjectRepo> = match self.top() {
            Screen::ProjectDetail(s) => s.project.as_ref().map(|p| p.repos.clone()).unwrap_or_default(),
            _ => Vec::new(),
        };
        if repos.is_empty() {
            self.set_status_left("project has no repos to remove");
            return;
        }
        if !self.gate("repos remove") {
            return;
        }
        let items: Vec<SelectItem<Value>> = repos
            .iter()
            .map(|r| {
                SelectItem::new(
                    Value::String(r.root.clone()),
                    r.root.clone(),
                    format!(
                        "remote: {} · added {}",
                        r.remote.as_deref().unwrap_or("none"),
                        r.added_at
                    ),
                )
            })
            .collect();
        self.open_select(SelectPurpose::RemoveRepo, items, "pick repo to remove");
    }

    /// Detail `w` — repos + worktrees detail (read-only scroll).
    fn show_repos_detail(&mut self) {
        let Some(Screen::ProjectDetail(s)) = self.stack.last() else {
            return;
        };
        if s.repos_payload.is_none() {
            let msg = match &s.repos_error {
                Some(e) => format!("repos list unavailable: {e}"),
                None => "repos list still loading".to_string(),
            };
            self.set_status_left(&msg);
            return;
        }
        let lines = format_repos_payload(s.repos_payload.as_ref().unwrap());
        self.push(Screen::Scroll(ScrollScreen::new(
            format!("repos — {}", s.project_id),
            lines,
        )));
    }

    /// Detail `s`/`j` — push the settings / scripts sub-views.
    fn push_settings(&mut self) {
        let Some(Screen::ProjectDetail(s)) = self.stack.last() else {
            return;
        };
        let id = s.project_id.clone();
        self.push(Screen::Settings(SettingsScreen::new(&id)));
        self.start_task(
            TaskKind::SettingsLoad,
            "settings get",
            TaskJob::Cli(vec!["settings".to_string(), "get".to_string(), id]),
            TaskDone::ScreenLoad,
        );
    }

    fn push_scripts(&mut self) {
        let Some(Screen::ProjectDetail(s)) = self.stack.last() else {
            return;
        };
        let id = s.project_id.clone();
        self.push(Screen::Scripts(ScriptsScreen::new(&id)));
        self.start_task(
            TaskKind::ScriptsLoad,
            "scripts list",
            TaskJob::Cli(vec!["scripts".to_string(), "list".to_string(), id]),
            TaskDone::ScreenLoad,
        );
    }

    // --- revalidation continuations ------------------------------------------------

    /// `show` payload for a pending mutation: fresh project or stale.
    fn revalidate_result(&mut self, payload: &Value) {
        let fresh = as_project(payload.get("project").unwrap_or(&Value::Null));
        let Some(pending) = self.pending_revalidate.take() else {
            return;
        };
        let Some(Screen::ProjectDetail(s)) = self.stack.last_mut() else {
            return;
        };
        let project_id = s.project_id.clone();
        let Some(fresh_project) = fresh else {
            s.phase = Phase::Missing;
            self.set_status_left(&format!(
                "stale: project {project_id} no longer exists"
            ));
            return;
        };
        // Stale-generation gate: a changed `updated_at` asks before
        // applying to the newer state (tui-v1 §3.3).
        let opened = s.project.as_ref().map(|p| p.updated_at.clone());
        if let Some(opened_at) = opened {
            if !opened_at.is_empty() && fresh_project.updated_at != opened_at {
                self.pending_revalidate = Some(pending.clone());
                self.open_confirm(ConfirmModal {
                    title: "Project changed since this view opened".to_string(),
                    target_lines: vec![
                        format!("project: {project_id}"),
                        format!("updated_at was: {opened_at}"),
                        format!("updated_at now: {}", fresh_project.updated_at),
                    ],
                    consequence: "the registry changed underneath this view; applying now writes to the latest state".to_string(),
                    danger: false,
                    confirm_label: "Apply anyway".to_string(),
                    cancel_label: "Refresh instead".to_string(),
                    focus_confirm: true,
                    action: ConfirmAction::BeginRevalidateRun,
                    on_cancel: Some(CancelAct::ReloadTop),
                });
                // Apply the fresh project so a subsequent revalidate
                // compares against the newest state (TS sets
                // `this.project = fresh` before returning it).
                if let Some(Screen::ProjectDetail(sd)) = self.stack.last_mut() {
                    sd.project = Some(fresh_project);
                }
                return;
            }
        }
        if let Some(Screen::ProjectDetail(sd)) = self.stack.last_mut() {
            sd.project = Some(fresh_project);
        }
        self.run_pending_mutation(&pending, &project_id);
    }

    /// Run the mutation argv for a (revalidated) pending change.
    fn run_pending_mutation(&mut self, pending: &PendingRevalidate, project_id: &str) {
        let args = pending.args(project_id);
        let status = pending.status();
        let label = match pending {
            PendingRevalidate::Title { .. } => "update title".to_string(),
            PendingRevalidate::Pin { unpin } => {
                if *unpin { "unpin" } else { "pin" }.to_string()
            }
            PendingRevalidate::Archive { unarchive } => {
                if *unarchive { "unarchive" } else { "archive" }.to_string()
            }
            PendingRevalidate::RepoAdd { .. } => "repos add".to_string(),
            PendingRevalidate::RepoRemove { .. } => "repos remove".to_string(),
        };
        self.start_task(
            TaskKind::Op,
            &label,
            TaskJob::Cli(args),
            TaskDone::MutationDone { status },
        );
    }

    // --- scripts-run flow (ScriptsView `x`) ----------------------------------------

    fn scripts_run_flow(&mut self) {
        let Screen::Scripts(s) = self.top() else {
            return;
        };
        if s.phase != Phase::Ready {
            return;
        }
        let Some(script) = s.list.selected().map(|i| i.value.clone()) else {
            return;
        };
        if !mutation_allowed(self.capability.as_ref(), "scripts run").allowed {
            let gate = mutation_allowed(self.capability.as_ref(), "scripts run");
            self.set_status_left(&format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| "scripts run".to_string())
            ));
            return;
        }
        let project_id = s.project_id.clone();
        let repo_display = s.repo_root.clone();
        // Multi-repo ambiguity is resolved AFTER the fresh `show` —
        // TS re-reads the project so a stale view cannot pick a repo
        // that moved.
        self.start_task(
            TaskKind::Op,
            "show",
            TaskJob::Cli(vec!["show".to_string(), project_id.clone()]),
            TaskDone::RunScriptShow {
                script,
                project_id,
                repo_display: repo_display.unwrap_or_else(|| "?".to_string()),
            },
        );
    }

    fn run_script_show(
        &mut self,
        script: &ScriptItem,
        project_id: &str,
        repo_display: &str,
        payload: &Value,
    ) {
        let project = as_project(payload.get("project").unwrap_or(&Value::Null));
        let Some(project) = project else {
            self.set_status_left(&format!(
                "stale: project {project_id} no longer exists"
            ));
            return;
        };
        if project.repos.len() > 1 {
            let items: Vec<SelectItem<Value>> = project
                .repos
                .iter()
                .map(|r| {
                    SelectItem::new(
                        Value::String(r.root.clone()),
                        r.root.clone(),
                        format!("remote: {}", r.remote.as_deref().unwrap_or("none")),
                    )
                })
                .collect();
            self.open_select(
                SelectPurpose::RunRepoPick {
                    script: script.clone(),
                    project_id: project_id.to_string(),
                    repo_display: repo_display.to_string(),
                },
                items,
                "pick repo for scripts run",
            );
            return;
        }
        self.run_script_confirm(script, project_id, None, repo_display);
    }

    /// Shared tail of the scripts-run flow: confirm → `scripts run`.
    fn run_script_confirm(
        &mut self,
        script: &ScriptItem,
        project_id: &str,
        repo_root: Option<String>,
        repo_display: &str,
    ) {
        let mut args = vec![
            "scripts".to_string(),
            "run".to_string(),
            project_id.to_string(),
            script.name.clone(),
        ];
        if let Some(root) = &repo_root {
            args.push("--repo".to_string());
            args.push(root.clone());
        }
        self.open_confirm(ConfirmModal {
            title: format!("Run script \"{}\"?", script.name),
            target_lines: vec![
                format!("project: {project_id}"),
                format!("script: {} ({})", script.name, script.id),
                format!("command: {}", script.command),
                format!("repo: {repo_display}"),
                format!("target: {}", format_target_label(&self.target)),
            ],
            consequence:
                "executes the repo-defined command in a dedicated herdr pane (trusted repo content)"
                    .to_string(),
            danger: false,
            confirm_label: "Run".to_string(),
            cancel_label: "Cancel".to_string(),
            focus_confirm: true,
            action: ConfirmAction::Run {
                args,
                label: format!("scripts run {}", script.name),
                done: TaskDone::ScriptRunStarted,
            },
            on_cancel: None,
        });
    }

    /// ScriptsView `R` — results list → run picker → stop confirm.
    fn runs_view_flow(&mut self) {
        let Screen::Scripts(s) = self.top() else {
            return;
        };
        let project_id = s.project_id.clone();
        self.start_task(
            TaskKind::Op,
            "scripts results",
            TaskJob::Cli(vec![
                "scripts".to_string(),
                "results".to_string(),
                project_id,
            ]),
            TaskDone::RunsListed,
        );
    }

    fn runs_listed(&mut self, payload: &Value) {
        let runs = as_array_records(payload.get("runs"));
        let project_id = match self.top() {
            Screen::Scripts(s) => s.project_id.clone(),
            _ => String::new(),
        };
        if runs.is_empty() {
            self.push(Screen::Scroll(ScrollScreen::new(
                format!("runs — {project_id}"),
                format_runs_payload(payload),
            )));
            return;
        }
        let active = ["running", "stopping", "stop_unconfirmed"];
        let items: Vec<SelectItem<Value>> = runs
            .iter()
            .map(|run| {
                let script = run.get("script").cloned().unwrap_or(Value::Null);
                let script_name = tui_support::jstr(script.get("name")).unwrap_or_else(|| "?".into());
                let result = tui_support::jstr(run.get("result")).unwrap_or_else(|| "unknown".into());
                let run_id = tui_support::jstr(run.get("run_id")).unwrap_or_else(|| "?".into());
                let repo_root = run
                    .get("repo")
                    .and_then(|r| tui_support::jstr(r.get("root")))
                    .unwrap_or_else(|| "?".into());
                let pane = tui_support::jstr(run.get("pane_id")).unwrap_or_else(|| "?".into());
                let started = tui_support::jstr(run.get("started_at")).unwrap_or_else(|| "?".into());
                let exit = tui_support::fmt_value(run.get("exit_code"));
                let trigger_kind = run
                    .get("trigger")
                    .and_then(|t| tui_support::jstr(t.get("kind")))
                    .unwrap_or_else(|| "manual".into());
                let detail = format!(
                    "repo: {repo_root}\npane: {pane} · started {started}\nexit: {exit} · trigger: {trigger_kind}"
                );
                let mut item = SelectItem::new(
                    Value::Object((**run).clone()),
                    format!("{run_id} — {script_name} ({result})"),
                    detail,
                );
                if !active.contains(&result.as_str()) {
                    item = item.disabled(Some("not running".to_string()));
                }
                item
            })
            .collect();
        self.open_select(SelectPurpose::PickRun, items, "pick run to stop");
    }

    // --- rendering ------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        // Ready list surfaces own the full frame under tui-visual-v2
        // (their status band carries the notice + hints); every other
        // screen keeps the chromeless canvas + status strip split
        // (tui-visual-v1 §4.5/§5).
        if self.top_console_ready() {
            frame.render_widget(Clear, area);
            self.render_console(frame, area);
        } else {
            // Transient status only — empty keeps the canvas footer
            // as the single persistent footer row.
            let status = format!(
                "{}{}",
                if self.status_left.is_empty() {
                    String::new()
                } else {
                    format!("{}  ", self.status_left)
                },
                self.status_right
            );
            let has_status = !status.is_empty();
            let chunks = ratatui::layout::Layout::vertical([
                ratatui::layout::Constraint::Min(0),
                ratatui::layout::Constraint::Length(if has_status { 1 } else { 0 }),
            ])
            .split(area);
            self.render_screen(frame, chunks[0]);
            if has_status {
                frame.render_widget(
                    ratatui::widgets::Paragraph::new(clip(&status, chunks[1].width as usize))
                        .style(self.theme.muted),
                    chunks[1],
                );
            }
        }
        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
    }

    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        // Ready list surfaces are intercepted by `render` and drawn as
        // the v2 console; this path covers expanded views and
        // loading/error states.
        let theme = self.theme.clone();
        let width = area.width as usize;
        let height = area.height as usize;
        let mut overlay_hits: Vec<(HitId, Rect)> = Vec::new();
        match self.top_mut() {
            // Ready list surfaces render via `render_console`; only
            // the loading/error states reach this match arm.
            Screen::ProjectList(s) => {
                let lines = loading_error_lines(
                    s.phase,
                    "loading projects…",
                    "failed to load projects",
                    &s.error_text,
                    width,
                    height,
                    "R — retry · Esc — close",
                    &theme,
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::ProjectDetail(s) => {
                if s.phase != Phase::Ready {
                    let (loading, title) = if s.phase == Phase::Missing {
                        (
                            "loading project…",
                            format!("project not found: {}", s.project_id),
                        )
                    } else if s.phase == Phase::Loading {
                        ("loading project…", String::new())
                    } else {
                        ("", "failed to load project".to_string())
                    };
                    let mut lines = loading_error_lines(
                        s.phase,
                        loading,
                        &title,
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — back",
                        &theme,
                    );
                    if s.phase == Phase::Missing {
                        lines.insert(
                            1,
                            Line::from(Span::styled(
                                "it may have been removed — go back and refresh",
                                theme.muted,
                            )),
                        );
                    }
                    frame.render_widget(Paragraph::new(lines), area);
                    return;
                }
                // Chromeless expanded canvas (tui-visual-v1 §5):
                // project header, action `button()` chips, wrapped
                // body, position footer.
                let title = s
                    .project
                    .as_ref()
                    .map(|p| p.title.clone())
                    .unwrap_or_else(|| s.project_id.clone());
                let mut y = area.y;
                if area.height > 0 {
                    let header = Line::from(vec![
                        Span::styled(" project ".to_string(), theme.primary),
                        Span::styled(
                            ellipsize(&sanitize_display(&title), area.width as usize),
                            theme.foreground.add_modifier(Modifier::BOLD),
                        ),
                    ]);
                    frame.render_widget(Paragraph::new(header), Rect::new(area.x, y, area.width, 1));
                    y += 1;
                }
                // Action chips inside the expanded overlay
                // (tui-surfaces/v2 §3): direct operations on the
                // selected project, mirroring the GUI detail pane.
                if area.y + area.height > y {
                    let chip_area = Rect::new(area.x, y, area.width, 1);
                    let chips: Vec<(HitId, &'static str, bool)> = vec![
                        (HIT_DETAIL_EDIT, "edit", true),
                        (HIT_DETAIL_PIN, "pin", true),
                        (HIT_DETAIL_ARCHIVE, "archive", true),
                        (HIT_DETAIL_ADD_REPO, "+repo", true),
                        (HIT_DETAIL_REMOVE_REPO, "-repo", true),
                        (HIT_DETAIL_SCRIPTS, "scripts", true),
                        (HIT_DETAIL_SETTINGS, "settings", true),
                        (HIT_DETAIL_RELOAD, "reload", true),
                    ];
                    let (line, rects) = chip_row(&chips, chip_area, &theme);
                    frame.render_widget(Paragraph::new(line), chip_area);
                    overlay_hits.extend(rects);
                    y += 1;
                }
                let body_area = Rect::new(area.x, y, area.width, area.y + area.height - y);
                let width = body_area.width as usize;
                let height = body_area.height as usize;
                let body_lines = project_detail_body(s);
                let wrapped = wrap_all(&body_lines, width.saturating_sub(2).max(1));
                let max_scroll = wrapped.len().saturating_sub(height.saturating_sub(1));
                s.scroll = s.scroll.min(max_scroll);
                let view: Vec<String> = wrapped
                    .iter()
                    .skip(s.scroll)
                    .take(height.saturating_sub(1))
                    .cloned()
                    .collect();
                let mut lines: Vec<Line> = Vec::new();
                for v in view.iter() {
                    lines.push(Line::from(Span::styled(
                        clip(v, width),
                        theme.foreground,
                    )));
                }
                while lines.len() + 1 < height {
                    lines.push(Line::from(""));
                }
                let pos = if wrapped.is_empty() {
                    "0/0".to_string()
                } else {
                    format!("{}/{}", s.scroll + 1, wrapped.len())
                };
                lines.push(Line::from(Span::styled(
                    clip(&pos, width),
                    theme.muted,
                )));
                lines.truncate(height);
                frame.render_widget(Paragraph::new(lines), body_area);
            }
            Screen::Settings(s) => {
                let loading = if s.phase == Phase::Loading {
                    format!("loading settings for {}…", s.project_id)
                } else {
                    "failed to load settings".to_string()
                };
                let lines = loading_error_lines(
                    s.phase,
                    &loading,
                    "failed to load settings",
                    &s.error_text,
                    width,
                    height,
                    "",
                    &theme,
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Scripts(s) => {
                let loading = if s.phase == Phase::Loading {
                    format!("loading scripts for {}…", s.project_id)
                } else {
                    "failed to load scripts".to_string()
                };
                let lines = loading_error_lines(
                    s.phase,
                    &loading,
                    "failed to load scripts",
                    &s.error_text,
                    width,
                    height,
                    "",
                    &theme,
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::Scroll(s) => {
                // Chromeless scroll canvas (tui-visual-v1 §5).
                let lines = render_scroll_body(
                    &s.title,
                    &s.lines,
                    &mut s.scroll,
                    width,
                    height,
                    "esc back",
                    &theme,
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
        }
        for (id, r) in overlay_hits {
            self.hits.push(id, r);
        }
    }


    fn render_modal(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        match self.modal.take() {
            Some(Modal::Prompt {
                kind,
                draft,
                placeholder,
                label,
            }) => {
                tui_support::render_prompt_box(frame, area, &label, &draft, &placeholder, &theme);
                self.modal = Some(Modal::Prompt {
                    kind,
                    draft,
                    placeholder,
                    label,
                });
            }
            Some(Modal::Select(sel)) => {
                let mut sel = sel;
                // Raised dialog chrome (tui-visual-v1 §4.2/§4.3): the
                // themed SelectList fills the inner rect.
                let want = sel.list.filtered_len()
                    + usize::from(sel.list.filter_line_visible())
                    + 2;
                let list_h = want.clamp(6, 18).min(area.height.saturating_sub(8) as usize);
                // header + blank + list + 2 borders.
                let h = (list_h as u16 + 4).min(area.height).max(4);
                let rect = shell::dialog_rect(area, shell::DialogWidth::Large, h);
                frame.render_widget(Clear, rect);
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_style(theme.border)
                    .style(theme.raised);
                let inner = Rect::new(
                    rect.x + 1,
                    rect.y + 1,
                    rect.width.saturating_sub(2),
                    rect.height.saturating_sub(2),
                );
                let list_h = inner.height.saturating_sub(2) as usize;
                let (lines, scroll_top, chrome, item_rows) =
                    sel.list.render_panel(&theme, inner.width as usize, list_h);
                let mut all: Vec<Line<'static>> = vec![
                    dialog_header(&sel.title, "esc", &theme, inner.width),
                    Line::from(""),
                ];
                all.extend(lines);
                frame.render_widget(Paragraph::new(all).block(block), rect);
                // Hit regions: one per visible item row, offset by the
                // header + blank rows inside the dialog.
                for i in 0..item_rows {
                    let pos = scroll_top + i;
                    self.hits.push(
                        HIT_SELECT_BASE + pos as HitId,
                        Rect::new(
                            inner.x,
                            inner.y + 2 + chrome as u16 + i as u16,
                            inner.width,
                            1,
                        ),
                    );
                }
                self.modal = Some(Modal::Select(sel));
            }
            Some(Modal::Confirm(c)) => {
                let (yes, no) = tui_support::render_confirm_box(
                    frame,
                    area,
                    &c.title,
                    &c.target_lines,
                    &c.consequence,
                    c.danger,
                    &c.confirm_label,
                    &c.cancel_label,
                    c.focus_confirm,
                    &theme,
                );
                self.hits.push(HIT_CONFIRM_YES, yes);
                self.hits.push(HIT_CONFIRM_NO, no);
                self.modal = Some(Modal::Confirm(c));
            }
            None => {}
        }
    }

    // --- console / mouse (tui-surfaces/v2) ---------------------------------------

    /// Whether the top screen is a list surface in its ready state —
    /// those render as the v2 console.
    fn top_console_ready(&self) -> bool {
        match self.top() {
            Screen::ProjectList(s) => s.phase == Phase::Ready,
            Screen::Settings(s) => s.phase == Phase::Ready,
            Screen::Scripts(s) => s.phase == Phase::Ready,
            _ => false,
        }
    }

    /// §3.4.1 wide detail pane: the selected project's repositories —
    /// basename primary, root path muted. The list payload carries no
    /// per-repo script state, so the pane shows names + paths only
    /// (script state lives in the project detail canvas).
    fn render_project_repo_pane(&self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Screen::ProjectList(s) = self.top() else {
            return;
        };
        let Some(sel) = s.list.selected() else {
            return;
        };
        let p = &sel.value;
        let title = if p.title.is_empty() {
            p.id.clone()
        } else {
            p.title.clone()
        };
        let w = area.width as usize;
        let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
            Span::styled(" repos ".to_string(), theme.primary),
            Span::styled(
                ellipsize(&sanitize_display(&title), w.saturating_sub(8)),
                theme.foreground.add_modifier(Modifier::BOLD),
            ),
        ])];
        if p.repos.is_empty() {
            lines.push(Line::from(Span::styled(
                "  no repositories".to_string(),
                theme.muted,
            )));
        }
        for repo in &p.repos {
            let name = repo
                .root
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(repo.root.as_str());
            let name = if name.is_empty() {
                repo.root.as_str()
            } else {
                name
            };
            let path_budget = w.saturating_sub(4 + name.len() + 2).max(8);
            lines.push(Line::from(vec![
                Span::styled("  ".to_string(), theme.muted),
                Span::styled(sanitize_display(name), theme.foreground),
                Span::styled(
                    format!("  {}", ellipsize(&sanitize_display(&repo.root), path_budget)),
                    theme.muted,
                ),
            ]));
        }
        frame.render_widget(
            Paragraph::new(lines).scroll((0, 0)),
            area,
        );
    }

    /// The v2 console for the three list surfaces (tui-visual-v2
    /// §2.1/§3.4): four bands — context strip with surface identity,
    /// counts, and right-aligned surface actions shedding
    /// right-to-left; scope strip with the `/` filter field, committed
    /// filter, or the selected item's summary; body rows via
    /// `SelectList::render_rows` (project rows carry pinned/active/
    /// archived group headers per §3.4.1); status strip with
    /// boundary-safe hints, transient notice, and scroll position.
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let width = bands.context.width;

        // --- context strip: identity + surface actions -----------------
        let (left, actions, ctx_hits): (Vec<Span<'static>>, Vec<RowAction>, Vec<HitId>) =
            match self.top() {
                Screen::ProjectList(s) => {
                    let mut left = vec![Span::styled(
                        format!(" projects — {} ", s.list.filtered_len()),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )];
                    if s.include_archived {
                        left.push(Span::styled(" archived:on ", theme.muted));
                    }
                    (
                        left,
                        vec![
                            RowAction::secondary("register", true),
                            RowAction::secondary("discover", true),
                            RowAction::secondary(
                                &format!(
                                    "archived{}",
                                    if s.include_archived { " ✓" } else { "" }
                                ),
                                true,
                            ),
                            RowAction::secondary("refresh", true),
                        ],
                        vec![
                            HIT_REGISTER,
                            HIT_DISCOVER,
                            HIT_ARCHIVED,
                            HIT_REFRESH,
                        ],
                    )
                }
                Screen::Settings(s) => (
                    vec![Span::styled(
                        format!(" settings — {} ", s.project_id),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )],
                    Vec::new(),
                    Vec::new(),
                ),
                Screen::Scripts(s) => {
                    let mut left = vec![Span::styled(
                        format!(" scripts — {} ", s.project_id),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )];
                    if let Some(root) = &s.repo_root {
                        left.push(Span::styled(
                            format!(" @ {} ", ellipsize(root, 30)),
                            theme.muted,
                        ));
                    }
                    // §3.4.4: a source shared by every script is stated
                    // once here, not repeated per row.
                    let shared = shared_script_source(s.list.items());
                    if let Some(src) = shared {
                        left.push(Span::styled(format!(" src {src} "), theme.muted));
                    }
                    (
                        left,
                        vec![
                            RowAction::secondary("run", true),
                            RowAction::secondary("runs", true),
                            RowAction::secondary("refresh", true),
                        ],
                        vec![HIT_SCRIPTS_RUN, HIT_SCRIPTS_RUNS, HIT_REFRESH],
                    )
                }
                _ => unreachable!(),
            };
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits.iter()) {
            self.hits.push(
                *id,
                Rect::new(bands.context.x + x, bands.context.y, *w, 1),
            );
        }

        // --- scope strip: filter field / committed filter / summary ----
        let scope_line = match self.top() {
            Screen::ProjectList(s) => tui_support::scope_strip_line(&s.list, &theme),
            Screen::Settings(s) => tui_support::scope_strip_line(&s.list, &theme),
            Screen::Scripts(s) => tui_support::scope_strip_line(&s.list, &theme),
            _ => None,
        };
        // Fall back to the selected-item summary when no filter state.
        // §3.4: no selected-item echo — the scope band carries
        // transient status when no filter state is active.
        let scope_line = scope_line.unwrap_or_else(|| {
            let status = format!(
                "{}{}",
                if self.status_left.is_empty() {
                    String::new()
                } else {
                    format!("{}  ", self.status_left)
                },
                self.status_right
            );
            let status = sanitize_display(&status);
            Line::from(Span::styled(
                format!(" {}", clip(&status, width as usize - 1)),
                theme.muted,
            ))
        });
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: grouped list rows ------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        // §3.4.1: at wide width the registry console shows the selected
        // project's repositories in an adjacent detail pane; narrower
        // widths keep the single stacked list (`enter` drills in).
        let panes = match self.top() {
            Screen::ProjectList(_) if WidthMode::for_width(body.width).master_detail() => {
                master_detail(body, (body.width as f64 * 0.45) as u16)
            }
            _ => None,
        };
        let (list_body, detail_pane) = match panes {
            Some((l, d)) => (l, Some(d)),
            None => (body, None),
        };
        let (lines, item_hits, scroll_pos) = match self.top_mut() {
            Screen::ProjectList(s) => {
                let (ls, hits, _top) = s.list.render_rows(
                    list_body.width,
                    body_h,
                    &theme,
                    |p: &Project| {
                        Some(
                            match project_group_rank(p) {
                                0 => "pinned",
                                2 => "archived",
                                _ => "active",
                            }
                            .to_string(),
                        )
                    },
                    project_list_row,
                );
                (
                    ls,
                    hits,
                    (s.list.filtered_position(), s.list.filtered_len()),
                )
            }
            Screen::Settings(s) => {
                let (ls, hits, _top) = s.list.render_rows(
                    body.width,
                    body_h,
                    &theme,
                    |_| None,
                    settings_list_row,
                );
                (
                    ls,
                    hits,
                    (s.list.filtered_position(), s.list.filtered_len()),
                )
            }
            Screen::Scripts(s) => {
                let show_source = shared_script_source(s.list.items()).is_none();
                let (ls, hits, _top) = s.list.render_rows(
                    body.width,
                    body_h,
                    &theme,
                    |_| None,
                    |item, is_sel, t| script_list_row(item, is_sel, t, show_source),
                );
                (
                    ls,
                    hits,
                    (s.list.filtered_position(), s.list.filtered_len()),
                )
            }
            _ => unreachable!(),
        };
        frame.render_widget(Paragraph::new(lines), list_body);
        for (pos, ly) in item_hits {
            self.hits.push(
                HIT_ITEM_BASE + pos as HitId,
                Rect::new(list_body.x, list_body.y + ly as u16, list_body.width, 1),
            );
        }
        if let Some(pane) = detail_pane {
            self.render_project_repo_pane(frame, pane);
        }

        // --- status strip: notice + hints + scroll position ------------
        let status = format!(
            "{}{}",
            if self.status_left.is_empty() {
                String::new()
            } else {
                format!("{}  ", self.status_left)
            },
            self.status_right
        );
        let status = sanitize_display(&status);
        let hint_src = match self.top() {
            Screen::ProjectList(_) => {
                "enter open · / filter · j/k move · n register · d discover · a archived · r refresh · esc/q quit"
            }
            Screen::Settings(_) => {
                "enter edit · / filter · j/k move · esc back"
            }
            Screen::Scripts(_) => {
                "enter detail · x run · R runs · / filter · j/k move · esc back"
            }
            _ => "",
        };
        let hint_src = if status.is_empty() {
            hint_src.to_string()
        } else {
            format!("{} · {}", status, hint_src)
        };
        let pos = if scroll_pos.1 > body_h {
            format!(" {}/{} ", scroll_pos.0 + 1, scroll_pos.1)
        } else {
            String::new()
        };
        let hint_budget = (bands.status.width as usize).saturating_sub(pos.len() + 1);
        let fitted = fit_console_hint_text(&hint_src, hint_budget.max(10) as u16);
        let mut fspans = vec![Span::styled(format!(" {}", fitted), theme.muted)];
        if !pos.is_empty() {
            let used: usize = fspans
                .iter()
                .map(|s| unicode_width::UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            let gap = (bands.status.width as usize).saturating_sub(used + pos.len());
            fspans.push(Span::raw(" ".repeat(gap)));
            fspans.push(Span::styled(pos, theme.muted));
        }
        frame.render_widget(Paragraph::new(Line::from(fspans)), bands.status);
    }


    /// Wheel-style cursor move on the top panel screen's list.
    fn nudge_top_list(&mut self, delta: isize) {
        match self.top_mut() {
            Screen::ProjectList(s) => s.list.nudge_clamped(delta),
            Screen::Settings(s) => s.list.nudge_clamped(delta),
            Screen::Scripts(s) => s.list.nudge_clamped(delta),
            _ => {}
        }
    }

    /// Move the top panel screen's list cursor to a filtered position.
    fn set_cursor_filtered(&mut self, pos: usize) {
        match self.top_mut() {
            Screen::ProjectList(s) => s.list.set_cursor_filtered(pos),
            Screen::Settings(s) => s.list.set_cursor_filtered(pos),
            Screen::Scripts(s) => s.list.set_cursor_filtered(pos),
            _ => {}
        }
    }

    /// v2 mouse dispatch (tui-surfaces/v2 §5): hit regions recorded
    /// during render route clicks to the same actions as keys.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.task.is_some() {
            return;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match self.top_mut() {
                    Screen::ProjectDetail(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                    }
                    Screen::Scroll(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                    }
                    _ => self.nudge_top_list(delta),
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.modal.is_some() {
                    self.handle_modal_mouse(mouse.column, mouse.row);
                    return;
                }
                let Some(id) = self.hits.hit(mouse.column, mouse.row) else {
                    return;
                };
                self.dispatch_hit(id);
            }
            _ => {}
        }
    }

    /// Route a console/detail hit id to the same action a key press
    /// would produce.
    fn dispatch_hit(&mut self, id: HitId) {
        match id {
            HIT_REGISTER => self.apply_key_act(KeyAct::RegisterFlow),
            HIT_DISCOVER => self.apply_key_act(KeyAct::DiscoverFlow),
            HIT_ARCHIVED => self.apply_key_act(KeyAct::ToggleArchived),
            HIT_REFRESH => self.refresh_top_list(),
            HIT_DETAIL_EDIT => self.apply_key_act(KeyAct::EditTitle),
            HIT_DETAIL_PIN => self.apply_key_act(KeyAct::TogglePin),
            HIT_DETAIL_ARCHIVE => self.apply_key_act(KeyAct::ToggleArchive),
            HIT_DETAIL_ADD_REPO => self.apply_key_act(KeyAct::AddRepo),
            HIT_DETAIL_REMOVE_REPO => self.apply_key_act(KeyAct::RemoveRepo),
            HIT_DETAIL_SCRIPTS => self.apply_key_act(KeyAct::PushScripts),
            HIT_DETAIL_SETTINGS => self.apply_key_act(KeyAct::PushSettings),
            HIT_DETAIL_RELOAD => self.refresh_detail(),
            HIT_SCRIPTS_RUN => self.apply_key_act(KeyAct::ScriptsRun),
            HIT_SCRIPTS_RUNS => self.apply_key_act(KeyAct::ScriptsRuns),
            id if (HIT_ITEM_BASE..HIT_ITEM_BASE + 1000).contains(&id) => {
                let pos = (id - HIT_ITEM_BASE) as usize;
                self.set_cursor_filtered(pos);
            }
            _ => {}
        }
    }

    /// Reload the top list surface (console `refresh` chip).
    fn refresh_top_list(&mut self) {
        // Console `refresh` action: reload whichever list surface is
        // on top (registry / settings / scripts).
        let mut soft = false;
        match self.stack.last_mut() {
            Some(Screen::ProjectList(s)) => {
                s.phase = Phase::Loading;
                let args = s.list_args();
                self.start_task(
                    TaskKind::ProjectListLoad,
                    "list",
                    TaskJob::Cli(args),
                    TaskDone::ScreenLoad,
                );
                return;
            }
            Some(Screen::Settings(s)) => {
                s.phase = Phase::Loading;
                soft = true;
            }
            Some(Screen::Scripts(s)) => {
                s.phase = Phase::Loading;
                soft = true;
            }
            _ => {}
        }
        if soft {
            self.reload_top(TaskDone::ScreenLoad);
        }
    }

    /// Reload the project detail (detail overlay `reload` chip).
    fn refresh_detail(&mut self) {
        let Some(Screen::ProjectDetail(s)) = self.stack.last_mut() else {
            return;
        };
        let id = s.project_id.clone();
        s.phase = Phase::Loading;
        s.scroll = 0;
        self.start_task(
            TaskKind::ProjectDetailLoad,
            "show",
            TaskJob::DetailLoad(id),
            TaskDone::ScreenLoad,
        );
    }

    /// Click routing for modal overlays: Select rows and Confirm
    /// buttons share the keyboard accept path.
    fn handle_modal_mouse(&mut self, col: u16, row: u16) {
        let Some(id) = self.hits.hit(col, row) else {
            return;
        };
        match id {
            HIT_CONFIRM_YES => {
                if let Some(Modal::Confirm(c)) = self.modal.take() {
                    self.confirm_accepted(c.action);
                }
            }
            HIT_CONFIRM_NO => {
                if let Some(Modal::Confirm(c)) = self.modal.take() {
                    if let Some(CancelAct::ReloadTop) = c.on_cancel {
                        self.reload_top(TaskDone::ScreenLoad);
                    }
                }
            }
            id if (HIT_SELECT_BASE..HIT_SELECT_BASE + 1000).contains(&id) => {
                let pos = (id - HIT_SELECT_BASE) as usize;
                if let Some(Modal::Select(sel)) = self.modal.take() {
                    let purpose = sel.purpose.clone();
                    if let Some(item) = sel.list.item_at_filtered(pos) {
                        let value = item.value.clone();
                        self.modal = None;
                        self.resolve_select(purpose, value);
                    } else {
                        self.modal = Some(Modal::Select(sel));
                    }
                }
            }
            _ => {}
        }
    }

    // --- key handling ----------------------------------------------------------------

    fn handle_key(&mut self, ev: &KeyEvent) {
        if ev.kind != KeyEventKind::Press {
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(ev);
            return;
        }
        if self.task.is_some() {
            // Esc cancels the running op cooperatively.
            if matches!(ev.code, KeyCode::Esc) {
                self.cancel_task();
            }
            return;
        }
        self.handle_screen_key(ev);
    }

    fn handle_screen_key(&mut self, ev: &KeyEvent) {
        // Move the top screen out of the stack so the per-screen handler
        // can mutate it while `self` stays usable for the actions the
        // key press produces.
        let Some(mut screen) = self.stack.pop() else {
            return;
        };
        let act = screen_key_action(&mut screen, ev);
        self.stack.push(screen);
        self.apply_key_act(act);
    }

    fn apply_key_act(&mut self, act: KeyAct) {
        match act {
            KeyAct::None => {}
            KeyAct::Quit => self.quit = true,
            KeyAct::Pop => self.pop(),
            KeyAct::Start { kind, label, job, done } => {
                self.start_task(kind, label, job, done)
            }
            KeyAct::OpenProject(id) => {
                self.push(Screen::ProjectDetail(ProjectDetailScreen::new(&id)));
                self.start_task(
                    TaskKind::ProjectDetailLoad,
                    "show",
                    TaskJob::DetailLoad(id),
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::RegisterFlow => self.register_flow(),
            KeyAct::DiscoverFlow => self.discover_flow(),
            KeyAct::ToggleArchived => {
                let Some(Screen::ProjectList(s)) = self.stack.last_mut() else {
                    return;
                };
                s.include_archived = !s.include_archived;
                let now_archived = s.include_archived;
                let args = s.list_args();
                s.phase = Phase::Loading;
                self.set_status_left(if now_archived {
                    "showing archived projects"
                } else {
                    "hiding archived projects"
                });
                self.start_task(
                    TaskKind::ProjectListLoad,
                    "list",
                    TaskJob::Cli(args),
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::EditTitle => self.edit_title_flow(),
            KeyAct::TogglePin => self.toggle_flow(ToggleKind::Pin),
            KeyAct::ToggleArchive => self.toggle_flow(ToggleKind::Archive),
            KeyAct::AddRepo => self.add_repo_flow(),
            KeyAct::RemoveRepo => self.remove_repo_flow(),
            KeyAct::ShowReposDetail => self.show_repos_detail(),
            KeyAct::PushSettings => self.push_settings(),
            KeyAct::PushScripts => self.push_scripts(),
            KeyAct::SettingsEdit(item) => self.settings_edit(item),
            KeyAct::ScriptsRun => self.scripts_run_flow(),
            KeyAct::ScriptsRuns => self.runs_view_flow(),
            KeyAct::OpenScriptDetail(item) => {
                let mut lines = vec![
                    format!("id: {}", item.id),
                    format!("command: {}", item.command),
                    format!("source: {}", item.source),
                ];
                if !item.flags.is_empty() {
                    lines.push(format!("flags: {}", item.flags.join(", ")));
                }
                lines.push(String::new());
                lines.push("x — run (in the scripts view)".to_string());
                self.push(Screen::Scroll(ScrollScreen::new(
                    format!("script {}", item.name),
                    lines,
                )));
            }
        }
    }

    fn settings_edit(&mut self, item: SettingsItem) {
        // The TS view prompts first, then gates at submit — the gate
        // lives in settings_value_submit.
        let current = item.value.clone();
        self.open_prompt(
            PromptKind::SettingsValue {
                key: item.key.clone(),
                current: current.clone(),
            },
            &format!("Value for {} (empty = unset)", item.key),
            "",
            current.as_deref().unwrap_or(""),
        );
    }

    fn handle_modal_key(&mut self, ev: &KeyEvent) {
        match self.modal.take() {
            Some(Modal::Prompt {
                kind,
                mut draft,
                placeholder,
                label,
            }) => {
                match tui_support::prompt_key(ev, &mut draft) {
                    tui_support::PromptKey::Submit => {
                        self.prompt_submit(kind, draft);
                        return;
                    }
                    tui_support::PromptKey::Cancel => return,
                    tui_support::PromptKey::Edited => {}
                }
                self.modal = Some(Modal::Prompt {
                    kind,
                    draft,
                    placeholder,
                    label,
                });
            }
            Some(Modal::Select(mut sel)) => {
                match sel.list.handle_key(ev) {
                    ListKeyResult::Consumed | ListKeyResult::Ignored => {
                        self.modal = Some(Modal::Select(sel));
                    }
                    ListKeyResult::OpenDetail => {
                        let picked = sel.list.selected().map(|i| i.value.clone());
                        match picked {
                            Some(value) => {
                                let purpose = sel.purpose.clone();
                                self.modal = None;
                                self.resolve_select(purpose, value);
                            }
                            None => {
                                self.modal = Some(Modal::Select(sel));
                            }
                        }
                    }
                    ListKeyResult::Cancel => {
                        // Esc/q — dismiss the picker.
                    }
                }
            }
            Some(Modal::Confirm(mut c)) => {
                match tui_support::confirm_key(ev, &mut c.focus_confirm) {
                    tui_support::ConfirmKey::Confirm => {
                        let action = c.action;
                        self.confirm_accepted(action);
                    }
                    tui_support::ConfirmKey::Cancel => {
                        let on_cancel = c.on_cancel;
                        self.modal = None;
                        if let Some(CancelAct::ReloadTop) = on_cancel {
                            self.reload_top(TaskDone::ScreenLoad);
                        }
                    }
                    tui_support::ConfirmKey::Pending => {
                        self.modal = Some(Modal::Confirm(c));
                    }
                }
            }
            None => {}
        }
    }
}

// --- key handling (free fns so `App` methods stay borrowable) --------------------

/// Result of a key press against the top screen; applied by
/// `App::apply_key_act` once the screen is back on the stack.
enum KeyAct {
    None,
    Quit,
    Pop,
    Start {
        kind: TaskKind,
        label: &'static str,
        job: TaskJob,
        done: TaskDone,
    },
    OpenProject(String),
    RegisterFlow,
    DiscoverFlow,
    ToggleArchived,
    EditTitle,
    TogglePin,
    ToggleArchive,
    AddRepo,
    RemoveRepo,
    ShowReposDetail,
    PushSettings,
    PushScripts,
    SettingsEdit(SettingsItem),
    ScriptsRun,
    ScriptsRuns,
    OpenScriptDetail(ScriptItem),
}

#[derive(Clone, Copy)]
enum ToggleKind {
    Pin,
    Archive,
}

fn screen_key_action(s: &mut Screen, ev: &KeyEvent) -> KeyAct {
    match s {
        Screen::ProjectList(l) => project_list_key_action(l, ev),
        Screen::ProjectDetail(d) => project_detail_key_action(d, ev),
        Screen::Settings(st) => settings_key_action(st, ev),
        Screen::Scripts(sc) => scripts_key_action(sc, ev),
        Screen::Scroll(sc) => scroll_screen_key_action(sc, ev),
    }
}

fn project_list_key_action(s: &mut ProjectListScreen, ev: &KeyEvent) -> KeyAct {
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenProject(item.value.id.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Quit,
    }
    if ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return KeyAct::None;
    }
    let KeyCode::Char(c) = ev.code else {
        return KeyAct::None;
    };
    match c {
        'n' => KeyAct::RegisterFlow,
        'd' => KeyAct::DiscoverFlow,
        'a' => KeyAct::ToggleArchived,
        'r' | 'R' => {
            s.phase = Phase::Loading;
            KeyAct::Start {
                kind: TaskKind::ProjectListLoad,
                label: "list",
                job: TaskJob::Cli(s.list_args()),
                done: TaskDone::ScreenLoad,
            }
        }
        _ => KeyAct::None,
    }
}

fn project_detail_key_action(s: &mut ProjectDetailScreen, ev: &KeyEvent) -> KeyAct {
    let plain = !ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if s.phase != Phase::Ready {
        // TS: only r/R reloads while not ready; everything else falls
        // through to the app (esc/q pop).
        if plain {
            if let KeyCode::Char('r' | 'R') = ev.code {
                s.phase = Phase::Loading;
                s.scroll = 0;
                return KeyAct::Start {
                    kind: TaskKind::ProjectDetailLoad,
                    label: "show",
                    job: TaskJob::DetailLoad(s.project_id.clone()),
                    done: TaskDone::ScreenLoad,
                };
            }
        }
        return match ev.code {
            KeyCode::Esc => KeyAct::Pop,
            KeyCode::Char('q') if plain => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    // 'j' is the scripts command — `scroll_key` would swallow it as a
    // scroll-down, so it is handled before the scroll check.
    if plain_char(ev, 'j') {
        return KeyAct::PushScripts;
    }
    // Scroll keys first (TS order), then letter commands.
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if !plain {
        return if ev.code == KeyCode::Esc {
            KeyAct::Pop
        } else {
            KeyAct::None
        };
    }
    match ev.code {
        KeyCode::Char('e') => KeyAct::EditTitle,
        KeyCode::Char('p') => KeyAct::TogglePin,
        KeyCode::Char('c') => KeyAct::ToggleArchive,
        KeyCode::Char('a') => KeyAct::AddRepo,
        KeyCode::Char('r') => KeyAct::RemoveRepo,
        KeyCode::Char('w') => KeyAct::ShowReposDetail,
        KeyCode::Char('s') => KeyAct::PushSettings,
        KeyCode::Char('R') => {
            s.phase = Phase::Loading;
            s.scroll = 0;
            KeyAct::Start {
                kind: TaskKind::ProjectDetailLoad,
                label: "show",
                job: TaskJob::DetailLoad(s.project_id.clone()),
                done: TaskDone::ScreenLoad,
            }
        }
        KeyCode::Esc | KeyCode::Char('q') => KeyAct::Pop,
        _ => KeyAct::None,
    }
}

fn settings_key_action(s: &mut SettingsScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        // TS returns false for every key while loading — the app-level
        // esc/q pop still applies.
        return match ev.code {
            KeyCode::Esc => KeyAct::Pop,
            KeyCode::Char('q') if plain_char(ev, 'q') => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed | ListKeyResult::Ignored => KeyAct::None,
        ListKeyResult::OpenDetail => match s.list.selected() {
            Some(item) => KeyAct::SettingsEdit(item.value.clone()),
            None => KeyAct::None,
        },
        ListKeyResult::Cancel => KeyAct::Pop,
    }
}

fn scripts_key_action(s: &mut ScriptsScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        return match ev.code {
            KeyCode::Esc => KeyAct::Pop,
            KeyCode::Char('q') if plain_char(ev, 'q') => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    // Delegate first so the `/` filter keeps swallowing x/R while typing.
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenScriptDetail(item.value.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Pop,
    }
    if plain_char(ev, 'x') {
        return KeyAct::ScriptsRun;
    }
    if plain_char(ev, 'R') {
        return KeyAct::ScriptsRuns;
    }
    KeyAct::None
}

fn scroll_screen_key_action(s: &mut ScrollScreen, ev: &KeyEvent) -> KeyAct {
    if scroll_key(ev, &mut s.scroll) {
        return KeyAct::None;
    }
    if ev.kind == KeyEventKind::Press && (ev.code == KeyCode::Esc || plain_char(ev, 'q')) {
        return KeyAct::Pop;
    }
    KeyAct::None
}

/// `context` panel: bordered inspector card for the top screen's
/// selection, scrollable via `scroll` (tui-surfaces/v1 §3). Long lines
/// are wrapped so required info is never clipped (§7). Returns the
/// inner content rect.
fn project_detail_body(s: &ProjectDetailScreen) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    if let Some(p) = &s.project {
        lines.push(format!(
            "project {}{}{}",
            p.title,
            if p.pinned { " · pinned" } else { "" },
            if p.archived { " · archived" } else { "" }
        ));
        for l in project_header_lines(p) {
            lines.push(format!("  {l}"));
        }
        lines.push("repos:".to_string());
        if p.repos.is_empty() {
            lines.push("  (none registered)".to_string());
        }
        for r in &p.repos {
            lines.push(format!(
                "  {}{}",
                r.root,
                r.remote.as_ref().map(|rem| format!("  ← {rem}")).unwrap_or_default()
            ));
        }
    }
    if let Some(payload) = &s.repos_payload {
        let repos = as_array_records(payload.get("repos"));
        lines.push("live repo state:".to_string());
        if repos.is_empty() {
            lines.push("  (none)".to_string());
        }
        for repo in repos {
            let wt = repo
                .get("worktrees")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            lines.push(format!(
                "  {} — branch {} · dirty {} · worktrees {}",
                tui_support::fmt_value(repo.get("root")),
                tui_support::fmt_value(repo.get("branch")),
                tui_support::fmt_value(repo.get("dirty")),
                wt
            ));
            if repo.get("worktrees_error").is_some_and(|e| !e.is_null()) {
                let err = repo.get("worktrees_error").and_then(Value::as_object);
                lines.push(format!(
                    "    worktrees unavailable: {}",
                    err.and_then(|e| tui_support::jstr(e.get("reason")))
                        .unwrap_or_else(|| "unknown".to_string())
                ));
            }
        }
        for sk in as_array_records(payload.get("skipped")) {
            lines.push(format!(
                "  skipped {} — {}",
                tui_support::fmt_value(sk.get("root")),
                tui_support::fmt_value(sk.get("reason"))
            ));
        }
    } else if let Some(err) = &s.repos_error {
        lines.push(format!("live repo state: unavailable — {err}"));
    }
    lines.push(String::new());
    lines.push(
        "e edit title · p pin/unpin · c archive · a add repo · r remove repo · w repos+worktrees · s settings · j scripts · R refresh"
            .to_string(),
    );
    lines
}

// --- settings items ------------------------------------------------------------------

/// Registry group rank for §3.4.1 ordering: pinned → active →
/// archived (a pinned-but-archived project still lands in archived).
fn project_group_rank(p: &Project) -> u8 {
    if p.archived {
        2
    } else if p.pinned {
        0
    } else {
        1
    }
}

/// §3.4.1 registry row: title primary (id demoted to muted metadata
/// per §2.2), `N repos`, pinned/archived badges.
fn project_list_row(
    item: &SelectItem<Project>,
    is_sel: bool,
    theme: &Theme,
) -> ListRow {
    let p = &item.value;
    let mut row = ListRow::new(if p.title.is_empty() {
        p.id.as_str()
    } else {
        p.title.as_str()
    });
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    // §3.4.1: pinned/active/archived state lives in the group header —
    // rows do not repeat it, and the title never repeats when it is
    // already the primary. Id + repo count stay as muted metadata.
    row.metadata = format!(
        "{} · {} repo{}",
        p.id,
        p.repos.len(),
        if p.repos.len() == 1 { "" } else { "s" }
    );
    row
}

/// §3.4.3 settings row: key primary, current value muted, disabled
/// rows dimmed with the gate reason discoverable.
fn settings_list_row(
    item: &SelectItem<SettingsItem>,
    is_sel: bool,
    theme: &Theme,
) -> ListRow {
    let mut row = ListRow::new(&item.value.key);
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    row.metadata = item
        .value
        .value
        .clone()
        .unwrap_or_else(|| "(unset)".to_string());
    if item.disabled {
        row.primary_style = Some(theme.disabled);
        if let Some(reason) = &item.disabled_reason {
            row.badges
                .push(Badge::plain(&ellipsize(reason, 28), theme.disabled, 0));
        }
    }
    row
}

/// §3.4.4 scripts row: name primary, bounded command preview muted
/// (full command in detail), source tag only when it varies across
/// the list — a shared source is stated once in the header.
fn script_list_row(
    item: &SelectItem<ScriptItem>,
    is_sel: bool,
    theme: &Theme,
    show_source: bool,
) -> ListRow {
    let s = &item.value;
    let mut row = ListRow::new(&s.name);
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    let command = ellipsize(&s.command, 48);
    row.metadata = if show_source {
        format!("{} · {}", command, s.source)
    } else {
        command
    };
    for flag in &s.flags {
        row.badges.push(Badge::plain(flag, theme.muted, 5));
    }
    row
}

/// §3.4.4: the single script `source` when every item shares it
/// (e.g. all from `t3.json`); `None` when sources vary or are empty.
fn shared_script_source(items: &[SelectItem<ScriptItem>]) -> Option<String> {
    let first = items.first()?.value.source.clone();
    if first.is_empty() || first == "?" {
        return None;
    }
    if items.iter().all(|i| i.value.source == first) {
        Some(first)
    } else {
        None
    }
}

/// Items for the allow-listed keys, disabled when writes are gated.
fn settings_items(
    values: &[(String, String)],
    capability: Option<&CapabilityDoc>,
) -> Vec<SelectItem<SettingsItem>> {
    let mut keys: Vec<String> = SETTINGS_ALLOW_LIST
        .iter()
        .map(|s| s.to_string())
        .collect();
    keys.sort();
    let write_gate = mutation_allowed(capability, "settings set");
    keys.into_iter()
        .map(|key| {
            let value = values
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone());
            let mut item = SelectItem::new(
                SettingsItem {
                    key: key.clone(),
                    value: value.clone(),
                },
                key.clone(),
                match &value {
                    Some(v) => format!("value: {v}"),
                    None => "(unset — registry default applies)".to_string(),
                },
            );
            if !write_gate.allowed {
                item = item.disabled(Some(
                    write_gate
                        .reason
                        .clone()
                        .unwrap_or_else(|| "mutations disabled".to_string()),
                ));
            }
            item
        })
        .collect()
}

fn as_record_map_strings(v: Option<&Value>) -> Vec<(String, String)> {
    v.and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, val)| val.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn as_record_value(v: Option<&Value>) -> Option<&serde_json::Map<String, Value>> {
    v.and_then(Value::as_object)
}

// --- modal renderers ------------------------------------------------------------------

// --- entry points -------------------------------------------------------------------

/// Plain-text fallback for non-TTY stdin (pipes/CI): honest, read-only.
fn render_plain_list() -> i32 {
    match tui_support::cli_or_err(&["list", "--all"]) {
        Ok(payload) => {
            let projects = as_projects(payload.get("projects"));
            if projects.is_empty() {
                println!("projects: registry empty");
            }
            for p in &projects {
                let mut badges: Vec<&str> = Vec::new();
                if p.pinned {
                    badges.push("pinned");
                }
                if p.archived {
                    badges.push("archived");
                }
                let badge_text = if badges.is_empty() {
                    String::new()
                } else {
                    format!("\t{}", badges.join(","))
                };
                println!(
                    "{}\t{}\trepos={}{}",
                    p.id,
                    p.title,
                    p.repos.len(),
                    badge_text
                );
                for r in &p.repos {
                    println!(
                        "\t{}{}",
                        r.root,
                        r.remote.as_ref().map(|rem| format!("\t{rem}")).unwrap_or_default()
                    );
                }
            }
            println!(
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: projects <cmd>"
            );
            0
        }
        Err(err) => {
            eprintln!("projects tui: {}", err.message);
            1
        }
    }
}

fn tui_main() -> i32 {
    let target = tui_support::resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    // Capability document for mutation gating (fail closed on error).
    let capability = match tui_support::cli_or_err(&["capability"]) {
        Ok(payload) => Some(capability_doc(&payload)),
        Err(_) => None,
    };

    let mut app = App::new(target.clone(), capability);
    // Kick the initial list load (include_archived = false).
    app.start_task(
        TaskKind::ProjectListLoad,
        "list",
        TaskJob::Cli(vec!["list".to_string()]),
        TaskDone::ScreenLoad,
    );

    let title = format!(
        "Projects v{PLUGIN_VERSION} — {}",
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("projects tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let mut terminal = match Terminal::new(ratatui::backend::CrosstermBackend::new(
        io::stdout(),
    )) {
        Ok(t) => t,
        Err(e) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("projects tui: {e}");
            return 1;
        }
    };
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::event::EnableMouseCapture
    );
    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|f| app.render(f, f.area()))?;
            app.poll_task();
            if app.quit {
                break;
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => app.handle_key(&key),
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::event::DisableMouseCapture
    );
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
    crossterm::terminal::disable_raw_mode().ok();
    let _ = writeln!(io::stdout(), "{title}");
    let _ = writeln!(io::stdout(), "projects tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("projects tui: {e}");
            1
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let command = args.first().map(|s| s.as_str()).unwrap_or("main");
    match command {
        "open" => tui_support::run_open("main"),
        "main" => tui_main(),
        "help" | "--help" | "-h" => {
            println!(
                "usage: projects tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)"
            );
            0
        }
        other => {
            eprintln!("unknown tui command: {other}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use hoxay_tui::console::render_list_row;
    use hoxay_tui::testkit::row_text;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::Paragraph;
    use ratatui::Terminal;

    use super::*;

    fn project(id: &str, title: &str, pinned: bool, archived: bool) -> Project {
        as_project(&serde_json::json!({
            "id": id,
            "title": title,
            "repos": [{"root": "/r/one", "remote": null, "added_at": "2025-01-01"}],
            "pinned": pinned,
            "archived": archived,
            "created_at": "2025-01-01",
            "updated_at": "2025-01-01",
        }))
        .unwrap()
    }

    fn render_row(row: &ListRow, width: u16) -> String {
        let theme = Theme::for_terminal();
        let line = render_list_row(row, width, &theme).line;
        let backend = TestBackend::new(width, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| f.render_widget(Paragraph::new(vec![line]), f.area()))
            .unwrap();
        row_text(terminal.backend().buffer(), 0, 0, width)
    }

    #[test]
    fn project_row_has_no_redundant_group_badges() {
        let theme = Theme::for_terminal();
        for (pinned, archived) in [(true, false), (false, true), (false, false)] {
            let p = project("hoxay", "hoxay-plugins", pinned, archived);
            let item = SelectItem::new(p, String::new(), String::new());
            let row = project_list_row(&item, false, &theme);
            for width in [40u16, 60, 92, 120] {
                let text = render_row(&row, width);
                assert!(!text.contains("pinned"), "w{width}: {text}");
                if !archived {
                    assert!(!text.contains("archived"), "w{width}: {text}");
                }
                if width >= 92 {
                    assert!(text.contains("1 repo"), "w{width}: {text}");
                }
            }
        }
    }

    #[test]
    fn script_row_shows_source_only_when_it_varies() {
        let theme = Theme::for_terminal();
        let mk = |source: &str| ScriptItem {
            name: "check".to_string(),
            id: "check".to_string(),
            command: "bun run check".to_string(),
            source: source.to_string(),
            flags: vec![],
        };
        let shared = SelectItem::new(mk("t3.json"), String::new(), String::new());
        let text = render_row(&script_list_row(&shared, false, &theme, false), 92);
        assert!(text.contains("bun run check"), "{text}");
        assert!(!text.contains("t3.json"), "shared source hidden: {text}");
        let varied = render_row(&script_list_row(&shared, false, &theme, true), 92);
        assert!(varied.contains("t3.json"), "{varied}");
    }

    #[test]
    fn shared_script_source_detects_uniform_source() {
        let mk = |source: &str| {
            SelectItem::new(
                ScriptItem {
                    name: "s".to_string(),
                    id: "s".to_string(),
                    command: "true".to_string(),
                    source: source.to_string(),
                    flags: vec![],
                },
                String::new(),
                String::new(),
            )
        };
        assert_eq!(
            shared_script_source(&[mk("t3.json"), mk("t3.json")]),
            Some("t3.json".to_string())
        );
        assert_eq!(shared_script_source(&[mk("t3.json"), mk("cli")]), None);
        assert_eq!(shared_script_source(&[]), None);
    }
}
