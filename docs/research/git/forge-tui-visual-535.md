# Git Forge TUI — tui-visual-v1 migration (#535)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md` §5.5–5.6). Applies the shared
semantic `Theme` and `crates/tui` primitives (#533) to the
`git tui forge` surface: home console, PR/issue/comments/logs list
consoles, PR/issue detail, and the prompt/confirm/select overlays.
Domain behavior — `ForgeTui` controller, `Flow` state machines,
`BgTask` loads, hit-region dispatch, mutation gating — is unchanged;
only presentation moved onto theme roles and composed primitives.

## What changed

- `ForgeTui` owns a `theme: Theme` resolved once via
  `Theme::for_terminal()`; every renderer takes `&Theme` and no
  hardcoded `Color`/`Style` remains in `tui_forge`.
- **List consoles** (`render_list_console`): chip-row header with
  width-tier degradation, `state (n)` group header derived only from
  the real filter, `/query` filter chrome with visible draft cursor,
  full-row `selected_row` surfaces, right-aligned glyph+label badges
  (`● open`, `◆ merged`, `○ closed`, `draft`, `mergeable`, `conflicts`,
  issue labels — never color-only), position + group-truncated hint
  footer.
- **PR list grouping (§5.5)**: the default fetch is `--state all`;
  items are stable-sorted open → merged → closed and rendered under
  per-state `open (n)` / `merged (n)` / `closed (n)` headers via a
  row plan that interleaves headers with selectable rows. The `s`
  state chip still cycles `open → closed → merged → all`; single-state
  fetches render the original single group header. Group counts
  reflect the active text filter.
- **Detail (§5.6)**: `#n Title` + right badges header, muted meta line
  (`by @author · head→base · +adds −dels · files · updated`), `───`
  divider, `--- body ---` section, scrollable content, and a
  right-aligned footer band of composed action buttons
  (`render_chip_row`) — replacing the previous chip walls.
- **Overlays (§4.3)**: prompt/confirm/select render on `theme.raised`
  dialogs via `shell::dialog_rect` + `dialog_header`/`dialog_footer`;
  confirm uses real `button` widgets whose hit regions match the
  painted cells.
- **Honest degradation (§6/§7)**: loading/error/empty phases render in
  place; `truncate_hint` drops whole `·`-separated hint groups at
  narrow widths instead of clipping mid-label; all hit regions are
  recomputed per frame.

## Bug fix found by evidence

`resolve_issue_spec` returned the starter's marker spec verbatim, so
`IssueMutSpec::Comment { body }` and `Close { reason }` always reached
the CLI empty — issue comment/close mutations could never succeed
through the TUI flow. The resolver now rebuilds payload fields from
collected `inputs` (comment body, close reason). Verified end-to-end
in the `mouse` scenario: typed body appears in the confirm target and
the stub reports `comment posted`.

## Evidence

Harness `docs/verification/git-forge-tui/drive.py` (pyte PTY, env-scrubbed,
`gh` stub on PATH, isolated `tui394` session pane `w1:p1`). The stub
(`spikes/git-tui/stub/gh`) now honors `pr list --state` with
per-state fixtures; `pr/list.json` carries interleaved OPEN/MERGED/
CLOSED rows so client-side grouping is exercised.

- `main` (110x32): home console → grouped PR list (`open (2)` /
  `merged (1)` / `closed (1)` with glyph badges) → `/rust` filter →
  PR detail header/meta/body/footer chips → comments console →
  comment prompt + confirm overlays. Snaps `main-01..10`.
- `narrow`: width sweep 40/60/80/120 — chip rows degrade by tier,
  group headers and selection fill survive, hints truncate at group
  boundaries. Snaps `w{40,60,80,120}-01..03`.
- `mouse`: SGR clicks through home rows, state chip, list rows,
  filter chip, detail comment chip → prompt → confirm `Post` button;
  status `comment posted`. Snaps `mouse-01..09`.

## Notes

- pyte renders some box-drawing edges as `��` in a few snapshots; the
  ANSI typescript shows correct border sequences — snapshot artifact,
  not a rendering bug.
- `docs/program/tui-coverage.json` already records the forge surface;
  no coverage change needed for this visual migration.
