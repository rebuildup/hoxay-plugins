//! rebuildup.inbox TUI entrypoint — the interactive inbox surface
//! (contract `herdr-plugins.tui/v1`, ADR-0031/0032/0033, Issue #237).
//! Rust port of `plugins/inbox/src/tui.ts`.
//!
//! Modes:
//!   `inbox tui`          interactive pane UI (manifest [[panes]])
//!   `inbox tui --open`   `open` action helper: invokes `plugin.pane.open`
//!                        via HERDR_BIN_PATH, pins the origin context,
//!                        returns promptly
//!   (non-TTY stdin)      honest plain-text list, no fake TUI
//!
//! Design rules honored here:
//! - Read-only open: the first and every refresh run `list` only.
//!   `reconcile` runs solely via the explicit `c` key + confirmation.
//! - Target identity: the origin `HERDR_PLUGIN_CONTEXT_JSON` (or the
//!   `HERDR_TUI_CONTEXT_JSON` forwarded by the open helper) is pinned at
//!   launch; the UI pane's own HERDR_PANE_ID is surface identity only and
//!   is stripped from CLI child environments so it can never become an
//!   ambient mutation target.
//! - Stale generation: before every mutation the item is re-read through
//!   `list` and compared on agent_session + state_change_seq; mismatch ⇒
//!   abort with a stale_* message and a refreshed list.
//! - All mutations are confirm-gated and executed through the same
//!   domain command cores the CLI dispatches to, called in-process —
//!   the TUI never writes plugin state directly and never respawns
//!   itself. Cross-plugin calls (watch-pr → git) keep their process
//!   boundary per ADR-0013 and are not reachable from the TUI.
//!
//! Screen architecture follows `herdr-plugins.tui-surfaces/v2`
//! (ADR-0039, #431): the base view is a sectioned operations console —
//! scope tabs (inbox/all/hidden/attention) mirror the GUI organize
//! grouping, the transition log is a read-only section, item rows carry
//! direct-action chips, the `/` filter is an inline editable field,
//! per-item and snooze actions open `menu` overlays with disabled
//! reasons, and mutations confirm through clickable `[ yes ]`/`[ no ]`
//! buttons. Item detail is an `expanded` pager; prompt/confirm/help
//! are modal `overlay`s. Pointer input (click/wheel) is enabled and
//! every pointer operation keeps a keyboard equivalent.

use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use serde_json::Value;

// Shared safety helpers (ADR-0036): every untrusted string that can
// reach the renderer goes through `sanitize_display` first.
use hoxay_tui::elements::{action_chip, FieldState, HitMap};
use hoxay_tui::safety::sanitize_display;
use hoxay_tui::shell;
use hoxay_tui::text::wrap_text;

use crate::tui_model::{
    self, cli_error_message, item_badges, item_detail_lines, item_title, order_move_target,
    parse_link_spec, parse_list_output, stale_check, validate_snooze_spec, visible_items,
    InboxScope, ListPayload, OrderDir, StaleVerdict, TuiItem,
};

const PLUGIN_ID: &str = "rebuildup.inbox";
const ENTRYPOINT_ID: &str = "main";

// --- pinned launch context ---------------------------------------------------------

#[allow(dead_code)] // origin/workspace/pane fields are pinned for parity with tui.ts
struct PinnedContext {
    origin_json: Option<String>,
    workspace_id: Option<String>,
    focused_pane_id: Option<String>,
    /// HERDR_PANE_ID of the UI pane itself — surface identity only.
    #[allow(dead_code)]
    surface_pane_id: Option<String>,
    socket_path: Option<String>,
    session: Option<String>,
}

fn capture_context() -> PinnedContext {
    // The open helper forwards the action's origin context explicitly;
    // otherwise the pane-open context herdr generated is the origin.
    let origin_json = std::env::var("HERDR_TUI_CONTEXT_JSON")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("HERDR_PLUGIN_CONTEXT_JSON")
                .ok()
                .filter(|s| !s.is_empty())
        });
    let mut workspace_id = None;
    let mut focused_pane_id = None;
    if let Some(raw) = &origin_json {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            workspace_id = parsed
                .get("workspace_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            focused_pane_id = parsed
                .get("focused_pane_id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
    }
    PinnedContext {
        origin_json,
        workspace_id,
        focused_pane_id,
        surface_pane_id: std::env::var("HERDR_PANE_ID").ok(),
        socket_path: std::env::var("HERDR_SOCKET_PATH").ok(),
        session: std::env::var("HERDR_SESSION").ok(),
    }
}

// --- domain invocation (in-process) ----------------------------------------------------

struct CliResult {
    status: i32,
    stdout: String,
    stderr: String,
}

/// Run one inbox domain command in-process — the same `cmd_*` cores the
/// CLI dispatches to. No self-respawn: mutations share this process's
/// state lock and pinned session/socket targeting, and pane-scoped
/// commands always carry an explicit positional pane id so ambient
/// HERDR_PANE_ID / context JSON can never become a mutation target.
/// Process-level commands (`watch`, `watch-pr`, `_wake`) are never
/// invoked from the TUI; socket calls carry their own timeouts.
fn run_domain(args: &[String]) -> CliResult {
    use crate::cli::{OrganizeCommand, RunError};
    let mut options = crate::cli::parse_args(args);
    // Args are internally generated and well-formed; `parse_args` only
    // exits the process on malformed global flags, which cannot occur
    // for TUI-built argv.
    let result: Result<Value, RunError> = match options.command.as_str() {
        "list" => crate::cli::cmd_list(&options),
        "settle" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Settle),
        "snooze" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Snooze),
        "restore" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Restore),
        "pin" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Pin),
        "unpin" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Unpin),
        "archive" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Archive),
        "unarchive" => crate::cli::cmd_organize(&mut options, OrganizeCommand::Unarchive),
        "order" => crate::cli::cmd_order(&mut options),
        "link" => crate::cli::cmd_link(&mut options),
        "unlink" => crate::cli::cmd_unlink(&mut options),
        "reconcile" => crate::cli::cmd_reconcile(&mut options),
        "transitions" => crate::cli::cmd_transitions(&options),
        other => Err(RunError::usage(format!(
            "command not available to the TUI: {}",
            other
        ))),
    };
    match result {
        Ok(payload) => CliResult {
            status: 0,
            // Same pretty-printed document the CLI `emit` writes.
            stdout: serde_json::to_string_pretty(&payload).unwrap_or_default(),
            stderr: String::new(),
        },
        Err(e) => CliResult {
            status: e.code(),
            stdout: String::new(),
            stderr: e.stderr_doc(),
        },
    }
}

enum ListOutcome {
    Ok { payload: ListPayload },
    Err(String),
}

fn run_list() -> ListOutcome {
    let result = run_domain(&["list".to_string()]);
    if result.status != 0 {
        return ListOutcome::Err(cli_error_message(
            result.status,
            &result.stdout,
            &result.stderr,
        ));
    }
    match parse_list_output(&result.stdout) {
        tui_model::CliJsonResult::Ok(p) => ListOutcome::Ok { payload: p },
        tui_model::CliJsonResult::Err(e) => ListOutcome::Err(e),
    }
}

// --- app state ------------------------------------------------------------------------

#[derive(Clone)]
enum ViewState {
    Loading,
    Error(String),
    Ready,
}

/// A pending confirm-gated mutation.
#[derive(Clone)]
struct PendingMutation {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    danger: bool,
    args: Vec<String>,
    ok_message: String,
}

/// Modal prompt kind. (The `/` list filter uses `filter_mode` on the
/// main view instead of this prompt.)
enum PromptKind {
    /// Snooze spec input for a pane.
    Snooze { pane_id: String },
    /// Link spec input for a pane.
    Link { pane_id: String },
    /// Unlink spec input for a pane.
    Unlink { pane_id: String, hints: Vec<String> },
}

/// Console sections — the scope tabs mirror the GUI organize grouping
/// (inbox / all / hidden / attention) plus the read-only transition log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Inbox,
    All,
    Hidden,
    Attention,
    Log,
}

impl Section {
    const ALL: [Section; 5] = [
        Section::Inbox,
        Section::All,
        Section::Hidden,
        Section::Attention,
        Section::Log,
    ];

    fn key(self) -> char {
        match self {
            Section::Inbox => '1',
            Section::All => '2',
            Section::Hidden => '3',
            Section::Attention => '4',
            Section::Log => '5',
        }
    }

    fn label(self) -> &'static str {
        match self {
            Section::Inbox => "inbox",
            Section::All => "all",
            Section::Hidden => "hidden",
            Section::Attention => "attention",
            Section::Log => "log",
        }
    }

    fn scope(self) -> Option<InboxScope> {
        match self {
            Section::Inbox => Some(InboxScope::Inbox),
            Section::All => Some(InboxScope::All),
            Section::Hidden => Some(InboxScope::Hidden),
            Section::Attention => Some(InboxScope::Attention),
            Section::Log => None,
        }
    }
}

enum Screen {
    /// The sectioned operations console (base view).
    Surface,
    /// `expanded` element: item detail pager.
    Detail { title: String, lines: Vec<String> },
    /// `field`/overlay: text prompt (link spec, unlink ref, custom snooze).
    Prompt {
        kind: PromptKind,
        draft: String,
        placeholder: String,
        label: String,
    },
    /// `overlay`: confirm-gated mutation.
    Confirm { mutation: PendingMutation },
    /// `menu` overlay: per-item action picker or snooze presets.
    Menu {
        title: String,
        entries: Vec<MenuEntry>,
        cursor: usize,
        /// Pane the menu acts on (snooze presets need it after selection).
        pane_id: Option<String>,
    },
    /// `overlay`: keymap help.
    Help,
}

