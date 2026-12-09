# Textgen TUI — panel-centric surface verification (#405)

Eleventh rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), the usage reports surface (#402), the
controls agent browser (#403), and the handoff browser (#404). The
`textgen tui` surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/textgen/src/tui.rs` keeps its screen stack
(`Tasks → Result`, root always `Tasks`), the separate `modal` slot
(`Prompt` / `Select` / `Confirm` — every modal belongs to the
generate flow), the `/` filter inside `SelectList`, the in-process
CLI task runner, and the full generate flow (opt-in confirm →
provider pick → model prompt → git-pane prompt → field prompts →
final confirm → generate → result review/copy), but rendering and
input now follow the contract's panel kinds:

| Contract kind | Textgen surface |
| --- | --- |
| `primary` | `Screen::Tasks` — bordered `tasks — N` frame listing generation tasks (kind · `OPT-IN` marker) |
| `context` | docked right-hand inspector for the selected task (wide) or a right-edge sheet (narrow, < 92 cols): the task's `SelectItem.detail` card (description, paths/output/required inputs, fields) plus `enter — generate · / filter` |
| `expanded` | `Screen::Result` — git-context preview or generate result, scrollable, `c` copies raw payload — bordered full-body `expanded —` frame |
| `overlay` | the existing `modal` slot — `Prompt` (model/field/git-pane entry), `Select` (provider picker via `SelectList`), `Confirm` (opt-in + final generate confirm with target/consequence lines) — centered boxes over the suspended base |
| `command` | not used; recorded as absent in `tui_surface.panels` |

`is_panel_screen()` maps `Screen::Tasks` only; `Result` is
`expanded`. `App` gained `focus`, `context_scroll`, `context_sheet`,
and `panels: Option<PanelRects>` (hit-test geometry recorded during
`render_panels`); `push()`/`pop()` reset the panel state so a stale
sheet cannot leak across views.

`SelectList` gained `render_impl(width, height, show_detail)`: the
legacy two-column list+detail render is preserved for the provider
`Select` modal, while `render_panel` renders list-only rows and
returns `(lines, scroll_top, chrome_rows, item_rows)` hit-test
geometry (filter line counts as chrome; the position indicator is a
reserved bottom row). Wheel clicks map `scroll_top + row - chrome`
back to a filtered position via `select_filtered_position`.

The capability-missing banner (fail-closed notice: generate disabled,
built-in registry fallback) moved inside the `primary` panel and its
row count is added to `list_chrome` so mouse hit-testing stays
aligned.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, `/` filter, `enter` generate flow, `r` refresh,
  `q`/`Esc` quit). `Esc` steps back one level: sheet → unfocus →
  the screen's own back/quit handling.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel — the context card, the
  primary list selection, or the expanded view's scroll offset.
- `/` filter editing inside `SelectList` swallows all keys including
  Tab — panel navigation resumes after the filter commits or cancels.
- Overlays and running tasks ignore the pointer entirely; modal
  rendering is unchanged (already centered overlay boxes).

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/textgen-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against the isolated herdr session
`tui394` (`TEXTGEN_TUI_SOCKET` → its `herdr.sock`); the capability
document resolves through the real CLI path, so the built-in task
registry renders with live provider metadata. Rendered screens and
raw PTY transcripts are committed under
`docs/verification/textgen-tui/`:

- `main-01..07`: docked `tasks`+`context` panels, selection move
  updating the card, context focus (`· ctx` status marker), `/guide`
  filter draft row inside the primary panel, filtered result, Enter
  → generate-flow `OptInConfirm` modal over the suspended panels, Esc
  cancel → panels restored.
- `narrow-01..05`: 70-col primary-only list, context sheet via Tab
  (`· ctx` marker, `1/4`→`2/4` scroll hint at 10 rows), Esc sheet
  close, re-widened to 100 cols → docked context restored.
- `mouse-01..06`: SGR click selects `commit_message` (context card
  follows), wheel nudges the list selection to `next_prompt`, click
  on the context panel focuses it (`· ctx`), click+Enter opens the
  generate-flow provider `Select` modal, Esc cancels back to panels.

## Performance non-regression

- `117-405_textgen_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: data_usable p50 7.2 ms, p95 8.3 ms, 10/10
  markers, all exits 0.
- `118-405_textgen_tui_key.json` — key→render latency, 60 samples
  alternating `j`/`k`: settled p95 4.92 ms, p99 4.94 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.textgen"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#405`, panels `primary|context|expanded|overlay`,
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
- The `Result` expanded surface was not exercised end-to-end in the
  evidence drive (reaching it requires a completed generate or
  git-context preview run); its rendering path is the shared bordered
  `expanded —` frame used by the other migrated plugins.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
