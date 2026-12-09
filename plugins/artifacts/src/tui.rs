//! rebuildup.artifacts interactive TUI — `herdr-plugins.tui-surfaces/v2`
//! (contract docs/contracts/tui/surfaces-v2.md, ADR-0039, issue #455).
//! Rust port of `plugins/artifacts/src/tui.ts` + `tui-views.ts`.
//!
//! Two entry modes, both argv-only (no shell):
//!
//!   artifacts tui open   — `open` action helper: pins the origin
//!                          context and calls `plugin.pane.open`
//!                          (placement "tab"), then exits promptly.
//!   artifacts tui main   — pane entrypoint (`[[panes]] id="main"`):
//!                          the interactive artifact registry browser
//!                          (list/search/detail/verify +
//!                          register/deliver/delete/gc).
//!
//! Identity: the launch context is pinned once (resolve_pinned_target)
//! and forwarded as HERDR_TUI_* env pins; every read/mutation goes
//! through the plugin's own CLI command cores in-process — the same
//! contract CLI/MCP/GUI consumers use, so behavior cannot drift.
//! HERDR_PANE_ID is the UI pane's own surface identity and is NEVER
//! used as a target. Non-TTY stdin degrades to a plain-text artifact
//! list — never a fake UI.
//!
//! Safety-contract mapping (tui-v1 §5 / ADR-0033 §3):
//! - read-only open: loads run only `list`/`get` — reads.
//! - explicit target: mutations name the artifact id (+ pane for
//!   deliver) resolved from pinned context or in-UI selection.
//! - stale generation: `revalidate` re-reads `get <id>` before
//!   delete/deliver and compares sha256/created_at/resolved_path; a
//!   vanished or changed artifact aborts `stale`, never silently
//!   retargets.
//! - mutation gating: `mutation_allowed` against the `capability`
//!   document; denied ops render disabled-with-reason.
//! - irreversible confirmation: confirm screens show exact target +
//!   consequence for register/delete/deliver/gc; delete of a
//!   referenced artifact requires a second explicit force confirm;
//!   gc defaults to dry-run preview before any collection.
//! - terminal preview: metadata + resolved path only — the plugin
//!   never renders payload bytes (ADR-0024); html/image/pdf get an
//!   explicit "open externally" affordance, never an implied browser.
//! - honest unsupported: CLI/socket failures render their real
//!   `kind: message`, never a fabricated success.
//! - every untrusted string is `sanitize_display`ed before render
//!   (tui-v1 §5.10).

use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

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
use unicode_width::UnicodeWidthStr;

use hoxay_tui::console::{
    console_bands, context_strip, fit_hint_text as fit_console_hint_text,
    group_header as console_group_header, master_detail, render_list_row, resize_hint, Badge,
    ListRow, RowAction, WidthMode,
};
use hoxay_tui::elements::{
    button, dialog_footer, dialog_header, pad_row, ButtonKind, HitId, HitMap,
};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::ellipsize;
use hoxay_tui::theme::Theme;

use crate::model::js_date_parse_ms;
use crate::tui_model::{
    self, artifact_select_item, as_artifact, as_artifacts, build_pane_open_params, error_line,
    format_deliver_result, format_gc_payload, format_index_meta, format_target_label,
    format_verify_payload, human_bytes, mutation_allowed, open_artifacts_pane,
    resolve_pinned_target, run_artifacts_cli, ArtifactView, CliError, PinnedTarget, KIND_CHOICES,
    STORAGE_CHOICES,
};

// --- argv entry ----------------------------------------------------------------

pub fn run(args: &[String]) -> ! {
    let command = args.first().map(|s| s.as_str()).unwrap_or("main");
    let code = match command {
        "open" => run_open(),
        "main" => run_main(),
        "--help" | "-h" | "help" => {
            println!(
                "usage: artifacts tui <open|main>\n  open — `open` action helper: plugin.pane.open (tab) for the TUI\n  main — interactive pane entrypoint (default)"
            );
            0
        }
        other => {
            eprintln!("unknown tui command: {}", other);
            2
        }
    };
    std::process::exit(code);
}

fn run_open() -> i32 {
    let target = resolve_pinned_target();
    let params = build_pane_open_params(&target);
    match open_artifacts_pane(&params) {
        Ok(result) => {
            println!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": true,
                    "plugin": "rebuildup.artifacts",
                    "pane": result,
                }))
                .unwrap_or_default()
            );
            0
        }
        Err((kind, message)) => {
            eprintln!(
                "{}",
                serde_json::to_string(&json!({
                    "ok": false,
                    "error": { "kind": kind, "message": message },
                }))
                .unwrap_or_default()
            );
            1
        }
    }
}

// --- plain-text fallback ---------------------------------------------------------

/// Plain-text fallback for non-TTY stdin (pipes/CI): honest, read-only.
fn render_plain_list() -> i32 {
    let result = run_artifacts_cli(&["list".to_string(), "--limit".to_string(), "0".to_string()]);
    match result {
        Ok(payload) => {
            let artifacts = as_artifacts(payload.get("artifacts").unwrap_or(&Value::Null));
            let stdout = io::stdout();
            let mut out = stdout.lock();
            if artifacts.is_empty() {
                let _ = writeln!(out, "artifacts: registry empty");
            }
            for artifact in &artifacts {
                let item = artifact_select_item(artifact);
                let _ = writeln!(out, "{}", sanitize_display(&item.label));
                for line in item.detail.lines() {
                    let _ = writeln!(out, "\t{}", sanitize_display(line));
                }
            }
            let _ = writeln!(
                out,
                "hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: artifacts <cmd>"
            );
            0
        }
        Err(e) => {
            eprintln!("artifacts tui: {}", e.message);
            1
        }
    }
}

// --- screen model -----------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Loading,
    Ready,
    Error,
    Missing,
}

