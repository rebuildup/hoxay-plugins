# controls TUI v2 IA mapping — issue #456

Program #392 rollout, plugin `rebuildup.controls`. GUI counterpart:
`hoxay/src/components/ControlsSurface.tsx`.

## GUI operation model (observed)

`ControlsSurface` is a **single-column operations page**: a header
Refresh button, an agent-row list (click selects `selectedPane`), and
a selected-agent section with action buttons/dialogs — send message,
provider command, wait-until status, interrupt, start agent — plus an
outcome line. Mutations run through `controlsProvider` ops
(`send`/`command`/`interrupt`/`wait`/`start`) gated by the capability
document; `pane.focus` is a `__focus__` pseudo-mutation (herdr UI call,
not a CLI command). Stale-generation revalidation aborts agent-scoped
mutations (`mutation_allowed` in `tui_model.rs`).

## v2 mapping

| GUI element | v2 TUI element |
| --- | --- |
| header Refresh button | `[ refresh ]` chip + `R`/`r` — rightmost, drops last at narrow widths |
| (start dialog entry) | `[ start ]` chip + `s` — capability-gated, disabled-with-reason when `mutation_commands` lacks `start` |
| agent rows (click to select) | console rows `pane kind status` with `❯` selection, `/` filter, full-row click hit regions (`HIT_ITEM_BASE + pos`) |
| selected-agent context line | `▸ <label> · <first detail line>` summary row above the list |
| selected-agent action section | expanded `agent <pane>` overlay: bordered frame + action chips `[ send ][ command ][ wait ][ interrupt ][ read ][ rename ][ focus ]` (mutation chips gated via `mutation_allowed`, fail-closed; chips need ≥72 inner cols, keyboard verbs remain at narrow widths) |
| per-op dialogs (send text / command / wait status / rename) | `Prompt`/`Select` modal overlays over the suspended detail |
| confirm dialogs (interrupt / focus) | `Confirm` modal with clickable `[ Confirm ]`/`[ Cancel ]` hit regions; `__focus__` pseudo-mutation routed through `accept_focus_mutation` (pane.focus is not a CLI command — same special-case the keyboard path uses) |
| scrollback read | `v` → bounded scrollback `expanded` overlay |
| help | `?` → keymap modal overlay |

## Layout

`Screen` stack kept (`Main`/`Detail`/`Scrollback`/`Prompt`/`Select`/
`Confirm`/`Help` with `under` suspension); the v1 `Focus`/`PanelRects`/
docked-context machinery is removed. `render_console` draws header
chips + summary + rows + hint footer; `render_detail_expanded` /
`render_scrollback_body` are full-width `expanded` overlays below the
console header row (`Clear` first — console rows must not bleed
through); `render_overlay` centers modal boxes and records Confirm
button + Select row hit regions. Hit ids: chips 1–2, items 100+,
confirm 200/201, select 300+, detail chips 400+.

## Evidence

- `spikes/controls-tui/drive.py` scenarios `main`/`narrow`/`mouse`,
  25 snapshots: console chips, `▸` summary, filtered list (`3/4`),
  detail chips row, prompt/select/confirm/help modals, 70-col narrow
  degradation (detail chips hidden <72 inner, keyboard ops hint
  remains), and pointer proof — row click, wheel nudge, `[ start ]`
  chip → start select, `[ wait ]` detail chip → status select,
  `[ Focus ]` confirm-button click → real `pane.focus` mutation
  (`focused w1:p2`).
- Perf: `docs/research/native-performance-baseline/146-456-controls-tui-v2-key.json`
  — key→render p95 0.19 ms / p99 0.25 ms (budget 16/33 ms), 0 misses.
- Fixture: isolated herdr session `tui394`
  (`CONTROLS_TUI_SOCKET` → its `herdr.sock`, four seeded agent panes).
