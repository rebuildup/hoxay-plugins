# Usage TUI — tui-visual-v1 migration (#548)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the
`rebuildup.usage` interactive surface (`usage tui`). Unlike the
SelectList-architecture plugins, usage keeps its own `App` + free
`render*` functions and a `Screen` stack of
`Surface`/`Select(SelectView)`/`Detail`; the migration themes that
structure in place. Domain behavior — section tabs, window presets,
provider field, breakdown drill-down, hit regions, load lifecycle —
is unchanged; only presentation moved.

## What changed

- `App` owns a `theme: Theme` resolved once via
  `Theme::for_terminal()`; hardcoded `Color`/`Style`, `Modifier`
  literals, and the old bordered overlay blocks are gone from
  `tui.rs`.
- **Console** keeps its two-strip chrome, now themed:
  - row 0 state strip — `theme.foreground`+bold
    ` <report> — <section> ` title, `theme.muted` load/item/scroll
    state, `theme.warning` notice, and real `button()` chips
    (`reload` always, `force` only on refreshable quota/cost
    reports) right-aligned with hit rects; chips hide when they
    would overlap the state text;
  - row 1 tab strip — active section in
    `theme.foreground`+bold `[ label ]`, inactive `theme.muted`,
    `HIT_TAB_BASE` hit rects per tab; right side carries the
    provider field (`theme.muted` label, `theme.foreground` text,
    `theme.primary` `▏` cursor while focused) and the window preset
    `button()` chip when the report is windowed. Below 56 cols the
    whole provider/window cluster hides and tabs keep the strip;
  - body rows — list-mode (quota/divergence) rows use the `▌` /
    `theme.primary` marker, `theme.foreground` label (bold on the
    cursor row), `theme.muted` detail column at width ≥ 56, and a
    `theme.selected` full-width `pad_row` on the cursor row;
    text-report rows (usage/cost) render `theme.foreground` lines;
    error rows use `theme.error`, empty/loading hints `theme.muted`;
  - status line keeps the key-hint string, `clip()`-ed to the width
    in `theme.muted`.
- **Select menus** (window presets, breakdown dimensions, breakdown
  rows) moved from a hand-rolled bordered box to the shared raised
  dialog chrome — `shell::dialog_rect(DialogWidth::Large)` +
  `Block` (`theme.raised` fill, `theme.border` boundary),
  `dialog_header` (`title — esc`), optional `/` filter line with
  `theme.primary` `/` and `▏` cursor, themed `▌`-marker rows with
  `theme.selected` pad on the cursor, `HIT_MENU_BASE + i` hit rects
  aligned to the rendered rows, and a `Clear` underlay so console
  glyphs never bleed through the dialog interior. The dialog is
  sized to the filtered list (clamped to the viewport).
- **Detail screen** (item JSON / breakdown row) replaced the
  bordered overlay with a chromeless canvas per §4.5: bold
  `theme.foreground` title, `theme.border` `─` rule, wrapped
  `theme.foreground` body, and a footer with the `j/k scroll ·
  esc close` hint left and the `n/m` position right. The canvas
  replaces the console while on top, matching the other migrated
  plugins' stacked-surface model.
- **Mouse**: while a Select dialog is open, clicks outside its hit
  rows now close the dialog instead of falling through to console
  chips/tabs beneath it (contract §3.1 outside-click dismissal).

## Fixture and evidence

`docs/verification/usage-tui/drive.py` spawns `plugins/usage/bin/usage tui`
under a real PTY (pyte snapshots in `evidence/`). The child env is
scrubbed of ambient `HERDR_*`, `HERDR_SOCKET_PATH` is pinned via
`USAGE_TUI_SOCKET` to the isolated `tui542` herdr session, and the
conversations source is pinned with
`HERDR_USAGE_CONVERSATIONS_ROOT`/`_STATE_DIR` to the repo plugin +
the seeded `/tmp/conv-state-541` fixture (five sessions across
claude/codex/opencode, token-usage events). `HERDR_PLUGIN_STATE_DIR`
points at `/tmp/usage-tui-state` with fresh `quota-cache/*.json`
entries; codex quota is served from cache (`cache.hit: true` in the
detail JSON), claude reports its real `credential_expired` state,
and opencode reports `unsupported` — all honest, no fabricated
readings. Scenarios: `main` (14 snaps — console, scroll, breakdown
dialog → rows dialog → detail canvas, window dialog + apply,
provider draft + commit, quota/cost/divergence sections), `narrow`
(§5.8 matrix 120/80/60/40 plus a 40-col dialog and wide-again
restore), `mouse` (text-driven tab click → quota, provider-row click
→ detail canvas, wheel selection nudge, provider-field click → edit
→ commit, `reload` chip click).
