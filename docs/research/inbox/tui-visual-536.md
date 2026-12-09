# Inbox TUI — tui-visual-v1 migration (#536)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md` §5.7–5.8). Applies the shared
semantic `Theme` and `crates/tui` primitives (#533) to the
`rebuildup.inbox` TUI: the sectioned console (inbox/all/hidden/
attention/log), grouped item rows, the expanded detail pager, and the
menu/prompt/confirm/help overlays. Domain behavior — `App` verbs,
`PendingMutation` confirm gating, `stale_check`, hit-region dispatch,
the CLI mutation contract — is unchanged; only presentation moved
onto theme roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Style` remains in `tui.rs`.
- **Grouped rows (§5.7)**: `filtered()` stable-sorts by
  `inbox_group_rank` — attention → working → inbox → organized —
  derived only from real fields (`attention`, `agent_status`,
  `organize`, `in_inbox`). A row plan interleaves `group (n)` headers
  with selectable rows; `scroll_top` indexes plan rows while `cursor`
  indexes filtered items, with the selected row kept visible.
- **Row anatomy (§5.7)**: `▌` marker + full-width `theme.selected`
  surface on the cursor row, title primary (bold when attention),
  `agent · status` + cwd as one muted tail segment, and right-aligned
  glyph+label badges (`! attention`, `pin`, `settled`,
  `snoozed→<until>`, `hidden`, `links:n`). The selected row additionally
  carries composed `settle`/`snooze`/`actions` buttons at ≥72 cols —
  one row at a time instead of chips on every row. Badge/button cluster
  sheds trailing badges then buttons until a minimal title always
  fits, so hit rects can never be pushed off-row.
- **State + section strips**: ` inbox — session  n/m    refresh ` with
  a composed `refresh` button hit region; section tabs themed
  (`theme.primary`+bold selected) with the ` filter: ` field.
- **Detail pager**: `Inbox item — <pane>` header with the source
  item's badges, `───` divider, scrollable wrapped body, muted
  `j/k scroll · esc/q close` footer — a canvas surface, not a bordered
  box.
- **Overlays (§4.3)**: shared `render_dialog` helper (mirrors the git
  TUI) — `theme.raised` fill, `theme.border` boundary,
  `dialog_header`/`dialog_footer`, `shell::dialog_rect` width tiers.
  Menu rows use `▌` + full-width `theme.selected` cursor row with
  `— reason` on disabled entries; confirm paints real `button()`
  spans in the footer whose hit regions match the cells; prompt uses
  themed draft/placeholder line; help is a scrollable keymap.
- **Mouse**: menu-row clicks now activate like Enter (previously they
  only moved the cursor); row/chip/confirm hit rects are recorded from
  actual emission columns.

## Bugs fixed by evidence

- **Hit geometry**: chip hit `cx` was computed from the assumed
  right-edge position while spans were emitted left-to-right; when
  left content overflowed, `gap` saturated and hits drifted left of
  the painted buttons — clicks missed. `cx` now tracks emission, and
  the left block is budgeted so the cluster always fits.
- **Cluster overflow at narrow widths**: a single wide badge
  (`snoozed→<iso>`) could exceed the row and merge into the title;
  the shed loop now continues until `cluster_w ≤ width−14`.
- **Dialog footer clipping**: `render_dialog` sized `h = lines + 4`,
  but block borders consume 2 rows, so `dialog_footer` content was
  clipped (the git TUI has the same latent bug — its confirm footer
  only shows because it is repainted manually). Inbox uses
  `h = lines + 6`.
- **Help overlay overflow**: the 24-entry keymap exceeded the body at
  30 rows and clipped the footer; the overlay now scrolls via
  j/k/pgup/pgdn (`help_total` tracked per frame).

## Evidence

Harness `docs/verification/inbox-tui/drive.py` (pyte PTY, env-scrubbed,
`INBOX_TUI_BIN` override, isolated `tui394` session). The session was
enriched with four panes covering every group — `w1:p3` blocked
(attention), `w1:p2` working + pinned + PR link, `w1:p1` plain inbox,
`w1:p4` snoozed (organized). Scenarios: `main` (console, sections,
detail, menus, filter, confirm-gated settle/reconcile, log, help +
scrolled help), `mouse` (tab/row/button/menu-row/confirm clicks, wheel
scroll), `narrow` (70/48/36-col degradation per §5.8).
