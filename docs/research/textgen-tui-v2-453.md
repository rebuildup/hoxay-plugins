# textgen TUI v2 IA mapping — issue #453

Program #392 rollout, plugin `rebuildup.textgen`. GUI counterpart:
`hoxay/src/components/TextGenSurface.tsx`.

## GUI operation model (observed)

`TextGenSurface` is a **single operations page** with sections:

- `TasksSection` — one `TaskRow` per advertised task: kind, description,
  `requiresOptIn` badge, git `paths`, output contract, `requiredInput`,
  `inputFields`
- `ProvidersSection` — `ProviderCard` rows for `agentProviders` /
  `apiProviders` with `StatusBadge` availability
- `GitContextSection` — preview of the repository input the git adapter
  would feed a task (loaded on demand; no provider invoked)
- `GenerateSection` — provider select, model input, per-task input
  fields, confirm dialog ("Generate with …?"), result panel with copy
  affordance; result is transient ("not retained" by the contract)
- header **Refresh** button

Mutations (`TEXTGEN_MUTATION_COMMANDS`) are confirm-gated; generation
input goes over plugin CLI stdin and the result is shown once.

## v2 mapping

The TUI's `Screen::Tasks` task list **is** the GUI `TasksSection`
condensed to a selectable console list; the generate flow is the GUI
`GenerateSection` expressed as the modal chain Prompt → Select
(provider) → Confirm → `Screen::Result`.

- **Header chips** `[ generate ] [ refresh ]` right-aligned — the two
  GUI-level actions (start generation on the selected task; reload
  capability). Title carries the task count.
- **Selected-task summary row** (`▸ kind — description …`) — the
  `TaskRow` detail condensed to one line; the full task contract
  (paths/output/requiredInput/inputFields) stays reachable via `c`
  copy and the per-task detail rendered inside the generate flow.
- **Task rows** (`❯`/`  `, hit-region per filtered position) — click
  selects, Enter starts the generate flow. `/` filters across kind +
  description (AND-of-terms substring, same semantics as v1).
- **`Screen::Result`** — expanded bordered overlay below the header
  with `Clear` first (marker-bleed guard, same recipe as controls /
  machines); `c` copies, `Esc`/`Enter` returns to the console.
- **Modals** — `Prompt` (model override / git-pane / input fields),
  `Select` (flow provider), `Confirm` (opt-in / generate) all render as
  centered bordered overlays with `Clear`; Select item rows and
  Confirm buttons carry hit regions so mouse activation matches
  keyboard parity.
- **Narrow (<92 cols)** — chips drop by priority (refresh first),
  title ellipsizes, rows clip honestly; overlays go full-width.
- **Removed v1 machinery** — `Focus`/`PanelRects`, `render_panels`,
  `render_context_panel`, `panel_key`, `toggle_focus`, `scroll_context`,
  `is_panel_screen`, `CONTEXT_*` consts, the `/`-filter context sheet,
  and `SelectList::render` (superseded by `render_panel` used by the
  select modal).

## Evidence

- `spikes/textgen-tui/drive.py` scenarios `main` / `narrow` / `mouse`
  (pyte PTY driver, isolated herdr session `tui394`): console chips,
  selection, `/` filter commit/clear, generate-flow modal chain,
  bordered provider select, result overlay, chip/row/wheel mouse hits.
- Perf baseline `docs/research/native-performance-baseline/147-453-textgen-tui-v2-key.json`:
  key→render settled p95 0.17 ms / p99 0.30 ms (budget 16/33 ms), 0 misses.
