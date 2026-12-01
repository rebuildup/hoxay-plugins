# Usage TUI v2 — IA mapping (#438, `tui-surfaces/v2` rollout)

Status: implemented; evidence below. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). Reference
implementations: `plugins/git/src/tui.rs` (#430),
`plugins/inbox/src/tui.rs` (#431). GUI counterpart:
`rebuildup/hoxay` `src/components/UsageSurface.tsx`
(FilterBar / QuotaSection / report bodies).

## 1. GUI counterpart and placement

The GUI usage surface is a **report console**, not a master-detail
browser:

- `FilterBar`: provider input + window preset picker + breakdown
  dimension picker + reload/force actions
- Report-kind tabs: `usage | quota | cost | divergence`
- Report body: totals/coverage/breakdown sections for usage; per-provider
  quota rows with status for quota; cost/divergence tables
- Row selection opens a detail view

Placement decision (same as git #430): the surface is contextual —
auxiliary panel beside the agent/work pane is the primary target
(`split`, `focus=false` on open), `tab` kept for workspace-scale use.
The surface itself is placement-agnostic and renders honestly at any
width.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI element (v2 §3.1) |
| --- | --- |
| Report-kind tabs | **section tab strip** — `[ usage ] quota cost divergence`; `Tab`/`]`/`[` or `1`–`4` cycles; click hits per tab |
| FilterBar provider input | **field** — `provider: [ all time ]` inline-editable; `p` focuses, Enter commits + reloads |
| Window preset picker | **action chip** `[ all time ▾ ]` opening a **menu** overlay (`SelectKind::Window`) |
| Breakdown dimension picker | **action chip** opening **menu** (`SelectKind::Breakdowns`); row drill-down opens `BreakdownRows { dim }` menu |
| Reload / force-refresh icons | **action chips** `[ reload ]` / `[ force ]` with hit rects; `r`/`R` keys |
| Usage report body (totals, cache tokens, coverage, breakdowns, sessions) | **scrollable body rows** — `BodyRow` list with j/k + wheel scroll, `1`–`4` section jump |
| Quota provider rows | **list rows** with cursor; per-row state shown via glyph+label (supported/issues), Enter → detail |
| Cost / divergence tables | same row model; Enter → **expanded** detail overlay pager |
| Detail view | **expanded** overlay (`render_detail_overlay`) — pager-style body over the console |
| Empty/error/loading states | honest inline states in the body area (unchanged semantics from v1 loaders) |

## 3. Per-section composition (narrow-first)

- Header row: `usage — <section> scroll x/y` + `[ reload ]`/`[ force ]`
  chips right-aligned.
- Tab row: section tabs left; `provider:` field + window chip right.
  Below 56 cols the provider/window cluster is hidden entirely — the
  keys (`p`/`w`) still work, and the status line says so.
- Body: report rows; item-detail meta line drops below 56 cols.
- Footer: key hints (`1-4 sections · tab cycle · p provider · w window
  · b breakdowns · r reload · j/k move · enter detail`).

## 4. Deviations from GUI grouping (justified)

- GUI `FilterBar` is a dedicated toolbar row; at split widths (40–80
  cols) a full toolbar would consume a third of the height, so provider
  field + window chip share the tab row and hide below 56 cols rather
  than wrapping.
- Breakdown drill-down is a two-level menu (`Breakdowns` →
  `BreakdownRows`) instead of the GUI's inline expandable sections —
  menus keep the body scroll position stable and match the v2 menu
  element.
- Quota "state" is glyph+label text (`status=supported`, issue counts)
  rather than colored badges only — color is never the sole signal
  (contract §5).

## 5. State representations

- Report kind: highlighted tab label + `·` marker on the active tab.
- Provider/window: field text shows committed value; menu selection
  applies immediately.
- Quota rows: provider name + status glyph + session/issue counts.
- Attention: `!` notice line for failed reloads; stale/empty reports
  render honest empty states (v1 loader semantics preserved).

## 6. Proof plan

- Coexistence: auxiliary `split` placement beside an agent pane —
  same mechanism proven in `docs/research/tui-v2-coexistence/` for
  git/inbox; usage is placement-agnostic.
- Transitions: real-screen evidence — tab cycle, provider field
  commit, window/breakdown menus, detail expanded pager, quota/cost/
  divergence sections — before/after frames.
- Independent design review: vision-model pass on captured frames.
- Perf: key→render probe vs v1 baseline (`112-402-usage-tui-key.json`).
- Coverage: `tui_surface` v2 fields (`placements`, `elements`,
  `narrow_mode`, `coexistence_evidence`).

## 7. Implementation notes (as built)

- `plugins/usage/src/tui.rs` rewritten around a single
  `Screen::Surface`-style console: `Section` enum
  (`Usage`/`Quota`/`Cost`/`Divergence`) replaces the v1 report picker;
  `SelectKind` is now `Window | Breakdowns | BreakdownRows{dim}`.
- Direct-operation elements reuse `hoxay_tui::elements`:
  `FieldState` for the provider filter, `SelectScreen`-style menu
  overlays for window/breakdown pickers, `action_chip`-style `[ reload ]`
  /`[ force ]`/tab hits, expanded detail overlay pager.
- Hit ids: `HIT_REFRESH`/`HIT_FORCE`, `HIT_TAB_BASE+section`,
  `HIT_PROVIDER`, `HIT_WINDOW`, `HIT_ITEM_BASE+row`, `HIT_MENU_BASE+row`.
  Surface/tab hits register only while the console is topmost so menu
  and detail overlays cannot be click-through-ed (the #436 lesson).
- Every pointer op has a keyboard equivalent: tab clicks ↔ `Tab`/`1-4`,
  provider field click ↔ `p`, window chip ↔ `w`, breakdown chip ↔ `b`,
  reload/force ↔ `r`/`R`, row click ↔ cursor+Enter, wheel ↔ j/k scroll.
- Width modes: provider+window cluster hidden <56 cols; item detail meta
  drops <56; verified at 40/48/70/120.

## 8. Evidence

- `spikes/usage-tui/evidence/` — PTY+pyte drive harness, scenarios:
  - `main` (14 snaps): console render, section scroll, breakdown menu,
    breakdown rows, detail overlay, window menu + apply, provider
    field draft + commit, quota/cost/divergence sections.
  - `narrow` (6 snaps): 70-col usage/quota, 48-col, 40-col, sheet
    scroll, wide-again restore.
  - `mouse` (7 snaps): tab click → quota, row click → detail, wheel
    scroll, provider field click → edit → apply, reload chip click.
  All exits clean; stale v1 panel evidence removed.
- Perf: `native-performance-baseline/138-438-usage-tui-key.json` —
  key→render settled p95 0.82 ms / p99 0.83 ms (budget 16/33 ms),
  0 misses / 60 samples @120x36; vs v1 `112-402` p95 0.79 ms — no
  regression.
- Fixture: `/tmp/conv-fixture` conversations state +
  `/tmp/usage-tui-state` quota/pricing caches via
  `HERDR_USAGE_CONVERSATIONS_*`/`HERDR_PLUGIN_STATE_DIR` against the
  isolated `tui394` herdr session.
