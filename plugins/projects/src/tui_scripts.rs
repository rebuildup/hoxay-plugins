//! rebuildup.projects SCRIPTS interactive TUI — `herdr-plugins.tui/v1`
//! (ADR-0031/0032/0033, contract docs/contracts/tui-v1.md, issue #241;
//! native Rust port of `tui-scripts.ts` + `tui-scripts-views.ts`).
//!
//! Dedicated script-first surface alongside the registry browser
//! (`tui`/`main`). Two entry modes, both argv-only (no shell):
//!
//!   `projects tui-scripts open`  `open-scripts` action helper: pins
//!                                the origin context and calls
//!                                `plugin.pane.open` (placement
//!                                "tab"), then exits.
//!   `projects tui-scripts main`  pane entrypoint
//!                                (`[[panes]] id="scripts"`): the
//!                                interactive scripts browser.
//!
//! `main` accepts an optional positional `<project|repo>` used ONLY by
//! the non-TTY fallback (plain `scripts list` output) — a GUI-less
//! path for dev-server repos that never opens the alternate screen.
//!
//! Every read/mutation runs the CLI core IN-PROCESS via
//! `cli::run_args` (same argv → same payload/failure, no self-respawn).
//! The surface accepts BOTH registered project ids and bare repo
//! paths; `scripts run` still requires a project — unregistered repos
//! get an honest disabled reason, never a fabricated target.
//!
//! Safety contract (same rules as the registry TUI, tui-v1 §5):
//! - read-only open: `list --all` and `scripts list` are pure reads;
//!   `scripts results`/`logs` run only on explicit user keys because
//!   they lazily reconcile run records — never implicitly on open.
//! - explicit target: every mutation names project id + script + repo
//!   (+ run id for stop); the UI pane id is never a target.
//! - stale generation: `scripts stop` re-validates pane ownership in
//!   the CLI (`stale_pane` outcomes); a vanished project surfaces the
//!   CLI's `project_not_found`, never a silent retarget.
//! - mutation gating: `mutation_allowed` against the `capability`
//!   document; `scripts run`/`scripts stop` only.
//! - irreversible confirmation: run and stop show exact target +
//!   consequence; Esc cancels.
//! - honest states: `running`/`stopping`/`stop_unconfirmed`/`unknown`
//!   render verbatim with a note that the durable scrollback marker
//!   may finalize the result on the next read — nothing is invented.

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
use serde_json::{Map, Value};

use hoxay_tui::console::{
    console_bands, context_strip, fit_hint_text as fit_console_hint_text, resize_hint, Badge,
    ListRow, RowAction,
};
use hoxay_tui::elements::{dialog_header, HitId, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize, pad_start};
use hoxay_tui::theme::Theme;

use crate::cli;
use crate::state::Project;
use crate::tui_support::{
    self, as_array_records, as_projects, capability_doc, chip_row, scope_strip_line,
    format_scripts_payload, format_target_label, mutation_allowed, path_resolve,
    plain_char, wrap_all, CapabilityDoc, PinnedTarget, Phase, SelectItem,
    SelectList, ListKeyResult,
};

const PLUGIN_VERSION: &str = "0.4.0";
const ENTRYPOINT: &str = "scripts";
const LOG_VIEW_MAX_LINES: usize = 4000;

// --- v2 console hit ids (tui-surfaces/v2, ADR-0039) ----------------------

/// Console chips use ids 1..; list rows use `HIT_ITEM_BASE + filtered
/// position`; overlay chips use 10..; modal regions use 200+.
const HIT_TARGET_REFRESH: HitId = 1;
const HIT_SCRIPTS_RUN: HitId = 2;
const HIT_SCRIPTS_RUNS: HitId = 3;
const HIT_SCRIPTS_REFRESH: HitId = 4;
const HIT_RUNS_REFRESH: HitId = 5;
const HIT_RUN_DETAIL_STOP: HitId = 10;
const HIT_RUN_DETAIL_LOGS: HitId = 11;
const HIT_RUN_DETAIL_REFRESH: HitId = 12;
const HIT_ITEM_BASE: HitId = 100;
const HIT_CONFIRM_YES: HitId = 200;
const HIT_CONFIRM_NO: HitId = 201;
const HIT_SELECT_BASE: HitId = 300;


// --- small local helpers (ports of the TS file-local fns) ------------------------

fn jstr(v: Option<&Value>) -> Option<String> {
    tui_support::jstr(v)
}

/// `str()` in the TS views: non-empty string or null.
fn cell(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "—".to_string(),
        Some(Value::String(s)) => {
            if s.is_empty() {
                "—".to_string()
            } else {
                s.clone()
            }
        }
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(other) => other.to_string(),
    }
}

fn as_map(v: Option<&Value>) -> Option<&Map<String, Value>> {
    v.and_then(Value::as_object)
}

fn run_is_active(run: &Map<String, Value>) -> bool {
    matches!(
        jstr(run.get("result")).as_deref(),
        Some("running" | "stopping" | "stop_unconfirmed")
    )
}

fn run_id_of(run: &Map<String, Value>) -> Option<String> {
    jstr(run.get("run_id"))
}

// --- screens ------------------------------------------------------------------------

#[derive(Clone)]
enum TargetChoice {
    Project(Project),
    RepoPath,
    AllRuns,
}

struct TargetScreen {
    list: SelectList<TargetChoice>,
    phase: Phase,
    error_text: String,
}

impl TargetScreen {
    fn new() -> Self {
        TargetScreen {
            list: SelectList::new(
                "no projects registered — use 'repo path…' for an unregistered repo",
            ),
            phase: Phase::Loading,
            error_text: String::new(),
        }
    }
}

/// What the scripts surface operates on (port of `ScriptTarget`).
#[derive(Clone)]
struct ScriptTarget {
    /// Positional for `scripts list` (project id OR repo path).
    list_arg: String,
    /// Pinned member repo for `--repo`.
    repo_root: Option<String>,
    /// Registered project id when known up-front.
    project_id: Option<String>,
    /// Human label for status lines and confirm dialogs.
    label: String,
}

/// Run-record filter for the results view (client-side repo narrowing).
#[derive(Clone)]
struct RunFilter {
    project_id: Option<String>,
    repo_root: Option<String>,
    label: String,
}

#[derive(Clone)]
struct ScriptItem {
    name: String,
    id: String,
    command: String,
    source: String,
    flags: Vec<String>,
}

fn script_item_from(raw: &Map<String, Value>) -> ScriptItem {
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
        name: jstr(raw.get("name")).unwrap_or_else(|| "?".to_string()),
        id: jstr(raw.get("id")).unwrap_or_else(|| "?".to_string()),
        command: jstr(raw.get("command")).unwrap_or_default(),
        source: jstr(raw.get("source")).unwrap_or_else(|| "?".to_string()),
        flags,
    }
}

struct ScriptListScreen {
    target: ScriptTarget,
    list: SelectList<ScriptItem>,
    phase: Phase,
    error_text: String,
    /// `repo_root` from the last `scripts list` payload.
    repo_root: Option<String>,
    /// `project_id` resolved from the payload (repo-path targets).
    resolved_project_id: Option<String>,
}

impl ScriptListScreen {
    fn new(target: ScriptTarget) -> Self {
        ScriptListScreen {
            target,
            list: SelectList::new("no scripts resolved for this target"),
            phase: Phase::Loading,
            error_text: String::new(),
            repo_root: None,
            resolved_project_id: None,
        }
    }

    fn list_args(&self) -> Vec<String> {
        let mut args = vec![
            "scripts".to_string(),
            "list".to_string(),
            self.target.list_arg.clone(),
        ];
        if let Some(root) = &self.target.repo_root {
            args.push("--repo".to_string());
            args.push(root.clone());
        }
        args
    }

    fn run_filter(&self) -> RunFilter {
        RunFilter {
            project_id: self.resolved_project_id.clone(),
            repo_root: self.repo_root.clone(),
            label: self.target.label.clone(),
        }
    }
}

struct RunsScreen {
    filter: RunFilter,
    list: SelectList<Value>,
    phase: Phase,
    error_text: String,
}

impl RunsScreen {
    fn new(filter: RunFilter) -> Self {
        RunsScreen {
            filter,
            list: SelectList::new("no runs recorded"),
            phase: Phase::Loading,
            error_text: String::new(),
        }
    }

    fn results_args(&self) -> Vec<String> {
        let mut args = vec!["scripts".to_string(), "results".to_string()];
        if let Some(pid) = &self.filter.project_id {
            args.push(pid.clone());
        }
        args
    }
}

/// Scrollable read-only text (PagedTextView port): title + rule,
/// wrapped body, right-aligned position footer.
struct PagedScreen {
    title: String,
    lines: Vec<String>,
    scroll: usize,
}

