# Handoff TUI — tui-visual-v1 migration (#542)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the
`rebuildup.handoff` TUI: the records console, the detail / scroll
canvas surfaces, and the prompt/select/confirm modals. Domain
behavior — `App` verbs, `SelectList` semantics, create/execute/
delegate/merge-back flows, `PendingMut` gating, hit-region dispatch,
the CLI contract — is unchanged; only presentation moved onto theme
roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Style::default().fg(...)` remains in `tui.rs`.
- **`SelectList` rows (§4.2/§5.7)**: `render_panel` now takes `&Theme`
  and returns `(lines, scroll_top, chrome_rows, item_rows)` so callers
  can place hit rects from actual emission. Rows paint the cursor as
  `▌` + full-width `theme.selected`, `theme.primary` `/` filter,
  `theme.muted` position line, `theme.disabled` gated rows. The old
  two-pane `render_impl`/`show_detail` path (unused detail column) is
  gone — the list is single-column everywhere it renders.
- **Console header (§5.6)**: title + meta line + selected-record
  summary row + right-aligned real `button()` spans (`create`/`filter`/
  `refresh`, refresh rightmost so it drops last). Buttons are placed
  right-to-left against a width budget; the title clips before the
  button zone.
- **Canvas surfaces (§5 detail)**: `Screen::Detail` and
  `Screen::Scroll` no longer render as bordered "expanded" boxes. The
  detail canvas is chromeless — ` handoff <id> ` header with
  capability-gated `button()` actions (execute/delegate/merge-back/
  reload, same flows and hit ids as the keyboard path), wrapped
  `format_status_lines` body, muted `j/k/… · n/m` footer. The scroll
  canvas (resume-info) uses a shared `render_scroll_body` helper:
  ` scroll <title> ` header, wrapped foreground body, muted footer.
- **Modals (§4.3)**: shared `render_dialog`/`dialog_inner` helpers
  (`theme.raised` fill, `theme.border` boundary, `dialog_header`/
  `dialog_footer`, `shell::dialog_rect` tiers).
  - Prompt: themed `> draft▏` line + hint, `esc`/`enter` footer.
  - Select (status filter, create-pane picker, strategy picker, exec
    mode/pane/worktree pickers): dialog sized to content
    (`filtered_len + 3`, clamped 5–14 rows), `▌`/`theme.selected`
    rows, row hit rects recorded from actual emission.
  - Confirm (execute/delegate/merge-back consequences): title/target/
    consequence body plus real `button()` spans in the footer whose
    hit rects match the painted cells, `⚠` on danger.
- **Status strip**: bottom strip themed via `theme.muted`.

## Bugs fixed by evidence

- **Stale console hits under overlays**: the console (and its hit
  rects) is only rendered while `Screen::List` is on top; Detail and
  Scroll render chromeless canvases over a `Clear`, so clicks cannot
  fall through a covering surface onto stale console chips.
- **Two-pane list dead code**: `SelectList::render_impl` carried an
  unused detail column and hardcoded styles; `render_panel` is now the
  single themed list renderer shared by the console and every select
  dialog.
- **Modal over fixed boxes**: prompt/select/confirm previously drew
  their own borders/footers with hardcoded styles; they now share the
  §4.3 dialog chrome with real footer buttons.

## Evidence

Harness `docs/verification/handoff-tui/drive.py` (pyte PTY, env-scrubbed,
`HANDOFF_TUI_BIN`/`HANDOFF_TUI_SOCKET`/`HANDOFF_TUI_STATE` overrides).
Fixture: isolated herdr session `tui542` (socket-pinned, two panes in
workspace `w1`) plus six real records created via `handoff create` /
`delegate --no-execute` under a scratch `HERDR_PLUGIN_STATE_DIR` —
statuses pending/ready/delivered/failed/superseded across
portable_context/native_resume/checkpoint_ref/manual strategies, one
`subagent_spawn` child for lineage. Scenarios: `main` (console,
selection, delivered-record detail canvas, resume-info scroll canvas,
status-filter and create-pane dialogs, `/` inline filter), `narrow`
(§5.8 width matrix 120/80/60/40 incl. a genuinely scrolling detail
canvas at 40x18 and a clamped dialog), `mouse` (text-driven row click,
wheel nudge, detail wheel, scroll-canvas wheel, `reload` chip click,
`create` chip → pane pick → strategy dialog, `refresh` chip). Snapshots
under `docs/verification/handoff-tui/`.
