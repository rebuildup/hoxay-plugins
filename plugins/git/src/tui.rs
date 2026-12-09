//! Interactive TUI surfaces (`git tui [main|forge] [--open]`).
//!
//! `main` — repository status surface. Rust port of
//! `plugins/git/src/tui.ts` + `tui/app.ts`, migrated to the
//! panel-centric `herdr-plugins.tui-surfaces/v1` contract
//! (`docs/contracts/tui/surfaces-v1.md`, ADR-0038, Issue #397):
//! primary list + docked context inspector (or narrow-width sheet),
//! pager = `expanded` view, prompt/confirm/select/help = `overlay`
//! modals, SGR mouse click+wheel alongside full keyboard operation.
//!
//! Design rules honored here (same as the TS surface):
//! - target identity pinned at launch (origin pane/cwd + repo root +
//!   HEAD sha); `HERDR_PANE_ID` is never used as the git target (it is
//!   the UI pane itself, tui-v1 §3.2);
//! - read-only open: the home view performs reads only;
//! - every mutation revalidates pane→cwd→repo-root and HEAD sha first —
//!   a moved HEAD or re-rooted pane aborts with a stale_target state and
//!   a refresh affordance, never a silent retarget (tui-v1 §3.3);
//! - mutations (stage/unstage/commit/push/fetch/branch ops) go through a
//!   confirm dialog with the exact target + consequence; bulk
//!   stage/unstage and push are always confirmed;
//! - long ops run on a worker thread; the event loop stays responsive
//!   and Esc cancels the in-flight git child via a cooperative cancel
//!   flag checked by the spawn wait loops (tui-v1 TaskRunner semantics);
//! - honest states for not-a-repo / bare / detached / unborn / no
//!   upstream / missing remote — never fabricated success.
//!
//! `forge` — GitHub PR/issue browser (Issue #239), ported in
//! `tui_forge.rs`.

use std::collections::HashMap;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Terminal;
use unicode_width::UnicodeWidthStr;

use hoxay_herdr_client::commands::{self, CallOptions};
use hoxay_herdr_client::snapshot::SessionSnapshot;
use hoxay_tui::console::{
    footer_text as console_footer_text, group_header as console_group_header, master_detail,
    render_list_row, render_list_row_with_mode, Badge, KeyHint, ListRow, RowAction, WidthMode,
};
use hoxay_tui::elements::{
    button, dialog_footer, dialog_header, pad_row, selected_row, ButtonKind, FieldState, HitMap,
};
use hoxay_tui::safety::{bound_text, sanitize_display};
use hoxay_tui::shell;
use hoxay_tui::text::ellipsize;
use hoxay_tui::theme::Theme;

use crate::git::{
    self, BranchEntry, DiffRequest, FileChange, FileChangeKind, LogCommit, NameStatusEntry,
    RemoteInfo, RunOptions, StatusReport,
};
use crate::tui_model::{
    self, describe_error, short_sha7, PinnedTarget, TuiError, TuiTargetSpec,
};

const GIT_TIMEOUT_MS: u64 = 10_000;
const MUTATION_TIMEOUT_MS: u64 = 60_000;
const DIFF_MAX_BYTES: usize = 256 * 1024;

fn git_opts(timeout_ms: u64) -> RunOptions {
    RunOptions {
        timeout_ms: Some(timeout_ms),
        ..Default::default()
    }
}

// ---------------------------------------------------------------------------
// Target resolution (port of resolvePinnedTarget / assertTargetFresh)
// ---------------------------------------------------------------------------

fn pane_cwd_of(snapshot: &SessionSnapshot, pane_id: &str) -> Result<String, TuiError> {
    let pane = snapshot
        .panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .ok_or_else(|| TuiError::Kind {
            kind: "pane_not_found",
            message: format!("pane not found in session snapshot: {pane_id}"),
        })?;
    pane.cwd
        .clone()
        .or_else(|| {
            pane.extra
                .get("foreground_cwd")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| TuiError::Kind {
            kind: "no_pane_cwd",
            message: format!("pane has no cwd in session snapshot: {pane_id}"),
        })
}

fn same_dir(a: &str, b: &str) -> bool {
    let canon = |p: &str| -> PathBuf {
        std::fs::canonicalize(p).unwrap_or_else(|_| Path::new(p).to_path_buf())
    };
    canon(a) == canon(b)
}

/// Resolve the pinned git target: pane (via session snapshot) or explicit
/// cwd → repo root → HEAD sha + branch name. Errors classify via
/// `describe_error` (TuiTargetError kinds, GitError kinds,
/// TargetResolutionError codes).
pub fn resolve_pinned_target(
    spec: &TuiTargetSpec,
    call: &CallOptions,
) -> Result<PinnedTarget, TuiError> {
    let mut cwd = spec.cwd.clone();
    if cwd.is_none() {
        if let Some(pane_id) = &spec.pane_id {
            let snapshot = commands::session_snapshot(call)?;
            cwd = Some(pane_cwd_of(&snapshot, pane_id)?);
        }
    }
    let Some(cwd) = cwd else {
        return Err(TuiError::Kind {
            kind: "target_required",
            message: "no target: launch from a pane context or pass --cwd <path>".to_string(),
        });
    };
    let repo = git::resolve_repo(Path::new(&cwd), &git_opts(GIT_TIMEOUT_MS))?;
    let head_sha = git::head_sha_or_null(Path::new(&repo.root), &git_opts(GIT_TIMEOUT_MS));
    let branch_name = git::current_branch_name(Path::new(&repo.root), &git_opts(GIT_TIMEOUT_MS));
    let detached = branch_name.as_deref() == Some("HEAD");
    Ok(PinnedTarget {
        pane_id: spec.pane_id.clone(),
        workspace_id: spec.workspace_id.clone(),
        cwd,
        repo_root: repo.root,
        head_sha,
        branch_name: if detached || branch_name.is_none() {
            None
        } else {
            branch_name
        },
        detached,
    })
}

/// Pre-mutation revalidation (tui-v1 §3.3): the pinned pane must still
/// resolve to the same repo root and HEAD must not have moved. Any drift
/// returns a stale error — callers abort with refresh, never retarget.
pub fn assert_target_fresh(target: &PinnedTarget, call: &CallOptions) -> Result<(), TuiError> {
    if let Some(pane_id) = &target.pane_id {
        let mut c = call.clone();
        c.mutation = true;
        let snapshot = commands::session_snapshot(&c)?;
        let cwd = pane_cwd_of(&snapshot, pane_id)?;
        let repo = git::resolve_repo(Path::new(&cwd), &git_opts(GIT_TIMEOUT_MS))?;
        if !same_dir(&repo.root, &target.repo_root) {
            return Err(tui_model::stale_target(format!(
                "stale target: pane {pane_id} now resolves to {} (was {}); reopen the surface",
                repo.root, target.repo_root
            )));
        }
    }
    let sha = git::head_sha_or_null(Path::new(&target.repo_root), &git_opts(GIT_TIMEOUT_MS));
    if sha != target.head_sha {
        return Err(tui_model::stale_target(format!(
            "stale target: HEAD moved {} -> {}; refresh before mutating",
            target
                .head_sha
                .as_deref()
                .map(short_sha7)
                .unwrap_or_else(|| "(unborn)".to_string()),
            sha.as_deref()
                .map(short_sha7)
                .unwrap_or_else(|| "(unborn)".to_string()),
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// View model types
// ---------------------------------------------------------------------------

/// Console sections, in tab-strip order. Mirrors the GUI segmented
/// control: changes | commit | history | compare | sync. PR/forge stays
/// a separate surface (`tui_forge.rs`), matching the plugin boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Changes,
    Commit,
    History,
    Compare,
    Sync,
}

impl Section {
    const ALL: [Section; 5] = [
        Section::Changes,
        Section::Commit,
        Section::History,
        Section::Compare,
        Section::Sync,
    ];

    fn label(self) -> &'static str {
        match self {
            Section::Changes => "changes",
            Section::Commit => "commit",
            Section::History => "history",
            Section::Compare => "compare",
            Section::Sync => "sync",
        }
    }

    /// Abbreviated tab label for narrow widths — whole words, never
    /// mid-word truncation (tui-visual-v1 §5.2).
    fn short_label(self) -> &'static str {
        match self {
            Section::Changes => "chg",
            Section::Commit => "cmt",
            Section::History => "log",
            Section::Compare => "cmp",
            Section::Sync => "sync",
        }
    }

    fn key(self) -> char {
        match self {
            Section::Changes => '1',
            Section::Commit => '2',
            Section::History => '3',
            Section::Compare => '4',
            Section::Sync => '5',
        }
    }
}

/// Which inline field currently owns keyboard focus. `None` = surface
/// keys (cursor movement, section switching, actions).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldFocus {
    None,
    CommitSubject,
    CompareBase,
    CompareHead,
    Upstream,
    HistoryFilter,
}

/// Per-section data caches + UI state for the base `Surface` screen.
/// Sections load lazily on first visit and reload via `r`/post-mutation.
#[derive(Debug)]
struct SurfaceView {
    section: Section,
    /// Generic body scroll for non-list sections (commit/compare/sync).
    scroll: usize,

    // changes
    files: Vec<FileChange>,
    files_cursor: usize,
    files_scroll: usize,
    files_loaded: bool,
    files_loading: bool,

    // history
    log: Vec<LogCommit>,
    log_cursor: usize,
    log_scroll: usize,
    log_loaded: bool,
    log_loading: bool,
    log_has_more: bool,
    filter: FieldState,
    filter_committed: String,

    // sync (branches + remotes live here, like the GUI SyncSection)
    branches: Vec<BranchEntry>,
    branch_cursor: usize,
    branch_scroll: usize,
    branches_loaded: bool,
    branches_loading: bool,
    remotes_loaded: bool,

    // fields
    commit_subject: FieldState,
    commit_body: FieldState,
    amend: bool,
    compare_base: FieldState,
    compare_head: FieldState,
    /// In-body compare results (tui-visual-v2 §3.1.4): summary +
    /// file rows rendered here instead of a raw patch pager.
    compare: Option<CompareSummary>,
    compare_loading: bool,
    compare_cursor: usize,
    unpushed: Vec<LogCommit>,
    unpushed_loading: bool,
    unpushed_loaded: bool,
    upstream: FieldState,
    field_focus: FieldFocus,

    // Wide changes master/detail: diff preview of the selected file
    // (tui-visual-v2 §3.1.1). `preview_key` identifies the file the
    // in-flight/finished load belongs to; `preview_gen` discards stale
    // results after the selection moves on.
    preview_key: Option<String>,
    preview_lines: Vec<String>,
    preview_loading: bool,
    preview_error: Option<String>,
    preview_gen: u64,
}

/// In-body compare section state — the useful slice of
/// `git::CompareResult` (patch intentionally dropped; the per-file
/// diff opens the compare pager on demand).
#[derive(Debug, Clone)]
struct CompareSummary {
    base: String,
    merge_base: String,
    head: String,
    ahead: i64,
    behind: i64,
    files: Vec<NameStatusEntry>,
    stats: HashMap<String, (i64, i64)>,
}

impl SurfaceView {
    fn new() -> Self {
        SurfaceView {
            section: Section::Changes,
            scroll: 0,
            files: Vec::new(),
            files_cursor: 0,
            files_scroll: 0,
            files_loaded: false,
            files_loading: false,
            log: Vec::new(),
            log_cursor: 0,
            log_scroll: 0,
            log_loaded: false,
            log_loading: false,
            log_has_more: false,
            filter: FieldState::empty(),
            filter_committed: String::new(),
            branches: Vec::new(),
            branch_cursor: 0,
            branch_scroll: 0,
            branches_loaded: false,
            branches_loading: false,
            remotes_loaded: false,
            commit_subject: FieldState::empty(),
            commit_body: FieldState::empty(),
            amend: false,
            compare_base: FieldState::empty(),
            compare_head: FieldState::empty(),
            compare: None,
            compare_loading: false,
            compare_cursor: 0,
            unpushed: Vec::new(),
            unpushed_loading: false,
            unpushed_loaded: false,
            upstream: FieldState::empty(),
            field_focus: FieldFocus::None,
            preview_key: None,
            preview_lines: Vec::new(),
            preview_loading: false,
            preview_error: None,
            preview_gen: 0,
        }
    }

    fn field(&mut self, f: FieldFocus) -> &mut FieldState {
        match f {
            FieldFocus::CommitSubject => &mut self.commit_subject,
            FieldFocus::CompareBase => &mut self.compare_base,
            FieldFocus::CompareHead => &mut self.compare_head,
            FieldFocus::Upstream => &mut self.upstream,
            FieldFocus::HistoryFilter => &mut self.filter,
            FieldFocus::None => unreachable!("no field for None focus"),
        }
    }
}

#[derive(Debug)]
enum Screen {
    /// The sectioned operations console (base view).
    Surface(Box<SurfaceView>),
    /// `expanded` element: diff/commit-show/compare/remotes pager.
    Pager(PagerScreen),
    /// `field`/overlay: text prompt (commit body, branch name, upstream).
    Prompt(PromptState),
    /// `overlay`: confirm-gated mutation.
    Confirm(PendingMutation),
    /// `menu` overlay: remote picker for fetch/push.
    Select(SelectScreen),
    /// `overlay`: tier-2 actions menu (tui-visual-v2 §2.8) — grouped
    /// entries over the current section's object, existing capabilities
    /// only, disabled rows carry reasons.
    Menu(MenuScreen),
    /// `overlay`: keymap help.
    Help,
}

/// Mouse hit ids (tui-surfaces/v2 §5). Plugins own the id namespace;
/// these are stable per rendered element kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitHit {
    Refresh,
    Tab(usize),
    /// File row index in `SurfaceView.files`.
    FileRow(usize),
    /// (file index, action): 0=stage 1=unstage 2=diff 3=discard? (n/a)
    FileAction(usize, u8),
    StageAll,
    UnstageAll,
    CommitRun,
    AmendToggle,
    CompareRun,
    Field(usize), // 0=commit-subject 1=compare-base 2=compare-head 3=upstream 4=history-filter
    HistoryRow(usize),
    LogMore,
    /// Compare section file row (per-file compare diff).
    CompareFile(usize),
    /// Tier-2 actions menu entry index.
    MenuItem(usize),
    BranchRow(usize),
    BranchNew,
    BranchSwitch(usize),
    UpstreamSet,
    FetchRemote,
    PushRemote,
    PullRemote,
    RemotesView,
    DiffAll,
    /// Confirm overlay buttons.
    ConfirmYes,
    ConfirmNo,
    /// Select overlay item index.
    SelectItem(usize),
}

impl GitHit {
    fn id(self) -> u32 {
        match self {
            GitHit::Refresh => 1,
            GitHit::Tab(i) => 100 + i as u32,
            GitHit::FileRow(i) => 1_000 + i as u32,
            GitHit::FileAction(i, a) => 500_000 + i as u32 * 8 + a as u32,
            GitHit::StageAll => 2,
            GitHit::UnstageAll => 3,
            GitHit::CommitRun => 4,
            GitHit::AmendToggle => 5,
            GitHit::CompareRun => 6,
            GitHit::Field(i) => 100 + 10 + i as u32,
            GitHit::HistoryRow(i) => 100_000 + i as u32,
            GitHit::LogMore => 7,
            GitHit::CompareFile(i) => 600_000 + i as u32,
            GitHit::MenuItem(i) => 700_000 + i as u32,
            GitHit::ConfirmYes => 990_000,
            GitHit::ConfirmNo => 990_001,
            GitHit::SelectItem(i) => 900_000 + i as u32,
            GitHit::BranchRow(i) => 200_000 + i as u32,
            GitHit::BranchNew => 8,
            GitHit::BranchSwitch(i) => 300_000 + i as u32,
            GitHit::UpstreamSet => 9,
            GitHit::FetchRemote => 10,
            GitHit::PushRemote => 11,
            GitHit::PullRemote => 12,
            GitHit::RemotesView => 13,
            GitHit::DiffAll => 14,
        }
    }

    fn from_id(id: u32) -> Option<GitHit> {
        Some(match id {
            1 => GitHit::Refresh,
            2 => GitHit::StageAll,
            3 => GitHit::UnstageAll,
            4 => GitHit::CommitRun,
            5 => GitHit::AmendToggle,
            6 => GitHit::CompareRun,
            7 => GitHit::LogMore,
            8 => GitHit::BranchNew,
            9 => GitHit::UpstreamSet,
            10 => GitHit::FetchRemote,
            11 => GitHit::PushRemote,
            12 => GitHit::PullRemote,
            13 => GitHit::RemotesView,
            14 => GitHit::DiffAll,
            i if (100..105).contains(&i) => GitHit::Tab((i - 100) as usize),
            i if (110..115).contains(&i) => GitHit::Field((i - 110) as usize),
            i if (1_000..100_000).contains(&i) => GitHit::FileRow((i - 1_000) as usize),
            i if (100_000..200_000).contains(&i) => GitHit::HistoryRow((i - 100_000) as usize),
            i if (200_000..300_000).contains(&i) => GitHit::BranchRow((i - 200_000) as usize),
            i if (300_000..500_000).contains(&i) => GitHit::BranchSwitch((i - 300_000) as usize),
            i if (500_000..600_000).contains(&i) => {
                let v = i - 500_000;
                GitHit::FileAction((v / 8) as usize, (v % 8) as u8)
            }
            i if (600_000..700_000).contains(&i) => GitHit::CompareFile((i - 600_000) as usize),
            i if (700_000..800_000).contains(&i) => GitHit::MenuItem((i - 700_000) as usize),
            990_000 => GitHit::ConfirmYes,
            990_001 => GitHit::ConfirmNo,
            i if (900_000..990_000).contains(&i) => GitHit::SelectItem((i - 900_000) as usize),
            _ => return None,
        })
    }
}

// --- pager ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffCycle {
    Worktree,
    Staged,
    Head,
}

impl DiffCycle {
    fn next(self) -> Self {
        match self {
            DiffCycle::Worktree => DiffCycle::Staged,
            DiffCycle::Staged => DiffCycle::Head,
            DiffCycle::Head => DiffCycle::Worktree,
        }
    }
    fn label(self) -> &'static str {
        match self {
            DiffCycle::Worktree => "worktree",
            DiffCycle::Staged => "staged",
            DiffCycle::Head => "HEAD",
        }
    }
    /// File-diff scopes use lowercase names in titles.
    fn file_label(self) -> &'static str {
        match self {
            DiffCycle::Worktree => "worktree",
            DiffCycle::Staged => "staged",
            DiffCycle::Head => "head",
        }
    }
}

