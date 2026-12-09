# Projects Scripts TUI — panel-centric surface verification (#413)

Sixteenth and final rollout ticket of the panel-centric TUI program
(#392), after the inbox proof (#394), the mcp diagnostics surface
(#409), the git surfaces (#397 main, #412 forge), the projects
registry surface (#398), the checkpoints browser (#399), the
automations browser (#400), the conversations browser (#401), the
usage reports surface (#402), the controls agent browser (#403),
the handoff browser (#404), the textgen console (#405), the
artifacts browser (#406), the secrets bindings browser (#407), and
the machines inventory (#408). The `projects tui-scripts` surface —
the dedicated script-first browser shipped in #241 — was migrated
to `herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038). #398 deliberately
scoped itself to `tui.rs` (registry); this ticket completes the
plugin.

## What changed

`plugins/projects/src/tui_scripts.rs` uses the same architecture
as the registry surface it sits beside: a screen stack
(`Target` / `ScriptList` / `Runs` list surfaces, `Paged` /
`RunDetail` scroll views) plus a separate `Modal` (repo-path
prompt, repo picker `Select`, run/stop `Confirm`). Rendering and
input now follow the contract's panel kinds:

| Contract kind | Scripts surface |
| --- | --- |
| `primary` | the active list — `choose target` (projects + `repo path…` + `all runs`), `scripts — <target>`, or `runs — <filter>` bordered panel with list-only rows (no inline detail column); loading/error phases render inside the same panel while not `Ready` |
| `context` | docked right-hand inspector for the selected item (wide) or a right-edge sheet (narrow, < 92 cols): project card for target entries, target+repo+script metadata for script rows, run summary (result/exit/repo/pane/started) for run rows, plus key hints |
| `expanded` | `Paged` (script detail, run logs) and `RunDetail` — bordered full-body `expanded —` frames keeping the `n/max` position footer |
| `overlay` | `Modal` — repo-path prompt, multi-repo picker `Select`, run/stop `Confirm` — centered over the suspended primary+context panels |
| `command` | not used |

`App` gained `focus`, `context_scroll`, `context_sheet`, and
`panels: Option<PanelRects>`; `push()`/`pop()` wrap every stack
mutation and reset panel state so a stale sheet cannot leak across
views. `panel_key` intercepts Tab (focus cycling / sheet toggle),
context-panel j/k/PgUp/PgDn scrolling, and Esc step-back (sheet →
unfocus → screen back) before the existing `screen_key_action`
dispatch; `top_filtering()` keeps `/`-filter keystrokes inside the
list. `handle_mouse` implements SGR click-to-select,
wheel-scroll (focused panel or expanded view), and
context-panel click-to-focus — every pointer op has a keyboard
equivalent. `render_context_panel` and the panel renderers are the
same recipe as `tui.rs` (#398); `SelectList`'s
`render_list_only`/`scroll_top`/`filter_line_visible`/`filtered_len`/
`nudge_clamped`/`set_cursor_filtered` helpers added for #398 are
reused unchanged.

Domain behavior is unchanged: `cli::run_args` in-process dispatch,
`mutation_allowed` gating for `scripts run`/`stop`, the
confirm-gated flows, multi-repo `ui.select` repo picker,
`pending_repo_pick` continuation, honest `running`/`unknown`
run-result rendering, non-TTY plain-list fallback, and the
synchronous `capability` probe before startup.

## Evidence

Visual verification used the scratch registry seeded for #398
(`state.json`: alpha multi-repo pinned, beta single-repo, gamma
archived) plus fixtures added for this surface:
`/tmp/projects-tui-config/config.json` (`defaultScripts` ×4 — the
env-default resolution layer, valid `icon` enum values) and
`/tmp/projects-tui-state/runs.json` (3 run records: succeeded /
running / failed) with one captured log file. Harness:
`spikes/projects-scripts-tui/drive.py` (pyte screen model,
env-scrubbed `HERDR_*`, release binary
`target/release/projects tui-scripts main`).

- `main` — target panels with project context card, Tab context
  focus + scroll, script list panels tracking selection, expanded
  script detail, `x` run confirm overlay over the panels, runs
  panels → expanded run detail → expanded logs view (honest
  "no log captured" for the log-less record). Snaps `main-01..11`.
- `allruns` — `all runs` target → unfiltered `scripts results`
  across projects (3 runs), context card per run. Snaps
  `allruns-01..03`.
- `overlay` — `repo path…` → prompt overlay over suspended panels,
  draft edit, Esc cancel (nothing submitted). Snaps `overlay-01..03`.
  (The multi-repo project picker `Select` overlay was also
  exercised incidentally — see below.)
- `narrow` — 70x14: context collapses to a right-edge sheet, `1/6`
  → `2/6` scroll observed, Esc closes, widening restores docking.
  Snaps `narrow-01..05`.
- `mouse` — click selects a target row, wheel moves the cursor,
  context-panel click focuses (`· ctx` status marker), click+Enter
  opens the script list, second click+Enter opens expanded detail.
  Snaps `mouse-01..07`.

Notes recorded honestly:

- During scenario development the multi-repo repo picker
  (`pick repo for scripts target`) appeared when Enter landed on
  the two-repo `alpha` project — evidence that the `Select` modal
  overlay renders correctly over the panels (kept in
  `allruns-02/03` typescripts before the scenario was corrected to
  target `all runs` deterministically).
- The expanded script-detail fixture is shorter than the viewport,
  so the post-wheel snap is byte-identical to the pre-wheel snap —
  wheel scroll on expanded views shares the same `scroll` path as
  the keyboard binding and the list-level wheel evidence; recorded
  rather than manufactured.
- `SelectList::move_cursor` wraps at both ends — scenario scripts
  must count moves modulo list length (a 5-item list needs 4 `j`s
  to reach the last item, not 5).

## Performance

Probes in `docs/verification/performance-baseline/native-performance-baseline/`:

- `127-413_projects_scripts_tui_panel.json` — first_byte p50 2.8 ms
  / p95 3.1 ms; data_usable p50 104.4 ms / p95 205.2 ms. Unlike the
  registry surface, `tui-scripts main` runs a synchronous
  `capability` probe plus the `list --all` task before first paint;
  data_usable therefore includes that startup work — directly
  comparable to #398's 107.4/206.7 ms (non-inferior). pgid peak RSS
  p50 ≈ 7.4 MB.
- `128-413_projects_scripts_tui_key.json` — key→render
  first_byte/settled p50 0.23 ms / p95 0.99 ms / p99 1.13 ms, 0
  misses over 300 samples — inside the 16 ms p95 / 33 ms p99 budget
  (tui-surfaces/v1 §perf) and better than #398's 1.08 ms p95.

## Coverage

`docs/program/tui-coverage.json` records `tui_surface` for the
projects plugin covering BOTH surfaces (`tui` registry #398 and
`tui-scripts` #413); `tui-coverage.md` row updated. Keyboard-only
operation is preserved (all previous bindings); every pointer
operation has a keyboard equivalent.
