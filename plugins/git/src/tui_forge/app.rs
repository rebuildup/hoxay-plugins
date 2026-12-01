//! Forge TUI controller + rendering + entry (#312 split).
//! Child of `tui_forge`: sees all parent-private items via `use super::*`.

use super::*;

// ===========================================================================
// ForgeTui controller
// ===========================================================================

struct ForgeTui {
    target_label: String,
    capability: Option<Value>,
    forge: ForgeTarget,
    status_left: String,
    stack: Vec<FScreen>,
    tasks: Vec<BgTask>,
    next_screen_id: u64,
    flow: Option<Flow>,
    /// Set when the top modal belongs to the active flow.
    modal_for_flow: bool,
    /// Global prompt awaiting resolution (p = pane id, o = repo override).
    global_prompt: Option<GlobalPrompt>,
    /// Issue label-filter prompt pending (not a flow, not global p/o).
    pending_label_prompt: bool,
    /// Panel focus on `List`/`Home` base views (tui-surfaces/v1 §4).
    focus: Focus,
    /// Scroll offset of the `context` panel content.
    context_scroll: usize,
    /// Narrow-width mode: whether the context `sheet` is open.
    context_sheet: bool,
    /// Panel geometry of the last rendered frame (mouse hit-testing).
    panels: Option<PanelRects>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobalPrompt {
    PaneId,
    RepoOverride,
}

impl ForgeTui {
    fn new(pinned: ForgePinned) -> Self {
        let target_label = format_target_label(&pinned);
        let forge = ForgeTarget {
            pane_id: pinned.origin_pane_id.clone(),
            repo_override: None,
        };
        ForgeTui {
            target_label: target_label.clone(),
            capability: None,
            forge,
            status_left: "Git Forge".to_string(),
            stack: vec![FScreen::Home { cursor: 0 }],
            tasks: Vec::new(),
            next_screen_id: 1,
            flow: None,
            modal_for_flow: false,
            global_prompt: None,
            pending_label_prompt: false,
            focus: Focus::List,
            context_scroll: 0,
            context_sheet: false,
            panels: None,
        }
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_screen_id;
        self.next_screen_id += 1;
        id
    }

    fn current(&self) -> &FScreen {
        self.stack.last().expect("stack never empty")
    }

    fn current_mut(&mut self) -> &mut FScreen {
        self.stack.last_mut().expect("stack never empty")
    }

    fn push(&mut self, screen: FScreen) {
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
        self.focus = Focus::List;
        self.context_scroll = 0;
        self.context_sheet = false;
    }

    /// Modal overlays float above the base view; `Home`/`List` render
    /// `primary`+`context` panels and `Detail` renders `expanded`
    /// (tui-surfaces/v1 §2–§3).
    fn is_overlay(screen: &FScreen) -> bool {
        matches!(
            screen,
            FScreen::Prompt(_) | FScreen::Confirm(_) | FScreen::Select(_)
        )
    }

    /// Stack position of the view rendered under any modal overlay.
    fn base_pos(&self) -> usize {
        self.stack
            .iter()
            .rposition(|s| !Self::is_overlay(s))
            .unwrap_or(0)
    }

    fn at_root(&self) -> bool {
        self.stack.len() == 1
    }

    fn set_status(&mut self, left: impl Into<String>) {
        self.status_left = left.into();
    }

    // --- load args (computed per-screen so reloads hit the right target) ------

