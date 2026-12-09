# Controls TUI — tui-visual-v1 migration (#540)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the `rebuildup.controls`
TUI: the agent console, the agent detail canvas, the bounded
scrollback read, and the prompt/select/confirm/help overlays. Domain
behavior — `App` verbs, `run_op` CLI dispatch, `PendingMutation`-style
confirm gating, `under`-suspended base screens, hit regions, the CLI
contract — is unchanged; only presentation moved onto theme roles and
composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Style`, `action_chip`, or `MenuModel` direct
  drawing remains in `tui.rs`.
- **Console header (§5.6)**: ` controls v… — <target>  n/m ` title plus
  composed `button()` actions (`start` primary, `refresh` secondary)
  right-aligned with `min_w` tiers so they drop honestly as the
  terminal narrows.
- **Summary + filter rows**: the selected-agent summary line
  (`▸ pane agent status · pane: id`) and the `/`-filter draft row are
  themed; applied filters render as a muted `filter: <query>` line.
- **Agent rows (§5.7)**: `▌` cursor prefix + `theme.primary`,
  `pad_row(.., theme.selected)` full-width selected surface, pane id +
  agent kind + status as the row anatomy, right-aligned `n/m` position
  in the muted footer strip.
- **Detail surface**: Detail is a chromeless canvas (pager pattern)
  instead of the old expanded overlay — ` agent <pane> ` themed header
  carrying real `button()` action chips (`send`/`command`/`wait`/
  `interrupt`/`read`/`rename`/`focus`, primary `send`, secondary rest,
  `min_w` tiers 32–52, rendered only at `height >= 3 && width >= 72`)
  whose hit rects (`HIT_DETAIL_BASE..+6`) match the painted cells,
  followed by the aligned identity/ops body and a muted
  `j/k scroll · esc back` + `n/total` footer.
- **Scrollback surface**: the bounded `pane.read` result renders as a
  chromeless scroll canvas — ` scrollback <pane> — recent ` header,
  wrapped foreground body, muted hint/position footer — replacing the
  previous bordered expansion.
- **Overlays (§4.3)**: shared dialog chrome — `theme.raised` fill,
  `theme.border` boundary, `dialog_header`/`dialog_footer`,
  `shell::dialog_rect` width tiers. Prompt uses a `  > ` draft line
  with `▏` cursor and placeholder hint; Select rows use `▌` +
  `theme.selected` with a live filter row; Confirm paints real
  `button()` spans in the footer wired to the existing
  `HIT_CONFIRM_YES/NO` ids; Help is a bounded keymap dialog.
- **Status strip**: bottom strip themed via `theme.muted`.

## Bugs fixed by evidence

- **Scrollback header duplication**: the canvas header chip
  ` scrollback ` plus a title that already contained `scrollback`
  rendered `scrollback scrollback w1:p3`; the title now carries only
  `<pane> — recent[(truncated)]`.
- **Mouse coordinate basis**: the drive harness gained
  `find_text`/`find_text_last`/`click_text` (SGR 1-based vs pyte
  0-based handled) so row/button/dialog clicks are text-driven and
  survive layout shifts; the width matrix is the contract §5.8 set.
- **Scenario honesty**: the old `narrow` scenario pressed `v` on the
  console (a no-op) and then Esc, which exits the TUI — the final
  snapshot was blank. The scenario now opens detail/scrollback
  explicitly at each width.

## Evidence

Harness `docs/verification/controls-tui/drive.py` (pyte PTY, env-scrubbed,
`CONTROLS_TUI_BIN`/`CONTROLS_TUI_SOCKET` overrides, isolated `tui394`
session with claude/codex/pi panes in working/blocked/idle states).
Scenarios: `main` (console, selection, detail canvas + action chips,
prompt, confirm, filter draft/apply, start + wait selects, help),
`narrow` (120/80/60/40-col degradation per §5.8 — header button drop,
detail chips hidden <72 cols, canvas clamp), `mouse` (text-driven row
click, wheel nudge, header button clicks, detail `wait` chip → select,
confirm `Focus` button click → `focused w1:p3` status). Snapshots under
`docs/verification/controls-tui/`.