/// One option row in a select screen.
#[derive(Clone)]
struct SelectOption {
    value: String,
    label: String,
    detail: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlowKind {
    Search,
    Register,
    GcIso,
    DeliverKind,
    DeliverPane,
    DeliverNote,
}

/// What a confirm screen executes on accept.
#[derive(Clone)]
enum ConfirmAction {
    /// Run a CLI argv, then optional follow-ups.
    Cli {
        args: Vec<String>,
        label: String,
        ok_status: Option<String>,
        reload: bool,
        changed: bool,
        /// Status line is derived from `payload.artifact` (register).
        register_result: bool,
    },
    /// Delete-flow step machine (needs structured error inspection).
    Delete(DeleteFlow),
    /// Deliver-flow send step.
    DeliverSend(DeliverFlow),
    /// Deliver: pinned origin pane accepted as target.
    DeliverPanePinned,
    /// Gc apply step.
    GcApply { older_than: String },
    /// Stale-generation drift accepted: store fresh record and resume.
    RevalidateAccept {
        fresh: ArtifactView,
        resume: Box<ConfirmAction>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RegStep {
    Path,
    Kind,
    Storage,
    Title,
    Refs,
}

#[derive(Clone)]
struct RegisterFlow {
    step: RegStep,
    source_path: String,
    kind: String,
    storage: String,
    title: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DelStep {
    /// First confirm accepted; revalidate then attempt delete.
    Initial,
    /// Force confirm accepted; run delete --force.
    Force,
}

#[derive(Clone)]
struct DeleteFlow {
    step: DelStep,
    artifact_id: String,
    /// Record shown when the flow started (revalidate baseline) or the
    /// freshly revalidated record once `validated` is set.
    fresh: Option<ArtifactView>,
    /// True once revalidation completed (or was bypassed by
    /// RevalidateAccept) — skips a second re-read.
    validated: bool,
}

#[derive(Clone)]
struct DeliverFlow {
    artifact_id: String,
    /// "agent" | "pane"
    kind: String,
    pane_id: String,
    note: String,
    /// Revalidated artifact snapshot for display + baseline compare.
    fresh: Option<ArtifactView>,
    validated: bool,
}

enum Screen {
    Main,
    Detail {
        artifact_id: String,
        artifact: Option<ArtifactView>,
        phase: Phase,
        error: String,
        scroll: usize,
    },
    /// Single-line text prompt.
    Prompt {
        flow: FlowKind,
        draft: String,
        cursor: usize,
        label: String,
        placeholder: String,
    },
    /// Option picker.
    Select {
        flow: FlowKind,
        options: Vec<SelectOption>,
        cursor: usize,
    },
    Confirm {
        title: String,
        target_lines: Vec<String>,
        consequence: String,
        confirm_label: String,
        cancel_label: String,
        danger: bool,
        focus_confirm: bool,
        /// On cancel, re-read the underlying detail view (stale-refresh).
        cancel_refresh: bool,
        /// On cancel, push this prompt screen instead of just popping.
        cancel_prompt: Option<FlowKind>,
        action: ConfirmAction,
    },
    /// Read-only scrollable detail (verify/gc/deliver results).
    ScrollDetail {
        title: String,
        lines: Vec<String>,
        scroll: usize,
    },
    Help,
}

// --- pointer hit ids (tui-surfaces/v2 §5) -------------------------------------
//
// Console chips use ids 1..; list rows use `HIT_ITEM_BASE + filtered
// position`; modal overlay controls use the 200/300 ranges.
const HIT_REGISTER: HitId = 1;
const HIT_GC: HitId = 2;
const HIT_VERIFY: HitId = 3;
const HIT_SEARCH: HitId = 4;
const HIT_REFRESH: HitId = 5;
const HIT_ITEM_BASE: HitId = 100;
const HIT_CONFIRM_YES: HitId = 200;
const HIT_CONFIRM_NO: HitId = 201;
const HIT_SELECT_BASE: HitId = 300;
const HIT_DETAIL_OPEN: HitId = 400;
const HIT_DETAIL_VERIFY: HitId = 401;
const HIT_DETAIL_DELIVER: HitId = 402;
const HIT_DETAIL_DELETE: HitId = 403;
const HIT_DETAIL_REFRESH: HitId = 404;

/// Overlay-type screens render as modal boxes over the suspended
/// base screen (tui-surfaces/v2 §3.1 `overlay`).
fn is_overlay_screen(screen: &Screen) -> bool {
    matches!(
        screen,
        Screen::Prompt { .. } | Screen::Select { .. } | Screen::Confirm { .. } | Screen::Help
    )
}

struct App {
    ctx: PinnedTarget,
    capability: Option<Value>,
    screens: Vec<Screen>,
    // main-list state (mirrors packages/tui SelectList)
    items: Vec<tui_model::ArtifactItem>,
    meta_lines: Vec<String>,
    search_query: Option<String>,
    phase: Phase,
    error_text: String,
    cursor: usize,
    scroll_top: usize,
    filter_mode: bool,
    filter_draft: String,
    committed_filter: String,
    status: String,
    // pending multi-step flows
    pending_register: Option<RegisterFlow>,
    pending_deliver: Option<DeliverFlow>,
    last_ctrl_c: Option<Instant>,
    /// Pointer hit regions recorded during the last render (v2 §5).
    hits: HitMap,
    theme: Theme,
}

impl App {
    fn new(ctx: PinnedTarget, capability: Option<Value>) -> Self {
        App {
            ctx,
            capability,
            screens: vec![Screen::Main],
            items: Vec::new(),
            meta_lines: Vec::new(),
            search_query: None,
            phase: Phase::Loading,
            error_text: String::new(),
            cursor: 0,
            scroll_top: 0,
            filter_mode: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            status: "loading…".to_string(),
            pending_register: None,
            pending_deliver: None,
            last_ctrl_c: None,
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        }
    }

    fn push(&mut self, s: Screen) {
        self.screens.push(s);
    }

    fn pop(&mut self) {
        if self.screens.len() > 1 {
            self.screens.pop();
        }
    }

    // --- domain bridge ---------------------------------------------------------

    /// Run a CLI argv; Ok(payload) or status line set + None.
    fn run_op(&mut self, label: &str, args: &[&str]) -> Option<Value> {
        self.status = format!("running: {}…", label);
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match run_artifacts_cli(&owned) {
            Ok(payload) => {
                self.status.clear();
                Some(payload)
            }
            Err(e) => {
                self.status = format!("{} failed: {}", label, error_line(&e));
                None
            }
        }
    }

    /// Run a CLI argv preserving the structured error for kind branching.
    fn run_op_detailed(
        &mut self,
        label: &str,
        args: &[&str],
        silent: bool,
    ) -> Result<Value, CliError> {
        self.status = format!("running: {}…", label);
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        match run_artifacts_cli(&owned) {
            Ok(payload) => {
                self.status.clear();
                Ok(payload)
            }
            Err(e) => {
                if !silent {
                    self.status = format!("{} failed: {}", label, error_line(&e));
                }
                Err(e)
            }
        }
    }

    fn gate(&mut self, command: &str) -> bool {
        let gate = mutation_allowed(self.capability.as_ref(), command);
        if !gate.allowed {
            self.status = format!(
                "mutations disabled: {}",
                gate.reason.unwrap_or_else(|| command.to_string())
            );
            return false;
        }
        true
    }

    // --- list load ---------------------------------------------------------------

    fn load_list(&mut self) {
        self.phase = Phase::Loading;
        match self.run_op_quiet(&["list", "--limit", "0"]) {
            Ok(payload) => {
                self.items = as_artifacts(payload.get("artifacts").unwrap_or(&Value::Null))
                    .iter()
                    .map(artifact_select_item)
                    .collect();
                self.meta_lines = format_index_meta(&payload);
                self.search_query = None;
                self.phase = Phase::Ready;
                self.status.clear();
                self.error_text.clear();
                self.clamp_cursor();
            }
            Err(e) => {
                self.phase = Phase::Error;
                self.error_text = error_line(&e);
                self.status = "list failed — R to retry".to_string();
            }
        }
    }

    /// run_op without the "running:" status flicker for loads.
    fn run_op_quiet(&mut self, args: &[&str]) -> Result<Value, CliError> {
        let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        run_artifacts_cli(&owned)
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = if self.filter_mode {
            self.filter_draft.trim().to_lowercase()
        } else {
            self.committed_filter.trim().to_lowercase()
        };
        let mut out = Vec::new();
        if q.is_empty() {
            out.extend(0..self.items.len());
        } else {
            for (i, item) in self.items.iter().enumerate() {
                let hay = format!("{} {}", item.label, item.detail).to_lowercase();
                if hay.contains(&q) {
                    out.push(i);
                }
            }
        }
        // Health-first ordering (tui-visual-v2 §3.12.1): missing and
        // stale surface before healthy; payload order is stable inside
        // each group.
        out.sort_by_key(|&i| health_rank(&self.items[i].artifact));
        out
    }

    fn move_cursor(&mut self, delta: isize) {
        let n = self.filtered_indices().len();
        if n == 0 {
            return;
        }
        // cursor is an index into the *filtered* list; no disabled items.
        self.cursor = (self.cursor as isize + delta).rem_euclid(n as isize) as usize;
    }

    fn clamp_cursor(&mut self) {
        let n = self.filtered_indices().len();
        if self.cursor >= n {
            self.cursor = n.saturating_sub(1);
        }
        if self.scroll_top > n.saturating_sub(1) {
            self.scroll_top = n.saturating_sub(1);
        }
    }

    fn current_artifact(&self) -> Option<ArtifactView> {
        self.filtered_indices()
            .get(self.cursor)
            .and_then(|i| self.items.get(*i))
            .map(|it| it.artifact.clone())
    }

    /// §3.12.2 detail pane: selected artifact summary — name, kind ·
    /// size · mime, full path, refs and warnings. Long values clip at
    /// the pane edge; the full detail canvas stays behind `enter`.
    fn render_selected_summary(&self, frame: &mut ratatui::Frame, rect: Rect) {
        let theme = &self.theme;
        let Some(a) = self
            .filtered_indices()
            .get(self.cursor)
            .and_then(|i| self.items.get(*i))
            .map(|it| &it.artifact)
        else {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(" select an artifact", theme.muted))),
                rect,
            );
            return;
        };
        let name = match &a.title {
            Some(t) => sanitize_display(t),
            None => artifact_filename(&a.resolved_path)
                .unwrap_or_else(|| sanitize_display(&a.artifact_id)),
        };
        let mut lines: Vec<Line<'static>> = vec![
            Line::from(Span::styled(
                format!(" {}", name),
                theme.foreground.add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("  {} · {}", a.kind, human_bytes(a.size)),
                theme.muted,
            )),
            Line::from(Span::styled(
                format!("  {}", sanitize_display(&a.artifact_id)),
                theme.muted,
            )),
        ];
        if !a.mime.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  mime {}", sanitize_display(&a.mime)),
                theme.muted,
            )));
        }
        lines.push(Line::from(Span::styled(" path", theme.muted)));
        lines.push(Line::from(Span::styled(
            format!("  {}", sanitize_display(&a.resolved_path)),
            theme.foreground,
        )));
        let mut state = Vec::new();
        if a.missing_ref {
            state.push(("missing", theme.error));
        }
        if a.owner_stale {
            state.push(("stale", theme.warning));
        }
        if a.oversize {
            state.push(("oversize", theme.warning));
        }
        if !state.is_empty() {
            lines.push(Line::from(
                state
                    .into_iter()
                    .map(|(w, s)| Span::styled(format!(" {}", w), s))
                    .collect::<Vec<_>>(),
            ));
        }
        if !a.refs.is_empty() {
            lines.push(Line::from(Span::styled(
                format!(" refs ({})", a.refs.len()),
                theme.muted,
            )));
            for r in a.refs.iter().take(8) {
                lines.push(Line::from(Span::styled(
                    format!("  {}", sanitize_display(r)),
                    theme.foreground,
                )));
            }
        }
        if !a.warnings.is_empty() {
            lines.push(Line::from(Span::styled(" warnings", theme.warning)));
            for w in a.warnings.iter().take(8) {
                lines.push(Line::from(Span::styled(
                    format!("  {}", sanitize_display(w)),
                    theme.warning,
                )));
            }
        }
        frame.render_widget(Paragraph::new(lines), rect);
    }

    /// Select the item at filtered position `pos` (mouse click).
    fn select_filtered_position(&mut self, pos: usize) {
        let n = self.filtered_indices().len();
        if n > 0 {
            self.cursor = pos.min(n - 1);
        }
    }

    /// Filtered item count for the console header.
    fn filtered_len(&self) -> usize {
        self.filtered_indices().len()
    }

    /// Mouse handling (tui-surfaces/v2 §5): console hit regions select
    /// rows and activate chips; the wheel scrolls the top `expanded`
    /// view or nudges the console selection. Modal overlays take their
    /// hits from `render_overlay` (confirm buttons, select rows).
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        let (col, row) = (mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match self.screens.last_mut() {
                    Some(Screen::Detail { scroll, .. })
                    | Some(Screen::ScrollDetail { scroll, .. }) => {
                        *scroll = (*scroll as isize + delta).max(0) as usize;
                        return;
                    }
                    _ => {}
                }
                if matches!(self.screens.last(), Some(Screen::Main)) {
                    self.move_cursor(delta);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(id) = self.hits.hit(col, row) else {
                    return;
                };
                if matches!(self.screens.last(), Some(Screen::Main)) {
                    self.dispatch_hit(id);
                } else {
                    self.dispatch_overlay_hit(id);
                }
            }
            _ => {}
        }
    }

    /// Dispatch a console hit id recorded during `render_console`.
    fn dispatch_hit(&mut self, id: HitId) {
        if id == HIT_REGISTER {
            self.register_flow();
            return;
        }
        if id == HIT_GC {
            self.gc_flow();
            return;
        }
        if id == HIT_VERIFY {
            self.verify_all_flow();
            return;
        }
        if id == HIT_SEARCH {
            self.search_flow();
            return;
        }
        if id == HIT_REFRESH {
            self.load_list();
            return;
        }
        if id >= HIT_ITEM_BASE {
            // Rows record their FILTERED position; selection is by
            // filtered position too.
            self.select_filtered_position((id - HIT_ITEM_BASE) as usize);
        }
    }

    /// Dispatch a modal-overlay hit id recorded by `render_overlay`:
    /// confirm buttons activate directly, select rows choose the
    /// option under the pointer.
    fn dispatch_overlay_hit(&mut self, id: HitId) {
        if matches!(self.screens.last(), Some(Screen::Confirm { .. })) {
            if id == HIT_CONFIRM_YES {
                let action = match self.screens.pop() {
                    Some(Screen::Confirm { action, .. }) => action,
                    _ => return,
                };
                self.confirm_accept(action);
            } else if id == HIT_CONFIRM_NO {
                self.confirm_cancel();
            }
            return;
        }
        // Detail action buttons recorded by `render_detail`.
        if matches!(self.screens.last(), Some(Screen::Detail { .. })) {
            enum DetailHit {
                Open(ArtifactView),
                Verify(String),
                Deliver(ArtifactView),
                Delete(ArtifactView),
                Reload,
            }
            let action = match self.screens.last() {
                Some(Screen::Detail {
                    artifact,
                    phase,
                    artifact_id,
                    ..
                }) if *phase == Phase::Ready => match id {
                    HIT_DETAIL_OPEN => artifact.clone().map(DetailHit::Open),
                    HIT_DETAIL_VERIFY => Some(DetailHit::Verify(artifact_id.clone())),
                    HIT_DETAIL_DELIVER => artifact.clone().map(DetailHit::Deliver),
                    HIT_DETAIL_DELETE => artifact.clone().map(DetailHit::Delete),
                    HIT_DETAIL_REFRESH => Some(DetailHit::Reload),
                    _ => None,
                },
                _ => None,
            };
            match action {
                Some(DetailHit::Open(a)) => self.open_external(&a),
                Some(DetailHit::Verify(id)) => self.detail_verify(&id),
                Some(DetailHit::Deliver(a)) => {
                    if self.gate("deliver") {
                        self.detail_deliver(&a);
                    }
                }
                Some(DetailHit::Delete(a)) => {
                    if self.gate("delete") {
                        self.detail_delete(&a);
                    }
                }
                Some(DetailHit::Reload) => self.detail_load(),
                None => {}
            }
            return;
        }
        let Some(Screen::Select {
            options,
            cursor,
            flow,
            ..
        }) = self.screens.last_mut()
        else {
            return;
        };
        if id < HIT_SELECT_BASE {
            return;
        }
        let idx = (id - HIT_SELECT_BASE) as usize;
        if idx >= options.len() {
            return;
        }
        *cursor = idx;
        let value = options[idx].value.clone();
        let flow = *flow;
        self.pop();
        match flow {
            FlowKind::Register => self.register_advance_select(&value),
            FlowKind::DeliverKind => self.deliver_select_kind(&value),
            _ => {}
        }
    }

    /// v2 console (tui-visual-v2 §2.1/§3.12): four bands — context
    /// strip with target identity + registry counts and the surface
    /// actions (register / gc / verify / search / refresh, mutations
    /// capability-gated, shedding right-to-left), scope strip with the
    /// `/` filter field, committed filter/search banner, index
    /// warnings, or the selected artifact's id+path preview, body rows
    /// via `render_list_row` (title primary — full id only when
    /// untitled — `kind · size` muted, health badges), status strip
    /// with boundary-safe hints and scroll position. Mutations keep
    /// their v1 flows (prompt/select/confirm overlays); this surface
    /// only projects them.
    fn render_console(&mut self, frame: &mut ratatui::Frame, area: Rect) {
        let theme = self.theme.clone();
        let Some(bands) = console_bands(area) else {
            frame.render_widget(Paragraph::new(resize_hint(area, &theme)), area);
            return;
        };
        let ready = matches!(self.phase, Phase::Ready);
        let width = bands.context.width;

        // --- context strip: identity · counts + surface actions ------
        let target_label = sanitize_display(&format_target_label(&self.ctx));
        let count = if ready {
            format!("{}/{}", self.filtered_len(), self.items.len())
        } else {
            "loading…".to_string()
        };
        let left = vec![Span::styled(
            format!(" artifacts — {} · {} ", target_label, count),
            theme.foreground.add_modifier(Modifier::BOLD),
        )];
        let reg_gate = mutation_allowed(self.capability.as_ref(), "register");
        let gc_gate = mutation_allowed(self.capability.as_ref(), "gc");
        let actions = vec![
            RowAction::secondary("register", reg_gate.allowed),
            RowAction::secondary("gc", gc_gate.allowed),
            RowAction::secondary("verify", true),
            RowAction::secondary("search", true),
            RowAction::secondary("refresh", true),
        ];
        let ctx_hits = [HIT_REGISTER, HIT_GC, HIT_VERIFY, HIT_SEARCH, HIT_REFRESH];
        let (strip, rects) = context_strip(left, &actions, width, &theme);
        frame.render_widget(Paragraph::new(strip), bands.context);
        for ((x, w), id) in rects.iter().zip(ctx_hits) {
            self.hits
                .push(id, Rect::new(bands.context.x + x, bands.context.y, *w, 1));
        }

        // --- scope strip: filter field or honest scope -----------------
        let scope_line = if self.filter_mode {
            Line::from(vec![
                Span::styled(" / ", theme.primary),
                Span::styled(
                    format!("{}▏", sanitize_display(&self.filter_draft)),
                    theme.primary,
                ),
            ])
        } else if !self.committed_filter.is_empty() {
            Line::from(Span::styled(
                format!(" filter: {}", sanitize_display(&self.committed_filter)),
                theme.primary,
            ))
        } else if let Some(q) = &self.search_query {
            Line::from(Span::styled(
                format!(" search \"{}\"", sanitize_display(q)),
                theme.primary,
            ))
        } else if !self.meta_lines.is_empty() {
            // Index warnings outrank the selection preview — they are
            // the honest scope notice for the whole registry.
            let mut text = sanitize_display(&self.meta_lines[0]);
            if self.meta_lines.len() > 1 {
                text.push_str(&format!("  +{}", self.meta_lines.len() - 1));
            }
            Line::from(Span::styled(
                format!(" {}", ellipsize(&text, width as usize - 1)),
                theme.warning,
            ))
        } else {
            // §3.12.1: no selected-row echo strip — the scope band
            // carries scope state only (transient status when present).
            let summary = sanitize_display(&self.status);
            Line::from(Span::styled(
                format!(" {}", ellipsize(&summary, width as usize - 1)),
                theme.muted,
            ))
        };
        frame.render_widget(Paragraph::new(scope_line), bands.scope);

        // --- body: artifact rows ---------------------------------------
        let body = bands.body;
        let body_h = body.height as usize;
        if body_h == 0 {
            return;
        }
        if !ready {
            let mut lines: Vec<Line<'static>> = Vec::new();
            match self.phase {
                Phase::Loading => {
                    lines.push(Line::from(Span::styled(" loading artifacts…", theme.muted)))
                }
                Phase::Missing => {
                    lines.push(Line::from(Span::styled(" artifact not found", theme.muted)))
                }
                Phase::Error => {
                    lines.push(Line::from(vec![
                        Span::styled(" ✗ ", theme.error),
                        Span::styled("failed to load — R to retry", theme.error),
                    ]));
                    if !self.error_text.is_empty() {
                        lines.push(Line::from(Span::styled(
                            clip(&sanitize_display(&self.error_text), width as usize),
                            theme.error,
                        )));
                    }
                }
                Phase::Ready => {}
            }
            frame.render_widget(Paragraph::new(lines), body);
            return;
        }

        let filtered = self.filtered_indices();
        let n = filtered.len();
        self.clamp_cursor();

        if n == 0 {
            let empty = match self.search_query {
                Some(_) => "no matches — / clears the filter, s new search",
                None => "registry empty — n register an artifact",
            };
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(format!(" {}", empty), theme.muted))),
                body,
            );
            return;
        }

        // §3.12.1 plan: health groups (missing → stale → healthy) as
        // headers; scroll/cursor operate in plan-row units.
        let mut counts = [0usize; 3];
        for &i in &filtered {
            counts[health_rank(&self.items[i].artifact) as usize] += 1;
        }
        let mut plan: Vec<PlanRow> = Vec::new();
        let mut plan_index_of_pos = vec![0usize; n];
        let mut current_rank = usize::MAX;
        for (pos, &item_idx) in filtered.iter().enumerate() {
            let rank = health_rank(&self.items[item_idx].artifact) as usize;
            if rank != current_rank {
                plan.push(PlanRow::Group(rank));
                current_rank = rank;
            }
            plan_index_of_pos[pos] = plan.len();
            plan.push(PlanRow::Item { item_idx, pos });
        }
        let cursor_plan = plan_index_of_pos[self.cursor];
        if cursor_plan < self.scroll_top {
            self.scroll_top = cursor_plan;
        } else if cursor_plan >= self.scroll_top + body_h {
            self.scroll_top = cursor_plan + 1 - body_h;
        }
        self.scroll_top = self.scroll_top.min(plan.len().saturating_sub(1));

        // §3.12.2: ≥92 cols → master/detail; list left, selected
        // artifact summary right.
        let panes = if WidthMode::for_width(body.width).master_detail() {
            master_detail(body, (body.width as f64 * 0.45) as u16)
        } else {
            None
        };
        let (list_rect, detail_rect) = match panes {
            Some((l, d)) => (l, Some(d)),
            None => (body, None),
        };

        for (view_pos, row) in plan.iter().skip(self.scroll_top).take(body_h).enumerate() {
            let ry = list_rect.y + view_pos as u16;
            match row {
                PlanRow::Group(rank) => {
                    let (label, style) = match rank {
                        0 => ("missing", theme.error),
                        1 => ("stale", theme.warning),
                        _ => ("healthy", theme.muted),
                    };
                    let (line, _) = console_group_header(
                        label,
                        counts[*rank],
                        style,
                        None,
                        list_rect.width,
                        &theme,
                    );
                    frame.render_widget(
                        Paragraph::new(line),
                        Rect::new(list_rect.x, ry, list_rect.width, 1),
                    );
                }
                PlanRow::Item { item_idx, pos } => {
                    let item = &self.items[*item_idx];
                    let is_sel = *pos == self.cursor;
                    let a = &item.artifact;
                    // §3.12.1 row anatomy: title primary, filename
                    // fallback before the artifact id; `kind · size`
                    // muted. The artifact id itself stays in the
                    // detail pane — list rows never repeat it when a
                    // human label exists. Health state lives on the
                    // group header, rows keep only exceptional
                    // per-row badges.
                    let (primary, primary_style) = match &a.title {
                        Some(t) => (sanitize_display(t), None),
                        None => match artifact_filename(&a.resolved_path) {
                            Some(name) => (name, None),
                            None => (sanitize_display(&a.artifact_id), Some(theme.muted)),
                        },
                    };
                    let mut row = ListRow::new(&primary);
                    row.primary_style = primary_style;
                    row.marker = Some((
                        if is_sel { "▌ " } else { "  " }.to_string(),
                        if is_sel { theme.primary } else { theme.muted },
                    ));
                    row.metadata = format!("{} · {}", a.kind, human_bytes(a.size));
                    if !a.refs.is_empty() {
                        row.badges.push(Badge::plain(
                            &format!("refs:{}", a.refs.len()),
                            theme.info,
                            40,
                        ));
                    }
                    if !a.warnings.is_empty() {
                        // Human label on the row; the raw warning codes
                        // render in the detail pane.
                        let n = a.warnings.len();
                        row.badges.push(Badge::new(
                            "⚠",
                            &format!("{} warning{}", n, if n == 1 { "" } else { "s" }),
                            theme.warning,
                            30,
                        ));
                    }
                    if a.oversize {
                        row.badges
                            .push(Badge::new("!", "oversize", theme.warning, 20));
                    }
                    row.selected = is_sel;
                    let composed = render_list_row(&row, list_rect.width, &theme);
                    // Full-row click target first — later hits win via
                    // topmost resolution.
                    self.hits.push(
                        HIT_ITEM_BASE + *pos as HitId,
                        Rect::new(list_rect.x, ry, list_rect.width, 1),
                    );
                    frame.render_widget(
                        Paragraph::new(composed.line),
                        Rect {
                            x: list_rect.x,
                            y: ry,
                            width: list_rect.width,
                            height: 1,
                        },
                    );
                }
            }
        }

        if let Some(detail) = detail_rect {
            self.render_selected_summary(frame, detail);
        }

        // --- status strip: hints + scroll position ---------------------
        let hint = if self.filter_mode {
            "/ filter — enter apply · esc cancel".to_string()
        } else {
            "enter detail · / filter · s search · n register · g gc · v verify · r refresh · ? help · q quit"
                .to_string()
        };
        let pos = if n > body_h {
            format!(" {}/{} ", self.cursor + 1, n)
        } else {
            String::new()
        };
        let hint_budget = (body.width as usize).saturating_sub(pos.len() + 1);
        let fitted = fit_console_hint_text(&hint, hint_budget.max(10) as u16);
        let mut fspans = vec![Span::styled(format!(" {}", fitted), theme.muted)];
        if !pos.is_empty() {
            let used: usize = fspans.iter().map(|s| text_w(&s.content)).sum();
            let gap = (body.width as usize).saturating_sub(used + pos.len());
            fspans.push(Span::raw(" ".repeat(gap)));
            fspans.push(Span::styled(pos, theme.muted));
        }
        frame.render_widget(Paragraph::new(Line::from(fspans)), bands.status);
    }

    // --- detail view ----------------------------------------------------------------

    fn open_detail(&mut self, artifact: &ArtifactView) {
        self.push(Screen::Detail {
            artifact_id: artifact.artifact_id.clone(),
            artifact: Some(artifact.clone()),
            phase: Phase::Ready,
            error: String::new(),
            scroll: 0,
        });
        self.detail_load();
    }

    fn detail_load(&mut self) {
        let Some(Screen::Detail {
            artifact_id,
            artifact,
            phase,
            error,
            ..
        }) = self.screens.last_mut()
        else {
            return;
        };
        if !(*phase == Phase::Ready && artifact.is_some()) {
            *phase = Phase::Loading;
        }
        let id = artifact_id.clone();
        match run_artifacts_cli(&["get".to_string(), id]) {
            Ok(payload) => match payload.get("artifact").and_then(as_artifact) {
                Some(a) => {
                    *artifact = Some(a);
                    *phase = Phase::Ready;
                    error.clear();
                }
                None => {
                    *phase = Phase::Error;
                    *error = "get returned no artifact payload".to_string();
                }
            },
            Err(e) => {
                if e.kind == "artifact_not_found" {
                    *phase = Phase::Missing;
                } else {
                    *phase = Phase::Error;
                    *error = error_line(&e);
                }
            }
        }
    }

    /// Stale-generation gate (tui-v1 §3.3 / safety item 3): re-read the
    /// artifact through the public CLI immediately before a mutation.
    /// A vanished artifact aborts; a changed sha256/created_at/path
    /// asks the user before applying to the newer state. `resume` is
    /// the mutation continuation executed after acceptance.
    /// Returns the fresh view on the clean path, None when aborted or
    /// when a drift-confirm was pushed (the flow resumes via the
    /// confirm screen).
    fn revalidate_prompt(
        &mut self,
        artifact_id: &str,
        opened: Option<&ArtifactView>,
        resume: ConfirmAction,
    ) -> Option<ArtifactView> {
        let fresh = match run_artifacts_cli(&["get".to_string(), artifact_id.to_string()]) {
            Ok(payload) => payload.get("artifact").and_then(as_artifact),
            Err(e) => {
                if e.kind == "artifact_not_found" {
                    None
                } else {
                    self.status = format!("revalidate failed: {}", error_line(&e));
                    return None;
                }
            }
        };
        let Some(fresh) = fresh else {
            if let Some(Screen::Detail { phase, .. }) = self.screens.last_mut() {
                *phase = Phase::Missing;
            }
            self.status = format!("stale: artifact {} no longer exists", artifact_id);
            return None;
        };
        if let Some(opened) = opened {
            if fresh.sha256 != opened.sha256
                || fresh.created_at != opened.created_at
                || fresh.resolved_path != opened.resolved_path
            {
                self.push(Screen::Confirm {
                    title: "Artifact changed since this view opened".to_string(),
                    target_lines: vec![
                        format!("artifact: {}", artifact_id),
                        format!("sha256 was: {}", opened.sha256),
                        format!("sha256 now: {}", fresh.sha256),
                        format!("path was: {}", opened.resolved_path),
                        format!("path now: {}", fresh.resolved_path),
                    ],
                    consequence: "the registry record changed underneath this view; applying now writes to the latest state".to_string(),
                    confirm_label: "Apply anyway".to_string(),
                    cancel_label: "Refresh instead".to_string(),
                    danger: false,
                    focus_confirm: true,
                    cancel_refresh: true,
                    cancel_prompt: None,
                    action: ConfirmAction::RevalidateAccept {
                        fresh: fresh.clone(),
                        resume: Box::new(resume),
                    },
                });
                return None;
            }
        }
        // Clean path: adopt the fresh record into the detail view.
        if let Some(Screen::Detail { artifact, .. }) = self.screens.last_mut() {
            *artifact = Some(fresh.clone());
        }
        Some(fresh)
    }

    // --- list verbs -----------------------------------------------------------------

    fn search_flow(&mut self) {
        self.push(Screen::Prompt {
            flow: FlowKind::Search,
            draft: String::new(),
            cursor: 0,
            label: "Search artifacts (title/kind/path/id; empty = list)".to_string(),
            placeholder: String::new(),
        });
    }

    fn run_search(&mut self, query: &str) {
        let q = query.trim();
        if q.is_empty() {
            self.load_list();
            return;
        }
        match self.run_op_quiet(&["search", q, "--limit", "0"]) {
            Ok(payload) => {
                self.items = as_artifacts(payload.get("artifacts").unwrap_or(&Value::Null))
                    .iter()
                    .map(artifact_select_item)
                    .collect();
                let total = payload.get("total").and_then(|v| v.as_f64());
                let total_text = total
                    .map(crate::registry::fmt_num)
                    .unwrap_or_else(|| "?".to_string());
                let mut meta = vec![format!("search \"{}\" — {} match(es)", q, total_text)];
                meta.extend(format_index_meta(&payload));
                self.meta_lines = meta;
                self.search_query = Some(q.to_string());
                self.phase = Phase::Ready;
                self.clamp_cursor();
            }
            Err(e) => {
                self.phase = Phase::Ready;
                self.status = format!("search failed: {}", error_line(&e));
            }
        }
    }

    fn register_flow(&mut self) {
        if !self.gate("register") {
            return;
        }
        self.pending_register = Some(RegisterFlow {
            step: RegStep::Path,
            source_path: String::new(),
            kind: "auto".to_string(),
            storage: "state_copy".to_string(),
            title: String::new(),
        });
        self.push(Screen::Prompt {
            flow: FlowKind::Register,
            draft: String::new(),
            cursor: 0,
            label: "File path to register".to_string(),
            placeholder: String::new(),
        });
    }

    fn register_advance_select(&mut self, value: &str) {
        let Some(flow) = self.pending_register.clone() else {
            return;
        };
        match flow.step {
            RegStep::Kind => {
                if let Some(f) = self.pending_register.as_mut() {
                    f.kind = value.to_string();
                    f.step = RegStep::Storage;
                }
                self.push(Screen::Select {
                    flow: FlowKind::Register,
                    options: STORAGE_CHOICES
                        .iter()
                        .map(|s| SelectOption {
                            value: s.to_string(),
                            label: s.to_string(),
                            detail: Some(
                                if *s == "state_copy" {
                                    "copy payload into plugin state (default, size-capped)"
                                } else {
                                    "reference the file in place; index entry only, external file never managed"
                                }
                                .to_string(),
                            ),
                        })
                        .collect(),
                    cursor: 0,
                });
            }
            RegStep::Storage => {
                if let Some(f) = self.pending_register.as_mut() {
                    f.storage = value.to_string();
                    f.step = RegStep::Title;
                }
                self.push(Screen::Prompt {
                    flow: FlowKind::Register,
                    draft: String::new(),
                    cursor: 0,
                    label: "Title (optional — Enter for none)".to_string(),
                    placeholder: String::new(),
                });
            }
            _ => {}
        }
    }

    fn register_advance_prompt(&mut self, text: &str) {
        let Some(flow) = self.pending_register.clone() else {
            return;
        };
        match flow.step {
            RegStep::Path => {
                let source_path = text.trim().to_string();
                if source_path.is_empty() {
                    self.status = "empty path — cancelled".to_string();
                    self.pending_register = None;
                    return;
                }
                if let Some(f) = self.pending_register.as_mut() {
                    f.source_path = source_path;
                    f.step = RegStep::Kind;
                }
                self.push(Screen::Select {
                    flow: FlowKind::Register,
                    options: KIND_CHOICES
                        .iter()
                        .map(|k| SelectOption {
                            value: k.to_string(),
                            label: k.to_string(),
                            detail: Some(if *k == "auto" {
                                "detect kind from extension + mime sniff".to_string()
                            } else {
                                format!("register as kind={}", k)
                            }),
                        })
                        .collect(),
                    cursor: 0,
                });
            }
            RegStep::Title => {
                if let Some(f) = self.pending_register.as_mut() {
                    f.title = text.trim().to_string();
                    f.step = RegStep::Refs;
                }
                self.push(Screen::Prompt {
                    flow: FlowKind::Register,
                    draft: String::new(),
                    cursor: 0,
                    label: "Refs (optional, comma-separated back-references)".to_string(),
                    placeholder: String::new(),
                });
            }
            RegStep::Refs => {
                let Some(f) = self.pending_register.take() else {
                    return;
                };
                let refs: Vec<String> = text
                    .split(',')
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty())
                    .collect();
                let mut args: Vec<String> = vec![
                    "register".to_string(),
                    "--path".to_string(),
                    f.source_path.clone(),
                ];
                if f.kind != "auto" {
                    args.push("--kind".to_string());
                    args.push(f.kind.clone());
                }
                args.push("--storage".to_string());
                args.push(f.storage.clone());
                if !f.title.is_empty() {
                    args.push("--title".to_string());
                    args.push(f.title.clone());
                }
                args.push("--created-by".to_string());
                args.push("cli".to_string());
                for r in &refs {
                    args.push("--ref".to_string());
                    args.push(r.clone());
                }
                let mut target_lines = vec![
                    format!("path: {}", f.source_path),
                    format!("kind: {} · storage: {}", f.kind, f.storage),
                ];
                if !f.title.is_empty() {
                    target_lines.push(format!("title: {}", f.title));
                }
                if !refs.is_empty() {
                    target_lines.push(format!("refs: {}", refs.join(", ")));
                }
                target_lines.push(format!("target: {}", format_target_label(&self.ctx)));
                self.push(Screen::Confirm {
                    title: "Register artifact?".to_string(),
                    target_lines,
                    consequence: "copies or references the file into the artifact registry (plugin state); content is never rendered".to_string(),
                    confirm_label: "Register".to_string(),
                    cancel_label: "Cancel".to_string(),
                    danger: false,
                    focus_confirm: true,
                    cancel_refresh: false,
                    cancel_prompt: None,
                    action: ConfirmAction::Cli {
                        args,
                        label: "register".to_string(),
                        ok_status: None,
                        reload: true,
                        changed: true,
                        register_result: true,
                    },
                });
            }
            _ => {}
        }
    }

    fn gc_iso_submit(&mut self, input: &str) {
        let older_than = input.trim().to_string();
        if js_date_parse_ms(&older_than).is_none() {
            self.status = "invalid ISO-8601 timestamp — gc cancelled".to_string();
            return;
        }
        // Step 1 (mandatory): dry-run preview. gc is pure plugin-state work.
        let preview = self.run_op(
            "gc dry-run",
            &["gc", "--older-than", &older_than, "--dry-run"],
        );
        let Some(preview) = preview else { return };
        self.push(Screen::ScrollDetail {
            title: format!("gc dry-run — older than {}", older_than),
            lines: format_gc_payload(&preview),
            scroll: 0,
        });
        let totals = preview.get("totals").and_then(|t| t.as_object());
        let would_delete = totals
            .and_then(|t| t.get("would_delete"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as usize;
        let skipped_ref = totals
            .and_then(|t| t.get("skipped_referenced"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0) as usize;
        if would_delete == 0 {
            self.status = "gc: nothing to collect".to_string();
            return;
        }
        // Step 2: explicit confirm, then the real run (no --dry-run).
        self.push(Screen::Confirm {
            title: "Collect expired artifacts?".to_string(),
            target_lines: vec![
                format!("policy: created_at < {}", older_than),
                format!("would delete: {} record(s)", would_delete),
                format!("skipped (referenced): {}", skipped_ref),
            ],
            consequence: "deletes index records and state_copy payloads; path_ref external files are never touched; referenced artifacts are skipped".to_string(),
            confirm_label: "Collect".to_string(),
            cancel_label: "Cancel".to_string(),
            danger: true,
            focus_confirm: true,
            cancel_refresh: false,
            cancel_prompt: None,
            action: ConfirmAction::GcApply { older_than },
        });
    }

    fn gc_flow(&mut self) {
        if !self.gate("gc") {
            return;
        }
        self.push(Screen::Prompt {
            flow: FlowKind::GcIso,
            draft: String::new(),
            cursor: 0,
            label: "GC artifacts older than (ISO-8601, e.g. 2026-01-01T00:00:00Z)".to_string(),
            placeholder: String::new(),
        });
    }

    fn verify_all_flow(&mut self) {
        if let Some(p) = self.run_op("verify", &["verify"]) {
            self.push(Screen::ScrollDetail {
                title: "verify — integrity check".to_string(),
                lines: format_verify_payload(&p),
                scroll: 0,
            });
        }
    }

    // --- detail verbs -----------------------------------------------------------------

    fn detail_delete(&mut self, artifact: &ArtifactView) {
        let referenced = !artifact.refs.is_empty();
        let mut target_lines = vec![
            format!("artifact: {}", artifact.artifact_id),
            format!(
                "kind: {} · {} · {}",
                artifact.kind, artifact.mime, artifact.resolved_path
            ),
            format!(
                "storage: {}{}",
                artifact.storage_mode,
                if referenced {
                    format!(" · refs: {}", artifact.refs.len())
                } else {
                    String::new()
                }
            ),
        ];
        target_lines.shrink_to_fit();
        self.push(Screen::Confirm {
            title: "Delete artifact?".to_string(),
            target_lines,
            consequence: if referenced {
                "attempts removal; a referenced artifact is refused unless a second explicit force confirmation is given; state_copy payload is deleted, path_ref external file is untouched".to_string()
            } else {
                "removes the index record and the state_copy payload; path_ref external file is never touched".to_string()
            },
            confirm_label: "Delete".to_string(),
            cancel_label: "Cancel".to_string(),
            danger: true,
            focus_confirm: true,
            cancel_refresh: false,
            cancel_prompt: None,
            action: ConfirmAction::Delete(DeleteFlow {
                step: DelStep::Initial,
                artifact_id: artifact.artifact_id.clone(),
                fresh: Some(artifact.clone()),
                validated: false,
            }),
        });
    }

    fn detail_deliver(&mut self, artifact: &ArtifactView) {
        if !self.gate("deliver") {
            return;
        }
        if artifact.missing_ref {
            self.status = "deliver refused locally: payload missing (missing_ref)".to_string();
            return;
        }
        self.pending_deliver = Some(DeliverFlow {
            artifact_id: artifact.artifact_id.clone(),
            kind: String::new(),
            pane_id: String::new(),
            note: String::new(),
            fresh: Some(artifact.clone()),
            validated: false,
        });
        self.push(Screen::Select {
            flow: FlowKind::DeliverKind,
            options: vec![
                SelectOption {
                    value: "agent".to_string(),
                    label: "agent".to_string(),
                    detail: Some("agent.prompt — pane hosting a live agent".to_string()),
                },
                SelectOption {
                    value: "pane".to_string(),
                    label: "pane".to_string(),
                    detail: Some("pane.send_text — literal text to any pane".to_string()),
                },
            ],
            cursor: 0,
        });
    }

    fn detail_verify(&mut self, artifact_id: &str) {
        if let Some(p) = self.run_op("verify", &["verify", artifact_id]) {
            self.push(Screen::ScrollDetail {
                title: format!("verify — {}", artifact_id),
                lines: format_verify_payload(&p),
                scroll: 0,
            });
        }
    }

    /// Explicit external-open action (tui-v1 §5.8): only ever invoked
    /// from a dedicated keypress, never implicitly.
    fn open_external(&mut self, artifact: &ArtifactView) {
        if artifact.missing_ref {
            self.status = "open externally refused: payload missing (missing_ref)".to_string();
            return;
        }
        match open_external_path(&artifact.resolved_path) {
            Ok(()) => {
                self.status = format!("opened externally: {}", artifact.resolved_path);
            }
            Err(reason) => {
                self.status = format!(
                    "open externally failed ({}): {}",
                    reason, artifact.resolved_path
                );
            }
        }
    }

    // --- confirm execution -----------------------------------------------------------

    fn confirm_accept(&mut self, action: ConfirmAction) {
        match action {
            ConfirmAction::Cli {
                args,
                label,
                ok_status,
                reload,
                changed,
                register_result,
            } => {
                let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
                match self.run_op_detailed(&label, &arg_refs, false) {
                    Ok(payload) => {
                        if register_result {
                            let artifact = payload.get("artifact").and_then(as_artifact);
                            self.status = format!(
                                "registered {} — {}",
                                artifact
                                    .as_ref()
                                    .map(|a| a.artifact_id.as_str())
                                    .unwrap_or("?"),
                                artifact.as_ref().map(|a| a.kind.as_str()).unwrap_or("?")
                            );
                        } else if let Some(s) = ok_status {
                            self.status = s;
                        }
                        if changed || reload {
                            self.load_list();
                        }
                    }
                    Err(_) => {
                        // status already set by run_op_detailed
                    }
                }
            }
            ConfirmAction::Delete(flow) => self.delete_step(flow),
            ConfirmAction::DeliverSend(flow) => self.deliver_send(flow),
            ConfirmAction::DeliverPanePinned => {
                if let Some(mut flow) = self.pending_deliver.take() {
                    flow.pane_id = self.ctx.origin_pane_id.clone().unwrap_or_default();
                    self.pending_deliver = Some(flow.clone());
                    self.push(Screen::Prompt {
                        flow: FlowKind::DeliverNote,
                        draft: String::new(),
                        cursor: 0,
                        label: "Note (optional — Enter for none)".to_string(),
                        placeholder: String::new(),
                    });
                }
            }
            ConfirmAction::GcApply { older_than } => {
                if let Some(payload) = self.run_op(
                    &format!("gc {}", older_than),
                    &["gc", "--older-than", &older_than],
                ) {
                    self.push(Screen::ScrollDetail {
                        title: format!("gc applied — older than {}", older_than),
                        lines: format_gc_payload(&payload),
                        scroll: 0,
                    });
                    self.load_list();
                }
            }
            ConfirmAction::RevalidateAccept { fresh, mut resume } => {
                // Adopt the fresh record, then continue the mutation.
                if let Some(Screen::Detail { artifact, .. }) = self.screens.last_mut() {
                    *artifact = Some(fresh.clone());
                }
                inject_fresh(&mut resume, &fresh);
                self.confirm_accept(*resume);
            }
        }
    }

    /// Delete step machine: Initial = revalidate + honest delete attempt;
    /// Force = run delete --force after the second confirmation.
    fn delete_step(&mut self, mut flow: DeleteFlow) {
        match flow.step {
            DelStep::Initial => {
                if !flow.validated {
                    let opened = flow.fresh.clone();
                    let resume = ConfirmAction::Delete(flow.clone());
                    let Some(fresh) =
                        self.revalidate_prompt(&flow.artifact_id, opened.as_ref(), resume)
                    else {
                        return;
                    };
                    flow.fresh = Some(fresh);
                    flow.validated = true;
                }
                let fresh = flow.fresh.clone().unwrap_or_else(|| ArtifactView {
                    artifact_id: flow.artifact_id.clone(),
                    kind: String::new(),
                    title: None,
                    host: String::new(),
                    session: String::new(),
                    owner_pane_id: None,
                    owner_agent_session: None,
                    created_by: String::new(),
                    storage_mode: String::new(),
                    resolved_path: String::new(),
                    size: 0.0,
                    mime: String::new(),
                    sha256: String::new(),
                    oversize: false,
                    missing_ref: false,
                    owner_stale: false,
                    created_at: String::new(),
                    refs: Vec::new(),
                    warnings: Vec::new(),
                });
                match self.run_op_detailed("delete", &["delete", &flow.artifact_id], true) {
                    Ok(_) => {
                        self.status = format!("deleted {}", flow.artifact_id);
                        self.detail_load();
                        self.load_list();
                    }
                    Err(e) => {
                        if e.kind == "referenced" {
                            // Second, explicit force confirmation — never
                            // a silent escalation.
                            let ref_count = fresh.refs.len();
                            self.push(Screen::Confirm {
                                title: "Artifact is referenced — force delete?".to_string(),
                                target_lines: vec![
                                    format!("artifact: {}", fresh.artifact_id),
                                    format!("refs: {}", ref_count),
                                    format!("path: {}", fresh.resolved_path),
                                ],
                                consequence: "permanently removes the index record and state_copy payload even though back-references exist; this cannot be undone".to_string(),
                                confirm_label: "Force delete".to_string(),
                                cancel_label: "Cancel".to_string(),
                                danger: true,
                                focus_confirm: true,
                                cancel_refresh: false,
                                cancel_prompt: None,
                                action: ConfirmAction::Delete(DeleteFlow {
                                    step: DelStep::Force,
                                    artifact_id: flow.artifact_id.clone(),
                                    fresh: Some(fresh),
                                    validated: true,
                                }),
                            });
                        } else {
                            self.status = format!("delete failed: {}", error_line(&e));
                        }
                    }
                }
            }
            DelStep::Force => {
                match self.run_op_detailed(
                    "delete --force",
                    &["delete", &flow.artifact_id, "--force"],
                    true,
                ) {
                    Ok(_) => {
                        self.status = format!("deleted {} (forced)", flow.artifact_id);
                        self.detail_load();
                        self.load_list();
                    }
                    Err(e) => {
                        self.status = format!("delete --force failed: {}", error_line(&e));
                    }
                }
            }
        }
    }

    /// Deliver send step: revalidate (stale gate), then `deliver` CLI.
    fn deliver_send(&mut self, mut flow: DeliverFlow) {
        if !flow.validated {
            let opened = flow.fresh.clone();
            let resume = ConfirmAction::DeliverSend(flow.clone());
            let Some(fresh) = self.revalidate_prompt(&flow.artifact_id, opened.as_ref(), resume)
            else {
                return;
            };
            flow.fresh = Some(fresh);
            flow.validated = true;
        }
        let flag = if flow.kind == "agent" {
            "--agent"
        } else {
            "--pane"
        };
        let mut args: Vec<String> = vec![
            "deliver".to_string(),
            flow.artifact_id.clone(),
            flag.to_string(),
            flow.pane_id.clone(),
        ];
        if !flow.note.is_empty() {
            args.push("--note".to_string());
            args.push(flow.note.clone());
        }
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        if let Ok(payload) = self.run_op_detailed("deliver", &arg_refs, false) {
            self.push(Screen::ScrollDetail {
                title: format!("deliver — {}", flow.artifact_id),
                lines: format_deliver_result(&payload),
                scroll: 0,
            });
        }
    }

    /// Deliver pane selection step machine.
    fn deliver_select_kind(&mut self, value: &str) {
        let Some(mut flow) = self.pending_deliver.take() else {
            return;
        };
        flow.kind = value.to_string();
        // Pinned origin pane → confirm first; otherwise prompt.
        if let Some(pane) = self.ctx.origin_pane_id.clone() {
            flow.pane_id = pane.clone();
            let artifact_id = flow.artifact_id.clone();
            self.pending_deliver = Some(flow);
            self.push(Screen::Confirm {
                title: "Use pinned origin pane as delivery target?".to_string(),
                target_lines: vec![
                    format!("pane: {}", pane),
                    format!("artifact: {}", artifact_id),
                ],
                consequence: "the artifact path text is sent to this pane".to_string(),
                confirm_label: "Use pane".to_string(),
                cancel_label: "Pick another".to_string(),
                danger: false,
                focus_confirm: true,
                cancel_refresh: false,
                cancel_prompt: Some(FlowKind::DeliverPane),
                action: ConfirmAction::DeliverPanePinned,
            });
        } else {
            self.pending_deliver = Some(flow);
            self.push(Screen::Prompt {
                flow: FlowKind::DeliverPane,
                draft: String::new(),
                cursor: 0,
                label: "Target pane id".to_string(),
                placeholder: String::new(),
            });
        }
    }

    fn deliver_pane_submit(&mut self, text: &str) {
        let pane_id = text.trim().to_string();
        if pane_id.is_empty() {
            self.status = "empty pane id — cancelled".to_string();
            return;
        }
        let Some(mut flow) = self.pending_deliver.take() else {
            return;
        };
        flow.pane_id = pane_id;
        self.pending_deliver = Some(flow);
        self.push(Screen::Prompt {
            flow: FlowKind::DeliverNote,
            draft: String::new(),
            cursor: 0,
            label: "Note (optional — Enter for none)".to_string(),
            placeholder: String::new(),
        });
    }

    fn deliver_note_submit(&mut self, text: &str) {
        let Some(mut flow) = self.pending_deliver.take() else {
            return;
        };
        flow.note = text.trim().to_string();
        // Confirm screen uses the (possibly stale) opened artifact for
        // display; revalidate runs after acceptance.
        let artifact = flow.fresh.clone();
        let mut target_lines = vec![
            format!(
                "artifact: {} ({})",
                flow.artifact_id,
                artifact.as_ref().map(|a| a.kind.as_str()).unwrap_or("?")
            ),
            format!("target: {} pane {}", flow.kind, flow.pane_id),
        ];
        if let Some(a) = &artifact {
            target_lines.push(format!("path sent: {}", a.resolved_path));
        }
        if !flow.note.is_empty() {
            target_lines.push(format!("note: {}", flow.note));
        }
        self.pending_deliver = Some(flow.clone());
        self.push(Screen::Confirm {
            title: "Deliver artifact reference?".to_string(),
            target_lines,
            consequence: "sends the artifact's stable path inside agent.prompt/pane.send_text text to the target pane — the pane's agent/user sees a path reference, not payload bytes".to_string(),
            confirm_label: "Deliver".to_string(),
            cancel_label: "Cancel".to_string(),
            danger: false,
            focus_confirm: true,
            cancel_refresh: false,
            cancel_prompt: None,
            action: ConfirmAction::DeliverSend(flow),
        });
    }

    // --- key dispatch -----------------------------------------------------------------

    fn handle_main_key(&mut self, ev: &KeyEvent) -> bool {
        // Filter draft mode swallows everything except its own keys.
        if self.filter_mode {
            match ev_key(ev) {
                Some(Key::Char(c)) => {
                    self.filter_draft.push(c);
                    self.cursor = 0;
                    self.scroll_top = 0;
                    self.clamp_cursor();
                    return true;
                }
                Some(Key::Backspace) => {
                    self.filter_draft.pop();
                    self.cursor = 0;
                    self.scroll_top = 0;
                    self.clamp_cursor();
                    return true;
                }
                Some(Key::Enter) => {
                    self.committed_filter = self.filter_draft.clone();
                    self.filter_mode = false;
                    self.clamp_cursor();
                    return true;
                }
                Some(Key::Esc) => {
                    self.filter_mode = false;
                    self.filter_draft.clear();
                    return true;
                }
                _ => return true, // swallow everything else while filtering
            }
        }
        match ev_key(ev) {
            Some(Key::Up) | Some(Key::Char('k')) => {
                self.move_cursor(-1);
                true
            }
            Some(Key::Down) | Some(Key::Char('j')) => {
                self.move_cursor(1);
                true
            }
            Some(Key::PageUp) => {
                for _ in 0..10 {
                    self.move_cursor(-1);
                }
                true
            }
            Some(Key::PageDown) => {
                for _ in 0..10 {
                    self.move_cursor(1);
                }
                true
            }
            Some(Key::Home) => {
                self.cursor = 0;
                true
            }
            Some(Key::End) => {
                let n = self.filtered_indices().len();
                self.cursor = n.saturating_sub(1);
                true
            }
            Some(Key::Char('/')) => {
                self.filter_mode = true;
                self.filter_draft = self.committed_filter.clone();
                true
            }
            Some(Key::Enter) => {
                if let Some(a) = self.current_artifact() {
                    self.open_detail(&a);
                }
                true
            }
            Some(Key::Esc) | Some(Key::Char('q')) => {
                // SelectList.onCancel → close the whole UI.
                false // handled by caller as app exit
            }
            Some(Key::Char('s')) => {
                self.search_flow();
                true
            }
            Some(Key::Char('n')) => {
                self.register_flow();
                true
            }
            Some(Key::Char('g')) => {
                self.gc_flow();
                true
            }
            Some(Key::Char('v')) => {
                self.verify_all_flow();
                true
            }
            Some(Key::Char('r')) | Some(Key::Char('R')) => {
                self.load_list();
                true
            }
            _ => false,
        }
    }

    fn handle_detail_key(&mut self, ev: &KeyEvent) -> bool {
        enum DetailAction {
            None,
            Reload,
            Command(char),
        }
        let action = {
            let Some(Screen::Detail {
                phase,
                artifact: _,
                artifact_id: _,
                scroll,
                ..
            }) = self.screens.last_mut()
            else {
                return false;
            };
            if *phase != Phase::Ready {
                // Only r/R reload; everything else falls through to
                // the app-level back handler.
                match ev_key(ev) {
                    Some(Key::Char('r')) | Some(Key::Char('R')) => DetailAction::Reload,
                    _ => DetailAction::None,
                }
            } else {
                match ev_key(ev) {
                    Some(Key::Up) | Some(Key::Char('k')) => {
                        *scroll = scroll.saturating_sub(1);
                        DetailAction::None
                    }
                    Some(Key::Down) | Some(Key::Char('j')) => {
                        *scroll += 1;
                        DetailAction::None
                    }
                    Some(Key::PageUp) => {
                        *scroll = scroll.saturating_sub(10);
                        DetailAction::None
                    }
                    Some(Key::PageDown) | Some(Key::Space) => {
                        *scroll += 10;
                        DetailAction::None
                    }
                    Some(Key::Home) => {
                        *scroll = 0;
                        DetailAction::None
                    }
                    Some(Key::End) => {
                        *scroll = usize::MAX;
                        DetailAction::None
                    }
                    _ => {
                        if ev.modifiers.contains(KeyModifiers::CONTROL)
                            || ev.modifiers.contains(KeyModifiers::ALT)
                        {
                            DetailAction::None
                        } else if let Some(Key::Char(c)) = ev_key(ev) {
                            DetailAction::Command(c)
                        } else {
                            DetailAction::None
                        }
                    }
                }
            }
        };
        match action {
            DetailAction::None => {
                // Scroll consumed it; commands with no artifact → no-op.
                matches!(
                    ev_key(ev),
                    Some(Key::Up)
                        | Some(Key::Down)
                        | Some(Key::PageUp)
                        | Some(Key::PageDown)
                        | Some(Key::Home)
                        | Some(Key::End)
                        | Some(Key::Char('k'))
                        | Some(Key::Char('j'))
                        | Some(Key::Space)
                )
            }
            DetailAction::Reload => {
                self.detail_load();
                true
            }
            DetailAction::Command(c) => {
                let artifact = match self.screens.last() {
                    Some(Screen::Detail { artifact, .. }) => artifact.clone(),
                    _ => None,
                };
                let Some(a) = artifact else { return false };
                match c {
                    'd' => self.detail_delete(&a),
                    'l' => self.detail_deliver(&a),
                    'v' => {
                        if let Some(Screen::Detail { artifact_id, .. }) = self.screens.last() {
                            let id = artifact_id.clone();
                            self.detail_verify(&id);
                        }
                    }
                    'o' => self.open_external(&a),
                    'R' => self.detail_load(),
                    _ => return false,
                }
                true
            }
        }
    }

    fn handle_key(&mut self, ev: &KeyEvent) -> AppKeyResult {
        if ev.kind != KeyEventKind::Press {
            return AppKeyResult::Continue;
        }
        // Ctrl-C: cancel current op; a second press within 1.5s exits.
        if ev.modifiers.contains(KeyModifiers::CONTROL) && ev.code == KeyCode::Char('c') {
            let now = Instant::now();
            if self
                .last_ctrl_c
                .map(|t| now.duration_since(t).as_millis() < 1500)
                .unwrap_or(false)
            {
                return AppKeyResult::Exit;
            }
            self.last_ctrl_c = Some(now);
            // Treat as Esc: cancel top screen / go back.
            return self.handle_escape();
        }
        // Reserved global keys on non-top-level screens.
        match self.screens.last() {
            Some(Screen::Main) => {
                if self.handle_main_key(ev) {
                    AppKeyResult::Continue
                } else {
                    // esc/q on the root list closes the UI (SelectList.onCancel).
                    match ev_key(ev) {
                        Some(Key::Esc) | Some(Key::Char('q')) => AppKeyResult::Exit,
                        Some(Key::Char('?')) | Some(Key::Char('h')) => {
                            self.push(Screen::Help);
                            AppKeyResult::Continue
                        }
                        _ => AppKeyResult::Continue,
                    }
                }
            }
            Some(Screen::Detail { .. }) => {
                if self.handle_detail_key(ev) {
                    AppKeyResult::Continue
                } else {
                    match ev_key(ev) {
                        Some(Key::Esc) | Some(Key::Char('q')) => {
                            self.pop();
                            AppKeyResult::Continue
                        }
                        Some(Key::Char('?')) | Some(Key::Char('h')) => {
                            self.push(Screen::Help);
                            AppKeyResult::Continue
                        }
                        _ => AppKeyResult::Continue,
                    }
                }
            }
            Some(Screen::ScrollDetail { .. }) => self.handle_scroll_detail_key(ev),
            Some(Screen::Prompt { .. }) => self.handle_prompt_key(ev),
            Some(Screen::Select { .. }) => self.handle_select_key(ev),
            Some(Screen::Confirm { .. }) => self.handle_confirm_key(ev),
            Some(Screen::Help) => {
                match ev_key(ev) {
                    Some(Key::Esc) | Some(Key::Char('q')) | Some(Key::Char('?'))
                    | Some(Key::Char('h')) => {
                        self.pop();
                    }
                    _ => {}
                }
                AppKeyResult::Continue
            }
            None => AppKeyResult::Continue,
        }
    }

    /// Cancel a confirm screen: honor `cancel_refresh` (stale-revalidate
    /// "Refresh instead") and `cancel_prompt` (deliver "Pick another").
    fn confirm_cancel(&mut self) {
        let (refresh, prompt) = match self.screens.pop() {
            Some(Screen::Confirm {
                cancel_refresh,
                cancel_prompt,
                ..
            }) => (cancel_refresh, cancel_prompt),
            _ => (false, None),
        };
        if refresh {
            self.detail_load();
        }
        if let Some(flow) = prompt {
            let draft = if flow == FlowKind::DeliverPane {
                self.ctx.origin_pane_id.clone().unwrap_or_default()
            } else {
                String::new()
            };
            let label = match flow {
                FlowKind::DeliverPane => "Target pane id".to_string(),
                _ => String::new(),
            };
            self.push(Screen::Prompt {
                flow,
                draft,
                cursor: 0,
                label,
                placeholder: String::new(),
            });
        }
    }

    fn handle_escape(&mut self) -> AppKeyResult {
        match self.screens.last() {
            Some(Screen::Main) => AppKeyResult::Exit,
            Some(Screen::Confirm { .. }) => {
                self.confirm_cancel();
                AppKeyResult::Continue
            }
            Some(Screen::Prompt { .. }) | Some(Screen::Select { .. }) => {
                self.pop();
                AppKeyResult::Continue
            }
            Some(Screen::ScrollDetail { .. }) | Some(Screen::Detail { .. }) => {
                self.pop();
                AppKeyResult::Continue
            }
            Some(Screen::Help) => {
                self.pop();
                AppKeyResult::Continue
            }
            None => AppKeyResult::Continue,
        }
    }

    fn handle_scroll_detail_key(&mut self, ev: &KeyEvent) -> AppKeyResult {
        let Some(Screen::ScrollDetail { scroll, .. }) = self.screens.last_mut() else {
            return AppKeyResult::Continue;
        };
        match ev_key(ev) {
            Some(Key::Up) | Some(Key::Char('k')) => *scroll = scroll.saturating_sub(1),
            Some(Key::Down) | Some(Key::Char('j')) => *scroll += 1,
            Some(Key::PageUp) => *scroll = scroll.saturating_sub(10),
            Some(Key::PageDown) | Some(Key::Char(' ')) => *scroll += 10,
            Some(Key::Home) => *scroll = 0,
            Some(Key::End) => *scroll = usize::MAX,
            Some(Key::Esc) | Some(Key::Char('q')) => {
                self.pop();
            }
            _ => {}
        }
        AppKeyResult::Continue
    }

    fn handle_prompt_key(&mut self, ev: &KeyEvent) -> AppKeyResult {
        // Take a snapshot of the prompt fields, then mutate via prompt_edit.
        let Some((flow, draft, _cursor, _label, _placeholder)) =
            self.screens.last().and_then(|s| s.cloned_prompt())
        else {
            return AppKeyResult::Continue;
        };
        match ev_key(ev) {
            Some(Key::Enter) => {
                let text = draft;
                self.pop();
                self.prompt_submit(flow, &text);
                return AppKeyResult::Continue;
            }
            Some(Key::Esc) => {
                self.pop();
                return AppKeyResult::Continue;
            }
            _ => {}
        }
        // Editing keys.
        if ev.modifiers.contains(KeyModifiers::CONTROL) {
            match ev.code {
                KeyCode::Char('u') => {
                    self.prompt_edit(|d, c| {
                        d.clear();
                        *c = 0;
                    });
                    return AppKeyResult::Continue;
                }
                KeyCode::Char('w') => {
                    self.prompt_edit(|d, cpos| {
                        let chars: Vec<char> = d.chars().collect();
                        let mut i = (*cpos).min(chars.len());
                        while i > 0 && chars[i - 1].is_whitespace() {
                            i -= 1;
                        }
                        while i > 0 && !chars[i - 1].is_whitespace() {
                            i -= 1;
                        }
                        let mut nd = String::new();
                        nd.extend(chars[..i].iter());
                        nd.extend(chars[(*cpos).min(chars.len())..].iter());
                        *d = nd;
                        *cpos = i;
                    });
                    return AppKeyResult::Continue;
                }
                KeyCode::Char('a') => {
                    self.prompt_edit(|_, c| *c = 0);
                    return AppKeyResult::Continue;
                }
                KeyCode::Char('e') => {
                    self.prompt_edit(|d, c| *c = d.chars().count());
                    return AppKeyResult::Continue;
                }
                KeyCode::Char('k') => {
                    self.prompt_edit(|d, c| {
                        let chars: Vec<char> = d.chars().collect();
                        if *c < chars.len() {
                            *d = chars[..*c].iter().collect();
                        }
                    });
                    return AppKeyResult::Continue;
                }
                _ => return AppKeyResult::Continue,
            }
        }
        match ev.code {
            KeyCode::Char(c) if !ev.modifiers.contains(KeyModifiers::ALT) => {
                self.prompt_edit(|d, cpos| {
                    let mut chars: Vec<char> = d.chars().collect();
                    chars.insert((*cpos).min(chars.len()), c);
                    *d = chars.into_iter().collect();
                    *cpos += 1;
                });
            }
            KeyCode::Backspace => {
                self.prompt_edit(|d, cpos| {
                    let mut chars: Vec<char> = d.chars().collect();
                    if *cpos > 0 {
                        chars.remove(*cpos - 1);
                        *cpos -= 1;
                        *d = chars.into_iter().collect();
                    }
                });
            }
            KeyCode::Delete => {
                self.prompt_edit(|d, cpos| {
                    let mut chars: Vec<char> = d.chars().collect();
                    if *cpos < chars.len() {
                        chars.remove(*cpos);
                        *d = chars.into_iter().collect();
                    }
                });
            }
            KeyCode::Left => {
                self.prompt_edit(|_, cpos| *cpos = cpos.saturating_sub(1));
            }
            KeyCode::Right => {
                self.prompt_edit(|d, cpos| {
                    *cpos = (*cpos + 1).min(d.chars().count());
                });
            }
            KeyCode::Home => {
                self.prompt_edit(|_, cpos| *cpos = 0);
            }
            KeyCode::End => {
                self.prompt_edit(|d, cpos| *cpos = d.chars().count());
            }
            _ => {}
        }
        AppKeyResult::Continue
    }

    fn prompt_edit<F: FnOnce(&mut String, &mut usize)>(&mut self, f: F) {
        if let Some(Screen::Prompt { draft, cursor, .. }) = self.screens.last_mut() {
            f(draft, cursor);
        }
    }

    fn prompt_submit(&mut self, flow: FlowKind, text: &str) {
        match flow {
            FlowKind::Search => self.run_search(text),
            FlowKind::Register => self.register_advance_prompt(text),
            FlowKind::GcIso => self.gc_iso_submit(text),
            FlowKind::DeliverPane => self.deliver_pane_submit(text),
            FlowKind::DeliverNote => self.deliver_note_submit(text),
            FlowKind::DeliverKind => {}
        }
    }

    fn handle_select_key(&mut self, ev: &KeyEvent) -> AppKeyResult {
        let Some(Screen::Select {
            flow,
            options,
            cursor,
        }) = self.screens.last_mut()
        else {
            return AppKeyResult::Continue;
        };
        let n = options.len();
        match ev_key(ev) {
            Some(Key::Up) | Some(Key::Char('k')) => {
                if n > 0 {
                    *cursor = (*cursor + n - 1) % n;
                }
            }
            Some(Key::Down) | Some(Key::Char('j')) => {
                if n > 0 {
                    *cursor = (*cursor + 1) % n;
                }
            }
            Some(Key::PageUp) => {
                if n > 0 {
                    *cursor = cursor.saturating_sub(10);
                }
            }
            Some(Key::PageDown) => {
                if n > 0 {
                    *cursor = (*cursor + 10).min(n - 1);
                }
            }
            Some(Key::Home) => *cursor = 0,
            Some(Key::End) => *cursor = n.saturating_sub(1),
            Some(Key::Enter) => {
                let value = options.get(*cursor).map(|o| o.value.clone());
                let flow = *flow;
                self.pop();
                if let Some(v) = value {
                    match flow {
                        FlowKind::Register => self.register_advance_select(&v),
                        FlowKind::DeliverKind => self.deliver_select_kind(&v),
                        _ => {}
                    }
                }
            }
            Some(Key::Esc) | Some(Key::Char('q')) => {
                self.pop();
            }
            _ => {}
        }
        AppKeyResult::Continue
    }

    fn handle_confirm_key(&mut self, ev: &KeyEvent) -> AppKeyResult {
        // Extract fields without moving the action out until resolved.
        enum ConfirmKey {
            Cancel,
            Confirm,
            Toggle,
            Ignore,
        }
        let Some(Screen::Confirm { focus_confirm, .. }) = self.screens.last_mut() else {
            return AppKeyResult::Continue;
        };
        let key = match ev_key(ev) {
            Some(Key::Esc) => ConfirmKey::Cancel,
            Some(Key::Char('n')) | Some(Key::Char('q')) => ConfirmKey::Cancel,
            Some(Key::Char('y')) => ConfirmKey::Confirm,
            Some(Key::Tab) | Some(Key::Left) | Some(Key::Right) | Some(Key::Char('h'))
            | Some(Key::Char('l')) => ConfirmKey::Toggle,
            Some(Key::Enter) | Some(Key::Char(' ')) => {
                if *focus_confirm {
                    ConfirmKey::Confirm
                } else {
                    ConfirmKey::Cancel
                }
            }
            _ => ConfirmKey::Ignore,
        };
        match key {
            ConfirmKey::Ignore => AppKeyResult::Continue,
            ConfirmKey::Toggle => {
                if let Some(Screen::Confirm { focus_confirm, .. }) = self.screens.last_mut() {
                    *focus_confirm = !*focus_confirm;
                }
                AppKeyResult::Continue
            }
            ConfirmKey::Cancel => {
                self.confirm_cancel();
                AppKeyResult::Continue
            }
            ConfirmKey::Confirm => {
                // Pop and take the action.
                let action = match self.screens.pop() {
                    Some(Screen::Confirm { action, .. }) => action,
                    _ => return AppKeyResult::Continue,
                };
                self.confirm_accept(action);
                AppKeyResult::Continue
            }
        }
    }
}

/// Inject the freshly revalidated record into a resumed mutation flow.
fn inject_fresh(action: &mut ConfirmAction, fresh: &ArtifactView) {
    match action {
        ConfirmAction::Delete(f) => {
            f.fresh = Some(fresh.clone());
            f.validated = true;
        }
        ConfirmAction::DeliverSend(f) => {
            f.fresh = Some(fresh.clone());
            f.validated = true;
        }
        _ => {}
    }
}

enum AppKeyResult {
    Continue,
    Exit,
}

/// Unified key representation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Char(char),
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Esc,
    Backspace,
    Delete,
    Tab,
    Space,
}

fn ev_key(ev: &KeyEvent) -> Option<Key> {
    if ev.kind != KeyEventKind::Press {
        return None;
    }
    Some(match ev.code {
        KeyCode::Char(' ') => Key::Space,
        KeyCode::Char(c) => Key::Char(c),
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::PageUp => Key::PageUp,
        KeyCode::PageDown => Key::PageDown,
        KeyCode::Home => Key::Home,
        KeyCode::End => Key::End,
        KeyCode::Enter => Key::Enter,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Delete => Key::Delete,
        KeyCode::Tab => Key::Tab,
        _ => return None,
    })
}

// Helper to read prompt fields without cloning the whole screen.
trait PromptClone {
    fn cloned_prompt(&self) -> Option<(FlowKind, String, usize, String, String)>;
}
impl PromptClone for Screen {
    fn cloned_prompt(&self) -> Option<(FlowKind, String, usize, String, String)> {
        if let Screen::Prompt {
            flow,
            draft,
            cursor,
            label,
            placeholder,
        } = self
        {
            Some((
                *flow,
                draft.clone(),
                *cursor,
                label.clone(),
                placeholder.clone(),
            ))
        } else {
            None
        }
    }
}

// --- openExternal port (packages/tui safety.ts §openExternal) ---------------------

/// Open `target` with the OS handler — ALWAYS an explicit user action.
/// `target` must be an http(s)/mailto URL or an absolute filesystem
/// path. argv-array spawn, scrubbed minimal env, 10s timeout.
fn open_external_path(target: &str) -> Result<(), &'static str> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("invalid-target");
    }
    let is_url = trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("mailto:");
    let is_path = !is_url && std::path::Path::new(trimmed).is_absolute();
    if !is_url && !is_path {
        return Err("invalid-target");
    }
    let platform = std::env::consts::OS;
    let argv: Vec<String> = if platform == "macos" {
        vec!["open".to_string(), trimmed.to_string()]
    } else if platform == "windows" {
        vec![
            "cmd.exe".to_string(),
            "/c".to_string(),
            "start".to_string(),
            "".to_string(),
            trimmed.to_string(),
        ]
    } else {
        vec!["xdg-open".to_string(), trimmed.to_string()]
    };

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", std::env::var("HOME").unwrap_or_default())
        .env("USER", std::env::var("USER").unwrap_or_default())
        .env("LOGNAME", std::env::var("LOGNAME").unwrap_or_default())
        .env(
            "LANG",
            std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".to_string()),
        )
        .env("TMPDIR", std::env::var("TMPDIR").unwrap_or_default());
    if platform == "windows" {
        cmd.env(
            "SystemRoot",
            std::env::var("SystemRoot").unwrap_or_default(),
        );
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| "spawn-failed")?;
    let deadline = Instant::now() + Duration::from_millis(10_000);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("timeout");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Err("spawn-failed"),
        }
    }
}

