# Secrets TUI — panel-centric surface verification (#407)

Thirteenth rollout ticket of the panel-centric TUI program (#392),
after the inbox proof (#394), the mcp diagnostics surface (#409), the
git main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), the usage reports surface (#402), the
controls agent browser (#403), the handoff browser (#404), the
textgen console (#405), and the artifacts browser (#406). The
`secrets tui` surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/secrets/src/tui.rs` is not a screen stack: the root surface
is a `SelectList<usize>` over `bindings`, detail/results/help are
read-only `ScrollView`s pushed onto `views`, `modal: Option<Modal>`
carries `Prompt`/`Select`/`Confirm` overlays, `phase` tracks
Loading/Error/Ready, and `flow`/`task_rx` drive the resolve/run/
inject/capability/config-init operations. Rendering and input now
follow the contract's panel kinds:

| Contract kind | Secrets surface |
| --- | --- |
| `primary` | the bindings list — bordered `bindings v… — N` frame, list-only rows (no inline detail column); loading/error phase lines render inside the same panel while not `Ready` |
| `context` | docked right-hand inspector for the selected binding (wide) or a right-edge sheet (narrow, < 92 cols): name/env/ref/project, invalid reason, the ADR-0027 "values never displayed" note, and key hints; non-Ready phases show config/meta lines |
| `expanded` | pushed `ScrollView`s — `binding <name>` detail, resolve/run results, help keymap — bordered full-body `expanded —` frames |
| `overlay` | `Modal::Prompt` (inject cwd etc.), `Modal::Select` (binding pickers), `Modal::Confirm` (run/inject/config-init confirms) — centered bordered boxes over the suspended panels |
| `command` | not used; recorded as absent in `tui_surface.panels` |

The panel surface is "root": `modal.is_none() && views.is_empty()`.
`App` gained `focus`, `context_scroll`, `context_sheet`, and
`panels: Option<PanelRects>`; `push_view()`/`pop_view()` wrap every
`views` mutation and reset the panel state so a stale sheet cannot
leak across views. The legacy `render_root` (header + meta lines +
full-area list + status row) was replaced by `render_panels` /
`render_primary` / `render_context_panel`; the config-file/warnings
meta moved into the context card and the status line keeps the
operation label plus the `· ctx` focus marker.

`SelectList::render` was refactored into `render_impl(width, height,
show_detail)` returning `(lines, scroll_top, chrome_rows, item_rows)`
— the same recipe as handoff/textgen — with `render_panel`
(list-only), `is_filtering`, `nudge`, `select_filtered_position`, and
`filtered_len` helpers for panel rendering and mouse hit-testing.

**Bug fix (pre-existing):** `render_modal` used `self.modal.take()`
and only the `Confirm` arm put the modal back, so `Prompt` and
`Select` modals were destroyed after a single frame — the binding
picker for `r`/`n`/`i`/`c`/`w` flows flashed once and vanished. The
renderer now borrows `self.modal.as_mut()` and never consumes it.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, `/` filter, `enter` detail, `r` resolve, `n` run,
  `i` inject, `c` capability, `w` init config, `R` refresh, `?` help).
  `Esc` steps back one level: sheet → unfocus → the list's own
  cancel/quit handling.
- SGR mouse: left click selects a list row (filtered-position
  hit-test) or focuses the context panel; wheel scrolls the expanded
  view when one is pushed, else the focused panel (context card or
  list selection). Overlays and running ops ignore clicks.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/secrets-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against a seeded config dir
(`SECRETS_TUI_CONFIG=/tmp/secrets-tui-config` →
`HERDR_PLUGIN_CONFIG_DIR`, six valid bindings plus two invalid ones
exercising `invalid_bindings`) with `SECRETS_TUI_SOCKET` pinned to
the isolated herdr session `tui394`. Rendered screens and raw PTY
transcripts are committed under `docs/verification/secrets-tui/`:

- `main-01..08`: docked `bindings`+`context` panels, selection move
  updating the card, context focus (`· ctx` status marker), `/api`
  filter draft + filtered result, Enter → `expanded — binding
  api-token` detail, `r` → `select bindings` modal over the
  suspended panels (post-fix: persists), `?` → `expanded — help —
  keymap`.
- `narrow-01..05`: 70×14 primary-only list, context sheet via Tab,
  `j` scroll inside the sheet (`1/2` position hint), Esc sheet
  close, re-widened to 100×30 → docked context restored.
- `mouse-01..06`: SGR click selects rows (invalid bindings stay
  disabled — Enter on them is correctly ignored), wheel nudges the
  list selection, click on the context panel focuses it (`· ctx`),
  click+Enter opens the expanded detail, wheel scrolls the expanded
  view.

## Performance non-regression

- `121-407_secrets_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 4.6 ms, data_usable p50
  ~110 ms (the marker covers the in-process `config` load op plus the
  capability refresh — same op path as the legacy surface; render
  itself is panel drawing only), 10/10 markers, all exits 0.
- `122-407_secrets_tui_key.json` — key→render latency, 60 samples
  alternating `j`/`k`: settled p95 0.8 ms, p99 0.83 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.secrets"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#407`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Overlay modals keep their existing flow semantics; only their
  chrome is shared (centered bordered box over the suspended
  panels).
- Pointer clicks are ignored while a modal or pushed view is on top;
  the wheel still scrolls a pushed view (its `j/k` keys are the
  keyboard equivalent).
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