/// One row in a [`Screen::Menu`] overlay.
#[derive(Clone)]
struct MenuEntry {
    label: String,
    detail: String,
    enabled: bool,
    reason: Option<String>,
    action: MenuAction,
}

#[derive(Clone)]
enum MenuAction {
    /// Route a pane verb key through `verb()`.
    Verb(char),
    /// Snooze with an already-validated preset spec (e.g. "+1h").
    Snooze(String),
    /// Swap to the free-form snooze spec prompt.
    SnoozeCustom,
    /// Open the preset-duration snooze menu for the same pane.
    SnoozeOpen,
    /// Open item detail.
    Detail,
}

/// Mouse hit ids (tui-surfaces/v2 §5). Plugins own the id namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboxHit {
    Refresh,
    Tab(usize),
    /// Visible item index in the filtered list.
    ItemRow(usize),
    /// (item index, action): 0=settle 1=snooze 2=restore 3=pin 4=menu.
    ItemChip(usize, u8),
    /// Filter field row — click to focus.
    FilterFocus,
    /// Menu overlay row index.
    MenuRow(usize),
    ConfirmYes,
    ConfirmNo,
}

impl InboxHit {
    fn id(self) -> u32 {
        match self {
            InboxHit::Refresh => 1,
            InboxHit::Tab(i) => 100 + i as u32,
            InboxHit::ItemRow(i) => 1_000 + i as u32,
            InboxHit::ItemChip(i, a) => 500_000 + i as u32 * 8 + a as u32,
            InboxHit::FilterFocus => 2,
            InboxHit::MenuRow(i) => 700_000 + i as u32,
            InboxHit::ConfirmYes => 990_000,
            InboxHit::ConfirmNo => 990_001,
        }
    }

    fn from_id(id: u32) -> Option<InboxHit> {
        Some(match id {
            1 => InboxHit::Refresh,
            2 => InboxHit::FilterFocus,
            990_000 => InboxHit::ConfirmYes,
            990_001 => InboxHit::ConfirmNo,
            i if (100..105).contains(&i) => InboxHit::Tab((i - 100) as usize),
            i if (1_000..100_000).contains(&i) => InboxHit::ItemRow((i - 1_000) as usize),
            i if (500_000..700_000).contains(&i) => {
                let v = i - 500_000;
                InboxHit::ItemChip((v / 8) as usize, (v % 8) as u8)
            }
            i if (700_000..990_000).contains(&i) => InboxHit::MenuRow((i - 700_000) as usize),
            _ => return None,
        })
    }
}

struct App {
    ctx: PinnedContext,
    screen: Screen,
    items: Vec<TuiItem>,
    generated_at: Option<String>,
    state: ViewState,
    section: Section,
    cursor: usize,
    scroll_top: usize,
    /// Inline filter field; text filters the list live.
    filter: FieldState,
    filter_focus: bool,
    status: String,
    /// Scroll offset for the `expanded` detail view.
    expanded_scroll: usize,
    /// `log` section content, loaded on demand.
    log_lines: Option<Vec<String>>,
    log_loading: bool,
    log_scroll: usize,
    /// Mouse hit regions registered during the last render.
    hits: HitMap,
}

impl App {
    fn new(ctx: PinnedContext) -> Self {
        App {
            ctx,
            screen: Screen::Surface,
            items: Vec::new(),
            generated_at: None,
            state: ViewState::Loading,
            section: Section::Inbox,
            cursor: 0,
            scroll_top: 0,
            filter: FieldState::empty(),
            filter_focus: false,
            status: "loading…".to_string(),
            expanded_scroll: 0,
            log_lines: None,
            log_loading: false,
            log_scroll: 0,
            hits: HitMap::new(),
        }
    }

    fn session_label(&self) -> String {
        self.ctx
            .session
            .clone()
            .or_else(|| self.ctx.socket_path.clone())
            .unwrap_or_else(|| "unknown session".to_string())
    }

    fn filtered(&self) -> Vec<TuiItem> {
        match self.section.scope() {
            Some(scope) => visible_items(&self.items, scope, &self.filter.text),
            None => Vec::new(),
        }
    }

    fn clamp_cursor(&mut self) {
        let n = self.filtered().len();
        if self.cursor >= n {
            self.cursor = n.saturating_sub(1);
        }
        if self.scroll_top > n.saturating_sub(1) {
            self.scroll_top = n.saturating_sub(1);
        }
    }

    fn current(&self) -> Option<TuiItem> {
        self.filtered().get(self.cursor).cloned()
    }

    fn refresh(&mut self) {
        self.state = ViewState::Loading;
        match run_list() {
            ListOutcome::Err(e) => {
                self.state = ViewState::Error(e);
                self.status = "list failed — R to retry".to_string();
            }
            ListOutcome::Ok { payload } => {
                self.items = payload.items.unwrap_or_default();
                self.generated_at = payload.generated_at;
                self.state = ViewState::Ready;
                self.clamp_cursor();
                let mut bits: Vec<String> = Vec::new();
                if let Some(c) = payload.counts {
                    bits.push(format!("{} inbox", c.inbox));
                    bits.push(format!("{} attention", c.attention));
                }
                self.status = if bits.is_empty() {
                    String::new()
                } else {
                    bits.join(" · ")
                };
            }
        }
    }

    fn show_detail(&mut self, item: &TuiItem) {
        let lines = item_detail_lines(item, self.generated_at.as_deref());
        self.expanded_scroll = 0;
        self.screen = Screen::Detail {
            title: format!("Inbox item — {}", item.pane_id),
            lines,
        };
    }

    // --- verbs ---------------------------------------------------------------------

    fn verb(&mut self, key: &str) {
        match key {
            "t" => self.set_section(Section::Log),
            "m" => {
                if let Some(item) = self.current() {
                    self.open_actions_menu(&item);
                }
            }
            "c" => self.mutate_reconcile(),
            _ => {
                let Some(item) = self.current() else { return };
                match key {
                    "s" => self.mutate_organize(
                        "settle",
                        &item,
                        "Settle pane?",
                        "Hides the pane from the inbox until its agent state changes. Reversible via restore; attention signals are never hidden.",
                        false,
                    ),
                    "n" => self.open_snooze_menu(&item),
                    "r" => self.mutate_organize(
                        "restore",
                        &item,
                        "Restore pane?",
                        "Clears all organize state (settled/snoozed/archived/pin/order) for this pane. Declared PR/Issue links are kept.",
                        false,
                    ),
                    "p" => {
                        let cmd = if item.pinned { "unpin" } else { "pin" };
                        self.mutate_organize(
                            cmd,
                            &item,
                            if item.pinned { "Unpin pane?" } else { "Pin pane?" },
                            if item.pinned {
                                "Removes the pin; the pane returns to normal ordering."
                            } else {
                                "Pins the pane to the top of the inbox. Layout hint only — never hides the pane."
                            },
                            false,
                        );
                    }
                    "a" => {
                        let archived = item.organize.as_ref().map(|o| o.kind == "archived").unwrap_or(false);
                        let cmd = if archived { "unarchive" } else { "archive" };
                        self.mutate_organize(
                            cmd,
                            &item,
                            if archived { "Unarchive pane?" } else { "Archive pane?" },
                            "Archive hides the pane from the default inbox view (like settle) but is cleared by the same generation rules. It never stops or closes the agent.",
                            false,
                        );
                    }
                    "[" | "]" => self.mutate_order(if key == "[" { OrderDir::Up } else { OrderDir::Down }, &item),
                    "l" => {
                        self.screen = Screen::Prompt {
                            kind: PromptKind::Link { pane_id: item.pane_id.clone() },
                            draft: String::new(),
                            placeholder: "pr owner/repo#123".to_string(),
                            label: "Link tracker — pr <owner>/<repo>#<n>  or  issue <owner>/<repo>#<n>".to_string(),
                        };
                    }
                    "u" => {
                        if item.links.is_empty() {
                            self.status = format!("{} has no declared links", item.pane_id);
                            return;
                        }
                        let hints: Vec<String> = item.links.iter().map(|l| l.ref_.clone()).collect();
                        let placeholder = hints.first().cloned().unwrap_or_default();
                        let label = format!("Unlink — {}", hints.join(", "));
                        self.screen = Screen::Prompt {
                            kind: PromptKind::Unlink { pane_id: item.pane_id.clone(), hints },
                            draft: String::new(),
                            placeholder,
                            label,
                        };
                    }
                    _ => {}
                }
            }
        }
    }

    /// Fresh read + stale check + confirm-gate. Returns the mutation to
    /// confirm, or reports the failure in the status line.
    fn build_mutation(
        &mut self,
        item: &TuiItem,
        title: &str,
        consequence: &str,
        danger: bool,
        args: Vec<String>,
        ok_message: String,
    ) {
        // 1. Re-read before mutating: stale generation ⇒ abort + refresh.
        let fresh = run_list();
        let fresh_items: Vec<TuiItem> = match &fresh {
            ListOutcome::Ok { payload } => payload.items.clone().unwrap_or_default(),
            ListOutcome::Err(e) => {
                self.status = format!("revalidate failed: {}", e);
                return;
            }
        };
        let after = fresh_items.iter().find(|i| i.pane_id == item.pane_id);
        let verdict = stale_check(Some(item), after);
        match verdict {
            StaleVerdict::Ok => {}
            StaleVerdict::Gone { reason } => {
                self.stale_abort(fresh_items, &item.pane_id, "stale_pane", &reason);
                return;
            }
            StaleVerdict::Stale { reason } => {
                self.stale_abort(fresh_items, &item.pane_id, "stale_generation", &reason);
                return;
            }
        }
        // 2. Explicit confirmation with the exact target (contract item 5).
        let mut target_lines = vec![format!("pane: {}", item.pane_id)];
        if let Some(t) = &item.title {
            target_lines.push(format!("title: {}", t));
        }
        if let Some(c) = &item.cwd {
            target_lines.push(format!("cwd: {}", c));
        }
        target_lines.push(format!("cli: inbox {}", args.join(" ")));
        self.screen = Screen::Confirm {
            mutation: PendingMutation {
                title: title.to_string(),
                target_lines,
                consequence: consequence.to_string(),
                danger,
                args,
                ok_message,
            },
        };
    }