// --- rendering ---------------------------------------------------------------------

/// Body plan row: a health-group header or a selectable item.
enum PlanRow {
    Group(usize),
    Item { item_idx: usize, pos: usize },
}

/// Health rank for §3.12.1 grouping: missing(0) → stale(1) →
/// healthy(2). `sort_by_key` is stable, so payload order survives
/// inside each group.
fn health_rank(a: &ArtifactView) -> u8 {
    if a.missing_ref {
        0
    } else if a.owner_stale {
        1
    } else {
        2
    }
}

/// Filename fallback for untitled artifacts (§3.12.1): the basename of
/// the resolved path, sanitized; `None` when there is no usable name.
fn artifact_filename(resolved_path: &str) -> Option<String> {
    let name = std::path::Path::new(resolved_path)
        .file_name()
        .and_then(|s| s.to_str())?;
    if name.is_empty() {
        return None;
    }
    Some(sanitize_display(name))
}

/// Clip `s` to at most `width` display cells.
fn clip(s: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out
}

/// Split text into chunks of at most `width` chars (TS wraps by string
/// slice — char-granular, matching the source view).
fn wrap_chars(s: &str, width: usize) -> Vec<String> {
    let w = width.max(1);
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    for chunk in chars.chunks(w) {
        out.push(chunk.iter().collect());
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn text_w(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// `label: value` detail field — muted label column, foreground
/// value clipped to the row width.
fn detail_field(theme: &Theme, label: &str, value: &str, width: usize) -> Line<'static> {
    let prefix = format!(" {} ", label);
    let pw = text_w(&prefix);
    let value = clip(&sanitize_display(value), width.saturating_sub(pw + 1));
    Line::from(vec![
        Span::styled(prefix, theme.muted),
        Span::styled(value, theme.foreground),
    ])
}

/// Detail canvas lines for one artifact (tui-visual-v1 §5 detail):
/// header + health badges, aligned metadata fields, refs/warnings,
/// preview guidance, and the key-hint footer text. Action `button()`s
/// are composited by [`render_detail`] which owns the hit regions.
fn artifact_detail_lines(theme: &Theme, a: &ArtifactView, width: usize) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut head = vec![
        Span::styled(" artifact ".to_string(), theme.primary),
        Span::styled(
            sanitize_display(&a.artifact_id),
            theme.foreground.add_modifier(Modifier::BOLD),
        ),
    ];
    if let Some(t) = &a.title {
        head.push(Span::styled(
            format!(" — {}", sanitize_display(t)),
            theme.foreground,
        ));
    }
    out.push(Line::from(head));

    // Health badge line: kind/mime/size + flags, space-separated.
    let mut meta: Vec<Span> = vec![
        Span::styled(format!(" {} ", a.kind), theme.info),
        Span::styled(human_bytes(a.size), theme.muted),
        Span::styled(a.mime.clone(), theme.muted),
    ];
    if a.missing_ref {
        meta.push(Span::styled("✗ missing".to_string(), theme.error));
    }
    if a.owner_stale {
        meta.push(Span::styled("! stale".to_string(), theme.warning));
    }
    if a.oversize {
        meta.push(Span::styled("! oversize".to_string(), theme.warning));
    }
    if !a.refs.is_empty() {
        meta.push(Span::styled(format!("refs:{}", a.refs.len()), theme.info));
    }
    let mut spaced: Vec<Span> = Vec::with_capacity(meta.len() * 2);
    for (i, span) in meta.into_iter().enumerate() {
        if i > 0 {
            spaced.push(Span::raw(" "));
        }
        spaced.push(span);
    }
    out.push(Line::from(spaced));
    out.push(Line::from(""));

    out.push(detail_field(
        theme,
        "created",
        &format!("{} · {} · {}", a.created_at, a.host, a.session),
        width,
    ));
    out.push(detail_field(
        theme,
        "owner",
        &format!(
            "pane {} · by {}",
            a.owner_pane_id.as_deref().unwrap_or("unknown"),
            a.created_by
        ),
        width,
    ));
    if let Some(agent) = &a.owner_agent_session {
        out.push(detail_field(theme, "agent", agent, width));
    }
    out.push(detail_field(theme, "storage", &a.storage_mode, width));
    out.push(detail_field(theme, "sha256", &a.sha256, width));
    out.push(detail_field(theme, "path", &a.resolved_path, width));
    if !a.refs.is_empty() {
        out.push(Line::from(Span::styled(
            format!(" refs ({})", a.refs.len()),
            theme.muted,
        )));
        for r in a.refs.iter().take(8) {
            out.push(Line::from(Span::styled(
                format!("   {}", sanitize_display(r)),
                theme.foreground,
            )));
        }
    }
    if !a.warnings.is_empty() {
        out.push(Line::from(""));
        for warn in a.warnings.iter().take(6) {
            out.push(Line::from(vec![
                Span::styled(" ! ".to_string(), theme.warning),
                Span::styled(sanitize_display(warn), theme.warning),
            ]));
        }
    }
    if a.missing_ref {
        out.push(Line::from(vec![
            Span::styled(" ✗ ".to_string(), theme.error),
            Span::styled(
                "PAYLOAD MISSING — the resolved path does not exist or is unsafe".to_string(),
                theme.error,
            ),
        ]));
    }
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        " metadata only — the plugin never renders payload bytes (ADR-0024).".to_string(),
        theme.muted,
    )));
    let hint = match a.kind.as_str() {
        "html" => {
            " html renders in an isolated client context; open externally to view.".to_string()
        }
        "image" | "pdf" => format!(
            " {} cannot be previewed in a terminal; open externally to view.",
            a.kind
        ),
        _ => " open externally (o) for the file content in the OS handler.".to_string(),
    };
    out.push(Line::from(Span::styled(hint, theme.muted)));
    out.push(Line::from(""));
    out.push(Line::from(Span::styled(
        " d delete · l deliver · v verify · o open externally · R refresh".to_string(),
        theme.muted,
    )));
    out
}