    fn load_args_for(&self, screen_id: u64, kind: LoadKind) -> Option<Vec<String>> {
        // Find the owning screen for its filters/number.
        let screen = self.stack.iter().find(|s| s.id() == Some(screen_id));
        match kind {
            LoadKind::PrList => {
                let state = screen
                    .and_then(|s| match s {
                        FScreen::List(l) if l.kind == ListKind::Prs => Some(l.state.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "open".to_string());
                forge_args(
                    &self.forge,
                    "pr",
                    "list",
                    &[],
                    &["--state".into(), state, "--limit".into(), "50".into()],
                )
            }
            LoadKind::IssueList => {
                let (state, label_filter) = screen
                    .and_then(|s| match s {
                        FScreen::List(l) if l.kind == ListKind::Issues => {
                            Some((l.state.clone(), l.label_filter.clone()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| ("open".to_string(), String::new()));
                let mut flags = vec!["--state".into(), state, "--limit".into(), "50".into()];
                for label in split_csv(&label_filter) {
                    flags.push("--label".into());
                    flags.push(label);
                }
                forge_args(&self.forge, "issue", "list", &[], &flags)
            }
            LoadKind::PrStatus => forge_args(&self.forge, "pr", "status", &[], &[]),
            LoadKind::PrDetail | LoadKind::IssueDetail => {
                let number = screen.and_then(|s| match s {
                    FScreen::Detail(d) => Some(d.number),
                    _ => None,
                })?;
                let (family, action) = if kind == LoadKind::PrDetail {
                    ("pr", "view")
                } else {
                    ("issue", "view")
                };
                forge_args(&self.forge, family, action, &[number.to_string()], &[])
            }
            LoadKind::PrComments => {
                let number = screen.and_then(|s| match s {
                    FScreen::List(l) if l.kind == ListKind::Comments => l.pr_number,
                    _ => None,
                })?;
                forge_args(&self.forge, "pr", "comments", &[number.to_string()], &[])
            }
            LoadKind::PrLogsRuns => {
                let number = screen.and_then(|s| match s {
                    FScreen::List(l) if l.kind == ListKind::Logs => l.pr_number,
                    _ => None,
                })?;
                forge_args(&self.forge, "pr", "logs", &[number.to_string()], &[])
            }
            LoadKind::PrLogsJobs => {
                let (number, run) = screen.and_then(|s| match s {
                    FScreen::List(l) if l.kind == ListKind::Logs => {
                        Some((l.pr_number?, l.current_run_id.clone()?))
                    }
                    _ => None,
                })?;
                forge_args(
                    &self.forge,
                    "pr",
                    "logs",
                    &[number.to_string()],
                    &["--run".into(), run],
                )
            }
        }
    }

    // --- background tasks ---------------------------------------------------------

    fn spawn_load(&mut self, screen_id: u64, kind: LoadKind, label: &str) {
        let Some(args) = self.load_args_for(screen_id, kind) else {
            return;
        };
        self.spawn_task(BgKind::Load, label, move || BgResult::Load {
            screen_id,
            kind,
            result: run_domain(&args, OP_TIMEOUT_MS),
        });
    }

    fn spawn_task<F>(&mut self, kind: BgKind, label: &str, f: F)
    where
        F: FnOnce() -> BgResult + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<BgResult>();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        let _ = kind;
        self.tasks.push(BgTask {
            label: label.to_string(),
            rx,
        });
    }

    fn poll_tasks(&mut self) -> bool {
        let mut i = 0;
        let mut any_running = false;
        while i < self.tasks.len() {
            match self.tasks[i].rx.try_recv() {
                Ok(result) => {
                    let _task = self.tasks.remove(i);
                    self.apply_task_result(result);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    any_running = true;
                    i += 1;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.tasks.remove(i);
                }
            }
        }
        any_running
    }

    fn busy_label(&self) -> Option<String> {
        self.tasks.last().map(|t| t.label.clone())
    }

    fn apply_task_result(&mut self, result: BgResult) {
        match result {
            BgResult::Load {
                screen_id,
                kind,
                result,
            } => self.apply_load_result(screen_id, kind, result),
            BgResult::Payload { tag, result } => self.apply_payload_result(tag, result),
            BgResult::FlowCli { result } => self.apply_flow_cli_result(result),
        }
    }

    fn apply_load_result(
        &mut self,
        screen_id: u64,
        kind: LoadKind,
        result: Result<Value, CliError>,
    ) {
        let pos = self.stack.iter().rposition(|s| s.id() == Some(screen_id));
        let Some(pos) = pos else { return };
        match result {
            Ok(payload) => match &mut self.stack[pos] {
                FScreen::List(list) => apply_list_payload(list, kind, &payload),
                FScreen::Detail(detail) => apply_detail_payload(detail, kind, &payload),
                _ => {}
            },
            Err(err) => {
                let err_pair = (Some(err.kind.clone()), err.message.clone());
                match &mut self.stack[pos] {
                    FScreen::List(list) => {
                        list.phase = LoadPhase::Error;
                        list.error = Some(err_pair);
                    }
                    FScreen::Detail(d) => {
                        d.phase = DetailPhase::Error;
                        d.error = Some(err_pair);
                    }
                    _ => {}
                }
            }
        }
    }

    fn apply_payload_result(&mut self, tag: PayloadTag, result: Result<Value, CliError>) {
        match result {
            Ok(payload) => {
                // Head-sha feed: update the owning PR detail, no pushed view.
                if let PayloadTag::HeadSha(_) = tag {
                    if let Some(sha) = head_sha_of(&payload) {
                        self.apply_head_sha(sha);
                    }
                    return;
                }
                let (title, lines) = match tag {
                    PayloadTag::Reviews(n) => (
                        format!("pr #{n} — reviews"),
                        format_pr_reviews_payload(&payload),
                    ),
                    PayloadTag::Checks(n) => (
                        format!("pr #{n} — checks"),
                        format_pr_checks_payload(&payload),
                    ),
                    PayloadTag::JobLog(job) => (
                        format!("job #{job} log"),
                        format_pr_job_log_payload(&payload),
                    ),
                    PayloadTag::HeadSha(_) => unreachable!(),
                };
                let id = self.next_id();
                self.push(FScreen::Detail(FDetailScreen {
                    id,
                    title,
                    lines,
                    phase: DetailPhase::Ready,
                    error: None,
                    scroll: 0,
                    footer: "esc — back".to_string(),
                    opened_updated_at: None,
                    opened_head_sha: None,
                    number: 0,
                    is_issue: false,
                    load_kind: None,
                    pr_snapshot: None,
                    issue_snapshot: None,
                }));
            }
            Err(err) => {
                if matches!(tag, PayloadTag::HeadSha(_)) {
                    // Head-sha feed failure: mutations will revalidate anyway.
                    return;
                }
                let title = match &tag {
                    PayloadTag::Reviews(n) | PayloadTag::HeadSha(n) => {
                        format!("pr #{n} — reviews")
                    }
                    PayloadTag::Checks(n) => format!("pr #{n} — checks"),
                    PayloadTag::JobLog(job) => format!("job {job} log"),
                };
                let lines = forge_error_lines(Some(&err.kind), &err.message);
                let id = self.next_id();
                self.push(FScreen::Detail(FDetailScreen {
                    id,
                    title,
                    lines,
                    phase: DetailPhase::Error,
                    error: Some((Some(err.kind), err.message)),
                    scroll: 0,
                    footer: "esc — back".to_string(),
                    opened_updated_at: None,
                    opened_head_sha: None,
                    number: 0,
                    is_issue: false,
                    load_kind: None,
                    pr_snapshot: None,
                    issue_snapshot: None,
                }));
            }
        }
    }

    /// Store a fresh head sha on the topmost actionable PR detail.
    fn apply_head_sha(&mut self, sha: String) {
        for s in self.stack.iter_mut().rev() {
            if let FScreen::Detail(d) = s {
                if !d.is_issue && d.load_kind == Some(LoadKind::PrDetail) {
                    d.opened_head_sha = Some(sha.clone());
                    if d.phase == DetailPhase::Ready {
                        let line = format!("head sha (expect-head): {sha}");
                        if let Some(pos) = d.lines.iter().position(|l| l.starts_with("head sha")) {
                            d.lines[pos] = line;
                        } else {
                            d.lines.push(line);
                        }
                    }
                    return;
                }
            }
        }
    }

    /// Route a finished flow CLI result into the active flow.
    fn apply_flow_cli_result(&mut self, result: Result<Value, CliError>) {
        let forge = self.forge.clone();
        let label = self.target_label.clone();
        let actions = match self.flow.as_mut() {
            Some(Flow::PrMut(f)) => pr_mut_on_cli(f, result, &forge, &label),
            Some(Flow::IssueMut(f)) => issue_mut_on_cli(f, result, &forge, &label),
            Some(Flow::PrCreate(f)) => pr_create_on_cli(f, result),
            Some(Flow::IssueCreate(f)) => issue_create_on_cli(f, result),
            None => return,
        };
        for a in actions {
            self.apply_flow_action(a);
        }
    }

    /// Route a resolved modal into the active flow (or global handlers).
    fn route_modal_result(&mut self, result: ModalResult) {
        if self.modal_for_flow {
            let forge = self.forge.clone();
            let label = self.target_label.clone();
            let actions = match self.flow.as_mut() {
                Some(Flow::PrMut(f)) => pr_mut_on_modal(f, result, &forge, &label),
                Some(Flow::IssueMut(f)) => issue_mut_on_modal(f, result, &forge, &label),
                Some(Flow::PrCreate(f)) => pr_create_on_modal(f, result, &forge, &label),
                Some(Flow::IssueCreate(f)) => issue_create_on_modal(f, result, &forge, &label),
                None => Vec::new(),
            };
            self.modal_for_flow = false;
            for a in actions {
                self.apply_flow_action(a);
            }
            return;
        }
        if self.pending_label_prompt {
            self.pending_label_prompt = false;
            if let ModalResult::Text(Some(text)) = result {
                self.apply_label_filter(text);
            }
            return;
        }
        if self.global_prompt.is_some() {
            let which = self.global_prompt.take();
            if let (Some(w), ModalResult::Text(text)) = (which, result) {
                self.apply_global_prompt(w, text);
            }
        }
    }

    fn apply_flow_action(&mut self, action: FlowAction) {
        match action {
            FlowAction::PushPrompt { label, initial } => {
                self.modal_for_flow = true;
                self.push(FScreen::Prompt(FPromptScreen {
                    label,
                    draft: initial,
                }));
            }
            FlowAction::PushConfirm(spec) => {
                self.modal_for_flow = true;
                self.push(FScreen::Confirm(FConfirmScreen {
                    title: spec.title,
                    target: spec.target,
                    consequence: spec.consequence,
                    confirm_label: spec.confirm_label,
                    cancel_label: spec.cancel_label,
                    danger: spec.danger,
                }));
            }
            FlowAction::PushSelect(spec) => {
                self.modal_for_flow = true;
                self.push(FScreen::Select(FSelectScreen {
                    title: spec.title,
                    items: spec.items,
                    cursor: 0,
                }));
            }
            FlowAction::RunCli {
                label,
                args,
                timeout_ms,
            } => {
                self.spawn_task(BgKind::FlowCli, &label, move || BgResult::FlowCli {
                    result: run_domain(&args, timeout_ms),
                });
            }
            FlowAction::SetStatus(s) => self.set_status(s),
            FlowAction::ReloadOwner { screen_id } => self.reload_owner_screen(screen_id),
            FlowAction::ReloadLists => self.reload_lists(),
            FlowAction::OpenPr(n) => self.open_pr_detail(n),
            FlowAction::OpenIssue(n) => self.open_issue_detail(n),
            FlowAction::ClearFlow => {
                self.flow = None;
                self.modal_for_flow = false;
            }
        }
    }

    /// Begin a flow: install it and drive the first step.
    fn start_flow(&mut self, flow: Flow) {
        self.flow = Some(flow);
        self.drive_flow();
    }

    fn drive_flow(&mut self) {
        let forge = self.forge.clone();
        let label = self.target_label.clone();
        let actions = match self.flow.as_mut() {
            Some(Flow::PrMut(f)) => pr_mut_advance(f, &forge, &label),
            Some(Flow::IssueMut(f)) => issue_mut_advance(f, &forge, &label),
            Some(Flow::PrCreate(f)) => pr_create_advance(f, &forge, &label),
            Some(Flow::IssueCreate(f)) => issue_create_advance(f, &forge, &label),
            None => return,
        };
        for a in actions {
            self.apply_flow_action(a);
        }
    }

    /// Re-run the load for whatever screen owns the active flow.
    fn reload_owner_screen(&mut self, screen_id: u64) {
        let found = self.stack.iter().find_map(|s| match s {
            FScreen::Detail(d) if d.id == screen_id => Some((
                screen_id,
                d.load_kind,
                if d.is_issue { "issue view" } else { "pr view" },
            )),
            FScreen::List(l) if l.id == screen_id => {
                let kind = match l.kind {
                    ListKind::Comments => Some(LoadKind::PrComments),
                    ListKind::Logs => Some(if l.log_mode == LogMode::Jobs {
                        LoadKind::PrLogsJobs
                    } else {
                        LoadKind::PrLogsRuns
                    }),
                    _ => None,
                };
                kind.map(|k| (screen_id, Some(k), "refresh"))
            }
            _ => None,
        });
        if let Some((id, Some(k), label)) = found {
            // Mark loading first.
            for s in self.stack.iter_mut() {
                if s.id() == Some(id) {
                    match s {
                        FScreen::Detail(d) => d.phase = DetailPhase::Loading,
                        FScreen::List(l) => l.phase = LoadPhase::Loading,
                        _ => {}
                    }
                }
            }
            self.spawn_load(id, k, label);
        }
    }

    fn reload_lists(&mut self) {
        let ids: Vec<(u64, LoadKind)> = self
            .stack
            .iter()
            .filter_map(|s| match s {
                FScreen::List(l) => {
                    let kind = match l.kind {
                        ListKind::Prs => LoadKind::PrList,
                        ListKind::Issues => LoadKind::IssueList,
                        ListKind::Comments => LoadKind::PrComments,
                        ListKind::Logs => {
                            if l.log_mode == LogMode::Jobs {
                                LoadKind::PrLogsJobs
                            } else {
                                LoadKind::PrLogsRuns
                            }
                        }
                    };
                    Some((l.id, kind))
                }
                _ => None,
            })
            .collect();
        for (id, kind) in ids {
            if let FScreen::List(l) = self
                .stack
                .iter_mut()
                .find(|s| s.id() == Some(id))
                .expect("list")
            {
                l.phase = LoadPhase::Loading;
            }
            self.spawn_load(id, kind, "refresh");
        }
    }

    // ===========================================================================
    // View navigation
    // ===========================================================================

    fn open_pr_list(&mut self) {
        let id = self.next_id();
        self.push(FScreen::List(FListScreen {
            id,
            kind: ListKind::Prs,
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            phase: LoadPhase::Loading,
            error: None,
            state: "open".to_string(),
            label_filter: String::new(),
            log_mode: LogMode::Runs,
            current_run_id: None,
            pr_number: None,
            opened_updated_at: None,
            opened_head_sha: None,
        }));
        self.spawn_load(id, LoadKind::PrList, "pr list");
    }

    fn open_issue_list(&mut self) {
        let id = self.next_id();
        self.push(FScreen::List(FListScreen {
            id,
            kind: ListKind::Issues,
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            phase: LoadPhase::Loading,
            error: None,
            state: "open".to_string(),
            label_filter: String::new(),
            log_mode: LogMode::Runs,
            current_run_id: None,
            pr_number: None,
            opened_updated_at: None,
            opened_head_sha: None,
        }));
        self.spawn_load(id, LoadKind::IssueList, "issue list");
    }

    fn open_pr_status(&mut self) {
        let id = self.next_id();
        self.push(FScreen::Detail(FDetailScreen {
            id,
            title: "pr status".to_string(),
            lines: vec!["loading…".to_string()],
            phase: DetailPhase::Loading,
            error: None,
            scroll: 0,
            footer: "R — refresh · esc — back".to_string(),
            opened_updated_at: None,
            opened_head_sha: None,
            number: 0,
            is_issue: false,
            load_kind: Some(LoadKind::PrStatus),
            pr_snapshot: None,
            issue_snapshot: None,
        }));
        self.spawn_load(id, LoadKind::PrStatus, "pr status");
    }

    fn open_pr_detail(&mut self, number: i64) {
        let id = self.next_id();
        self.push(FScreen::Detail(FDetailScreen {
            id,
            title: format!("pr #{number}"),
            lines: vec!["loading…".to_string()],
            phase: DetailPhase::Loading,
            error: None,
            scroll: 0,
            footer: "c comments · v reviews · t checks · l logs · m comment · r review · e reviewers · g merge · u url · R refresh".to_string(),
            opened_updated_at: None,
            opened_head_sha: None,
            number,
            is_issue: false,
            load_kind: Some(LoadKind::PrDetail),
            pr_snapshot: None,
            issue_snapshot: None,
        }));
        self.spawn_load(id, LoadKind::PrDetail, "pr view");
        // `pr reviews` feeds head.sha freshness (no pushed view).
        if let Some(args) = forge_args(&self.forge, "pr", "reviews", &[number.to_string()], &[]) {
            self.spawn_task(BgKind::Payload, "pr reviews", move || BgResult::Payload {
                tag: PayloadTag::HeadSha(number),
                result: run_domain(&args, OP_TIMEOUT_MS),
            });
        }
    }

    fn open_issue_detail(&mut self, number: i64) {
        let id = self.next_id();
        self.push(FScreen::Detail(FDetailScreen {
            id,
            title: format!("issue #{number}"),
            lines: vec!["loading…".to_string()],
            phase: DetailPhase::Loading,
            error: None,
            scroll: 0,
            footer: "c comment · e edit · x close/reopen · u url · R refresh".to_string(),
            opened_updated_at: None,
            opened_head_sha: None,
            number,
            is_issue: true,
            load_kind: Some(LoadKind::IssueDetail),
            pr_snapshot: None,
            issue_snapshot: None,
        }));
        self.spawn_load(id, LoadKind::IssueDetail, "issue view");
    }

    fn open_pr_comments(
        &mut self,
        number: i64,
        opened_updated_at: Option<String>,
        opened_head_sha: Option<String>,
    ) {
        let id = self.next_id();
        self.push(FScreen::List(FListScreen {
            id,
            kind: ListKind::Comments,
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            phase: LoadPhase::Loading,
            error: None,
            state: String::new(),
            label_filter: String::new(),
            log_mode: LogMode::Runs,
            current_run_id: None,
            pr_number: Some(number),
            opened_updated_at,
            opened_head_sha,
        }));
        self.spawn_load(id, LoadKind::PrComments, "pr comments");
    }

    fn open_pr_logs(&mut self, number: i64) {
        let id = self.next_id();
        self.push(FScreen::List(FListScreen {
            id,
            kind: ListKind::Logs,
            items: Vec::new(),
            cursor: 0,
            scroll_top: 0,
            filter_active: false,
            filter_draft: String::new(),
            committed_filter: String::new(),
            phase: LoadPhase::Loading,
            error: None,
            state: String::new(),
            label_filter: String::new(),
            log_mode: LogMode::Runs,
            current_run_id: None,
            pr_number: Some(number),
            opened_updated_at: None,
            opened_head_sha: None,
        }));
        self.spawn_load(id, LoadKind::PrLogsRuns, "pr logs (runs)");
    }

    // ===========================================================================
    // Payload application (load results → screen state)
    // ===========================================================================

    // ===========================================================================
    // Flow starters (called from key handling)
    // ===========================================================================

    fn gate(&mut self, command: &str) -> bool {
        let (allowed, reason) = mutation_allowed(self.capability.as_ref(), command);
        if !allowed {
            self.set_status(format!(
                "mutations disabled: {}",
                reason.unwrap_or_else(|| command.to_string())
            ));
            return false;
        }
        true
    }

    fn detail_snapshot(&self, owner_id: u64) -> Option<(Value, bool)> {
        for s in self.stack.iter() {
            if let FScreen::Detail(d) = s {
                if d.id == owner_id {
                    let snap = if d.is_issue {
                        d.issue_snapshot.clone()
                    } else {
                        d.pr_snapshot.clone()
                    };
                    return snap.map(|v| (v, d.is_issue));
                }
            }
        }
        None
    }

    fn detail_freshness(&self, owner_id: u64) -> (Option<String>, Option<String>) {
        for s in self.stack.iter() {
            if let FScreen::Detail(d) = s {
                if d.id == owner_id {
                    return (d.opened_updated_at.clone(), d.opened_head_sha.clone());
                }
            }
        }
        (None, None)
    }

    fn detail_pr_meta(&self, owner_id: u64) -> (String, String, bool, String, String) {
        if let Some((pr, false)) = self.detail_snapshot(owner_id) {
            return (
                fmt(pr.get("title")),
                fmt(pr.get("state")),
                bool_at(&pr, "isDraft") || bool_at(&pr, "is_draft"),
                fmt(pr
                    .get("mergeStateStatus")
                    .or_else(|| pr.get("merge_state_status"))),
                fmt(pr
                    .get("reviewDecision")
                    .or_else(|| pr.get("review_decision"))),
            );
        }
        (
            String::new(),
            String::new(),
            false,
            String::new(),
            String::new(),
        )
    }

    fn start_pr_mut(
        &mut self,
        number: i64,
        spec: PrMutSpec,
        owner_id: u64,
        merge_mode_preset: Option<String>,
    ) {
        let (opened_updated_at, opened_head_sha) = self.detail_freshness(owner_id);
        let (pr_title, pr_state, pr_is_draft, pr_merge_state, pr_review_decision) =
            self.detail_pr_meta(owner_id);
        let is_merge = merge_mode_preset.is_some();
        let steps = if is_merge {
            // Merge flow: mode select first (spec built after).
            vec![InputStep::Select {
                key: "mode",
                spec: SelectSpec {
                    title: "Merge method".to_string(),
                    items: vec![
                        SelectOpt {
                            label: "Squash merge".to_string(),
                            detail: "merge now with squash method".to_string(),
                            value: "squash".to_string(),
                        },
                        SelectOpt {
                            label: "Merge commit".to_string(),
                            detail: "merge now with a merge commit".to_string(),
                            value: "merge".to_string(),
                        },
                        SelectOpt {
                            label: "Rebase merge".to_string(),
                            detail: "merge now with rebase method".to_string(),
                            value: "rebase".to_string(),
                        },
                        SelectOpt {
                            label: "Merge (repo default)".to_string(),
                            detail: "merge now, GitHub default method".to_string(),
                            value: "default".to_string(),
                        },
                        SelectOpt {
                            label: "Enable auto-merge".to_string(),
                            detail: "arm GitHub auto-merge (method required)".to_string(),
                            value: "auto".to_string(),
                        },
                        SelectOpt {
                            label: "Disable auto-merge".to_string(),
                            detail: "disarm GitHub auto-merge".to_string(),
                            value: "disable-auto".to_string(),
                        },
                    ],
                },
            }]
        } else {
            spec.input_steps()
        };
        let inputs = BTreeMap::new();
        self.start_flow(Flow::PrMut(Box::new(PrMutFlow {
            number,
            inputs,
            steps,
            step_idx: 0,
            spec: if is_merge {
                Some(PrMutSpec::Merge {
                    mode: "__pending__".to_string(),
                })
            } else {
                Some(spec)
            },
            stage: PrMutStage::Inputs,
            opened_updated_at,
            opened_head_sha,
            fresh_reviews: None,
            fresh_head_sha: None,
            fresh_updated_at: None,
            pr_title,
            pr_state,
            pr_is_draft,
            pr_merge_state,
            pr_review_decision,
            owner_screen_id: Some(owner_id),
            pending_confirm: None,
        })));
    }

    fn start_pr_comment_flow(&mut self, number: i64, owner_id: u64) {
        if !self.gate("pr") {
            return;
        }
        self.start_pr_mut(
            number,
            PrMutSpec::Comment {
                body: String::new(),
            },
            owner_id,
            None,
        );
    }

    fn start_pr_review_flow(&mut self, number: i64, owner_id: u64) {
        if !self.gate("pr") {
            return;
        }
        self.start_pr_mut(
            number,
            PrMutSpec::Review {
                event: String::new(),
                body: String::new(),
            },
            owner_id,
            None,
        );
    }

    fn start_pr_reviewers_flow(&mut self, number: i64, owner_id: u64) {
        if !self.gate("pr") {
            return;
        }
        self.start_pr_mut(
            number,
            PrMutSpec::Reviewers {
                add: String::new(),
                remove: String::new(),
            },
            owner_id,
            None,
        );
    }

    fn start_pr_merge_flow(&mut self, number: i64, owner_id: u64) {
        if !self.gate("pr") {
            return;
        }
        self.start_pr_mut(
            number,
            PrMutSpec::Merge {
                mode: String::new(),
            },
            owner_id,
            Some(String::new()),
        );
    }

    /// Reply to a line comment from the comments list.
    fn start_pr_reply_flow(&mut self, number: i64, comment: &Value, owner_id: u64) {
        if !self.gate("pr") {
            return;
        }
        let comment_id = num(comment.get("id")).map(|n| n as i64);
        let Some(cid) = comment_id else {
            self.set_status("selected comment has no id — cannot reply");
            return;
        };
        let loc = format!("{}:{}", fmt(comment.get("path")), fmt(comment.get("line")));
        let (opened_updated_at, opened_head_sha) = self.list_freshness(owner_id);
        let (pr_title, pr_state, pr_is_draft, pr_merge_state, pr_review_decision) =
            self.detail_pr_meta_for_reply(number);
        self.start_flow(Flow::PrMut(Box::new(PrMutFlow {
            number,
            inputs: BTreeMap::new(),
            steps: PrMutSpec::Reply {
                comment_id: cid,
                body: String::new(),
                loc,
            }
            .input_steps(),
            step_idx: 0,
            spec: Some(PrMutSpec::Reply {
                comment_id: cid,
                body: String::new(),
                loc: format!("{}:{}", fmt(comment.get("path")), fmt(comment.get("line"))),
            }),
            stage: PrMutStage::Inputs,
            opened_updated_at,
            opened_head_sha,
            fresh_reviews: None,
            fresh_head_sha: None,
            fresh_updated_at: None,
            pr_title,
            pr_state,
            pr_is_draft,
            pr_merge_state,
            pr_review_decision,
            owner_screen_id: Some(owner_id),
            pending_confirm: None,
        })));
    }

    fn list_freshness(&self, screen_id: u64) -> (Option<String>, Option<String>) {
        for s in self.stack.iter() {
            if let FScreen::List(l) = s {
                if l.id == screen_id {
                    return (l.opened_updated_at.clone(), l.opened_head_sha.clone());
                }
            }
        }
        (None, None)
    }

    /// PR meta for reply flow: reply originates from the comments list,
    /// not a detail screen — look up the parent PR detail if present.
    fn detail_pr_meta_for_reply(&self, _number: i64) -> (String, String, bool, String, String) {
        // Find the nearest PR detail screen below the comments list.
        for s in self.stack.iter().rev() {
            if let FScreen::Detail(d) = s {
                if !d.is_issue && d.load_kind == Some(LoadKind::PrDetail) {
                    return self.detail_pr_meta(d.id);
                }
            }
        }
        (
            String::new(),
            String::new(),
            false,
            String::new(),
            String::new(),
        )
    }

    // ---- Issue mutation starters ----------------------------------------------

    fn start_issue_mut(
        &mut self,
        number: i64,
        spec: Option<IssueMutSpec>,
        steps: Vec<InputStep>,
        owner_id: u64,
        edit_current_title: Option<String>,
    ) {
        let (opened_updated_at, _) = self.detail_freshness(owner_id);
        self.start_flow(Flow::IssueMut(Box::new(IssueMutFlow {
            number,
            inputs: BTreeMap::new(),
            steps,
            step_idx: 0,
            spec,
            stage: IssueMutStage::Inputs,
            opened_updated_at,
            fresh_updated_at: None,
            edit_current_title,
            owner_screen_id: Some(owner_id),
            pending_confirm: None,
        })));
    }

    fn start_issue_comment_flow(&mut self, number: i64, owner_id: u64) {
        if !self.gate("issue") {
            return;
        }
        self.start_issue_mut(
            number,
            Some(IssueMutSpec::Comment {
                body: String::new(),
            }),
            issue_comment_steps(),
            owner_id,
            None,
        );
    }

    fn start_issue_edit_flow(&mut self, number: i64, owner_id: u64) {
        if !self.gate("issue") {
            return;
        }
        let (current_title, current_state) = self.issue_meta(owner_id);
        self.start_issue_mut(
            number,
            None, // spec resolved from inputs at confirm time
            issue_edit_steps(&current_title, &current_state),
            owner_id,
            Some(current_title),
        );
    }

    fn issue_meta(&self, owner_id: u64) -> (String, String) {
        if let Some((issue, true)) = self.detail_snapshot(owner_id) {
            (
                jstr(issue.get("title")).unwrap_or_default(),
                fmt(issue.get("state")),
            )
        } else {
            (String::new(), "?".to_string())
        }
    }

    fn start_issue_close_reopen(&mut self, number: i64, owner_id: u64) {
        if !self.gate("issue") {
            return;
        }
        let state = self
            .detail_snapshot(owner_id)
            .and_then(|(i, is_issue)| {
                if is_issue {
                    Some(fmt(i.get("state")).to_lowercase())
                } else {
                    None
                }
            })
            .unwrap_or_default();
        if state == "closed" {
            self.start_issue_mut(
                number,
                Some(IssueMutSpec::Reopen),
                Vec::new(),
                owner_id,
                None,
            );
            return;
        }
        self.start_issue_mut(
            number,
            Some(IssueMutSpec::Close {
                reason: String::new(),
            }),
            issue_close_steps(),
            owner_id,
            None,
        );
    }

    // ---- Create starters --------------------------------------------------------

    fn start_pr_create(&mut self) {
        self.start_flow(Flow::PrCreate(Box::new(PrCreateFlow {
            inputs: BTreeMap::new(),
            steps: pr_create_steps(),
            step_idx: 0,
            stage: PrCreateStage::Inputs,
            draft: false,
        })));
    }

    fn start_issue_create(&mut self) {
        self.start_flow(Flow::IssueCreate(Box::new(IssueCreateFlow {
            inputs: BTreeMap::new(),
            steps: issue_create_steps(),
            step_idx: 0,
            stage: IssueCreateStage::Inputs,
        })));
    }

    // ===========================================================================
    // Key handling
    // ===========================================================================

    // --- panel focus / context card / mouse (tui-surfaces/v1) ---------------

    /// Tab/BackTab: cycle list ↔ context focus; on narrow layouts Tab
    /// toggles the context sheet instead (§4/§6).
    fn toggle_focus(&mut self) {
        if self.panels.map(|p| !p.context_docked).unwrap_or(true) {
            self.context_sheet = !self.context_sheet;
            self.focus = if self.context_sheet {
                Focus::Context
            } else {
                Focus::List
            };
            return;
        }
        self.focus = match self.focus {
            Focus::List => Focus::Context,
            Focus::Context => Focus::List,
        };
    }

    fn scroll_context(&mut self, delta: isize) {
        if delta < 0 {
            self.context_scroll = self.context_scroll.saturating_sub(delta.unsigned_abs());
        } else {
            self.context_scroll += delta as usize;
        }
    }

    /// `context` panel card for the base view's selection:
    /// `(panel title, body lines)`. `None` on `Detail` expanded
    /// views, which have no context panel.
    fn context_card(&self) -> Option<(String, Vec<String>)> {
        match &self.stack[self.base_pos()] {
            FScreen::List(list) => {
                let kind_title = match list.kind {
                    ListKind::Prs => "pull requests",
                    ListKind::Issues => "issues",
                    ListKind::Comments => "comments",
                    ListKind::Logs => "logs",
                };
                let mut lines: Vec<String> = Vec::new();
                match list.kind {
                    ListKind::Prs => lines.push(format!("state filter: {}", list.state)),
                    ListKind::Issues => {
                        lines.push(format!("state filter: {}", list.state));
                        if !list.label_filter.is_empty() {
                            lines.push(format!("labels: {}", list.label_filter));
                        }
                    }
                    ListKind::Comments => {
                        if let Some(n) = list.pr_number {
                            lines.push(format!("pr: #{n}"));
                        }
                    }
                    ListKind::Logs => {
                        if let Some(n) = list.pr_number {
                            lines.push(format!("pr: #{n}"));
                        }
                        match list.log_mode {
                            LogMode::Runs => lines.push("view: workflow runs".to_string()),
                            LogMode::Jobs => {
                                lines.push(format!(
                                    "view: jobs for run {}",
                                    list.current_run_id.clone().unwrap_or_else(|| "?".into())
                                ));
                            }
                        }
                    }
                }
                lines.push(String::new());
                let Some(item) = list.current() else {
                    lines.push("no selection — list is empty".to_string());
                    lines.push(String::new());
                    lines.push(forge_list_hint(list.kind).to_string());
                    return Some((kind_title.to_string(), lines));
                };
                let title = clip_text(&sanitize_display(&item.label), 34);
                for l in item.detail.lines() {
                    lines.push(sanitize_display(l));
                }
                lines.push(String::new());
                lines.push(forge_list_hint(list.kind).to_string());
                Some((title, lines))
            }
            FScreen::Home { .. } => {
                let mut lines: Vec<String> = vec![
                    format!("target: {}", self.target_label),
                    format!(
                        "pane: {}",
                        self.forge
                            .pane_id
                            .clone()
                            .unwrap_or_else(|| "(none — press p to set)".into())
                    ),
                    format!(
                        "repo override: {}",
                        self.forge
                            .repo_override
                            .clone()
                            .unwrap_or_else(|| "(none)".into())
                    ),
                ];
                match &self.capability {
                    Some(cap) => {
                        let contract = jstr(cap.get("contract"))
                            .or_else(|| jstr(cap.get("id")))
                            .unwrap_or_else(|| "unknown".into());
                        lines.push(format!("capability: {contract}"));
                    }
                    None => lines.push("capability: unavailable".to_string()),
                }
                lines.push(String::new());
                lines.push("enter — open surface · p pane · o repo".to_string());
                Some(("forge target".to_string(), lines))
            }
            _ => None,
        }
    }

    /// Panel keys for `List`/`Home` base views (tui-surfaces/v1 §4):
    /// Tab focus cycling, context scroll ownership, and the
    /// sheet → unfocus → back Esc/q ordering. Returns `true` when the
    /// key was consumed; `false` lets the screen's own handler run.
    fn panel_key(&mut self, key: KeyEvent) -> bool {
        // The list filter draft owns every key, Tab included.
        if matches!(self.current(), FScreen::List(l) if l.filter_active) {
            return false;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                self.toggle_focus();
                return true;
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                // Step back one level before the screen's own Esc/q
                // handling (sheet → unfocus → pop/quit).
                if self.context_sheet {
                    self.context_sheet = false;
                    self.focus = Focus::List;
                    return true;
                }
                if self.focus == Focus::Context {
                    self.focus = Focus::List;
                    return true;
                }
                return false;
            }
            _ => {}
        }
        if self.focus == Focus::Context {
            let delta = match key.code {
                KeyCode::Up | KeyCode::Char('k') => Some(-1),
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
                self.scroll_context(d);
                return true;
            }
        }
        false
    }

    /// Mouse handling (tui-surfaces/v1 §5): click selects a row or
    /// focuses the context panel; wheel scrolls the focused panel,
    /// the expanded detail, or nudges the list selection. Modal
    /// overlays ignore the pointer — every operation has a keyboard
    /// equivalent.
    fn handle_mouse(&mut self, mouse: MouseEvent) {
        if Self::is_overlay(self.current()) {
            return;
        }
        let (col, row) = (mouse.column, mouse.row);
        let base = self.base_pos();
        match mouse.kind {
            MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                let delta: isize = if mouse.kind == MouseEventKind::ScrollDown {
                    3
                } else {
                    -3
                };
                match &mut self.stack[base] {
                    FScreen::Detail(d) => {
                        if delta < 0 {
                            d.scroll = d.scroll.saturating_sub(3);
                        } else {
                            d.scroll += 3;
                        }
                    }
                    FScreen::List(_) | FScreen::Home { .. } => {
                        if self.focus == Focus::Context {
                            self.scroll_context(delta);
                        } else {
                            self.nudge_cursor(delta);
                        }
                    }
                    _ => {}
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some(p) = self.panels else { return };
                let inside = |r: Rect| {
                    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
                };
                if inside(p.primary_inner) {
                    let pos = (row - p.primary_inner.y) as usize;
                    if pos >= p.list_chrome && pos - p.list_chrome < p.list_rows {
                        match &mut self.stack[base] {
                            FScreen::List(list) => {
                                let idx = p.list_top + (pos - p.list_chrome);
                                if idx < list.filtered_indices().len() {
                                    list.cursor = idx;
                                    self.focus = Focus::List;
                                }
                            }
                            FScreen::Home { cursor } if pos < FORGE_HOME_ITEMS.len() => {
                                *cursor = pos;
                                self.focus = Focus::List;
                            }
                            _ => {}
                        }
                    }
                } else if p.context_inner.map(inside).unwrap_or(false) {
                    self.focus = Focus::Context;
                }
            }
            _ => {}
        }
    }

    /// Wheel-driven selection move, clamped at both ends (no wrap).
    fn nudge_cursor(&mut self, delta: isize) {
        let base = self.base_pos();
        match &mut self.stack[base] {
            FScreen::List(list) => {
                let n = list.filtered_indices().len();
                if n == 0 {
                    return;
                }
                list.cursor = (list.cursor as isize + delta).clamp(0, n as isize - 1) as usize;
            }
            FScreen::Home { cursor } => {
                *cursor = (*cursor as isize + delta).clamp(0, FORGE_HOME_ITEMS.len() as isize - 1)
                    as usize;
            }
            _ => {}
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        // Panel focus/scroll keys apply only on panel base views
        // (`List`/`Home`); overlays and `Detail` expanded views own
        // all keys while on top (tui-surfaces/v1 §3–§4).
        if matches!(self.current(), FScreen::List(_) | FScreen::Home { .. })
            && self.panel_key(key)
        {
            return true;
        }
        match self.current_mut() {
            FScreen::Prompt(_) => self.handle_prompt_key(key),
            FScreen::Confirm(_) => self.handle_confirm_key(key),
            FScreen::Select(_) => self.handle_select_key(key),
            FScreen::Detail(_) => self.handle_detail_key(key),
            FScreen::List(_) => self.handle_list_key(key),
            FScreen::Home { .. } => self.handle_home_key(key),
        }
    }

    fn handle_home_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let FScreen::Home { cursor } = self.current_mut() {
                    *cursor = cursor.saturating_sub(1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let FScreen::Home { cursor } = self.current_mut() {
                    *cursor = (*cursor + 1).min(2);
                }
            }
            KeyCode::Enter => {
                let idx = match self.current() {
                    FScreen::Home { cursor } => *cursor,
                    _ => 0,
                };
                match idx {
                    0 => self.open_pr_list(),
                    1 => self.open_issue_list(),
                    _ => self.open_pr_status(),
                }
            }
            KeyCode::Char('p') => self.open_global_prompt(GlobalPrompt::PaneId),
            KeyCode::Char('o') => self.open_global_prompt(GlobalPrompt::RepoOverride),
            KeyCode::Esc | KeyCode::Char('q') => return false,
            _ => {}
        }
        true
    }

    fn open_global_prompt(&mut self, which: GlobalPrompt) {
        self.global_prompt = Some(which);
        let (label, initial) = match which {
            GlobalPrompt::PaneId => (
                "Pane id for the forge target (repo resolves from its cwd)".to_string(),
                self.forge.pane_id.clone().unwrap_or_default(),
            ),
            GlobalPrompt::RepoOverride => (
                "Forge repo override (owner/name — empty clears)".to_string(),
                self.forge.repo_override.clone().unwrap_or_default(),
            ),
        };
        self.push(FScreen::Prompt(FPromptScreen {
            label,
            draft: initial,
        }));
    }

    fn apply_global_prompt(&mut self, which: GlobalPrompt, text: Option<String>) {
        let Some(text) = text else { return };
        match which {
            GlobalPrompt::PaneId => {
                let value = text.trim().to_string();
                if value.is_empty() {
                    self.set_status("empty pane id — cancelled");
                    return;
                }
                if value.starts_with('-') {
                    self.set_status("pane id must not start with '-'");
                    return;
                }
                self.forge.pane_id = Some(value.clone());
                self.set_status(format!("forge pane → {value} — press R to reload"));
            }
            GlobalPrompt::RepoOverride => {
                let value = text.trim().to_string();
                if value.is_empty() {
                    self.forge.repo_override = None;
                    self.set_status("repo override cleared — press R to reload");
                    return;
                }
                if let Some(problem) = validate_repo_override(&value) {
                    self.set_status(problem);
                    return;
                }
                self.forge.repo_override = Some(value.clone());
                self.set_status(format!("repo override → {value} — press R to reload"));
            }
        }
    }

    fn apply_label_filter(&mut self, text: String) {
        let value = text.trim().to_string();
        // Find the issues list screen and update its filter.
        let id = {
            let mut found = None;
            for s in self.stack.iter_mut().rev() {
                if let FScreen::List(l) = s {
                    if l.kind == ListKind::Issues {
                        l.label_filter = value.clone();
                        l.phase = LoadPhase::Loading;
                        found = Some(l.id);
                        break;
                    }
                }
            }
            found
        };
        if let Some(id) = id {
            self.set_status(if value.is_empty() {
                "label filter cleared".to_string()
            } else {
                format!("label filter → {value}")
            });
            self.spawn_load(id, LoadKind::IssueList, "issue list");
        }
    }

    fn handle_prompt_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.pop();
                self.route_modal_result(ModalResult::Cancel);
                true
            }
            KeyCode::Enter => {
                let draft = match self.current() {
                    FScreen::Prompt(p) => p.draft.clone(),
                    _ => return true,
                };
                self.pop();
                self.route_modal_result(ModalResult::Text(Some(draft)));
                true
            }
            KeyCode::Backspace => {
                if let FScreen::Prompt(p) = self.current_mut() {
                    p.draft.pop();
                }
                true
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let FScreen::Prompt(p) = self.current_mut() {
                    p.draft.push(c);
                }
                true
            }
            _ => true,
        }
    }

    fn handle_confirm_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Char('n') => {
                self.pop();
                self.route_modal_result(ModalResult::Bool(false));
                true
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                self.pop();
                self.route_modal_result(ModalResult::Bool(true));
                true
            }
            _ => true,
        }
    }

