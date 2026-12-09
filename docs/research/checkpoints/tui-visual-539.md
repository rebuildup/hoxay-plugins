# Checkpoints TUI — tui-visual-v1 migration (#539)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the
`rebuildup.checkpoints` TUI: the checkpoint console, the
detail/diff/group-list/group-detail/retention/scroll canvas surfaces,
and the prompt/select/confirm modals. Domain behavior — `App` verbs,
`SelectList` semantics, screen stack, task pipeline, hit-region
dispatch, the CLI contract — is unchanged; only presentation moved
onto theme roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Modifier::DIM` remains in `tui.rs`.
- **`SelectList` rows (§4.2/§5.7)**: the list renderer takes `&Theme`
  (`render`/`render_list_only`/`render_impl`) and paints the cursor row
  as `▌` marker + full-width `theme.selected` surface on the list
  column, `theme.primary` filter `/`, `theme.muted` position indicator,
  and a `theme.border` detail separator. The selected row's background
  never bleeds under the detail column.
- **Console header (§5.6)**: title + right-aligned real `button()`
  spans (`refresh`/`capture` primary/`save group`/`groups`/`maint`, plus
  a conditional `drain` chip when pending captures exist) replacing
  `action_chip` clusters; the same width tiers (`min_w` 56/72) still
  hide secondary buttons first and the title clips before the button
  zone. The inline `[ limit N ]` chip is now a real secondary `button()`.
- **Controls row**: `repo:`/`group:` field labels and unfocused values
  use `theme.muted`, focused values `theme.foreground`.
- **Canvas surfaces (§5 detail)**: Detail, Diff, GroupList,
  GroupDetail, Retention and the generic Scroll view no longer render
  as bordered "expanded" boxes floating over the console. They are
  chromeless canvases — ` checkpoint <label> — <id> `,
  ` diff <title> `, ` groups — named checkpoint sets `,
  ` group <id> — <summary> `, ` retention <title> ` headers, wrapped
  foreground body, and a muted `hint … pos` footer via a shared
  `canvas_lines` helper (Diff/Retention/Scroll) or inline equivalent
  (Detail, which keeps its scrollable `show` payload body).
- **Hit-region hygiene**: pushed screens now own the full body instead
  of an inset `overlay_rect`, and the console is not rendered (so its
  hit rects are not recorded) while a screen is on top — clicks can no
  longer fall through a covering surface onto stale console chips.
  Group list/detail row hit rects were re-based from the bordered inner
  rect to the canvas rows.
- **Modals (§4.3)**: shared `render_dialog`/`dialog_inner` helpers
  (`theme.raised` fill, `theme.border` boundary,
  `dialog_header`/`dialog_footer`, `shell::dialog_rect` tiers).
  - Prompt: themed `> draft▏` line + hint placeholder, `esc`/`enter`
    footer.
  - Select: dialog sized to content (`filtered_len + filter + 2`,
    capped at 18 rows so long lists scroll), keeps the ≥60-col detail
    column for member/checkpoint detail, `▌`/`theme.selected` rows,
    row hit rects recorded from actual emission.
  - Confirm: title/target/consequence body plus real `button()` spans
    in the footer (`cancel  n esc` left, `y <confirm>` right, `⚠` on
    danger) whose hit rects match the painted cells.
- **Status strip**: bottom strip themed via `theme.muted`;
  `loading_error_lines` takes `&Theme` (`theme.muted` loading,
  `theme.error` failure, `Missing` phase handled).

## Bugs fixed by evidence

- **Stale console hits under overlays**: screens previously rendered
  inside an inset `overlay_rect` while console chip/field/limit hit
  rects stayed live — a click beside an overlay could fire a console
  action. Screens now own the full body and the console render (and its
  hits) is skipped while they are on top.
- **Duplicated checkpoint metadata**: the Detail canvas dropped the
  hand-rendered `checkpoint_header_lines` block because the `show`
  payload body already carries the same id/kind/repo/ref/commit/label
  lines (the legacy bordered view showed both).
- **Group-detail header collision**: `group <id>` and the member/repo
  summary now render as ` group <id> — <summary> ` spans instead of a
  jammed single string.

## Evidence

Harness `docs/verification/checkpoints-tui/drive.py` (pyte PTY, env-scrubbed,
`CKPT_TUI_BIN`/`CKPT_TUI_STATE`/`CKPT_TUI_CONFIG` overrides). Fixture:
scratch state dir seeded via the real CLI — six manual checkpoints
across two scratch git repos plus one two-repo `save` group
(`grp-mx7z…`, label `nightly pair`). Scenarios: `main` (console,
selection, detail canvas, repo-field focus + commit, limit menu,
groups canvas, group-detail canvas), `menus` (capture/maintenance
select dialogs, `G` gc dry-run retention canvas), `overlay` (repo-path
prompt draft/cancel), `narrow` (120/80/60/40-col degradation incl. a
60-col detail canvas and a 40-col groups canvas), `mouse`
(text-driven row/field/limit-chip/button clicks, group canvas →
group-detail wheel scroll). Snapshots under
`docs/verification/checkpoints-tui/`; stale `subviews-*` and old
`narrow-0[1-4]` files removed.
