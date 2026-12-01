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
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::{Map, Value};

use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::{clip, ellipsize, pad_start, wrap_text};

use crate::cli;
use crate::state::Project;
use crate::tui_support::{
    self, as_array_records, as_projects, capability_doc, format_scripts_payload,
    format_target_label, mutation_allowed, path_resolve, plain_char, wrap_all,
    CapabilityDoc, PinnedTarget, Phase, SelectItem, SelectList, ListKeyResult,
};

const PLUGIN_VERSION: &str = "0.4.0";
const ENTRYPOINT: &str = "scripts";
const LOG_VIEW_MAX_LINES: usize = 4000;

/// `tui-surfaces/v1` §6: below this width the docked `context` panel
/// collapses to an on-demand right-edge sheet.
const CONTEXT_BREAKPOINT_COLS: u16 = 92;
/// Desired docked/sheet width of the `context` panel.
const CONTEXT_COLS: u16 = 36;

/// Which panel owns keyboard focus on a list base view
/// (tui-surfaces/v1 §4). Expanded views (`Paged`, `RunDetail`) and
/// the modal overlay own all keys while on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Primary,
    Context,
}

/// Geometry of the panels drawn in the last frame, for mouse
/// hit-testing (tui-surfaces/v1 §5). Inner rects exclude the 1-cell
/// border of each panel block; `list_top`/`list_chrome` map a clicked
/// row back to a filtered-list position.
#[derive(Clone, Copy)]
struct PanelRects {
    /// Inner content rect of the `primary` list panel.
    primary_inner: Rect,
    /// Inner content rect of the `context` panel when visible
    /// (docked, or open as a narrow-width sheet).
    context_inner: Option<Rect>,
    /// Whether the context panel is currently docked (wide layout).
    context_docked: bool,
    /// `scroll_top` of the list at render time (filtered positions).
    list_top: usize,
    /// Rows reserved above the items (1 when the filter line shows).
    list_chrome: usize,
    /// Item rows actually rendered — clicks beyond this hit the
    /// position indicator or blank space and must not select.
    list_rows: usize,
}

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