    fn handle_select_key(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pop();
                self.route_modal_result(ModalResult::Cancel);
                true
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let FScreen::Select(s) = self.current_mut() {
                    if !s.items.is_empty() {
                        s.cursor = (s.cursor + s.items.len() - 1) % s.items.len();
                    }
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let FScreen::Select(s) = self.current_mut() {
                    if !s.items.is_empty() {
                        s.cursor = (s.cursor + 1) % s.items.len();
                    }
                }
                true
            }
            KeyCode::Enter => {
                let value = match self.current() {
                    FScreen::Select(s) => s.items.get(s.cursor).map(|i| i.value.clone()),
                    _ => None,
                };
                self.pop();
                self.route_modal_result(ModalResult::Choice(value));
                true
            }
            _ => true,
        }
    }

    // --- detail screens ---------------------------------------------------------

    fn detail_context(&self) -> Option<(i64, bool, u64)> {
        if let FScreen::Detail(d) = self.current() {
            Some((d.number, d.is_issue, d.id))
        } else {
            None
        }
    }

    fn handle_detail_key(&mut self, key: KeyEvent) -> bool {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        // Scroll keys first (j/k/up/down/pgup/pgdn/space/home/end).
        let scrolled = match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let FScreen::Detail(d) = self.current_mut() {
                    d.scroll = d.scroll.saturating_sub(1);
                }
                true
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let FScreen::Detail(d) = self.current_mut() {
                    d.scroll += 1;
                }
                true
            }
            KeyCode::PageUp => {
                if let FScreen::Detail(d) = self.current_mut() {
                    d.scroll = d.scroll.saturating_sub(10);
                }
                true
            }
            KeyCode::PageDown | KeyCode::Char(' ') => {
                if let FScreen::Detail(d) = self.current_mut() {
                    d.scroll += 10;
                }
                true
            }
            KeyCode::Home => {
                if let FScreen::Detail(d) = self.current_mut() {
                    d.scroll = 0;
                }
                true
            }
            KeyCode::End => {
                if let FScreen::Detail(d) = self.current_mut() {
                    d.scroll = usize::MAX;
                }
                true
            }
            _ => false,
        };
        if scrolled {
            return true;
        }
        // Target keys work on every detail screen.
        if self.handle_target_key(key) {
            return true;
        }
        let Some((number, is_issue, owner_id)) = self.detail_context() else {
            return false;
        };
        // Phase gate: only actionable detail views (pr/issue view loads)
        // respond to action keys; payload viewers only scroll + R + p/o.
        let actionable = matches!(self.current(), FScreen::Detail(d) if d.load_kind == Some(LoadKind::PrDetail) || d.load_kind == Some(LoadKind::IssueDetail));
        let phase_ready =
            matches!(self.current(), FScreen::Detail(d) if d.phase == DetailPhase::Ready);
        if !actionable {
            // Payload viewers: R does nothing meaningful; esc/q back.
            return match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.pop();
                    true
                }
                _ => false,
            };
        }
        match key.code {
            KeyCode::Char('R') => {
                self.reload_current_detail(owner_id);
                true
            }
            KeyCode::Char('r') if phase_ready && !is_issue => {
                // PR detail: 'r' = review flow (lowercase), 'R' = refresh.
                self.start_pr_review_flow(number, owner_id);
                true
            }
            KeyCode::Esc | KeyCode::Char('q') => {
                self.pop();
                true
            }
            _ if phase_ready => self.detail_action_key(key, number, is_issue, owner_id),
            _ => false,
        }
    }

    fn reload_current_detail(&mut self, owner_id: u64) {
        self.reload_owner_screen(owner_id);
        // PR detail also refreshes the head-sha feed.
        if let Some(n) = self.detail_number(owner_id) {
            if !self.detail_is_issue(owner_id) {
                if let Some(args) = forge_args(&self.forge, "pr", "reviews", &[n.to_string()], &[])
                {
                    self.spawn_task(BgKind::Payload, "pr reviews", move || BgResult::Payload {
                        tag: PayloadTag::HeadSha(n),
                        result: run_domain(&args, OP_TIMEOUT_MS),
                    });
                }
            }
        }
    }

    fn detail_number(&self, id: u64) -> Option<i64> {
        self.stack.iter().find_map(|s| match s {
            FScreen::Detail(d) if d.id == id => Some(d.number),
            _ => None,
        })
    }

    fn detail_is_issue(&self, id: u64) -> bool {
        self.stack.iter().any(|s| match s {
            FScreen::Detail(d) => d.id == id && d.is_issue,
            _ => false,
        })
    }

    fn handle_target_key(&mut self, key: KeyEvent) -> bool {
        if key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        match key.code {
            KeyCode::Char('p') => {
                self.open_global_prompt(GlobalPrompt::PaneId);
                true
            }
            KeyCode::Char('o') => {
                self.open_global_prompt(GlobalPrompt::RepoOverride);
                true
            }
            _ => false,
        }
    }

    fn detail_action_key(
        &mut self,
        key: KeyEvent,
        number: i64,
        is_issue: bool,
        owner_id: u64,
    ) -> bool {
        if key
            .modifiers
            .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return self.handle_target_key(key);
        }
        let KeyCode::Char(c) = key.code else {
            return self.handle_target_key(key);
        };
        if !is_issue {
            match c {
                'c' => {
                    let (u, h) = self.detail_freshness(owner_id);
                    self.open_pr_comments(number, u, h);
                    return true;
                }
                'v' => {
                    self.push_pr_payload(number, "reviews", PayloadTag::Reviews);
                    return true;
                }
                't' => {
                    self.push_pr_payload(number, "checks", PayloadTag::Checks);
                    return true;
                }
                'l' => {
                    self.open_pr_logs(number);
                    return true;
                }
                'm' => {
                    self.start_pr_comment_flow(number, owner_id);
                    return true;
                }
                'e' => {
                    self.start_pr_reviewers_flow(number, owner_id);
                    return true;
                }
                'g' => {
                    self.start_pr_merge_flow(number, owner_id);
                    return true;
                }
                'u' => {
                    self.open_pr_url(owner_id);
                    return true;
                }
                _ => {}
            }
        } else {
            match c {
                'c' => {
                    self.start_issue_comment_flow(number, owner_id);
                    return true;
                }
                'e' => {
                    self.start_issue_edit_flow(number, owner_id);
                    return true;
                }
                'x' => {
                    self.start_issue_close_reopen(number, owner_id);
                    return true;
                }
                'u' => {
                    self.open_issue_url(owner_id);
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    fn push_pr_payload(&mut self, number: i64, action: &str, tag_fn: fn(i64) -> PayloadTag) {
        let Some(args) = forge_args(&self.forge, "pr", action, &[number.to_string()], &[]) else {
            return;
        };
        let label = format!("pr {action}");
        self.spawn_task(BgKind::Payload, &label, move || BgResult::Payload {
            tag: tag_fn(number),
            result: run_domain(&args, OP_TIMEOUT_MS),
        });
    }

    // ---- URL opening --------------------------------------------------------------

    fn open_pr_url(&mut self, owner_id: u64) {
        let url = self.stack.iter().find_map(|s| match s {
            FScreen::Detail(d) if d.id == owner_id => {
                d.pr_snapshot.as_ref().and_then(|p| jstr(p.get("url")))
            }
            _ => None,
        });
        self.open_url(url, "PR");
    }

    fn open_issue_url(&mut self, owner_id: u64) {
        let url = self.stack.iter().find_map(|s| match s {
            FScreen::Detail(d) if d.id == owner_id => {
                d.issue_snapshot.as_ref().and_then(|p| jstr(p.get("url")))
            }
            _ => None,
        });
        self.open_url(url, "issue");
    }

    fn open_url(&mut self, url: Option<String>, kind: &str) {
        match url {
            Some(u) => {
                let u2 = u.clone();
                std::thread::spawn(move || {
                    let _ = open_external(&u2);
                });
                self.set_status(format!("opened {u}"));
            }
            None => self.set_status(format!("no {kind} url in payload")),
        }
    }

    // ===========================================================================
    // List screen key handling
    // ===========================================================================

    fn handle_list_key(&mut self, key: KeyEvent) -> bool {
        let filtering = matches!(self.current(), FScreen::List(l) if l.filter_active);
        if filtering {
            if let FScreen::List(list) = self.current_mut() {
                match key.code {
                    KeyCode::Esc => {
                        list.filter_active = false;
                        list.filter_draft.clear();
                    }
                    KeyCode::Enter => {
                        list.committed_filter = list.filter_draft.clone();
                        list.filter_active = false;
                    }
                    KeyCode::Backspace => {
                        list.filter_draft.pop();
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        list.filter_draft.push(c);
                        list.cursor = 0;
                        list.scroll_top = 0;
                    }
                    _ => {}
                }
            }
            return true;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let (kind, item, list_id) = match self.current() {
            FScreen::List(l) => (l.kind, l.current().cloned(), l.id),
            _ => return true,
        };
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let FScreen::List(l) = self.current_mut() {
                    l.move_cursor(-1);
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let FScreen::List(l) = self.current_mut() {
                    l.move_cursor(1);
                }
            }
            KeyCode::PageUp => {
                if let FScreen::List(l) = self.current_mut() {
                    for _ in 0..10 {
                        l.move_cursor(-1);
                    }
                }
            }
            KeyCode::PageDown => {
                if let FScreen::List(l) = self.current_mut() {
                    for _ in 0..10 {
                        l.move_cursor(1);
                    }
                }
            }
            KeyCode::Home => {
                if let FScreen::List(l) = self.current_mut() {
                    l.cursor = 0;
                }
            }
            KeyCode::End => {
                if let FScreen::List(l) = self.current_mut() {
                    let n = l.filtered_indices().len();
                    l.cursor = n.saturating_sub(1);
                }
            }
            KeyCode::Char('/') => {
                if let FScreen::List(l) = self.current_mut() {
                    l.filter_active = true;
                    l.filter_draft = l.committed_filter.clone();
                }
            }
            KeyCode::Enter => {
                if let Some(item) = item {
                    if let Some(n) = num(item.value.get("number")).map(|x| x as i64) {
                        match kind {
                            ListKind::Prs => self.open_pr_detail(n),
                            ListKind::Issues => self.open_issue_detail(n),
                            ListKind::Comments => self.push_comment_detail(&item.value),
                            ListKind::Logs => self.on_logs_select(kind, item.value),
                        }
                    }
                }
            }
            KeyCode::Esc => {
                // Logs in jobs mode: Esc returns to runs (TS onCancel).
                if kind == ListKind::Logs {
                    if let FScreen::List(l) = self.current_mut() {
                        if l.log_mode == LogMode::Jobs {
                            l.log_mode = LogMode::Runs;
                            l.current_run_id = None;
                            l.phase = LoadPhase::Loading;
                            l.set_items(Vec::new());
                            self.spawn_load(list_id, LoadKind::PrLogsRuns, "pr logs (runs)");
                            return true;
                        }
                    }
                }
                if !self.at_root() {
                    self.pop();
                } else {
                    return false;
                }
            }
            KeyCode::Char('q') => {
                if !self.at_root() {
                    self.pop();
                } else {
                    return false;
                }
            }
            KeyCode::Char('s') => match kind {
                ListKind::Prs => self.cycle_pr_state(list_id),
                ListKind::Issues => self.cycle_issue_state(list_id),
                _ => {}
            },
            KeyCode::Char('n') => match kind {
                ListKind::Prs if self.gate("pr") => self.start_pr_create(),
                ListKind::Issues if self.gate("issue") => self.start_issue_create(),
                _ => {}
            },
            KeyCode::Char('l') => {
                if kind == ListKind::Issues {
                    self.pending_label_prompt = true;
                    let current = match self.current() {
                        FScreen::List(l) => l.label_filter.clone(),
                        _ => String::new(),
                    };
                    self.push(FScreen::Prompt(FPromptScreen {
                        label: "Label filter (comma-separated — empty clears)".to_string(),
                        draft: current,
                    }));
                }
            }
            KeyCode::Char('r') => {
                // Comments list: 'r' replies to the selected line comment.
                if kind == ListKind::Comments {
                    self.on_comments_reply(list_id, item.as_ref());
                } else {
                    self.reload_list_screen(list_id);
                }
            }
            KeyCode::Char('R') => self.reload_list_screen(list_id),
            KeyCode::Char('p') => self.open_global_prompt(GlobalPrompt::PaneId),
            KeyCode::Char('o') => self.open_global_prompt(GlobalPrompt::RepoOverride),
            _ => {}
        }
        true
    }

    fn on_comments_reply(&mut self, list_id: u64, item: Option<&FItem>) {
        let Some(item) = item else {
            self.set_status("select a comment first");
            return;
        };
        let is_line = item
            .value
            .get("_kind")
            .and_then(|k| k.as_str())
            .map(|k| k == "line")
            .unwrap_or(false);
        if !is_line {
            self.set_status(
                "replies attach to line comments — select one (L…) or use 'm' on the PR for a conversation comment",
            );
            return;
        }
        // PR number comes from the list screen.
        let number = self.list_pr_number(list_id);
        let Some(n) = number else { return };
        self.start_pr_reply_flow(n, &item.value, list_id);
    }

    fn list_pr_number(&self, screen_id: u64) -> Option<i64> {
        self.stack.iter().find_map(|s| match s {
            FScreen::List(l) if l.id == screen_id => l.pr_number,
            _ => None,
        })
    }

    fn push_comment_detail(&mut self, comment: &Value) {
        let is_line = comment.get("_kind").and_then(|k| k.as_str()) == Some("line");
        let id = fmt(comment.get("id"));
        let author_raw = comment.get("author");
        let author = match author_raw {
            Some(Value::String(s)) => s.clone(),
            Some(o) => fmt(o.get("login").or_else(|| o.get("name"))),
            None => "unknown".to_string(),
        };
        let created = fmt(comment.get("created_at"));
        let head = if is_line {
            format!("{}:{}", fmt(comment.get("path")), fmt(comment.get("line")))
        } else {
            "conversation".to_string()
        };
        let mut lines = vec![format!("author: {author}"), format!("created: {created}")];
        if let Some(u) = jstr(comment.get("url")) {
            lines.push(format!("url: {u}"));
        }
        lines.push(String::new());
        let body = jstr(comment.get("body")).unwrap_or_default();
        lines.extend(body.split('\n').map(|s| s.to_string()));
        if bool_at(comment, "body_truncated") {
            lines.push("… (truncated)".to_string());
        }
        let screen_id = self.next_id();
        self.push(FScreen::Detail(FDetailScreen {
            id: screen_id,
            title: format!("comment #{id} — {head}"),
            lines,
            phase: DetailPhase::Ready,
            error: None,
            scroll: 0,
            footer: "esc — back".to_string(),
            opened_updated_at: None,
            opened_head_sha: None,
            number: 0,
            is_issue: false,
            load_kind: None,
            pr_snapshot: None,
            issue_snapshot: None,
        }));
    }

    fn on_logs_select(&mut self, kind: ListKind, value: Value) {
        if kind != ListKind::Logs {
            return;
        }
        let (mode, pr_number, list_id) = match self.current() {
            FScreen::List(l) if l.kind == ListKind::Logs => (l.log_mode, l.pr_number, l.id),
            _ => return,
        };
        let Some(n) = pr_number else { return };
        let id = jstr(value.get("id"));
        match mode {
            LogMode::Runs => {
                if let Some(run_id) = id {
                    if let FScreen::List(l) = self.current_mut() {
                        l.log_mode = LogMode::Jobs;
                        l.current_run_id = Some(run_id);
                        l.phase = LoadPhase::Loading;
                        l.set_items(Vec::new());
                    }
                    self.spawn_load(list_id, LoadKind::PrLogsJobs, "pr logs (run)");
                }
            }
            LogMode::Jobs => {
                if let Some(job_id) = id {
                    let Some(args) = forge_args(
                        &self.forge,
                        "pr",
                        "logs",
                        &[n.to_string()],
                        &[
                            "--job".into(),
                            job_id.clone(),
                            "--lines".into(),
                            "500".into(),
                        ],
                    ) else {
                        return;
                    };
                    let tag = PayloadTag::JobLog(job_id);
                    self.spawn_task(BgKind::Payload, "pr logs (job)", move || {
                        BgResult::Payload {
                            tag,
                            result: run_domain(&args, JOB_LOG_TIMEOUT_MS),
                        }
                    });
                }
            }
        }
    }

    fn cycle_pr_state(&mut self, list_id: u64) {
        const STATES: [&str; 4] = ["open", "closed", "merged", "all"];
        let new_state = {
            let mut found = None;
            for s in self.stack.iter_mut() {
                if let FScreen::List(l) = s {
                    if l.id == list_id && l.kind == ListKind::Prs {
                        let i = STATES.iter().position(|x| *x == l.state).unwrap_or(0);
                        l.state = STATES[(i + 1) % STATES.len()].to_string();
                        l.phase = LoadPhase::Loading;
                        found = Some(l.state.clone());
                        break;
                    }
                }
            }
            found
        };
        if let Some(state) = new_state {
            self.set_status(format!("pr state filter → {state}"));
            self.spawn_load(list_id, LoadKind::PrList, "pr list");
        }
    }

    fn cycle_issue_state(&mut self, list_id: u64) {
        let new_state = {
            let mut found = None;
            for s in self.stack.iter_mut() {
                if let FScreen::List(l) = s {
                    if l.id == list_id && l.kind == ListKind::Issues {
                        l.state = match l.state.as_str() {
                            "open" => "closed".to_string(),
                            "closed" => "all".to_string(),
                            _ => "open".to_string(),
                        };
                        l.phase = LoadPhase::Loading;
                        found = Some(l.state.clone());
                        break;
                    }
                }
            }
            found
        };
        if let Some(state) = new_state {
            self.set_status(format!("issue state filter → {state}"));
            self.spawn_load(list_id, LoadKind::IssueList, "issue list");
        }
    }

    fn reload_list_screen(&mut self, list_id: u64) {
        let kind = {
            let mut found = None;
            for s in self.stack.iter() {
                if let FScreen::List(l) = s {
                    if l.id == list_id {
                        found = Some(match l.kind {
                            ListKind::Prs => LoadKind::PrList,
                            ListKind::Issues => LoadKind::IssueList,
                            ListKind::Comments => LoadKind::PrComments,
                            ListKind::Logs => {
                                if l.log_mode == LogMode::Jobs {
                                    LoadKind::PrLogsJobs
                                } else {
                                    LoadKind::PrLogsRuns
                                }
                            }
                        });
                        break;
                    }
                }
            }
            found
        };
        if let Some(k) = kind {
            for s in self.stack.iter_mut() {
                if let FScreen::List(l) = s {
                    if l.id == list_id {
                        l.phase = LoadPhase::Loading;
                    }
                }
            }
            self.spawn_load(list_id, k, "refresh");
        }
    }
}

// free helpers -----------------------------------------------------------------

fn apply_list_payload(list: &mut FListScreen, kind: LoadKind, payload: &Value) {
    // Mirrors ForgeTui::apply_list_payload without needing &mut self.
    match kind {
        LoadKind::PrList => {
            let prs = as_records(payload.get("prs"));
            list.set_items(
                prs.iter()
                    .map(|pr| {
                        let v = Value::Object((*pr).clone());
                        let (label, detail) = pr_select_item(&v);
                        FItem {
                            label,
                            detail,
                            value: v,
                        }
                    })
                    .collect(),
            );
        }
        LoadKind::IssueList => {
            let issues = as_records(payload.get("issues"));
            list.set_items(
                issues
                    .iter()
                    .map(|i| {
                        let v = Value::Object((*i).clone());
                        let (label, detail) = issue_select_item(&v);
                        FItem {
                            label,
                            detail,
                            value: v,
                        }
                    })
                    .collect(),
            );
        }
        LoadKind::PrComments => {
            let mut items: Vec<FItem> = Vec::new();
            for c in as_records(payload.get("issue_comments")) {
                items.push(comment_item(c, false));
            }
            for c in as_records(payload.get("line_comments")) {
                items.push(comment_item(c, true));
            }
            list.set_items(items);
        }
        LoadKind::PrLogsRuns => {
            let runs = as_records(payload.get("runs"));
            list.set_items(
                runs.iter()
                    .map(|r| {
                        let v = Value::Object((*r).clone());
                        FItem {
                            label: format!(
                                "run #{} {} — {}/{}",
                                fmt(r.get("id")),
                                fmt(r.get("name")),
                                fmt(r.get("status")),
                                fmt(r.get("conclusion"))
                            ),
                            detail: [
                                format!("workflow: {}", fmt(r.get("workflow"))),
                                format!("created: {}", fmt(r.get("created_at"))),
                                format!("title: {}", fmt(r.get("display_title"))),
                                format!("url: {}", fmt(r.get("url"))),
                            ]
                            .join("\n"),
                            value: v,
                        }
                    })
                    .collect(),
            );
        }
        LoadKind::PrLogsJobs => {
            let jobs = as_records(payload.get("jobs"));
            list.set_items(
                jobs.iter()
                    .map(|j| {
                        let v = Value::Object((*j).clone());
                        FItem {
                            label: format!(
                                "job #{} {} — {}/{}",
                                fmt(j.get("id")),
                                fmt(j.get("name")),
                                fmt(j.get("status")),
                                fmt(j.get("conclusion"))
                            ),
                            detail: format!("url: {}", fmt(j.get("url"))),
                            value: v,
                        }
                    })
                    .collect(),
            );
        }
        _ => {}
    }
    list.phase = LoadPhase::Ready;
    list.error = None;
}

fn apply_detail_payload(detail: &mut FDetailScreen, kind: LoadKind, payload: &Value) {
    match kind {
        LoadKind::PrStatus => {
            if let Some(pr) = payload.get("pr").and_then(|p| p.as_object()) {
                let pr_v = Value::Object(pr.clone());
                detail.lines = format_pr_view(&pr_v);
                detail.pr_snapshot = Some(pr_v.clone());
                detail.opened_updated_at =
                    jstr(pr_v.get("updatedAt").or_else(|| pr_v.get("updated_at")));
            } else if bool_at(payload, "detached") {
                let branch = jstr(payload.get("branch")).unwrap_or_else(|| "HEAD".into());
                detail.lines = vec![
                    format!("branch: {branch} (detached)"),
                    String::new(),
                    "(detached HEAD — no branch PR lookup)".to_string(),
                ];
            } else {
                let branch = jstr(payload.get("branch")).unwrap_or_else(|| "unknown".into());
                detail.lines = vec![
                    format!("branch: {branch}"),
                    String::new(),
                    "(no open PR for the current branch)".to_string(),
                ];
            }
        }
        LoadKind::PrDetail => {
            if let Some(pr) = payload.get("pr").and_then(|p| p.as_object()) {
                let pr_v = Value::Object(pr.clone());
                let mut lines = format_pr_view(&pr_v);
                detail.opened_updated_at =
                    jstr(pr_v.get("updatedAt").or_else(|| pr_v.get("updated_at")));
                detail.pr_snapshot = Some(pr_v);
                if let Some(sha) = &detail.opened_head_sha {
                    lines.push(format!("head sha (expect-head): {sha}"));
                } else {
                    lines.push(
                        "head sha: unavailable (reviews read failed — mutations will revalidate)"
                            .to_string(),
                    );
                }
                detail.lines = lines;
            } else {
                detail.phase = DetailPhase::Error;
                detail.error = Some((None, "pr view returned no PR payload".to_string()));
                return;
            }
        }
        LoadKind::IssueDetail => {
            if let Some(issue) = payload.get("issue").and_then(|p| p.as_object()) {
                let issue_v = Value::Object(issue.clone());
                detail.lines = format_issue_view(&issue_v);
                detail.opened_updated_at = jstr(
                    issue_v
                        .get("updated_at")
                        .or_else(|| issue_v.get("updatedAt")),
                );
                detail.issue_snapshot = Some(issue_v);
            } else {
                detail.phase = DetailPhase::Error;
                detail.error = Some((None, "issue view returned no issue payload".to_string()));
                return;
            }
        }
        _ => {}
    }
    detail.phase = DetailPhase::Ready;
    detail.error = None;
}

fn comment_item(c: &Map<String, Value>, is_line: bool) -> FItem {
    let mut obj = c.clone();
    obj.insert(
        "_kind".to_string(),
        Value::String(if is_line { "line" } else { "issue" }.to_string()),
    );
    let v = Value::Object(obj);
    let id = fmt(v.get("id"));
    let author = author_of(v.get("author"));
    let when = fmt(v.get("created_at"));
    let body = jstr(v.get("body")).unwrap_or_else(|| "(no body)".into());
    let label = if is_line {
        format!(
            "L{} {} — #{} {} {}",
            fmt(v.get("line")),
            fmt(v.get("path")),
            id,
            author,
            when
        )
    } else {
        format!("#{id} {author} (conversation) {when}")
    };
    FItem {
        label,
        detail: body.chars().take(400).collect(),
        value: v,
    }
}

fn forge_error_lines(kind: Option<&str>, message: &str) -> Vec<String> {
    let mut lines = vec![format!(
        "forge error{}: {}",
        kind.map(|k| format!(" ({k})")).unwrap_or_default(),
        message
    )];
    if kind == Some("gh_missing") {
        lines.push(
            "the host `gh` CLI is required for the forge surface (gh >= 2.81.0 + gh auth login)"
                .to_string(),
        );
        lines.push("CLI fallback: git pr list <pane_id>".to_string());
    } else if kind.is_some() {
        lines.push("CLI fallback: git <cmd> — see plugin README".to_string());
    }
    lines
}

// ===========================================================================
// Rendering
// ===========================================================================

fn clip_text(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in text.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > width {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out
}

fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![String::new()];
    }
    let mut out: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut line = String::new();
        let mut w = 0usize;
        for word in raw.split_whitespace() {
            let ww = UnicodeWidthStr::width(word);
            if w > 0 && w + 1 + ww > width {
                out.push(std::mem::take(&mut line));
                w = 0;
            }
            if !line.is_empty() {
                line.push(' ');
                w += 1;
            }
            if ww > width {
                // Hard-split words longer than width.
                let mut rest = word;
                while UnicodeWidthStr::width(rest) > width {
                    let mut cut = 0usize;
                    let mut cw = 0usize;
                    for (i, ch) in rest.char_indices() {
                        let cwid = UnicodeWidthChar::width(ch).unwrap_or(0);
                        if cw + cwid > width {
                            break;
                        }
                        cw += cwid;
                        cut = i + ch.len_utf8();
                    }
                    if cut == 0 {
                        cut = rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
                    }
                    out.push(rest[..cut].to_string());
                    rest = &rest[cut..];
                }
                line = rest.to_string();
                w = UnicodeWidthStr::width(rest);
            } else {
                line.push_str(word);
                w += ww;
            }
        }
        out.push(line);
    }
    out
}

