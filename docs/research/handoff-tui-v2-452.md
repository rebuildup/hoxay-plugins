# handoff TUI v2 IA mapping — issue #452

Program #392 rollout, plugin `rebuildup.handoff`. GUI counterpart:
`hoxay/src/components/HandoffsSurface.tsx`.

## GUI operation model (observed)

`HandoffsSurface` is a **registry + detail operations page**:

- header **Refresh** button (`refreshHandoffs`)
- record list rows (id, status badge, strategy, relationship,
  timestamps) — click selects
- detail pane per record: `PayloadSection`, `ExecutionSection`,
  lineage/relationship rows
- per-record mutation row — **Execute / Delegate / Merge back**
  buttons rendered only when `handoffsSupportsMutation(cap, cmd)`
  (capability-gated), each opening a confirm dialog with mode/strategy
  selects, optional task/note inputs, and execute-only flags
  (`noExecute`, cleanup-created-surface); `record only` for merge-back
- `create` is never offered in the GUI — records are created by agents
  via CLI/MCP

## v2 mapping

The TUI's `Screen::List` record browser **is** the GUI registry;
`Screen::Detail` is the GUI detail pane; the multi-step flows
(`createFlow`, `executeFlow`, `delegateFlow`, `mergeBackFlow`,
`filterFlow`) are the GUI mutation dialogs expressed as the existing
Prompt/Select/Confirm modal chain.

- **Header chips** `[ create ] [ filter ] [ refresh ]` right-aligned —
  `create`/`filter` mirror TUI-only flows the GUI delegates to agents;
  `refresh` mirrors the GUI Refresh button. Title carries the record
  count and active status filter.
- **Meta line** — `status:<filter> · <pinned target label>` (the GUI
  shows host/session context implicitly; the TUI pins it honestly).
- **Selected-record summary row** (`▸ id [status strategy] — status: …
  strategy: …`) — the GUI detail pane's identity line condensed; the
  full `status` payload remains in the Detail overlay.
- **Record rows** (`❯`/`  `, hit region per filtered position) — click
  selects, Enter opens Detail. `/` filters across label+detail
  (AND-of-terms substring, same semantics as v1).
- **Detail overlay** — expanded bordered view full-width under the
  header with `Clear` first; a chip row `[ execute ] [ delegate ]
  [ merge ] [ reload ]` mirrors the GUI mutation row (capability-gated
  via `mutation_allowed`, same confirm/revalidate flows as the keys
  `x`/`d`/`m`/`r`; `i`/`f`/`R`/`s` stay keyboard with the ops hint
  line preserved inside the body).
- **Scroll overlay** — resume-info read view, expanded bordered,
  wheel/keys scroll, `n/max` position.
- **Modals** — Prompt (manual border + `Clear`), Select (bordered
  `Block` + `Clear`, item-row hit regions), Confirm (bordered + `Clear`,
  `[label]`/`[Esc] cancel` button hit regions honoring
  `focus_confirm` and `refresh_detail_on_cancel`).
- **Narrow (<92 cols)** — chips drop by priority, title/meta/rows clip
  honestly, overlays go full-width.
- **Removed v1 machinery** — `Focus`/`PanelRects`, `render_panels`,
  `render_primary`, `panel_title`, `panel_count`, `context_card`,
  `render_context_panel`, `panel_key`, `toggle_focus`, `scroll_context`,
  `filtering`, `is_panel_screen`, `CONTEXT_*` consts, the context
  sheet, and `SelectList::render`/`is_filtering` (superseded by
  `render_panel` used by the console and select modal).

## Evidence

- `spikes/handoff-tui/drive.py` scenarios `main` / `narrow` / `mouse`
  (pyte PTY driver, isolated herdr session `tui394`, seeded state
  `/tmp/handoff-tui-state`): console chips, selection, detail/scroll
  expanded overlays, create-flow select modal, `/` filter, row/wheel/
  chip mouse hits.
- Perf baseline `docs/research/native-performance-baseline/148-452-handoff-tui-v2-key.json`.