/// What a pager loads. Mutable per-screen state (diff scope, compare
/// base) lives beside it so `r`/`tab`/`b` reloads reuse the spec.
#[derive(Debug, Clone)]
enum PagerLoad {
    /// `diff` for one file; scope cycles worktree/staged/head.
    FileDiff {
        file: FileChange,
        scope: DiffCycle,
    },
    /// Whole-diff pager; scope cycles worktree/staged/HEAD.
    Diff {
        scope: DiffCycle,
    },
    CommitShow {
        sha: String,
        subject: String,
    },
    /// Compare diff between two revisions; `file` scopes it to one
    /// path (the compare section's per-file `diff` affordance).
    Compare {
        base: Option<String>,
        head: Option<String>,
        file: Option<String>,
    },
    Remotes,
    /// Precomputed lines (notices, honest errors, no-diff messages).
    Static {
        lines: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct PagerScreen {
    id: u64,
    load: PagerLoad,
    /// Title for static pagers (error pages, notices); dynamic loads
    /// compute their title from the load spec.
    static_title: Option<String>,
    lines: Vec<String>,
    /// Honest error block rendered instead of lines (title + body +
    /// optional CLI fallback), mirroring PagerScreen.error.
    error: Option<HonestBlock>,
    loading: bool,
    scroll: usize,
}

#[derive(Debug, Clone)]
struct HonestBlock {
    title: String,
    lines: Vec<String>,
}

impl PagerScreen {
    fn title(&self) -> String {
        if let Some(t) = &self.static_title {
            return t.clone();
        }
        match &self.load {
            PagerLoad::FileDiff { file, scope } => {
                let path = match &file.old_path {
                    Some(old) => format!("{} -> {}", old, file.path),
                    None => file.path.clone(),
                };
                format!("diff ({}) — {}", scope.file_label(), path)
            }
            PagerLoad::Diff { scope } => format!("diff — {}", scope.label()),
            PagerLoad::CommitShow { sha, subject } => {
                format!("commit {} — {}", short_sha7(sha), subject)
            }
            PagerLoad::Compare { base, head, file } => format!(
                "compare — {}",
                file.clone().unwrap_or_else(|| {
                    base.clone()
                        .or_else(|| head.clone())
                        .unwrap_or_else(|| "upstream (auto)".to_string())
                })
            ),
            PagerLoad::Remotes => "remotes".to_string(),
            PagerLoad::Static { .. } => self.static_title.clone().unwrap_or_default(),
        }
    }

    fn is_diff_scope_pager(&self) -> bool {
        matches!(
            self.load,
            PagerLoad::FileDiff { .. } | PagerLoad::Diff { .. }
        )
    }

    fn is_compare_pager(&self) -> bool {
        matches!(self.load, PagerLoad::Compare { .. })
    }

    /// `git show` output embeds a unified diff after the commit
    /// preamble — the readable-diff treatment applies to that part.
    fn is_commit_show_pager(&self) -> bool {
        matches!(self.load, PagerLoad::CommitShow { .. })
    }

    fn is_static(&self) -> bool {
        matches!(self.load, PagerLoad::Static { .. })
    }
}

// --- prompts / confirm / select ---------------------------------------------------

#[derive(Debug, Clone)]
enum PromptKind {
    CommitBody,
    BaseRevision,
    BranchName,
    /// `set upstream` for a specific branch.
    Upstream {
        branch: String,
    },
}

#[derive(Debug, Clone)]
struct PromptState {
    kind: PromptKind,
    draft: String,
    placeholder: String,
    label: String,
}

/// A pending confirm-gated mutation (exact target + consequence).
#[derive(Debug, Clone)]
struct PendingMutation {
    title: String,
    target_lines: Vec<String>,
    consequence: String,
    cli_label: String,
    /// What to run on confirm.
    action: MutationAction,
}

/// Mutation bodies are data, not closures — the worker thread replays
/// them through the same domain collectors the CLI uses.
#[derive(Debug, Clone)]
enum MutationAction {
    Stage {
        all: bool,
        paths: Vec<String>,
    },
    Unstage {
        all: bool,
        paths: Vec<String>,
    },
    Commit {
        messages: Vec<String>,
    },
    BranchSwitch {
        name: String,
    },
    BranchCreate {
        name: String,
    },
    SetUpstream {
        upstream: String,
    },
    Fetch {
        remote: String,
    },
    Push {
        remote: Option<String>,
        refspec: Option<String>,
        set_upstream: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelectPurpose {
    FetchRemote,
    PushRemote,
}

#[derive(Debug, Clone)]
struct SelectItem {
    label: String,
    detail: String,
    remote: RemoteInfo,
}

#[derive(Debug, Clone)]
struct SelectScreen {
    title: String,
    items: Vec<SelectItem>,
    cursor: usize,
    purpose: SelectPurpose,
    /// Branch name for PushRemote (refspec HEAD:<branch>).
    branch: Option<String>,
}

/// One tier-2 menu entry. Only existing plugin capabilities appear;
/// unavailable actions stay visible but disabled with a reason.
#[derive(Debug, Clone)]
struct GitMenuEntry {
    label: String,
    detail: String,
    enabled: bool,
    reason: Option<String>,
    action: GitMenuAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitMenuAction {
    StageFile,
    UnstageFile,
    StageAll,
    UnstageAll,
    DiffFile,
    DiffTree,
    GotoSection(Section),
    ToggleAmend,
    RunCommit,
    ShowCommit,
    MoreCommits,
    DiffVsParent,
    RunCompare,
    SwapRefs,
    Fetch,
    Push,
    NewBranch,
    SetUpstream,
    ViewRemotes,
}

#[derive(Debug, Clone)]
struct MenuScreen {
    title: String,
    entries: Vec<GitMenuEntry>,
    cursor: usize,
}

impl MenuScreen {
    fn move_cursor(&mut self, delta: isize) {
        let n = self.entries.len();
        if n == 0 {
            return;
        }
        self.cursor = ((self.cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }
}

impl SelectScreen {
    fn move_cursor(&mut self, delta: isize) {
        let n = self.items.len();
        if n == 0 {
            return;
        }
        self.cursor = ((self.cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn current(&self) -> Option<&SelectItem> {
        self.items.get(self.cursor)
    }
}

// --- background tasks ---------------------------------------------------------------

/// Result of a background git/domain operation.
#[derive(Debug)]
enum BgResult {
    /// Pager (re)load finished for `pager_id`.
    Pager {
        pager_id: u64,
        result: Result<Vec<String>, TuiError>,
    },
    /// Mutation worker finished (fresh-check + mutation).
    Mutation {
        result: Result<String, TuiError>,
        action: MutationAction,
    },
    /// Status refresh finished.
    Status(Result<StatusReport, TuiError>),
    /// Files list reload finished.
    Files(Result<Vec<FileChange>, TuiError>),
    /// Log page reload finished (`skip` = offset requested; tuple is
    /// commits + has_more).
    LogPage {
        skip: i64,
        result: Result<(Vec<LogCommit>, bool), TuiError>,
    },
    /// Branches list reload finished.
    Branches(Result<Vec<BranchEntry>, TuiError>),
    /// Remote list finished (for the fetch/push select screen).
    Remotes(Result<Vec<RemoteInfo>, TuiError>),
    /// Compare section summary load finished (in-body file list).
    Compare(Result<CompareSummary, TuiError>),
    /// Sync section unpushed-commit list finished.
    Unpushed(Result<Vec<LogCommit>, TuiError>),
    /// Selected-file diff preview finished (`gen` guards staleness).
    Preview {
        gen: u64,
        result: Result<Vec<String>, TuiError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BgKind {
    Pager,
    List,
    Status,
    Mutation,
}

struct BgTask {
    kind: BgKind,
    label: String,
    cancel: Arc<AtomicBool>,
    rx: mpsc::Receiver<BgResult>,
}

pub struct GitTui {
    target: Option<PinnedTarget>,
    status: Option<StatusReport>,
    /// Transient one-line notice shown on the state strip/status line.
    notice: Option<String>,
    resolve_error: Option<TuiError>,
    last_spec: TuiTargetSpec,
    call: CallOptions,
    stack: Vec<Screen>,
    tasks: Vec<BgTask>,
    next_pager_id: u64,
    /// Commit body captured by prompt, consumed by the commit mutation.
    /// Remote select purpose awaiting `BgResult::Remotes`.
    pending_select: Option<(SelectPurpose, Option<String>)>,
    /// Pointer hit regions collected during the last frame.
    hits: HitMap,
    /// Semantic theme resolved once at startup (tui-visual-v2).
    theme: Theme,
}

impl GitTui {
    fn new(call: CallOptions, spec: TuiTargetSpec) -> Self {
        GitTui {
            target: None,
            status: None,
            notice: None,
            resolve_error: None,
            last_spec: spec,
            call,
            stack: vec![Screen::Surface(Box::new(SurfaceView::new()))],
            tasks: Vec::new(),
            next_pager_id: 1,
            pending_select: None,
            hits: HitMap::new(),
            theme: Theme::for_terminal(),
        }
    }

    fn current(&self) -> &Screen {
        self.stack.last().expect("stack never empty")
    }

    fn current_mut(&mut self) -> &mut Screen {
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

    /// The base console view (always the bottom of the stack).
    fn surface(&self) -> &SurfaceView {
        match self.stack.first() {
            Some(Screen::Surface(s)) => s,
            _ => unreachable!("stack bottom is always Surface"),
        }
    }

    fn surface_mut(&mut self) -> &mut SurfaceView {
        match self.stack.first_mut() {
            Some(Screen::Surface(s)) => s,
            _ => unreachable!("stack bottom is always Surface"),
        }
    }

    fn at_root(&self) -> bool {
        self.stack.len() == 1
    }

    // --- target attach / refresh -------------------------------------------------

    fn attach(&mut self, spec: TuiTargetSpec) {
        self.last_spec = spec.clone();
        match resolve_pinned_target(&spec, &self.call) {
            Ok(target) => {
                self.target = Some(target);
                self.resolve_error = None;
                self.refresh_status_task();
                self.ensure_section_loaded();
            }
            Err(err) => {
                self.target = None;
                self.status = None;
                self.resolve_error = Some(err);
            }
        }
    }

    fn refresh(&mut self) {
        self.surface_mut().files_loaded = false;
        self.surface_mut().log_loaded = false;
        self.surface_mut().branches_loaded = false;
        self.surface_mut().files.clear();
        self.surface_mut().log.clear();
        self.surface_mut().branches.clear();
        self.surface_mut().files_cursor = 0;
        self.surface_mut().log_cursor = 0;
        self.surface_mut().branch_cursor = 0;
        self.refresh_status_task();
        self.ensure_section_loaded();
    }

    fn spawn_task<F>(&mut self, kind: BgKind, label: &str, f: F)
    where
        F: FnOnce(RunOptions) -> BgResult + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel2 = cancel.clone();
        let label = label.to_string();
        std::thread::spawn(move || {
            let opts = RunOptions {
                cancel: Some(cancel2),
                ..Default::default()
            };
            let _ = tx.send(f(opts));
        });
        self.tasks.push(BgTask {
            kind,
            label,
            cancel,
            rx,
        });
    }

    fn poll_tasks(&mut self) -> bool {
        let mut changed = false;
        let mut i = 0;
        while i < self.tasks.len() {
            let done = self.tasks[i].rx.try_recv();
            match done {
                Ok(result) => {
                    let task = self.tasks.remove(i);
                    self.apply_task_result(result);
                    changed = true;
                    let _ = task;
                }
                Err(mpsc::TryRecvError::Empty) => i += 1,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.tasks.remove(i);
                }
            }
        }
        changed
    }

    fn cancel_top_task(&mut self) {
        if let Some(task) = self.tasks.iter().rev().find(|t| t.kind != BgKind::Status) {
            task.cancel.store(true, Ordering::SeqCst);
            self.notice = Some(format!("cancelling: {}…", task.label));
        }
    }

    fn busy_label(&self) -> Option<String> {
        self.tasks.last().map(|t| t.label.clone())
    }

    fn apply_task_result(&mut self, result: BgResult) {
        match result {
            BgResult::Pager { pager_id, result } => self.apply_pager_result(pager_id, result),
            BgResult::Mutation { result, action } => self.apply_mutation_result(result, &action),
            BgResult::Status(result) => match result {
                Ok(mut report) => {
                    if self
                        .target
                        .as_ref()
                        .and_then(|t| t.head_sha.as_ref())
                        .is_none()
                    {
                        if let Some(t) = &self.target {
                            report.branch = git::BranchInfo {
                                name: t.branch_name.clone().unwrap_or_else(|| "HEAD".to_string()),
                                detached: false,
                                upstream: None,
                                ahead: None,
                                behind: None,
                            };
                        }
                    }
                    self.status = Some(report);
                    self.resolve_error = None;
                }
                Err(err) => {
                    self.status = None;
                    self.show_data_error(err);
                }
            },
            BgResult::Files(result) => {
                self.surface_mut().files_loading = false;
                match result {
                    Ok(files) => {
                        let s = self.surface_mut();
                        s.files = files;
                        s.files_loaded = true;
                        s.files_cursor = s.files_cursor.min(s.files.len().saturating_sub(1));
                    }
                    Err(err) => self.show_data_error(err),
                }
            }
            BgResult::LogPage { skip, result } => {
                self.surface_mut().log_loading = false;
                match result {
                    Ok((commits, has_more)) => {
                        let s = self.surface_mut();
                        if skip == 0 {
                            s.log.clear();
                            s.log_cursor = 0;
                            s.log_scroll = 0;
                        }
                        s.log.extend(commits);
                        s.log_has_more = has_more;
                        s.log_loaded = true;
                    }
                    Err(err) => self.show_data_error(err),
                }
            }
            BgResult::Branches(result) => {
                self.surface_mut().branches_loading = false;
                match result {
                    Ok(entries) => {
                        let s = self.surface_mut();
                        s.branches = entries;
                        s.branches_loaded = true;
                        s.branch_cursor = s.branch_cursor.min(s.branches.len().saturating_sub(1));
                    }
                    Err(err) => self.show_data_error(err),
                }
            }
            BgResult::Remotes(result) => {
                self.surface_mut().remotes_loaded = true;
                let pending = self.pending_select.take();
                match result {
                    Ok(remotes) => {
                        if let Some((purpose, branch)) = pending {
                            self.open_remote_select(purpose, branch, remotes);
                        }
                    }
                    Err(err) => self.show_data_error(err),
                }
            }
            BgResult::Compare(result) => {
                self.surface_mut().compare_loading = false;
                self.surface_mut().compare = match result {
                    Ok(summary) => Some(summary),
                    Err(err) => {
                        self.show_data_error(err);
                        None
                    }
                };
            }
            BgResult::Unpushed(result) => {
                let s = self.surface_mut();
                s.unpushed_loading = false;
                s.unpushed_loaded = true;
                match result {
                    Ok(commits) => s.unpushed = commits,
                    Err(err) => self.show_data_error(err),
                }
            }
            BgResult::Preview { gen, result } => self.apply_preview_result(gen, result),
        }
    }

    fn apply_preview_result(&mut self, gen: u64, result: Result<Vec<String>, TuiError>) {
        if self.surface().preview_gen != gen {
            return;
        }
        match result {
            Ok(lines) => {
                let s = self.surface_mut();
                s.preview_loading = false;
                s.preview_lines = lines;
                s.preview_error = None;
            }
            Err(err) => {
                let title = describe_error(&err, self.target_repo_root()).title;
                let s = self.surface_mut();
                s.preview_loading = false;
                s.preview_lines.clear();
                s.preview_error = Some(title);
            }
        }
    }

    fn apply_pager_result(&mut self, pager_id: u64, result: Result<Vec<String>, TuiError>) {
        let idx = self
            .stack
            .iter()
            .rposition(|s| matches!(s, Screen::Pager(p) if p.id == pager_id));
        let Some(idx) = idx else { return };
        let repo_root = self.target_repo_root().map(|s| s.to_string());
        if let Screen::Pager(p) = &mut self.stack[idx] {
            p.loading = false;
            match result {
                Ok(lines) => {
                    p.lines = lines;
                    p.error = None;
                }
                Err(err) => {
                    let honest = describe_error(&err, repo_root.as_deref());
                    let mut block_lines = vec![String::new()];
                    block_lines.extend(honest.lines.clone());
                    if let Some(fb) = &honest.cli_fallback {
                        block_lines.push(String::new());
                        block_lines.push(format!("CLI fallback: {fb}"));
                    }
                    p.error = Some(HonestBlock {
                        title: honest.title,
                        lines: block_lines,
                    });
                }
            }
            p.scroll = 0;
        }
    }

    fn target_repo_root(&self) -> Option<&str> {
        self.target.as_ref().map(|t| t.repo_root.as_str())
    }

    fn apply_mutation_result(&mut self, result: Result<String, TuiError>, action: &MutationAction) {
        match result {
            Ok(message) => {
                self.notice = Some(message);
                if matches!(
                    action,
                    MutationAction::BranchSwitch { .. }
                        | MutationAction::BranchCreate { .. }
                        | MutationAction::Commit { .. }
                ) {
                    if let Some(t) = self.target.clone() {
                        let repo = t.repo_root.clone();
                        let opts = git_opts(GIT_TIMEOUT_MS);
                        let sha = git::head_sha_or_null(Path::new(&repo), &opts);
                        let bn = git::current_branch_name(Path::new(&repo), &opts);
                        if let Some(t) = self.target.as_mut() {
                            if let Some(sha) = sha {
                                t.head_sha = Some(sha);
                            }
                            let detached = bn.as_deref() == Some("HEAD");
                            t.branch_name = if detached { None } else { bn };
                            t.detached = detached;
                        }
                    }
                }
                self.refresh_status_task();
                // Post-mutation: reload the visible section's data.
                self.surface_mut().files_loaded = false;
                self.surface_mut().log_loaded = false;
                self.surface_mut().branches_loaded = false;
                self.ensure_section_loaded();
            }
            Err(TuiError::Stale(msg)) => {
                self.show_stale(&msg);
            }
            Err(TuiError::Git(g)) if g.kind == git::GitErrorKind::Cancelled => {
                self.notice = Some("cancelled".to_string());
            }
            Err(err) => {
                let honest = describe_error(&err, self.target_repo_root());
                self.notice = Some(format!(
                    "{}: {}",
                    honest.title,
                    honest.lines.first().cloned().unwrap_or_default()
                ));
            }
        }
    }

    fn refresh_status_task(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        self.spawn_task(BgKind::Status, "refresh status", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            BgResult::Status(
                git::collect_status(Path::new(&target.repo_root), &o).map_err(TuiError::from),
            )
        });
    }

    fn push_pager(&mut self, load: PagerLoad) {
        let id = self.next_pager_id;
        self.next_pager_id += 1;
        self.push(Screen::Pager(PagerScreen {
            id,
            load: load.clone(),
            static_title: None,
            lines: Vec::new(),
            error: None,
            loading: true,
            scroll: 0,
        }));
        self.load_pager(id, &load);
    }

    fn push_static_pager(&mut self, title: String, lines: Vec<String>) {
        let id = self.next_pager_id;
        self.next_pager_id += 1;
        self.push(Screen::Pager(PagerScreen {
            id,
            load: PagerLoad::Static {
                lines: lines.clone(),
            },
            static_title: Some(title),
            lines,
            error: None,
            loading: false,
            scroll: 0,
        }));
    }

    fn load_pager(&mut self, pager_id: u64, load: &PagerLoad) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let load = load.clone();
        self.spawn_task(BgKind::Pager, "load pager", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let res = load_pager_lines(&target.repo_root, &load, &o);
            BgResult::Pager {
                pager_id,
                result: res,
            }
        });
    }

    /// Keep the wide changes detail pane in sync with the selected
    /// file (tui-visual-v2 §3.1.1). No-op outside the wide changes
    /// console; a moved selection bumps `preview_gen` so stale results
    /// are discarded on arrival.
    fn sync_diff_preview(&mut self, width: u16) {
        if !WidthMode::for_width(width).master_detail()
            || self.surface().section != Section::Changes
            || !matches!(self.stack.last(), Some(Screen::Surface(_)))
        {
            return;
        }
        let file = {
            let s = self.surface();
            s.files.get(s.files_cursor).cloned()
        };
        let Some(file) = file else {
            return;
        };
        let key = preview_key(&file);
        if self.surface().preview_key.as_deref() == Some(key.as_str()) {
            return;
        }
        let gen = {
            let s = self.surface_mut();
            s.preview_key = Some(key);
            s.preview_loading = true;
            s.preview_error = None;
            s.preview_lines.clear();
            s.preview_gen += 1;
            s.preview_gen
        };
        let Some(target) = self.target.clone() else {
            return;
        };
        self.spawn_task(BgKind::List, "diff preview", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            BgResult::Preview {
                gen,
                result: preview_diff_lines(&target.repo_root, &file, &o),
            }
        });
    }

    fn reload_top_pager(&mut self) {
        if let Some(Screen::Pager(p)) = self.stack.last() {
            if p.is_static() {
                return;
            }
            let id = p.id;
            let load = p.load.clone();
            if let Screen::Pager(p) = self.current_mut() {
                p.loading = true;
                p.lines.clear();
                p.error = None;
            }
            self.load_pager(id, &load);
        }
    }

    fn cycle_top_pager_scope(&mut self) {
        if let Screen::Pager(p) = self.current_mut() {
            match &mut p.load {
                PagerLoad::FileDiff { scope, .. } | PagerLoad::Diff { scope } => {
                    *scope = scope.next();
                }
                _ => return,
            }
            let id = p.id;
            let load = p.load.clone();
            if let Screen::Pager(p) = self.current_mut() {
                p.loading = true;
                p.lines.clear();
                p.error = None;
            }
            self.load_pager(id, &load);
        }
    }

    fn show_data_error(&mut self, err: TuiError) {
        let honest = describe_error(&err, self.target_repo_root());
        let mut lines = honest.lines.clone();
        if let Some(fb) = &honest.cli_fallback {
            lines.push(String::new());
            lines.push(format!("CLI fallback: {fb}"));
        }
        self.push_static_pager(honest.title, lines);
    }

    fn show_stale(&mut self, message: &str) {
        self.push_static_pager(
            "stale target".to_string(),
            vec![
                message.to_string(),
                String::new(),
                "The pane/cwd/repo/HEAD changed since this surface opened.".to_string(),
                "Nothing was retargeted. Close this surface and reopen it.".to_string(),
            ],
        );
    }

    fn require_target(&mut self) -> Option<PinnedTarget> {
        if let Some(t) = self.target.clone() {
            Some(t)
        } else {
            self.notice = Some("no target".to_string());
            None
        }
    }

    // --- section loading ---------------------------------------------------------

    /// Ensure the current section's data is loaded (lazy, once).
    fn ensure_section_loaded(&mut self) {
        if self.target.is_none() {
            return;
        }
        let section = self.surface().section;
        match section {
            Section::Changes => {
                let s = self.surface_mut();
                if !s.files_loaded && !s.files_loading {
                    s.files_loading = true;
                    self.spawn_files_load();
                }
            }
            Section::History => {
                let s = self.surface_mut();
                if !s.log_loaded && !s.log_loading {
                    s.log_loading = true;
                    self.spawn_log_load(0);
                }
            }
            Section::Sync => {
                let (need_branches, need_remotes, need_unpushed) = {
                    let s = self.surface_mut();
                    let nb = !s.branches_loaded && !s.branches_loading;
                    if nb {
                        s.branches_loading = true;
                    }
                    (nb, !s.remotes_loaded, !s.unpushed_loading && !s.unpushed_loaded)
                };
                if need_branches {
                    self.spawn_branches_load();
                }
                if need_remotes {
                    self.spawn_remotes_load();
                }
                if need_unpushed {
                    self.spawn_unpushed_load();
                }
            }
            Section::Commit | Section::Compare => {}
        }
    }

    fn set_section(&mut self, section: Section) {
        self.surface_mut().section = section;
        self.surface_mut().scroll = 0;
        self.surface_mut().field_focus = FieldFocus::None;
        self.ensure_section_loaded();
    }

    fn section_next(&mut self) {
        let cur = self.surface().section;
        let idx = Section::ALL.iter().position(|s| *s == cur).unwrap_or(0);
        let next = Section::ALL[(idx + 1) % Section::ALL.len()];
        self.set_section(next);
    }

    fn section_prev(&mut self) {
        let cur = self.surface().section;
        let idx = Section::ALL.iter().position(|s| *s == cur).unwrap_or(0);
        let prev = Section::ALL[(idx + Section::ALL.len() - 1) % Section::ALL.len()];
        self.set_section(prev);
    }

    // --- data loaders ------------------------------------------------------------

    fn spawn_files_load(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        self.spawn_task(BgKind::List, "load files", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let res = git::collect_files(Path::new(&target.repo_root), &[], &o)
                .map(|r| r.files)
                .map_err(TuiError::from);
            BgResult::Files(res)
        });
    }

    fn spawn_log_load(&mut self, skip: i64) {
        let Some(target) = self.target.clone() else {
            return;
        };
        self.spawn_task(BgKind::List, "load log", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let req = git::LogRequest {
                limit: Some(100),
                skip: Some(skip),
                ..Default::default()
            };
            let res = git::collect_log(Path::new(&target.repo_root), &req, &o)
                .map(|r| (r.commits, r.has_more))
                .map_err(TuiError::from);
            BgResult::LogPage { skip, result: res }
        });
    }

    fn spawn_branches_load(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        self.spawn_task(BgKind::List, "load branches", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let res =
                git::collect_branches(Path::new(&target.repo_root), &o).map_err(TuiError::from);
            BgResult::Branches(res)
        });
    }

    fn spawn_remotes_load(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        self.spawn_task(BgKind::List, "load remotes", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let res =
                git::collect_remotes(Path::new(&target.repo_root), &o).map_err(TuiError::from);
            BgResult::Remotes(res)
        });
    }

    /// Load the compare section's in-body summary + file list. Empty
    /// base falls back to the branch's upstream (same rule as the
    /// compare mutation path).
    fn spawn_compare_load(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let base = {
            let s = self.surface();
            let raw = s.compare_base.text.trim().to_string();
            if raw.is_empty() {
                self.status
                    .as_ref()
                    .and_then(|st| st.branch.upstream.clone())
            } else {
                Some(raw)
            }
        };
        let head = {
            let raw = self.surface().compare_head.text.trim().to_string();
            if raw.is_empty() {
                None
            } else {
                Some(raw)
            }
        };
        if base.is_none() {
            self.notice = Some("no upstream — set a base ref".to_string());
            return;
        }
        self.surface_mut().compare_loading = true;
        self.spawn_task(BgKind::List, "run compare", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let res = git::collect_compare(
                Path::new(&target.repo_root),
                base.as_deref(),
                head.as_deref(),
                None,
                &o,
            )
            .map(|r| CompareSummary {
                base: r.base,
                merge_base: r.merge_base,
                head: r.head,
                ahead: r.ahead,
                behind: r.behind,
                files: r.files,
                stats: r.stats,
            })
            .map_err(TuiError::from);
            BgResult::Compare(res)
        });
    }

    /// Unpushed commits for the sync section: commits on HEAD that the
    /// upstream does not have. No upstream → the list stays empty
    /// (honest state, no fake data).
    fn spawn_unpushed_load(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let upstream = self
            .status
            .as_ref()
            .and_then(|st| st.branch.upstream.clone());
        let Some(upstream) = upstream else {
            let s = self.surface_mut();
            s.unpushed.clear();
            s.unpushed_loading = false;
            s.unpushed_loaded = true;
            return;
        };
        self.surface_mut().unpushed_loading = true;
        self.spawn_task(BgKind::List, "load unpushed", move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(GIT_TIMEOUT_MS);
            let req = git::LogRequest {
                limit: Some(20),
                range: Some(format!("{upstream}..HEAD")),
                ..Default::default()
            };
            let res = git::collect_log(Path::new(&target.repo_root), &req, &o)
                .map(|r| r.commits)
                .map_err(TuiError::from);
            BgResult::Unpushed(res)
        });
    }

    // --- mutations -----------------------------------------------------------------

    /// Show the confirm overlay for a mutation (contract: mutations are
    /// confirm-gated with exact target + consequence).
    fn request_mutation(&mut self, mutation: PendingMutation) {
        self.push(Screen::Confirm(mutation));
    }

    fn stage_file(&mut self, file: FileChange, staging: bool) {
        let s = self.surface();
        let path = file.path.clone();
        let mutation = PendingMutation {
            title: format!("{} {}", if staging { "stage" } else { "unstage" }, path),
            target_lines: vec![path.clone()],
            consequence: format!(
                "runs `git {}` on the pinned repo",
                if staging { "add --" } else { "reset --" }
            ),
            cli_label: format!("git {}", if staging { "add" } else { "reset" }),
            action: if staging {
                MutationAction::Stage {
                    all: false,
                    paths: vec![path],
                }
            } else {
                MutationAction::Unstage {
                    all: false,
                    paths: vec![file.path.clone()],
                }
            },
        };
        let _ = s;
        self.request_mutation(mutation);
    }

    fn stage_all(&mut self) {
        let counts = self.status.as_ref().map(|s| s.changes);
        let total = counts
            .map(|c| c.staged + c.unstaged + c.untracked)
            .unwrap_or(0);
        if total == 0 {
            self.notice = Some("nothing to stage".to_string());
            return;
        }
        self.request_mutation(PendingMutation {
            title: "stage all changes".to_string(),
            target_lines: vec![format!(
                "{} file(s) in {}",
                total,
                self.target_repo_root().unwrap_or("repo")
            )],
            consequence: "runs `git add -A` on the pinned repo".to_string(),
            cli_label: "git add -A".to_string(),
            action: MutationAction::Stage {
                all: true,
                paths: Vec::new(),
            },
        });
    }

    fn unstage_all(&mut self) {
        let staged = self.status.as_ref().map(|s| s.changes.staged).unwrap_or(0);
        if staged == 0 {
            self.notice = Some("nothing staged".to_string());
            return;
        }
        self.request_mutation(PendingMutation {
            title: "unstage all changes".to_string(),
            target_lines: vec![format!("{} staged file(s)", staged)],
            consequence: "runs `git reset` on the pinned repo".to_string(),
            cli_label: "git reset".to_string(),
            action: MutationAction::Unstage {
                all: true,
                paths: Vec::new(),
            },
        });
    }

    fn commit_start(&mut self) {
        let staged = self.status.as_ref().map(|s| s.changes.staged).unwrap_or(0);
        if staged == 0 {
            self.notice = Some("nothing staged — stage changes first".to_string());
            self.set_section(Section::Changes);
            return;
        }
        let subject = self.surface().commit_subject.text.trim().to_string();
        if subject.is_empty() {
            self.surface_mut().field_focus = FieldFocus::CommitSubject;
            self.notice = Some("enter a commit subject first".to_string());
            return;
        }
        let mut messages = vec![subject];
        let body = self.surface().commit_body.text.trim().to_string();
        if !body.is_empty() {
            messages.push(body);
        }
        self.request_mutation(PendingMutation {
            title: format!("commit: {}", messages[0]),
            target_lines: messages.clone(),
            consequence: format!("runs `git commit` on {} staged file(s)", staged),
            cli_label: "git commit".to_string(),
            action: MutationAction::Commit { messages },
        });
    }

    fn fetch_flow(&mut self) {
        self.pending_select = Some((SelectPurpose::FetchRemote, None));
        self.spawn_remotes_load();
    }

    fn push_flow(&mut self) {
        let branch = self
            .target
            .as_ref()
            .and_then(|t| t.branch_name.clone())
            .or_else(|| self.status.as_ref().map(|s| s.branch.name.clone()));
        let Some(branch) = branch else {
            self.notice = Some("detached HEAD — cannot push".to_string());
            return;
        };
        self.pending_select = Some((SelectPurpose::PushRemote, Some(branch)));
        self.spawn_remotes_load();
    }

    fn open_remote_select(
        &mut self,
        purpose: SelectPurpose,
        branch: Option<String>,
        remotes: Vec<RemoteInfo>,
    ) {
        let (title, items) = match purpose {
            SelectPurpose::FetchRemote => (
                "fetch — pick remote".to_string(),
                remotes
                    .iter()
                    .map(|r| SelectItem {
                        label: r.name.clone(),
                        detail: r.url.clone(),
                        remote: r.clone(),
                    })
                    .collect(),
            ),
            SelectPurpose::PushRemote => (
                "push — pick remote".to_string(),
                remotes
                    .iter()
                    .map(|r| SelectItem {
                        label: r.name.clone(),
                        detail: r.push_url.clone(),
                        remote: r.clone(),
                    })
                    .collect(),
            ),
        };
        self.push(Screen::Select(SelectScreen {
            title,
            items,
            cursor: 0,
            purpose,
            branch,
        }));
    }

    fn on_remote_chosen(&mut self, item: SelectItem) {
        let purpose = match self.current() {
            Screen::Select(s) => s.purpose,
            _ => return,
        };
        let branch = match self.current() {
            Screen::Select(s) => s.branch.clone(),
            _ => None,
        };
        self.pop();
        match purpose {
            SelectPurpose::FetchRemote => {
                self.request_mutation(PendingMutation {
                    title: format!("fetch {}", item.remote.name),
                    target_lines: vec![item.remote.name.clone()],
                    consequence: "runs `git fetch` on the pinned repo".to_string(),
                    cli_label: format!("git fetch {}", item.remote.name),
                    action: MutationAction::Fetch {
                        remote: item.remote.name,
                    },
                });
            }
            SelectPurpose::PushRemote => {
                let branch = branch.unwrap_or_else(|| "HEAD".to_string());
                self.request_mutation(PendingMutation {
                    title: format!("push {} to {}", branch, item.remote.name),
                    target_lines: vec![format!("{} -> {}", branch, item.remote.name)],
                    consequence: "runs `git push` on the pinned repo".to_string(),
                    cli_label: format!("git push {} {}", item.remote.name, branch),
                    action: MutationAction::Push {
                        remote: Some(item.remote.name),
                        refspec: Some(format!("HEAD:{branch}")),
                        set_upstream: false,
                    },
                });
            }
        }
    }

    fn set_upstream_for(&mut self, branch: Option<String>) {
        let Some(branch) = branch else {
            self.notice = Some("detached HEAD — no branch".to_string());
            return;
        };
        self.push(Screen::Prompt(PromptState {
            kind: PromptKind::Upstream { branch },
            draft: String::new(),
            placeholder: "upstream ref, e.g. origin/main".to_string(),
            label: "set upstream".to_string(),
        }));
    }

    // --- file/commit/branch actions -------------------------------------------------

    /// Build the tier-2 actions menu for the current section
    /// (tui-visual-v2 §2.8 tier 2). Only existing plugin capabilities
    /// are offered; unavailable actions stay visible, disabled, with
    /// the honest reason.
    fn open_actions_menu(&mut self) {
        if self.require_target().is_none() {
            return;
        }
        let s = self.surface();
        let section = s.section;
        let changes = self.status.as_ref().map(|st| st.changes);
        let (staged_ct, unstaged_ct, untracked_ct) = match changes {
            Some(c) => (c.staged, c.unstaged, c.untracked),
            None => (0, 0, 0),
        };
        let (title, entries) = match section {
            Section::Changes => {
                let file = s.files.get(s.files_cursor).cloned();
                let mut entries = vec![
                    match &file {
                        Some(f) if !f.staged => GitMenuEntry {
                            label: "stage selected file".into(),
                            detail: sanitize_display(&f.path),
                            enabled: true,
                            reason: None,
                            action: GitMenuAction::StageFile,
                        },
                        Some(f) => GitMenuEntry {
                            label: "stage selected file".into(),
                            detail: sanitize_display(&f.path),
                            enabled: false,
                            reason: Some("already staged".into()),
                            action: GitMenuAction::StageFile,
                        },
                        None => GitMenuEntry {
                            label: "stage selected file".into(),
                            detail: String::new(),
                            enabled: false,
                            reason: Some("no file selected".into()),
                            action: GitMenuAction::StageFile,
                        },
                    },
                    match &file {
                        Some(f) if f.kind == FileChangeKind::Untracked => GitMenuEntry {
                            label: "unstage selected file".into(),
                            detail: sanitize_display(&f.path),
                            enabled: false,
                            reason: Some("untracked — nothing to unstage".into()),
                            action: GitMenuAction::UnstageFile,
                        },
                        Some(f) => GitMenuEntry {
                            label: "unstage selected file".into(),
                            detail: sanitize_display(&f.path),
                            enabled: f.staged,
                            reason: (!f.staged).then(|| "not staged".to_string()),
                            action: GitMenuAction::UnstageFile,
                        },
                        None => GitMenuEntry {
                            label: "unstage selected file".into(),
                            detail: String::new(),
                            enabled: false,
                            reason: Some("no file selected".into()),
                            action: GitMenuAction::UnstageFile,
                        },
                    },
                    GitMenuEntry {
                        label: "stage all".into(),
                        detail: format!("stage every change ({unstaged_ct} + {untracked_ct})"),
                        enabled: unstaged_ct + untracked_ct > 0,
                        reason: (unstaged_ct + untracked_ct == 0)
                            .then(|| "nothing to stage".to_string()),
                        action: GitMenuAction::StageAll,
                    },
                    GitMenuEntry {
                        label: "unstage all".into(),
                        detail: format!("unstage every staged change ({staged_ct})"),
                        enabled: staged_ct > 0,
                        reason: (staged_ct == 0).then(|| "nothing staged".to_string()),
                        action: GitMenuAction::UnstageAll,
                    },
                    GitMenuEntry {
                        label: "diff whole tree".into(),
                        detail: "all changes in one pager".into(),
                        enabled: true,
                        reason: None,
                        action: GitMenuAction::DiffTree,
                    },
                    GitMenuEntry {
                        label: "go to commit".into(),
                        detail: "write the commit message".into(),
                        enabled: staged_ct > 0,
                        reason: (staged_ct == 0).then(|| "nothing staged".to_string()),
                        action: GitMenuAction::GotoSection(Section::Commit),
                    },
                ];
                if let Some(f) = &file {
                    entries.insert(
                        0,
                        GitMenuEntry {
                            label: "diff selected file".into(),
                            detail: sanitize_display(&f.path),
                            enabled: true,
                            reason: None,
                            action: GitMenuAction::DiffFile,
                        },
                    );
                }
                ("actions — changes", entries)
            }
            Section::Commit => {
                let amend = s.amend;
                (
                    "actions — commit",
                    vec![
                        GitMenuEntry {
                            label: if amend {
                                "amend: on".to_string()
                            } else {
                                "amend: off".to_string()
                            },
                            detail: "fold into the last commit".into(),
                            enabled: true,
                            reason: None,
                            action: GitMenuAction::ToggleAmend,
                        },
                        GitMenuEntry {
                            label: "run commit".into(),
                            detail: "create the commit".into(),
                            enabled: staged_ct > 0,
                            reason: (staged_ct == 0).then(|| "nothing staged".to_string()),
                            action: GitMenuAction::RunCommit,
                        },
                        GitMenuEntry {
                            label: "back to changes".into(),
                            detail: "review staged files".into(),
                            enabled: true,
                            reason: None,
                            action: GitMenuAction::GotoSection(Section::Changes),
                        },
                    ],
                )
            }
            Section::History => {
                let commit = s.log.get(s.log_cursor).cloned();
                (
                    "actions — history",
                    vec![
                        GitMenuEntry {
                            label: "show commit".into(),
                            detail: commit
                                .as_ref()
                                .map(|c| sanitize_display(&c.subject))
                                .unwrap_or_default(),
                            enabled: commit.is_some(),
                            reason: (!commit.is_some()).then(|| "no commit selected".to_string()),
                            action: GitMenuAction::ShowCommit,
                        },
                        GitMenuEntry {
                            label: "diff vs parent".into(),
                            detail: "compare against the first parent".into(),
                            enabled: commit.is_some(),
                            reason: (!commit.is_some()).then(|| "no commit selected".to_string()),
                            action: GitMenuAction::DiffVsParent,
                        },
                        GitMenuEntry {
                            label: "load more".into(),
                            detail: "older commits".into(),
                            enabled: s.log_has_more,
                            reason: (!s.log_has_more).then(|| "all commits loaded".to_string()),
                            action: GitMenuAction::MoreCommits,
                        },
                    ],
                )
            }
            Section::Compare => {
                (
                    "actions — compare",
                    vec![
                        GitMenuEntry {
                            label: "run compare".into(),
                            detail: "merge-base diff of base…head".into(),
                            enabled: true,
                            reason: None,
                            action: GitMenuAction::RunCompare,
                        },
                        GitMenuEntry {
                            label: "swap base/head".into(),
                            detail: "exchange the two refs".into(),
                            enabled: true,
                            reason: None,
                            action: GitMenuAction::SwapRefs,
                        },
                    ],
                )
            }
            Section::Sync => (
                "actions — sync",
                vec![
                    GitMenuEntry {
                        label: "fetch".into(),
                        detail: "update remote refs".into(),
                        enabled: true,
                        reason: None,
                        action: GitMenuAction::Fetch,
                    },
                    GitMenuEntry {
                        label: "push".into(),
                        detail: "publish the current branch".into(),
                        enabled: true,
                        reason: None,
                        action: GitMenuAction::Push,
                    },
                    GitMenuEntry {
                        label: "new branch".into(),
                        detail: "create and switch".into(),
                        enabled: true,
                        reason: None,
                        action: GitMenuAction::NewBranch,
                    },
                    GitMenuEntry {
                        label: "set upstream".into(),
                        detail: "track a remote branch".into(),
                        enabled: true,
                        reason: None,
                        action: GitMenuAction::SetUpstream,
                    },
                    GitMenuEntry {
                        label: "view remotes".into(),
                        detail: "remote inventory".into(),
                        enabled: true,
                        reason: None,
                        action: GitMenuAction::ViewRemotes,
                    },
                ],
            ),
        };
        self.push(Screen::Menu(MenuScreen {
            title: title.to_string(),
            entries,
            cursor: 0,
        }));
    }

    fn run_menu_action(&mut self, action: GitMenuAction) {
        // The menu closes on every executed action; `a` reopens it.
        self.pop();
        match action {
            GitMenuAction::StageFile => {
                if let Some(f) = self.current_file() {
                    if f.staged {
                        self.notice = Some("already staged".to_string());
                    } else {
                        self.stage_file(f, true);
                    }
                }
            }
            GitMenuAction::UnstageFile => {
                if let Some(f) = self.current_file() {
                    if f.kind == FileChangeKind::Untracked {
                        self.notice = Some("untracked — nothing to unstage".to_string());
                    } else {
                        self.stage_file(f, false);
                    }
                }
            }
            GitMenuAction::StageAll => self.stage_all(),
            GitMenuAction::UnstageAll => self.unstage_all(),
            GitMenuAction::DiffFile => {
                if let Some(f) = self.current_file() {
                    self.open_file_diff(f);
                }
            }
            GitMenuAction::DiffTree => self.open_whole_diff(),
            GitMenuAction::GotoSection(sec) => self.set_section(sec),
            GitMenuAction::ToggleAmend => {
                self.surface_mut().amend = !self.surface().amend;
            }
            GitMenuAction::RunCommit => self.commit_start(),
            GitMenuAction::ShowCommit => {
                if let Some(c) = self.current_commit() {
                    self.show_commit(c);
                }
            }
            GitMenuAction::MoreCommits => self.load_more_log(),
            GitMenuAction::DiffVsParent => {
                if let Some(c) = self.current_commit() {
                    let base = c
                        .parents
                        .first()
                        .cloned()
                        .unwrap_or_else(|| format!("{}^", &c.sha[..c.sha.len().min(7)]));
                    self.push_pager(PagerLoad::Compare {
                        base: Some(base),
                        head: Some(c.sha.clone()),
                        file: None,
                    });
                }
            }
            GitMenuAction::RunCompare => {
                let base = self.surface().compare_base.text.trim().to_string();
                let head = self.surface().compare_head.text.trim().to_string();
                self.surface_mut().compare_base.text = base;
                self.surface_mut().compare_head.text = head;
                self.spawn_compare_load();
            }
            GitMenuAction::SwapRefs => {
                let s = self.surface_mut();
                let base = s.compare_base.text.clone();
                s.compare_base.text = s.compare_head.text.clone();
                s.compare_head.text = base;
            }
            GitMenuAction::Fetch => self.fetch_flow(),
            GitMenuAction::Push => self.push_flow(),
            GitMenuAction::NewBranch => self.create_branch(),
            GitMenuAction::SetUpstream => {
                let branch = self
                    .target
                    .as_ref()
                    .and_then(|t| t.branch_name.clone())
                    .or_else(|| self.status.as_ref().map(|s| s.branch.name.clone()));
                self.set_upstream_for(branch);
            }
            GitMenuAction::ViewRemotes => self.push_pager(PagerLoad::Remotes),
        }
    }

    fn open_file_diff(&mut self, file: FileChange) {
        if self.require_target().is_none() {
            return;
        }
        self.push_pager(PagerLoad::FileDiff {
            file,
            scope: DiffCycle::Worktree,
        });
    }

    fn open_whole_diff(&mut self) {
        if self.require_target().is_none() {
            return;
        }
        self.push_pager(PagerLoad::Diff {
            scope: DiffCycle::Worktree,
        });
    }

    fn show_commit(&mut self, commit: LogCommit) {
        self.push_pager(PagerLoad::CommitShow {
            sha: commit.sha.clone(),
            subject: commit.subject.clone(),
        });
    }

    fn switch_branch(&mut self, entry: BranchEntry) {
        if entry.current {
            return;
        }
        self.request_mutation(PendingMutation {
            title: format!("switch to {}", entry.name),
            target_lines: vec![entry.name.clone()],
            consequence: "runs `git switch` on the pinned repo".to_string(),
            cli_label: format!("git switch {}", entry.name),
            action: MutationAction::BranchSwitch { name: entry.name },
        });
    }

    fn create_branch(&mut self) {
        self.push(Screen::Prompt(PromptState {
            kind: PromptKind::BranchName,
            draft: String::new(),
            placeholder: "new branch name".to_string(),
            label: "create branch".to_string(),
        }));
    }

    fn load_more_log(&mut self) {
        let s = self.surface();
        if s.log_loading || !s.log_has_more {
            return;
        }
        let skip = s.log.len() as i64;
        self.surface_mut().log_loading = true;
        self.spawn_log_load(skip);
    }

    // --- overlay key handlers (Prompt/Confirm/Select/Pager/Help) --------------------

    fn handle_confirm_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('y') | KeyCode::Enter => {
                let m = match self.current() {
                    Screen::Confirm(m) => m.clone(),
                    _ => return true,
                };
                self.run_confirmed_mutation(m);
            }
            KeyCode::Char('n') | KeyCode::Esc => {
                self.pop();
            }
            _ => {}
        }
        true
    }

    /// User confirmed: pop the overlay and run fresh-check + action.
    fn run_confirmed_mutation(&mut self, mutation: PendingMutation) {
        let Some(target) = self.target.clone() else {
            self.pop();
            return;
        };
        let action = mutation.action.clone();
        self.pop(); // remove Confirm
        self.notice = Some(format!("running {}…", mutation.cli_label));
        self.spawn_task(BgKind::Mutation, &mutation.cli_label, move |opts| {
            let mut o = opts;
            o.timeout_ms = Some(MUTATION_TIMEOUT_MS);
            let res = run_mutation_body(&target.repo_root, &action, &mut o);
            BgResult::Mutation {
                result: res,
                action,
            }
        });
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) -> bool {
        let Screen::Prompt(p) = self.current_mut() else {
            return true;
        };
        match key.code {
            KeyCode::Esc => {
                self.pop();
            }
            KeyCode::Enter => {
                let kind = p.kind.clone();
                let draft = p.draft.clone();
                self.pop();
                self.prompt_submit(kind, draft);
            }
            KeyCode::Backspace => {
                p.draft.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                p.draft.push(c);
            }
            _ => {}
        }
        true
    }

    fn prompt_submit(&mut self, kind: PromptKind, draft: String) {
        match kind {
            PromptKind::CommitBody => {
                self.surface_mut().commit_body = FieldState::new(draft);
            }
            PromptKind::BaseRevision => {
                let trimmed = draft.trim().to_string();
                self.surface_mut().compare_base = FieldState::new(trimmed.clone());
                let head = self.surface().compare_head.text.trim().to_string();
                self.push_pager(PagerLoad::Compare {
                    base: if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed)
                    },
                    head: if head.is_empty() { None } else { Some(head) },
                    file: None,
                });
            }
            PromptKind::BranchName => {
                let name = draft.trim().to_string();
                if name.is_empty() {
                    self.notice = Some("empty branch name".to_string());
                    return;
                }
                self.request_mutation(PendingMutation {
                    title: format!("create branch {}", name),
                    target_lines: vec![name.clone()],
                    consequence: "runs `git branch` on the pinned repo".to_string(),
                    cli_label: format!("git branch {}", name),
                    action: MutationAction::BranchCreate { name },
                });
            }
            PromptKind::Upstream { branch } => {
                let upstream = draft.trim().to_string();
                if upstream.is_empty() {
                    self.notice = Some("empty upstream ref".to_string());
                    return;
                }
                self.request_mutation(PendingMutation {
                    title: format!("set upstream of {} to {}", branch, upstream),
                    target_lines: vec![format!("{} <- {}", branch, upstream)],
                    consequence: "runs `git branch --set-upstream-to` on the pinned repo"
                        .to_string(),
                    cli_label: format!("git branch --set-upstream-to {} {}", upstream, branch),
                    action: MutationAction::SetUpstream { upstream },
                });
            }
        }
    }

    fn handle_select_key(&mut self, key: KeyEvent) -> bool {
        let Screen::Select(_) = self.current_mut() else {
            return true;
        };
        match key.code {
            KeyCode::Esc => {
                self.pop();
            }
            KeyCode::Enter => {
                let chosen = match self.current() {
                    Screen::Select(sel) => sel.current().map(|i| SelectItem {
                        label: i.label.clone(),
                        detail: i.detail.clone(),
                        remote: i.remote.clone(),
                    }),
                    _ => None,
                };
                if let Some(item) = chosen {
                    self.on_remote_chosen(item);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Screen::Select(s) = self.current_mut() {
                    s.move_cursor(-1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Screen::Select(s) = self.current_mut() {
                    s.move_cursor(1);
                }
            }
            _ => {}
        }
        true
    }

    fn handle_pager_key(&mut self, key: KeyEvent) -> bool {
        let Screen::Pager(p) = self.current_mut() else {
            return true;
        };
        let is_cmp = p.is_compare_pager();
        let max_scroll = p.lines.len().saturating_sub(1);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pop();
            }
            KeyCode::Up | KeyCode::Char('k') => {
                p.scroll = p.scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => {
                p.scroll = (p.scroll + 1).min(max_scroll);
            }
            KeyCode::PageUp => {
                p.scroll = p.scroll.saturating_sub(20);
            }
            KeyCode::PageDown => {
                p.scroll = (p.scroll + 20).min(max_scroll);
            }
            KeyCode::Home => p.scroll = 0,
            KeyCode::End => p.scroll = max_scroll,
            KeyCode::Char('r') => {
                self.reload_top_pager();
            }
            KeyCode::Char('b') if is_cmp => {
                self.push(Screen::Prompt(PromptState {
                    kind: PromptKind::BaseRevision,
                    draft: String::new(),
                    placeholder: String::new(),
                    label: "base revision (e.g. origin/main, HEAD~5):".to_string(),
                }));
            }
            KeyCode::Tab | KeyCode::Char('s') if p.is_diff_scope_pager() => {
                self.cycle_top_pager_scope();
            }
            _ => {}
        }
        true
    }

    // --- surface keys -----------------------------------------------------------------

    fn handle_field_edit(&mut self, key: KeyEvent) -> bool {
        let focus = self.surface().field_focus;
        if focus == FieldFocus::None {
            return false;
        }
        match key.code {
            KeyCode::Esc => {
                self.surface_mut().field_focus = FieldFocus::None;
            }
            KeyCode::Enter => {
                // Commit the field: history filter applies; others just
                // unfocus (actions are explicit buttons/keys).
                if focus == FieldFocus::HistoryFilter {
                    let draft = self.surface().filter.text.trim().to_string();
                    self.surface_mut().filter_committed = draft;
                    // log_cursor is an index into s.log, not the filtered
                    // list — land on the first *visible* entry.
                    let first = filtered_log_indices(self.surface())
                        .first()
                        .copied()
                        .unwrap_or(0);
                    self.surface_mut().log_cursor = first;
                    self.surface_mut().log_scroll = 0;
                }
                self.surface_mut().field_focus = FieldFocus::None;
            }
            KeyCode::Backspace => {
                self.surface_mut().field(focus).backspace();
            }
            KeyCode::Delete => {
                self.surface_mut().field(focus).delete();
            }
            KeyCode::Left => {
                self.surface_mut().field(focus).move_left();
            }
            KeyCode::Right => {
                self.surface_mut().field(focus).move_right();
            }
            KeyCode::Home => {
                self.surface_mut().field(focus).cursor = 0;
            }
            KeyCode::End => {
                let s = self.surface_mut();
                let f = s.field(focus);
                f.cursor = f.text.chars().count();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                self.surface_mut().field(focus).insert(c);
            }
            _ => {}
        }
        true
    }

    fn handle_surface_key(&mut self, key: KeyEvent) -> bool {
        // Field focus owns all keys while active.
        if self.handle_field_edit(key) {
            return true;
        }
        let section = self.surface().section;
        match key.code {
            KeyCode::Esc => {
                if !self.tasks.is_empty() {
                    self.cancel_top_task();
                }
                return true;
            }
            KeyCode::Char('q') => {
                if !self.tasks.is_empty() {
                    self.cancel_top_task();
                    return true;
                }
                return false;
            }
            KeyCode::Char('?') => {
                self.push(Screen::Help);
                return true;
            }
            KeyCode::Char('r') => {
                self.refresh();
                return true;
            }
            KeyCode::Tab => {
                self.section_next();
                return true;
            }
            KeyCode::BackTab => {
                self.section_prev();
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
        match section {
            Section::Changes => self.handle_changes_key(key),
            Section::Commit => self.handle_commit_key(key),
            Section::History => self.handle_history_key(key),
            Section::Compare => self.handle_compare_key(key),
            Section::Sync => self.handle_sync_key(key),
        };
        true
    }

    fn move_files_cursor(&mut self, delta: isize) {
        let n = self.surface().files.len();
        if n == 0 {
            return;
        }
        let s = self.surface_mut();
        s.files_cursor = ((s.files_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn move_log_cursor(&mut self, delta: isize) {
        let s = self.surface();
        let visible: Vec<usize> = filtered_log_indices(s);
        if visible.is_empty() {
            return;
        }
        let pos = visible.iter().position(|&i| i == s.log_cursor).unwrap_or(0);
        let next = ((pos as isize + delta).rem_euclid(visible.len() as isize)) as usize;
        self.surface_mut().log_cursor = visible[next];
    }

    fn move_branch_cursor(&mut self, delta: isize) {
        let n = self.surface().branches.len();
        if n == 0 {
            return;
        }
        let s = self.surface_mut();
        s.branch_cursor = ((s.branch_cursor as isize + delta).rem_euclid(n as isize)) as usize;
    }

    fn handle_changes_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.move_files_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_files_cursor(-1),
            KeyCode::Char('s') => {
                if let Some(f) = self.current_file() {
                    if f.staged {
                        self.notice = Some("already staged".to_string());
                    } else {
                        self.stage_file(f, true);
                    }
                }
            }
            KeyCode::Char('u') => {
                if let Some(f) = self.current_file() {
                    if f.kind == FileChangeKind::Untracked {
                        self.notice = Some("untracked — nothing to unstage".to_string());
                    } else {
                        self.stage_file(f, false);
                    }
                }
            }
            KeyCode::Char('d') | KeyCode::Enter => {
                if let Some(f) = self.current_file() {
                    self.open_file_diff(f);
                }
            }
            KeyCode::Char('S') => self.stage_all(),
            KeyCode::Char('U') => self.unstage_all(),
            KeyCode::Char('D') => self.open_whole_diff(),
            KeyCode::Char('c') => self.set_section(Section::Commit),
            KeyCode::Char('a') => self.open_actions_menu(),
            _ => {}
        }
        true
    }

    fn current_file(&self) -> Option<FileChange> {
        self.surface()
            .files
            .get(self.surface().files_cursor)
            .cloned()
    }

    fn handle_commit_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('i') => {
                self.surface_mut().field_focus = FieldFocus::CommitSubject;
            }
            KeyCode::Enter if self.surface().commit_subject.text.trim().is_empty() => {
                self.surface_mut().field_focus = FieldFocus::CommitSubject;
            }
            KeyCode::Char('B') => {
                self.push(Screen::Prompt(PromptState {
                    kind: PromptKind::CommitBody,
                    draft: self.surface().commit_body.text.clone(),
                    placeholder: "commit body (optional, Enter to keep)".to_string(),
                    label: "commit body".to_string(),
                }));
            }
            KeyCode::Char('a') => self.open_actions_menu(),
            KeyCode::Char('c') | KeyCode::Enter => {
                self.commit_start();
            }
            _ => {}
        }
        true
    }

    fn handle_history_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('/') => {
                self.surface_mut().field_focus = FieldFocus::HistoryFilter;
            }
            KeyCode::Down | KeyCode::Char('j') => self.move_log_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_log_cursor(-1),
            KeyCode::Enter => {
                if let Some(c) = self.current_commit() {
                    self.show_commit(c);
                }
            }
            // Diff the commit against its first parent (tui-visual-v2
            // §3.1.3) via the same compare pager used by the compare
            // section.
            KeyCode::Char('d') => {
                if let Some(c) = self.current_commit() {
                    let base = c
                        .parents
                        .first()
                        .cloned()
                        .unwrap_or_else(|| format!("{}^", &c.sha[..c.sha.len().min(7)]));
                    self.push_pager(PagerLoad::Compare {
                        base: Some(base),
                        head: Some(c.sha.clone()),
                        file: None,
                    });
                }
            }
            KeyCode::Char('b') => self.set_section(Section::Sync),
            KeyCode::Char('m') | KeyCode::PageDown => self.load_more_log(),
            _ => {}
        }
        true
    }

    fn current_commit(&self) -> Option<LogCommit> {
        self.surface().log.get(self.surface().log_cursor).cloned()
    }

    fn handle_compare_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('b') => {
                self.surface_mut().field_focus = FieldFocus::CompareBase;
            }
            KeyCode::Char('h') => {
                self.surface_mut().field_focus = FieldFocus::CompareHead;
            }
            // tui-visual-v2 §3.1.4: once results exist the file rows are
            // selectable and Enter opens the selected file's diff.
            KeyCode::Down | KeyCode::Char('j') if self.surface().compare.is_some() => {
                let n = self
                    .surface()
                    .compare
                    .as_ref()
                    .map(|c| c.files.len())
                    .unwrap_or(0);
                if n > 0 {
                    let s = self.surface_mut();
                    s.compare_cursor = (s.compare_cursor + 1).min(n - 1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') if self.surface().compare.is_some() => {
                let s = self.surface_mut();
                s.compare_cursor = s.compare_cursor.saturating_sub(1);
            }
            KeyCode::Char('c') | KeyCode::Enter => {
                if self.surface().compare.is_some() {
                    self.open_compare_file_diff();
                } else {
                    let base = self.surface().compare_base.text.trim().to_string();
                    let head = self.surface().compare_head.text.trim().to_string();
                    self.surface_mut().compare_base.text = base;
                    self.surface_mut().compare_head.text = head;
                    self.spawn_compare_load();
                }
            }
            _ => {}
        }
        true
    }

    fn handle_menu_key(&mut self, key: KeyEvent) -> bool {
        let Screen::Menu(_menu) = self.current() else {
            return true;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('a') | KeyCode::Char('q') => self.pop(),
            KeyCode::Down | KeyCode::Char('j') => {
                if let Screen::Menu(m) = self.current_mut() {
                    m.move_cursor(1);
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let Screen::Menu(m) = self.current_mut() {
                    m.move_cursor(-1);
                }
            }
            KeyCode::Enter => {
                if let Screen::Menu(m) = self.current() {
                    let entry = m.entries.get(m.cursor).cloned();
                    if let Some(e) = entry {
                        if e.enabled {
                            self.run_menu_action(e.action);
                        } else {
                            let reason = e.reason.clone().unwrap_or_default();
                            self.pop();
                            if !reason.is_empty() {
                                self.notice = Some(reason);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        true
    }

    fn open_compare_file_diff(&mut self) {
        let (summary, idx) = {
            let s = self.surface();
            (
                s.compare.clone(),
                s.compare_cursor.min(
                    s.compare
                        .as_ref()
                        .map(|c| c.files.len().saturating_sub(1))
                        .unwrap_or(0),
                ),
            )
        };
        let Some(c) = summary else {
            return;
        };
        let Some(f) = c.files.get(idx) else {
            return;
        };
        self.push_pager(PagerLoad::Compare {
            base: Some(c.merge_base.clone()),
            head: Some(c.head.clone()),
            file: Some(f.path.clone()),
        });
    }

    fn handle_sync_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.move_branch_cursor(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_branch_cursor(-1),
            KeyCode::Char('s') | KeyCode::Enter => {
                if let Some(b) = self.current_branch() {
                    if !b.current {
                        self.switch_branch(b);
                    }
                }
            }
            KeyCode::Char('n') => self.create_branch(),
            KeyCode::Char('u') => {
                let branch = self
                    .target
                    .as_ref()
                    .and_then(|t| t.branch_name.clone())
                    .or_else(|| self.status.as_ref().map(|s| s.branch.name.clone()));
                self.set_upstream_for(branch);
            }
            KeyCode::Char('f') => self.fetch_flow(),
            KeyCode::Char('p') => self.push_flow(),
            KeyCode::Char('r') => self.spawn_remotes_load(),
            _ => {}
        }
        true
    }

    fn current_branch(&self) -> Option<BranchEntry> {
        self.surface()
            .branches
            .get(self.surface().branch_cursor)
            .cloned()
    }

    // --- mouse ------------------------------------------------------------------------

    fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(id) = self.hits.hit(mouse.column, mouse.row) {
                    self.dispatch_hit(id);
                } else if matches!(self.stack.last(), Some(Screen::Select(_))) {
                    // Outside-click closes the menu (contract §3.1).
                    self.stack.pop();
                }
            }
            MouseEventKind::ScrollUp => self.scroll_surface(-3),
            MouseEventKind::ScrollDown => self.scroll_surface(3),
            _ => {}
        }
    }

    fn scroll_surface(&mut self, delta: isize) {
        if !self.at_root() {
            // Overlay scroll: pager only.
            if let Screen::Pager(p) = self.current_mut() {
                let max = p.lines.len().saturating_sub(1);
                p.scroll = (p.scroll as isize + delta).clamp(0, max as isize) as usize;
            }
            return;
        }
        let s = self.surface();
        match s.section {
            Section::Changes => {
                let s = self.surface_mut();
                let n = s.files.len();
                s.files_scroll = scroll_offset(s.files_scroll, n, delta, 10);
            }
            Section::History => {
                let s = self.surface_mut();
                let n = filtered_log_indices(s).len();
                s.log_scroll = scroll_offset(s.log_scroll, n, delta, 10);
            }
            Section::Sync => {
                let s = self.surface_mut();
                let n = s.branches.len();
                s.branch_scroll = scroll_offset(s.branch_scroll, n, delta, 10);
            }
            _ => {
                let s = self.surface_mut();
                s.scroll = (s.scroll as isize + delta).max(0) as usize;
            }
        }
    }

    fn dispatch_hit(&mut self, id: u32) {
        let Some(hit) = GitHit::from_id(id) else {
            return;
        };
        match hit {
            GitHit::Refresh => self.refresh(),
            GitHit::Tab(i) => {
                if let Some(s) = Section::ALL.get(i) {
                    self.set_section(*s);
                }
            }
            GitHit::FileRow(i) => {
                self.surface_mut().files_cursor =
                    i.min(self.surface().files.len().saturating_sub(1));
            }
            GitHit::FileAction(i, 0) => {
                if let Some(f) = self.surface().files.get(i).cloned() {
                    if !f.staged {
                        self.stage_file(f, true);
                    }
                }
            }
            GitHit::FileAction(i, 1) => {
                if let Some(f) = self.surface().files.get(i).cloned() {
                    if f.kind != FileChangeKind::Untracked {
                        self.stage_file(f, false);
                    }
                }
            }
            GitHit::FileAction(i, 2) => {
                if let Some(f) = self.surface().files.get(i).cloned() {
                    self.open_file_diff(f);
                }
            }
            GitHit::StageAll => self.stage_all(),
            GitHit::UnstageAll => self.unstage_all(),
            GitHit::CommitRun => self.commit_start(),
            GitHit::AmendToggle => {
                self.surface_mut().amend = !self.surface().amend;
            }
            GitHit::CompareRun => {
                let base = self.surface().compare_base.text.trim().to_string();
                let head = self.surface().compare_head.text.trim().to_string();
                // tui-visual-v2 §3.1.4: compare results render in the
                // body (summary + file rows); the raw patch stays one
                // `diff` away per file.
                self.surface_mut().compare_base.text = base;
                self.surface_mut().compare_head.text = head;
                self.spawn_compare_load();
            }
            GitHit::Field(i) => {
                let focus = match i {
                    0 => FieldFocus::CommitSubject,
                    1 => FieldFocus::CompareBase,
                    2 => FieldFocus::CompareHead,
                    3 => FieldFocus::Upstream,
                    4 => FieldFocus::HistoryFilter,
                    _ => FieldFocus::None,
                };
                if focus != FieldFocus::None {
                    // Only focus fields on sections where they live.
                    let ok = matches!(
                        (self.surface().section, focus),
                        (Section::Commit, FieldFocus::CommitSubject)
                            | (
                                Section::Compare,
                                FieldFocus::CompareBase | FieldFocus::CompareHead
                            )
                            | (Section::Sync, FieldFocus::Upstream)
                            | (Section::History, FieldFocus::HistoryFilter)
                    );
                    if ok {
                        self.surface_mut().field_focus = focus;
                    }
                }
            }
            GitHit::HistoryRow(i) => {
                let visible = filtered_log_indices(self.surface());
                if let Some(&real) = visible.get(i) {
                    self.surface_mut().log_cursor = real;
                    if let Some(c) = self.current_commit() {
                        self.show_commit(c);
                    }
                }
            }
            GitHit::LogMore => self.load_more_log(),
            GitHit::BranchRow(i) => {
                self.surface_mut().branch_cursor =
                    i.min(self.surface().branches.len().saturating_sub(1));
            }
            GitHit::BranchSwitch(i) => {
                if let Some(b) = self.surface().branches.get(i).cloned() {
                    if !b.current {
                        self.switch_branch(b);
                    }
                }
            }
            GitHit::BranchNew => self.create_branch(),
            GitHit::UpstreamSet => {
                let branch = self
                    .target
                    .as_ref()
                    .and_then(|t| t.branch_name.clone())
                    .or_else(|| self.status.as_ref().map(|s| s.branch.name.clone()));
                self.set_upstream_for(branch);
            }
            GitHit::FetchRemote => self.fetch_flow(),
            GitHit::PushRemote => self.push_flow(),
            GitHit::PullRemote => {
                self.notice = Some("pull is not supported by the git plugin contract".to_string());
            }
            GitHit::CompareFile(i) => {
                // Clicking a compare file row selects it and opens its
                // diff (tui-visual-v2 §3.1.4).
                self.surface_mut().compare_cursor = i;
                self.open_compare_file_diff();
            }
            GitHit::MenuItem(i) => {
                if let Screen::Menu(m) = self.current() {
                    if let Some(e) = m.entries.get(i).cloned() {
                        if e.enabled {
                            self.run_menu_action(e.action);
                        } else {
                            let reason = e.reason.clone().unwrap_or_default();
                            self.pop();
                            if !reason.is_empty() {
                                self.notice = Some(reason);
                            }
                        }
                    }
                }
            }
            GitHit::RemotesView => self.push_pager(PagerLoad::Remotes),
            GitHit::DiffAll => self.open_whole_diff(),
            GitHit::FileAction(_, _) => {}
            GitHit::ConfirmYes => {
                if let Screen::Confirm(m) = self.current() {
                    let m = m.clone();
                    self.run_confirmed_mutation(m);
                }
            }
            GitHit::ConfirmNo => {
                if matches!(self.current(), Screen::Confirm(_)) {
                    self.pop();
                }
            }
            GitHit::SelectItem(i) => {
                let item = match self.current() {
                    Screen::Select(s) => s.items.get(i).map(|it| SelectItem {
                        label: it.label.clone(),
                        detail: it.detail.clone(),
                        remote: it.remote.clone(),
                    }),
                    _ => None,
                };
                if let Some(item) = item {
                    self.on_remote_chosen(item);
                }
            }
        }
    }

    // --- key dispatch ------------------------------------------------------------------

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.kind != event::KeyEventKind::Press {
            return true;
        }
        match self.current() {
            Screen::Confirm(_) => self.handle_confirm_key(key),
            Screen::Prompt(_) => self.handle_prompt_key(key),
            Screen::Select(_) => self.handle_select_key(key),
            Screen::Menu(_) => self.handle_menu_key(key),
            Screen::Pager(_) => self.handle_pager_key(key),
            Screen::Help => {
                match key.code {
                    KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') => self.pop(),
                    _ => {}
                }
                true
            }
            Screen::Surface(_) => self.handle_surface_key(key),
        }
    }
}

// --- helpers ------------------------------------------------------------------------

fn scroll_offset(current: usize, _len: usize, delta: isize, _page: usize) -> usize {
    (current as isize + delta).max(0) as usize
}

/// Visible log indices after the committed filter (AND-of-terms over
/// "sha subject author").
fn filtered_log_indices(s: &SurfaceView) -> Vec<usize> {
    let q = s.filter_committed.trim().to_lowercase();
    if q.is_empty() {
        return (0..s.log.len()).collect();
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    (0..s.log.len())
        .filter(|&i| {
            let c = &s.log[i];
            let hay = format!("{} {} {}", c.sha, c.subject, c.author_name).to_lowercase();
            terms.iter().all(|t| hay.contains(t))
        })
        .collect()
}

fn repo_dir_name(repo_root: &str) -> String {
    Path::new(repo_root)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| repo_root.to_string())
}

// ---------------------------------------------------------------------------
// Pager load execution (worker thread)
// ---------------------------------------------------------------------------

/// Identity of the file a diff preview belongs to; any state change
/// that could alter the diff (staging, worktree edits, rename) bumps it.
fn preview_key(f: &FileChange) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        f.path,
        f.old_path.as_deref().unwrap_or(""),
        f.index,
        f.worktree,
        f.staged,
        f.unstaged,
        f.adds.map(|n| n.to_string()).unwrap_or_default(),
        f.dels.map(|n| n.to_string()).unwrap_or_default(),
    )
}

