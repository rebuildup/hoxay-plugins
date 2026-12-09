# Conversations TUI — tui-visual-v1 migration (#541)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the `rebuildup.conversations`
TUI: the sessions console, the paged event browser (history/search),
the read-only event detail, and the search-prompt / reindex-confirm /
help dialogs. Domain behavior — `App` verbs, `run_cli` in-process
domain dispatch, capability + `mutation_commands` gating of `index`,
hit regions, the CLI contract — is unchanged; only presentation moved
onto theme roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Style`, `action_chip`, `Block`/`Borders`/`Wrap`
  usage remains in `tui.rs`.
- **Console header (§5.6)**: ` conversations — N sessions ` title plus
  composed `button()` actions (`search`/`index`/`refresh`, all
  secondary, `index` disabled unless capability allows) right-aligned
  with `min_w` tiers dropping right-to-left.
- **Rows (§5.7)**: session rows use the shared `▌` + `theme.primary`
  cursor prefix and `pad_row(.., theme.selected)` full-width selected
  surface; label is foreground, the `status · counts · last · cwd`
  detail is muted; `n/m` position is right-aligned muted.
- **Events canvas (§5)**: history/search moved from a bordered
  `expanded` overlay to a chromeless full-body canvas — ` events `
  primary chip + `history|search — … — page n/m` header, windowed
  `[type] turn timestamp preview` rows (badge/turn/ts muted, preview
  foreground), muted footer `hint … n/total`. Item rows keep
  `HIT_EVENTS_ITEM_BASE + absolute index` hit regions at the same
  canvas-relative geometry.
- **Detail canvas (§5)**: event detail is a chromeless canvas —
  ` event <type> · <id> ` header, sanitized wrapped foreground body
  (bottom-anchored scroll semantics preserved), muted
  `hint … n/total` footer.
- **Dialogs (§4.3)**: shared dialog chrome — `theme.raised` fill,
  `theme.border` boundary, `dialog_header`/`dialog_footer`,
  `shell::dialog_rect` width tiers. Search prompt uses a `  > ` draft
  line with `▏` cursor and placeholder; Confirm paints real
  `button()` spans (`cancel` secondary / `reindex` primary) whose hit
  rects match the painted cells (`HIT_MODAL_YES/NO`); Help is a
  bounded keymap dialog.
- **Status strip**: bottom strip themed via `theme.muted`; canvas
  surfaces show notice/status only (no duplicated hint).

## Bugs fixed by evidence

- **Duplicated footer hint**: the events/detail canvas footer and the
  app status strip both rendered the same key hints; the strip now
  shows notice/status only on canvas screens.
- **Footer overflow at narrow widths**: the long events hint pushed
  past the canvas edge at 60 cols; the hint is now `clip()`-ed to
  leave room for the right-aligned `n/total` position.
- **Confirm body clipping**: dialog body lines were wrapped at a fixed
  72 cols while the Medium dialog inner width is 58; wrapping now
  matches the dialog tier.
- **Fixture honesty**: the seeded fixture (`/tmp/conv-state-541`:
  `state.json` + `events/*.jsonl`, five sessions across
  claude/codex/opencode including a `missing`-status session with no
  transcript) exercises stale-free rows, a 40-event paged history, a
  9-hit cross-session search, and the confirm-gated `index`.

## Evidence

Harness `docs/verification/conversations-tui/drive.py` (pyte PTY, env-scrubbed,
`CONV_TUI_BIN`/`CONV_TUI_SOCKET`/`HERDR_PLUGIN_STATE_DIR` overrides,
isolated `tui394` session). Scenarios: `main` (console, selection,
events canvas + scroll, event detail canvas, search dialog → search
canvas, help dialog, reindex confirm → cancel), `narrow`
(120/80/60/40-col degradation per §5.8 — header button drop, canvas
clip, dialog clamp), `mouse` (text-driven session-row click, wheel
nudge, `search` button click, event-row click jump, wheel scroll).
Snapshots under `docs/verification/conversations-tui/`.