impl PagedScreen {
    fn new(title: String, lines: Vec<String>) -> Self {
        PagedScreen {
            title,
            lines,
            scroll: 0,
        }
    }
}

/// One run record: paged detail plus `s` stop / `l` logs / `r` refresh
/// (ScriptRunView port).
struct RunDetailScreen {
    title: String,
    lines: Vec<String>,
    scroll: usize,
    run: Map<String, Value>,
}

impl RunDetailScreen {
    fn new(run: &Map<String, Value>) -> Self {
        let run_id = run_id_of(run).unwrap_or_else(|| "?".to_string());
        RunDetailScreen {
            title: format!("run {run_id}"),
            lines: run_detail_lines(run),
            scroll: 0,
            run: run.clone(),
        }
    }

    fn refresh_content(&mut self) {
        let run_id = run_id_of(&self.run).unwrap_or_else(|| "?".to_string());
        self.title = format!("run {run_id}");
        self.lines = run_detail_lines(&self.run);
        self.scroll = 0;
    }
}

enum Screen {
    Target(TargetScreen),
    ScriptList(ScriptListScreen),
    Runs(RunsScreen),
    Paged(PagedScreen),
    RunDetail(RunDetailScreen),
}

// --- tasks ---------------------------------------------------------------------------

/// What a finished CLI task should do with its payload.
#[derive(Clone)]
enum TaskDone {
    /// Route the payload to the screen that issued the load.
    ScreenLoad,
    /// `scripts run` payload → started status.
    ScriptRunStarted,
    /// `scripts stop` payload → outcome summary status + refresh.
    StopFinished { run_id: String },
    /// `scripts logs` as a run-record refresh (no log view pushed).
    RefreshRun { run_id: String },
    /// `scripts logs` for the bounded log view.
    LogsRead { run_id: String },
}

#[derive(Clone, Copy, PartialEq)]
enum TaskKind {
    /// `list --all` for the target picker.
    TargetLoad,
    /// `scripts list <target>` for the script list.
    ScriptListLoad,
    /// `scripts results [project]` for the runs view.
    RunsLoad,
    /// Mutation/other op with TaskDone routing.
    Op,
}

struct Task {
    rx: mpsc::Receiver<Result<Value, String>>,
    kind: TaskKind,
    done: TaskDone,
    cancelled: bool,
}

// --- modals ---------------------------------------------------------------------------

struct SelectModal {
    list: SelectList<Value>,
    title: String,
}

enum Modal {
    /// Repo path prompt for the "repo path…" target choice.
    RepoPathPrompt { draft: String, label: String },
    Select(SelectModal),
    Confirm {
        title: String,
        target_lines: Vec<String>,
        consequence: String,
        danger: bool,
        confirm_label: String,
        focus_confirm: bool,
        /// argv + done-routing applied on accept.
        args: Vec<String>,
        label: String,
        done: TaskDone,
    },
}

// --- app -------------------------------------------------------------------------------

struct App {
    target: PinnedTarget,
    capability: Option<CapabilityDoc>,
    /// Screen stack; index 0 is always the target picker (root).
    stack: Vec<Screen>,
    modal: Option<Modal>,
    status_left: String,
    status_right: String,
    task: Option<Task>,
    task_label: String,
    quit: bool,
    /// A repo-root pick in flight: the project + pending continuation.
    pending_repo_pick: Option<PendingRepoPick>,
    /// Mouse hit regions recorded during the last render
    /// (tui-surfaces/v2 §5).
    hits: HitMap,
    /// Semantic theme for `tui-visual-v1` surfaces (#545).
    theme: Theme,
}

/// Continuation after the multi-repo `ui.select` resolves.
struct PendingRepoPick {
    project: Project,
}

