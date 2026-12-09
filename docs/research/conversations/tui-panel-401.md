# Conversations TUI — panel-centric surface verification (#401)

Seventh rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), and the automations browser (#400). The
`conversations tui` surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/conversations/src/tui.rs` keeps its single-screen controller
(`screen: Screen`, no stack), hand-rolled session list, `EventList`
paged event browser, provider transcript search, detail view, and the
reindex mutation flow, but rendering and input now follow the
contract's panel kinds:

| Contract kind | Conversations surface |
| --- | --- |
| `primary` | the session list (`Screen::Sessions`) and the event history browser (`Screen::Events`) — bordered `sessions — N` / `history — <key> — N` frames with position indicator and page marker |
| `context` | docked right-hand inspector for the primary selection (wide) or a right-edge sheet (narrow, < 92 cols): session card (provider/session/key/status/events·turns/last/cwd/hints) or event card (page/events summary plus the focused event's type/id/turn/timestamp/model/usage/text) |
| `expanded` | `Screen::Detail` (full event record) and `Screen::Events` page bodies — now bordered full-body `expanded —` frames |
| `overlay` | centered modals over the suspended sessions panels: `Prompt` (search query), `ConfirmIndex` (reindex consequence), `Help` keymap |
| `command` | not used; recorded as absent in `tui_surface.panels` |

Unlike the stack-based siblings, conversations has no screen stack:
`Prompt`/`ConfirmIndex`/`Help` are modal overlays that suspend the
sessions panels (`suspended` flag forces primary focus while an
overlay is up), and `Detail` is the expanded view reached from the
event browser. `Screen::panel_tag()` maps `Sessions`/`Events` to
`PanelTag`s; `is_panel_screen()` is true only for those two — every
other screen renders the classic fallback path.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context panel; primary-focused keys move the selection. Verbs
  (`enter`, `s` search, `i` reindex, `/` filter on sessions;
  `enter` detail, `n/p` page, `r` reload on events) always act on
  the primary selection regardless of focus.
- `Esc` steps back one level: sheet → unfocus → leave the event
  browser to sessions → quit at the root.
- SGR mouse: left click selects a session/event row or focuses the
  context panel; wheel scrolls the focused panel (event list or
  context card). Overlays ignore the pointer.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`; `list_chrome` is `0` (the hand-rolled list owns
its own row chrome).

## Bug fixed during migration

`session_panel_lines` clipped each session row to the column budget
but counted `used` as if two extra columns were reserved, so the
detail tail (`· <cwd>` / `(no cwd)`) never rendered even when space
remained. The count is now `+1` with `" "+clip(...)`, and the detail
column is visible at wide sizes.

## Real-screen evidence

Driven by `docs/verification/conversations-tui/drive.py` (pyte PTY driver;
scenarios `main`, `narrow`, `mouse`) against a seeded fixture state
dir (`/tmp/conv-fixture`: 5 sessions — `sess-aaa` with 40 events /
10 turns incl. a long-text event, `sess-bbb`/`sess-eee` empty,
`sess-ccc` 8 events, `sess-ddd` opencode; `HERDR_PLUGIN_STATE_DIR`
pointed at the fixture, `CONV_TUI_SOCKET` at a nonexistent socket so
provider transcript reads fail closed — events render from the
normalized `events/*.jsonl` store only). Rendered screens and raw
PTY transcripts are committed under `docs/verification/conversations-tui/`:

- `main-01..14`: docked panels on the session list, selection move,
  context focus (`· ctx` status marker) + context scroll (`1/8` →
  `2/8` position hint), event browser panels with per-event context
  card, expanded event detail (`expanded — message · evt-012`),
  Esc step-back to sessions, search prompt overlay, help overlay,
  reindex confirm overlay, Esc cancel.
- `narrow-01..05`: 70-col primary-only, context sheet via Tab
  (`· ctx` marker), sheet scroll, Esc close, re-widened to 100 cols →
  docked context restored.
- `mouse-01..05`: click selects a session row, wheel scrolls the
  event list (`16-39/40`), context-panel click focuses it (`· ctx`),
  wheel scrolls the focused context card.

## Performance non-regression

- `109-401_conversations_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 6.4 ms, data_usable p50
  6.6 ms, 10/10 markers, all exits 0.
- `110-401_conversations_tui_key.json` — key→render latency, 60
  samples alternating `j`/`k`: settled p95 0.59 ms, p99 1.36 ms vs
  the #298 budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.conversations"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#401`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- No `command` palette panel (contract-legal subset).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- The `Prompt`/`ConfirmIndex`/`Help` overlays keep their classic
  centered render — overlays are exempt from the primary/context
  split.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