/// Raw diff lines for the wide changes detail pane: `git diff HEAD`
/// scoped to the file covers staged + worktree changes in one view.
/// Untracked/conflicted files have no diff — they get an honest note.
fn preview_diff_lines(
    repo_root: &str,
    file: &FileChange,
    opts: &RunOptions,
) -> Result<Vec<String>, TuiError> {
    if file.kind == FileChangeKind::Conflicted {
        return Ok(vec![
            "conflicted — resolve the conflict before a diff exists".to_string(),
        ]);
    }
    let mut paths = vec![file.path.clone()];
    if let Some(old) = &file.old_path {
        paths.push(old.clone());
    }
    let res = git::collect_diff(
        Path::new(repo_root),
        &DiffRequest {
            revisions: vec!["HEAD".to_string()],
            paths,
            max_bytes: Some(DIFF_MAX_BYTES),
            ..Default::default()
        },
        opts,
    )?;
    let mut lines: Vec<String> = res.output.split('\n').map(|s| s.to_string()).collect();
    if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        lines.pop();
    }
    if res.output.is_empty() {
        return Ok(vec![if file.kind == FileChangeKind::Untracked {
            "untracked — not in any diff yet (stage it to preview)".to_string()
        } else {
            "(empty diff)".to_string()
        }]);
    }
    if res.truncated {
        lines.push("(truncated at byte cap — enter opens the pager)".to_string());
    }
    Ok(lines)
}

