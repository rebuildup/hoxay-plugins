# Artifacts TUI — tui-visual-v1 migration (#537)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the `rebuildup.artifacts`
TUI: the registry console, the expanded artifact detail, the
scroll-detail result surfaces (verify/gc/deliver output), and the
prompt/select/confirm/help overlays. Domain behavior — `App` verbs,
`run_op` CLI dispatch, `PendingMutation`-style confirm gating, hit
regions, the CLI contract — is unchanged; only presentation moved onto
theme roles and composed primitives.

## What changed

- `App` owns a `theme: Theme` resolved once via `Theme::for_terminal()`;
  no hardcoded `Color`/`Style` remains in `tui.rs`.
- **Row anatomy (§5.7)**: rows are title-first — the artifact `title`
  is the primary text (full `artifact_id` only when untitled), with
  `kind · art-xxxxxxxx…` as a muted suffix and right-aligned badges
  (`size`, `refs:n`, `warn:n`, `✗ missing`). Badge clusters shed by
  priority then the title clips, so hits never leave the row. The
  cursor row uses the shared `selected_row` full-width surface.
- **Header (§5.6)**: ` artifacts — <target>  n/m ` title plus composed
  `button()` actions (`register`/`gc`/`verify`/`search`/`refresh`)
  right-aligned; the title is width-budgeted via `clip_spans` so it can
  never bleed under the buttons, and buttons drop right-to-left as the
  terminal narrows.
- **Context row**: selected artifact shows `art-xxxxxxxx… · path ·
  warn:n` — the short handle, not the 28-column id.
- **Detail surface**: Detail is now a chromeless canvas (like the git
  pager) instead of a bordered box over the console — `artifact
  <full-id> — <title>` header, space-separated health badges
  (`kind`, `size`, `mime`, `✗ missing`, `! stale`, `! oversize`,
  `refs:n`), aligned `detail_field` metadata rows, refs/warnings, the
  ADR-0024 metadata-only note, and a footer of real `button()` spans
  (`open`/`verify`/`deliver`/`delete`/`refresh`) whose hit rects match
  the painted cells, plus `cursor/n` scroll position.
- **Scroll-detail surfaces** (verify/gc/deliver results): chromeless
  canvas with themed `j/k scroll · esc back` footer and right-aligned
  position.
- **Overlays (§4.3)**: shared dialog chrome mirroring the inbox/git
  pattern — `theme.raised` fill, `theme.border` boundary,
  `dialog_header`/`dialog_footer`, `shell::dialog_rect` width tiers.
  Prompt uses a themed draft line; Select rows use `▌` +
  `theme.selected`; Confirm paints real `button()` spans in the footer
  (`n Cancel` / `y Delete`) wired to the existing hit ids; Help is a
  bounded keymap dialog.
- **Status strip**: bottom strip themed via `theme.muted`; no
  `Modifier::DIM` hardcoding.

## Bugs fixed by evidence

- **Header title bleed**: the title span was rendered full-width and
  visually collided with the right-aligned action buttons; `clip_spans`
  now bounds the title zone before buttons are emitted.
- **Footer position note overwrite**: `cursor/n` was painted inside the
  body area and overwrote the last artifact row; it moved to the
  footer's right edge with the hint clipped to make room.
- **Meta badge run-together**: detail health badges rendered as
  concatenated spans (`10 Btext/plainstate_copy…`); spans are now
  space-separated.
- **Mouse coordinate basis**: the drive harness now clicks text-driven
  (`find_text`/`click_text`) with correct 1-based SGR coordinates, so
  evidence survives layout shifts; menu/dialog/footer-button clicks are
  verified, not assumed.

## Evidence

Harness `docs/verification/artifacts-tui/drive.py` (pyte PTY, env-scrubbed,
`ARTIFACTS_TUI_BIN` override, isolated `tui394` session). Fixture state
`/tmp/artifacts-tui-state-537`: seven artifacts including an html
`report-page` (2 refs) and `gone-file` (`storage_ref_missing` → `✗
missing` badge). Scenarios: `main` (console, selection, filter draft,
detail, delete confirm, verify-all surface, help, register prompt),
`narrow` (120/80/60/40-col degradation per §5.8 — badge shedding,
header button drop, dialog clamp, scrollable help), `mouse`
(text-driven row/button/dialog clicks incl. detail `verify` button,
wheel scroll). Snapshots under `docs/verification/artifacts-tui/`.
