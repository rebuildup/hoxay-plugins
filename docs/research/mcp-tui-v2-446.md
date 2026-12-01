# mcp TUI v2 IA mapping — issue #446

Program #392 rollout, plugin `rebuildup.mcp`. GUI counterpart:
`hoxay/src/components/McpSurface.tsx` (+ `src/shell/mcp.ts`).

## GUI operation model (observed)

`McpSurface` is a **read-only diagnostics document**, not an operations
console. It renders one scrollable page with sections:

- header note + a single **Refresh** button (`refreshMcp`)
- Session section (reachable/session name, `StatusBadge` access level)
- Access section (declared levels, default, negotiated)
- Tool table — one `ToolRow` per tool: name, access `StatusBadge`,
  read-only `StatusBadge`, status `StatusBadge`
- Sibling plugin availability — one card per plugin: id, `available`/
  `unavailable` `StatusBadge`, resolved-via or honest error
- Diagnostics section — upstream gaps, error codes, surface statuses
- footer line: contract + version

There are **no inputs, menus, mutations or navigation state** in the GUI.
The TUI keeps its richer item browser (unified tools+plugins list,
`/` filter, `f` kind cycle) because the capability document is the only
data source and the list is the honest projection of the GUI's two
tables.

## v2 mapping

| GUI element | v2 TUI element |
| --- | --- |
| Refresh button | `[ refresh ]` action chip (primary, rightmost) |
| Tool table / plugin cards | console rows: `kind name … status` with row hit regions; Enter/click → `expanded` detail overlay |
| StatusBadge per row | right-aligned status tag + kind tag (dim) — same information, terminal idiom |
| Document sections (session/access/tools/plugins/diagnostics) | `expanded` overlays: `[ overview ]` (session+access+counts), `[ reference ]` (errors/gaps/resolution), `[ raw ]` (JSON) — reachable via chips and `o`/`i`/`v` keys |
| — (no GUI control) | `f` kind cycle shown as a `[ kind: all|tools|plugins ]` chip; `/` filter field hint in footer |

## Placement

Split-pane auxiliary pane (tui-v1 `main` entrypoint). The console fills
the pane body; `expanded` views and help are bordered `overlay`s over
the console per `tui-surfaces/v2` §3 — the console is never replaced.

## Non-goals

No mutations (diagnostics only — `serve` is never spawned), no new data
sources, non-TTY plain summary unchanged.

## Verification (#446)

- Real-screen evidence: `spikes/mcp-tui/evidence/` — scenarios `main`
  (console, selection summary, item-detail/overview/reference/raw
  expanded overlays, filter, kind cycle, help, reload), `narrow`
  (70/44 cols chip degradation + detail overlay + resize restore),
  `mouse` (row click select, wheel move, `[ overview ]` chip click).
- Perf: `docs/research/native-performance-baseline/142-446-mcp-tui-v2-key.json`
  — key→render p95 1.22ms / p99 1.26ms, 0 misses (budget 16/33ms).
- Narrow honesty: doc-view chips (`overview`/`reference`/`raw`) hide
  below 64 cols; `[ kind:* ]` + `[ refresh ]` always render; the title
  ellipsizes before the chip zone. Verified at 44 cols.
- Coexistence: split-pane placement unchanged (`tui` entry, `tab`
  placement for `open`); covered by `docs/research/tui-v2-coexistence/`.
