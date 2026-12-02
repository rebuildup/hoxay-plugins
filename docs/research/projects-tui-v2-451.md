# projects TUI v2 IA mapping — issue #451

Program #392 rollout, plugin `rebuildup.projects`. This ticket covers
BOTH interactive surfaces: `projects tui` (registry browser, was
#398) and `projects tui-scripts` (script-first surface, was #413).
GUI counterparts: `hoxay/src/components/ProjectsSurface.tsx` and
`ProjectScriptsSurface.tsx`.

## GUI operation model (observed)

`ProjectsSurface` is a **registry + detail operations page**:

- project list rows (title, id, repo count, pinned/archived badges) —
  click selects
- detail pane per project: header with flag toggles (**pin /
  archive** buttons), repo membership section with **add repo /
  remove repo**, links into **settings** and **scripts** sections,
  live repo state (branch/dirty/worktrees)
- register / discover flows are dialogs; archived toggle is a filter

`ProjectScriptsSurface` is a **script console**:

- target picker (project / repo path / all runs)
- script list rows (name, command, source) — click selects
- selected-script action row — **Run** button (confirm dialog),
  link to **runs/results**
- run rows (run id, script, result badge) — click opens run detail
  with **stop / logs / refresh** actions

## v2 mapping — `projects tui` (registry)

- **Console** — title `projects N/M` (filtered/loaded counts) +
  chips `[ register ] [ discover ] [ archived ] [ refresh ]`
  mirroring the GUI's register/discover dialogs, archived filter,
  and refresh; selected-project summary row
  (`id — N repos · pinned|unpinned · active|archived`).
- **Item rows** — `❯`/`  ` with per-row hit regions; click moves the
  cursor (same as v1), Enter opens the detail overlay.
- **Detail overlay** — expanded bordered view with an action-chip
  row `[ edit ] [ pin ] [ archive ] [ +repo ] [ -repo ] [ scripts ]
  [ settings ] [ reload ]` mirroring the GUI detail pane's flag
  buttons, repo membership actions, and section links; the full
  `project_detail_body` (repos, live repo state, key hints) is
  unchanged below the chips.
- **Settings / Scripts consoles** — pushed surfaces get the same
  console treatment: `settings — <id>` list (Enter edits a value),
  `scripts — <id>` with `[ run ] [ runs ]` chips.
- **Modals** — Prompt (shared `render_prompt_box`), Select (bordered
  overlay + `Clear`, per-row hit regions via `SelectList::render_panel`),
  Confirm (shared `render_confirm_box`, which now returns button
  rects for hit registration).

## v2 mapping — `projects tui-scripts`

- **Target console** — `choose target N/M` + `[ refresh ]` chip;
  rows are project / `repo path…` / `all runs` choices.
- **Script-list console** — `scripts — <target>` + `[ run ] [ runs ]
  [ refresh ]` chips mirroring the GUI action row; summary shows the
  selected script's command/source.
- **Runs console** — `runs — <label>` + `[ refresh ]`; summary shows
  the selected run's id/script/result.
- **Paged overlay** — script detail stays a read-only expanded view.
- **Run-detail overlay** — expanded view gains `[ stop ] [ logs ]
  [ refresh ]` chips mirroring the GUI run actions (same
  `KeyAct::RunStop/RunLogs/RunRefresh` paths, capability-gated
  confirm flows unchanged).
- **Modals** — repo-path prompt, repo-pick select, run/stop confirm
  all bordered with hit regions.

## Removed v1 machinery

Both files: `Focus`/`PanelRects`/`CONTEXT_*` consts, `render_panels`,
`render_primary`, `panel_title`, `top_panel_ready`, `top_list_state`,
`top_filtering`, `panel_key`, `toggle_focus`, `scroll_context`,
`context_card`, `project_card_lines`, `render_context_panel`,
`is_panel_screen`, the context sheet, and the `shell::` layout calls.
`SelectList::render_panel` (geometry-returning render) and
`SelectList::item_at_filtered` were added to `tui_support.rs`;
`chip_row` was promoted there for sharing; `render_confirm_box` now
returns `(confirm_rect, cancel_rect)` for mouse hit registration.

## Evidence

- `spikes/projects-tui/drive.py` scenarios `main` / `subviews` /
  `overlay` / `narrow` / `mouse` (pyte PTY driver, scratch registry
  `/tmp/projects-tui-state` + `/tmp/projects-tui-config`).
- `spikes/projects-scripts-tui/drive.py` scenarios `main` /
  `allruns` / `overlay` / `narrow` / `mouse`.
- Perf baselines `149-451-projects-tui-v2-key.json` (settled p95
  0.45 ms) and `150-451-projects-scripts-tui-v2-key.json` (settled
  p95 1.16 ms) vs the #298 budget p95 ≤ 16 ms / p99 ≤ 33 ms — PASS,
  0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.projects"]
.tui_surface` updated to `herdr-plugins.tui-surfaces/v2` covering
both surfaces; `docs/program/tui-coverage.md` plugin table updated.
