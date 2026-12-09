# Controls TUI — panel-centric surface verification (#403)

Ninth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), and the usage reports surface (#402).
The `controls tui` surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/controls/src/tui.rs` keeps its single `screen` state field
(`Main` agent list / `Detail` / `Scrollback` / modal `Prompt` /
`Select` / `Confirm` / `Help`), the `/` filter draft, the start-flow
wizard, and every mutation verb (send / command / wait / interrupt /
scrollback read / rename / focus / agent.start), but rendering and
input now follow the contract's panel kinds:

| Contract kind | Controls surface |
| --- | --- |
| `primary` | `Screen::Main` — bordered `agents — N` frame listing reported agents (pane id · kind · status) |
| `context` | docked right-hand inspector for the selected agent (wide) or a right-edge sheet (narrow, < 92 cols): the agent's `SelectItem.detail` card (pane / agent+status / state_change_seq / workspace·tab / cwd / session) plus `enter — detail · / filter` |
| `expanded` | `Screen::Detail` (agent identity + ops hint, scrollable) and `Screen::Scrollback` (bounded scrollback read) — bordered full-body `expanded —` frames |
| `overlay` | `Screen::Prompt` (text entry), `Screen::Select` (item picker, incl. `/` filter), `Screen::Confirm` (mutation confirm), `Screen::Help` (keymap) — centered boxes over the suspended base view |
| `command` | not used; recorded as absent in `tui_surface.panels` |

The single-screen architecture maps onto the contract through an
`under: Option<Screen>` field: every screen transition funnels through
`set_screen()`, which captures the suspended base when an overlay-type
screen opens (`is_overlay_screen()` = Prompt/Select/Confirm/Help) and
clears it when a base screen (`Main`/`Detail`/`Scrollback`) becomes
active. `render()` computes the base view — `render_panels` for Main,
`render_detail_expanded`/`render_scrollback_body` for the expanded
views — then draws `render_overlay` on top when suspended, so a Prompt
opened from Detail shows the detail frame beneath the modal.

`is_panel_screen()` maps `Screen::Main` only; Detail/Scrollback are
`expanded`. `App` gained `under`, `focus`, `context_scroll`,
`context_sheet`, and `panels: Option<PanelRects>` (hit-test geometry
recorded during `render_panels`); `reset_panel_state()` runs whenever
the base screen changes so a stale sheet cannot leak across views.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, `/` filter, `enter` detail, `s` start flow, `?`
  help, `r` refresh, `q`/`Esc` quit). `Esc` steps back one level:
  sheet → unfocus → the screen's own back/quit handling.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel — the context card, the
  primary list selection, or the expanded view's scroll offset.
- `/` filter draft mode swallows every key including Tab — panel
  navigation resumes after the filter commits or cancels.
- Overlays ignore the pointer entirely; every overlay operation
  (submit/cancel/navigate) already has keyboard equivalents.

Overlay Esc semantics are unchanged from the legacy surface: cancel
always returns to `Screen::Main` (the suspended base is display-only,
matching the pre-panel behavior where prompts exited to the list).

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `docs/verification/controls-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) against the isolated herdr session
`tui394` (`CONTROLS_TUI_SOCKET` → its `herdr.sock`, four seeded agent
panes: claude blocked / claude working / codex idle / claude idle).
Rendered screens and raw PTY transcripts are committed under
`docs/verification/controls-tui/`:

- `main-01..13`: docked `agents`+`context` panels, selection move
  updating the card, context focus (`· ctx` footer marker), expanded
  agent detail with scroll (`1/10` position hint), rename `Prompt`
  overlay over the suspended detail, focus `Confirm` overlay
  (`[ Focus ] [ Cancel ]`, Esc cancel → Main), `/claude` filter draft
  in the panel border title (`agents · /claude — 3`), start-flow
  `Select` overlay (content-sized, shell-pane picker with disabled
  reasons), and the `Help` keymap overlay.
- `narrow-01..05`: 70-col primary-only list, context sheet via Tab
  (`· ctx` marker), Esc sheet close, re-widened to 100 cols → docked
  context restored.
- `mouse-01..06`: SGR click selects `w1:p2` (context card follows),
  wheel nudges the list selection, click on the context panel focuses
  it (`· ctx`), click+Enter opens the expanded detail, wheel scrolls
  the detail body.

## Performance non-regression

- `113-403_controls_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 3.0 ms, data_usable p50
  4.5 ms, p95 5.0 ms, 10/10 markers, all exits 0.
- `114-403_controls_tui_key.json` — key→render latency, 180 samples
  alternating `j`/`k`: settled p95 4.28 ms, p99 5.05 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.controls"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#403`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Overlay Esc returns to `Main` rather than the suspended base view —
  preserved legacy semantics (`handle_prompt_key`/`handle_confirm_key`
  always exited to the list); the suspended base is rendered for
  context only.
- The agent context card is short (six `SelectItem.detail` lines), so
  context scrolling engages only when the panel is very short or the
  detail wraps; the mechanism is implemented and exercised via the
  shared renderer.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
