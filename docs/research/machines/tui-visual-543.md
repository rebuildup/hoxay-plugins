# Machines TUI — tui-visual-v1 migration (#543)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the `rebuildup.machines`
TUI: the machine console, the pushed Detail/Info/Help/ProbeResult
views, and the `/` filter. Domain behavior — `list`/`probe` CLI
dispatch, `MachinesState` probe cache, `HERDR_BIN_PATH` spawn,
`under`-style view stack, hit regions — is unchanged; only
presentation moved onto theme roles and composed primitives.

## What changed

- `MachinesApp` owns a `theme: Theme` resolved once via
  `Theme::for_terminal()`; no hardcoded `Color`/`Style` or
  `action_chip` remains in `tui.rs`.
- **Console header (§5.6)**: ` machines v… — <target>  n/m ` title
  plus composed `button()` actions (`info`, `probe`, `probe all`,
  `refresh`) placed right-to-left with `min_w` tiers (40/40/56/0) so
  `probe all` drops first and `refresh` — the always-safe reload —
  drops last as the terminal narrows.
- **Summary row**: the selected machine renders as one muted line —
  `▸ label — id → target · session … · enabled/disabled · probe: …` —
  ellipsized at the right edge instead of hard-clipped mid-word.
- **Machine rows (§5.7)**: `SelectList::render_panel` is now a themed
  single-column renderer — `/` filter draft line with `▌` cursor,
  `▌ ` + `theme.selected` cursor rows, muted `n/m` position footer —
  returning `(lines, scroll_top, chrome_rows, item_rows)` so the
  console can record `HIT_ITEM_BASE + pos` hit rects that mirror the
  painted geometry exactly.
- **Pushed views**: `View::{Detail,Info,Help,ProbeResult}` no longer
  render as bordered overlays. `render_view_canvas` paints a
  chromeless scroll canvas — ` <kind> ` primary tag (`detail`,
  `capability`, `help`, `probe`) + bold clipped title, wrapped
  foreground body, muted `j/k/pgup/pgdn scroll · esc back` + `n/m`
  position footer. The Detail hint additionally advertises
  `p probe this machine`.
- **Status strip**: bottom strip themed via `theme.muted`; status
  text is sanitized before render (no CSI/OSC injection).
- **Mouse**: wheel over a pushed view scrolls it (`scroll_by ±3`);
  wheel over the console nudges the list selection; left clicks hit
  console chips and item rows only — hits are cleared each frame and
  never recorded while a canvas covers the console, so stale rects
  cannot leak clicks.

## Fixture and evidence

`spikes/machines-tui/drive.py` scenarios `main` / `narrow` / `mouse`
run against `plugins/machines/bin/machines tui main` under a real PTY
(pyte snapshots in `evidence/`). The herdr child is
`spikes/machines-tui/herdr`, which serves a fixed
four-machine inventory (`machine list --json`: Alpha selected+enabled,
Bravo enabled, Charlie disabled, Delta Lab never probed) via
`HERDR_BIN_PATH` and refuses every `--machine` remote call — probe
keys and chips are never exercised, so no real SSH is attempted.
`HERDR_PLUGIN_STATE_DIR` is seeded with `state.json` probes:
Alpha `ok` (server 0.14.2, protocol 3, two remote plugins), Bravo
`unreachable` (`remote_timeout`), Charlie `disabled`; Delta Lab has no
probe record.

- `main`: console → `j` select → `/` filter draft/apply/clear →
  Enter detail canvas → `i` capability canvas → `?` help canvas.
- `narrow`: §5.8 width matrix 120/80/60/40 — chips degrade
  right-to-left (`probe all` gone at 60, only `info`/`probe`/`refresh`
  at 40), rows ellipsize, `j` still navigates at 40 cols, then a
  100×12 detail viewport shows real scroll travel (`1/11 → 3/11`).
- `mouse`: text-driven `click_text` on the ` info ` chip opens the
  capability canvas; a row click moves the cursor (Bravo); Enter +
  100×10 viewport gives the wheel real travel (`1/11 → 4/11 → 1/11`);
  wheel over the console nudges the selection (wraps Bravo→Alpha);
  the ` refresh ` chip performs an honest stub reload.

## Notes

- Row click selects only — opening detail stays on `Enter`, matching
  the pre-migration hit semantics (`select_filtered_position`).
- The machines crate has no unit tests; verification is the PTY
  evidence plus `cargo check`/`clippy --all-targets` (clean).
