# MCP diagnostics TUI — panel-centric surface verification (#409)

Second rollout ticket of the panel-centric TUI program (#392), after the
inbox proof (#394). `plugins/mcp/src/tui.rs` — the read-only diagnostics
browser for the `rebuildup.mcp` capability document — was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

Scope note: the MCP server itself remains NOT screen-ified (ADR-0025);
this surface only browses the plugin's own capability/diagnostics
document. All reads are in-process (`cli::capability_payload`) — the
TUI issues no mutations.

## What changed

| Contract kind | MCP diagnostics surface |
| --- | --- |
| `primary` | capability items list — 24 declared tools + plugin availability rows; `/` text filter, `f` kind cycle (all → tools → plugins), position indicator |
| `context` | docked right-hand inspector for the selected item (wide) or a right-edge sheet (narrow, < 92 cols): kind/access/status/backs-onto/availability summary |
| `expanded` | full-body views with breadcrumb + scrolling: item detail (`enter`), overview (`o`), contract reference (`i`), raw capability JSON (`v`) |
| `overlay` | centered help modal — generated keymap table, required info wrapped never clipped |
| `command` | not used; recorded as absent in `tui_surface.panels` |

Shared layout primitives come from `hoxay-tui::shell`
(`crates/tui/src/shell.rs`): `context_layout` (docked vs narrow),
`sheet_rect`, `overlay_rect`. Plugin-declared breakpoint:
`CONTEXT_BREAKPOINT_COLS = 92`, `CONTEXT_COLS = 40`.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `list ↔ context`; on narrow widths Tab
  toggles the context sheet instead.
- Context-focused keys scroll the inspector; list-focused keys move
  the selection. `r` reloads the capability document on a worker
  thread (read-only; stale results are dropped).
- `Esc` steps back one level (sheet → unfocus → quit at top level);
  `q` quits.
- Mouse (SGR 1006): left click selects a list row or focuses the
  context panel; wheel scrolls the focused panel.
- Modal keys are swallowed while an overlay is open (fixed during
  review: previously `j/k` leaked into the list behind help).

## Real-screen evidence

Driven by `spikes/mcp-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against the release payload
`plugins/mcp/bin/mcp`. No herdr socket is required — the surface reads
the in-process capability document — but the child env is still
scrubbed of ambient `HERDR_*`. Rendered screens and raw PTY
transcripts are committed under `docs/verification/mcp-tui/`:

- `main-01..12`: docked panels, selection, expanded item detail,
  `/`-filter draft + filtered + cleared, kind cycle (tools/plugins),
  expanded overview/reference/raw, help overlay, context focus +
  context scroll (`· ctx` header marker).
- `narrow-01..04`: 70-col no-sheet, sheet open via Tab, sheet closed,
  re-widened to 120 cols → docked context restored.
- `mouse-01..04`: click selects row 3 (`agent_list`), wheel scrolls
  selection to `agent_read`, context-panel click focuses it.

pyte snapshots show occasional `�` cell artifacts where ratatui's
cell-diff skips unchanged cells; the raw typescript confirms the
emitted text is correct and real terminals render it cleanly (same
artifact class accepted in the #394 inbox evidence).

## Performance non-regression

- `99-409_mcp_tui_panel.json` — PTY first-frame/data-usable probe,
  10 runs @ 120x40: data_usable p50 213 ms. This is dominated by the
  unchanged `session.snapshot` capability probe (up to 2 s timeout
  when no socket is reachable) that the legacy TUI already paid on a
  worker thread — the rewrite did not alter the load path.
- `100-409_mcp_tui_key.json` — key→render latency, 60 samples:
  settled p95 0.94 ms, p99 1.13 ms vs the #298 budget p95 ≤ 16 ms,
  p99 ≤ 33 ms, and vs the legacy `kl-mcp-tui-key` baseline p95 1.17 ms
  — improved, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.mcp"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#409`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`; a `tui`
command row marks `interactive_tui: implemented:#409`.
`docs/program/tui-coverage.md` plugin table updated to match.

## Known limitations

- No `command` palette panel (contract-legal subset).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Remaining 12 plugins still ship legacy fullscreen-tab TUIs; rollout
  is tracked by program #392 (#397–#408).
