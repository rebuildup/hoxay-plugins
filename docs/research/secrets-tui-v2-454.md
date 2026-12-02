# secrets TUI v2 IA mapping — issue #454

Program #392 rollout, plugin `rebuildup.secrets`. GUI counterpart:
`hoxay/src/components/SecretsSurface.tsx`.

## GUI operation model (observed)

`SecretsSurface` is a **single scrollable operations page** with
header actions and three sections:

- `ProviderCard` — provider name / CLI version / reachability
  `StatusBadge`, **Probe reachability** button
  (`capability --probe`, guaranteed-absent sentinel — never touches a
  real secret)
- `BindingsSection` — one toggle-select row per binding (name, env,
  project id, ref) plus `invalidBindings` error rows; rows are the
  multi-select input for resolve/inject/run
- `ResolveSection` — **Preview resolve** button → per-binding status
  badges (metadata only; the contract has no value-returning command)
- `MutationsSection` — inject surface picker (workspace/tab/pane +
  workspace id + target pane + direction + cwd + label) and run
  command+args inputs, both behind a confirm dialog
  ("Inject secrets into a new herdr surface?" / "Run command with
  resolved secrets?")
- header **Refresh** button (`refreshSecrets`)

Secret values are never rendered anywhere — names/env/ref metadata
only (ADR-0027).

## v2 mapping

| GUI element | v2 TUI element |
| --- | --- |
| ResolveSection "Preview resolve" | `[ resolve ]` chip + `r` key → pick-bindings `Select` modal → resolve `ScrollView` expanded overlay |
| MutationsSection inject / run | `[ inject ]` / `[ run ]` chips + `i`/`n` keys → surface/direction/pane/cwd prompt chain → `Confirm` overlay (capability-gated via `mutation_allowed`, fail-closed) |
| ProviderCard / capability info | `[ capability ]` chip + `c` key → pick-bindings → capability `ScrollView` overlay |
| config --init (TUI-only) | `[ init ]` chip + `w` key → pick-bindings → `Confirm` overlay |
| Refresh header button | `[ refresh ]` chip + `R` key — rightmost so it drops last at narrow widths |
| BindingsSection toggle rows | console rows `name → env` with `❯` selection, `/` filter, click hit regions, disabled invalid bindings |
| binding row detail (env/ref/project/invalid) | Enter/click → `binding <name>` `ScrollView` as `expanded` overlay with `r`/`n`/`i` verbs in footer |
| MutationsSection confirm dialogs | existing `Confirm` modal — buttons are click targets (`[Write config]`/`Cancel` etc.) |
| surface/pane/cwd inputs | existing `Prompt` modals (keyboard-only fields; Enter submits) |
| Contract/footer | `?`/`h` → help `expanded` overlay |

## Placement

Split-pane auxiliary pane (`secrets tui main`, `open` →
`plugin.pane.open` tab). The console always renders; pushed
`ScrollView`s (binding detail, resolve/inject/capability results,
help) are `expanded` overlays drawn full-width directly under the
header chip row; `Prompt`/`Select`/`Confirm` render as centered
modal `overlay`s over the suspended console.

## Non-goals

Secret values are never rendered (ADR-0027) — the view model keeps
its metadata whitelist. `run` keeps the terminal hand-off
(`run_handoff` respawn). Non-TTY plain list unchanged. The v1
primary+context panel split is removed entirely — the GUI has no
secondary pane; the selected-binding summary row carries the
context the context panel used to show.

## Verification (#454)

- Real-screen evidence: `spikes/secrets-tui/evidence/` — scenarios
  `main` (console chips+summary+rows, selection move, `/api` filter
  draft+commit, Enter → `binding api-token` expanded overlay, `r` →
  select-bindings modal, `w` → pick → `Write starter secrets
  config?` confirm modal, `?` → help overlay), `narrow` (56→44 cols:
  `[ resolve ] [ inject ] [ capability ]` drop by min-width,
  `[ run ] [ init ] [ refresh ]` survive), `mouse` (row click
  select, wheel nudge, `[ capability ]` chip click → select modal,
  detail overlay + wheel).
- Perf: `docs/research/native-performance-baseline/145-454-secrets-tui-v2-key.json`
  — key→render p95 0.55ms / p99 0.77ms, 0 misses (budget 16/33ms).
- All v1 panel machinery removed (`Focus`, `PanelRects`,
  `panel_key`, `render_panels`, `render_primary`,
  `render_context_panel`, context sheet, `· ctx` status marker);
  Tab no longer cycles a context panel — there is none.
- Pointer parity: every console op has a keyboard equivalent; modal
  confirm buttons and select rows are click targets in addition to
  keys. Mutations remain capability-gated and confirm-gated.
- Coexistence: split-pane auxiliary placement unchanged; covered by
  `docs/research/tui-v2-coexistence/`.
