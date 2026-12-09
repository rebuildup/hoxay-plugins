# Projects registry TUI — panel-centric surface verification (#398)

Fourth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), and the
git main surface (#397). The `projects tui main` registry browser was
migrated to `herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

Scope note: `projects tui-scripts` (the dedicated scripts browser,
`tui_scripts.rs`) is a separate surface and is NOT covered by this
ticket — tracked as a follow-up under program #392.

## What changed

`plugins/projects/src/tui.rs` keeps its screen-stack controller,
in-process CLI task runner, revalidation, and confirm-gated mutation
flows, but rendering and input now follow the contract's panel kinds:

| Contract kind | Projects registry surface |
| --- | --- |
| `primary` | the top list screen — project registry (`ProjectList`), per-project `settings` allow-list, per-project `scripts` list; `/` filter, position indicator, disabled-with-reason rows |
| `context` | docked right-hand inspector for the top screen's selection (wide) or a right-edge sheet (narrow, < 92 cols): project card (id/title/repos/badges/timestamps) + per-screen card — selected project detail, selected setting key/value/write-gate, selected script id/command/source/flags; long lines wrapped, never clipped |
| `expanded` | `ProjectDetail` (project header + repos + live repo state) and `Scroll` read-only detail pages — now bordered full-body `expanded —` frames with position indicator |
| `overlay` | centered modals: text prompts (register repo path/title, edit title, add repo, settings value) and confirm boxes (consequence wrapped, danger styling, focus toggle) — rendered over the panels |
| `command` | not used; recorded as absent in `tui_surface.panels` |

The built-in two-column detail pane inside `SelectList::render` is
bypassed on panel surfaces via the new `render_list_only` (the
`context` panel carries the selection detail instead); modal select
pickers keep the classic render. `SelectList` gained the accessors
mouse hit-testing needs (`scroll_top`, `filtered_len`,
`filter_line_visible`, `set_cursor_filtered`, `nudge_clamped`).

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context panel; primary-focused keys move the selection. Verbs
  (`enter`, `e/p/c/a/r/w/s/j/R`, `x`, `n/d/a`) always act on the
  primary selection regardless of focus.
- `Esc` steps back one level: sheet → unfocus → pop screen → quit at
  the root list.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel (or the expanded view).
  Modal overlays ignore the pointer.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

Bug fix folded in: `j` on the project detail screen was unreachable —
`scroll_key` consumed it as scroll-down before the command match, so
the advertised `j scripts` binding was dead. `j` is now handled before
the scroll check (arrow keys/`k` still scroll).

## Real-screen evidence

Driven by `docs/verification/projects-tui/drive.py` (pyte PTY driver; scenarios
`main`, `subviews`, `overlay`, `narrow`, `mouse`) against a scratch
registry (`/tmp/projects-tui-state/state.json`: 3 projects — 1 pinned,
1 plain, 1 archived — seeded directly; `HERDR_PLUGIN_STATE_DIR` /
`HERDR_PLUGIN_CONFIG_DIR` pointed at throwaway dirs, no herdr socket).
Reads are file-backed; `capability` fails closed so mutations stay
gated — the register prompt overlay opens but is never submitted.
Rendered screens and raw PTY transcripts are committed under
`docs/verification/projects-tui/`:

- `main-01..06`: docked panels on the registry, selection move,
  context focus (`· ctx` status marker) + context scroll, expanded
  project detail, Esc step-back.
- `subviews-01..04`: detail → settings panels (context card shows
  selected key/value/write-gate) → scripts panels (empty-list honest
  state + project/repo card).
- `overlay-01..03`: register prompt overlay floats centered over the
  panels; typed draft renders; Esc cancels — no mutation.
- `narrow-01..04`: 70-col no-sheet, sheet open via Tab (`· ctx`
  marker), sheet closed via Esc, re-widened to 120 cols → docked
  context restored.
- `mouse-01..04`: click selects the beta row, wheel at list end stays
  clamped, context-panel click focuses it (`· ctx`).

The `repos list` read reports `git_missing`/`unknown` honestly for
the nonexistent scratch repo paths — unsupported data is never
fabricated.

## Performance non-regression

- `103-398_projects_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: data_usable p50 107 ms. Dominated by the
  startup `capability` document probe (socket resolution timeout) —
  the same cost the legacy surface paid; the panel render path adds
  no measurable first-frame cost.
- `104-398_projects_tui_key.json` — key→render latency, 60 samples:
  settled p95 1.08 ms, p99 1.18 ms vs the #298 budget p95 ≤ 16 ms,
  p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.projects"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#398`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated. The
`tui-scripts` surface remains legacy pending its own rollout ticket.

## Known limitations

- `projects tui-scripts` is not yet panel-centric (separate surface,
  follow-up under #392).
- No `command` palette panel (contract-legal subset).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked by program #392 (#399–#408, #412).