fn load_pager_lines(
    repo_root: &str,
    load: &PagerLoad,
    opts: &RunOptions,
) -> Result<Vec<String>, TuiError> {
    let repo = Path::new(repo_root);
    match load {
        PagerLoad::FileDiff { file, scope } => {
            let mut paths = vec![file.path.clone()];
            if let Some(old) = &file.old_path {
                paths.push(old.clone());
            }
            let mut request = DiffRequest {
                paths: paths.clone(),
                ..Default::default()
            };
            match scope {
                DiffCycle::Staged => request.staged = true,
                DiffCycle::Head => request.revisions = vec!["HEAD".to_string()],
                DiffCycle::Worktree => {}
            }
            let res = git::collect_diff(repo, &request, opts)?;
            let mut lines = res
                .output
                .split('\n')
                .map(|s| s.to_string())
                .collect::<Vec<_>>();
            if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
                lines.pop();
            }
            let mut out = vec![format!(
                "scope: {} · path: {}",
                scope.file_label(),
                paths.join(", ")
            )];
            if res.truncated {
                out.push("(truncated at byte cap — narrow the path)".to_string());
            }
            out.push(String::new());
            out.extend(lines);
            Ok(if res.output.is_empty() {
                vec!["(empty diff)".to_string()]
            } else {
                out
            })
        }
        PagerLoad::Diff { scope } => {
            let mut request = DiffRequest {
                max_bytes: Some(DIFF_MAX_BYTES),
                ..Default::default()
            };
            match scope {
                DiffCycle::Staged => request.staged = true,
                DiffCycle::Head => request.revisions = vec!["HEAD".to_string()],
                DiffCycle::Worktree => {}
            }
            let res = git::collect_diff(repo, &request, opts)?;
            let mut lines = res
                .output
                .split('\n')
                .map(|s| s.to_string())
                .collect::<Vec<_>>();
            if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
                lines.pop();
            }
            let mut out: Vec<String> = Vec::new();
            if res.truncated {
                out.push("(truncated at byte cap)".to_string());
                out.push(String::new());
            }
            out.extend(lines);
            Ok(if res.output.is_empty() {
                vec!["(empty diff)".to_string()]
            } else {
                out
            })
        }
        PagerLoad::CommitShow { sha, .. } => {
            let out = git::collect_commit_show(repo, sha, opts)?;
            let mut lines = out.split('\n').map(|s| s.to_string()).collect::<Vec<_>>();
            if lines.last().map(|l| l.is_empty()).unwrap_or(false) {
                lines.pop();
            }
            Ok(lines)
        }
        PagerLoad::Compare {
            base,
            head,
            file,
        } => {
            let res = git::collect_compare(
                repo,
                base.as_deref(),
                head.as_deref(),
                Some(DIFF_MAX_BYTES),
                opts,
            )?;
            let patch_res = match &file {
                Some(path) => git::collect_diff(
                    repo,
                    &git::DiffRequest {
                        revisions: vec![res.merge_base.clone(), res.head.clone()],
                        paths: vec![path.clone()],
                        max_bytes: Some(DIFF_MAX_BYTES),
                        ..Default::default()
                    },
                    opts,
                )?,
                None => res.patch.clone(),
            };
            let mut lines = vec![
                format!(
                    "{}...{}  (merge-base {})",
                    res.base,
                    res.head,
                    short_sha7(&res.merge_base)
                ),
                format!("ahead {} · behind {}", res.ahead, res.behind),
                String::new(),
                res.stat.clone(),
                String::new(),
            ];
            let mut patch = patch_res
                .output
                .split('\n')
                .map(|s| s.to_string())
                .collect::<Vec<_>>();
            if patch.last().map(|l| l.is_empty()).unwrap_or(false) {
                patch.pop();
            }
            if patch.is_empty() {
                lines.push("(no diff for this path)".to_string());
            }
            if patch_res.truncated {
                lines.insert(0, "(patch truncated at byte cap)".to_string());
                lines.insert(1, String::new());
            }
            lines.extend(patch);
            Ok(lines)
        }
        PagerLoad::Remotes => {
            let remotes = git::collect_remotes(repo, opts)?;
            if remotes.is_empty() {
                return Ok(vec!["(no remotes configured)".to_string()]);
            }
            let mut lines: Vec<String> = Vec::new();
            for r in &remotes {
                lines.push(r.name.clone());
                lines.push(format!("  fetch: {}", r.url));
                lines.push(format!("  push:  {}", r.push_url));
                lines.push(String::new());
            }
            lines.pop();
            Ok(lines)
        }
        PagerLoad::Static { lines } => Ok(lines.clone()),
    }
}