    /// Abort a mutation on a stale/gone generation: refresh the list and
    /// report honestly (contract §3.3).
    fn stale_abort(&mut self, fresh_items: Vec<TuiItem>, pane_id: &str, kind: &str, reason: &str) {
        self.items = fresh_items;
        self.state = ViewState::Ready;
        self.clamp_cursor();
        self.status = format!("{}: {} — list refreshed", kind, reason);
        let _ = pane_id;
    }

    fn mutate_organize(
        &mut self,
        command: &str,
        item: &TuiItem,
        title: &str,
        consequence: &str,
        danger: bool,
    ) {
        let args = vec![command.to_string(), item.pane_id.clone()];
        self.build_mutation(
            item,
            title,
            consequence,
            danger,
            args.clone(),
            format!("{} {}", command, item.pane_id),
        );
        let _ = args;
    }

    fn run_confirmed(&mut self, mutation: PendingMutation) {
        self.status = format!(
            "running: {}…",
            mutation.args.first().map(|s| s.as_str()).unwrap_or("?")
        );
        let result = run_domain(&mutation.args);
        self.screen = Screen::Surface;
        if result.status != 0 {
            self.status = format!(
                "error: {}",
                cli_error_message(result.status, &result.stdout, &result.stderr)
            );
            return;
        }
        let mut warning_note = String::new();
        let mut summary_override: Option<String> = None;
        if let Ok(doc) = serde_json::from_str::<Value>(&result.stdout) {
            if let Some(w) = doc.get("warnings").and_then(|v| v.as_array()) {
                if !w.is_empty() {
                    warning_note = format!(
                        " ({} warning{})",
                        w.len(),
                        if w.len() == 1 { "" } else { "s" }
                    );
                }
            }
            // Session-scoped reconcile reports a count summary.
            if mutation.args == ["reconcile"] {
                let count = |k: &str| {
                    doc.get(k)
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0)
                };
                summary_override = Some(format!(
                    "reconcile: cleared={} pruned={} projected={}",
                    count("cleared"),
                    count("pruned"),
                    count("projected")
                ));
            }
        }
        self.refresh();
        let base = summary_override.unwrap_or_else(|| mutation.ok_message.clone());
        self.status = format!("{}{}", base, warning_note);
    }

    fn mutate_order(&mut self, dir: OrderDir, item: &TuiItem) {
        let fresh = run_list();
        let fresh_items: Vec<TuiItem> = match &fresh {
            ListOutcome::Ok { payload } => payload.items.clone().unwrap_or_default(),
            ListOutcome::Err(e) => {
                self.status = format!("revalidate failed: {}", e);
                return;
            }
        };
        match order_move_target(&fresh_items, &item.pane_id, dir) {
            tui_model::OrderMove::Err(e) => {
                self.status = e;
            }
            tui_model::OrderMove::Ok { flag, ref_pane_id } => {
                let Some(shown) = fresh_items
                    .iter()
                    .find(|i| i.pane_id == item.pane_id)
                    .cloned()
                else {
                    self.status =
                        format!("stale_pane: {} is no longer in the session", item.pane_id);
                    return;
                };
                let dir_name = match dir {
                    OrderDir::Up => "up",
                    OrderDir::Down => "down",
                };
                self.build_mutation(
                    &shown,
                    &format!("Move pane {}?", dir_name),
                    &format!(
                        "Rewrites manual order ranks so {} moves {} within its pinned/attention group. Layout hint only.",
                        item.pane_id, dir_name
                    ),
                    false,
                    vec!["order".to_string(), item.pane_id.clone(), flag.to_string(), ref_pane_id],
                    format!("moved {} {}", item.pane_id, dir_name),
                );
            }
        }
    }

    fn prompt_submit(&mut self) {
        let screen = std::mem::replace(&mut self.screen, Screen::Surface);
        let Screen::Prompt { kind, draft, .. } = screen else {
            return;
        };
        match kind {
            PromptKind::Snooze { pane_id } => match validate_snooze_spec(&draft) {
                tui_model::SnoozeSpec::Err(e) => {
                    self.status = format!("invalid snooze spec: {}", e);
                }
                tui_model::SnoozeSpec::Ok(spec) => {
                    if let Some(item) = self.items.iter().find(|i| i.pane_id == pane_id).cloned() {
                        let ok_message = format!("snoozed {} until {}", pane_id, spec);
                        self.build_mutation(
                                &item,
                                "Snooze pane?",
                                &format!("Hides the pane until {}, then it returns automatically. Reversible via restore.", spec),
                                false,
                                vec!["snooze".to_string(), pane_id, "--until".to_string(), spec],
                                ok_message,
                            );
                    }
                }
            },
            PromptKind::Link { pane_id } => {
                if draft.trim().is_empty() {
                    self.status = "cancelled".to_string();
                    return;
                }
                match parse_link_spec(&draft) {
                    tui_model::LinkSpec::Err(e) => {
                        self.status = format!("invalid link: {}", e);
                    }
                    tui_model::LinkSpec::Ok { kind, flag, ref_ } => {
                        if let Some(item) =
                            self.items.iter().find(|i| i.pane_id == pane_id).cloned()
                        {
                            let ok_message = format!("linked {} → {}", ref_, pane_id);
                            self.build_mutation(
                                &item,
                                &format!("Link {}?", kind.to_uppercase()),
                                &format!(
                                    "Declares {} as a user-owned {} reference on {}. Verified via gh when available; recorded either way.",
                                    ref_, kind, pane_id
                                ),
                                false,
                                vec!["link".to_string(), pane_id, flag.to_string(), ref_, "--verify".to_string()],
                                ok_message,
                            );
                        }
                    }
                }
            }
            PromptKind::Unlink { pane_id, hints } => {
                if draft.trim().is_empty() {
                    self.status = "cancelled".to_string();
                    return;
                }
                let mut spec = parse_link_spec(&draft);
                if matches!(spec, tui_model::LinkSpec::Err(_)) {
                    let bare = draft.trim().to_string();
                    if let Some(existing) = self
                        .items
                        .iter()
                        .find(|i| i.pane_id == pane_id)
                        .and_then(|i| i.links.iter().find(|l| l.ref_ == bare))
                        .cloned()
                    {
                        spec = tui_model::LinkSpec::Ok {
                            kind: match existing.kind.as_str() {
                                "issue" => "issue",
                                _ => "pr",
                            },
                            flag: if existing.kind == "issue" {
                                "--issue"
                            } else {
                                "--pr"
                            },
                            ref_: existing.ref_.clone(),
                        };
                    }
                }
                match spec {
                    tui_model::LinkSpec::Err(e) => {
                        self.status = format!("invalid unlink: {}", e);
                    }
                    tui_model::LinkSpec::Ok { kind, flag, ref_ } => {
                        let _ = hints;
                        if let Some(item) =
                            self.items.iter().find(|i| i.pane_id == pane_id).cloned()
                        {
                            let ok_message = format!("unlinked {} from {}", ref_, pane_id);
                            self.build_mutation(
                                &item,
                                "Remove link?",
                                &format!(
                                    "Removes the declared {} link {} from {}. The pane's organize state is unaffected.",
                                    kind, ref_, pane_id
                                ),
                                false,
                                vec!["unlink".to_string(), pane_id, flag.to_string(), ref_],
                                ok_message,
                            );
                        }
                    }
                }
            }
        }
    }

    /// Switch console section; `Log` loads its read-only feed lazily.
    fn set_section(&mut self, section: Section) {
        if self.section == section {
            return;
        }
        self.section = section;
        self.cursor = 0;
        self.scroll_top = 0;
        self.log_scroll = 0;
        self.clamp_cursor();
        if section == Section::Log && self.log_lines.is_none() && !self.log_loading {
            self.load_log();
        }
    }

    fn load_log(&mut self) {
        self.log_loading = true;
        self.status = "reading transitions…".to_string();
        let result = run_domain(&[
            "transitions".to_string(),
            "--limit".to_string(),
            "50".to_string(),
        ]);
        if result.status != 0 {
            self.log_loading = false;
            self.status = format!(
                "transitions failed: {}",
                cli_error_message(result.status, &result.stdout, &result.stderr)
            );
            return;
        }
        let mut lines: Vec<String> = Vec::new();
        match serde_json::from_str::<Value>(&result.stdout) {
            Ok(doc) => {
                let head = doc
                    .get("head_seq")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "?".to_string());
                let oldest = doc
                    .get("oldest_seq")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".to_string());
                let dropped = doc
                    .get("dropped")
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "0".to_string());
                lines.push(format!(
                    "head_seq={} oldest={} dropped={}",
                    head, oldest, dropped
                ));
                lines.push(String::new());
                let items = doc
                    .get("transitions")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if items.is_empty() {
                    lines.push("(no transitions recorded)".to_string());
                }
                for t in &items {
                    let seq = t
                        .get("seq")
                        .map(|v| v.to_string())
                        .unwrap_or_else(|| "?".to_string());
                    let kind = t.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
                    let pane = t.get("pane_id").and_then(|v| v.as_str()).unwrap_or("?");
                    let at = t.get("at").and_then(|v| v.as_str()).unwrap_or("?");
                    let cause = t
                        .get("cause")
                        .and_then(|v| v.as_str())
                        .map(|c| format!(" ({})", c))
                        .unwrap_or_default();
                    let ws = t
                        .get("workspace_id")
                        .and_then(|v| v.as_str())
                        .map(|w| format!(" ws={}", w))
                        .unwrap_or_default();
                    lines.push(format!(
                        "#{} {} {} @ {}{}{}",
                        seq, kind, pane, at, cause, ws
                    ));
                }
            }
            Err(_) => lines.push("could not parse transitions output".to_string()),
        }
        self.log_lines = Some(lines);
        self.log_loading = false;
        self.log_scroll = 0;
        self.status = String::new();
    }

    // --- menus -------------------------------------------------------------------

    fn organize_kind(item: &TuiItem) -> Option<&str> {
        item.organize.as_ref().map(|o| o.kind.as_str())
    }

    /// Per-item action menu — the GUI card's organize-action set with
    /// disabled reasons (contract §3.3 `menu`).
    fn open_actions_menu(&mut self, item: &TuiItem) {
        let kind = Self::organize_kind(item);
        let organized = kind.is_some();
        let entries = vec![
            MenuEntry {
                label: "detail".to_string(),
                detail: String::new(),
                enabled: true,
                reason: None,
                action: MenuAction::Detail,
            },
            MenuEntry {
                label: "settle".to_string(),
                detail: "hide until agent state changes".to_string(),
                enabled: kind != Some("settled"),
                reason: (kind == Some("settled")).then(|| "already settled".to_string()),
                action: MenuAction::Verb('s'),
            },
            MenuEntry {
                label: "snooze".to_string(),
                detail: "hide until a deadline".to_string(),
                enabled: true,
                reason: None,
                action: MenuAction::SnoozeOpen,
            },
            MenuEntry {
                label: "restore".to_string(),
                detail: "clear all organize state".to_string(),
                enabled: organized,
                reason: (!organized).then(|| "nothing to restore".to_string()),
                action: MenuAction::Verb('r'),
            },
            MenuEntry {
                label: if item.pinned { "unpin" } else { "pin" }.to_string(),
                detail: "layout hint only".to_string(),
                enabled: true,
                reason: None,
                action: MenuAction::Verb('p'),
            },
            MenuEntry {
                label: if kind == Some("archived") {
                    "unarchive"
                } else {
                    "archive"
                }
                .to_string(),
                detail: "hide from default inbox".to_string(),
                enabled: true,
                reason: None,
                action: MenuAction::Verb('a'),
            },
            MenuEntry {
                label: "move up".to_string(),
                detail: String::new(),
                enabled: item.in_inbox,
                reason: (!item.in_inbox).then(|| "hidden panes cannot be ordered".to_string()),
                action: MenuAction::Verb('['),
            },
            MenuEntry {
                label: "move down".to_string(),
                detail: String::new(),
                enabled: item.in_inbox,
                reason: (!item.in_inbox).then(|| "hidden panes cannot be ordered".to_string()),
                action: MenuAction::Verb(']'),
            },
            MenuEntry {
                label: "link PR/Issue".to_string(),
                detail: String::new(),
                enabled: true,
                reason: None,
                action: MenuAction::Verb('l'),
            },
            MenuEntry {
                label: "unlink".to_string(),
                detail: String::new(),
                enabled: !item.links.is_empty(),
                reason: (item.links.is_empty()).then(|| "no declared links".to_string()),
                action: MenuAction::Verb('u'),
            },
        ];
        // Cursor lands on the first enabled entry.
        let cursor = entries.iter().position(|e| e.enabled).unwrap_or(0);
        self.screen = Screen::Menu {
            title: format!("actions — {}", item.pane_id),
            entries,
            cursor,
            pane_id: Some(item.pane_id.clone()),
        };
    }

    /// Snooze preset menu — the GUI duration picker. `custom…` falls
    /// back to the free-form spec prompt.
    fn open_snooze_menu(&mut self, item: &TuiItem) {
        let presets = ["+15m", "+30m", "+1h", "+4h", "+1d", "+3d"];
        let mut entries: Vec<MenuEntry> = presets
            .iter()
            .map(|spec| MenuEntry {
                label: format!("snooze {}", spec),
                detail: "until the deadline, then auto-restore".to_string(),
                enabled: true,
                reason: None,
                action: MenuAction::Snooze((*spec).to_string()),
            })
            .collect();
        entries.push(MenuEntry {
            label: "custom…".to_string(),
            detail: "+30m / +2h / +1d or ISO-8601".to_string(),
            enabled: true,
            reason: None,
            action: MenuAction::SnoozeCustom,
        });
        self.screen = Screen::Menu {
            title: format!("snooze — {}", item.pane_id),
            entries,
            cursor: 0,
            pane_id: Some(item.pane_id.clone()),
        };
    }

    /// Snooze with an already-validated preset/custom spec — the same
    /// confirm-gated mutation path the prompt submit uses.
    fn submit_snooze_spec(&mut self, pane_id: String, spec: String) {
        if let Some(item) = self.items.iter().find(|i| i.pane_id == pane_id).cloned() {
            let ok_message = format!("snoozed {} until {}", pane_id, spec);
            self.build_mutation(
                &item,
                "Snooze pane?",
                &format!(
                    "Hides the pane until {}, then it returns automatically. Reversible via restore.",
                    spec
                ),
                false,
                vec![
                    "snooze".to_string(),
                    pane_id,
                    "--until".to_string(),
                    spec,
                ],
                ok_message,
            );
        }
    }

    /// Explicit reconcile — the ONLY mutation that is not pane-scoped.
    fn mutate_reconcile(&mut self) {
        self.screen = Screen::Confirm {
            mutation: PendingMutation {
                title: "Run reconcile now?".to_string(),
                target_lines: vec![
                    format!("session: {}", self.session_label()),
                    "cli: inbox reconcile".to_string(),
                ],
                consequence: "Resolves expired snoozes and stale generation marks, prunes absent-pane entries, and re-projects pane metadata tokens. This is an explicit mutation — it never runs on open.".to_string(),
                danger: false,
                args: vec!["reconcile".to_string()],
                ok_message: "reconcile".to_string(),
            },
        };
    }

    // --- key handling ----------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != event::KeyEventKind::Press {
            return true;
        }
        match &self.screen {
            Screen::Surface => self.handle_surface_key(key),
            Screen::Detail { .. } | Screen::Help => self.handle_overlay_key(key),
            Screen::Prompt { .. } => self.handle_prompt_key(key),
            Screen::Confirm { .. } => self.handle_confirm_key(key),
            Screen::Menu { .. } => self.handle_menu_key(key),
        }
    }

    /// Scrollable `expanded` views and the help overlay.
    fn handle_overlay_key(&mut self, key: KeyEvent) -> bool {
        if matches!(self.screen, Screen::Detail { .. }) {
            let max = match &self.screen {
                Screen::Detail { lines, .. } => lines.len(),
                _ => 0,
            };
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.expanded_scroll = self.expanded_scroll.saturating_sub(1);
                    return true;
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.expanded_scroll = (self.expanded_scroll + 1).min(max);
                    return true;
                }
                KeyCode::PageUp => {
                    self.expanded_scroll = self.expanded_scroll.saturating_sub(10);
                    return true;
                }
                KeyCode::PageDown => {
                    self.expanded_scroll = (self.expanded_scroll + 10).min(max);
                    return true;
                }
                KeyCode::Home => {
                    self.expanded_scroll = 0;
                    return true;
                }
                KeyCode::End => {
                    self.expanded_scroll = max;
                    return true;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.screen = Screen::Surface;
                self.expanded_scroll = 0;
                true
            }
            // Overlays are modal: unhandled keys are swallowed, never
            // allowed to fall through and quit the TUI.
            _ => true,
        }
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => {
                self.screen = Screen::Surface;
                self.status = "cancelled".to_string();
                true
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                let screen = std::mem::replace(&mut self.screen, Screen::Surface);
                if let Screen::Confirm { mutation } = screen {
                    self.run_confirmed(mutation);
                }
                true
            }
            _ => true,
        }
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) -> bool {
        let Screen::Prompt { draft, .. } = &mut self.screen else {
            return true;
        };
        match key.code {
            KeyCode::Esc => {
                self.screen = Screen::Surface;
                true
            }
            KeyCode::Enter => {
                self.prompt_submit();
                true
            }
            KeyCode::Backspace => {
                draft.pop();
                true
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                draft.push(c);
                true
            }
            _ => true,
        }
    }

    /// `menu` overlay: j/k move, Enter selects, Esc cancels.
    fn handle_menu_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.screen = Screen::Surface;
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Screen::Menu {
                    entries, cursor, ..
                } = &mut self.screen
                {
                    *cursor = next_menu_index(entries, *cursor, -1);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Screen::Menu {
                    entries, cursor, ..
                } = &mut self.screen
                {
                    *cursor = next_menu_index(entries, *cursor, 1);
                }
                true
            }
            KeyCode::Enter => self.menu_select(),
            _ => true,
        }
    }

    fn menu_select(&mut self) -> bool {
        let (action, pane_id) = match &self.screen {
            Screen::Menu {
                entries,
                cursor,
                pane_id,
                ..
            } => match entries.get(*cursor) {
                Some(e) if e.enabled => (e.action.clone(), pane_id.clone()),
                _ => return true,
            },
            _ => return true,
        };
        // Verbs act on `current()` — sync the cursor to the pane the
        // menu was opened for (defensive: the cursor cannot move while
        // the modal is up, but keep the invariant explicit).
        if let Some(p) = &pane_id {
            if let Some(pos) = self.filtered().iter().position(|i| &i.pane_id == p) {
                self.cursor = pos;
            }
        }
        self.screen = Screen::Surface;
        match action {
            MenuAction::Verb(c) => {
                self.verb(&c.to_string());
            }
            MenuAction::Snooze(spec) => {
                if let Some(p) = pane_id {
                    self.submit_snooze_spec(p, spec);
                }
            }
            MenuAction::SnoozeCustom => {
                if let Some(p) = pane_id {
                    self.screen = Screen::Prompt {
                        kind: PromptKind::Snooze { pane_id: p },
                        draft: "+30m".to_string(),
                        placeholder: "+30m".to_string(),
                        label: "Snooze until — +30m / +2h / +1d or ISO-8601".to_string(),
                    };
                }
            }
            MenuAction::SnoozeOpen => {
                if let Some(item) = self
                    .items
                    .iter()
                    .find(|i| Some(&i.pane_id) == pane_id.as_ref())
                    .cloned()
                {
                    self.open_snooze_menu(&item);
                }
            }
            MenuAction::Detail => {
                if let Some(item) = self.current() {
                    self.show_detail(&item);
                }
            }
        }
        true
    }

    /// Base console: filter field owns keys while focused; otherwise
    /// section nav, cursor motion, verbs, and overlays.
    fn handle_surface_key(&mut self, key: KeyEvent) -> bool {
        // Inline filter field owns all keys while focused.
        if self.filter_focus {
            match key.code {
                KeyCode::Esc => self.filter_focus = false,
                KeyCode::Enter => self.filter_focus = false,
                KeyCode::Backspace => {
                    self.filter.backspace();
                }
                KeyCode::Delete => {
                    self.filter.delete();
                }
                KeyCode::Left => self.filter.move_left(),
                KeyCode::Right => self.filter.move_right(),
                KeyCode::Home => self.filter.cursor = 0,
                KeyCode::End => {
                    let len = self.filter.text.chars().count();
                    self.filter.cursor = len;
                }
                KeyCode::Char(c)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    self.filter.insert(c);
                }
                _ => {}
            }
            self.clamp_cursor();
            return true;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Char('q') => return false,
            KeyCode::Esc => return false,
            KeyCode::Char('?') | KeyCode::Char('h') => {
                self.screen = Screen::Help;
                return true;
            }
            KeyCode::Char('R') => {
                self.refresh();
                return true;
            }
            KeyCode::Tab => {
                self.cycle_section(1);
                return true;
            }
            KeyCode::BackTab => {
                self.cycle_section(-1);
                return true;
            }
            _ => {}
        }
        // Section number keys.
        for s in Section::ALL {
            if key.code == KeyCode::Char(s.key()) {
                self.set_section(s);
                return true;
            }
        }
        if self.section == Section::Log {
            // Log section: scroll-only read view.
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.log_scroll = self.log_scroll.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.log_scroll += 1;
                }
                KeyCode::PageUp => self.log_scroll = self.log_scroll.saturating_sub(10),
                KeyCode::PageDown => self.log_scroll += 10,
                KeyCode::Home => self.log_scroll = 0,
                KeyCode::End => self.log_scroll = usize::MAX,
                _ => {}
            }
            return true;
        }
        let list_len = self.filtered().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_cursor(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_cursor(1),
            KeyCode::PageUp => {
                for _ in 0..10 {
                    self.move_cursor(-1);
                }
            }
            KeyCode::PageDown => {
                for _ in 0..10 {
                    self.move_cursor(1);
                }
            }
            KeyCode::Home => {
                self.cursor = 0;
                self.scroll_top = 0;
            }
            KeyCode::End => {
                self.cursor = list_len.saturating_sub(1);
            }
            KeyCode::Char('/') => self.filter_focus = true,
            KeyCode::Enter => {
                if let Some(item) = self.current() {
                    self.show_detail(&item);
                }
            }
            KeyCode::Char('f') => self.cycle_section(1),
            KeyCode::Char(c) => {
                if matches!(self.state, ViewState::Ready) {
                    if matches!(c, 't' | 'c' | 'm') {
                        self.verb(&c.to_string());
                        return true;
                    }
                    if self.current().is_some()
                        && matches!(c, 's' | 'n' | 'r' | 'p' | 'a' | '[' | ']' | 'l' | 'u')
                    {
                        self.verb(&c.to_string());
                        return true;
                    }
                }
            }
            _ => {}
        }
        let _ = list_len;
        true
    }

    fn move_cursor(&mut self, delta: isize) {
        let n = self.filtered().len();
        if n == 0 {
            return;
        }
        self.cursor = ((self.cursor as isize + delta).rem_euclid(n as isize)) as usize;
        self.clamp_cursor();
    }

    fn cycle_section(&mut self, dir: isize) {
        let n = Section::ALL.len() as isize;
        let idx = Section::ALL
            .iter()
            .position(|s| *s == self.section)
            .unwrap_or(0) as isize;
        let next = ((idx + dir).rem_euclid(n)) as usize;
        self.set_section(Section::ALL[next]);
    }

    // --- mouse ------------------------------------------------------------------------

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(hit) = self.hits.hit(mouse.column, mouse.row) {
                    self.dispatch_hit(hit);
                } else if matches!(self.screen, Screen::Menu { .. }) {
                    // Outside-click closes the menu (contract §3.1).
                    self.screen = Screen::Surface;
                }
            }
            MouseEventKind::ScrollUp => self.scroll_wheel(-3),
            MouseEventKind::ScrollDown => self.scroll_wheel(3),
            _ => {}
        }
    }

    fn scroll_wheel(&mut self, delta: isize) {
        match self.screen {
            Screen::Detail { .. } => {
                let max = match &self.screen {
                    Screen::Detail { lines, .. } => lines.len(),
                    _ => 0,
                };
                self.expanded_scroll =
                    (self.expanded_scroll as isize + delta).clamp(0, max as isize) as usize;
            }
            Screen::Surface if self.section == Section::Log => {
                if delta < 0 {
                    self.log_scroll = self.log_scroll.saturating_sub(delta.unsigned_abs());
                } else {
                    self.log_scroll += delta as usize;
                }
            }
            Screen::Surface => self.move_cursor(delta.signum()),
            _ => {}
        }
    }

    fn dispatch_hit(&mut self, id: u32) {
        let Some(hit) = InboxHit::from_id(id) else {
            return;
        };
        match hit {
            InboxHit::Refresh => self.refresh(),
            InboxHit::Tab(i) => {
                if let Some(s) = Section::ALL.get(i) {
                    self.set_section(*s);
                }
            }
            InboxHit::ItemRow(i) => {
                let n = self.filtered().len();
                if i < n {
                    self.cursor = i;
                }
            }
            InboxHit::ItemChip(i, 0) => {
                if let Some(item) = self.filtered().get(i).cloned() {
                    self.cursor = i;
                    self.verb("s");
                    let _ = item;
                }
            }
            InboxHit::ItemChip(i, 1) => {
                self.cursor = i.min(self.filtered().len().saturating_sub(1));
                if let Some(item) = self.current() {
                    self.open_snooze_menu(&item);
                }
            }
            InboxHit::ItemChip(i, 2) => {
                self.cursor = i.min(self.filtered().len().saturating_sub(1));
                self.verb("r");
            }
            InboxHit::ItemChip(i, 3) => {
                self.cursor = i.min(self.filtered().len().saturating_sub(1));
                self.verb("p");
            }
            InboxHit::ItemChip(i, 4) => {
                self.cursor = i.min(self.filtered().len().saturating_sub(1));
                if let Some(item) = self.current() {
                    self.open_actions_menu(&item);
                }
            }
            InboxHit::ItemChip(_, _) => {}
            InboxHit::FilterFocus => self.filter_focus = true,
            InboxHit::MenuRow(i) => {
                if let Screen::Menu {
                    entries, cursor, ..
                } = &mut self.screen
                {
                    if i < entries.len() && entries[i].enabled {
                        *cursor = i;
                    }
                }
            }
            InboxHit::ConfirmYes => {
                if let Screen::Confirm { mutation } =
                    std::mem::replace(&mut self.screen, Screen::Surface)
                {
                    self.run_confirmed(mutation);
                }
            }
            InboxHit::ConfirmNo => {
                if matches!(self.screen, Screen::Confirm { .. }) {
                    self.screen = Screen::Surface;
                    self.status = "cancelled".to_string();
                }
            }
        }
    }
}