fn render_scrollable(
    title: &str,
    source: &[String],
    scroll: &mut usize,
    width: usize,
    height: usize,
    footer: &str,
) -> Vec<Line<'static>> {
    let has_title = !title.is_empty();
    let body_h = height.saturating_sub(if has_title { 3 } else { 1 }).max(1);
    let wrap_w = width.saturating_sub(2).max(1);
    let mut wrapped: Vec<String> = Vec::new();
    for l in source {
        wrapped.extend(wrap_text(l, wrap_w));
    }
    let max_scroll = wrapped.len().saturating_sub(body_h);
    *scroll = (*scroll).min(max_scroll);
    let view: Vec<&String> = wrapped.iter().skip(*scroll).take(body_h).collect();
    let mut lines: Vec<Line> = Vec::new();
    if has_title {
        lines.push(Line::from(Span::styled(
            clip_text(&sanitize_display(title), width),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            "─".repeat(width),
            Style::default().add_modifier(Modifier::DIM),
        )));
    }
    for v in view {
        lines.push(Line::from(clip_text(&sanitize_display(v), width)));
    }
    while lines.len() < height.saturating_sub(1) {
        lines.push(Line::from(""));
    }
    let pos = if wrapped.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", (*scroll + 1).min(wrapped.len()), wrapped.len())
    };
    let footer_clip = clip_text(
        &sanitize_display(footer),
        width.saturating_sub(UnicodeWidthStr::width(pos.as_str()) + 2),
    );
    let pad = width.saturating_sub(
        UnicodeWidthStr::width(footer_clip.as_str()) + UnicodeWidthStr::width(pos.as_str()),
    );
    lines.push(Line::from(vec![
        Span::styled(footer_clip, Style::default().add_modifier(Modifier::DIM)),
        Span::raw(" ".repeat(pad)),
        Span::styled(pos, Style::default().add_modifier(Modifier::DIM)),
    ]));
    lines.truncate(height);
    lines
}