/// Screens rendered as `primary` + `context` panels
/// (tui-surfaces/v1 §3). `Paged`/`RunDetail` are `expanded` views;
/// `modal` is the `overlay`.
fn is_panel_screen(s: &Screen) -> bool {
    matches!(
        s,
        Screen::Target(_) | Screen::ScriptList(_) | Screen::Runs(_)
    )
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
    /// Panel focus on list base views (tui-surfaces/v1 §4).
    focus: Focus,
    /// Scroll offset of the `context` panel content.
    context_scroll: usize,
    /// Narrow-width mode: whether the context `sheet` is open.
    context_sheet: bool,
    /// Panel geometry of the last rendered frame (mouse hit-testing).
    panels: Option<PanelRects>,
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
            focus: Focus::Primary,
            context_scroll: 0,
            context_sheet: false,
            panels: None,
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
        self.reset_panel_state();
    }

    fn pop(&mut self) {
        if self.stack.len() > 1 {
            self.stack.pop();
            self.reset_panel_state();
        }
    }

    /// Panel focus/scroll/sheet state is per-view: reset whenever the
    /// screen stack changes so a stale sheet cannot leak across views.
    fn reset_panel_state(&mut self) {
        self.focus = Focus::Primary;
        self.context_scroll = 0;
        self.context_sheet = false;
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
        let chunks = ratatui::layout::Layout::vertical([
            ratatui::layout::Constraint::Min(0),
            ratatui::layout::Constraint::Length(1),
        ])
        .split(area);
        self.render_screen(frame, chunks[0]);
        // `· ctx` marks context-panel focus on list surfaces
        // (tui-surfaces/v1 §4).
        let ctx_tag = if is_panel_screen(self.top())
            && (self.focus == Focus::Context || self.context_sheet)
        {
            " · ctx"
        } else {
            ""
        };
        let status = format!(
            "{}{}{}",
            if self.status_left.is_empty() {
                String::new()
            } else {
                format!("{}  ", self.status_left)
            },
            self.status_right,
            ctx_tag
        );
        frame.render_widget(
            ratatui::widgets::Paragraph::new(clip(&status, chunks[1].width as usize))
                .style(Style::default().add_modifier(Modifier::DIM)),
            chunks[1],
        );
        if self.modal.is_some() {
            self.render_modal(frame, area);
        }
    }

    /// Whether the top screen is a list surface with loaded data —
    /// those render as `primary` + `context` panels.
    fn top_panel_ready(&self) -> bool {
        match self.top() {
            Screen::Target(s) => s.phase == Phase::Ready,
            Screen::ScriptList(s) => s.phase == Phase::Ready,
            Screen::Runs(s) => s.phase == Phase::Ready,
            _ => false,
        }
    }

    /// `(scroll_top, filter_line_visible, filtered_len)` of the top
    /// panel screen's list — mouse hit-test geometry.
    fn top_list_state(&self) -> (usize, bool, usize) {
        match self.top() {
            Screen::Target(s) => (
                s.list.scroll_top(),
                s.list.filter_line_visible(),
                s.list.filtered_len(),
            ),
            Screen::ScriptList(s) => (
                s.list.scroll_top(),
                s.list.filter_line_visible(),
                s.list.filtered_len(),
            ),
            Screen::Runs(s) => (
                s.list.scroll_top(),
                s.list.filter_line_visible(),
                s.list.filtered_len(),
            ),
            _ => (0, false, 0),
        }
    }

    /// Border title of the `primary` panel for the top screen.
    fn panel_title(&self) -> String {
        match self.top() {
            Screen::Target(_) => "choose target".to_string(),
            Screen::ScriptList(s) => format!("scripts — {}", s.target.label),
            Screen::Runs(s) => format!("runs — {}", s.filter.label),
            _ => "view".to_string(),
        }
    }

    fn render_screen(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        // `primary` + `context` panels for loaded list surfaces
        // (tui-surfaces/v1 §3); expanded views and loading states keep
        // the full body.
        if is_panel_screen(self.top()) && self.top_panel_ready() {
            self.render_panels(frame, area);
            return;
        }
        self.panels = None;
        let width = area.width as usize;
        let height = area.height as usize;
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
                    );
                    // TS colors the error title/text red; loading_error_lines
                    // already does that for the error phase.
                    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
                    return;
                }
                let body = s.list.render(width, height);
                frame.render_widget(ratatui::widgets::Paragraph::new(body), area);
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
                    );
                    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
                    return;
                }
                let body = s.list.render(width, height);
                frame.render_widget(ratatui::widgets::Paragraph::new(body), area);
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
                    );
                    frame.render_widget(ratatui::widgets::Paragraph::new(lines), area);
                    return;
                }
                let body = s.list.render(width, height);
                frame.render_widget(ratatui::widgets::Paragraph::new(body), area);
            }
            Screen::Paged(s) => {
                // `expanded` view: bordered full-body frame
                // (tui-surfaces/v1 §3); the border carries the title.
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" expanded — {} ", sanitize_display(&s.title)));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                let lines = render_paged(
                    "",
                    &s.lines,
                    &mut s.scroll,
                    inner.width as usize,
                    inner.height as usize,
                );
                frame.render_widget(Paragraph::new(lines), inner);
            }
            Screen::RunDetail(s) => {
                let block = Block::default()
                    .borders(Borders::ALL)
                    .title(format!(" expanded — {} ", sanitize_display(&s.title)));
                let inner = block.inner(area);
                frame.render_widget(block, area);
                let lines = render_paged(
                    "",
                    &s.lines,
                    &mut s.scroll,
                    inner.width as usize,
                    inner.height as usize,
                );
                frame.render_widget(Paragraph::new(lines), inner);
            }
        }
    }

    /// `primary` + `context` panels for a loaded list surface
    /// (tui-surfaces/v1 §3/§6): docked when wide, an on-demand sheet
    /// when narrow. Records panel geometry for mouse hit-testing.
    fn render_panels(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let card = self.context_card();
        let title = self.panel_title();
        let layout = shell::context_layout(area, CONTEXT_BREAKPOINT_COLS, CONTEXT_COLS);
        let mut panels = PanelRects {
            primary_inner: area,
            context_inner: None,
            context_docked: false,
            list_top: 0,
            list_chrome: 0,
            list_rows: 0,
        };
        match layout {
            shell::PanelLayout::Docked { primary, context } => {
                panels.context_docked = true;
                panels.primary_inner = self.render_primary(
                    frame,
                    primary,
                    self.focus == Focus::Primary,
                    &title,
                    &mut panels,
                );
                let (t, lines) =
                    card.unwrap_or_else(|| ("context".to_string(), Vec::new()));
                panels.context_inner = Some(render_context_panel(
                    frame,
                    context,
                    self.focus == Focus::Context,
                    t,
                    lines,
                    &mut self.context_scroll,
                ));
            }
            shell::PanelLayout::Narrow { primary } => {
                let primary_focused =
                    self.focus == Focus::Primary && !self.context_sheet;
                panels.primary_inner = self.render_primary(
                    frame,
                    primary,
                    primary_focused,
                    &title,
                    &mut panels,
                );
                if self.context_sheet {
                    match shell::sheet_rect(area, CONTEXT_COLS) {
                        Some(sheet) => {
                            frame.render_widget(Clear, sheet);
                            let (t, lines) = card.unwrap_or_else(|| {
                                ("context".to_string(), Vec::new())
                            });
                            panels.context_inner = Some(render_context_panel(
                                frame,
                                sheet,
                                true,
                                t,
                                lines,
                                &mut self.context_scroll,
                            ));
                        }
                        None => {
                            // Too small for a sheet — close it honestly.
                            self.context_sheet = false;
                            self.focus = Focus::Primary;
                        }
                    }
                }
            }
        }
        // Reset focus state that outlived its panel.
        if self.focus == Focus::Context && panels.context_inner.is_none() {
            self.focus = Focus::Primary;
            self.context_sheet = false;
        }
        self.panels = Some(panels);
    }

    /// `primary` panel: bordered block whose border style marks focus.
    /// Renders the top screen's `SelectList` without its built-in
    /// detail column (the `context` panel carries it). Records
    /// hit-test geometry into `panels`; returns the inner rect.
    fn render_primary(
        &mut self,
        frame: &mut ratatui::Frame,
        area: Rect,
        focused: bool,
        title: &str,
        panels: &mut PanelRects,
    ) -> Rect {
        let border_style = if focused {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        let count = self.filtered_len_top();
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(border_style)
            .title(format!(" {} — {} ", title, count));
        let inner = block.inner(area);
        frame.render_widget(block, area);

        let lines = match self.top_mut() {
            Screen::Target(s) => s
                .list
                .render_list_only(inner.width as usize, inner.height as usize),
            Screen::ScriptList(s) => s
                .list
                .render_list_only(inner.width as usize, inner.height as usize),
            Screen::Runs(s) => s
                .list
                .render_list_only(inner.width as usize, inner.height as usize),
            _ => Vec::new(),
        };
        frame.render_widget(Paragraph::new(lines), inner);

        // Hit-test geometry: item rows start after the filter line and
        // number `min(visible, remaining)` — mirror SelectList::render.
        let (top, filter_visible, len) = self.top_list_state();
        panels.list_top = top;
        panels.list_chrome = usize::from(filter_visible);
        let chrome_impl = usize::from(filter_visible) + usize::from(len > 0);
        let visible = (inner.height as usize)
            .saturating_sub(chrome_impl + 1)
            .max(1);
        panels.list_rows = visible.min(len.saturating_sub(top));
        panels.primary_inner = inner;
        inner
    }

    fn render_modal(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        match self.modal.take() {
            Some(Modal::RepoPathPrompt { draft, label }) => {
                tui_support::render_prompt_box(frame, area, &label, &draft, "");
                self.modal = Some(Modal::RepoPathPrompt { draft, label });
            }
            Some(Modal::Select(mut sel)) => {
                let w = (area.width as usize * 3 / 5).clamp(30, 80);
                let h = (area.height as usize * 3 / 5).clamp(8, 20);
                let x = area.x + (area.width.saturating_sub(w as u16)) / 2;
                let y = area.y + (area.height.saturating_sub(h as u16)) / 2;
                let body = sel.list.render(w, h.saturating_sub(2));
                let mut lines: Vec<Line> = vec![Line::from(Span::styled(
                    format!(" {}", sel.title),
                    Style::default().add_modifier(Modifier::BOLD),
                ))];
                lines.extend(body);
                lines.truncate(h);
                while lines.len() < h {
                    lines.push(Line::from(""));
                }
                frame.render_widget(
                    ratatui::widgets::Paragraph::new(lines),
                    Rect::new(x, y, w as u16, h as u16),
                );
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
                tui_support::render_confirm_box(
                    frame,
                    area,
                    &title,
                    &target_lines,
                    &consequence,
                    danger,
                    &confirm_label,
                    "Cancel",
                    focus_confirm,
                );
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

    // --- panel focus / context card / mouse (tui-surfaces/v1) -------------------

    /// Whether the top screen's `/` filter is being edited — while it
    /// is, every key belongs to the list, never to panel focus.
    fn top_filtering(&self) -> bool {
        match self.top() {
            Screen::Target(s) => s.list.filtering(),
            Screen::ScriptList(s) => s.list.filtering(),
            Screen::Runs(s) => s.list.filtering(),
            _ => false,
        }
    }

    /// Tab/BackTab: cycle primary ↔ context focus; on narrow layouts
    /// Tab toggles the context sheet instead (§4/§6). Returns true
    /// when the key was consumed by panel navigation.
    fn panel_key(&mut self, ev: &KeyEvent) -> bool {
        if !is_panel_screen(self.top()) || self.top_filtering() {
            return false;
        }
        match ev.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_focus();
                return true;
            }
            KeyCode::Esc => {
                // Esc step-back: close the narrow sheet first, then
                // unfocus the context panel; only then does the key
                // reach the screen's own back/quit handling (§4).
                if self.context_sheet {
                    self.context_sheet = false;
                    self.focus = Focus::Primary;
                    return true;
                }
                if self.focus == Focus::Context {
                    self.focus = Focus::Primary;
                    return true;
                }
                return false;
            }
            _ => {}
        }
        if self.focus == Focus::Context {
            let delta = match ev.code {
                KeyCode::Up | KeyCode::Char('k') => Some(-1isize),
                KeyCode::Down | KeyCode::Char('j') => Some(1),
                KeyCode::PageUp => Some(-10),
                KeyCode::PageDown => Some(10),
                KeyCode::Home => {
                    self.context_scroll = 0;
                    return true;
                }
                KeyCode::End => {
                    self.context_scroll = usize::MAX;
                    return true;
                }
                _ => None,
            };
            if let Some(d) = delta {
                let plain = !ev
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                let is_char = matches!(ev.code, KeyCode::Char('j') | KeyCode::Char('k'));
                if !is_char || plain {
                    self.scroll_context(d);
                    return true;
                }
            }
        }
        false
    }

    fn toggle_focus(&mut self) {
        if self.panels.map(|p| !p.context_docked).unwrap_or(true) {
            self.context_sheet = !self.context_sheet;
            self.focus = if self.context_sheet {
                Focus::Context
            } else {
                Focus::Primary
            };
            return;
        }
        self.focus = match self.focus {
            Focus::Primary => Focus::Context,
            Focus::Context => Focus::Primary,
        };
    }

    fn scroll_context(&mut self, delta: isize) {
        if delta < 0 {
            self.context_scroll = self
                .context_scroll
                .saturating_sub(delta.unsigned_abs());
        } else {
            self.context_scroll += delta as usize;
        }
    }

    /// Filtered item count of the top panel screen's list.
    fn filtered_len_top(&self) -> usize {
        match self.top() {
            Screen::Target(s) => s.list.filtered_len(),
            Screen::ScriptList(s) => s.list.filtered_len(),
            Screen::Runs(s) => s.list.filtered_len(),
            _ => 0,
        }
    }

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

    /// Card lines describing a registered project (shared header for
    /// the target picker's project entries).
    fn project_card_lines(&self, p: &Project) -> Vec<String> {
        let mut lines = vec![
            format!("id: {}", p.id),
            format!("title: {}", p.title),
            format!("repos: {}", p.repos.len()),
        ];
        for r in &p.repos {
            lines.push(format!(
                "  {}{}",
                r.root,
                r.remote
                    .as_ref()
                    .map(|rem| format!(" ← {rem}"))
                    .unwrap_or_default()
            ));
        }
        lines.push(format!(
            "pinned: {} · archived: {}",
            p.pinned, p.archived
        ));
        lines.push(format!("created: {}", p.created_at));
        lines.push(format!("updated: {}", p.updated_at));
        lines
    }

    /// `context` panel card for the top list screen's selection:
    /// `(panel title, body lines)`. `None` for expanded views — they
    /// have no context panel.
    fn context_card(&self) -> Option<(String, Vec<String>)> {
        match self.top() {
            Screen::Target(s) => {
                if s.phase != Phase::Ready {
                    return None;
                }
                let Some(item) = s.list.current() else {
                    return Some((
                        "targets".to_string(),
                        vec![
                            "no projects registered — 'repo path…' still works".to_string(),
                            String::new(),
                            "enter — open · / — filter · R — reload".to_string(),
                        ],
                    ));
                };
                match &item.value {
                    TargetChoice::Project(p) => {
                        let mut lines = self.project_card_lines(p);
                        lines.push(String::new());
                        lines.push(
                            "enter — scripts for this project · / — filter".to_string(),
                        );
                        Some((
                            ellipsize(&sanitize_display(&p.title), 30),
                            lines,
                        ))
                    }
                    TargetChoice::RepoPath => Some((
                        "repo path…".to_string(),
                        vec![
                            "explicit repo path — scripts list/results/logs work".to_string(),
                            "for any git repo; run requires the repo to belong".to_string(),
                            "to a registered project".to_string(),
                            String::new(),
                            "enter — enter repo path".to_string(),
                        ],
                    )),
                    TargetChoice::AllRuns => Some((
                        "all runs".to_string(),
                        vec![
                            "every recorded script run across projects".to_string(),
                            "(scripts results, no filter)".to_string(),
                            String::new(),
                            "enter — open runs".to_string(),
                        ],
                    )),
                }
            }
            Screen::ScriptList(s) => {
                if s.phase != Phase::Ready {
                    return None;
                }
                let mut lines = vec![
                    format!("target: {}", s.target.label),
                ];
                if let Some(root) = &s.repo_root {
                    lines.push(format!("repo: {root}"));
                }
                if let Some(pid) = s
                    .resolved_project_id
                    .clone()
                    .or_else(|| s.target.project_id.clone())
                {
                    lines.push(format!("project: {pid}"));
                }
                lines.push(String::new());
                if let Some(item) = s.list.current() {
                    let sc = &item.value;
                    lines.push(format!("script: {}", sc.name));
                    lines.push(format!("id: {}", sc.id));
                    lines.push(format!("command: {}", sc.command));
                    lines.push(format!("source: {}", sc.source));
                    if !sc.flags.is_empty() {
                        lines.push(format!("flags: {}", sc.flags.join(", ")));
                    }
                    lines.push(String::new());
                    lines.push(
                        "enter — detail · x — run · R — runs · r — reload".to_string(),
                    );
                    Some((
                        format!("scripts — {}", sc.name),
                        lines,
                    ))
                } else {
                    lines.push("no scripts resolved for this target".to_string());
                    Some((format!("scripts — {}", s.target.label), lines))
                }
            }
            Screen::Runs(s) => {
                if s.phase != Phase::Ready {
                    return None;
                }
                let mut lines = vec![format!("filter: {}", s.filter.label)];
                lines.push(String::new());
                if let Some(item) = s.list.current() {
                    if let Some(run) = item.value.as_object() {
                        lines.push(format!("run: {}", run_summary(run)));
                        lines.push(format!(
                            "result: {}",
                            jstr(run.get("result"))
                                .unwrap_or_else(|| "unknown".to_string())
                        ));
                        lines.push(format!(
                            "exit: {}",
                            cell(run.get("exit_code"))
                        ));
                        lines.push(format!(
                            "repo: {}",
                            jstr(as_map(run.get("repo")).and_then(|r| r.get("root")))
                                .unwrap_or_else(|| "?".to_string())
                        ));
                        lines.push(format!(
                            "pane: {}",
                            jstr(run.get("pane_id"))
                                .unwrap_or_else(|| "?".to_string())
                        ));
                        lines.push(format!(
                            "started: {}",
                            jstr(run.get("started_at"))
                                .unwrap_or_else(|| "?".to_string())
                        ));
                        lines.push(String::new());
                        lines.push(
                            "enter — detail · s — stop · l — logs · r — reload".to_string(),
                        );
                        return Some((
                            ellipsize(&sanitize_display(&run_summary(run)), 30),
                            lines,
                        ));
                    }
                }
                lines.push("no runs recorded".to_string());
                Some((format!("runs — {}", s.filter.label), lines))
            }
            _ => None,
        }
    }

    /// Mouse handling (tui-surfaces/v1 §5): click selects a list row
    /// or focuses the context panel; wheel scrolls the focused panel
    /// (or the expanded view). The modal overlay ignores the pointer —
    /// every operation has a keyboard equivalent.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if self.modal.is_some() {
            return;
        }
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                if matches!(self.top(), Screen::Paged(_) | Screen::RunDetail(_)) {
                    match self.top_mut() {
                        Screen::Paged(s) => {
                            s.scroll = (s.scroll as isize + delta).max(0) as usize;
                        }
                        Screen::RunDetail(s) => {
                            s.scroll = (s.scroll as isize + delta).max(0) as usize;
                        }
                        _ => {}
                    }
                } else if is_panel_screen(self.top()) {
                    if self.focus == Focus::Context {
                        self.scroll_context(delta);
                    } else {
                        self.nudge_top_list(delta);
                    }
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if !is_panel_screen(self.top()) {
                    return;
                }
                let Some(p) = self.panels else { return };
                let inside = |r: Rect| {
                    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
                };
                if inside(p.primary_inner) {
                    let pos = (row - p.primary_inner.y) as usize;
                    if pos >= p.list_chrome && pos - p.list_chrome < p.list_rows {
                        let filtered_pos = p.list_top + (pos - p.list_chrome);
                        self.set_cursor_filtered(filtered_pos);
                        self.focus = Focus::Primary;
                    }
                } else if p.context_inner.map(inside).unwrap_or(false) {
                    self.focus = Focus::Context;
                    if !p.context_docked {
                        self.context_sheet = true;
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
        if self.panel_key(ev) {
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

// --- context panel renderer (tui-surfaces/v1 §3) ------------------------------------

fn render_context_panel(
    frame: &mut ratatui::Frame,
    area: Rect,
    focused: bool,
    title: String,
    lines: Vec<String>,
    scroll: &mut usize,
) -> Rect {
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(format!(" context — {} ", title));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let wrapped: Vec<Line> = lines
        .iter()
        .flat_map(|l| {
            wrap_text(&sanitize_display(l), inner.width as usize)
                .into_iter()
                .map(Line::from)
                .collect::<Vec<_>>()
        })
        .collect();
    let visible = (inner.height as usize).saturating_sub(1).max(1);
    let max_scroll = wrapped.len().saturating_sub(visible);
    if *scroll > max_scroll {
        *scroll = max_scroll;
    }
    let body_area = if max_scroll > 0 && inner.height > 1 {
        Rect {
            height: inner.height - 1,
            ..inner
        }
    } else {
        inner
    };
    frame.render_widget(
        Paragraph::new(wrapped).scroll((*scroll as u16, 0)),
        body_area,
    );
    if max_scroll > 0 {
        let hint = format!(" {}/{} ", *scroll + 1, max_scroll + 1);
        frame.render_widget(
            Paragraph::new(hint).style(Style::default().add_modifier(Modifier::DIM)),
            Rect {
                x: inner.x,
                y: inner.y + inner.height.saturating_sub(1),
                width: inner.width,
                height: 1,
            },
        );
    }
    inner
}

// --- paged renderer (PagedTextView.render port) ---------------------------------------------

fn render_paged(
    title: &str,
    source: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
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
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    for v in &view {
        lines.push(Line::from(clip(v, width)));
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
        Style::default().add_modifier(Modifier::DIM),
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