/// Next enabled menu index after `cursor` in direction `delta`,
/// skipping disabled entries.
fn next_menu_index(entries: &[MenuEntry], cursor: usize, delta: isize) -> usize {
    let enabled: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| e.enabled)
        .map(|(i, _)| i)
        .collect();
    if enabled.is_empty() {
        return cursor;
    }
    let pos = enabled.iter().position(|&i| i >= cursor).unwrap_or(0);
    enabled[((pos as isize + delta).rem_euclid(enabled.len() as isize)) as usize]
}

/// One rendered body line plus its mouse hit regions.
/// Hit x offsets are relative to the row's left edge *before* the
/// cursor "▸ " prefix is applied.
struct BodyRow {
    line: Line<'static>,
    hits: Vec<(InboxHit, u16, u16)>,
}

fn render(app: &mut App, frame: &mut ratatui::Frame) {
    app.hits.clear();
    let area = frame.area();
    if area.width < 4 || area.height < 6 {
        return;
    }

    // Layout: state strip (2) + section/filter strip (1) + body + status (1).
    let strip_h = 3u16;
    let status_h = 1u16;
    let body_h = area.height.saturating_sub(strip_h + status_h);
    if body_h == 0 {
        return;
    }
    let body = Rect {
        x: area.x,
        y: area.y + strip_h,
        width: area.width,
        height: body_h,
    };
    let status_y = area.y + area.height - 1;

    render_state_strip(app, frame, area);
    render_section_strip(app, frame, area.x, area.y + 2, area.width);

    // Take the screen out so overlay renderers can borrow `app` for
    // hit registration; restored before the status hint reads it.
    let screen = std::mem::replace(&mut app.screen, Screen::Surface);
    match &screen {
        Screen::Surface => render_surface_body(app, frame, body),
        Screen::Detail { title, lines } => {
            render_detail_pager(app, frame, body, title, lines);
        }
        Screen::Help => render_help_overlay(app, frame, body),
        Screen::Prompt {
            kind,
            draft,
            placeholder,
            label,
        } => {
            let hints: Vec<String> = match kind {
                PromptKind::Unlink { hints, .. } => hints.clone(),
                _ => Vec::new(),
            };
            render_prompt_overlay(app, frame, body, label, draft, placeholder, &hints);
        }
        Screen::Confirm { mutation } => {
            render_confirm_overlay(app, frame, body, mutation);
        }
        Screen::Menu {
            title,
            entries,
            cursor,
            ..
        } => {
            render_menu_overlay(app, frame, body, title, entries, *cursor);
        }
    }
    app.screen = screen;

    let hint = status_hint(app);
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(
                format!(" {} ", sanitize_display(&app.status)),
                Style::default().add_modifier(Modifier::DIM),
            ),
            Span::styled(hint, Style::default().fg(ratatui::style::Color::DarkGray)),
        ])),
        Rect {
            x: area.x,
            y: status_y,
            width: area.width,
            height: 1,
        },
    );
}

