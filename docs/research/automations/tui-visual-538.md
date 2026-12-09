# Automations TUI — tui-visual-v1 migration (#538)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the
`rebuildup.automations` TUI: the task console, the task detail /
runs / drivers / scroll canvas surfaces, and the
prompt/select/confirm modals. Domain behavior — `App` verbs,
`SelectList` semantics, wizard flow, `PendingMut` gating, hit-region
dispatch, the CLI contract — is unchanged; only presentation moved
onto theme roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Modifier::DIM` remains in `tui.rs`.
- **`SelectList` rows (§4.2/§5.7)**: the list renderer takes `&Theme`
  and paints the cursor row as `▌` marker + full-width
  `theme.selected` surface on the list column (the detail pane keeps
  its own surface), `theme.primary` filter `/`, `theme.disabled` for
  gated rows, `theme.muted` position indicator, and a `theme.border`
  detail separator. The selected row's background never bleeds under
  the detail column.
- **Console header (§5.6)**: title + right-aligned real `button()`
  spans (`actions`/`drivers`/`new` primary/`reconcile`/`refresh`)
  replacing `action_chip` clusters; width tiers still hide secondary
  buttons first and the title clips before the button zone.
- **Canvas surfaces (§5 detail)**: TaskDetail, Runs, Drivers and the
  generic Scroll view no longer render as bordered "expanded" boxes.
  They are chromeless canvases — ` task <name> — <id> ` /
  ` drivers — <target> ` / ` runs — task <id> ` headers, wrapped
  foreground body, and a muted `j/k scroll · esc back` footer with
  right-aligned `n/m` position, via a shared `canvas_lines` helper.
  Runs keeps its two-column list+detail anatomy.
- **Hit-region hygiene**: pushed screens now replace the console
  full-area instead of floating as inset overlays, and the console is
  not rendered (so its hit rects are not recorded) while a screen is
  on top — clicks can no longer fall through a covering surface onto
  stale console chips.
- **Modals (§4.3)**: shared `render_dialog`/`dialog_inner` helpers
  (`theme.raised` fill, `theme.border` boundary,
  `dialog_header`/`dialog_footer`, `shell::dialog_rect` tiers).
  - Prompt: themed `> draft▏` line + hint, `esc`/`enter` footer.
  - Select: dialog sized to content (`filtered_len + filter + 2`,
    capped at 18 rows so long lists scroll), keeps the ≥60-col detail
    column for action consequences, `▌`/`theme.selected` rows, row
    hit rects recorded from actual emission.
  - Confirm: title/target/consequence body plus real `button()`
    spans in the footer (` cancel  n esc ` left, `y <confirm>` right,
    `⚠` on danger) whose hit rects match the painted cells.
- **Status strip**: bottom strip themed via `theme.muted`.

## Bugs fixed by evidence

- **Stale console hits under overlays**: screens previously rendered
  inside an inset `overlay_rect` while console chip hit rects stayed
  live across the whole console — a click on an overlay's edge could
  fire a console action. Screens now own the full body and the
  console render (and its hits) is skipped while they are on top.
- **Oversized select dialog**: the actions menu reserved a fixed
  3/5-height list (18 rows for 5 items); the dialog now sizes to
  content with a scroll cap.
- **Confirm footer collisions**: bracket `[label]` clusters are gone;
  `n esc` / `y` hints sit beside real buttons with matching hit rects.

## Evidence

Harness `docs/verification/automations-tui/drive.py` (pyte PTY, env-scrubbed,
`AUTO_TUI_BIN` override, scratch `HERDR_PLUGIN_STATE_DIR`/`CONFIG_DIR`
fixtures — four tasks covering interval/fixed_time/once-disabled/
event schedules plus four recorded manual runs). Scenarios: `main`
(console, selection, detail canvas, actions menu, runs, drivers),
`menus` (actions menu, create-wizard prompt draft, cancel),
`narrow` (120/80/60/40-col degradation incl. detail canvas and a
clamped actions dialog), `mouse` (text-driven row/button/dialog-row
clicks incl. the confirm footer path, wheel scroll). Snapshots under
`docs/verification/automations-tui/`.
