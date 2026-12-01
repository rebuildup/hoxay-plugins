# Automations TUI v2 — IA mapping (#442, `tui-surfaces/v2` rollout)

Status: mapping; implementation follows. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). Reference
implementations: `plugins/git/src/tui.rs` (#430),
`plugins/inbox/src/tui.rs` (#431), `plugins/usage/src/tui.rs` (#438),
`plugins/checkpoints/src/tui.rs` (#440). GUI counterpart:
`rebuildup/hoxay` `src/components/AutomationsSurface.tsx`.

## 1. GUI counterpart and placement

The GUI automations surface is a **single-column task console**:

- Header (`SurfacePanelHeader`): title + description + two icon
  buttons — reconcile (`HistoryIcon`, capability-gated via
  `automationsSupportsMutation(cap, "reconcile")`) and refresh.
- Body: one card per task (`TaskRow`): disclosure chevron, name +
  `automationsScheduleSummary`, destination summary, `next <time>`,
  run count; `StatusBadge`s for `N missed` (warning), `enabled`/
  `disabled`, and driver state; a `driver: <detail>` line; a
  `TaskActions` row (enable/disable toggle, run-now, delete — each
  behind a confirm `Dialog` when mutating); expanding the card
  reveals `TaskRuns` (recent runs with status badges).
- No filter input, no pagination control, no per-task edit form in
  the GUI (creation/editing is out of scope for the surface).

Placement decision (same as git #430 / usage #438 / checkpoints
#440): automations are host-level scheduled work, not per-pane —
`tab` placement is primary (workspace-scale surface), `split`
acceptable. The console renders honestly at any width.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI element (v2 §3.1) |
| --- | --- |
| Task cards + badges | **list rows** with cursor; badges stay glyph+text in the row (`[disabled]`, `N missed`, driver state in detail column) — never color alone |
| Reconcile icon button | **action chip** `[ reconcile ]` (capability-gated; disabled with reason when unsupported) + `c` key |
| Refresh icon button | **action chip** `[ refresh ]` + `r`/`R` keys |
| TaskActions row (toggle/run-now/delete) | per-selected-task **menu** — `[ actions ]` chip + `a` key opens a select overlay with toggle / run now / edit / runs / delete entries; mutating entries route through the existing confirm overlays |
| Expandable card → TaskRuns | `Enter` on a row → **expanded overlay** (TaskDetail, which already embeds recent runs); `v` pushes the full Runs screen |
| Confirm dialogs (delete/toggle/run-now) | **overlay** confirm with clickable `[label]`/`[Esc] cancel` (existing ConfirmModal gains hit rects) |
| Driver lifecycle (install/uninstall/tick/watch) | **expanded overlay** (Drivers screen, unchanged content) reached via `[ drivers ]` chip + `d` key |
| Create/edit wizard | **overlay** flow (existing Select/Prompt modal chain), opened by `[ new ]` chip + `n` key |
| Runs browser | **expanded overlay** (`H` = all runs, `v` = per-task runs), rows clickable, Enter → run-detail scroll overlay |
| `/` filter | kept as keyboard incremental filter (no GUI counterpart — recorded deviation) |

## 3. Per-section composition (narrow-first)

- Header row: `automations — <target>` + right-aligned chips
  `[ refresh ]` `[ reconcile ]` `[ new ]` `[ drivers ]`
  `[ actions ]` (actions disabled until a task is selected).
- Controls row: `/ filter` hint + selected-task summary
  (`name — schedule — next`) so the action target is always visible.
- `list` body: task rows via the existing `SelectList` (label =
  name+id+badges, detail column = schedule/destination/driver/next).
- Expanded overlays keep their v1 content inside the bordered
  overlay rect (same mechanism as checkpoints #440).
- Footer hints: `enter detail · a actions · n new · H runs · d
  drivers · r reload · / filter · j/k move`.

## 4. Deviations from GUI grouping (justified)

- GUI has no create/edit UI; the TUI keeps its wizard (plugin
  capability parity — `n`/`e` are TUI-only, recorded).
- GUI card expansion is inline; TUI uses an expanded overlay for
  detail+runs — same information, auxiliary-width friendly.
- Per-row action buttons collapse into one `[ actions ]` menu on the
  selected row: at 40–80 cols four buttons per row would destroy the
  list; the menu preserves every action + confirm step.
- Reconcile is capability-gated in both; the chip renders disabled
  with the reason in the status line when unsupported.

## 5. State representations

- Task enabled/disabled, missed count, driver state: text badges in
  the row label/detail — never color alone.
- Capability gates: disabled chips/menus carry the reason.
- Errors/loading: existing `loading_error_lines` semantics inside
  the console body and overlays.

## 6. Proof plan

- Coexistence: `tab`/`split` placement — same mechanism as
  `docs/research/tui-v2-coexistence/`.
- Transitions: PTY evidence — chip clicks, actions menu → confirm,
  detail overlay, runs overlay, drivers overlay, wizard prompt,
  narrow widths, mouse parity.
- Independent design review: vision-model pass on captured frames.
- Perf: key→render probe vs v1 baseline.
- Coverage: `tui_surface` v2 fields.

## 7. Implementation notes (as built)

`plugins/automations/src/tui.rs` was rewritten in place (staged splice):

- **Console**: `render()` always renders the task console; every
  non-`TaskList` top screen (detail, runs, drivers, history, edit
  wizard stages) renders as a bordered `expanded` overlay via
  `shell::overlay_rect` + `Clear`, matching checkpoints/usage.
- **Header chips**: `[ actions ] [ drivers ] [ new ] [ reconcile ]
  [ refresh ]`. Vec order is left-to-right display; placement runs
  right-to-left so refresh/reconcile (the GUI header buttons) are the
  last dropped at narrow widths. `[ actions ]` requires a selection and
  needs ≥72 cols; `[ drivers ]` needs ≥56.
- **Task rows**: cursor + name, inline schedule summary, next run,
  run count and last-status badge; rows carry hit regions for
  click-to-select.
- **Actions menu**: `SelectModal` gained a `route: SelectRoute` field
  (9 construction sites updated) so menu picks can target the
  *selected* task rather than `current()`; `open_actions_menu` /
  `task_action` helpers centralize the target. `KeyAct` gained the
  `ReconcileAll` variant used by the reconcile chip.
- **Modals**: select/prompt/confirm renderers upgraded to bordered
  `Clear` overlays with per-row and `[ yes ]`/`[ no ]` click hits
  (hit ids `HIT_MODAL_ITEM_BASE`, `HIT_MODAL_YES/NO`).
- **Removed**: the whole v1 panel machinery (`PanelRects`,
  `render_panels`, `render_context_panel`, `context_card`,
  `panel_key`, `toggle_focus`, `scroll_context`, `filtered_len_top`,
  `nudge_top_list`, `set_cursor_filtered`, `is_panel_screen`,
  `Focus`, `context_sheet`, `context_scroll`,
  `CONTEXT_BREAKPOINT_COLS`, `CONTEXT_COLS`).

## 8. Evidence

`spikes/automations-tui/drive.py` rewritten for v2; 24 artifacts under
`spikes/automations-tui/evidence/` (stale v1 snaps deleted):

- `main` (7 snaps): console chips, selection move, task-detail
  overlay, back-to-console, actions select menu, runs overlay,
  drivers overlay — all exit 0.
- `menus` (4): actions menu → name prompt → draft → cancel.
- `narrow` (4): 70/48/40/120-col console degradation; at 40 cols only
  `[ reconcile ] [ refresh ]` survive, title ellipsizes first.
- `mouse` (5): row click select, wheel scroll, `[ actions ]` chip
  click → menu, menu-item click → edit wizard field picker.
- Perf: `140-442-automations-tui-v2-key.json` — key→render p95 0.69ms
  / p99 0.76ms, 0 misses / 60 samples (budget 16/33ms).