// ---------------------------------------------------------------------------
// Mutation execution (worker thread)
// ---------------------------------------------------------------------------

fn run_mutation_body(
    repo_root: &str,
    action: &MutationAction,
    opts: &mut RunOptions,
) -> Result<String, TuiError> {
    let repo = Path::new(repo_root);
    match action {
        MutationAction::Stage { all, paths } => {
            git::collect_stage(repo, *all, paths, opts)?;
            Ok(if *all {
                "staged all changes".to_string()
            } else {
                format!("staged {}", paths.join(", "))
            })
        }
        MutationAction::Unstage { all, paths } => {
            git::collect_unstage(repo, *all, paths, opts)?;
            Ok(if *all {
                "unstaged all changes".to_string()
            } else {
                format!("unstaged {}", paths.join(", "))
            })
        }
        MutationAction::Commit { messages } => {
            let (sha, _summary) = git::collect_commit(repo, messages, false, opts)?;
            Ok(format!("committed {}", short_sha7(&sha)))
        }
        MutationAction::BranchSwitch { name } => {
            git::collect_branch_switch(repo, name, opts)?;
            Ok(format!("switched to {name}"))
        }
        MutationAction::BranchCreate { name } => {
            git::collect_branch_create(repo, name, true, opts)?;
            Ok(format!("created and switched to {name}"))
        }
        MutationAction::SetUpstream { upstream } => {
            git::collect_upstream(repo, upstream, opts)?;
            Ok(format!("upstream set: {}", upstream))
        }
        MutationAction::Fetch { remote } => {
            let out = git::collect_fetch(repo, Some(remote), false, opts)?;
            Ok(out
                .lines()
                .rfind(|l| !l.trim().is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("fetched {remote}")))
        }
        MutationAction::Push {
            remote,
            refspec,
            set_upstream,
        } => {
            let out = git::collect_push(
                repo,
                remote.as_deref(),
                refspec.as_deref(),
                *set_upstream,
                false,
                opts,
            )?;
            Ok(out
                .lines()
                .rfind(|l| !l.trim().is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| "pushed".to_string()))
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Paint one diff/pager line with theme roles (tui-visual-v1 §5.4):
/// `+`/`-` carry diff roles, `@@` hunk headers are muted, file/commit
/// headers bold, `---`/`+++` dim.
fn paint_diff_line(line: &str, theme: &Theme) -> Line<'static> {
    let safe = || bound_text(&sanitize_display(line), 500);
    if line.starts_with("@@") {
        return Line::from(Span::styled(safe(), theme.muted));
    }
    if line.starts_with("+++") || line.starts_with("---") {
        return Line::from(Span::styled(safe(), theme.muted));
    }
    if line.starts_with('+') || line.starts_with('-') {
        // Colored +/- gutter marker; the code text stays near-neutral
        // on the muted tinted row background (#549 R3-02).
        let marker = &line[..1];
        let rest = bound_text(&sanitize_display(&line[1..]), 500);
        let role = if marker == "+" {
            theme.diff_add
        } else {
            theme.diff_del
        };
        return Line::from(vec![
            Span::styled(marker.to_string(), role),
            Span::styled(rest, theme.foreground),
        ]);
    }
    if line.starts_with("diff ") || line.starts_with("commit ") {
        return Line::from(Span::styled(
            safe(),
            theme.foreground.add_modifier(Modifier::BOLD),
        ));
    }
    Line::from(safe())
}

/// Diff content classification for the pager gutter/filter pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffRow {
    /// Raw `diff --git`/`index`/`---`/`+++`/mode headers — suppressed in
    /// the readable view (they live in `git diff` output / detail).
    RawHeader,
    Hunk,
    Add,
    Del,
    Context,
    Other,
}

fn classify_diff_row(line: &str, past_first_hunk: bool) -> DiffRow {
    if line.starts_with("@@") {
        return DiffRow::Hunk;
    }
    // Headers that can never be diff content (content lines always carry
    // a leading ' ', '+' or '-').
    if line.starts_with("diff --git ")
        || line.starts_with("index ")
        || line.starts_with("new file mode")
        || line.starts_with("deleted file mode")
        || line.starts_with("old mode")
        || line.starts_with("new mode")
        || line.starts_with("similarity index")
        || line.starts_with("rename from")
        || line.starts_with("rename to")
        || line.starts_with("copy from")
        || line.starts_with("copy to")
        || line.starts_with("Binary files ")
        || line.starts_with("GIT binary patch")
    {
        return DiffRow::RawHeader;
    }
    // `--- `/`+++ ` also match removed/added content beginning with
    // `-- `/`++ `, so only treat them as headers before the first hunk.
    if !past_first_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
        return DiffRow::RawHeader;
    }
    if line.starts_with('+') {
        DiffRow::Add
    } else if line.starts_with('-') {
        DiffRow::Del
    } else if line.starts_with(' ') || line.is_empty() {
        DiffRow::Context
    } else {
        DiffRow::Other
    }
}

