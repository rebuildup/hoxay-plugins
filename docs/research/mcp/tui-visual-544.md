# MCP TUI — tui-visual-v1 migration (#544)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the `rebuildup.mcp`
diagnostics TUI: the operations console, the pushed document views,
and the help dialog. Domain behavior — `open`/`main` entry modes,
in-process `capability` reads, kind filter, `/` query, hit regions,
the read-only diagnostics scope — is unchanged; only presentation
moved onto theme roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via
  `Theme::for_terminal()`; `action_chip`, hardcoded `Color`/`Style`,
  `Modifier::DIM`/`BOLD` literals, and the bordered `expanded`
  overlay are gone from `tui.rs`.
- **Console header (§5.6)**: ` mcp — <target> n/m · /query ` title
  plus composed `button()` chips (`kind:<filter>`, `overview`,
  `reference`, `raw`, `refresh`) placed right-to-left with `min_w`
  tiers (44/56/64/48/0) so document chips drop before `refresh` as
  the terminal narrows.
- **Summary row**: the selected item renders as one muted line
  (`▸ tool|plugin name — summary`), ellipsized at the right edge.
- **Item rows (§5.7)**: `▌` marker + `theme.primary`, kind tag muted,
  name `theme.selected`/`theme.foreground`, right-aligned muted
  status, `selected_row` full-width selected surface, muted `n/m`
  position line when the list overflows, `HIT_ITEM_BASE + pos` hit
  rects mirroring the painted geometry.
- **`/` filter (§5.7)**: the draft renders as a dedicated
  `/ <draft>▌` line above the rows (previously footer text only);
  the phase body now paints below it instead of overwriting it —
  this was a real bug caught by evidence.
- **Document views**: `Screen::Expanded` gained a `kind` tag and now
  renders as a chromeless scroll canvas — ` <kind> ` primary tag
  (`detail`, `overview`, `reference`, `raw`) + bold clipped title,
  wrapped foreground body, muted `j/k/pgup/pgdn scroll · esc back`
  + `n/m` footer — replacing the bordered `expanded` overlay. Canvas
  titles were de-duplicated against the tag (` overview overview `
  → ` overview session & capability summary `).
- **Help**: the keymap modal now uses the shared dialog chrome —
  `theme.raised` fill, `theme.border` boundary, `dialog_header` /
  `dialog_footer`, `shell::dialog_rect(DialogWidth::Large)` — via a
  local `render_dialog` helper matching the other migrated plugins.
- **Pointer**: hit regions are recorded only while the console is
  the top surface (`render_console(.., record_hits)`), so the help
  dialog backdrop and canvases cannot leak clicks onto stale chips;
  the wheel scrolls a pushed canvas, moves the console selection on
  Main, and is a no-op under the modal Help.
- **Status strip**: themed via `theme.muted`.

## Fixture and evidence

`spikes/mcp-tui/drive.py` scenarios `main` / `narrow` / `mouse` run
against `plugins/mcp/bin/mcp tui` under a real PTY (pyte snapshots in
`evidence/`). The capability document is in-process; the only
external read is session resolution, pinned to the isolated
`tui542` herdr socket via `MCP_TUI_SOCKET` — evidence shows
`resolved via: env-socket` against the isolated session, never the
live one.

- `main`: console → `j` → Enter detail canvas → `/` filter
  draft/apply/clear → `f` kind cycle (tools/plugins) → `o`/`i`/`v`
  document canvases (raw JSON scrolls `1/N → 6/N`) → `?` help dialog
  → `r` reload.
- `narrow`: §5.8 width matrix 120/80/60/40 — chips degrade
  right-to-left (all at 80, `reference` drops at 60, only `refresh`
  at 40), rows ellipsize, `j` still navigates at 40 cols, detail
  canvas wraps honestly.
- `mouse`: text-driven `click_text` on the ` overview ` chip opens
  the overview canvas; a row click selects `session_snapshot`; Enter
  + 110×14 viewport gives the wheel real travel (`1/14 → 2/14 →
  1/14`); wheel over the console nudges the selection; the
  ` refresh ` chip performs an honest in-process reload.

## Notes

- Row click selects only — opening detail stays on `Enter`, matching
  the pre-migration hit semantics.
- The mcp crate's unit tests are unchanged; verification is the PTY
  evidence plus `cargo check`/`clippy --all-targets` (clean).