fn render_forge(app: &mut ForgeTui, frame: &mut ratatui::Frame) {
    let area = frame.area();
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(area);

    // Header: pinned target label + `· ctx` focus marker
    // (tui-surfaces/v1 §4).
    let base_is_panel = matches!(
        app.stack[app.base_pos()],
        FScreen::List(_) | FScreen::Home { .. }
    );
    let focus_tag = if base_is_panel && (app.focus == Focus::Context || app.context_sheet) {
        " · ctx"
    } else {
        ""
    };
    frame.render_widget(
        Paragraph::new(sanitize_display(&format!(
            "Git Forge v{PLUGIN_VERSION} — {}{}",
            app.target_label, focus_tag
        )))
        .style(Style::default().add_modifier(Modifier::BOLD)),
        chunks[0],
    );

    // Body: base view (panels for lists/home, expanded for details)
    // with modal overlays floated on top (tui-surfaces/v1 §2–§3).
    render_forge_body(app, frame, chunks[1]);

    let busy = app
        .busy_label()
        .map(|l| format!(" … {l}"))
        .unwrap_or_default();
    frame.render_widget(
        Paragraph::new(format!(
            " {}{}",
            sanitize_display(&app.status_left),
            sanitize_display(&busy)
        ))
        .style(Style::default().add_modifier(Modifier::DIM)),
        chunks[2],
    );
}

