# artifacts TUI v2 IA mapping — issue #455

Program #392 rollout, plugin `rebuildup.artifacts`. GUI counterpart:
`hoxay/src/components/ArtifactsSurface.tsx`.

## GUI operation model (observed)

`ArtifactsSurface` is a **single scrollable operations page** with
header actions, a shared filter bar, and three sections:

- header row: intro text + **Register…**, **GC…** (both gated by
  `artifactsSupportsMutation(cap, …)`), **Refresh**
- `FilterBar` — kind / pane / created-by selects shared by the
  registry filter and the search form (search adds since/until)
- `RegistrySection` — `ArtifactRow` per record: filename/title, kind,
  `HonestFlags` badges (payload missing / owner pane absent / oversize
  / warnings), copy-path + per-row deliver/delete buttons gated by
  capability, `ProbeBlock`-style last-known metadata
- `SearchSection` — search form + results
- `VerifySection` — verify-all action + per-artifact results
- dialogs: `RegisterArtifactDialog`, `GcArtifactsDialog`,
  `ArtifactMutationDialog` (deliver/delete with force-confirm)

Mutations are capability-gated and always behind confirmation; the
payload bytes are never rendered (metadata + resolved_path only,
ADR-0024).

## v2 mapping

| GUI element | v2 TUI element |
| --- | --- |
| Register… / GC… / Refresh header buttons | `[ register ] [ gc ] [ verify ] [ search ] [ refresh ]` action chips — capability-gated via `mutation_allowed`, refresh rightmost so it drops last at narrow widths |
| FilterBar selects | `/` list filter (draft + committed) over label+detail text — the honest terminal equivalent of the GUI's kind/pane/created-by selects |
| RegistrySection rows + HonestFlags | console rows reuse `ArtifactItem.label` (`id · kind — title [missing, owner-stale, oversize, refs:N]`) with `❯` selection and full-row click hit regions |
| SearchSection / VerifySection | `[ search ]` chip + `s` key → prompt flow; `[ verify ]` chip + `v` key → `verify` ScrollDetail expanded overlay |
| ArtifactRow detail (metadata, refs, warnings, sha256, path) | Enter/click → `Detail` `expanded` overlay (full-width under the header row) with `d`/`l`/`v`/`o`/`R` verbs |
| ArtifactMutationDialog / GC / Register dialogs | existing `Prompt`/`Select`/`Confirm` screens as centered `overlay` modals — confirm buttons and select rows are click targets |
| Contract/footer | `?`/`h` → help `overlay` modal |

## Placement

Split-pane auxiliary pane (`artifacts tui main`, `open` →
`plugin.pane.open` tab). The console always renders; `Detail` /
`ScrollDetail` are `expanded` overlays drawn full-width directly
under the header chip row (a centered `overlay_rect` leaves 2-cell
side margins where console markers bleed through the border — same
fix as machines #449); `Prompt`/`Select`/`Confirm`/`Help` stay
centered modal `overlay`s.

## Non-goals

Payload bytes are never rendered (ADR-0024) — `o` open-externally
stays the only content affordance. Non-TTY plain list unchanged.
Stale-generation revalidation and force-confirm delete are unchanged.

## Verification (#455)

- Real-screen evidence: `spikes/artifacts-tui/evidence/` — scenarios
  `main` (console, selection, `/` filter draft+commit, detail expanded
  overlay, delete confirm modal, verify-all expanded overlay, help
  modal, register prompt modal), `narrow` (70→44 cols chip degradation
  `[ register ] [ gc ] [ verify ] [ search ] [ refresh ]` →
  `[ verify ] [ search ] [ refresh ]`, detail overlay at 44 cols,
  resize restore), `mouse` (row click select, wheel nudge, `[ gc ]`/
  `[ search ]` chip clicks → prompt modals, detail overlay + wheel).
- Perf: `docs/research/native-performance-baseline/144-455-artifacts-tui-v2-key.json`
  — key→render p95 0.18ms / p99 0.30ms, 0 misses (budget 16/33ms).
- All v1 panel machinery removed (`Focus`, `PanelRects`,
  `panel_key`, `render_panels`, `render_context_panel`, context
  sheet); Tab no longer cycles a context panel — there is none.
- Pointer parity: every console op has a keyboard equivalent; modal
  confirm/select controls are click targets in addition to keys.
- Coexistence: split-pane auxiliary placement unchanged; covered by
  `docs/research/tui-v2-coexistence/`.