/// Row 0: surface title + counts + refresh chip. Row 1: generated-at /
/// busy status. All untrusted strings sanitized.
fn render_state_strip(app: &mut App, frame: &mut ratatui::Frame, area: Rect) {
    let width = area.width;
    let sess = sanitize_display(&app.session_label());
    let mut spans: Vec<Span> = vec![
        Span::styled(" inbox ", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("— {}", sess),
            Style::default().add_modifier(Modifier::DIM),
        ),
    ];
    match &app.state {
        ViewState::Ready => {
            let vis = app.filtered().len();
            spans.push(Span::styled(
                format!("  {}/{}", vis, app.items.len()),
                Style::default().fg(ratatui::style::Color::DarkGray),
            ));
        }
        ViewState::Loading => {
            spans.push(Span::styled(
                "  loading…",
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        ViewState::Error(e) => {
            spans.push(Span::styled(
                format!("  ✗ {}", sanitize_display(e)),
                Style::default().fg(ratatui::style::Color::Red),
            ));
        }
    }
    let chip_text = "[ ⟳ ]";
    let chip_w = chip_text.chars().count() as u16;
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    if (used as u16) + chip_w + 2 <= width {
        let pad = width - used as u16 - chip_w;
        spans.push(Span::raw(" ".repeat(pad as usize)));
        spans.push(Span::styled(chip_text, Style::default()));
        if matches!(app.screen, Screen::Surface) {
            app.hits.push(
                InboxHit::Refresh.id(),
                Rect::new(area.x + width - chip_w, area.y, chip_w, 1),
            );
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect {
            x: area.x,
            y: area.y,
            width,
            height: 1,
        },
    );

    // Row 1: generated-at + organize totals.
    let mut spans2: Vec<Span> = Vec::new();
    if let Some(g) = &app.generated_at {
        spans2.push(Span::styled(
            format!(" as of {}", sanitize_display(g)),
            Style::default().add_modifier(Modifier::DIM),
        ));
    }
    if matches!(app.state, ViewState::Ready) {
        let organized = app.items.iter().filter(|i| i.organize.is_some()).count();
        let attention = app.items.iter().filter(|i| i.attention).count();
        spans2.push(Span::styled(
            format!("  organized:{} attention:{}", organized, attention),
            Style::default().fg(ratatui::style::Color::DarkGray),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans2)),
        Rect {
            x: area.x,
            y: area.y + 1,
            width,
            height: 1,
        },
    );
}

/// Section tab strip + inline filter field. Tabs are clickable; the
/// filter row focuses the field for typing.
fn render_section_strip(app: &mut App, frame: &mut ratatui::Frame, x: u16, y: u16, width: u16) {
    let mut spans: Vec<Span> = Vec::new();
    let mut cx = x;
    let interactive = matches!(app.screen, Screen::Surface);
    let narrow = width < 60;
    for (i, s) in Section::ALL.iter().enumerate() {
        let label: String = if narrow {
            s.label().chars().take(4).collect()
        } else {
            s.label().to_string()
        };
        let text = format!(" {} ", label);
        let style = if *s == app.section && interactive {
            Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        let w = text.chars().count() as u16;
        spans.push(Span::styled(text, style));
        if interactive {
            app.hits.push(InboxHit::Tab(i).id(), Rect::new(cx, y, w, 1));
        }
        cx += w;
    }
    // Filter field, right-aligned: ` filter: text▏ `
    let field_prefix = " filter: ";
    // Render the cursor at FieldState.cursor (char index), not EOL.
    let chars: Vec<char> = app.filter.text.chars().collect();
    let cur = app.filter.cursor.min(chars.len());
    let mut ftext = String::new();
    if app.filter_focus {
        for (i, c) in chars.iter().enumerate() {
            if i == cur {
                ftext.push('▏');
            }
            ftext.push(*c);
        }
        if cur == chars.len() {
            ftext.push('▏');
        }
    } else {
        ftext = app.filter.text.clone();
    }
    let fbudget =
        (width as usize).saturating_sub(field_prefix.chars().count() + ftext.chars().count() + 8);
    let ftext: String = ftext.chars().take(fbudget.max(8)).collect();
    let field_text = format!("{}{}", field_prefix, ftext);
    let fw = field_text.chars().count() as u16;
    if cx + fw + 4 <= x + width {
        while cx < x + width - fw {
            spans.push(Span::raw(" "));
            cx += 1;
        }
        let fstyle = if app.filter_focus {
            Style::default()
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(field_text.clone(), fstyle));
        if interactive {
            app.hits.push(
                InboxHit::FilterFocus.id(),
                Rect::new(x + width - fw, y, fw, 1),
            );
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)),
        Rect {
            x,
            y,
            width,
            height: 1,
        },
    );
}

fn render_surface_body(app: &mut App, frame: &mut ratatui::Frame, body: Rect) {
    match app.state {
        ViewState::Loading => {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    " loading…",
                    Style::default().add_modifier(Modifier::DIM),
                ))),
                body,
            );
            return;
        }
        ViewState::Error(ref e) => {
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(" ✗ ", Style::default().fg(ratatui::style::Color::Red)),
                    Span::raw(sanitize_display(e)),
                ])),
                body,
            );
            return;
        }
        ViewState::Ready => {}
    }
    if app.section == Section::Log {
        render_log_body(app, frame, body);
        return;
    }
    let rows = item_rows(app, body.width);
    if rows.is_empty() {
        let empty = match app.section {
            Section::Inbox => "inbox is clear — nothing needs attention",
            Section::All => "no panes in this session",
            Section::Hidden => "no organized/hidden panes",
            Section::Attention => "no panes flagged for attention",
            Section::Log => unreachable!(),
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", empty),
                Style::default().add_modifier(Modifier::DIM),
            ))),
            body,
        );
        return;
    }
    let visible = body.height as usize;
    // Keep the cursor row inside the scroll window.
    if app.cursor < app.scroll_top {
        app.scroll_top = app.cursor;
    }
    if app.cursor >= app.scroll_top + visible {
        app.scroll_top = app.cursor + 1 - visible;
    }
    app.scroll_top = app.scroll_top.min(rows.len().saturating_sub(1));

    for (i, row) in rows.iter().skip(app.scroll_top).take(visible).enumerate() {
        let y = body.y + i as u16;
        let mut line = row.line.clone();
        let idx = app.scroll_top + i;
        if idx == app.cursor {
            line.spans.insert(
                0,
                Span::styled(
                    "▸ ".to_string(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            );
        }
        let xoff = if idx == app.cursor { 2 } else { 0 };
        // Full-row click target first — chips are pushed after and win
        // via topmost-hit resolution.
        app.hits.push(
            InboxHit::ItemRow(idx).id(),
            Rect::new(body.x, y, body.width, 1),
        );
        for (hit, hx, hw) in &row.hits {
            app.hits
                .push(hit.id(), Rect::new(body.x + hx + xoff, y, *hw, 1));
        }
        frame.render_widget(
            Paragraph::new(line),
            Rect {
                x: body.x,
                y,
                width: body.width,
                height: 1,
            },
        );
    }
    if rows.len() > visible {
        let note = format!(" {}/{} ", app.cursor + 1, rows.len());
        frame.render_widget(
            Paragraph::new(Span::styled(
                note,
                Style::default().add_modifier(Modifier::DIM),
            )),
            Rect {
                x: body.x + body.width.saturating_sub(10),
                y: body.y + body.height - 1,
                width: 10,
                height: 1,
            },
        );
    }
}

fn render_log_body(app: &mut App, frame: &mut ratatui::Frame, body: Rect) {
    if app.log_loading {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " reading transitions…",
                Style::default().add_modifier(Modifier::DIM),
            ))),
            body,
        );
        return;
    }
    let Some(lines) = &app.log_lines else {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " log not loaded",
                Style::default().add_modifier(Modifier::DIM),
            ))),
            body,
        );
        return;
    };
    let visible = body.height as usize;
    let max_scroll = lines.len().saturating_sub(visible);
    app.log_scroll = app.log_scroll.min(max_scroll);
    for (i, text) in lines.iter().skip(app.log_scroll).take(visible).enumerate() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                sanitize_display(text),
                Style::default().add_modifier(Modifier::DIM),
            ))),
            Rect {
                x: body.x,
                y: body.y + i as u16,
                width: body.width,
                height: 1,
            },
        );
    }
    if lines.len() > visible {
        let note = format!(" {}/{} ", app.log_scroll + 1, lines.len());
        frame.render_widget(
            Paragraph::new(Span::styled(
                note,
                Style::default().add_modifier(Modifier::DIM),
            )),
            Rect {
                x: body.x + body.width.saturating_sub(10),
                y: body.y + body.height - 1,
                width: 10,
                height: 1,
            },
        );
    }
}

