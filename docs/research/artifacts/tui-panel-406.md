# Artifacts TUI — panel-centric surface verification (#406)

Twelfth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), the usage reports surface (#402), the
controls agent browser (#403), the handoff browser (#404), and the
textgen console (#405). The `artifacts tui` surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/artifacts/src/tui.rs` keeps its screen stack
(`Main → Detail → ScrollDetail`, with `Prompt` / `Select` /
`Confirm` / `Help` as overlay-type screens on top), the `/` filter,
the pending register/deliver flows, and every mutation verb
(register / verify / delete / deliver / gc / open-externally), but
rendering and input now follow the contract's panel kinds:

| Contract kind | Artifacts surface |
| --- | --- |
| `primary` | `Screen::Main` — bordered `artifacts — N` frame listing registry entries (id · kind — title · flags); header/meta/status chrome and the `/` filter row stay inside the panel |
| `context` | docked right-hand inspector for the selected artifact (wide) or a right-edge sheet (narrow, < 92 cols): the item's `detail` card (kind/mime/size, resolved path, storage/created/owner, sha256) plus `enter — detail · / filter · n register` |
| `expanded` | `Screen::Detail` (artifact metadata view — payload bytes are never rendered, ADR-0024) and `Screen::ScrollDetail` (verify/gc/deliver results) — bordered full-body `expanded —` frames |
| `overlay` | `Prompt` (text entry), `Select` (kind/pane pickers), `Confirm` (register/delete/deliver/gc confirms with target+consequence, danger styling), `Help` (keymap) — centered bordered boxes over the suspended base |
| `command` | not used; recorded as absent in `tui_surface.panels` |

`is_panel_screen()` maps `Screen::Main` only; `Detail`/`ScrollDetail`
are `expanded`; `Prompt`/`Select`/`Confirm`/`Help` are `overlay` and
suspend whichever non-overlay screen sits beneath them in the stack
(`rposition` finds the base — an overlay over `Detail` keeps the
expanded detail visible around the modal). `App` gained `focus`,
`context_scroll`, `context_sheet`, and `panels:
Option<PanelRects>`; `push()`/`pop()` reset the panel state so a
stale sheet cannot leak across views.

The legacy two-column list+inline-detail render (`render_main`) was
replaced by `render_list_body`, which emits the same chrome/filter/
item/footer rows list-only and reports `(chrome, scroll_top,
item_rows)` hit-test geometry. Mouse clicks map
`scroll_top + row - chrome` back to a filtered cursor position via
`select_filtered_position`.

The four overlay renderers (`render_prompt`/`render_select`/
`render_confirm`/`render_help`) were rewritten as bordered
`overlay_rect` boxes (`render_overlay`); the Confirm danger variant
keeps its `⚠` title and inverse-video focused button. This also fixed
a latent panic: the prompt cursor math did `chars[cpos + 1..]` on an
empty draft (`range start index 1 out of range`), now
`chars.iter().skip(cpos + 1)`.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, `/` filter, `enter` detail, `s` search, `n`
  register, `v` verify, `g` gc, `R` refresh, `?` help). `Esc` steps
  back one level: sheet → unfocus → the screen's own back/quit
  handling.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel — the context card, the
  primary list selection, or the expanded view's scroll offset.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.
- Overlay screens ignore the pointer entirely.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/artifacts-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against the isolated herdr session
`tui394` (`ARTIFACTS_TUI_SOCKET` → its `herdr.sock`) with five
`state_copy` artifacts registered into a seeded state dir
(`ARTIFACTS_TUI_STATE=/tmp/artifacts-tui-state` via
`artifacts register --stdin`). Rendered screens and raw PTY
transcripts are committed under `docs/verification/artifacts-tui/`:

- `main-01..09`: docked `artifacts`+`context` panels, selection move
  updating the card, context focus (`· ctx` status marker), `/artifact-3`
  filter draft + filtered result, Enter → `expanded — artifact …`
  detail with `1/11` scroll position, `d` → `⚠ confirm` delete
  overlay over the suspended detail, `n` cancel → `?` help overlay,
  `n` register → `input` prompt overlay.
- `narrow-01..05`: 70-col primary-only list, context sheet via Tab
  (`· ctx` marker, `1/9`→`2/9` scroll hint at 12 rows), Esc sheet
  close, re-widened to 100 cols → docked context restored.
- `mouse-01..06`: SGR click selects `artifact-1` (context card
  follows), wheel nudges the list selection to `artifact-3`, click on
  the context panel focuses it (`· ctx`), click+Enter opens the
  expanded detail, wheel scrolls the detail body.

## Performance non-regression

- `119-406_artifacts_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 12.9 ms, data_usable p50
  15.9 ms, p95 61.7 ms (the marker covers the CLI `list` load, which
  resolves the session over the socket — render itself is unchanged),
  10/10 markers, all exits 0.
- `120-406_artifacts_tui_key.json` — key→render latency, 60 samples
  alternating `j`/`k`: settled p95 4.16 ms, p99 6.1 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.artifacts"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#406`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Overlay screens keep their existing flow semantics; only their
  chrome changed (bordered centered boxes over the suspended base).
- Pointer input is ignored while an overlay screen is on top — same
  gating as keyboard input.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