// --- panel / overlay / expanded rendering (tui-surfaces/v1) --------------------

/// Body region dispatcher: a `List`/`Home` base renders `primary` +
/// `context` panels, a `Detail` base renders the `expanded` view; a
/// modal overlay (prompt/confirm/select) floats on top of whichever
/// base is showing.
fn render_forge_body(app: &mut ForgeTui, frame: &mut ratatui::Frame, body: Rect) {
    let base = app.base_pos();
    if matches!(app.stack[base], FScreen::Detail(_)) {
        app.panels = None;
        if let FScreen::Detail(d) = &mut app.stack[base] {
            render_forge_detail(d, frame, body);
        }
    } else {
        render_forge_panels(app, frame, body);
    }
    if ForgeTui::is_overlay(app.current()) {
        render_forge_overlay(app, frame, body);
    }
}

/// `expanded` view (tui-surfaces/v1 §3): bordered full-body frame
/// around the scrollable payload viewer; the border carries the
/// title and the last inner row keeps the position indicator.
fn render_forge_detail(d: &mut FDetailScreen, frame: &mut ratatui::Frame, area: Rect) {
    let title = clip_text(
        &sanitize_display(&d.title),
        area.width.saturating_sub(14) as usize,
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" expanded — {title} "));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let source: Vec<String> = match d.phase {
        DetailPhase::Loading => vec!["loading…".to_string()],
        DetailPhase::Error => {
            let (kind, msg) = d
                .error
                .clone()
                .unwrap_or((None, "unknown error".to_string()));
            forge_error_lines(kind.as_deref(), &msg)
        }
        DetailPhase::Ready => d.lines.clone(),
    };
    let footer = if d.phase == DetailPhase::Error {
        "R — retry · esc — back".to_string()
    } else {
        d.footer.clone()
    };
    let lines = render_scrollable(
        "",
        &source,
        &mut d.scroll,
        inner.width as usize,
        inner.height as usize,
        &footer,
    );
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// `primary` list/home + `context` inspector: docked when wide, an
/// on-demand sheet when narrow (tui-surfaces/v1 §3/§6). Records panel
/// geometry for mouse hit-testing.
fn render_forge_panels(app: &mut ForgeTui, frame: &mut ratatui::Frame, body: Rect) {
    let card = app.context_card();
    let layout = shell::context_layout(body, CONTEXT_BREAKPOINT_COLS, CONTEXT_COLS);
    let mut panels = PanelRects {
        primary_inner: body,
        context_inner: None,
        context_docked: false,
        list_top: 0,
        list_chrome: 0,
        list_rows: 0,
    };
    match layout {
        shell::PanelLayout::Docked { primary, context } => {
            panels.context_docked = true;
            panels.primary_inner = render_forge_primary(
                app,
                frame,
                primary,
                app.focus == Focus::List,
                &mut panels,
            );
            let (title, lines) = card.unwrap_or_else(|| ("context".to_string(), Vec::new()));
            panels.context_inner = Some(render_forge_context(
                frame,
                context,
                app.focus == Focus::Context,
                title,
                lines,
                &mut app.context_scroll,
            ));
        }
        shell::PanelLayout::Narrow { primary } => {
            let primary_focused = app.focus == Focus::List && !app.context_sheet;
            panels.primary_inner =
                render_forge_primary(app, frame, primary, primary_focused, &mut panels);
            if app.context_sheet {
                match shell::sheet_rect(body, CONTEXT_COLS) {
                    Some(sheet) => {
                        frame.render_widget(Clear, sheet);
                        let (title, lines) =
                            card.unwrap_or_else(|| ("context".to_string(), Vec::new()));
                        panels.context_inner = Some(render_forge_context(
                            frame,
                            sheet,
                            true,
                            title,
                            lines,
                            &mut app.context_scroll,
                        ));
                    }
                    None => {
                        // Too small for a sheet — close it honestly.
                        app.context_sheet = false;
                        app.focus = Focus::List;
                    }
                }
            }
        }
    }
    // Reset focus state that outlived its panel.
    if app.focus == Focus::Context && panels.context_inner.is_none() {
        app.focus = Focus::List;
        app.context_sheet = false;
    }
    app.panels = Some(panels);
}