/// Readable diff rows for the pager: raw git headers suppressed, each
/// content row gets a muted line-number gutter (old number for `-`,
/// new number otherwise) and the +/- row gets a subtle diff background.
/// Returns lines already padded to `width`.
fn diff_pager_lines(raw: &[String], theme: &Theme, width: u16) -> Vec<Line<'static>> {
    const GUTTER: usize = 5; // "  123 " right-aligned + space
    let content_w = (width as usize).saturating_sub(GUTTER);
    let mut out = Vec::new();
    let mut old_no: i64 = 0;
    let mut new_no: i64 = 0;
    let mut past_hunk = false;
    // Pager loads may prepend non-diff preamble (scope line, compare
    // summary/stat). Render it muted until the first `diff --git`.
    let mut diff_started = false;
    for raw_line in raw {
        if !diff_started {
            if raw_line.starts_with("diff --git ") {
                diff_started = true;
                past_hunk = false;
            } else {
                let text = bound_text(&sanitize_display(raw_line), width as usize);
                out.push(pad_row(
                    Line::from(Span::styled(text, theme.muted)),
                    width,
                    theme.raised,
                ));
                continue;
            }
        }
        // A new file section resets hunk state so its `--- `/`+++ `
        // headers are suppressed again.
        if raw_line.starts_with("diff --git ") {
            past_hunk = false;
        }
        let kind = classify_diff_row(raw_line, past_hunk);
        if kind == DiffRow::Hunk {
            past_hunk = true;
            // @@ -old,count +new,count @@
            if let Some((o, n)) = parse_hunk_range(raw_line) {
                old_no = o;
                new_no = n;
            }
        }
        // gutter shows the line's own number: old-file number for `-`,
        // new-file number otherwise; counters advance after rendering.
        let gutter_no = if kind == DiffRow::Del { old_no } else { new_no };
        match kind {
            DiffRow::RawHeader => continue,
            DiffRow::Hunk => {
                let line = paint_diff_line(raw_line, theme);
                out.push(pad_row(line, width, theme.raised));
                continue;
            }
            DiffRow::Add => new_no += 1,
            DiffRow::Del => old_no += 1,
            DiffRow::Context => {
                old_no += 1;
                new_no += 1;
            }
            DiffRow::Other => {}
        }
        let gutter = if kind == DiffRow::Other {
            " ".repeat(GUTTER)
        } else {
            format!("{:>4} ", gutter_no)
        };
        let text = bound_text(&sanitize_display(raw_line), content_w);
        let styled = match kind {
            // Colored +/- gutter marker; code text stays near-neutral
            // on the muted tinted row background (#549 R3-02).
            DiffRow::Add | DiffRow::Del => {
                let role = if kind == DiffRow::Add {
                    theme.diff_add
                } else {
                    theme.diff_del
                };
                let marker = text.chars().next().unwrap_or(' ');
                let rest: String = text.chars().skip(1).collect();
                vec![
                    Span::styled(marker.to_string(), role),
                    Span::styled(rest, theme.foreground),
                ]
            }
            _ => vec![Span::styled(text, theme.foreground)],
        };
        let mut spans = vec![Span::styled(gutter, theme.muted)];
        spans.extend(styled);
        let line = Line::from(spans);
        let bg = match kind {
            DiffRow::Add => theme.diff_add_bg,
            DiffRow::Del => theme.diff_del_bg,
            _ => theme.raised,
        };
        out.push(pad_row(line, width, bg));
    }
    out
}

/// Extract starting line numbers from `@@ -a[,b] +c[,d] @@`.
fn parse_hunk_range(line: &str) -> Option<(i64, i64)> {
    let inner = line.strip_prefix("@@")?.split("@@").next()?;
    let mut old = None;
    let mut new = None;
    for part in inner.split_whitespace() {
        if let Some(rest) = part.strip_prefix('-') {
            old = rest.split(',').next()?.parse::<i64>().ok();
        } else if let Some(rest) = part.strip_prefix('+') {
            new = rest.split(',').next()?.parse::<i64>().ok();
        }
    }
    Some((old?, new?))
}

// ---------------------------------------------------------------------------
// Render — tui-surfaces/v2 element composition
// ---------------------------------------------------------------------------

/// One rendered body row plus pointer hit regions in *line-local* x
/// coordinates (translated to screen coords at draw time).
struct BodyRow {
    line: Line<'static>,
    /// File index for cursor marking (changes section).
    file_idx: Option<usize>,
    /// Position in the filtered log list (history section).
    log_pos: Option<usize>,
    /// Branch index (sync section).
    branch_idx: Option<usize>,
    /// Compare file index (compare section).
    compare_idx: Option<usize>,
    /// (hit, x_offset, width) clickable regions within this row.
    hits: Vec<(GitHit, u16, u16)>,
}

impl BodyRow {
    fn plain(line: Line<'static>) -> Self {
        BodyRow {
            line,
            file_idx: None,
            log_pos: None,
            branch_idx: None,
            compare_idx: None,
            hits: Vec::new(),
        }
    }
    fn with_hits(line: Line<'static>, hits: Vec<(GitHit, u16, u16)>) -> Self {
        BodyRow {
            line,
            file_idx: None,
            log_pos: None,
            branch_idx: None,
            compare_idx: None,
            hits,
        }
    }
    fn file(line: Line<'static>, idx: usize, hits: Vec<(GitHit, u16, u16)>) -> Self {
        BodyRow {
            line,
            file_idx: Some(idx),
            log_pos: None,
            branch_idx: None,
            compare_idx: None,
            hits,
        }
    }
    fn log(line: Line<'static>, pos: usize) -> Self {
        BodyRow {
            line,
            file_idx: None,
            log_pos: Some(pos),
            branch_idx: None,
            compare_idx: None,
            hits: Vec::new(),
        }
    }
    fn branch(line: Line<'static>, idx: usize, hits: Vec<(GitHit, u16, u16)>) -> Self {
        BodyRow {
            line,
            file_idx: None,
            log_pos: None,
            branch_idx: Some(idx),
            compare_idx: None,
            hits,
        }
    }
    fn compare_file(line: Line<'static>, idx: usize, hits: Vec<(GitHit, u16, u16)>) -> Self {
        BodyRow {
            line,
            file_idx: None,
            log_pos: None,
            branch_idx: None,
            compare_idx: Some(idx),
            hits,
        }
    }
}

fn render(app: &mut GitTui, frame: &mut ratatui::Frame) {
    app.hits.clear();
    let area = frame.area();
    if area.width < 4 || area.height < 5 {
        return;
    }

    let state_lines = state_strip_lines(app, area);
    let state_h = state_lines.len() as u16;
    let tab_h = 1u16;
    let status_h = 1u16;
    let body_h = area.height.saturating_sub(state_h + tab_h + status_h);
    if body_h == 0 {
        return;
    }
    let body = Rect {
        x: area.x,
        y: area.y + state_h + tab_h,
        width: area.width,
        height: body_h,
    };
    let status_y = area.y + area.height - 1;

    for (i, line) in state_lines.iter().enumerate() {
        frame.render_widget(
            Paragraph::new(line.clone()),
            Rect {
                x: area.x,
                y: area.y + i as u16,
                width: area.width,
                height: 1,
            },
        );
    }
    render_tab_strip(app, frame, area.x, area.y + state_h, area.width);

    let interactive = matches!(app.stack.last(), Some(Screen::Surface(_)));
    app.sync_diff_preview(body.width);
    // tui-visual-v2 §3.1.1: at >=92 cols the changes section composes
    // master/detail — the grouped file list keeps the left pane and the
    // selected file's diff preview takes the right pane.
    let panes = if interactive
        && app.surface().section == Section::Changes
        && WidthMode::for_width(body.width).master_detail()
    {
        let list_w = ((body.width as usize * 9) / 20).clamp(30, 60) as u16;
        master_detail(body, list_w)
    } else {
        None
    };
    let (row_area, detail_area) = match panes {
        Some((list, detail)) => (list, Some(detail)),
        None => (body, None),
    };
    let rows = section_rows(
        app,
        row_area.width,
        WidthMode::for_width(body.width),
        detail_area.is_some(),
    );
    let scroll = current_scroll(app);
    let visible = row_area.height as usize;
    let scroll = scroll.min(rows.len().saturating_sub(visible));
    // keep cursor row inside the window
    let cursor_line = cursor_content_row(app, &rows);
    let scroll = if let Some(cl) = cursor_line {
        if cl < scroll {
            cl
        } else if cl >= scroll + visible {
            cl + 1 - visible
        } else {
            scroll
        }
    } else {
        scroll
    };
    persist_scroll(app, scroll);

    for (i, row) in rows.iter().skip(scroll).take(visible).enumerate() {
        let y = row_area.y + i as u16;
        let mut line = row.line.clone();
        let is_cursor = match app.surface().section {
            Section::Changes => row.file_idx == Some(app.surface().files_cursor),
            Section::History => {
                row.log_pos
                    == filtered_log_indices(app.surface())
                        .iter()
                        .position(|&i| i == app.surface().log_cursor)
            }
            Section::Sync => row.branch_idx == Some(app.surface().branch_cursor),
            Section::Compare => row.compare_idx == Some(app.surface().compare_cursor),
            _ => false,
        };
        if is_cursor {
            // tui-visual-v1: selection is a full-row surface, not a glyph.
            line = selected_row(line, row_area.width, &app.theme);
        }
        // register this row's hit regions at real screen coords
        if interactive {
            for (hit, hx, hw) in &row.hits {
                app.hits
                    .push(hit.id(), Rect::new(row_area.x + hx, y, *hw, 1));
            }
        }
        frame.render_widget(
            Paragraph::new(line),
            Rect {
                x: row_area.x,
                y,
                width: row_area.width,
                height: 1,
            },
        );
    }
    if rows.len() > visible {
        let shown_end = (scroll + visible).min(rows.len());
        let note = format!(" {}-{}/{} ", scroll + 1, shown_end, rows.len());
        frame.render_widget(
            Paragraph::new(Span::styled(
                note,
                Style::default().add_modifier(Modifier::DIM),
            )),
            Rect {
                x: row_area.x + row_area.width.saturating_sub(14),
                y: row_area.y + row_area.height - 1,
                width: 14,
                height: 1,
            },
        );
    }
    if let Some(detail) = detail_area {
        render_diff_preview(app, frame, detail);
    }

    let footer = console_footer_text("", &status_key_hints(app), area.width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" {footer}"),
            app.theme.muted,
        ))),
        Rect {
            x: area.x,
            y: status_y,
            width: area.width,
            height: 1,
        },
    );

    if let Some(top) = app.stack.last() {
        if !matches!(top, Screen::Surface(_)) {
            render_overlay(app, frame, body);
        }
    }
}

