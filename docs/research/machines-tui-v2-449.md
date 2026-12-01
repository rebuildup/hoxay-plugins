# machines TUI v2 IA mapping — issue #449

Program #392 rollout, plugin `rebuildup.machines`. GUI counterpart:
`hoxay/src/components/MachinesSurface.tsx` (+ `src/shell/machines.ts`).

## GUI operation model (observed)

`MachinesSurface` is a **read-only saved-machine inventory** with two
header buttons and per-row actions:

- header: **Probe all** (only when `machinesSupports(cap, "probe")` and
  the list is non-empty; slow SSH, can be cancelled by closing) and
  **Refresh**
- per `MachineRow`: label + `selected`/`disabled` `StatusBadge`s + a
  per-row **Probe** button (same capability gate, per-row busy state),
  `id → target · session` mono line, and a `ProbeBlock` rendering the
  last-known probe state / herdr version / protocol / plugin surface
  badges plus honest probe errors
- "Contract notes" section + contract/version/generated-at footer

Lifecycle mutations stay with `herdr machine …`; the surface never
offers add/remove/enable.

## v2 mapping

| GUI element | v2 TUI element |
| --- | --- |
| Probe all button | `[ probe all ]` header chip (disabled while a task runs or list empty) |
| Refresh button | `[ refresh ]` header chip (rightmost — survives narrow widths longest) |
| Per-row Probe button | `[ probe ]` chip on the selected-machine summary row + `p` key |
| StatusBadge selected/disabled | row suffix tags + summary-row flags |
| ProbeBlock (last-known probe metadata) | machine detail `expanded` overlay (existing `machine_header_lines` + probe lines) and the row `probe:` summary |
| Contract notes + footer | `i`/`[ info ]` → capability `expanded` overlay |
| — (scrollable doc) | `/` filter (SelectList draft), `j/k`/wheel navigation |

## Placement

Split-pane auxiliary pane (`machines tui main`, `open` → `plugin.pane.open`
tab). The console always renders; pushed views (detail / capability info
/ probe result / help) are bordered `expanded` overlays per
`tui-surfaces/v2` §3 — the inventory stays visible around them.

## Non-goals

No lifecycle mutations (read-only inventory, ADR-0028), no live probe on
list load, non-TTY plain list unchanged.

## Verification (#449)

- Real-screen evidence: `spikes/machines-tui/evidence/` — scenarios
  `main` (console, selection move, `/` filter draft+commit, machine
  detail / capability info / help `expanded` overlays), `narrow`
  (70→44 cols chip degradation `[ info ] [ probe ] [ probe all ]
  [ refresh ]` → `[ info ] [ probe ] [ refresh ]`, detail overlay at
  44 cols, resize restore), `mouse` (row click select, wheel nudge,
  `[ info ]` chip click → overlay, Enter detail + wheel).
- Perf: `docs/research/native-performance-baseline/143-449-machines-tui-v2-key.json`
  — key→render p95 0.71ms / p99 0.77ms, 0 misses (budget 16/33ms).
- Overlay geometry: pushed views render full-width directly under the
  header chip row (not `shell::overlay_rect`'s centered rect) — the
  2-cell side margins of a centered overlay let console markers
  (`▸`/`❯`/filter echo) bleed through the border. Verified clean in
  `main-05-detail-overlay.txt` / `mouse-04-chip-info.txt`.
- Probe keys/chips (`p`, `a`, `[ probe ]`, `[ probe all ]`) are wired
  but intentionally not exercised in evidence — they would attempt
  real SSH to fixture hosts. Cancel path (`esc`/`ctrl-c` cooperative
  cancel via `task_rx`) preserved from v1.
- Read-only invariant kept: no lifecycle mutations; list merges live
  `herdr machine list --json` with last-known `state.probes` metadata.
- Coexistence: split-pane auxiliary placement unchanged (`tui main`
  entrypoint); covered by `docs/research/tui-v2-coexistence/`.