/// Detail action buttons: `(hit id, label, gate command or None)`.
/// Order is task order — view, verify, deliver, destructive, refresh.
const DETAIL_ACTIONS: [(HitId, &str, Option<&str>); 5] = [
    (HIT_DETAIL_OPEN, "open", None),
    (HIT_DETAIL_VERIFY, "verify", None),
    (HIT_DETAIL_DELIVER, "deliver", Some("deliver")),
    (HIT_DETAIL_DELETE, "delete", Some("delete")),
    (HIT_DETAIL_REFRESH, "refresh", None),
];

/// Expanded artifact detail (tui-visual-v1 §5): chromeless canvas —
/// themed header/fields, composed action `button()`s on the footer
/// row with matching hit regions, `n/m` position right-aligned.
/// Returns content lines plus recorded hit rects (absolute coords).
fn render_detail(
    app: &App,
    screen: &Screen,
    area: Rect,
) -> (Vec<Line<'static>>, Vec<(HitId, Rect)>) {
    let width = area.width as usize;
    let height = area.height as usize;
    let Screen::Detail {
        artifact,
        phase,
        error,
        scroll,
        ..
    } = screen
    else {
        return (Vec::new(), Vec::new());
    };
    let theme = &app.theme;
    let mut hits: Vec<(HitId, Rect)> = Vec::new();
    match phase {
        Phase::Loading => {
            return (
                vec![Line::from(Span::styled(" loading…", theme.muted))],
                hits,
            );
        }
        Phase::Missing => {
            return (
                vec![Line::from(Span::styled(
                    " artifact not found — it may have been deleted; go back and refresh",
                    theme.muted,
                ))],
                hits,
            );
        }
        Phase::Error => {
            return (
                vec![Line::from(vec![
                    Span::styled(" ✗ ", theme.error),
                    Span::styled(sanitize_display(error), theme.error),
                ])],
                hits,
            );
        }
        Phase::Ready => {}
    }
    let Some(a) = artifact else {
        return (
            vec![Line::from(Span::styled(" loading…", theme.muted))],
            hits,
        );
    };

    let flat = artifact_detail_lines(theme, a, width);
    // Footer row: action buttons left, position right.
    let pos_reserve = 10usize;
    let mut btns: Vec<(HitId, Vec<Span<'static>>, u16)> = Vec::new();
    let mut bx = area.x;
    let btn_budget = (width as u16).saturating_sub(pos_reserve as u16);
    for (id, label, gate_cmd) in DETAIL_ACTIONS.iter() {
        let enabled = match gate_cmd {
            Some(cmd) => mutation_allowed(app.capability.as_ref(), cmd).allowed,
            None => true,
        };
        let (spans, w) = button(label, ButtonKind::Secondary, enabled, false, theme);
        if bx + w > area.x + btn_budget {
            continue;
        }
        btns.push((*id, spans, w));
        bx += w + 2;
    }
    let content_h = height.saturating_sub(1);
    let max_scroll = flat.len().saturating_sub(content_h);
    let sc = (*scroll).min(max_scroll);

    let mut out: Vec<Line<'static>> = Vec::new();
    for l in flat.iter().skip(sc).take(content_h) {
        out.push(l.clone());
    }
    while out.len() < content_h {
        out.push(Line::from(""));
    }

    // Footer: buttons + position.
    let mut fspans: Vec<Span> = Vec::new();
    let mut cx = area.x;
    for (id, spans, w) in &btns {
        fspans.extend(spans.clone());
        hits.push((*id, Rect::new(cx, area.y + area.height - 1, *w, 1)));
        cx += *w + 2;
        fspans.push(Span::raw("  ".to_string()));
    }
    let pos_final = format!("{}/{}", sc + 1, flat.len().max(1));
    let pos_w = text_w(&pos_final);
    let used: usize = fspans.iter().map(|s| text_w(&s.content)).sum();
    let gap = width.saturating_sub(used + pos_w + 1);
    fspans.push(Span::raw(" ".repeat(gap)));
    fspans.push(Span::styled(pos_final, theme.muted));
    out.push(Line::from(fspans));
    out.truncate(height.max(1));
    (out, hits)
}

/// Read-only scrollable result view (verify/gc): themed title,
/// scrollable content, position + key hints footer.
fn render_scroll_detail(app: &App, screen: &Screen, area: Rect) -> Vec<Line<'static>> {
    let width = area.width as usize;
    let height = area.height as usize;
    let Screen::ScrollDetail {
        title,
        lines: content,
        scroll,
    } = screen
    else {
        return Vec::new();
    };
    let theme = &app.theme;
    let mut flat: Vec<Line<'static>> = Vec::new();
    flat.push(Line::from(Span::styled(
        format!(" {} ", sanitize_display(title)),
        theme.foreground.add_modifier(Modifier::BOLD),
    )));
    flat.push(Line::from(""));
    for l in content {
        for chunk in wrap_chars(l, width.saturating_sub(1).max(1)) {
            flat.push(Line::from(Span::styled(
                sanitize_display(&chunk),
                theme.foreground,
            )));
        }
    }
    let content_h = height.saturating_sub(1);
    let max_scroll = flat.len().saturating_sub(content_h);
    let sc = (*scroll).min(max_scroll);
    let mut out: Vec<Line<'static>> = Vec::new();
    for l in flat.iter().skip(sc).take(content_h) {
        out.push(l.clone());
    }
    while out.len() < content_h {
        out.push(Line::from(""));
    }
    let pos = format!("{}/{}", sc + 1, flat.len().max(1));
    let hint = " j/k scroll · esc back ";
    let pos_w = text_w(&pos);
    let hint_w = text_w(hint);
    let gap = width.saturating_sub(hint_w + pos_w + 1);
    out.push(Line::from(vec![
        Span::styled(hint.to_string(), theme.muted),
        Span::raw(" ".repeat(gap)),
        Span::styled(pos, theme.muted),
    ]));
    out.truncate(height.max(1));
    out
}