/// Wide changes detail pane (tui-visual-v2 §3.1.1): the selected
/// file's diff rendered with the same styled-cell pipeline as the
/// diff pager. Scroll stays in the pager (`enter`); the pane shows the
/// top of the diff plus an honest truncation note.
fn render_diff_preview(app: &GitTui, frame: &mut ratatui::Frame, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = app.theme.clone();
    let s = app.surface();
    let file = s.files.get(s.files_cursor);
    let title = file
        .map(|f| format!("diff — {}", f.path))
        .unwrap_or_else(|| "diff".to_string());
    let mut lines: Vec<Line<'static>> = vec![
        Line::from(vec![
            Span::styled(title, theme.foreground.add_modifier(Modifier::BOLD)),
            Span::styled("   vs HEAD", theme.muted),
        ]),
        Line::from(""),
    ];
    // header + blank + optional truncation note
    let budget = area.height.saturating_sub(3) as usize;
    if file.is_none() {
        lines.push(Line::from(Span::styled(
            "(no file selected)",
            theme.muted,
        )));
    } else if s.preview_loading && s.preview_lines.is_empty() && s.preview_error.is_none() {
        lines.push(Line::from(Span::styled("loading diff…", theme.muted)));
    } else if let Some(err) = &s.preview_error {
        lines.push(Line::from(Span::styled(err.clone(), theme.error)));
    } else {
        let styled = diff_pager_lines(&s.preview_lines, &theme, area.width);
        let total = styled.len();
        let shown: Vec<Line<'static>> = styled.into_iter().take(budget).collect();
        let truncated = total > budget;
        lines.extend(shown);
        if truncated {
            lines.push(Line::from(Span::styled(
                format!("… {} more lines — enter opens the pager", total - budget),
                theme.muted,
            )));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn state_strip_lines(app: &mut GitTui, area: Rect) -> Vec<Line<'static>> {
    let width = area.width;
    let theme = app.theme.clone();
    let mut spans: Vec<Span> = Vec::new();
    if let Some(err) = &app.resolve_error {
        spans.push(Span::styled(
            sanitize_display(&format!("✗ {}", describe_error(err, None).title)),
            theme.error,
        ));
    } else if let Some(s) = &app.status {
        spans.push(Span::styled(
            repo_dir_name(&s.repo.root),
            theme.foreground.add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw("  "));
        let b = &s.branch;
        if b.detached {
            spans.push(Span::styled(
                format!("⎇ {}", short_sha7(&b.name)),
                theme.warning,
            ));
        } else {
            spans.push(Span::styled(format!("⎇ {}", b.name), theme.info));
        }
        if let Some(up) = &b.upstream {
            spans.push(Span::styled(format!(" → {}", up), theme.muted));
        }
        let mut ab = String::new();
        if let Some(a) = b.ahead {
            if a > 0 {
                ab.push_str(&format!(" ↑{}", a));
            }
        }
        if let Some(bh) = b.behind {
            if bh > 0 {
                ab.push_str(&format!(" ↓{}", bh));
            }
        }
        if !ab.is_empty() {
            spans.push(Span::styled(ab, theme.info));
        }
        // Aggregate standing only: per-group counts live once, in the
        // body's group headers (tui-visual-v2 §2.2 — the same fact is
        // never encoded twice on one screen).
        let c = s.changes;
        let total = c.staged + c.unstaged + c.untracked + c.conflicted;
        spans.push(Span::styled(
            if total == 0 {
                " · clean tree".to_string()
            } else {
                format!(" · {total} changes")
            },
            theme.muted,
        ));
    } else {
        spans.push(Span::styled(
            "Git",
            theme.foreground.add_modifier(Modifier::BOLD),
        ));
        if app.target.is_some() {
            spans.push(Span::styled("  loading…", theme.muted));
        }
    }
    // refresh affordance, right-aligned on row 0 — a composed button,
    // not a `[ ⟳ ]` chip.
    let interactive = matches!(app.stack.last(), Some(Screen::Surface(_)));
    let (btn_spans, btn_w) = button("refresh", ButtonKind::Secondary, true, false, &theme);
    let used: usize = spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    if (used as u16) + btn_w + 2 <= width {
        let pad = width - used as u16 - btn_w;
        spans.push(Span::raw(" ".repeat(pad as usize)));
        spans.extend(btn_spans);
        if interactive {
            app.hits.push(
                GitHit::Refresh.id(),
                Rect::new(area.x + width - btn_w, area.y, btn_w, 1),
            );
        }
    }
    let mut lines = vec![Line::from(spans)];

    // Second band only when there is transient state to report —
    // busy spinner or a one-line notice. Empty bands are not rendered.
    let mut spans2: Vec<Span> = Vec::new();
    if let Some(busy) = app.busy_label() {
        spans2.push(Span::styled(format!(" ⠿ {}", busy), theme.warning));
    }
    if let Some(n) = &app.notice {
        spans2.push(Span::styled(
            format!("  {}", sanitize_display(n)),
            theme.muted,
        ));
    }
    if !spans2.is_empty() {
        lines.push(Line::from(spans2));
    }
    lines
}

fn render_tab_strip(app: &mut GitTui, frame: &mut ratatui::Frame, x: u16, y: u16, width: u16) {
    let interactive = matches!(app.stack.last(), Some(Screen::Surface(_)));
    let theme = app.theme.clone();
    let mut spans: Vec<Span> = Vec::new();
    let mut cx = x;
    let cur = app.surface().section;
    for (i, s) in Section::ALL.iter().enumerate() {
        let label: String = if width < 56 {
            s.short_label().to_string()
        } else {
            s.label().to_string()
        };
        let text = format!(" {} ", label);
        let style = if *s == cur {
            theme.primary
        } else {
            theme.muted
        };
        let w = text.chars().count() as u16;
        spans.push(Span::styled(text, style));
        if interactive {
            app.hits.push(GitHit::Tab(i).id(), Rect::new(cx, y, w, 1));
        }
        cx += w;
    }
    // Scope strip carries only the tabs (+ an inline filter where the
    // surface has one). Navigation hints and the section position live
    // in the status strip (tui-visual-v2 §2.1 band ownership).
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

/// Inline field row: `label: value▏` when focused, themed per
/// tui-visual-v1 §4.4. Returns the line and the field's hit region
/// (whole row).
fn field_row(
    app: &GitTui,
    label: &str,
    placeholder: &str,
    field: &FieldState,
    focus: FieldFocus,
    hit: GitHit,
    width: u16,
) -> BodyRow {
    let focused = app.surface().field_focus == focus;
    BodyRow::with_hits(
        field.render_line(label, focused, placeholder, &app.theme, width),
        vec![(hit, 0, width)],
    )
}

/// Row of secondary action buttons (`tui-visual-v1` §4.1); returns line +
/// hit regions with x offsets. Buttons that would exceed `width` are
/// dropped entirely — a partially clipped control is worse than none
/// (contract §6); keys stay equivalent.
fn chips_row(app: &GitTui, chips: &[(GitHit, &str, bool)], width: u16) -> BodyRow {
    let mut spans: Vec<Span> = Vec::new();
    let mut hits = Vec::new();
    let mut x = 0u16;
    for &(hit, label, enabled) in chips {
        let (sp, w) = button(label, ButtonKind::Secondary, enabled, false, &app.theme);
        if x + w > width {
            break;
        }
        spans.extend(sp);
        hits.push((hit, x, w));
        x += w;
        spans.push(Span::raw(" "));
        x += 1;
    }
    BodyRow::with_hits(Line::from(spans), hits)
}

/// `width` is the pane the rows render into; `mode` is the terminal
/// width mode that governs shedding (master/detail panes are narrower
/// than the terminal — tui-visual-v2 §2.8).
fn section_rows(
    app: &GitTui,
    width: u16,
    mode: WidthMode,
    detail_pane: bool,
) -> Vec<BodyRow> {
    let mut rows = Vec::new();
    match app.surface().section {
        Section::Changes => changes_rows(app, width, mode, detail_pane, &mut rows),
        Section::Commit => commit_rows(app, width, &mut rows),
        Section::History => history_rows(app, width, &mut rows),
        Section::Compare => compare_rows(app, width, mode, &mut rows),
        Section::Sync => sync_rows(app, width, &mut rows),
    }
    rows
}

fn current_scroll(app: &GitTui) -> usize {
    let s = app.surface();
    match s.section {
        Section::Changes => s.files_scroll,
        Section::History => s.log_scroll,
        Section::Sync => s.branch_scroll,
        _ => s.scroll,
    }
}

fn persist_scroll(app: &mut GitTui, scroll: usize) {
    let s = app.surface_mut();
    match s.section {
        Section::Changes => s.files_scroll = scroll,
        Section::History => s.log_scroll = scroll,
        Section::Sync => s.branch_scroll = scroll,
        _ => s.scroll = scroll,
    }
}

/// Content-row index of the cursor row (for scroll-into-view).
fn cursor_content_row(app: &GitTui, rows: &[BodyRow]) -> Option<usize> {
    let s = app.surface();
    rows.iter().position(|r| match s.section {
        Section::Changes => r.file_idx == Some(s.files_cursor),
        Section::History => {
            r.log_pos
                == filtered_log_indices(s)
                    .iter()
                    .position(|&i| i == s.log_cursor)
        }
        Section::Sync => r.branch_idx == Some(s.branch_cursor),
        Section::Compare => r.compare_idx == Some(s.compare_cursor),
        _ => false,
    })
}

fn header_row(app: &GitTui, text: impl Into<String>) -> BodyRow {
    BodyRow::plain(Line::from(Span::styled(
        text.into(),
        app.theme.foreground.add_modifier(Modifier::BOLD),
    )))
}

fn dim_row(app: &GitTui, text: impl Into<String>) -> BodyRow {
    BodyRow::plain(Line::from(Span::styled(text.into(), app.theme.muted)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileGroup {
    Conflicted,
    Staged,
    Unstaged,
    Untracked,
}

fn file_group(f: &FileChange) -> FileGroup {
    if f.kind == FileChangeKind::Conflicted {
        FileGroup::Conflicted
    } else if f.staged {
        FileGroup::Staged
    } else if f.kind == FileChangeKind::Untracked {
        FileGroup::Untracked
    } else {
        FileGroup::Unstaged
    }
}

/// Group-header row: `group (n)` left, bulk action as a right-aligned
/// secondary button (tui-visual-v2 §3.1.1 — no chip wall).
fn group_header_row(
    app: &GitTui,
    group: FileGroup,
    label: &str,
    count: usize,
    bulk: Option<(GitHit, &str)>,
    width: u16,
) -> BodyRow {
    let style = match group {
        FileGroup::Conflicted => app.theme.error.add_modifier(Modifier::BOLD),
        _ => app.theme.foreground.add_modifier(Modifier::BOLD),
    };
    let action = bulk
        .as_ref()
        .map(|(_, label)| RowAction::secondary(label, true));
    let (line, action_rect) =
        console_group_header(label, count, style, action.as_ref(), width, &app.theme);
    let hits = match (bulk, action_rect) {
        (Some((hit, _)), Some((x, w))) => vec![(hit, x, w)],
        _ => Vec::new(),
    };
    BodyRow::with_hits(line, hits)
}

fn changes_rows(
    app: &GitTui,
    width: u16,
    mode: WidthMode,
    detail_pane: bool,
    rows: &mut Vec<BodyRow>,
) {
    let s = app.surface();
    if s.files_loading && s.files.is_empty() {
        rows.push(dim_row(app, "loading changed files…"));
        return;
    }
    if s.files.is_empty() {
        rows.push(dim_row(app, "working tree clean — nothing to stage"));
        rows.push(chips_row(
            app,
            &[(GitHit::DiffAll, "whole diff", true)],
            width,
        ));
        return;
    }
    for (g, label) in [
        (FileGroup::Conflicted, "conflicted"),
        (FileGroup::Staged, "staged"),
        (FileGroup::Unstaged, "unstaged"),
        (FileGroup::Untracked, "untracked"),
    ] {
        let members: Vec<usize> = s
            .files
            .iter()
            .enumerate()
            .filter(|(_, f)| file_group(f) == g)
            .map(|(i, _)| i)
            .collect();
        if members.is_empty() {
            continue;
        }
        let bulk = match g {
            FileGroup::Staged => Some((GitHit::UnstageAll, "unstage all")),
            FileGroup::Unstaged | FileGroup::Untracked => Some((GitHit::StageAll, "stage all")),
            FileGroup::Conflicted => None,
        };
        rows.push(group_header_row(app, g, label, members.len(), bulk, width));
        for i in members {
            rows.push(file_row(app, i, width, mode, detail_pane));
        }
    }
}

fn file_row(app: &GitTui, idx: usize, width: u16, mode: WidthMode, detail_pane: bool) -> BodyRow {
    let f = &app.surface().files[idx];
    let g = file_group(f);
    let tag = tui_model::file_status_tag(f);
    let path = match &f.old_path {
        Some(old) => format!("{} -> {}", ellipsize(old, 24), f.path),
        None => f.path.clone(),
    };
    let theme = &app.theme;
    let mut row = ListRow::new(&path);
    row.prefix.push((format!(" {} ", tag), tag_style(g, theme)));
    // tui-visual-v2 §3.1.1: `+/−` counts ride the right cluster as a
    // badge so they right-align across rows; they shed entirely in
    // narrow/minimal modes where the path needs the cells.
    if mode.trailing_row_actions() {
        if let (Some(adds), Some(dels)) = (f.adds, f.dels) {
            row.badges.push(Badge::plain(
                &format!("+{} −{}", adds, dels),
                theme.muted,
                1,
            ));
        }
    }
    // In master/detail the right pane already shows this file's diff —
    // a per-row `diff` button on every row is a redundant action wall
    // (#597). Enter still opens the full pager.
    if !detail_pane {
        row.action = Some(RowAction::secondary("diff", true));
    }
    let composed = render_list_row_with_mode(&row, width, theme, mode);
    let mut hits = vec![(GitHit::FileRow(idx), 0, width)];
    if let Some((x, w)) = composed.action_rect {
        hits.push((GitHit::FileAction(idx, 2), x, w));
    }
    BodyRow::file(composed.line, idx, hits)
}

fn tag_style(g: FileGroup, theme: &Theme) -> Style {
    match g {
        FileGroup::Conflicted => theme.error,
        FileGroup::Staged => theme.success,
        FileGroup::Unstaged => theme.warning,
        FileGroup::Untracked => theme.muted,
    }
}

fn commit_rows(app: &GitTui, width: u16, rows: &mut Vec<BodyRow>) {
    let s = app.surface();
    let staged = app.status.as_ref().map(|st| st.changes.staged).unwrap_or(0);
    // tui-visual-v2 §3.1.2: the section header carries the staged
    // count once; the body goes straight to fields and actions.
    rows.push(header_row(
        app,
        format!("commit — {} file(s) staged", staged),
    ));
    rows.push(field_row(
        app,
        "subject",
        "one-line summary",
        &s.commit_subject,
        FieldFocus::CommitSubject,
        GitHit::Field(0),
        width,
    ));
    // body is edited through the `B` prompt overlay; the section row is
    // a read-only preview of its first line.
    let body_first = s.commit_body.text.lines().next().unwrap_or("").to_string();
    let body_line = if body_first.is_empty() {
        Line::from(vec![
            Span::styled("body: ".to_string(), app.theme.muted),
            Span::styled("(empty — `B` to edit)", app.theme.muted),
        ])
    } else {
        Line::from(vec![
            Span::styled("body: ".to_string(), app.theme.muted),
            Span::styled(ellipsize(&body_first, 60), app.theme.foreground),
        ])
    };
    rows.push(BodyRow::plain(body_line));
    // amend toggle (left) + primary Commit button (right), per §5.3.
    let amend_label = if s.amend { "✓ amend" } else { "amend" };
    let (amend_spans, amend_w) = button(
        amend_label,
        ButtonKind::Secondary,
        true,
        s.amend,
        &app.theme,
    );
    let (commit_spans, commit_w) =
        button("commit", ButtonKind::Primary, staged > 0, false, &app.theme);
    let mut spans: Vec<Span> = amend_spans;
    let mut hits = vec![(GitHit::AmendToggle, 0u16, amend_w)];
    let used = amend_w as usize;
    let total = used + 2 + commit_w as usize;
    if total <= width as usize {
        spans.push(Span::raw(" ".repeat(width as usize - total)));
        let cx = width - commit_w;
        spans.extend(commit_spans);
        hits.push((GitHit::CommitRun, cx, commit_w));
    }
    rows.push(BodyRow::with_hits(Line::from(spans), hits));
}

fn history_rows(app: &GitTui, width: u16, rows: &mut Vec<BodyRow>) {
    let s = app.surface();
    rows.push(header_row(app, "history"));
    rows.push(field_row(
        app,
        "filter",
        "author or subject",
        &s.filter,
        FieldFocus::HistoryFilter,
        GitHit::Field(4),
        width,
    ));
    if s.log_loading && s.log.is_empty() {
        rows.push(dim_row(app, "loading history…"));
        return;
    }
    let visible = filtered_log_indices(s);
    if visible.is_empty() {
        rows.push(dim_row(
            app,
            if s.log.is_empty() {
                "no commits"
            } else {
                "no commits match filter"
            },
        ));
        return;
    }
    for (pos, &idx) in visible.iter().enumerate() {
        let c = &s.log[idx];
        let mut row = ListRow::new(&c.subject);
        row.prefix
            .push((format!(" {} ", short_sha7(&c.sha)), app.theme.muted));
        row.metadata = c.author_name.clone();
        let composed = render_list_row(&row, width, &app.theme);
        let mut r = BodyRow::log(composed.line, pos);
        r.hits.push((GitHit::HistoryRow(pos), 0, width));
        rows.push(r);
    }
    if s.log_has_more {
        rows.push(chips_row(
            app,
            &[(GitHit::LogMore, "load more", true)],
            width,
        ));
    } else if s.log_loading {
        rows.push(dim_row(app, "loading…"));
    }
}

fn compare_rows(app: &GitTui, width: u16, mode: WidthMode, rows: &mut Vec<BodyRow>) {
    let s = app.surface();
    rows.push(header_row(app, "compare"));
    rows.push(field_row(
        app,
        "base",
        "e.g. HEAD~1 or upstream",
        &s.compare_base,
        FieldFocus::CompareBase,
        GitHit::Field(1),
        width,
    ));
    rows.push(field_row(
        app,
        "head",
        "e.g. HEAD",
        &s.compare_head,
        FieldFocus::CompareHead,
        GitHit::Field(2),
        width,
    ));
    rows.push(chips_row(
        app,
        &[(GitHit::CompareRun, "run compare", true)],
        width,
    ));
    if s.compare_loading && s.compare.is_none() {
        rows.push(dim_row(app, "comparing…"));
        return;
    }
    // tui-visual-v2 §3.1.4: `ahead n · behind n · n files · +a −d`
    // summary, then the file list in the changes row anatomy.
    let Some(c) = s.compare.clone() else {
        return;
    };
    let adds: i64 = c.stats.values().map(|(a, _)| *a).sum();
    let dels: i64 = c.stats.values().map(|(_, d)| *d).sum();
    rows.push(dim_row(
        app,
        format!(
            "{}...{} · ahead {} · behind {} · {} files · +{} −{}",
            c.base,
            c.head,
            c.ahead,
            c.behind,
            c.files.len(),
            adds,
            dels
        ),
    ));
    for (i, f) in c.files.iter().enumerate() {
        let tag = f.status.chars().next().unwrap_or('M').to_ascii_uppercase();
        let path = match &f.old_path {
            Some(old) => format!("{} -> {}", ellipsize(old, 24), f.path),
            None => f.path.clone(),
        };
        let mut row = ListRow::new(&path);
        row.prefix
            .push((format!(" {} ", tag), compare_tag_style(&f.status, &app.theme)));
        if mode.trailing_row_actions() {
            if let Some((a, d)) = c.stats.get(&f.path) {
                row.badges.push(Badge::plain(
                    &format!("+{} −{}", a, d),
                    app.theme.muted,
                    1,
                ));
            }
        }
        row.action = Some(RowAction::secondary("diff", true));
        let composed = render_list_row_with_mode(&row, width, &app.theme, mode);
        let mut hits = vec![(GitHit::CompareFile(i), 0, width)];
        if let Some((x, w)) = composed.action_rect {
            hits.push((GitHit::CompareFile(i), x, w));
        }
        rows.push(BodyRow::compare_file(composed.line, i, hits));
    }
    if c.files.is_empty() {
        rows.push(dim_row(app, "no differences"));
    }
}

fn compare_tag_style(status: &str, theme: &Theme) -> Style {
    match status.chars().next().unwrap_or('M') {
        'A' => theme.success,
        'D' => theme.error,
        'R' | 'C' => theme.info,
        _ => theme.warning,
    }
}

fn sync_rows(app: &GitTui, width: u16, rows: &mut Vec<BodyRow>) {
    let s = app.surface();
    // tui-visual-v2 §3.1.5: the branch standing lives once — compact
    // `⎇ branch ↑2 ↓1` on the context strip — so the body goes straight
    // to actions and the unpushed/branch lists. Pull is absent: the git
    // plugin contract has no pull mutation (fetch + merge only).
    rows.push(chips_row(
        app,
        &[
            (GitHit::FetchRemote, "fetch", true),
            (GitHit::PushRemote, "push", true),
        ],
        width,
    ));
    // Unpushed commits under the standing summary (honest: empty when
    // there is no upstream).
    if s.unpushed_loading && !s.unpushed_loaded {
        rows.push(dim_row(app, "loading unpushed…"));
    } else if !s.unpushed.is_empty() {
        rows.push(header_row(app, format!("unpushed ({})", s.unpushed.len())));
        for (i, c) in s.unpushed.iter().enumerate().take(8) {
            let mut row = ListRow::new(&c.subject);
            row.prefix
                .push((format!(" {} ", short_sha7(&c.sha)), app.theme.muted));
            row.metadata = c.author_name.clone();
            let composed = render_list_row(&row, width, &app.theme);
            rows.push(BodyRow::plain(composed.line));
            let _ = i;
        }
        if s.unpushed.len() > 8 {
            rows.push(dim_row(app, format!("… {} more", s.unpushed.len() - 8)));
        }
    }
    if s.branches_loading && !s.branches_loaded {
        rows.push(dim_row(app, "loading branches…"));
    } else if s.branches.is_empty() {
        rows.push(dim_row(app, "no local branches"));
    } else {
        for (i, b) in s.branches.iter().enumerate() {
            let mut row = ListRow::new(&b.name);
            row.marker = Some((
                if b.current { "● " } else { "  " }.to_string(),
                if b.current {
                    app.theme.current
                } else {
                    app.theme.muted
                },
            ));
            if b.current {
                row.primary_style = Some(app.theme.foreground.add_modifier(Modifier::BOLD));
            }
            let mut metadata = short_sha7(&b.sha);
            if let Some(upstream) = &b.upstream {
                metadata.push_str(" → ");
                metadata.push_str(upstream);
            }
            row.metadata = metadata;
            if let Some(track) = &b.track {
                row.badges
                    .push(hoxay_tui::console::Badge::plain(track, app.theme.info, 20));
            }
            if !b.current {
                row.action = Some(RowAction::secondary("switch", true));
            }
            let composed = render_list_row(&row, width, &app.theme);
            let mut hits = vec![(GitHit::BranchRow(i), 0, width)];
            if let Some((x, w)) = composed.action_rect {
                hits.push((GitHit::BranchSwitch(i), x, w));
            }
            rows.push(BodyRow::branch(composed.line, i, hits));
        }
    }
    rows.push(chips_row(
        app,
        &[(GitHit::UpstreamSet, "set upstream", true)],
        width,
    ));
}

fn status_key_hints(app: &GitTui) -> Vec<KeyHint> {
    if app.surface().field_focus != FieldFocus::None {
        return vec![
            KeyHint::new("Esc", "cancel"),
            KeyHint::new("Enter", "done"),
        ];
    }
    match app.surface().section {
        Section::Changes => vec![
            KeyHint::new("j/k", "select"),
            KeyHint::new("enter", "diff"),
            KeyHint::new("?", "help"),
            KeyHint::new("a", "actions"),
            KeyHint::new("s/u", "stage·unstage"),
            KeyHint::new("S/U", "all"),
            KeyHint::new("c", "commit"),
        ],
        Section::Commit => vec![
            KeyHint::new("i", "subject"),
            KeyHint::new("B", "body"),
            KeyHint::new("?", "help"),
            KeyHint::new("a", "actions"),
            KeyHint::new("c", "commit"),
            KeyHint::new("esc", "changes"),
        ],
        Section::History => vec![
            KeyHint::new("j/k", "select"),
            KeyHint::new("enter", "show"),
            KeyHint::new("?", "help"),
            KeyHint::new("d", "diff vs parent"),
            KeyHint::new("b", "branches"),
            KeyHint::new("/", "filter"),
        ],
        Section::Compare => vec![
            KeyHint::new("b", "base"),
            KeyHint::new("h", "head"),
            KeyHint::new("?", "help"),
            KeyHint::new("enter", "run/diff"),
            KeyHint::new("j/k", "select"),
        ],
        Section::Sync => vec![
            KeyHint::new("j/k", "select"),
            KeyHint::new("enter", "switch"),
            KeyHint::new("?", "help"),
            KeyHint::new("n", "new"),
            KeyHint::new("u", "upstream"),
            KeyHint::new("f", "fetch"),
            KeyHint::new("p", "push"),
        ],
    }
}

// ---------------------------------------------------------------------------
// Overlays — pager (expanded), prompt/confirm/select/help
// ---------------------------------------------------------------------------

/// Raised dialog surface (tui-visual-v1 §4.3): `theme.raised` fill,
/// `theme.border` boundary, `dialog_header` title row, `dialog_footer`
/// action band. Returns the dialog rect so callers can place hit
/// regions on the footer row.
fn render_dialog(
    app: &mut GitTui,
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
    // header + blank + body + blank + footer
    let h = (body_lines.len() as u16 + 4).min(body.height).max(3);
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

/// Footer row y for hit placement: last inner row of the dialog.
fn dialog_footer_row(area: Rect) -> u16 {
    area.y + area.height.saturating_sub(2)
}

fn render_overlay(app: &mut GitTui, frame: &mut ratatui::Frame, body: Rect) {
    match app.current() {
        Screen::Pager(p) => {
            // expanded element — the pager owns the whole body band so
            // no underlying row peeks at the margins.
            let p = p.clone();
            let theme = app.theme.clone();
            let area = body;
            frame.render_widget(Clear, area);
            render_pager_view(app, frame, area, &p, &theme);
        }
        Screen::Prompt(p) => {
            let p = p.clone();
            let theme = app.theme.clone();
            let draft_line = if p.draft.is_empty() {
                Line::from(vec![Span::styled(
                    format!("{}▏", p.placeholder),
                    theme.muted,
                )])
            } else {
                Line::from(vec![
                    Span::styled("  ", theme.muted),
                    Span::styled(format!("{}▏", p.draft), theme.foreground),
                ])
            };
            let area = render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Medium,
                &p.label,
                vec![draft_line],
                &[("esc", "cancel")],
                &[("enter", "submit")],
            );
            let _ = area;
        }
        Screen::Confirm(m) => {
            let m = m.clone();
            let theme = app.theme.clone();
            let mut lines = vec![Line::from(Span::styled(
                m.title.clone(),
                theme.foreground.add_modifier(Modifier::BOLD),
            ))];
            for t in &m.target_lines {
                lines.push(Line::from(Span::styled(
                    format!("  {}", sanitize_display(t)),
                    theme.foreground,
                )));
            }
            lines.push(Line::from(Span::styled(
                sanitize_display(&m.consequence),
                theme.muted,
            )));
            // Footer buttons are real `button()` spans so hit regions
            // match the rendered cells: `cancel`+`n` left, `y`+`confirm`
            // right.
            let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(2);
            let (cancel_spans, cancel_w) =
                button("cancel", ButtonKind::Secondary, true, false, &theme);
            let (yes_spans, yes_w) = button("confirm", ButtonKind::Primary, true, false, &theme);
            let left_w = cancel_w + 2; // " cancel " + " n"
            let right_w = 2 + yes_w; // "y " + " confirm "
            let gap = (inner_w as usize).saturating_sub(left_w as usize + right_w as usize);
            let mut footer: Vec<Span> = cancel_spans;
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
            let fy = dialog_footer_row(area);
            let inner = Rect::new(area.x + 1, fy, inner_w, 1);
            app.hits.push(
                GitHit::ConfirmNo.id(),
                Rect::new(inner.x, fy, left_w.min(inner_w), 1),
            );
            app.hits.push(
                GitHit::ConfirmYes.id(),
                Rect::new(inner.x + inner_w - right_w, fy, right_w, 1),
            );
            frame.render_widget(
                Paragraph::new(Line::from(footer)).style(theme.raised_high),
                inner,
            );
        }
        Screen::Select(s) => {
            let s = s.clone();
            let theme = app.theme.clone();
            let inner_w = shell::DialogWidth::Medium.cols().saturating_sub(2);
            let mut lines = Vec::new();
            for (i, item) in s.items.iter().enumerate() {
                let selected = i == s.cursor;
                let marker_style = if selected { theme.primary } else { theme.muted };
                let label_style = theme.foreground;
                let mut spans = vec![
                    Span::styled(if selected { "▌" } else { " " }, marker_style),
                    Span::raw(" ".to_string()),
                    Span::styled(item.label.clone(), label_style),
                    Span::styled(format!("  {}", item.detail), theme.muted),
                ];
                let _ = &mut spans;
                let line = Line::from(spans);
                let bg = if selected {
                    theme.selected
                } else {
                    theme.raised
                };
                lines.push(pad_row(line, inner_w, bg));
            }
            let item_count = s.items.len();
            let area = render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Medium,
                &s.title,
                lines,
                &[("j/k", "move"), ("enter", "select")],
                &[("esc", "cancel")],
            );
            // item rows sit after header + blank inside the dialog
            for i in 0..item_count {
                app.hits.push(
                    GitHit::SelectItem(i).id(),
                    Rect::new(
                        area.x + 1,
                        area.y + 3 + i as u16,
                        area.width.saturating_sub(2),
                        1,
                    ),
                );
            }
        }
        Screen::Menu(menu) => {
            let menu = menu.clone();
            let theme = app.theme.clone();
            let inner_w = shell::DialogWidth::Large.cols().saturating_sub(2);
            let mut lines: Vec<Line> = Vec::new();
            for (i, e) in menu.entries.iter().enumerate() {
                let selected = i == menu.cursor;
                let marker_style = if selected { theme.primary } else { theme.muted };
                let label_style = if e.enabled {
                    theme.foreground
                } else {
                    theme.disabled
                };
                let mut spans = vec![
                    Span::styled(if selected { "▌" } else { " " }, marker_style),
                    Span::raw(" "),
                    Span::styled(e.label.clone(), label_style),
                ];
                if !e.detail.is_empty() {
                    spans.push(Span::styled(format!("  {}", e.detail), theme.muted));
                }
                if !e.enabled {
                    if let Some(reason) = &e.reason {
                        spans.push(Span::styled(
                            format!("  — {}", sanitize_display(reason)),
                            theme.muted,
                        ));
                    }
                }
                let line = Line::from(spans);
                let bg = if selected {
                    theme.selected
                } else {
                    theme.raised
                };
                lines.push(pad_row(line, inner_w, bg));
            }
            let item_count = menu.entries.len();
            let area = render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Large,
                &menu.title,
                lines,
                &[("j/k", "move"), ("enter", "run")],
                &[("esc", "cancel")],
            );
            for i in 0..item_count {
                app.hits.push(
                    GitHit::MenuItem(i).id(),
                    Rect::new(
                        area.x + 1,
                        area.y + 3 + i as u16,
                        area.width.saturating_sub(2),
                        1,
                    ),
                );
            }
        }
        Screen::Help => {
            let lines = vec![
                Line::from("1-5 / Tab        switch section"),
                Line::from("j/k or ↑/↓       move cursor / scroll"),
                Line::from("r                refresh status + section"),
                Line::from("a                actions menu (per section)"),
                Line::from("?                this help"),
                Line::from("q / Esc          close overlay / quit at root"),
                Line::from(""),
                Line::from(Span::styled(
                    "per-section keys are shown in the status line".to_string(),
                    app.theme.muted,
                )),
            ];
            render_dialog(
                app,
                frame,
                body,
                shell::DialogWidth::Medium,
                "help",
                lines,
                &[],
                &[("esc", "close")],
            );
        }
        Screen::Surface(_) => {}
    }
}

/// Pager rendered inside the expanded rect (kept from v1 machinery,
/// re-chromed for tui-visual-v1: raised surface, readable diff rows).
fn render_pager_view(
    _app: &mut GitTui,
    frame: &mut ratatui::Frame,
    area: Rect,
    pager: &PagerScreen,
    theme: &Theme,
) {
    let inner_w = area.width.saturating_sub(2);
    let mut lines: Vec<Line> = Vec::new();
    lines.push(dialog_header(&pager.title(), "esc", theme, inner_w));
    lines.push(Line::from(""));
    if pager.loading {
        lines.push(Line::from(Span::styled("loading…", theme.muted)));
    } else if let Some(err) = &pager.error {
        lines.push(Line::from(Span::styled(
            err.title.clone(),
            theme.error.add_modifier(Modifier::BOLD),
        )));
        for l in &err.lines {
            lines.push(Line::from(Span::styled(
                sanitize_display(l),
                theme.foreground,
            )));
        }
    } else {
        let readable =
            pager.is_diff_scope_pager() || pager.is_compare_pager() || pager.is_commit_show_pager();
        if readable {
            lines.extend(diff_pager_lines(&pager.lines, theme, inner_w));
        } else {
            for l in &pager.lines {
                lines.push(paint_diff_line(l, theme));
            }
        }
        if pager.lines.is_empty() {
            lines.push(Line::from(Span::styled("(empty)", theme.muted)));
        }
    }
    lines.push(Line::from(""));
    let hint = if pager.is_diff_scope_pager() {
        "j/k scroll · PgUp/PgDn · r reload · s scope · n/p file · b back · / find"
    } else {
        "j/k scroll · PgUp/PgDn · r reload · b back"
    };
    lines.push(Line::from(Span::styled(hint, theme.muted)));
    lines.push(dialog_footer(&[], &[("esc", "close")], theme, inner_w));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(theme.border)
        .style(theme.raised);
    frame.render_widget(Clear, area);
    frame.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((pager.scroll as u16, 0)),
        area,
    );
}

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

const USAGE: &str = r#"rebuildup.git TUI — interactive git surface (contract herdr-plugins.tui/v1)

usage:
  git tui [main|forge] [--cwd <path>]   open the UI (manifest pane entrypoint)
  git tui --open                        open a UI pane for the origin target
  git tui --help                        this text

environment:
  HERDR_PLUGIN_CONTEXT_JSON   origin workspace/tab/focused pane (pinned target)
  HERDR_TUI_TARGET_PANE_ID    explicit origin pane override
  HERDR_TUI_TARGET_CWD        explicit repo cwd override
  HERDR_BIN_PATH              herdr binary for --open (default: herdr on PATH)
"#;

struct CliArgs {
    open: bool,
    cwd: Option<String>,
    help: bool,
    surface: String,
    /// Extra positionals forwarded to the forge entrypoint (e.g. `open`).
    rest: Vec<String>,
}

fn parse_tui_args(argv: &[String]) -> Result<CliArgs, String> {
    let mut out = CliArgs {
        open: false,
        cwd: None,
        help: false,
        surface: "main".to_string(),
        rest: Vec::new(),
    };
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "--open" {
            out.open = true;
        } else if arg == "--help" || arg == "-h" {
            out.help = true;
        } else if arg == "--cwd" {
            match argv.get(i + 1) {
                Some(v) if !v.starts_with('-') => {
                    out.cwd = Some(v.clone());
                    i += 1;
                }
                _ => return Err("--cwd requires a path".to_string()),
            }
        } else if let Some(v) = arg.strip_prefix("--cwd=") {
            if v.is_empty() {
                return Err("--cwd requires a path".to_string());
            }
            out.cwd = Some(v.to_string());
        } else if arg == "main" || arg == "forge" {
            out.surface = arg.clone();
        } else if arg == "open" {
            out.rest.push(arg.clone());
        } else if arg == "--" {
            // separator — ignored
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
        i += 1;
    }
    Ok(out)
}

/// `--open`: spawn `herdr plugin pane open` and return its exit status.
fn run_open(surface: &str) -> i32 {
    let context =
        tui_model::parse_plugin_context(std::env::var("HERDR_PLUGIN_CONTEXT_JSON").ok().as_deref());
    let spec = tui_model::resolve_target_spec(None);
    let entrypoint = if surface == "forge" { "forge" } else { "main" };
    let args = tui_model::build_pane_open_args(
        "rebuildup.git",
        entrypoint,
        "tab",
        context
            .as_ref()
            .and_then(|c| c.workspace_id.as_deref())
            .or(spec.workspace_id.as_deref()),
        spec.pane_id.as_deref(),
    );
    let herdr_bin = std::env::var("HERDR_BIN_PATH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "herdr".to_string());
    let result = Command::new(&herdr_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn();
    match result {
        Ok(mut child) => {
            // 30s timeout like the TS spawn timeout.
            let deadline = std::time::Instant::now() + Duration::from_millis(30_000);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => return status.code().unwrap_or(1),
                    Ok(None) => {
                        if std::time::Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            eprintln!("git-tui: herdr plugin pane open timed out");
                            return 1;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return 1,
                }
            }
        }
        Err(err) => {
            eprintln!(
                "git-tui: failed to run {herdr_bin}: {err}\n\
                 fall back to CLI: bin/git status <pane_id>"
            );
            1
        }
    }
}

/// `git tui [main|forge] [--open|--cwd DIR]` entrypoint.
pub fn run(args: &[String]) -> ! {
    let code = tui_main(args);
    std::process::exit(code);
}

fn tui_main(args: &[String]) -> i32 {
    let parsed = match parse_tui_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("git-tui: {e}");
            eprint!("{USAGE}");
            return 2;
        }
    };
    if parsed.surface == "forge" {
        if parsed.help {
            return crate::tui_forge::run_forge_tui(&["--help".to_string()]);
        }
        if parsed.open {
            return run_open(&parsed.surface);
        }
        return crate::tui_forge::run_forge_tui(&parsed.rest);
    }
    if parsed.help {
        print!("{USAGE}");
        return 0;
    }
    if parsed.open {
        return run_open(&parsed.surface);
    }

    let spec = tui_model::resolve_target_spec(parsed.cwd.as_deref());

    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        // Honest unsupported state (contract item 9): never fake a TUI
        // on a pipe. The CLI is the non-interactive path.
        eprintln!(
            "git-tui: interactive UI requires a TTY.\n\
             Use the CLI instead: git status|files|diff|log|compare|stage|commit|branch|push <pane_id>"
        );
        return 1;
    }

    let call = CallOptions::default();
    let mut tui = GitTui::new(call, spec.clone());
    tui.attach(spec);

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("git-tui: could not enable raw mode");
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
            eprintln!("git-tui: {err}");
            return 1;
        }
    };
    // NOTE: no terminal.clear() — ratatui-core's clear() queries cursor
    // position (ESC[6n) and blocks ~2s on terminals that never answer
    // DSR. EnterAlternateScreen already gives a blank screen.

    let result = (|| -> io::Result<()> {
        loop {
            // Apply finished background tasks before drawing.
            tui.poll_tasks();
            terminal.draw(|frame| render(&mut tui, frame))?;
            if event::poll(Duration::from_millis(50))? {
                match event::read()? {
                    Event::Key(key) => {
                        if key.kind == event::KeyEventKind::Press && !tui.handle_key(key) {
                            break;
                        }
                    }
                    Event::Mouse(mouse) => tui.handle_mouse(mouse),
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
            let _ = writeln!(io::stderr(), "git TUI closed");
            0
        }
        Err(err) => {
            eprintln!("git-tui: {err}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> GitTui {
        GitTui::new(CallOptions::default(), TuiTargetSpec::default())
    }

    fn hint_text(app: &GitTui) -> String {
        status_key_hints(app)
            .iter()
            .map(KeyHint::label)
            .collect::<Vec<_>>()
            .join(" · ")
    }

    #[test]
    fn changes_hint_follows_tier_model() {
        let app = test_app();
        let hint = hint_text(&app);
        // Tier 2 `a actions` and the `S/U` bulk keys are advertised;
        // stage-all is no longer bound to `a` (tui-visual-v2 §2.8).
        assert!(hint.contains("a actions"), "{hint}");
        assert!(hint.contains("S/U all"), "{hint}");
        assert!(!hint.contains("a all"), "{hint}");
    }

    #[test]
    fn compare_hint_mentions_run_and_diff() {
        let mut app = test_app();
        app.set_section(Section::Compare);
        let hint = hint_text(&app);
        assert!(hint.contains("enter run/diff"), "{hint}");
    }

    #[test]
    fn compare_rows_render_summary_and_files_without_patch() {
        let mut app = test_app();
        {
            let s = app.surface_mut();
            s.compare = Some(CompareSummary {
                base: "main".into(),
                merge_base: "abc1234".into(),
                head: "HEAD".into(),
                ahead: 2,
                behind: 1,
                files: vec![NameStatusEntry {
                    status: "M".into(),
                    path: "src/main.rs".into(),
                    old_path: None,
                }],
                stats: [("src/main.rs".to_string(), (12i64, 3i64))].into(),
            });
        }
        let mut rows = Vec::new();
        compare_rows(&app, 92, WidthMode::Wide, &mut rows);
        let texts: Vec<String> = rows
            .iter()
            .map(|r| {
                r.line
                    .spans
                    .iter()
                    .map(|s| s.content.to_string())
                    .collect::<String>()
            })
            .collect();
        let joined = texts.join("\n");
        assert!(joined.contains("ahead 2 · behind 1"), "{joined}");
        assert!(joined.contains("src/main.rs"), "{joined}");
        assert!(joined.contains("+12 −3"), "{joined}");
        // Raw patch material never renders in the compare body.
        assert!(!joined.contains("diff --git"), "{joined}");
    }

    #[test]
    fn changes_rows_use_single_trailing_action() {
        let mut app = test_app();
        {
            let s = app.surface_mut();
            s.files = vec![FileChange {
                path: "src/main.rs".into(),
                old_path: None,
                index: " M".into(),
                worktree: "M ".into(),
                kind: FileChangeKind::Modified,
                staged: false,
                unstaged: true,
                binary: Some(false),
                adds: Some(1),
                dels: Some(1),
            }];
            s.files_loaded = true;
        }
        let mut rows = Vec::new();
        changes_rows(&app, 92, WidthMode::Wide, false, &mut rows);
        let file_rows = rows.iter().filter(|r| r.file_idx.is_some()).count();
        assert_eq!(file_rows, 1);
        for r in &rows {
            let action_hits = r
                .hits
                .iter()
                .filter(|(h, _, _)| matches!(h, GitHit::FileAction(_, _)))
                .count();
            assert!(action_hits <= 1, "at most one trailing action per row");
        }
    }

    // --- tui-visual-v2 styled-cell fixtures (contract §4) -----------------

    fn render_buffer(app: &mut GitTui, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let backend = ratatui::backend::TestBackend::new(w, h);
        let mut terminal = ratatui::Terminal::new(backend).expect("terminal");
        terminal.draw(|f| render(app, f)).expect("draw");
        terminal.backend().buffer().clone()
    }

    fn fixture_file(path: &str, staged: bool, unstaged: bool, adds: i64, dels: i64) -> FileChange {
        FileChange {
            path: path.into(),
            old_path: None,
            index: if staged { "M ".into() } else { " M".into() },
            worktree: if unstaged { "M ".into() } else { " ".into() },
            kind: FileChangeKind::Modified,
            staged,
            unstaged,
            binary: Some(false),
            adds: Some(adds),
            dels: Some(dels),
        }
    }

    /// Changes console with two files across two groups and a finished
    /// diff preview for the selected (first) file.
    fn changes_fixture() -> GitTui {
        let mut app = test_app();
        {
            let s = app.surface_mut();
            s.files = vec![
                fixture_file("src/auth/session.ts", true, false, 12, 3),
                fixture_file("src/ui/dialog.tsx", false, true, 4, 4),
            ];
            s.files_loaded = true;
            let key = preview_key(&s.files[0]);
            s.preview_key = Some(key);
            s.preview_lines = vec![
                "diff --git a/src/auth/session.ts b/src/auth/session.ts".to_string(),
                "@@ -10,2 +10,3 @@".to_string(),
                " ctx".to_string(),
                "-old".to_string(),
                "+new".to_string(),
            ];
        }
        app
    }

    #[test]
    fn changes_wide_shows_master_detail_with_aligned_counts() {
        use hoxay_tui::testkit::{find_text, row_text};
        let mut app = changes_fixture();
        let buf = render_buffer(&mut app, 120, 30);

        // Master pane: grouped list with real counts and the bulk
        // action attached to its group header row.
        let (_, gy) = find_text(&buf, "staged (1)").expect("staged group header");
        let header_row = row_text(&buf, gy, 0, 120);
        assert!(header_row.contains("unstage all"), "{header_row}");
        assert!(find_text(&buf, "src/auth/session.ts").is_some());
        assert!(find_text(&buf, "unstaged (1)").is_some());

        // Aligned +/- counts ride the right cluster of the list pane
        // (list pane is ~45% of 120 cols, so x must sit well right of
        // the path text but left of the detail pane).
        let (bx, by) = find_text(&buf, "+12 −3").expect("diffstat badge");
        assert!(bx > 30 && bx < 60, "diffstat x={bx} not in list pane");
        // Master/detail suppresses the per-row `diff` button — the
        // detail pane already shows the diff (#597 action-wall fix).
        // The bare word still appears in the detail pane title.
        let list_row = row_text(&buf, by, 0, 55);
        assert!(!list_row.contains("diff"), "{list_row}");

        // Detail pane: selected file's diff preview on the right,
        // behind a >=2-cell gutter (#597).
        let (px, py) = find_text(&buf, "diff — src/auth/session.ts").expect("preview title");
        assert!(px >= 56, "preview title x={px} should be in detail pane");
        let gutter = row_text(&buf, py, 54, 2);
        assert!(gutter.trim().is_empty(), "list/detail gutter not blank: {gutter:?}");
        let (ax, _ay) = find_text(&buf, "+new").expect("added diff line");
        assert!(ax >= 55, "added line x={ax} should be in detail pane");
    }

    #[test]
    fn changes_standard_is_single_column_with_counts() {
        use hoxay_tui::testkit::find_text;
        let mut app = changes_fixture();
        let buf = render_buffer(&mut app, 60, 24);
        assert!(find_text(&buf, "+12 −3").is_some());
        assert!(find_text(&buf, "src/auth/session.ts").is_some());
        // No detail pane below the wide breakpoint.
        assert!(find_text(&buf, "diff — src/auth/session.ts").is_none());
    }

    #[test]
    fn changes_narrow_drops_diffstat_and_row_action() {
        use hoxay_tui::testkit::{find_text, row_text};
        let mut app = changes_fixture();
        let buf = render_buffer(&mut app, 44, 20);
        // Title/path survives; diffstat and the trailing `diff` button
        // shed at narrow width (Enter still diffs).
        let (px, py) = find_text(&buf, "src/auth/session.ts").expect("path row");
        let row = row_text(&buf, py, 0, 44);
        assert!(!row.contains("+12"), "{row}");
        assert!(!row.contains("diff"), "{row}");
        let _ = px;
    }

    #[test]
    fn changes_92_is_the_master_detail_boundary() {
        use hoxay_tui::testkit::find_text;
        let mut app = changes_fixture();
        let buf = render_buffer(&mut app, 92, 24);
        assert!(find_text(&buf, "diff — src/auth/session.ts").is_some());
        assert!(find_text(&buf, "staged (1)").is_some());
    }

    #[test]
    fn footer_is_structured_and_complete_at_split_widths() {
        use hoxay_tui::testkit::row_text;
        for (width, expected) in [(40u16, "? help"), (48, "a actions"), (60, "a actions"), (92, "S/U all")] {
            let mut app = changes_fixture();
            let buf = render_buffer(&mut app, width, 24);
            let footer = row_text(&buf, 23, 0, width);
            assert!(footer.contains("? help"), "w{width}: {footer}");
            assert!(footer.contains(expected), "w{width}: {footer}");
            assert!(!footer.contains("Git"), "identity belongs to context strip: {footer}");
        }
    }

    #[test]
    fn hunk_range_parses_starts() {
        assert_eq!(parse_hunk_range("@@ -18,7 +18,9 @@ fn foo"), Some((18, 18)));
        assert_eq!(parse_hunk_range("@@ -1 +1 @@"), Some((1, 1)));
        assert_eq!(parse_hunk_range("not a hunk"), None);
    }

    #[test]
    fn classify_suppresses_raw_headers_only_before_hunk() {
        assert_eq!(
            classify_diff_row("diff --git a/x b/x", false),
            DiffRow::RawHeader
        );
        assert_eq!(classify_diff_row("--- a/x", false), DiffRow::RawHeader);
        // after a hunk, `--- ` can be removed content starting with `-- `
        assert_eq!(classify_diff_row("--- a/x", true), DiffRow::Del);
        assert_eq!(classify_diff_row("+++ b/x", true), DiffRow::Add);
        assert_eq!(
            classify_diff_row("index abc..def 100644", true),
            DiffRow::RawHeader
        );
        assert_eq!(classify_diff_row("@@ -1 +1 @@", false), DiffRow::Hunk);
        assert_eq!(classify_diff_row("+added", false), DiffRow::Add);
        assert_eq!(classify_diff_row(" ctx", false), DiffRow::Context);
    }

    #[test]
    fn diff_pager_lines_hide_headers_and_number_rows() {
        let theme = Theme::dark();
        let raw = vec![
            "diff --git a/f.rs b/f.rs".to_string(),
            "index 111..222 100644".to_string(),
            "--- a/f.rs".to_string(),
            "+++ b/f.rs".to_string(),
            "@@ -10,3 +10,4 @@".to_string(),
            " ctx".to_string(),
            "-old".to_string(),
            "+new".to_string(),
            "+newer".to_string(),
        ];
        let lines = diff_pager_lines(&raw, &theme, 40);
        // 1 hunk + 4 content rows; raw headers suppressed
        assert_eq!(lines.len(), 5);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.to_string()))
            .collect();
        assert!(!text.contains("diff --git"));
        assert!(!text.contains("index 111"));
        // gutter shows new-file numbers for +/context, old for -
        assert!(text.contains("  10  ctx"));
        assert!(text.contains("  11 -old"));
        assert!(text.contains("  11 +new"));
        assert!(text.contains("  12 +newer"));
    }
}
