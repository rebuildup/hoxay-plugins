# Automations TUI — panel-centric surface verification (#400)

Sixth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), and the
checkpoints browser (#399). The `automations tui main` browser was
migrated to `herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/automations/src/tui.rs` keeps its screen-stack controller,
in-process CLI task runner, revalidation, pending-mutation confirm
flow, guided create/edit wizards, and capability-gated mutations, but
rendering and input now follow the contract's panel kinds:

| Contract kind | Automations surface |
| --- | --- |
| `primary` | the top list screen — task registry (`TaskList`) and run history (`Runs`, global or per-task); `/` filter, position indicator, enabled/missed badges, disabled-with-reason rows |
| `context` | docked right-hand inspector for the top screen's selection (wide) or a right-edge sheet (narrow, < 92 cols): task card (schedule/destination/driver/next run/misfire) or run card (run_id/trigger/status/timestamps/error); list header facts (task count, pinned target, task filter) ride at the top of the card; long lines wrapped, never clipped |
| `expanded` | `TaskDetail` (task header + recent runs + verbs), `Drivers` (driver diagnostics + schedule-status probe), and `Scroll` run-detail pages — now bordered full-body `expanded —` frames with position indicator |
| `overlay` | centered modals: text prompts and select pickers inside the guided create/edit wizards, plus confirm boxes (consequence wrapped, danger styling, focus toggle) — rendered over the panels |
| `command` | not used; recorded as absent in `tui_surface.panels` |

The built-in two-column detail pane inside `SelectList::render` is
bypassed on panel surfaces via the new `render_list_only` (the
`context` panel carries the selection detail instead); the modal
select pickers keep the classic render. The local `SelectList`
gained the accessors mouse hit-testing needs (`scroll_top`,
`filtered_len`, `filter_line_visible`, `set_cursor_filtered`,
`nudge_clamped`, `filtering`).

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context panel; primary-focused keys move the selection. Verbs
  (`enter`, `n/H/d/r/R` on the list; `e/t/x/v/c/D/R` on detail;
  `s/i/u/t/w/R` on drivers) always act on the primary selection
  regardless of focus.
- `Esc` steps back one level: sheet → unfocus → pop screen → quit at
  the root list.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel (or any expanded scroll
  view). Modal overlays and the running-task state ignore the
  pointer.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/automations-tui/drive.py` (pyte PTY driver;
scenarios `main`, `subviews`, `overlay`, `narrow`, `mouse`) against a
scratch state dir (`/tmp/auto-tui-state/state.json`: 4 tasks —
interval, fixed_time+weekdays, disabled once, event — seeded via real
`automations create` runs; one `fire` recorded a real failed run and
the owed-window derivation materialized missed runs;
`HERDR_PLUGIN_STATE_DIR` / `HERDR_PLUGIN_CONFIG_DIR` pointed at
throwaway dirs, no herdr socket). Reads are state-file backed;
`capability` fails closed so mutations stay gated — the create-name
prompt overlay opens but is never submitted. Rendered screens and raw
PTY transcripts are committed under `docs/verification/automations-tui/`:

- `main-01..06`: docked panels on the task list, selection move,
  context focus (`· ctx` status marker) + context scroll (`1/3` →
  `3/3` position hint), expanded task detail with real header +
  recent-runs body, Esc step-back.
- `subviews-01..03`: `H` → runs panels (13 rows: 1 stored failed +
  12 derived missed) with per-run context card → `enter` → expanded
  run detail showing the honest `destination_unavailable` error →
  `d` → expanded drivers diagnostics.
- `overlay-01..03`: create-name prompt floats centered over the
  panels; typed draft renders; Esc cancels the wizard — no mutation.
- `narrow-01..04`: 70-col no-sheet, sheet open via Tab (`· ctx`
  marker), sheet closed via Esc, re-widened to 120 cols → docked
  context restored.
- `mouse-01..04`: click selects the second task row, wheel moves the
  selection (skipping the disabled row, clamped at the end),
  context-panel click focuses it (`· ctx`).

## Performance non-regression

- `107-400_automations_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 4.6 ms, data_usable p50
  ~207 ms (dominated by the startup `capability` document probe —
  the same cost the legacy surface paid).
- `108-400_automations_tui_key.json` — key→render latency, 60 samples:
  settled p95 0.72 ms, p99 0.76 ms vs the #298 budget p95 ≤ 16 ms,
  p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.automations"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#400`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- No `command` palette panel (contract-legal subset).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- The modal select pickers keep the classic list render inside their
  overlays — overlays are exempt from the primary/context split.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked by program #392 (#401–#408, #412, #413).
