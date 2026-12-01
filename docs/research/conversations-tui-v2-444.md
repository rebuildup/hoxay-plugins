# Conversations TUI v2 — IA mapping (#444, `tui-surfaces/v2` rollout)

Status: implemented; evidence below. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). GUI counterpart:
`rebuildup/hoxay` `src/components/ConversationsSurface.tsx` (+
`src/shell/conversations.ts`).

## 1. GUI counterpart and placement

The GUI surface is a **single scrollable panel** with a header action
row, an inline search panel, and an expandable session list:

- Header actions: `Index now` (capability-gated icon button) and
  `Refresh`
- `SearchPanel`: query `Input` + `Search` button, result rows, `Load
  more`, restarted-sessions note
- `SessionRow`: disclosure row with status/stale/count badges;
  expanding loads `SessionHistory` (paged `EventRow`s, each
  expandable into `ShowDetail`)

Placement decision: conversations is a global read surface (not
per-pane), so the TUI keeps its standalone pane entrypoint
(`conversations tui main`) while conforming to the v2 in-panel
operation model — chips/fields/menus/state badges/expanded
overlays — so it composes as a herdr auxiliary panel (split/tab)
without the v1 docked-context assumption.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI v2 element | Notes |
| --- | --- | --- |
| Header `Index now` / `Refresh` buttons | action chips `[ index ]` / `[ refresh ]` | `index` chip rendered only when `capability.mutation_commands` contains `index` (same gate as GUI `canIndex`); both keep keyboard equivalents `i`/`r` |
| `SearchPanel` query Input + Search button | `[ search ]` chip → `Prompt` modal with draft input | Enter submits the same `search` domain command; Esc cancels |
| Session disclosure row + badges | console session rows: `❯` cursor, `provider:shortid` label, dim detail (`status · N events · M turns · last ts · cwd` + `STALE`/`error:`/`transcript missing` flags) | stale reason appended to the selected-session summary row |
| Selected-session metadata (v1 context card) | summary row under the chips (`▸ label — detail…`) | condensed; full record reachable via history overlay title |
| `SessionHistory` paged event list | `expanded` overlay (`history — <key> — page x/y`) | `n`/`p` page, `r` reload, wheel scroll, row clicks move selection |
| `ShowDetail` per-event expansion | `expanded` overlay (`expanded — <type> · <event_id>`) | unchanged read-only pager |
| Search results list | same `expanded` overlay (`search — "<q>"`) | shared `EventList` machinery |
| Reindex confirm (GUI has none — plugin mutation) | modal overlay `confirm — reindex` with `[ apply ]`/` [ cancel ]` click targets | unchanged confirm-gate semantics |
| Help/keymap | modal overlay `help` | unchanged |

## 3. Per-section composition (narrow-first)

- Row 0: bold title `conversations — N sessions` + right-aligned
  chips; title ellipsizes before the chip zone.
- Row 1: selected-session summary (dim).
- Optional filter line (`/` editing draft or committed `/query`).
- Rows: session list with cursor, position indicator `n/N`.
- Footer (status row): per-screen hint + notice/capability error.
- Overlays float over the console via `shell::overlay_rect` +
  `Clear`; modals center via `overlay_rect`.

## 4. Deviations from GUI grouping (justified)

- GUI keeps search results inline below the session list; the TUI
  routes both history and search through one paged `EventList`
  overlay — the terminal has no room for two simultaneous lists, and
  the overlay title states which loader feeds it.
- GUI `Load more` button maps to `n` paging (cursor stack), matching
  the existing domain contract.
- The v1 context panel (selected-session card, event card) is
  replaced by the summary row + overlay titles; no information is
  dropped — `stale_reason`, `error`, `transcript missing` remain
  visible.

## 5. State representations

- Session status/error/stale/transcript-missing → inline detail
  flags on rows and the summary row.
- Event rows keep `[type]`/`tN`/timestamp badges.
- Capability gating: `index` chip absent unless advertised;
  `reindex()` still re-checks before opening the confirm modal.

## 6. Proof plan

- PTY evidence (`spikes/conversations-tui/drive.py`, scenarios
  `main`/`narrow`/`mouse`) against the seeded fixture
  (`/tmp/conv-fixture`, `CONV_TUI_SOCKET` pinned to a nonexistent
  socket so transcript reads fail closed).
- Perf: key→render probe vs v1 baseline (`110-401-…-key.json`).
- Coverage: `tui_surface` v2 fields in `tui-coverage.json`.

## 7. Implementation notes (as built)

`plugins/conversations/src/tui.rs` rewritten in place (~2269 →
~1840 lines):

- `Screen::Sessions` is now the always-rendered console; `Events`
  (history/search) and `Detail` render as bordered `expanded`
  overlays via `shell::overlay_rect` + `Clear`; `Prompt` /
  `ConfirmIndex` / `Help` render as centered modal overlays.
- Header chips `[ search ] [ index ] [ refresh ]` with the same
  right-to-left placement simulation as the other v2 consoles —
  `refresh` (the GUI refresh button) is dropped last; `[ index ]`
  needs ≥44 cols and is omitted entirely when the capability does
  not advertise `index`.
- The v1 panel machinery was deleted wholesale: `PanelTag`, `Focus`,
  `PanelRects`, `render_panels`, `render_primary`, `panel_key`,
  `toggle_focus`, `scroll_context`, `context_card`,
  `session_context_card`, `events_context_card`,
  `render_context_panel`, `session_panel_lines`, `CONTEXT_COLS`,
  `CONTEXT_BREAKPOINT_COLS`, and the panel fields on `App`.
- Mouse: `HitMap` records chip/row/modal-button regions each frame;
  clicks dispatch chip actions, select session rows, move the event
  browser scroll, and hit `[ apply ]`/`[ cancel ]` on the reindex
  confirm. Wheel scrolls the top overlay or nudges the console
  cursor.
- Filter semantics unified: `filtered()` and the row renderer both
  use `session_matches` (v1 had two divergent substring matchers —
  cursor could select a row the renderer filtered out).
- `session_detail` gained the `stale_reason` suffix on the summary
  row (previously only visible in the deleted context card).

## 8. Evidence

`spikes/conversations-tui/drive.py` rewritten for v2; 25 artifacts
under `spikes/conversations-tui/evidence/` (stale v1 snaps deleted):

- `main` (11 snaps): console chips + summary row, selection move,
  history overlay, scrolled history, event detail overlay, back to
  console, search prompt modal (`> cache█`), search results overlay,
  help overlay, reindex confirm (`[ apply ]`/`[ cancel ]`), Esc
  cancel — all exit 0.
- `narrow` (4): 70/48/40/100-col console degradation; at 40 cols
  `[ index ]` drops, title ellipsizes before the chip zone.
- `mouse` (7): row click select, wheel cursor nudge, `[ search ]`
  chip click → prompt modal, history overlay, event-row click →
  scroll, event wheel scroll.
- Perf: `141-444-conversations-tui-v2-key.json` — key→render p95
  0.82ms / p99 0.89ms, 0 misses / 60 samples (budget 16/33ms).