fn render(app: &mut App, frame: &mut ratatui::Frame) {
    app.hits.clear();
    let full_area = frame.area();
    // The status row carries only transient op state; when empty the
    // console keeps the row — exactly one persistent footer
    // (tui-visual-v2 shared acceptance: no duplicate footers).
    let status_text = if !app.status.is_empty() {
        app.status.clone()
    } else if !app.error_text.is_empty() && matches!(app.phase, Phase::Error) {
        app.error_text.lines().next().unwrap_or("").to_string()
    } else {
        String::new()
    };
    let chunks = ratatui::layout::Layout::vertical([
        ratatui::layout::Constraint::Min(0),
        ratatui::layout::Constraint::Length(if status_text.is_empty() { 0 } else { 1 }),
    ])
    .split(full_area);
    let area = chunks[0];
    // Paragraph writes only its text cells — clear first so borders
    // from a previous overlay frame cannot leave stale glyphs.
    frame.render_widget(Clear, area);

    // The console always renders (tui-surfaces/v2 §3); pushed
    // Detail/ScrollDetail views float above it as full-width
    // `expanded` overlays under the header row, and modal screens
    // (Prompt/Select/Confirm/Help) render as centered `overlay` boxes.
    app.render_console(frame, area);
    let base = app.screens.iter().rposition(|s| !is_overlay_screen(s));
    if let Some(i) = base {
        if !matches!(app.screens[i], Screen::Main) {
            // Full-width under the header: a centered overlay leaves
            // side margins where console rows bleed through.
            let rect = Rect::new(
                area.x,
                area.y.saturating_add(1),
                area.width,
                area.height.saturating_sub(1),
            );
            frame.render_widget(Clear, rect);
            match &app.screens[i] {
                Screen::Detail { .. } => {
                    let (lines, dhits) = render_detail(app, &app.screens[i], rect);
                    for (id, r) in dhits {
                        app.hits.push(id, r);
                    }
                    frame.render_widget(Paragraph::new(lines), rect);
                }
                Screen::ScrollDetail { .. } => {
                    let lines = render_scroll_detail(app, &app.screens[i], rect);
                    frame.render_widget(Paragraph::new(lines), rect);
                }
                _ => unreachable!("non-overlay base is Detail or ScrollDetail"),
            }
        }
    }

    // Status strip: op progress / last error (console footer carries
    // key hints). Status text can carry remote error detail —
    // sanitize before render (tui-v1 §5 item 8).
    if !status_text.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                clip(&sanitize_display(&status_text), chunks[1].width as usize),
                app.theme.muted,
            ))),
            chunks[1],
        );
    }

    let suspended = app.screens.last().map(is_overlay_screen).unwrap_or(false);
    if suspended {
        render_overlay(app, frame, full_area);
    }
}