impl App {
    fn new(target: PinnedTarget, capability: Option<CapabilityDoc>) -> Self {
        App {
            target,
            capability,
            stack: vec![Screen::Target(TargetScreen::new())],
            modal: None,
            status_left: String::new(),
            status_right: String::new(),
            task: None,
            task_label: String::new(),
            quit: false,
            pending_repo_pick: None,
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

    // --- task runner ---------------------------------------------------------------

    /// Spawn the CLI job on a worker thread. Cancellation is
    /// cooperative: the result is dropped and the status reads
    /// "cancelled"; the CLI's own timeouts bound the work.
    fn start_task(&mut self, kind: TaskKind, label: &str, args: Vec<String>, done: TaskDone) {
        if self.task.is_some() {
            self.set_status_left(&format!("busy: {} still running", self.task_label));
            return;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            // The scripts TUI surfaces `error` = the CLI message (no
            // kind prefix) in `{label} {status}: {error}` lines —
            // matching the TS TasksRunner's `result.error`.
            let result = cli::run_args(&args)
                .map(|out| out.payload)
                .map_err(|e| e.message.clone());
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
            TaskKind::TargetLoad => {
                if let Screen::Target(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = format!("error: {err}");
                }
            }
            TaskKind::ScriptListLoad => {
                if let Screen::ScriptList(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = format!("error: {err}");
                }
            }
            TaskKind::RunsLoad => {
                if let Screen::Runs(s) = self.top_mut() {
                    s.phase = Phase::Error;
                    s.error_text = format!("error: {err}");
                }
            }
            TaskKind::Op => match done {
                TaskDone::ScriptRunStarted => {
                    self.set_status_left(&format!("scripts run error: {err}"));
                }
                TaskDone::StopFinished { .. } => {
                    self.set_status_left(&format!("scripts stop error: {err}"));
                }
                TaskDone::RefreshRun { .. } => {
                    self.set_status_left(&format!("refresh error: {err}"));
                }
                TaskDone::LogsRead { .. } => {
                    self.set_status_left(&format!("scripts logs error: {err}"));
                }
                _ => self.set_status_left(&format!("{label} error: {err}")),
            },
        }
    }

    fn handle_task_payload(&mut self, kind: TaskKind, done: &TaskDone, payload: &Value) {
        match kind {
            TaskKind::TargetLoad => {
                if let Screen::Target(s) = self.top_mut() {
                    let mut items: Vec<SelectItem<TargetChoice>> = as_projects(
                        payload.get("projects"),
                    )
                    .into_iter()
                    .map(|p| target_choice_item(TargetChoice::Project(p)))
                    .collect();
                    items.push(target_choice_item(TargetChoice::RepoPath));
                    items.push(target_choice_item(TargetChoice::AllRuns));
                    s.list.set_items(items);
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::ScriptListLoad => {
                if let Screen::ScriptList(s) = self.top_mut() {
                    s.repo_root = jstr(payload.get("repo_root"))
                        .or_else(|| s.target.repo_root.clone());
                    s.resolved_project_id = jstr(payload.get("project_id"))
                        .or_else(|| s.target.project_id.clone());
                    let scripts = as_array_records(payload.get("scripts"));
                    s.list.set_items(
                        scripts
                            .iter()
                            .map(|raw| {
                                let item = script_item_from(raw);
                                let detail = format!(
                                    "command: {}\nsource: {}{}\nid: {}",
                                    item.command,
                                    item.source,
                                    if item.flags.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" · {}", item.flags.join(", "))
                                    },
                                    item.id
                                );
                                SelectItem::new(item.clone(), item.name.clone(), detail)
                            })
                            .collect(),
                    );
                    s.phase = Phase::Ready;
                    s.error_text.clear();
                }
            }
            TaskKind::RunsLoad => self.runs_loaded(payload),
            TaskKind::Op => self.handle_op_payload(done, payload),
        }
    }

    fn handle_op_payload(&mut self, done: &TaskDone, payload: &Value) {
        match done {
            TaskDone::ScreenLoad => {}
            TaskDone::ScriptRunStarted => {
                let run = as_map(payload.get("run")).cloned().unwrap_or_default();
                let run_id = run_id_of(&run).unwrap_or_else(|| "?".to_string());
                let result = jstr(run.get("result")).unwrap_or_else(|| "running".to_string());
                self.set_status_left(&format!(
                    "run {run_id} started — result: {result} (running may finalize on the next results/logs read)"
                ));
            }
            TaskDone::StopFinished { run_id } => {
                let outcomes = as_array_records(payload.get("outcomes"));
                let summary = outcomes
                    .iter()
                    .map(|o| {
                        format!(
                            "{}: {}",
                            jstr(as_map(o.get("run")).and_then(|r| r.get("run_id")))
                                .unwrap_or_else(|| "?".to_string()),
                            jstr(o.get("action")).unwrap_or_else(|| "?".to_string())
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
                // TS awaits refreshRun() after a successful stop.
                self.start_task(
                    TaskKind::Op,
                    &format!("refresh run {run_id}"),
                    vec!["scripts".to_string(), "logs".to_string(), run_id.clone()],
                    TaskDone::RefreshRun {
                        run_id: run_id.clone(),
                    },
                );
            }
            TaskDone::RefreshRun { run_id } => self.refresh_run_result(run_id, payload),
            TaskDone::LogsRead { run_id } => self.logs_read_result(run_id, payload),
        }
    }

    /// `scripts results` payload → repo-narrowed run list.
    fn runs_loaded(&mut self, payload: &Value) {
        if let Screen::Runs(s) = self.top_mut() {
            let mut runs: Vec<Map<String, Value>> = as_array_records(payload.get("runs"))
                .into_iter()
                .cloned()
                .collect();
            // Client-side repo narrowing: the contract filters by
            // project only; per-repo context applies on the records.
            if let Some(wanted_raw) = &s.filter.repo_root {
                let wanted = path_resolve(wanted_raw);
                runs.retain(|r| {
                    jstr(as_map(r.get("repo")).and_then(|repo| repo.get("root")))
                        .map(|root| path_resolve(&root) == wanted)
                        .unwrap_or(false)
                });
            }
            s.list.set_items(
                runs.iter()
                    .map(|run| {
                        let repo = as_map(run.get("repo"));
                        SelectItem::new(
                            Value::Object(run.clone()),
                            run_summary(run),
                            format!(
                                "repo: {}\npane: {} · started {}\nexit: {}",
                                jstr(repo.and_then(|r| r.get("root")))
                                    .unwrap_or_else(|| "?".to_string()),
                                jstr(run.get("pane_id"))
                                    .unwrap_or_else(|| "?".to_string()),
                                jstr(run.get("started_at"))
                                    .unwrap_or_else(|| "?".to_string()),
                                cell(run.get("exit_code"))
                            ),
                        )
                    })
                    .collect(),
            );
            s.phase = Phase::Ready;
            s.error_text.clear();
        }
    }

    /// `scripts logs <run-id>` as a record refresh: swap in the fresh
    /// run, note result transitions.
    fn refresh_run_result(&mut self, run_id: &str, payload: &Value) {
        let Some(Screen::RunDetail(s)) = self.stack.last_mut() else {
            return;
        };
        let Some(fresh) = as_map(payload.get("run")).cloned() else {
            return;
        };
        let before = jstr(s.run.get("result"));
        s.run = fresh;
        s.refresh_content();
        let after = jstr(s.run.get("result"));
        if before != after {
            self.set_status_left(&format!(
                "run {run_id} result updated: {} → {}",
                before.unwrap_or_else(|| "?".to_string()),
                after.unwrap_or_else(|| "?".to_string())
            ));
        }
    }

    /// `scripts logs <run-id>` for the bounded log view: update the
    /// run record (finalized-during-read note), then push the paged
    /// log tail.
    fn logs_read_result(&mut self, run_id: &str, payload: &Value) {
        // Fresh run record may finalize during the log read.
        if let Some(fresh) = as_map(payload.get("run")).cloned() {
            if let Some(Screen::RunDetail(s)) = self.stack.last_mut() {
                let before = jstr(s.run.get("result"));
                s.run = fresh.clone();
                s.refresh_content();
                let after = jstr(fresh.get("result"));
                if before != after {
                    self.set_status_left(&format!(
                        "run {run_id} finalized during log read: {} → {}",
                        before.unwrap_or_else(|| "?".to_string()),
                        after.unwrap_or_else(|| "?".to_string())
                    ));
                }
            }
        }
        let fresh_run = as_map(payload.get("run")).cloned();
        let log_path = jstr(payload.get("log_path"));
        let header = vec![
            format!("run: {run_id}"),
            format!(
                "result: {}",
                fresh_run
                    .as_ref()
                    .and_then(|r| jstr(r.get("result")))
                    .or_else(|| {
                        self.stack.last().and_then(|sc| match sc {
                            Screen::RunDetail(s) => jstr(s.run.get("result")),
                            _ => None,
                        })
                    })
                    .unwrap_or_else(|| "unknown".to_string())
            ),
            format!(
                "exit_code: {}",
                cell(fresh_run
                    .as_ref()
                    .and_then(|r| r.get("exit_code"))
                    .or_else(|| match self.stack.last() {
                        Some(Screen::RunDetail(s)) => s.run.get("exit_code"),
                        _ => None,
                    }))
            ),
            format!("log_path: {}", log_path.unwrap_or_else(|| "—".to_string())),
            String::new(),
        ];
        let raw_log = payload.get("log").and_then(Value::as_str);
        let mut lines = header;
        match raw_log {
            None | Some("") => {
                lines.push("(no log captured — the run may still be active, or the pane".to_string());
                lines.push(" scrollback was unavailable; nothing is fabricated)".to_string());
            }
            Some(log) => {
                let all: Vec<&str> = log.split('\n').collect();
                let truncated = all.len() > LOG_VIEW_MAX_LINES;
                let tail: Vec<String> = if truncated {
                    all[all.len() - LOG_VIEW_MAX_LINES..]
                        .iter()
                        .map(|s| s.to_string())
                        .collect()
                } else {
                    all.iter().map(|s| s.to_string()).collect()
                };
                if truncated {
                    lines.push(format!(
                        "( showing last {LOG_VIEW_MAX_LINES} of {} lines )",
                        all.len()
                    ));
                    lines.push(String::new());
                }
                lines.extend(tail);
            }
        }
        self.push(Screen::Paged(PagedScreen::new(
            format!("logs — {run_id}"),
            lines,
        )));
    }

    // --- flows -------------------------------------------------------------------------

    /// Target picker selection → push the right sub-view (or prompt).
    fn open_target(&mut self, choice: TargetChoice) {
        match choice {
            TargetChoice::AllRuns => {
                self.push(Screen::Runs(RunsScreen::new(RunFilter {
                    project_id: None,
                    repo_root: None,
                    label: "all runs".to_string(),
                })));
                self.start_task(
                    TaskKind::RunsLoad,
                    "scripts results",
                    vec!["scripts".to_string(), "results".to_string()],
                    TaskDone::ScreenLoad,
                );
            }
            TargetChoice::RepoPath => {
                let hint = self.target.origin_cwd.clone();
                let (label, draft) = match &hint {
                    Some(h) => (format!("Repo path (origin cwd: {h})"), h.clone()),
                    None => ("Repo path".to_string(), String::new()),
                };
                self.modal = Some(Modal::RepoPathPrompt { draft, label });
            }
            TargetChoice::Project(project) => {
                if project.repos.is_empty() {
                    self.set_status_left(&format!(
                        "project {} has no registered repos",
                        project.id
                    ));
                    return;
                }
                if project.repos.len() > 1 {
                    self.pending_repo_pick = Some(PendingRepoPick {
                        project: project.clone(),
                    });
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
                    let mut list = SelectList::new("no repos");
                    list.set_items(items);
                    self.modal = Some(Modal::Select(SelectModal {
                        list,
                        title: "pick repo for scripts target".to_string(),
                    }));
                    return;
                }
                let repo_root = project.repos.first().map(|r| r.root.clone());
                self.push_script_list(project, repo_root);
            }
        }
    }

    /// Push a ScriptListScreen for a project target (post repo pick).
    fn push_script_list(&mut self, project: Project, repo_root: Option<String>) {
        let target = ScriptTarget {
            list_arg: project.id.clone(),
            repo_root,
            project_id: Some(project.id.clone()),
            label: format!("{} ({})", project.title, project.id),
        };
        self.push(Screen::ScriptList(ScriptListScreen::new(target)));
        // The load args come from the pushed screen.
        if let Screen::ScriptList(s) = self.top() {
            let args = s.list_args();
            self.start_task(
                TaskKind::ScriptListLoad,
                "scripts list",
                args,
                TaskDone::ScreenLoad,
            );
        }
    }

    /// Repo-path prompt submit → push the script list for the path.
    fn repo_path_submit(&mut self, draft: String) {
        let repo_path = draft.trim().to_string();
        if repo_path.is_empty() {
            self.set_status_left("empty repo path — cancelled");
            return;
        }
        let target = ScriptTarget {
            list_arg: repo_path.clone(),
            repo_root: None,
            project_id: None,
            label: repo_path,
        };
        self.push(Screen::ScriptList(ScriptListScreen::new(target)));
        if let Screen::ScriptList(s) = self.top() {
            let args = s.list_args();
            self.start_task(
                TaskKind::ScriptListLoad,
                "scripts list",
                args,
                TaskDone::ScreenLoad,
            );
        }
    }

    /// ScriptListView `x` — gated, confirmed `scripts run`.
    fn run_script_flow(&mut self) {
        let Screen::ScriptList(s) = self.top() else {
            return;
        };
        if s.phase != Phase::Ready {
            return;
        }
        let Some(script) = s.list.selected().map(|i| i.value.clone()) else {
            return;
        };
        let gate = mutation_allowed(self.capability.as_ref(), "scripts run");
        if !gate.allowed {
            self.set_status_left(&format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| "scripts run".to_string())
            ));
            return;
        }
        let project_id = s
            .target
            .project_id
            .clone()
            .or_else(|| s.resolved_project_id.clone());
        let Some(project_id) = project_id else {
            self.set_status_left(
                "run unavailable: target is not a registered project — scripts run requires <project>",
            );
            return;
        };
        let repo_root = s
            .target
            .repo_root
            .clone()
            .or_else(|| s.repo_root.clone());
        let mut args = vec![
            "scripts".to_string(),
            "run".to_string(),
            project_id.clone(),
            script.name.clone(),
        ];
        if let Some(root) = &repo_root {
            args.push("--repo".to_string());
            args.push(root.clone());
        }
        self.modal = Some(Modal::Confirm {
            title: format!("Run script \"{}\"?", script.name),
            target_lines: vec![
                format!("project: {project_id}"),
                format!("script: {} ({})", script.name, script.id),
                format!("command: {}", script.command),
                format!(
                    "repo: {}",
                    repo_root.clone().unwrap_or_else(|| "project default".to_string())
                ),
                "shell: auto".to_string(),
                format!("target: {}", format_target_label(&self.target)),
            ],
            consequence: "executes the repo-defined command in a dedicated herdr pane (trusted repo content); result stays 'running' until the completion marker is observed".to_string(),
            danger: false,
            confirm_label: "Run".to_string(),
            focus_confirm: true,
            args,
            label: format!("scripts run {}", script.name),
            done: TaskDone::ScriptRunStarted,
        });
    }

    /// ScriptRunsView `R` equivalent — push the runs view for this target.
    fn push_runs_view(&mut self) {
        let Screen::ScriptList(s) = self.top() else {
            return;
        };
        let filter = s.run_filter();
        let args = RunsScreen::new(filter.clone()).results_args();
        self.push(Screen::Runs(RunsScreen::new(filter)));
        self.start_task(
            TaskKind::RunsLoad,
            "scripts results",
            args,
            TaskDone::ScreenLoad,
        );
    }

    /// ScriptRunView `s` — gated, confirmed `scripts stop`.
    fn stop_run_flow(&mut self) {
        let Screen::RunDetail(s) = self.top() else {
            return;
        };
        let Some(run_id) = run_id_of(&s.run) else {
            return;
        };
        if !run_is_active(&s.run) {
            let result = jstr(s.run.get("result")).unwrap_or_else(|| "unknown".to_string());
            self.set_status_left(&format!(
                "run {run_id} is not active (result: {result})"
            ));
            return;
        }
        let gate = mutation_allowed(self.capability.as_ref(), "scripts stop");
        if !gate.allowed {
            self.set_status_left(&format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| "scripts stop".to_string())
            ));
            return;
        }
        let script = as_map(s.run.get("script")).cloned().unwrap_or_default();
        let repo = as_map(s.run.get("repo")).cloned().unwrap_or_default();
        let script_name = jstr(script.get("name")).unwrap_or_else(|| "?".to_string());
        let script_id = jstr(script.get("id")).unwrap_or_else(|| "?".to_string());
        let repo_root = jstr(repo.get("root")).unwrap_or_else(|| "?".to_string());
        let pane_id = jstr(s.run.get("pane_id")).unwrap_or_else(|| "?".to_string());
        let result_now = jstr(s.run.get("result")).unwrap_or_else(|| "unknown".to_string());
        self.modal = Some(Modal::Confirm {
            title: "Stop script run?".to_string(),
            target_lines: vec![
                format!("run: {run_id}"),
                format!("script: {script_name} ({script_id})"),
                format!("repo: {repo_root}"),
                format!("pane: {pane_id} (recorded pane only — foreign panes are never touched)"),
                format!("current result: {result_now}"),
                format!("target: {}", format_target_label(&self.target)),
            ],
            consequence: "sends ctrl+c to the run's recorded pane and confirms exit; unconfirmed stops are recorded as stop_unconfirmed/unknown — never faked".to_string(),
            danger: true,
            confirm_label: "Stop".to_string(),
            focus_confirm: true,
            args: vec!["scripts".to_string(), "stop".to_string(), run_id.clone()],
            label: format!("scripts stop {run_id}"),
            done: TaskDone::StopFinished { run_id },
        });
    }

    /// ScriptRunView `l` — bounded stored/captured tail, paged.
    fn logs_flow(&mut self) {
        let Screen::RunDetail(s) = self.top() else {
            return;
        };
        let Some(run_id) = run_id_of(&s.run) else {
            return;
        };
        self.start_task(
            TaskKind::Op,
            &format!("scripts logs {run_id}"),
            vec!["scripts".to_string(), "logs".to_string(), run_id.clone()],
            TaskDone::LogsRead { run_id },
        );
    }

    /// ScriptRunView `r`/`R` — re-read via `scripts logs <run-id>`
    /// (the contract's single-run read; reconciles the record).
    fn refresh_run_flow(&mut self) {
        let Screen::RunDetail(s) = self.top() else {
            return;
        };
        let Some(run_id) = run_id_of(&s.run) else {
            return;
        };
        self.start_task(
            TaskKind::Op,
            &format!("refresh run {run_id}"),
            vec!["scripts".to_string(), "logs".to_string(), run_id.clone()],
            TaskDone::RefreshRun { run_id },
        );
    }

    // --- confirm / select / prompt resolution --------------------------------------------

    fn confirm_accepted(&mut self, args: Vec<String>, label: String, done: TaskDone) {
        self.modal = None;
        self.start_task(TaskKind::Op, &label, args, done);
    }

    fn resolve_select(&mut self, value: Value) {
        // Only PickRepoRoot exists on this surface; the pending pick
        // carries the project whose target is being built.
        let Some(root) = value.as_str().map(str::to_string) else {
            return;
        };
        let Some(pending) = self.pending_repo_pick.take() else {
            return;
        };
        self.push_script_list(pending.project, Some(root));
    }

    // --- rendering -------------------------------------------------------------------------

    fn render(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        self.hits.clear();
        // Ready list surfaces own the full frame under tui-visual-v2
        // (their status band carries the notice + hints); every other
        // screen keeps the chromeless canvas + status strip split.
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
            Screen::Target(s) => {
                if s.phase != Phase::Ready {
                    let (loading, title) = if s.phase == Phase::Loading {
                        ("loading projects…", String::new())
                    } else {
                        ("", "failed to load projects".to_string())
                    };
                    let lines = tui_support::loading_error_lines(
                        s.phase,
                        loading,
                        &title,
                        &s.error_text,
                        width,
                        height,
                        "R — retry · Esc — close",
                        &theme,
                    );
                    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
                    return;
                }
            }
            Screen::ScriptList(s) => {
                if s.phase != Phase::Ready {
                    let loading = if s.phase == Phase::Loading {
                        format!("loading scripts for {}…", s.target.label)
                    } else {
                        "failed to load scripts".to_string()
                    };
                    let lines = tui_support::loading_error_lines(
                        s.phase,
                        &loading,
                        "failed to load scripts",
                        &s.error_text,
                        width,
                        height,
                        "",
                        &theme,
                    );
                    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
                    return;
                }
            }
            Screen::Runs(s) => {
                if s.phase != Phase::Ready {
                    let loading = if s.phase == Phase::Loading {
                        format!("loading runs — {}…", s.filter.label)
                    } else {
                        "failed to load runs".to_string()
                    };
                    let lines = tui_support::loading_error_lines(
                        s.phase,
                        &loading,
                        "failed to load runs",
                        &s.error_text,
                        width,
                        height,
                        "",
                        &theme,
                    );
                    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
                    return;
                }
            }
            Screen::Paged(s) => {
                // Chromeless scroll canvas (tui-visual-v1 §5).
                let lines = render_paged(
                    &s.title,
                    &s.lines,
                    &mut s.scroll,
                    width,
                    height,
                    &theme,
                );
                frame.render_widget(Paragraph::new(lines), area);
            }
            Screen::RunDetail(s) => {
                // Chromeless canvas: title header + action chips +
                // paged body (tui-visual-v1 §5).
                let mut y = area.y;
                if area.height > 0 {
                    let header = Line::from(vec![
                        Span::styled(" run ".to_string(), theme.primary),
                        Span::styled(
                            ellipsize(&sanitize_display(&s.title), area.width as usize),
                            theme.foreground.add_modifier(Modifier::BOLD),
                        ),
                    ]);
                    frame.render_widget(Paragraph::new(header), Rect::new(area.x, y, area.width, 1));
                    y += 1;
                }
                if area.y + area.height > y {
                    let chip_area = Rect::new(area.x, y, area.width, 1);
                    let chips: Vec<(HitId, &'static str, bool)> = vec![
                        (HIT_RUN_DETAIL_STOP, "stop", true),
                        (HIT_RUN_DETAIL_LOGS, "logs", true),
                        (HIT_RUN_DETAIL_REFRESH, "refresh", true),
                    ];
                    let (line, rects) = chip_row(&chips, chip_area, &theme);
                    frame.render_widget(Paragraph::new(line), chip_area);
                    overlay_hits.extend(rects);
                    y += 1;
                }
                let body_area = Rect::new(area.x, y, area.width, area.y + area.height - y);
                let lines = render_paged(
                    "",
                    &s.lines,
                    &mut s.scroll,
                    body_area.width as usize,
                    body_area.height as usize,
                    &theme,
                );
                frame.render_widget(Paragraph::new(lines), body_area);
            }
        }
        for (id, r) in overlay_hits {
            self.hits.push(id, r);
        }
    }

