# Usage TUI — panel-centric surface verification (#402)

Eighth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), and the
conversations browser (#401). The `usage tui` surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/usage/src/tui.rs` keeps its screen stack
(`Reports → Report → Select → … → Detail`), the four report kinds
(usage / quota / cost / divergence), the breakdown-dimension picker
and row browser, the `/` filter editing, and the window/provider
refresh verbs, but rendering and input now follow the contract's
panel kinds:

| Contract kind | Usage surface |
| --- | --- |
| `primary` | the report picker (`Screen::Reports`), every `Screen::Select` (breakdown dimensions, breakdown rows), and `Screen::Report` in list mode (quota, divergence) — bordered `reports — 4` / `<title> — N` frames |
| `context` | docked right-hand inspector for the primary selection (wide) or a right-edge sheet (narrow, < 92 cols): report card (label + description + `enter — open report`), breakdown card (detail line, plus the row's JSON record for `BreakdownRows`), quota/divergence card (status line + the item's JSON record) |
| `expanded` | `Screen::Report` in text mode (usage, cost) and `Screen::Detail` (JSON detail) — bordered full-body `expanded —` frames |
| `overlay` | not used; the plugin has no modal screens — `/` filter editing stays inline on the owning list |
| `command` | not used; recorded as absent in `tui_surface.panels` |

`is_panel_screen()` maps `Reports`/`Select` and list-mode `Report`
to panels; text-mode `Report` and `Detail` render through
`render_expanded`. `App` gained `focus`, `context_scroll`,
`context_sheet`, and `panels: Option<PanelRects>` (hit-test geometry
recorded during `render_panels`); `push()`/`Pop` reset the panel
state so a stale sheet cannot leak across views.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, report verbs). `Esc` steps back one level: sheet
  → unfocus → the screen's own back/quit handling.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel — the context card, the
  primary list selection, or the expanded view's scroll offset.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/usage-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against the isolated herdr session
`tui394` (`USAGE_TUI_SOCKET` → its `herdr.sock`) with the
conversations source pinned to the repo sibling plus the seeded
fixture state dir (`HERDR_USAGE_CONVERSATIONS_ROOT=plugins/conversations`,
`HERDR_USAGE_CONVERSATIONS_STATE_DIR=/tmp/conv-fixture`,
`HERDR_PLUGIN_STATE_DIR=/tmp/usage-tui-state` for quota/pricing
caches). Rendered screens and raw PTY transcripts are committed under
`docs/verification/usage-tui/`:

- `main-01..14`: docked panels on the report picker, selection move
  updating the context card, context focus (`· ctx` status marker),
  usage report expanded view with real fixture totals, breakdown
  picker panels, breakdown rows panels with JSON context card and
  context scroll, expanded JSON detail, quota panels (claude
  `credential_expired`, codex `ok`, opencode `unsupported`) with
  per-provider JSON cards and context scroll, cost expanded, and
  divergence panels.
- `narrow-01..06`: 70-col primary-only reports list, context sheet
  via Tab (`· ctx` marker), quota panels at narrow width, sheet
  scroll on the codex card (`1/15` → `4/15` position hint), Esc
  close, re-widened to 120 cols → docked context restored.
- `mouse-01..05`: SGR click selects `quota` on the reports picker
  (context card follows), Enter opens quota panels, click selects
  the `codex` row, wheel moves the selection to `opencode`, click on
  the context panel focuses it (`· ctx`), wheel scrolls the focused
  context card.

Two harness bugs were fixed while producing this evidence: SGR mouse
coordinates are 1-based (the driver now sends `row + 1`), and
`SelectOutcome::Choose` keeps the select screen on the stack, so the
post-detail Esc unwind needed four presses, not three.

## Performance non-regression

- `111-402_usage_tui_panel.json` — PTY first-frame/data-usable probe,
  10 runs @ 120x40: first_byte p50 2.4 ms, data_usable p50 2.4 ms,
  p95 3.1 ms, 10/10 markers, all exits 0.
- `112-402_usage_tui_key.json` — key→render latency, 60 samples
  alternating `j`/`k`: settled p95 0.79 ms, p99 1.84 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.usage"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#402`, panels `primary|context|expanded`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- No `overlay` modal screens and no `command` palette (contract-legal
  subsets; the plugin never had modals — `/` filter editing is inline).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- The usage/cost text reports scroll as a single expanded body; there
  is no per-section context card for them (they are `expanded`, not
  panel surfaces).
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
