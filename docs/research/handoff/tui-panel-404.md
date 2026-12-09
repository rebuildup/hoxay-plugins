# Handoff TUI — panel-centric surface verification (#404)

Tenth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), the usage reports surface (#402), and
the controls agent browser (#403). The `handoff tui` surface was
migrated to `herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/handoff/src/tui.rs` keeps its screen stack
(`List → Detail → Scroll`, root always `List`), the separate `modal`
slot (`Prompt` / `Select` / `Confirm`), the `/` filter inside
`SelectList`, the task runner, and every mutation verb (create /
execute / delegate / merge-back / resume-info / focus source /
reconcile / refresh+refs), but rendering and input now follow the
contract's panel kinds:

| Contract kind | Handoff surface |
| --- | --- |
| `primary` | `Screen::List` — bordered `handoffs — N` frame listing records (id · `[status strategy]`) |
| `context` | docked right-hand inspector for the selected record (wide) or a right-edge sheet (narrow, < 92 cols): the record's `SelectItem.detail` card (status/strategy, source host·session·pane, provider, created, refs, target pane, transfer_check) plus `enter — detail · / filter` |
| `expanded` | `Screen::Detail` (status payload view, scrollable) and `Screen::Scroll` (resume-info formatted output) — bordered full-body `expanded —` frames |
| `overlay` | the existing `modal` slot — `Prompt` (text entry), `Select` (pane/machine pickers via `SelectList`), `Confirm` (mutation confirm with dry-run preview flow) — centered boxes over the suspended base |
| `command` | not used; recorded as absent in `tui_surface.panels` |

`is_panel_screen()` maps `Screen::List` only; `Detail`/`Scroll` are
`expanded`. `App` gained `focus`, `context_scroll`, `context_sheet`,
and `panels: Option<PanelRects>` (hit-test geometry recorded during
`render_panels`); `push()`/`pop()` reset the panel state so a stale
sheet cannot leak across views.

`SelectList` gained `render_impl(width, height, show_detail)`: the
legacy two-column list+detail render is preserved for the select
modal, while `render_panel` renders list-only rows and returns
`(lines, scroll_top, chrome_rows, item_rows)` hit-test geometry
(filter line counts as chrome; the position indicator is reserved
bottom row). Wheel clicks map `scroll_top + row - chrome` back to a
filtered position via `select_filtered_position`.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, `/` filter, `enter` detail, `c` create, `f`
  filter-flow, `r` reload, `q`/`Esc` quit). `Esc` steps back one
  level: sheet → unfocus → the screen's own back/quit handling.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel — the context card, the
  primary list selection, or the expanded view's scroll offset.
- `/` filter editing inside `SelectList` swallows all keys including
  Tab — panel navigation resumes after the filter commits or cancels.
- Overlays and running tasks ignore the pointer entirely; modal
  rendering is unchanged (already centered overlay boxes).

Also fixed a latent input bug: the event loop previously called
`event::read()` a second time for `Event::Resize`, silently
discarding any non-resize event queued behind a key — the loop now
reads once and matches `Key`/`Mouse`/other.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/handoff-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against the isolated herdr session
`tui394` (`HANDOFF_TUI_SOCKET` → its `herdr.sock`) with four seeded
handoff records (`HANDOFF_TUI_STATE=/tmp/handoff-tui-state`, created
via `handoff create <pane>` for each fixture pane). Rendered screens
and raw PTY transcripts are committed under
`docs/verification/handoff-tui/`:

- `main-01..10`: docked `handoffs`+`context` panels, selection move
  updating the card, context focus (`· ctx` status marker), expanded
  detail (`status` payload) with scroll, `i` resume-info expanded
  scroll view, `c` create `Select` modal over the suspended panels,
  `/pending` filter draft row inside the primary panel, and the
  filtered result.
- `narrow-01..05`: 70-col primary-only list, context sheet via Tab
  (`· ctx` marker), Esc sheet close, re-widened to 100 cols → docked
  context restored.
- `mouse-01..06`: SGR click selects the third record (context card
  follows), wheel nudges the list selection, click on the context
  panel focuses it (`· ctx`), click+Enter opens the expanded detail,
  wheel scrolls the detail body (`1/9` position hint).

## Performance non-regression

- `115-404_handoff_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 2.3 ms, data_usable p50
  3.6 ms, p95 6.8 ms, 10/10 markers, all exits 0.
- `116-404_handoff_tui_key.json` — key→render latency, 180 samples
  alternating `j`/`k`: settled p95 5.17 ms, p99 5.52 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.handoff"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#404`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Modal overlays keep their legacy hand-drawn boxes (already centered
  overlay surfaces); only the panel/list/expanded rendering was
  migrated to `hoxay_tui::shell` helpers.
- Pointer input is ignored while a task runs or a modal is open —
  same gating as keyboard input.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