/// `primary` panel: bordered block whose border style marks focus.
/// Handles both the `Home` picker and `List` screens; records
/// hit-test geometry into `panels` and returns the inner content
/// rect.
fn render_forge_primary(
    app: &mut ForgeTui,
    frame: &mut ratatui::Frame,
    area: Rect,
    focused: bool,
    panels: &mut PanelRects,
) -> Rect {
    let border_style = if focused {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    let base = app.base_pos();
    match &mut app.stack[base] {
        FScreen::Home { cursor } => {
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(format!(" forge — {} ", FORGE_HOME_ITEMS.len()));
            let inner = block.inner(area);
            frame.render_widget(block, area);
            panels.primary_inner = inner;
            panels.list_rows = FORGE_HOME_ITEMS.len();
            let mut lines: Vec<Line> = Vec::new();
            for (i, (label, detail)) in FORGE_HOME_ITEMS.iter().enumerate() {
                let sel = i == *cursor;
                let style = if sel {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled(if sel { "❯ " } else { "  " }, style),
                    Span::styled(sanitize_display(label), style),
                    Span::styled(
                        format!("  {detail}"),
                        Style::default().add_modifier(Modifier::DIM),
                    ),
                ]));
            }
            frame.render_widget(Paragraph::new(lines), inner);
            inner
        }
        FScreen::List(list) => render_forge_list_panel(list, frame, area, border_style, panels),
        _ => area,
    }
}