// --- themed dialog chrome (tui-visual-v1 §4.3) -------------------------------

/// Raised dialog surface: `theme.raised` fill, `theme.border`
/// boundary, `dialog_header` title row, `dialog_footer` action band.
/// Returns the dialog rect so callers can place hit regions.
#[allow(clippy::too_many_arguments)]
fn render_dialog(
    app: &App,
    frame: &mut ratatui::Frame,
    body: Rect,
    width: shell::DialogWidth,
    title: &str,
    body_lines: Vec<Line<'static>>,
    footer_secondary: &[(&str, &str)],
    footer_primary: &[(&str, &str)],
) -> Rect {
    let theme = app.theme.clone();
    let inner_w = width.cols().saturating_sub(2);
    // header + blank + body + blank + footer must fit the block's
    // inner height (h - 2 borders), so h = lines + 6.
    let h = (body_lines.len() as u16 + 6).min(body.height).max(3);
    let area = shell::dialog_rect(body, width, h);
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.border)
        .style(theme.raised);
    let mut lines = vec![dialog_header(title, "esc", &theme, inner_w), Line::from("")];
    lines.extend(body_lines);
    lines.push(Line::from(""));
    lines.push(dialog_footer(
        footer_secondary,
        footer_primary,
        &theme,
        inner_w,
    ));
    frame.render_widget(Paragraph::new(lines).block(block), area);
    area
}