/// Item rows: state badges + title left, pane id meta, direct-action
/// chips right. Chips shrink/disappear on narrow widths; every chip
/// keeps a keyboard verb.
fn item_rows(app: &App, width: u16) -> Vec<BodyRow> {
    let items = app.filtered();
    let mut rows = Vec::with_capacity(items.len());
    // Chip budget by width: full set ≥84, reduced ≥64, menu-only below.
    let chips_wide = width >= 84;
    let chips_mid = width >= 64;
    for (i, item) in items.iter().enumerate() {
        let mut spans: Vec<Span> = Vec::new();
        let badges = item_badges(item);
        if !badges.is_empty() {
            spans.push(Span::styled(
                format!("{} ", badges),
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        let title = item_title(item);
        let title_budget = (width as usize).saturating_sub(24);
        let title: String = title.chars().take(title_budget).collect();
        spans.push(Span::styled(
            title,
            if item.attention {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            },
        ));
        // pane id meta, dim — skipped when the title already is the id.
        if item.title.is_none() {
            // title fell back to pane_id; no duplicate meta needed.
        } else {
            let meta = format!(" {}", sanitize_display(&item.pane_id));
            spans.push(Span::styled(
                meta,
                Style::default().add_modifier(Modifier::DIM),
            ));
        }

        // Action chips right-aligned.
        let kind = item.organize.as_ref().map(|o| o.kind.as_str());
        let organized = kind.is_some();
        let mut chip_specs: Vec<(InboxHit, &str, bool)> = Vec::new();
        if chips_wide || chips_mid {
            chip_specs.push((InboxHit::ItemChip(i, 0), "settle", kind != Some("settled")));
        }
        if chips_wide {
            chip_specs.push((InboxHit::ItemChip(i, 1), "snooze", true));
            chip_specs.push((InboxHit::ItemChip(i, 2), "restore", organized));
            chip_specs.push((
                InboxHit::ItemChip(i, 3),
                if item.pinned { "unpin" } else { "pin" },
                true,
            ));
        }
        // Menu chip always present — the full action set lives there.
        chip_specs.push((InboxHit::ItemChip(i, 4), "actions", true));

        // Measure the chip block (single-space separators) and drop
        // leading non-menu chips until it fits the row.
        let chip_width = |specs: &[(InboxHit, &str, bool)]| -> u16 {
            specs
                .iter()
                .map(|(_, l, _)| action_chip(l, true, false).1)
                .sum::<u16>()
                + specs.len().saturating_sub(1) as u16
        };
        let content_w: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        let avail = (width as usize).saturating_sub(content_w + 2);
        while chip_specs.len() > 1 && chip_width(&chip_specs) as usize > avail {
            chip_specs.remove(0);
        }
        let block_w = chip_width(&chip_specs);
        let gap = (width as usize).saturating_sub(content_w + block_w as usize);
        if gap > 0 {
            spans.push(Span::raw(" ".repeat(gap)));
        }
        // Render chips left-to-right, recording hit rects at the exact
        // x each chip occupies (separators included in the layout).
        let mut hits: Vec<(InboxHit, u16, u16)> = Vec::new();
        let mut cx = (width as usize).saturating_sub(block_w as usize) as u16;
        for (idx, (hit, label, enabled)) in chip_specs.iter().enumerate() {
            if idx > 0 {
                spans.push(Span::raw(" "));
                cx += 1;
            }
            let (sp, w) = action_chip(label, *enabled, false);
            hits.push((*hit, cx, w));
            cx += w;
            spans.extend(sp);
        }
        rows.push(BodyRow {
            line: Line::from(spans),
            hits,
        });
    }
    rows
}

/// `expanded` view: bordered pager over item detail lines.
fn render_detail_pager(
    app: &mut App,
    frame: &mut ratatui::Frame,
    body: Rect,
    title: &str,
    lines: &[String],
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(sanitize_display(title));
    let inner = block.inner(body);
    frame.render_widget(Clear, body);
    frame.render_widget(block, body);
    let visible = inner.height as usize;
    let max_scroll = lines.len().saturating_sub(visible);
    app.expanded_scroll = app.expanded_scroll.min(max_scroll);
    let mut spans: Vec<Line> = Vec::new();
    for text in lines.iter().skip(app.expanded_scroll).take(visible) {
        spans.push(Line::from(Span::raw(sanitize_display(text))));
    }
    frame.render_widget(Paragraph::new(spans), inner);
    if lines.len() > visible {
        let note = format!(" {}/{} ", app.expanded_scroll + 1, lines.len());
        frame.render_widget(
            Paragraph::new(Span::styled(
                note,
                Style::default().add_modifier(Modifier::DIM),
            )),
            Rect {
                x: inner.x + inner.width.saturating_sub(10),
                y: inner.y + inner.height.saturating_sub(1),
                width: 10,
                height: 1,
            },
        );
    }
}

/// `menu` overlay: title, selectable rows with disabled reasons, footer.
fn render_menu_overlay(
    app: &mut App,
    frame: &mut ratatui::Frame,
    body: Rect,
    title: &str,
    entries: &[MenuEntry],
    cursor: usize,
) {
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(Span::styled(
        sanitize_display(title),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    for (i, e) in entries.iter().enumerate() {
        let marker = if i == cursor { "▸ " } else { "  " };
        let mut spans = vec![Span::raw(marker.to_string())];
        let label_style = if e.enabled {
            Style::default()
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(e.label.clone(), label_style));
        if !e.detail.is_empty() {
            spans.push(Span::styled(
                format!("  — {}", sanitize_display(&e.detail)),
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        if !e.enabled {
            if let Some(reason) = &e.reason {
                spans.push(Span::styled(
                    format!("  ({})", sanitize_display(reason)),
                    Style::default().fg(ratatui::style::Color::DarkGray),
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " j/k move · enter select · esc cancel ",
        Style::default().add_modifier(Modifier::DIM),
    )));
    let height = (lines.len() as u16 + 2).clamp(6, body.height);
    let inner = overlay_shell(frame, body, 72, height, "inbox — menu");
    // Register row hits inside the inner rect (skip title + blank).
    for (i, _) in entries.iter().enumerate() {
        let ry = inner.y + 2 + i as u16;
        if ry < inner.y + inner.height {
            app.hits.push(
                InboxHit::MenuRow(i).id(),
                Rect::new(inner.x, ry, inner.width, 1),
            );
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn danger_style(danger: bool) -> Style {
    if danger {
        Style::default().fg(ratatui::style::Color::Red)
    } else {
        Style::default()
    }
}

fn status_hint(app: &App) -> String {
    match &app.screen {
        Screen::Surface => {
            if app.filter_focus {
                "enter done · esc unfocus · / filter · 1-5 sections · m actions · n snooze · ? help"
                    .to_string()
            } else if app.section == Section::Log {
                "j/k scroll · 1-4 sections · esc quit".to_string()
            } else {
                "j/k move · enter detail · s settle · n snooze · r restore · p pin · a archive · m actions · / filter · ? help".to_string()
            }
        }
        Screen::Detail { .. } => "j/k scroll · esc/q close".to_string(),
        Screen::Menu { .. } => "j/k move · enter select · esc cancel".to_string(),
        Screen::Prompt { .. } => "type · enter submit · esc cancel".to_string(),
        Screen::Confirm { .. } => "y/enter apply · n/esc cancel".to_string(),
        Screen::Help => "esc/q close".to_string(),
    }
}

// --- modal overlays (tui-surfaces/v1 §3 `overlay` kind) ------------------------------

/// Centered modal shell: clears the target rect and draws a bordered
/// block. Returns the inner content rect for the caller's lines.
fn overlay_shell(
    frame: &mut ratatui::Frame,
    body: Rect,
    width: u16,
    height: u16,
    title: &str,
) -> Rect {
    let rect = shell::overlay_rect(body, width, height);
    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(sanitize_display(title));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    inner
}

fn render_prompt_overlay(
    app: &mut App,
    frame: &mut ratatui::Frame,
    body: Rect,
    label: &str,
    draft: &str,
    placeholder: &str,
    hints: &[String],
) {
    let _ = app;
    let mut lines = vec![
        Line::from(Span::styled(
            sanitize_display(label),
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(format!("> {}█", sanitize_display(draft))),
        Line::from(Span::styled(
            format!(
                "(enter submit · esc cancel · placeholder: {})",
                sanitize_display(placeholder)
            ),
            Style::default().add_modifier(Modifier::DIM),
        )),
    ];
    if !hints.is_empty() {
        lines.push(Line::from(Span::styled(
            format!("existing links: {}", sanitize_display(&hints.join(", "))),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    let inner = overlay_shell(frame, body, 72, 8, "inbox — input");
    frame.render_widget(Paragraph::new(lines), inner);
}

/// Confirm overlay with clickable `[ yes ]` / `[ no ]` action chips —
/// the GUI confirm-dialog model (contract §3.1 `button`).
fn render_confirm_overlay(
    app: &mut App,
    frame: &mut ratatui::Frame,
    body: Rect,
    mutation: &PendingMutation,
) {
    let title_style = danger_style(mutation.danger).add_modifier(Modifier::BOLD);
    let mut text = vec![
        Line::from(Span::styled(sanitize_display(&mutation.title), title_style)),
        Line::from(""),
    ];
    for l in &mutation.target_lines {
        for wrapped in wrap_text(&sanitize_display(l), 64) {
            text.push(Line::from(wrapped));
        }
    }
    text.push(Line::from(""));
    for wrapped in wrap_text(&sanitize_display(&mutation.consequence), 64) {
        text.push(Line::from(wrapped));
    }
    let height = (text.len() as u16 + 4).clamp(8, body.height);
    let inner = overlay_shell(frame, body, 72, height, "inbox — confirm");
    let content_h = inner.height as usize;
    let btn_row = inner.y + (content_h.saturating_sub(2)) as u16;
    // Buttons sit on their own row at the bottom of the inner rect.
    let (yes_spans, yes_w) = action_chip("yes", true, mutation.danger);
    let (no_spans, no_w) = action_chip("no", true, false);
    let mut btn_line = vec![Span::raw("  ")];
    btn_line.extend(yes_spans);
    btn_line.push(Span::raw("  "));
    btn_line.extend(no_spans);
    btn_line.push(Span::styled(
        "   y/enter · n/esc",
        Style::default().add_modifier(Modifier::DIM),
    ));
    frame.render_widget(
        Paragraph::new(Line::from(btn_line)),
        Rect {
            x: inner.x,
            y: btn_row,
            width: inner.width,
            height: 1,
        },
    );
    let yes_x = inner.x + 2;
    app.hits.push(
        InboxHit::ConfirmYes.id(),
        Rect::new(yes_x, btn_row, yes_w, 1),
    );
    let no_x = yes_x + yes_w + 2;
    app.hits
        .push(InboxHit::ConfirmNo.id(), Rect::new(no_x, btn_row, no_w, 1));
    // Text occupies everything above the button row.
    let text_area = Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: content_h.saturating_sub(2) as u16,
    };
    frame.render_widget(Paragraph::new(text), text_area);
}

fn render_help_overlay(app: &mut App, frame: &mut ratatui::Frame, body: Rect) {
    let _ = app;
    let mut text: Vec<Line> = Vec::new();
    text.push(Line::from(Span::styled(
        "Inbox TUI keymap",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    text.push(Line::from(""));
    for kb in tui_model::INBOX_TUI_KEYMAP {
        text.push(Line::from(format!(
            "  {:<18} {}",
            kb.keys.join("/"),
            kb.description
        )));
    }
    text.push(Line::from(""));
    for wrapped in wrap_text(
        "Mutations go through the inbox CLI contract — the TUI never writes organize state directly.",
        74,
    ) {
        text.push(Line::from(wrapped));
    }
    let height = (text.len() as u16 + 2).clamp(8, body.height);
    let inner = overlay_shell(frame, body, 78, height, "inbox — help");
    frame.render_widget(Paragraph::new(text), inner);
}

// --- non-TTY fallback -------------------------------------------------------------------

/// Honest plain-text rendering when there is no TTY (pipes, CI).
pub fn plain_list(payload: &ListPayload) -> Vec<String> {
    let counts = payload.counts.clone().unwrap_or_default();
    let session_label = sanitize_display(
        &payload
            .session
            .as_ref()
            .and_then(|s| s.name.clone().or_else(|| s.socket.clone()))
            .unwrap_or_else(|| "?".to_string()),
    );
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!(
        "inbox — session={} total={} inbox={} attention={} organized={} pinned={} archived={}",
        session_label,
        counts.total,
        counts.inbox,
        counts.attention,
        counts.organized,
        counts.pinned,
        counts.archived
    ));
    for item in payload.items.iter().flatten() {
        let badges = item_badges(item);
        let status = item
            .agent_status
            .as_ref()
            .map(|s| sanitize_display(&format!(" [{}]", s)))
            .unwrap_or_default();
        let hidden = if item.in_inbox {
            String::new()
        } else {
            " (hidden)".to_string()
        };
        let title = sanitize_display(item.title.as_deref().unwrap_or(""));
        let badge_part = if badges.is_empty() {
            String::new()
        } else {
            format!(" <{}>", badges)
        };
        let links_part = if item.links.is_empty() {
            String::new()
        } else {
            let refs: Vec<String> = item
                .links
                .iter()
                .map(|l| sanitize_display(&l.ref_))
                .collect();
            format!(" links={}", refs.join(","))
        };
        lines.push(format!(
            "  {}{}{} {}{}{}",
            sanitize_display(&item.pane_id),
            status,
            hidden,
            title,
            badge_part,
            links_part
        ));
    }
    lines.push("interactive UI requires a TTY; use the CLI for scripting.".to_string());
    lines
}

fn plain_mode() -> i32 {
    match run_list() {
        ListOutcome::Err(e) => {
            let _ = writeln!(
                io::stderr(),
                "{}",
                serde_json::json!({"ok": false, "error": e})
            );
            1
        }
        ListOutcome::Ok { payload } => {
            for line in plain_list(&payload) {
                let _ = writeln!(io::stdout(), "{}", line);
            }
            0
        }
    }
}

// --- `open` action helper -----------------------------------------------------------------

/// `open` action: capture the invocation origin once, then ask herdr to
/// open the `main` pane entrypoint as a tab and return promptly.
fn run_open_action() -> i32 {
    let bin = std::env::var("HERDR_BIN_PATH")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "herdr".to_string());
    let origin_json = std::env::var("HERDR_PLUGIN_CONTEXT_JSON").unwrap_or_default();
    let workspace_id = serde_json::from_str::<Value>(&origin_json)
        .ok()
        .and_then(|v| {
            v.get("workspace_id")
                .and_then(|w| w.as_str())
                .map(|s| s.to_string())
        });

    let mut argv: Vec<String> = vec![
        "plugin".into(),
        "pane".into(),
        "open".into(),
        "--plugin".into(),
        PLUGIN_ID.into(),
        "--entrypoint".into(),
        ENTRYPOINT_ID.into(),
        "--placement".into(),
        "tab".into(),
    ];
    if let Some(ws) = &workspace_id {
        argv.push("--workspace".into());
        argv.push(ws.clone());
    }
    if !origin_json.is_empty() {
        argv.push("--env".into());
        argv.push(format!("HERDR_TUI_CONTEXT_JSON={}", origin_json));
    }

    let result = Command::new(&bin)
        .args(&argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    match result {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stdout.trim().is_empty() {
                print!("{}", stdout);
                let _ = io::stdout().flush();
            }
            if !out.status.success() {
                let code = out.status.code().unwrap_or(-1);
                if !stderr.trim().is_empty() {
                    eprintln!("{}", stderr.trim_end());
                } else {
                    eprintln!("plugin pane open failed ({})", code);
                }
                return if code == -1 { 1 } else { code };
            }
            0
        }
        Err(err) => {
            eprintln!("{}", err);
            1
        }
    }
}

// --- entry ----------------------------------------------------------------------------

const USAGE: &str = r#"rebuildup.inbox TUI (herdr-plugins.tui/v1)

Usage:
  inbox tui          interactive inbox browser (pane entrypoint)
  inbox tui --open   open action helper (plugin.pane.open)

Keys: see '?' inside the UI. Non-interactive fallback prints a plain list.
"#;

/// `inbox tui [--open]` entrypoint; returns the process exit code.
pub fn run(args: &[String]) -> ! {
    let code = tui_main(args);
    std::process::exit(code);
}

fn tui_main(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "--open") {
        return run_open_action();
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{}", USAGE);
        return 0;
    }

    let ctx = capture_context();

    // Non-TTY stdin → honest plain-text list.
    if !io::stdin().is_terminal() {
        return plain_mode();
    }

    let mut app = App::new(ctx);
    app.refresh();

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("inbox tui failed: could not enable raw mode");
        return 1;
    }
    let _ = crossterm::execute!(
        io::stdout(),
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture
    );

    let backend = ratatui::backend::CrosstermBackend::new(io::stdout());
    let mut terminal = match Terminal::new(backend) {
        Ok(t) => t,
        Err(err) => {
            // Raw mode, the alternate screen, and mouse capture are
            // already active — restore the terminal before reporting
            // the failure.
            let _ = crossterm::execute!(
                io::stdout(),
                crossterm::terminal::LeaveAlternateScreen,
                crossterm::event::DisableMouseCapture
            );
            crossterm::terminal::disable_raw_mode().ok();
            eprintln!("inbox tui failed: {}", err);
            return 1;
        }
    };
    // NOTE: no terminal.clear() here — ratatui-core's clear() queries the
    // cursor position (ESC[6n) and blocks ~2s on terminals that never
    // answer DSR (dumb PTYs, minimal emulators). EnterAlternateScreen
    // already gives a blank screen, and the first draw repaints fully.

    let result = (|| -> io::Result<()> {
        loop {
            terminal.draw(|frame| render(&mut app, frame))?;
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key)
                        if key.kind == event::KeyEventKind::Press && !app.handle_key(key) =>
                    {
                        break;
                    }
                    Event::Mouse(mouse) => app.handle_mouse(mouse),
                    _ => {}
                }
            }
        }
        Ok(())
    })();

    let _ = terminal.show_cursor();
    crossterm::execute!(
        io::stdout(),
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture
    )
    .ok();
    crossterm::terminal::disable_raw_mode().ok();

    match result {
        Ok(()) => {
            let _ = writeln!(io::stderr(), "inbox TUI closed");
            0
        }
        Err(err) => {
            eprintln!("inbox tui failed: {}", err);
            1
        }
    }
}
