# usage TUI — tui-surfaces/v2 IA mapping (#438)

Program #392 rollout. Contract: `docs/contracts/tui-surfaces-v2.md`
(ADR-0039). GUI counterpart: `rebuildup/hoxay`
`src/components/UsageSurface.tsx` (+ `src/shell/usage.ts`).

## 1. GUI counterpart and placement

The GUI usage surface is a **report console**, not a master-detail
browser:

- Report-kind selector + machine scope (parent shell)
- `FilterBar`: provider text input + `from`/`to` datetime inputs
  (debounced aggregation)
- `QuotaSection`: per-machine quota — provider cards and hub cards,
  each with status badge, quota windows (used %, reset time), and
  nested-account description
- Usage report body: warnings/hint notes → totals metric row →
  cache-token provider rows (status badge each) → breakdown tables by
  dimension → coverage footer

Placement: session-level auxiliary surface. `split` beside agent panes
is the primary target (same as git/inbox); `tab` kept for
workspace-scale use.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI element (v2 §3.1) |
| --- | --- |
| Report-kind selector | **section tab strip** — `usage quota cost divergence` (the four `REPORTS` entries promoted from a picker screen to tabs) |
| Machine scope | stays an entry-point arg / status-strip label (no GUI picker inside the surface) |
| FilterBar provider/from/to inputs | **fields** on the tab strip or a dedicated filter row — `provider:` **field**, `from:`/`to:` **fields**; `/`-style focus keys, `Enter` commits and re-runs the report |
| Quota provider/hub cards | **rows** grouped by provider with **state badges** (`quotaStatus`/`cacheStatus` → glyph+label, never color-only); quota windows as dim meta on the row |
| Quota window bars | **state** text (`72% · resets 14:00`) — bars do not map to text; percent + reset is the honest equivalent |
| Cache-token provider rows | rows with **state** badge (`reported`/`estimated`/`unavailable`) |
| Breakdown tables | **sections** per dimension (provider/model/host/project/session/pane) with aligned columns; row → **expanded** pager for the full entry |
| Totals metric row | **state strip** second line or a pinned totals row (label: value pairs) |
| Warnings/hint/source-incomplete | **state** badges + dim note lines (never hidden) |
| Coverage footer | dim status line (`coverage: n/m sessions`) |
| Divergence verdicts | rows with **state** badge per verdict (`match`/`over`/`under`/`unknown`) |
| Cost report | same breakdown-table treatment as usage; estimate disclaimer as state note |
| `?` help | **overlay** keymap |

## 3. Per-section composition (narrow-first)

- **usage / cost**: state strip → filter fields row → totals row →
  breakdown **sections** → status/hint line. Dimension switcher is a
  **menu** (`d` or click), not a separate screen.
- **quota**: state strip → provider/hub grouped rows with badges and
  window meta → status line. No filter fields (GUI shows all machines'
  providers for the scoped machine).
- **divergence**: state strip → verdict rows side-by-side (quota vs
  measured) → status line.

Width modes per contract §6: ≥92 full layout; 56–91 tabs + reduced
columns; 40–55 abbreviated tabs, single-column rows, chips drop to
menu/keys; <40 essential rows only.

## 4. Deviations from GUI grouping (justified)

- GUI debounces filter input; TUI commits on `Enter`/field blur —
  report reload is explicit, matching the existing `Refresh` action.
- GUI breakdown tables scroll horizontally; TUI ellipsizes columns at
  narrow widths and offers the **expanded** pager for full rows.
- Quota hub cards collapse to a single grouped row set — nested
  accounts render as indented sub-rows, not cards.

## 5. Mouse / keyboard parity

Every pointer op keeps a keyboard equivalent (contract §5): tab clicks
↔ `1`–`4`/`Tab`, field clicks ↔ focus keys, dimension menu rows ↔
`j/k`+`Enter`, row clicks ↔ `j/k`+`Enter` → expanded, refresh chip ↔
`r`, wheel ↔ `j/k`/`pgup`/`pgdn`.