/// Inner content rect of a dialog returned by [`render_dialog`].
fn dialog_inner(area: Rect) -> Rect {
    Rect::new(
        area.x + 1,
        area.y + 1,
        area.width.saturating_sub(2),
        area.height.saturating_sub(2),
    )
}

/// Overlay renderer (tui-visual-v1 §4): Prompt/Select/Confirm/Help
/// render as raised dialogs over the suspended base surface. Confirm
/// buttons and select rows register pointer hit regions.
fn render_overlay(app: &mut App, frame: &mut ratatui::Frame, area: Rect) {
    let Some(screen) = app.screens.last() else {
        return;
    };
    let body = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1));
    match screen {
        Screen::Prompt {
            draft,
            cursor,
            label,
            placeholder,
            ..
        } => {
            let theme = app.theme.clone();
            let chars: Vec<char> = draft.chars().collect();
            let cpos = (*cursor).min(chars.len());
            let before: String = chars[..cpos].iter().collect();
            let cur = chars.get(cpos).copied().unwrap_or(' ');
            let after: String = chars.iter().skip(cpos + 1).collect();
            let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(4) as usize;
            let mut head = clip(&before, inner_w);
            let tail = clip(&after, inner_w.saturating_sub(text_w(&head) + 1));
            if text_w(&head) + 1 + text_w(&tail) > inner_w {
                head = String::new();
            }
            let mut spans = vec![
                Span::styled("  ".to_string(), theme.muted),
                Span::styled("> ".to_string(), theme.muted),
            ];
            if draft.is_empty() && !placeholder.is_empty() {
                spans.push(Span::styled(
                    format!("{}▏", sanitize_display(placeholder)),
                    theme.muted,
                ));
            } else {
                spans.push(Span::styled(sanitize_display(&head), theme.foreground));
                spans.push(Span::styled(cur.to_string(), theme.primary));
                if !tail.is_empty() {
                    spans.push(Span::styled(sanitize_display(&tail), theme.foreground));
                }
            }
            let mut lines = vec![Line::from(spans)];
            if !placeholder.is_empty() && !draft.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!("placeholder: {}", sanitize_display(placeholder)),
                    theme.muted,
                )));
            }
            render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Medium,
                label,
                lines,
                &[("esc", "cancel")],
                &[("enter", "submit")],
            );
        }
        Screen::Select {
            flow,
            options,
            cursor,
            ..
        } => {
            let theme = app.theme.clone();
            let inner_w = shell::DialogWidth::Large.cols().saturating_sub(2);
            let mut lines: Vec<Line<'static>> = Vec::new();
            let mut opt_rows: Vec<(usize, usize)> = Vec::new();
            for (i, opt) in options.iter().enumerate() {
                let sel = i == *cursor;
                let marker_style = if sel { theme.primary } else { theme.muted };
                let spans = vec![
                    Span::styled(if sel { "▌" } else { " " }, marker_style),
                    Span::raw(" ".to_string()),
                    Span::styled(sanitize_display(&opt.label), theme.foreground),
                ];
                let line = Line::from(spans);
                let bg = if sel { theme.selected } else { theme.raised };
                opt_rows.push((i, lines.len()));
                lines.push(pad_row(line, inner_w, bg));
                if sel {
                    if let Some(d) = &opt.detail {
                        for dl in d.lines().take(3) {
                            lines.push(pad_row(
                                Line::from(Span::styled(
                                    format!("   {}", clip(dl, inner_w as usize - 4)),
                                    theme.muted,
                                )),
                                inner_w,
                                theme.selected,
                            ));
                        }
                    }
                }
            }
            let title = match flow {
                FlowKind::DeliverKind => "deliver — pick kind",
                FlowKind::DeliverPane => "deliver — pick pane",
                _ => "select",
            };
            let area = render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Large,
                title,
                lines,
                &[("j/k", "move"), ("enter", "select")],
                &[("esc", "cancel")],
            );
            let inner = dialog_inner(area);
            for (i, line_idx) in opt_rows {
                let ry = inner.y + 2 + line_idx as u16;
                if ry < inner.y + inner.height {
                    app.hits.push(
                        HIT_SELECT_BASE + i as HitId,
                        Rect::new(inner.x, ry, inner.width, 1),
                    );
                }
            }
        }
        Screen::Confirm {
            title,
            target_lines,
            consequence,
            confirm_label,
            cancel_label,
            danger,
            focus_confirm,
            ..
        } => {
            let theme = app.theme.clone();
            let mut lines: Vec<Line<'static>> = Vec::new();
            lines.push(Line::from(Span::styled(
                sanitize_display(title),
                (if *danger {
                    theme.error
                } else {
                    theme.foreground
                })
                .add_modifier(Modifier::BOLD),
            )));
            for l in target_lines.iter().take(8) {
                for wrapped in wrap_chars(&sanitize_display(l), 72) {
                    lines.push(Line::from(Span::styled(wrapped, theme.foreground)));
                }
            }
            lines.push(Line::from(""));
            for wrapped in wrap_chars(&sanitize_display(consequence), 72) {
                lines.push(Line::from(Span::styled(wrapped, theme.muted)));
            }
            lines.push(Line::from(""));

            // Footer buttons are real `button()` spans so hit regions
            // match the rendered cells: cancel+n left, y+confirm right.
            let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(2);
            let (no_spans, no_w) = button(
                cancel_label,
                ButtonKind::Secondary,
                true,
                !*focus_confirm,
                &theme,
            );
            let (yes_spans, yes_w) = button(
                confirm_label,
                ButtonKind::Primary,
                true,
                *focus_confirm,
                &theme,
            );
            let left_w = no_w + 2;
            let right_w = 2 + yes_w;
            let gap = (inner_w as usize).saturating_sub(left_w as usize + right_w as usize);
            let mut footer: Vec<Span> = no_spans;
            footer.push(Span::styled(" n".to_string(), theme.muted));
            footer.push(Span::raw(" ".repeat(gap)));
            footer.push(Span::styled("y ".to_string(), theme.muted));
            footer.extend(yes_spans);
            let area = render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Medium,
                "confirm",
                lines,
                &[],
                &[],
            );
            // The footer row was rendered empty by render_dialog's
            // dialog_footer; repaint it with the real buttons.
            let fy = area.y + area.height.saturating_sub(2);
            let inner = Rect::new(area.x + 1, fy, inner_w, 1);
            app.hits.push(
                HIT_CONFIRM_NO,
                Rect::new(inner.x, fy, left_w.min(inner_w), 1),
            );
            app.hits.push(
                HIT_CONFIRM_YES,
                Rect::new(inner.x + inner_w.saturating_sub(right_w), fy, right_w, 1),
            );
            frame.render_widget(
                Paragraph::new(Line::from(footer)).style(theme.raised_high),
                inner,
            );
        }
        Screen::Help => {
            let theme = app.theme.clone();
            let bindings: &[(&str, &str)] = &[
                ("up/down j/k", "move"),
                ("pgup/pgdn", "page"),
                ("/", "filter list"),
                ("enter", "open detail / select"),
                ("s", "search"),
                ("n", "register artifact"),
                ("v", "verify all"),
                ("g", "gc (dry-run first)"),
                ("R/r", "refresh list"),
                ("d", "delete (detail)"),
                ("l", "deliver (detail)"),
                ("o", "open externally (detail)"),
                ("esc/q", "back / close"),
                ("ctrl-c x2", "exit"),
            ];
            let mut lines: Vec<Line<'static>> = Vec::new();
            for (keys, desc) in bindings {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {:<14}", keys), theme.primary),
                    Span::styled((*desc).to_string(), theme.foreground),
                ]));
            }
            // Window to the dialog's visible body so the footer never
            // clips at short heights.
            let visible = body.height.saturating_sub(6) as usize;
            let window: Vec<Line<'static>> = lines.into_iter().take(visible).collect();
            render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Medium,
                "help",
                window,
                &[],
                &[("esc", "close")],
            );
        }
        _ => {}
    }
}