    fn render_modal(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        match self.modal.take() {
            Some(Modal::RepoPathPrompt { draft, label }) => {
                tui_support::render_prompt_box(frame, area, &label, &draft, "", &theme);
                self.modal = Some(Modal::RepoPathPrompt { draft, label });
            }
            Some(Modal::Select(mut sel)) => {
                // Raised dialog chrome (tui-visual-v1 §4.2): the themed
                // SelectList (with detail column at width) fills the
                // inner rect.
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
                let body = sel.list.render(&theme, inner.width as usize, list_h);
                let mut all: Vec<Line<'static>> = vec![
                    dialog_header(&sel.title, "esc", &theme, inner.width),
                    Line::from(""),
                ];
                all.extend(body);
                frame.render_widget(Paragraph::new(all).block(block), rect);
                self.modal = Some(Modal::Select(sel));
            }
            Some(Modal::Confirm {
                title,
                target_lines,
                consequence,
                danger,
                confirm_label,
                focus_confirm,
                args,
                label,
                done,
            }) => {
                let (yes, no) = tui_support::render_confirm_box(
                    frame,
                    area,
                    &title,
                    &target_lines,
                    &consequence,
                    danger,
                    &confirm_label,
                    "Cancel",
                    focus_confirm,
                    &theme,
                );
                self.hits.push(HIT_CONFIRM_YES, yes);
                self.hits.push(HIT_CONFIRM_NO, no);
                self.modal = Some(Modal::Confirm {
                    title,
                    target_lines,
                    consequence,
                    danger,
                    confirm_label,
                    focus_confirm,
                    args,
                    label,
                    done,
                });
            }
            None => {}
        }
    }

    // --- console / mouse (tui-surfaces/v2) ---------------------------------------

    /// Wheel-style cursor move on the top panel screen's list.
    fn nudge_top_list(&mut self, delta: isize) {
        match self.top_mut() {
            Screen::Target(s) => s.list.nudge_clamped(delta),
            Screen::ScriptList(s) => s.list.nudge_clamped(delta),
            Screen::Runs(s) => s.list.nudge_clamped(delta),
            _ => {}
        }
    }

    /// Move the top panel screen's list cursor to a filtered position.
    fn set_cursor_filtered(&mut self, pos: usize) {
        match self.top_mut() {
            Screen::Target(s) => s.list.set_cursor_filtered(pos),
            Screen::ScriptList(s) => s.list.set_cursor_filtered(pos),
            Screen::Runs(s) => s.list.set_cursor_filtered(pos),
            _ => {}
        }
    }

    // --- console / mouse (tui-surfaces/v2) ---------------------------------------

    /// Whether the top screen is a list surface in its ready state.
    fn top_console_ready(&self) -> bool {
        match self.top() {
            Screen::Target(s) => s.phase == Phase::Ready,
            Screen::ScriptList(s) => s.phase == Phase::Ready,
            Screen::Runs(s) => s.phase == Phase::Ready,
            _ => false,
        }
    }

    /// The v2 console for the three list surfaces (tui-visual-v2
    /// §2.1/§3.4): four bands — context strip with surface identity
    /// and right-aligned actions shedding right-to-left; scope strip
    /// with the `/` filter or the selected item's summary; body rows
    /// via `SelectList::render_rows`; status strip with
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
                Screen::Target(s) => (
                    vec![Span::styled(
                        format!(" choose target — {} ", s.list.filtered_len()),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )],
                    vec![RowAction::secondary("refresh", true)],
                    vec![HIT_TARGET_REFRESH],
                ),
                Screen::ScriptList(s) => {
                    let mut left = vec![Span::styled(
                        format!(" scripts — {} ", s.target.label),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )];
                    // §3.4.4: a source shared by every script is stated
                    // once here, not repeated per row.
                    if let Some(src) = shared_script_source(s.list.items()) {
                        left.push(Span::styled(format!(" src {src} "), theme.muted));
                    }
                    (
                        left,
                    vec![
                        RowAction::secondary("run", true),
                        RowAction::secondary("runs", true),
                        RowAction::secondary("refresh", true),
                    ],
                    vec![HIT_SCRIPTS_RUN, HIT_SCRIPTS_RUNS, HIT_SCRIPTS_REFRESH],
                    )
                }
                Screen::Runs(s) => (
                    vec![Span::styled(
                        format!(" runs — {} ", s.filter.label),
                        theme.foreground.add_modifier(Modifier::BOLD),
                    )],
                    vec![RowAction::secondary("refresh", true)],
                    vec![HIT_RUNS_REFRESH],
                ),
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
            Screen::Target(s) => scope_strip_line(&s.list, &theme),
            Screen::ScriptList(s) => scope_strip_line(&s.list, &theme),
            Screen::Runs(s) => scope_strip_line(&s.list, &theme),
            _ => None,
        };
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

        // --- body: list rows --------------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        let (lines, item_hits, scroll_pos) = match self.top_mut() {
            Screen::Target(s) => {
                let (ls, hits, _top) =
                    s.list
                        .render_rows(body.width, body_h, &theme, |_| None, target_row);
                (ls, hits, (s.list.filtered_position(), s.list.filtered_len()))
            }
            Screen::ScriptList(s) => {
                let show_source = shared_script_source(s.list.items()).is_none();
                let (ls, hits, _top) = s.list.render_rows(
                    body.width,
                    body_h,
                    &theme,
                    |_| None,
                    |item, is_sel, t| script_row(item, is_sel, t, show_source),
                );
                (ls, hits, (s.list.filtered_position(), s.list.filtered_len()))
            }
            Screen::Runs(s) => {
                let (ls, hits, _top) =
                    s.list
                        .render_rows(body.width, body_h, &theme, |_| None, run_row);
                (ls, hits, (s.list.filtered_position(), s.list.filtered_len()))
            }
            _ => unreachable!(),
        };
        frame.render_widget(Paragraph::new(lines), body);
        for (pos, ly) in item_hits {
            self.hits.push(
                HIT_ITEM_BASE + pos as HitId,
                Rect::new(body.x, body.y + ly as u16, body.width, 1),
            );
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
            Screen::Target(_) => {
                "enter choose · / filter · j/k move · r refresh"
            }
            Screen::ScriptList(_) => {
                "enter detail · x run · R runs · / filter · j/k move · r refresh"
            }
            Screen::Runs(_) => {
                "enter detail · / filter · j/k move · r refresh"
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

    /// v2 mouse dispatch: hit regions recorded during render route
    /// clicks to the same actions as keys; wheel scrolls.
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
                    Screen::Paged(s) => {
                        s.scroll = (s.scroll as isize + delta).max(0) as usize;
                    }
                    Screen::RunDetail(s) => {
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

    /// Route a console/overlay hit id to the key-equivalent action.
    fn dispatch_hit(&mut self, id: HitId) {
        match id {
            HIT_TARGET_REFRESH => self.apply_key_act(KeyAct::TargetReload),
            HIT_SCRIPTS_RUN => self.apply_key_act(KeyAct::ScriptRun),
            HIT_SCRIPTS_RUNS => self.apply_key_act(KeyAct::PushRuns),
            HIT_SCRIPTS_REFRESH => self.refresh_script_list(),
            HIT_RUNS_REFRESH => self.refresh_runs(),
            HIT_RUN_DETAIL_STOP => self.apply_key_act(KeyAct::RunStop),
            HIT_RUN_DETAIL_LOGS => self.apply_key_act(KeyAct::RunLogs),
            HIT_RUN_DETAIL_REFRESH => self.apply_key_act(KeyAct::RunRefresh),
            id if (HIT_ITEM_BASE..HIT_ITEM_BASE + 1000).contains(&id) => {
                let pos = (id - HIT_ITEM_BASE) as usize;
                self.set_cursor_filtered(pos);
            }
            _ => {}
        }
    }

    fn refresh_script_list(&mut self) {
        let Some(Screen::ScriptList(s)) = self.stack.last_mut() else {
            return;
        };
        s.phase = Phase::Loading;
        let args = s.list_args();
        self.start_task(
            TaskKind::ScriptListLoad,
            "scripts list",
            args,
            TaskDone::ScreenLoad,
        );
    }

    fn refresh_runs(&mut self) {
        let Some(Screen::Runs(s)) = self.stack.last_mut() else {
            return;
        };
        s.phase = Phase::Loading;
        let args = s.results_args();
        self.start_task(
            TaskKind::RunsLoad,
            "scripts results",
            args,
            TaskDone::ScreenLoad,
        );
    }

    /// Click routing for modal overlays.
    fn handle_modal_mouse(&mut self, col: u16, row: u16) {
        let Some(id) = self.hits.hit(col, row) else {
            return;
        };
        match id {
            HIT_CONFIRM_YES => {
                if let Some(Modal::Confirm {
                    args, label, done, ..
                }) = self.modal.take()
                {
                    self.confirm_accepted(args, label, done);
                }
            }
            HIT_CONFIRM_NO => {
                self.modal = None;
            }
            id if (HIT_SELECT_BASE..HIT_SELECT_BASE + 1000).contains(&id) => {
                let pos = (id - HIT_SELECT_BASE) as usize;
                if let Some(Modal::Select(sel)) = self.modal.take() {
                    if let Some(item) = sel.list.item_at_filtered(pos) {
                        let value = item.value.clone();
                        self.modal = None;
                        self.resolve_select(value);
                    } else {
                        self.modal = Some(Modal::Select(sel));
                    }
                }
            }
            _ => {}
        }
    }

    // --- key handling ---------------------------------------------------------------------

    fn handle_key(&mut self, ev: &KeyEvent) {
        if ev.kind != KeyEventKind::Press {
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(ev);
            return;
        }
        if self.task.is_some() {
            if matches!(ev.code, KeyCode::Esc) {
                self.cancel_task();
            }
            return;
        }
        self.handle_screen_key(ev);
    }

    fn handle_screen_key(&mut self, ev: &KeyEvent) {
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
            KeyAct::OpenTarget(choice) => self.open_target(choice),
            KeyAct::ScriptListReload(args) => {
                self.start_task(
                    TaskKind::ScriptListLoad,
                    "scripts list",
                    args,
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::RunsReload(args) => {
                self.start_task(
                    TaskKind::RunsLoad,
                    "scripts results",
                    args,
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::TargetReload => {
                self.start_task(
                    TaskKind::TargetLoad,
                    "list",
                    vec!["list".to_string(), "--all".to_string()],
                    TaskDone::ScreenLoad,
                );
            }
            KeyAct::ScriptRun => self.run_script_flow(),
            KeyAct::PushRuns => self.push_runs_view(),
            KeyAct::ScriptDetail(item) => {
                let mut lines = vec![
                    format!("id: {}", item.id),
                    format!("command: {}", item.command),
                    format!("source: {}", item.source),
                ];
                if !item.flags.is_empty() {
                    lines.push(format!("flags: {}", item.flags.join(", ")));
                }
                lines.push(String::new());
                if let Screen::ScriptList(s) = self.top() {
                    lines.push(format!("target: {}", s.target.label));
                    lines.push(format!(
                        "repo: {}",
                        s.repo_root.clone().unwrap_or_else(|| "unknown".to_string())
                    ));
                }
                lines.push(String::new());
                lines.push("x — run (confirm) · R — runs/results · esc — back".to_string());
                self.push(Screen::Paged(PagedScreen::new(
                    format!("script {}", item.name),
                    lines,
                )));
            }
            KeyAct::RunStop => self.stop_run_flow(),
            KeyAct::RunLogs => self.logs_flow(),
            KeyAct::RunRefresh => self.refresh_run_flow(),
            KeyAct::OpenRun(run) => {
                if let Some(m) = run.as_object() {
                    self.push(Screen::RunDetail(RunDetailScreen::new(m)));
                }
            }
        }
    }

    fn handle_modal_key(&mut self, ev: &KeyEvent) {
        match self.modal.take() {
            Some(Modal::RepoPathPrompt { mut draft, label }) => {
                match tui_support::prompt_key(ev, &mut draft) {
                    tui_support::PromptKey::Submit => {
                        self.repo_path_submit(draft);
                        return;
                    }
                    tui_support::PromptKey::Cancel => return,
                    tui_support::PromptKey::Edited => {}
                }
                self.modal = Some(Modal::RepoPathPrompt { draft, label });
            }
            Some(Modal::Select(mut sel)) => {
                match sel.list.handle_key(ev) {
                    ListKeyResult::Consumed => {
                        self.modal = Some(Modal::Select(sel));
                    }
                    ListKeyResult::Ignored => {
                        self.modal = Some(Modal::Select(sel));
                    }
                    ListKeyResult::OpenDetail => {
                        let picked = sel.list.selected().map(|i| i.value.clone());
                        match picked {
                            Some(value) => {
                                self.modal = None;
                                self.resolve_select(value);
                            }
                            None => {
                                self.modal = Some(Modal::Select(sel));
                            }
                        }
                    }
                    ListKeyResult::Cancel => {
                        // Esc/q — dismiss; drop any pending pick.
                        self.pending_repo_pick = None;
                    }
                }
            }
            Some(Modal::Confirm {
                title,
                target_lines,
                consequence,
                danger,
                confirm_label,
                mut focus_confirm,
                args,
                label,
                done,
            }) => {
                match tui_support::confirm_key(ev, &mut focus_confirm) {
                    tui_support::ConfirmKey::Confirm => {
                        self.confirm_accepted(args, label, done);
                    }
                    tui_support::ConfirmKey::Cancel => {
                        // modal already taken — dismissed.
                    }
                    tui_support::ConfirmKey::Pending => {
                        self.modal = Some(Modal::Confirm {
                            title,
                            target_lines,
                            consequence,
                            danger,
                            confirm_label,
                            focus_confirm,
                            args,
                            label,
                            done,
                        });
                    }
                }
            }
            None => {}
        }
    }
}

// --- key handling (free fns) ---------------------------------------------------------------

enum KeyAct {
    None,
    Quit,
    Pop,
    OpenTarget(TargetChoice),
    /// Reload the top ScriptListScreen with fresh args.
    ScriptListReload(Vec<String>),
    /// Reload the top RunsScreen.
    RunsReload(Vec<String>),
    /// Reload the root target list.
    TargetReload,
    ScriptRun,
    PushRuns,
    ScriptDetail(ScriptItem),
    RunStop,
    RunLogs,
    RunRefresh,
    OpenRun(Value),
}

fn screen_key_action(s: &mut Screen, ev: &KeyEvent) -> KeyAct {
    match s {
        Screen::Target(t) => target_key_action(t, ev),
        Screen::ScriptList(l) => script_list_key_action(l, ev),
        Screen::Runs(r) => runs_key_action(r, ev),
        Screen::Paged(p) => paged_key_action(&mut p.scroll, ev, KeyAct::Pop),
        Screen::RunDetail(r) => run_detail_key_action(r, ev),
    }
}

fn target_key_action(s: &mut TargetScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        if plain_char(ev, 'r') || plain_char(ev, 'R') {
            return KeyAct::TargetReload;
        }
        return match ev.code {
            KeyCode::Esc => KeyAct::Quit,
            KeyCode::Char('q') if plain_char(ev, 'q') => KeyAct::Quit,
            _ => KeyAct::None,
        };
    }
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed | ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenTarget(item.value.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Quit,
    }
    if plain_char(ev, 'R') {
        return KeyAct::TargetReload;
    }
    KeyAct::None
}

fn script_list_key_action(s: &mut ScriptListScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        if plain_char(ev, 'r') || plain_char(ev, 'R') {
            s.phase = Phase::Loading;
            return KeyAct::ScriptListReload(s.list_args());
        }
        return match ev.code {
            KeyCode::Esc => KeyAct::Pop,
            KeyCode::Char('q') if plain_char(ev, 'q') => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    // Delegate first so the `/` filter keeps swallowing x/R/r while typing.
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed => return KeyAct::None,
        ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::ScriptDetail(item.value.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Pop,
    }
    if plain_char(ev, 'x') {
        return KeyAct::ScriptRun;
    }
    if plain_char(ev, 'R') {
        return KeyAct::PushRuns;
    }
    if plain_char(ev, 'r') {
        s.phase = Phase::Loading;
        return KeyAct::ScriptListReload(s.list_args());
    }
    KeyAct::None
}

fn runs_key_action(s: &mut RunsScreen, ev: &KeyEvent) -> KeyAct {
    if s.phase != Phase::Ready {
        if plain_char(ev, 'r') || plain_char(ev, 'R') {
            s.phase = Phase::Loading;
            return KeyAct::RunsReload(s.results_args());
        }
        return match ev.code {
            KeyCode::Esc => KeyAct::Pop,
            KeyCode::Char('q') if plain_char(ev, 'q') => KeyAct::Pop,
            _ => KeyAct::None,
        };
    }
    match s.list.handle_key(ev) {
        ListKeyResult::Consumed | ListKeyResult::Ignored => {}
        ListKeyResult::OpenDetail => {
            return match s.list.selected() {
                Some(item) => KeyAct::OpenRun(item.value.clone()),
                None => KeyAct::None,
            };
        }
        ListKeyResult::Cancel => return KeyAct::Pop,
    }
    if plain_char(ev, 'r') || plain_char(ev, 'R') {
        s.phase = Phase::Loading;
        return KeyAct::RunsReload(s.results_args());
    }
    KeyAct::None
}

/// PagedTextView scroll keys (up/k, down/j, pgup, pgdn/space,
/// home/end). Returns true when the key was consumed.
fn paged_key(scroll: &mut usize, ev: &KeyEvent) -> bool {
    let plain = !ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match ev.code {
        KeyCode::Up => {
            *scroll = scroll.saturating_sub(1);
            true
        }
        KeyCode::Down => {
            *scroll += 1;
            true
        }
        KeyCode::Char('k') if plain => {
            *scroll = scroll.saturating_sub(1);
            true
        }
        KeyCode::Char('j') if plain => {
            *scroll += 1;
            true
        }
        KeyCode::PageUp => {
            *scroll = scroll.saturating_sub(10);
            true
        }
        KeyCode::PageDown => {
            *scroll += 10;
            true
        }
        KeyCode::Char(' ') if plain => {
            *scroll += 10;
            true
        }
        KeyCode::Home => {
            *scroll = 0;
            true
        }
        KeyCode::End => {
            *scroll = usize::MAX;
            true
        }
        _ => false,
    }
}

fn paged_key_action(scroll: &mut usize, ev: &KeyEvent, on_close: KeyAct) -> KeyAct {
    if paged_key(scroll, ev) {
        return KeyAct::None;
    }
    if ev.code == KeyCode::Esc || plain_char(ev, 'q') {
        return on_close;
    }
    KeyAct::None
}

fn run_detail_key_action(s: &mut RunDetailScreen, ev: &KeyEvent) -> KeyAct {
    // ScriptRunView.handleKey: plain s/l/r/R first, then PagedTextView.
    let plain = !ev
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    if plain {
        if let KeyCode::Char(c) = ev.code {
            match c {
                's' => return KeyAct::RunStop,
                'l' => return KeyAct::RunLogs,
                'r' | 'R' => return KeyAct::RunRefresh,
                _ => {}
            }
        }
    }
    paged_key_action(&mut s.scroll, ev, KeyAct::Pop)
}

// --- detail line formatters (ports of runSummary/runDetailLines) -------------------------

fn run_summary(run: &Map<String, Value>) -> String {
    let script = as_map(run.get("script"));
    format!(
        "{} — {} ({})",
        jstr(run.get("run_id")).unwrap_or_else(|| "?".to_string()),
        jstr(script.and_then(|s| s.get("name"))).unwrap_or_else(|| "?".to_string()),
        jstr(run.get("result")).unwrap_or_else(|| "unknown".to_string())
    )
}

fn run_detail_lines(run: &Map<String, Value>) -> Vec<String> {
    let script = as_map(run.get("script"));
    let repo = as_map(run.get("repo"));
    let trigger = as_map(run.get("trigger"));
    let result = jstr(run.get("result")).unwrap_or_else(|| "unknown".to_string());
    let mut lines = vec![
        format!(
            "run: {}",
            jstr(run.get("run_id")).unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "script: {} ({})",
            jstr(script.and_then(|s| s.get("name"))).unwrap_or_else(|| "?".to_string()),
            jstr(script.and_then(|s| s.get("id"))).unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "command: {}",
            jstr(script.and_then(|s| s.get("command")))
                .unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "command_line: {}",
            jstr(run.get("command_line")).unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "result: {}{}",
            result,
            match run.get("exit_code") {
                Some(v) if !v.is_null() => format!(" · exit {}", cell(Some(v))),
                _ => String::new(),
            }
        ),
        format!(
            "repo: {}{}",
            jstr(repo.and_then(|r| r.get("root"))).unwrap_or_else(|| "?".to_string()),
            jstr(repo.and_then(|r| r.get("remote")))
                .map(|rem| format!(" ← {rem}"))
                .unwrap_or_default()
        ),
        format!(
            "project: {}",
            jstr(run.get("project_id")).unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "pane: {} · workspace: {} · tab: {}",
            jstr(run.get("pane_id")).unwrap_or_else(|| "?".to_string()),
            jstr(run.get("workspace_id")).unwrap_or_else(|| "?".to_string()),
            jstr(run.get("tab_id")).unwrap_or_else(|| "—".to_string())
        ),
        format!(
            "cwd: {}",
            jstr(run.get("cwd")).unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "started: {} · finished: {}",
            jstr(run.get("started_at")).unwrap_or_else(|| "?".to_string()),
            jstr(run.get("finished_at")).unwrap_or_else(|| "—".to_string())
        ),
        format!(
            "shell: {} ({})",
            jstr(run.get("shell_family")).unwrap_or_else(|| "?".to_string()),
            jstr(run.get("shell_source")).unwrap_or_else(|| "?".to_string())
        ),
        format!(
            "host: {} · session_key: {}",
            jstr(run.get("host")).unwrap_or_else(|| "unknown".to_string()),
            jstr(run.get("session_key")).unwrap_or_else(|| "unknown".to_string())
        ),
        format!("log_path: {}", cell(run.get("log_path"))),
    ];
    if let Some(t) = trigger {
        lines.push(format!(
            "trigger: {}{}",
            jstr(t.get("kind")).unwrap_or_else(|| "?".to_string()),
            jstr(t.get("worktree_path"))
                .map(|p| format!(" · {p}"))
                .unwrap_or_default()
        ));
    }
    if let Some(err) = jstr(run.get("error")) {
        lines.push(format!("error: {err}"));
    }
    if matches!(result.as_str(), "running" | "stopping" | "stop_unconfirmed") {
        lines.push(String::new());
        lines.push("active run — the durable scrollback completion marker may finalize".to_string());
        lines.push("this result on the next results/logs read; 'running' is not final.".to_string());
    }
    if result == "unknown" {
        lines.push(String::new());
        lines.push("result unknown — pane/marker evidence was insufficient; the plugin".to_string());
        lines.push("reports this honestly rather than guessing success or failure.".to_string());
    }
    lines
}

// --- target choice items -----------------------------------------------------------------

fn target_choice_item(choice: TargetChoice) -> SelectItem<TargetChoice> {
    match choice {
        TargetChoice::Project(p) => {
            let mut badges: Vec<&str> = Vec::new();
            if p.pinned {
                badges.push("pinned");
            }
            if p.archived {
                badges.push("archived");
            }
            let suffix = if badges.is_empty() {
                String::new()
            } else {
                format!(" [{}]", badges.join(", "))
            };
            let mut detail = vec![
                format!("id: {}", p.id),
                format!("repos: {}", p.repos.len()),
            ];
            for r in &p.repos {
                detail.push(format!(
                    "  {}{}",
                    r.root,
                    r.remote.as_ref().map(|rem| format!(" ← {rem}")).unwrap_or_default()
                ));
            }
            SelectItem::new(
                TargetChoice::Project(p.clone()),
                format!("{} ({}){}", p.title, p.id, suffix),
                detail.join("\n"),
            )
        }
        TargetChoice::RepoPath => SelectItem::new(
            TargetChoice::RepoPath,
            "repo path…".to_string(),
            "explicit repo path — scripts list/results/logs work for any git repo; run requires the repo to belong to a registered project".to_string(),
        ),
        TargetChoice::AllRuns => SelectItem::new(
            TargetChoice::AllRuns,
            "all runs".to_string(),
            "every recorded script run across projects (scripts results, no filter)".to_string(),
        ),
    }
}

// --- paged renderer (PagedTextView.render port) ---------------------------------------------

fn render_paged(
    title: &str,
    source: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let has_title = !title.is_empty();
    let body_h = height.saturating_sub(if has_title { 3 } else { 1 }).max(1);
    let wrapped = wrap_all(source, width.saturating_sub(2).max(1));
    let max_scroll = wrapped.len().saturating_sub(body_h);
    *scroll = (*scroll).min(max_scroll);
    let view: Vec<String> = wrapped
        .iter()
        .skip(*scroll)
        .take(body_h)
        .cloned()
        .collect();
    let mut lines: Vec<Line> = Vec::new();
    if has_title {
        lines.push(Line::from(Span::styled(
            clip(title, width),
            theme.foreground.add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            theme.border,
        )));
    }
    for v in &view {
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
        format!("{}/{}", (*scroll).min(wrapped.len().saturating_sub(1)) + 1, wrapped.len())
    };
    lines.push(Line::from(Span::styled(
        pad_start(&pos, width),
        theme.muted,
    )));
    lines.truncate(height);
    lines
}

// --- entry points -----------------------------------------------------------------------------

/// Plain-text fallbacks (non-TTY): honest, read-only.
fn render_plain_scripts_list(target: &str) -> i32 {
    match tui_support::cli_or_err(&["scripts", "list", target]) {
        Ok(payload) => {
            for line in format_scripts_payload(&payload) {
                println!("{line}");
            }
            0
        }
        Err(err) => {
            eprintln!("projects scripts tui: {}", err.message);
            1
        }
    }
}

/// Registry overview when no target argument is given.
fn render_plain_overview() -> i32 {
    match tui_support::cli_or_err(&["list", "--all"]) {
        Ok(payload) => {
            let projects = as_projects(payload.get("projects"));
            if projects.is_empty() {
                println!("projects: registry empty");
            }
            for p in &projects {
                let archived = if p.archived { "\tarchived" } else { "" };
                println!(
                    "{}\t{}\trepos={}{}",
                    p.id,
                    p.title,
                    p.repos.len(),
                    archived
                );
            }
            println!(
                "hint: pass a <project|repo> argument for a plain script list, or run inside a herdr pane (TTY) for the interactive TUI; CLI: projects scripts <cmd>"
            );
            0
        }
        Err(err) => {
            eprintln!("projects scripts tui: {}", err.message);
            1
        }
    }
}

fn tui_main(positional: Option<String>) -> i32 {
    let target = tui_support::resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return match positional {
            Some(t) => render_plain_scripts_list(&t),
            None => render_plain_overview(),
        };
    }

    let capability = match tui_support::cli_or_err(&["capability"]) {
        Ok(payload) => Some(capability_doc(&payload)),
        Err(_) => None,
    };

    let mut app = App::new(target.clone(), capability);
    app.start_task(
        TaskKind::TargetLoad,
        "list",
        vec!["list".to_string(), "--all".to_string()],
        TaskDone::ScreenLoad,
    );

    let title = format!(
        "Projects scripts v{PLUGIN_VERSION} — {}",
        format_target_label(&target)
    );
    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("projects scripts tui failed: could not enable raw mode");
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
            eprintln!("projects scripts tui: {e}");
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
    let _ = writeln!(io::stdout(), "projects scripts tui exited");
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("projects scripts tui: {e}");
            1
        }
    }
}

// --- v2 console row anatomy (tui-visual-v2 §2.3/§3.4) -----------------------------

/// Target-picker row: project title primary (id + repo count muted),
/// pinned/archived badges; the synthetic repo-path/all-runs entries
/// keep their label primary with the detail line muted.
fn target_row(item: &SelectItem<TargetChoice>, is_sel: bool, theme: &Theme) -> ListRow {
    let mut row = match &item.value {
        TargetChoice::Project(p) => {
            let mut r = ListRow::new(if p.title.is_empty() {
                p.id.as_str()
            } else {
                p.title.as_str()
            });
            r.metadata = format!(
                "{} · {} repo{}",
                p.id,
                p.repos.len(),
                if p.repos.len() == 1 { "" } else { "s" }
            );
            if p.pinned {
                r.badges.push(Badge::plain("pinned", theme.primary, 30));
            }
            if p.archived {
                r.badges.push(Badge::plain("archived", theme.muted, 10));
            }
            r
        }
        _ => {
            let mut r = ListRow::new(&item.label);
            r.metadata = item.detail.lines().next().unwrap_or("").to_string();
            r
        }
    };
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    row
}

/// Script row: name primary, bounded command preview muted (full
/// command in detail), source tag only when it varies across the
/// list — a shared source is stated once in the header strip.
fn script_row(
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

/// Run row: script name primary (§2.2 — the run id demotes to muted
/// metadata), result as a §2.4 state badge.
fn run_row(item: &SelectItem<Value>, is_sel: bool, theme: &Theme) -> ListRow {
    let run = &item.value;
    let script_name = as_map(run.get("script"))
        .and_then(|s| s.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let run_id = jstr(run.get("run_id")).unwrap_or_else(|| "?".to_string());
    let mut row = ListRow::new(if script_name.is_empty() {
        run_id.as_str()
    } else {
        script_name
    });
    row.marker = Some((
        if is_sel { "▌ " } else { "  " }.to_string(),
        if is_sel { theme.primary } else { theme.muted },
    ));
    let started = jstr(run.get("started_at")).unwrap_or_else(|| "?".to_string());
    row.metadata = format!("{run_id} · {started}");
    let result = jstr(run.get("result")).unwrap_or_else(|| "unknown".to_string());
    let badge = if as_map(Some(run)).map(run_is_active).unwrap_or(false) {
        Badge::new("●", "running", theme.info, 30)
    } else {
        match result.as_str() {
            "ok" | "success" | "done" => Badge::new("✓", "ok", theme.success, 30),
            r if r.contains("fail") || r.contains("error") => {
                Badge::new("✗", &ellipsize(r, 16), theme.error, 30)
            }
            "stopped" | "stop_unconfirmed" => Badge::plain("stopped", theme.warning, 30),
            other => Badge::plain(&ellipsize(other, 16), theme.muted, 30),
        }
    };
    row.badges.push(badge);
    row
}

pub fn run(args: &[String]) -> i32 {
    let command = args.first().map(|s| s.as_str()).unwrap_or("main");
    match command {
        "open" => tui_support::run_open(ENTRYPOINT),
        "main" => {
            // Optional `<project|repo>` positional — non-TTY fallback only.
            let positional = args
                .iter()
                .skip(1)
                .find(|a| !a.starts_with('-'))
                .cloned();
            tui_main(positional)
        }
        "help" | "--help" | "-h" => {
            println!(
                "usage: projects tui-scripts <open|main> [project|repo]\n  open — `open-scripts` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default); optional <project|repo>\n         prints a plain scripts list when stdin is not a TTY"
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
    use serde_json::json;

    use hoxay_tui::console::render_list_row;
    use hoxay_tui::testkit::row_text;
    use ratatui::backend::TestBackend;
    use ratatui::widgets::Paragraph;
    use ratatui::Terminal;

    use super::*;

    fn script(name: &str, source: &str) -> SelectItem<ScriptItem> {
        SelectItem {
            value: ScriptItem {
                name: name.to_string(),
                id: name.to_string(),
                command: format!("bun run {name}"),
                source: source.to_string(),
                flags: vec![],
            },
            label: name.to_string(),
            detail: String::new(),
            disabled: false,
            disabled_reason: None,
        }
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
    fn script_row_name_first_source_only_when_varied() {
        let theme = Theme::for_terminal();
        let item = script("check", "t3.json");
        let hidden = script_row(&item, false, &theme, false);
        let text = render_row(&hidden, 92);
        assert!(text.contains("check"), "{text}");
        assert!(text.contains("bun run check"), "{text}");
        assert!(!text.contains("t3.json"), "shared source hidden: {text}");
        let shown = script_row(&item, false, &theme, true);
        assert!(render_row(&shown, 92).contains("t3.json"));
    }

    #[test]
    fn shared_source_requires_all_items_identical() {
        let items = vec![script("a", "t3.json"), script("b", "t3.json")];
        assert_eq!(
            shared_script_source(&items),
            Some("t3.json".to_string())
        );
        let mixed = vec![script("a", "t3.json"), script("b", "cli")];
        assert_eq!(shared_script_source(&mixed), None);
    }

    #[test]
    fn run_row_script_name_primary_with_result_badge() {
        let theme = Theme::for_terminal();
        let run = json!({
            "run_id": "run-8f3a",
            "script": {"name": "check"},
            "started_at": "2025-01-01T00:00:00Z",
            "result": "ok",
        });
        let item = SelectItem {
            value: run,
            label: String::new(),
            detail: String::new(),
            disabled: false,
            disabled_reason: None,
        };
        let row = run_row(&item, false, &theme);
        let text = render_row(&row, 92);
        assert!(text.contains("check"), "{text}");
        assert!(text.contains("ok"), "{text}");
        assert!(!text.starts_with("run-8f3a"), "id not primary: {text}");
    }
}
