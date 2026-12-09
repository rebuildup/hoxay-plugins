# Inbox TUI — panel-centric surface verification (#394)

Proof ticket for the panel-centric TUI program (#392): the first plugin
surface implemented against `herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038, merged via #395).

## What changed

`plugins/inbox/src/tui.rs` was rewritten from a CLI-style fullscreen-tab
layout to the contract's panel kinds:

| Contract kind | Inbox surface |
| --- | --- |
| `primary` | items list (attention/search/filter/organize state) |
| `context` | docked right-hand context panel for the selected item (wide) or a right-edge sheet (narrow, < 92 cols) |
| `expanded` | full-body detail view and the read-only organize-transition log, with breadcrumb + scrolling |
| `overlay` | centered modals: help keymap, confirm (consequence wrapped, never clipped), text prompt (snooze spec, link ref) |
| `command` | not used — inbox has no palette; recorded as absent in `tui_surface.panels` |

Shared layout primitives live in `hoxay-tui::shell`
(`crates/tui/src/shell.rs`): `context_layout` (docked vs narrow
decision), `sheet_rect`, `overlay_rect`, with unit tests. The
breakpoint is plugin-declared: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

Interaction model (all pointer ops have keyboard equivalents):

- `Tab`/`BackTab` cycle focus `list ↔ context`; on narrow widths Tab
  toggles the context sheet instead.
- Context-focused keys (`j/k/pgup/pgdn/home/end`) scroll the context
  panel; list-focused keys move the selection. Verbs always act on the
  primary selection regardless of focus.
- `Esc` steps back one level (sheet → unfocus → quit at top level);
  `q` quits.
- Mouse (SGR 1006): left click selects a list row or focuses the
  context panel; wheel scrolls the focused panel.
- Mutations remain confirm-gated and go through the inbox CLI
  contract — the TUI never writes organize state directly.

## Real-screen evidence

Driven by `docs/verification/inbox-tui/drive.py` (pyte PTY driver, extended with
`panel`, `narrow`, and `mouse` scenarios) against an isolated herdr
session `tui394` (socket pinned via `HERDR_SOCKET_PATH`, 4 panes with
blocked/working/idle agent states). Rendered screens and raw PTY
transcripts are committed under `docs/verification/inbox-tui/`:

- `panel-01..07`: docked context, context focus (`· ctx` header
  marker), context scroll, expanded detail, help overlay, confirm
  overlay, expanded transitions log.
- `narrow-01..04`: 70-col no-sheet, sheet open via Tab, sheet closed,
  re-widened to docked layout.
- `mouse-01..04`: click selects row 3, wheel scrolls the list, context
  panel click focuses it.

## Performance non-regression

Baseline: `docs/verification/performance-baseline/README.md` (#287) and the
committed probe JSONs.

- `97-394_inbox_tui_panel.json` — PTY first-frame/data-usable probe,
  10 runs: data_usable p50 3.6 ms (baseline `75-np295rc-tui-inbox`
  p50 ~13 ms class), pgid peak RSS p50 7.8 MB (baseline ~7.7 MB —
  within noise).
- `98-394_inbox_tui_key.json` — key→render latency, 60 samples:
  settled p95 0.76 ms, p99 0.84 ms vs the #298 budget p95 ≤ 16 ms,
  p99 ≤ 33 ms. 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.inbox"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#394`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`.

## Known limitations

- No `command` palette panel yet (contract-legal subset).
- `hover` and `drag` pointer scopes are not implemented; `click+wheel`
  is the declared scope.
- Context sheet on narrow widths is a transient overlay, not a
  persistent split; `staked`/`expanded-only` degradations are available
  to other plugins per contract.
- Other 13 plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked by program #392.