/// `primary` panel body for an `FListScreen`: the border title
/// carries kind/state/count, the filter draft and position
/// indicator stay as chrome rows, and loading/error phases render
/// inside the same panel. Records hit-test geometry into `panels`.
fn render_forge_list_panel(
    list: &mut FListScreen,
    frame: &mut ratatui::Frame,
    area: Rect,
    border_style: Style,
    panels: &mut PanelRects,
) -> Rect {
    let filtered = list.filtered_indices();
    let n = filtered.len();
    let panel_title = forge_panel_title(list);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(format!(" {} — {} ", sanitize_display(&panel_title), n));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    panels.primary_inner = inner;
    panels.list_top = 0;
    panels.list_chrome = 0;
    panels.list_rows = 0;

    let inner_w = inner.width as usize;
    let inner_h = inner.height as usize;
    let mut lines: Vec<Line> = Vec::new();
    match list.phase {
        LoadPhase::Loading => {
            let label = match list.kind {
                ListKind::Prs => format!("loading pull requests ({})…", list.state),
                ListKind::Issues => format!("loading issues ({})…", list.state),
                ListKind::Comments => {
                    format!("loading comments for pr #{}…", list.pr_number.unwrap_or(0))
                }
                ListKind::Logs => {
                    if list.log_mode == LogMode::Jobs {
                        format!(
                            "loading jobs for run #{}…",
                            list.current_run_id.clone().unwrap_or_else(|| "?".into())
                        )
                    } else {
                        format!("loading runs for pr #{}…", list.pr_number.unwrap_or(0))
                    }
                }
            };
            lines.push(Line::from(Span::styled(
                label,
                Style::default().add_modifier(Modifier::DIM),
            )));
        }
        LoadPhase::Error => {
            let (kind, msg) = list
                .error
                .clone()
                .unwrap_or((None, "unknown error".to_string()));
            lines.push(Line::from(Span::styled(
                "failed to load",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )));
            for l in forge_error_lines(kind.as_deref(), &msg) {
                lines.push(Line::from(Span::styled(
                    clip_text(&sanitize_display(&l), inner_w),
                    Style::default().fg(Color::Red),
                )));
            }
            lines.push(Line::from(Span::styled(
                "R — retry · p — set pane · esc — back",
                Style::default().add_modifier(Modifier::DIM),
            )));
        }
        LoadPhase::Ready => {
            if filtered.is_empty() {
                lines.push(Line::from(Span::styled(
                    "  (empty)",
                    Style::default().add_modifier(Modifier::DIM),
                )));
                let empty = match list.kind {
                    ListKind::Prs => "no pull requests",
                    ListKind::Issues => "no issues",
                    ListKind::Comments => "no comments",
                    ListKind::Logs => "no entries",
                };
                lines.push(Line::from(empty));
            } else {
                let chrome = usize::from(list.filter_active || !list.committed_filter.is_empty());
                // Reserve the last inner row for the position indicator.
                let visible = inner_h.saturating_sub(chrome + 1).max(1);
                if list.cursor < list.scroll_top {
                    list.scroll_top = list.cursor;
                }
                if list.cursor >= list.scroll_top + visible {
                    list.scroll_top = list.cursor + 1 - visible;
                }
                list.scroll_top = list.scroll_top.min(n.saturating_sub(visible));
                panels.list_top = list.scroll_top;
                panels.list_chrome = chrome;
                panels.list_rows = visible;

                if chrome == 1 {
                    let q = if list.filter_active {
                        list.filter_draft.clone()
                    } else {
                        list.committed_filter.clone()
                    };
                    lines.push(Line::from(Span::styled(
                        format!(" /{}", sanitize_display(&q)),
                        Style::default().add_modifier(Modifier::DIM),
                    )));
                }
                for i in 0..visible.min(n.saturating_sub(list.scroll_top)) {
                    let idx = filtered[list.scroll_top + i];
                    let item = &list.items[idx];
                    let is_sel = list.scroll_top + i == list.cursor;
                    let style = if is_sel {
                        Style::default().add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    lines.push(Line::from(vec![
                        Span::styled(if is_sel { "❯ " } else { "  " }, style),
                        Span::styled(
                            clip_text(
                                &sanitize_display(&item.label),
                                inner_w.saturating_sub(2),
                            ),
                            style,
                        ),
                    ]));
                }
                lines.push(Line::from(Span::styled(
                    format!("  {}/{}", list.cursor + 1, n),
                    Style::default().add_modifier(Modifier::DIM),
                )));
            }
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
    inner
}

/// Border title for a list panel: kind + active filters.
fn forge_panel_title(list: &FListScreen) -> String {
    let pr = || {
        list.pr_number
            .map(|n| n.to_string())
            .unwrap_or_else(|| "?".into())
    };
    match list.kind {
        ListKind::Prs => format!("prs ({})", list.state),
        ListKind::Issues => format!("issues ({})", list.state),
        ListKind::Comments => format!("comments — pr #{}", pr()),
        ListKind::Logs => match list.log_mode {
            LogMode::Runs => format!("runs — pr #{}", pr()),
            LogMode::Jobs => format!(
                "jobs — run {}",
                list.current_run_id.clone().unwrap_or_else(|| "?".into())
            ),
        },
    }
}

/// Key-hint line for a list kind (shown at the bottom of the context
/// card).
fn forge_list_hint(kind: ListKind) -> &'static str {
    match kind {
        ListKind::Prs => "enter open · s state · n create · / filter · R refresh · esc back",
        ListKind::Issues => {
            "enter open · s state · l labels · n create · / filter · R refresh · esc back"
        }
        ListKind::Comments => "enter view · r reply (line) · / filter · R refresh · esc back",
        ListKind::Logs => "enter drill down · R refresh · esc back",
    }
}

/// `context` panel: bordered inspector card for the base view's
/// selection, scrollable via `scroll` (tui-surfaces/v1 §3). Long lines
/// are wrapped so required info is never clipped (§7). Returns the
/// inner content rect.
fn render_forge_context(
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
        .title(format!(" context — {} ", sanitize_display(&title)));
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

/// Centered modal chrome shared by all overlays: Clear + bordered
/// block + content-sized paragraph (tui-surfaces/v1 §3).
fn forge_overlay_box(
    frame: &mut ratatui::Frame,
    body: Rect,
    width: u16,
    title: &str,
    text: Vec<Line>,
) {
    let height = (text.len() as u16 + 2).clamp(4, body.height);
    let rect = shell::overlay_rect(body, width, height);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(sanitize_display(title));
    let inner = block.inner(rect);
    frame.render_widget(Clear, rect);
    frame.render_widget(block, rect);
    frame.render_widget(Paragraph::new(text), inner);
}

/// Modal overlays (tui-surfaces/v1 §3): prompt / confirm / select,
/// floated over the base view. Consequence and required text is
/// wrapped, never clipped.
fn render_forge_overlay(app: &mut ForgeTui, frame: &mut ratatui::Frame, body: Rect) {
    match app.current_mut() {
        FScreen::Prompt(p) => {
            let text = vec![
                Line::from(Span::styled(
                    sanitize_display(&p.label),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(format!("> {}█", sanitize_display(&p.draft))),
                Line::from(Span::styled(
                    "enter submit · esc cancel",
                    Style::default().add_modifier(Modifier::DIM),
                )),
            ];
            forge_overlay_box(frame, body, 72, "git forge", text);
        }
        FScreen::Confirm(c) => {
            let mut text = vec![
                Line::from(Span::styled(
                    sanitize_display(&c.title),
                    Style::default().add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for l in &c.target {
                text.push(Line::from(sanitize_display(l)));
            }
            text.push(Line::from(""));
            for l in wrap_text(&sanitize_display(&c.consequence), 74) {
                text.push(Line::from(l));
            }
            let hint_style = if c.danger {
                Style::default().fg(Color::Red).add_modifier(Modifier::DIM)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            };
            text.push(Line::from(Span::styled(
                format!(
                    "enter/y {} · esc/{} cancel",
                    c.confirm_label, c.cancel_label
                ),
                hint_style,
            )));
            forge_overlay_box(frame, body, 78, "confirm", text);
        }
        FScreen::Select(s) => {
            let n = s.items.len();
            let height = (n as u16 + 5).clamp(6, body.height);
            let rect = shell::overlay_rect(body, 64, height);
            let block = Block::default()
                .borders(Borders::ALL)
                .title(sanitize_display(&s.title));
            let inner = block.inner(rect);
            frame.render_widget(Clear, rect);
            frame.render_widget(block, rect);

            let mut lines: Vec<Line> = Vec::new();
            let visible = (inner.height as usize).saturating_sub(3).max(1);
            // Cursor-anchored window (`FSelectScreen` keeps no scroll
            // state; flow selects are small enough for this).
            let start = if n <= visible {
                0
            } else {
                s.cursor
                    .saturating_sub(visible - 1)
                    .min(n.saturating_sub(visible))
            };
            for i in start..(start + visible).min(n) {
                let item = &s.items[i];
                let is_sel = i == s.cursor;
                let style = if is_sel {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                lines.push(Line::from(vec![
                    Span::styled(if is_sel { "❯ " } else { "  " }, style),
                    Span::styled(sanitize_display(&item.label), style),
                    Span::styled(
                        format!("  {}", sanitize_display(&item.detail)),
                        Style::default().add_modifier(Modifier::DIM),
                    ),
                ]));
            }
            if n > visible {
                lines.push(Line::from(Span::styled(
                    format!("  {}/{}", s.cursor + 1, n),
                    Style::default().add_modifier(Modifier::DIM),
                )));
            }
            lines.push(Line::from(Span::styled(
                "j/k move · enter choose · esc cancel",
                Style::default().add_modifier(Modifier::DIM),
            )));
            frame.render_widget(Paragraph::new(lines), inner);
        }
        _ => {}
    }
}


// ===========================================================================
// openExternal port (argv array + scrubbed env, safety.ts semantics)
// ===========================================================================

fn open_external(target: &str) -> Result<(), String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("invalid-target".to_string());
    }
    let is_url = trimmed.contains("://");
    let is_path = Path::new(trimmed).is_absolute();
    if !is_url && !is_path {
        return Err("invalid-target".to_string());
    }
    #[cfg(target_os = "macos")]
    let argv: Vec<String> = vec!["open".to_string(), trimmed.to_string()];
    #[cfg(target_os = "windows")]
    let argv: Vec<String> = vec![
        "cmd.exe".to_string(),
        "/c".to_string(),
        "start".to_string(),
        String::new(),
        trimmed.to_string(),
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    let argv: Vec<String> = vec!["xdg-open".to_string(), trimmed.to_string()];

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear();
    for key in ["PATH", "HOME", "USER", "LOGNAME", "LANG", "TMPDIR"] {
        if let Ok(v) = std::env::var(key) {
            cmd.env(key, v);
        }
    }
    cmd.env(
        "LANG",
        std::env::var("LANG").unwrap_or_else(|_| "C.UTF-8".into()),
    );
    cmd.spawn()
        .map(|_| ())
        .map_err(|e| format!("spawn-failed: {e}"))
}

// ===========================================================================
// Entry
// ===========================================================================

const FORGE_USAGE: &str = r#"rebuildup.git forge TUI — GitHub PR/issue browser (herdr-plugins.tui/v1)

usage:
  git tui forge [main|open] [--cwd DIR]
  git tui forge --help

commands:
  main (default)  interactive PR/issue browser pane entrypoint
  open            open-forge action helper: plugin.pane.open (tab) for the forge TUI
"#;

/// `git tui forge ...` entrypoint; returns the process exit code.
pub fn run_forge_tui(args: &[String]) -> i32 {
    let mut command = "main".to_string();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "open" | "main" => command = a.clone(),
            "help" | "--help" | "-h" => {
                print!("{FORGE_USAGE}");
                return 0;
            }
            "--cwd" => {
                i += 1; // value ignored: target comes from pinned context
            }
            _ if a.starts_with("--cwd=") => {}
            _ => {
                eprintln!("git-tui-forge: unknown argument: {a}");
                return 2;
            }
        }
        i += 1;
    }
    if command == "open" {
        return run_open();
    }
    forge_main()
}

fn forge_main() -> i32 {
    let pinned = resolve_pinned_target();

    if !io::stdin().is_terminal() {
        return render_plain_list(&pinned);
    }

    // Capability document for mutation gating (fail closed on error).
    let capability = run_domain(&["capability".to_string()], CAPABILITY_TIMEOUT_MS).ok();

    let mut tui = ForgeTui::new(pinned);
    tui.capability = capability;
    if tui.forge.pane_id.is_none() {
        tui.set_status("no pane pinned — press p to set a pane id (its cwd resolves the repo)");
    }

    if crossterm::terminal::enable_raw_mode().is_err() {
        eprintln!("git-tui-forge: could not enable raw mode");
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
            eprintln!("git-tui-forge: {err}");
            return 1;
        }
    };

    let result = (|| -> io::Result<()> {
        loop {
            tui.poll_tasks();
            terminal.draw(|frame| render_forge(&mut tui, frame))?;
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
            let _ = writeln!(io::stderr(), "git forge tui exited");
            0
        }
        Err(err) => {
            eprintln!("git-tui-forge: {err}");
            1
        }
    }
}

/// Plain-text fallback for non-TTY stdin (pipes/CI): honest, read-only.
fn render_plain_list(target: &ForgePinned) -> i32 {
    let Some(pane) = &target.origin_pane_id else {
        println!(
            "git forge tui: no pane pinned — launch from a pane context (or set HERDR_TUI_PANE_ID)\n\
             hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: git pr list <pane_id>"
        );
        return 0;
    };
    let mut failures = 0;
    match run_domain(
        &[
            "pr".into(),
            "list".into(),
            pane.clone(),
            "--state".into(),
            "open".into(),
            "--limit".into(),
            "30".into(),
        ],
        CLI_TIMEOUT_MS,
    ) {
        Ok(payload) => {
            let repo = fmt(payload.get("repo"));
            println!("prs ({repo}):");
            let prs = as_records(payload.get("prs"));
            if prs.is_empty() {
                println!("  (none)");
            }
            for pr in &prs {
                let v = Value::Object((*pr).clone());
                let draft = if bool_at(&v, "isDraft") || bool_at(&v, "is_draft") {
                    " [draft]"
                } else {
                    ""
                };
                println!(
                    "  #{} {} ({}){}",
                    fmt(v.get("number")),
                    fmt(v.get("title")),
                    fmt(v.get("state")).to_lowercase(),
                    draft
                );
            }
        }
        Err(err) => {
            failures += 1;
            eprintln!("pr list failed ({}): {}", err.kind, err.message);
        }
    }
    match run_domain(
        &[
            "issue".into(),
            "list".into(),
            pane.clone(),
            "--state".into(),
            "open".into(),
            "--limit".into(),
            "30".into(),
        ],
        CLI_TIMEOUT_MS,
    ) {
        Ok(payload) => {
            let repo = fmt(payload.get("repo"));
            println!("issues ({repo}):");
            let issues = as_records(payload.get("issues"));
            if issues.is_empty() {
                println!("  (none)");
            }
            for issue in &issues {
                let v = Value::Object((*issue).clone());
                println!(
                    "  #{} {} ({})",
                    fmt(v.get("number")),
                    fmt(v.get("title")),
                    fmt(v.get("state")).to_lowercase()
                );
            }
        }
        Err(err) => {
            failures += 1;
            eprintln!("issue list failed ({}): {}", err.kind, err.message);
        }
    }
    println!("hint: run inside a herdr pane (or a TTY) for the interactive TUI; CLI: git <cmd>");
    if failures > 0 {
        1
    } else {
        0
    }
}