// --- main entry -----------------------------------------------------------------------

fn run_main() -> i32 {
    let ctx = resolve_pinned_target();

    // Capability document for mutation gating (fail-closed when absent).
    let capability = run_artifacts_cli(&["capability".to_string()]).ok();

    // Non-TTY stdin → honest plain-text list.
    if !io::stdin().is_terminal() {
        return render_plain_list();
    }

    let mut app = App::new(ctx, capability);
    app.load_list();

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("artifacts tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(io::stdout(), crossterm::terminal::EnterAlternateScreen);

    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(err) => {
            let _ = crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen);
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("artifacts tui failed: {}", err);
            return 1;
        }
    };

    let _ = crossterm::execute!(io::stdout(), crossterm::event::EnableMouseCapture);
    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| render(&mut app, frame))?;
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == KeyEventKind::Press {
                            match app.handle_key(&key) {
                                AppKeyResult::Exit => break,
                                AppKeyResult::Continue => {}
                            }
                        }
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = crossterm::execute!(io::stdout(), crossterm::event::DisableMouseCapture);
    let _ = terminal.show_cursor();
    crossterm::execute!(io::stdout(), crossterm::terminal::LeaveAlternateScreen).ok();
    crossterm::terminal::disable_raw_mode().ok();

    match result {
        Ok(()) => {
            let _ = writeln!(io::stderr(), "artifacts TUI closed");
            0
        }
        Err(err) => {
            eprintln!("artifacts tui failed: {}", err);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use hoxay_tui::testkit::{area_text, find_text, row_text};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;

    fn target() -> PinnedTarget {
        PinnedTarget {
            workspace_id: None,
            tab_id: None,
            origin_pane_id: None,
            origin_cwd: None,
            socket_path: None,
            session: Some("tui-test".to_string()),
        }
    }

    fn artifact(
        id: &str,
        title: Option<&str>,
        path: &str,
        missing: bool,
        stale: bool,
    ) -> ArtifactView {
        ArtifactView {
            artifact_id: id.to_string(),
            kind: "html".to_string(),
            title: title.map(str::to_string),
            host: "local".to_string(),
            session: "tui-test".to_string(),
            owner_pane_id: None,
            owner_agent_session: None,
            created_by: "test".to_string(),
            storage_mode: "file".to_string(),
            resolved_path: path.to_string(),
            size: 1024.0,
            mime: "text/html".to_string(),
            sha256: "ab".to_string(),
            oversize: false,
            missing_ref: missing,
            owner_stale: stale,
            created_at: "2025-01-01".to_string(),
            refs: vec!["pane:w1:p1".to_string()],
            warnings: Vec::new(),
        }
    }

    fn app_with(items: Vec<ArtifactView>) -> App {
        let mut app = App::new(target(), None);
        app.items = items.iter().map(tui_model::artifact_select_item).collect();
        app.phase = Phase::Ready;
        app.status = String::new();
        app
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| render(app, f)).unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn health_groups_missing_stale_before_healthy() {
        let mut app = app_with(vec![
            artifact(
                "art-healthy-1",
                Some("Weekly report"),
                "/r/weekly.html",
                false,
                false,
            ),
            artifact("art-missing-1", None, "/r/report-page.html", true, false),
            artifact("art-stale-1", None, "/r/notes.md", false, true),
        ]);
        let buf = render_app(&mut app, 120, 30);
        let (_, my) = find_text(&buf, "missing (").expect("missing group header");
        let (_, sy) = find_text(&buf, "stale (").expect("stale group header");
        let (_, hy) = find_text(&buf, "healthy (").expect("healthy group header");
        assert!(my < sy && sy < hy, "group order missing<stale<healthy");
        // Untitled artifacts fall back to the filename before the id.
        find_text(&buf, "report-page.html").expect("filename fallback row");
        // No selected-row echo: context+scope strips (rows 0-1) carry no
        // artifact id or resolved path.
        for y in 0..2u16 {
            let line = row_text(&buf, y, 0, 120);
            assert!(!line.contains("art-missing-1"), "id echo in strip: {line}");
            assert!(
                !line.contains("/r/report-page.html"),
                "path echo in strip: {line}"
            );
        }
    }

    #[test]
    fn wide_renders_selected_detail_pane() {
        let mut app = app_with(vec![
            artifact("art-missing-1", None, "/r/report-page.html", true, false),
            artifact(
                "art-healthy-1",
                Some("Weekly report"),
                "/r/weekly.html",
                false,
                false,
            ),
        ]);
        let buf = render_app(&mut app, 120, 30);
        // Cursor 0 = first missing-group item; detail pane is right of
        // the ~45% list pane and shows the full resolved path.
        let (px, _) = find_text(&buf, "/r/report-page.html").expect("detail pane path");
        assert!(px > 50, "path should render in the detail pane, got x={px}");
    }

    #[test]
    fn list_omits_artifact_id_and_raw_warning_codes() {
        let mut warned = artifact(
            "art-warn-1234567890abcdef",
            Some("Quarterly summary"),
            "/r/q3.html",
            false,
            false,
        );
        warned.warnings = vec!["checksum-mismatch".to_string()];
        let mut app = app_with(vec![warned]);
        let buf = render_app(&mut app, 120, 30);
        let text = area_text(&buf, buf.area).join("\n");
        // The list row carries the human warning label; the raw code
        // and the artifact id live in the detail pane only.
        let warn_line = text
            .lines()
            .find(|l| l.contains("warning"))
            .expect("human warning badge row");
        assert!(
            warn_line.contains("Quarterly summary"),
            "warning badge not on the item row: {warn_line}"
        );
        assert!(
            !warn_line.contains("art-warn") && !warn_line.contains("checksum-mismatch"),
            "id/raw code leaked into list row: {warn_line}"
        );
    }

    #[test]
    fn narrow_keeps_filename_primary() {
        let mut app = app_with(vec![artifact(
            "art-missing-1",
            None,
            "/very/long/path/to/report-page.html",
            true,
            false,
        )]);
        let buf = render_app(&mut app, 40, 16);
        let text = area_text(&buf, buf.area).join("\n");
        assert!(
            text.contains("report-page.html"),
            "filename primary missing at 40 cols"
        );
    }
}
