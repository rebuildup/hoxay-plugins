# TextGen TUI — tui-visual-v1 migration (#547)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the
`rebuildup.textgen` interactive surface (`textgen tui main`). The
plugin keeps its own local `SelectList`/`SelectItem` (like secrets,
not the shared `tui_support.rs`), so the themed row renderer is
ported in place; the console, Result canvas, and all three modal
kinds move onto theme roles and composed primitives. Domain
behavior — screen stack, key dispatch, hit regions, generate-flow
state machine, mutation gates, fail-closed capability handling — is
unchanged; only presentation moved. The safety contract at the top
of `tui.rs` still holds: read-only open, generate-only mutation
behind the capability gate, secret non-display, and the Result
surface remains display+copy only (generation ≠ application).

## What changed

- `App` owns a `theme: Theme` resolved once via
  `Theme::for_terminal()`; hardcoded `Color`/`Style`, `Modifier`
  literals, `action_chip`-era bracket chips, and hand-rolled
  `┌─┐││└─┘` modal boxes are gone from `tui.rs`.
- **`SelectList`** renders themed rows everywhere it is used (task
  console and the provider picker): `▌`/`theme.primary` marker,
  `theme.selected` full-width pad row, `theme.disabled` for gated
  items with a muted `disabled_reason` suffix, `/` filter line with
  `theme.primary` `/` + `▏` cursor, muted `n/m` position footer, and
  the optional inline detail column (`│` separator + bold title +
  wrapped muted body) at width ≥ 60.
- **Console**: ` textgen — n tasks ` title in
  `theme.foreground`+bold, `button()` chips (`generate`/`refresh`)
  with the same right-to-left min-width shedding (`generate` drops
  first at narrow widths), muted selected-task summary row
  (`▸ kind — description`), `theme.warning` capability-missing
  banner, themed task rows (incl. the `· OPT-IN (expensive)` and
  `· disabled` suffixes), muted footer hint.
- **Result screen** renders as a chromeless canvas instead of the
  bordered `expanded` overlay floating over the console: bold title
  with the ` copy ` `button()` affordance right-aligned on the same
  row (generate payloads only — the read-only git-context preview
  has no payload and honestly shows no copy button), `theme.border`
  `─` rule, wrapped `theme.foreground` body, muted footer lines,
  and a right-aligned `n/m` scroll position. The canvas replaces
  the console whenever it is on top — including underneath an open
  modal — matching the other migrated plugins' stacked-surface
  model.
- **Dialogs** use the shared raised chrome —
  `shell::dialog_rect` + `Block` (`theme.raised` fill,
  `theme.border` boundary), `dialog_header`, real `button()` footer
  chips with hit rects:
  - prompt (model override, git pane, contract input fields) is a
    content-sized Medium dialog with label header, `draft▏` input
    line (placeholder muted when empty) and a hint footer;
  - the provider picker is a compact Large dialog sized to the
    filtered list, filled by the themed `SelectList` (detail column
    preserved), header `provider — esc`;
  - confirm (opt-in, final generate) is a content-sized Medium
    dialog — bold title (error color when `danger`), wrapped target
    lines, muted consequence, and `cancel`/`<action>` `button()`
    chips with `n esc`/`y` key hints. Hit rects return
    `(confirm, cancel)` so pointer clicks match the rendered
    buttons.
- **Status strip** themed via `theme.muted`.

## Bug fix found while porting

`dispatch_hit` bailed out for every hit id while the Result screen
was on top, so the ` copy ` chip rendered by the expanded overlay
was never clickable — pointer users could not copy a result even
though the affordance was drawn. `HIT_RESULT_COPY` is now dispatched
before the Tasks-screen guard, gated on `Screen::Result` being on
top. Keyboard copy (`c`) was unaffected.

## Fixture and evidence

`docs/verification/textgen-tui/drive.py` spawns `target/debug/textgen` under a
real PTY (pyte snapshots in `evidence/`). The child env is scrubbed
of ambient `HERDR_*`, then `HERDR_SOCKET_PATH` is pinned to the
isolated `tui542` session and `HERDR_PLUGIN_STATE_DIR` to
`/tmp/textgen-tui547-state`. The capability document comes from the
plugin itself plus the live socket (six built-in tasks, agent/api
provider options); pane `w1:p2` was `cd`'d into a scratch git repo
(`/tmp/textgen-tui547-repo`) so the read-only `git-context` preview
succeeds honestly.

- `main`: console → `j` selection → Enter on `commit_message` →
  provider select dialog → Enter default provider → model prompt →
  Enter skip → git-pane prompt → `w1:p2` → read-only git-context
  preview pushes the Result canvas (dialog still open on top, then
  clean canvas after Esc) → Esc pops to console → `jj` + Enter on
  `review_guide` opens the opt-in confirm dialog → Esc → `/` filter
  draft/commit/clear.
- `narrow`: §5.8 width matrix 120/80/60/40 — `generate` drops at
  40 cols leaving `refresh`, title/summary/footer clip honestly,
  the provider dialog stays centered at 40 cols.
- `mouse`: text-driven clicks — row click selects `commit_message`,
  wheel nudges +3 to `next_prompt`, row click returns, ` generate `
  chip opens the provider picker, `(default provider resolution)`
  row click picks, Enter skips the model prompt, `w1:p2` + Enter
  runs the preview, Esc cancels the flow leaving the clean Result
  canvas.

## Notes

- The git-context preview Result shows `sources: [object Object]`
  lines — faithful to the TS formatter (`String(record)`); left
  as-is since it is pre-existing honest output, not a visual
  regression.
- The textgen crate has no unit tests for the TUI; verification is
  the PTY evidence plus `cargo test -p textgen` and
  `cargo clippy -p textgen --all-targets` (clean).
- Payload binaries under `plugins/textgen/bin/` are refreshed by
  the `binaries` workflow after the source push, per the freshness
  gate.
