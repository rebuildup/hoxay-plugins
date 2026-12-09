# tui-visual/v2 — per-surface render comparison (#549)

Visual acceptance index for the `herdr-plugins.tui-visual/v2`
migration **as amended by the #549 independent-review corrective
requirements** (contract
[`docs/contracts/tui/visual-v2.md`](../../contracts/tui/visual-v2.md);
amendment merged via #584, round-1 implementations via #585–#591,
round-2 corrective fixes via #603–#608). Every
interactive plugin console follows the per-screen §3 wireframes:
content-first rows, domain grouping, master/detail at ≥92 cols,
documented narrow degradation, and the §2.7 theme contrast floors —
with **no compulsory four-band skeleton** (layout composition is
per-surface).

The convergence record — commit map, recorded deviations, gate and
performance status — is
[`docs/verification/tui-visual-v2/convergence-549.md`](../../verification/tui-visual-v2/convergence-549.md).

## What these images are

All renders derive from recorded PTY captures
(`docs/verification/<name>-tui/*.typescript` + `.txt` screen dumps,
produced by `docs/verification/<name>-tui/drive.py` — or the retained
`spikes/<name>-tui/drive.py` drivers — against fixture state and
the `spikes/socket-stub.py` herdr socket stub / `gh` stub):

- **`png/<surface>/console.png`, `narrow.png`** — text-grid renders
  via [`render-tui.py`](../render-tui.py). They show **layout, bands,
  row anatomy, badges, and hint placement** but not colors.
- **`before/<surface>/console.png`, `narrow.png`** — same-input
  renders of the **pre-correction** captures committed at `3fc2a34`
  (the `530` integration base before #585–#591), for before/after
  comparison under identical fixtures and scenarios.
- **`png/<surface>/ansi.png`** — style-preserving renders of a **named
  stable frame** of the `main` scenario via
  [`render-ansi.py`](../render-ansi.py) (`--frame <label>`,
  regenerated in bulk by [`render-ansi_index.sh`](../render-ansi_index.sh)).
  `drive.py` records every `snap()` byte offset into
  `evidence/<scenario>.frames.json`; the renderer replays only the
  stream up to that offset and rejects frames outside the
  alternate screen, so post-exit shell output can never leak into a
  TUI render. These show the actual dark-theme palette, selection
  surfaces, and badges — but only the theme the capture terminal
  negotiated (dark); light-theme and real-terminal proof are tracked
  under [Known gaps](#known-gaps).

`bg_rows` in each capture's metadata marks the row that carried the
terminal selection background at capture time.

## Surfaces

| Surface | Console (wide) | Before | ANSI (style) | Narrow (~40–48 cols) | Full evidence |
| --- | --- | --- | --- | --- | --- |
| artifacts | [png](png/artifacts/console.png) | [png](before/artifacts/console.png) | [png](png/artifacts/ansi.png) | [png](png/artifacts/narrow.png) | [docs/verification/artifacts-tui](../../../docs/verification/artifacts-tui/) |
| automations | [png](png/automations/console.png) | [png](before/automations/console.png) | [png](png/automations/ansi.png) | [png](png/automations/narrow.png) | [docs/verification/automations-tui](../../../docs/verification/automations-tui/) |
| checkpoints | [png](png/checkpoints/console.png) | [png](before/checkpoints/console.png) | [png](png/checkpoints/ansi.png) | [png](png/checkpoints/narrow.png) | [docs/verification/checkpoints-tui](../../../docs/verification/checkpoints-tui/) |
| controls | [png](png/controls/console.png) | [png](before/controls/console.png) | [png](png/controls/ansi.png) | [png](png/controls/narrow.png) | [docs/verification/controls-tui](../../../docs/verification/controls-tui/) |
| conversations | [png](png/conversations/console.png) | [png](before/conversations/console.png) | [png](png/conversations/ansi.png) | [png](png/conversations/narrow.png) | [docs/verification/conversations-tui](../../../docs/verification/conversations-tui/) |
| git (repo) | [png](png/git/console.png) | [png](before/git/console.png) | [png](png/git/ansi.png) | [png](png/git/narrow.png) | [docs/verification/git-tui](../../../docs/verification/git-tui/) |
| git — in-body compare | [png](png/git/compare.png) | [png](before/git/compare.png) | — | — | same as above (`main-05_compare.txt`) |
| git-forge | [png](png/git-forge/console.png) | [png](before/git-forge/console.png) | [png](png/git-forge/ansi.png) | [png](png/git-forge/narrow.png) | [docs/verification/git-forge-tui](../../../docs/verification/git-forge-tui/) |
| handoff | [png](png/handoff/console.png) | [png](before/handoff/console.png) | [png](png/handoff/ansi.png) | [png](png/handoff/narrow.png) | [docs/verification/handoff-tui](../../../docs/verification/handoff-tui/) |
| inbox | [png](png/inbox/console.png) | [png](before/inbox/console.png) | [png](png/inbox/ansi.png) | [png](png/inbox/narrow.png) | [docs/verification/inbox-tui](../../../docs/verification/inbox-tui/) |
| machines | [png](png/machines/console.png) | [png](before/machines/console.png) | [png](png/machines/ansi.png) | [png](png/machines/narrow.png) | [docs/verification/machines-tui](../../../docs/verification/machines-tui/) |
| mcp | [png](png/mcp/console.png) | [png](before/mcp/console.png) | [png](png/mcp/ansi.png) | [png](png/mcp/narrow.png) | [docs/verification/mcp-tui](../../../docs/verification/mcp-tui/) |
| projects | [png](png/projects/console.png) | [png](before/projects/console.png) | [png](png/projects/ansi.png) | [png](png/projects/narrow.png) | [docs/verification/projects-tui](../../../docs/verification/projects-tui/) |
| projects-scripts | [png](png/projects-scripts/console.png) | [png](before/projects-scripts/console.png) | [png](png/projects-scripts/ansi.png) | [png](png/projects-scripts/narrow.png) | [docs/verification/projects-scripts-tui](../../../docs/verification/projects-scripts-tui/) |
| secrets | [png](png/secrets/console.png) | [png](before/secrets/console.png) | [png](png/secrets/ansi.png) | [png](png/secrets/narrow.png) | [docs/verification/secrets-tui](../../../docs/verification/secrets-tui/) |
| textgen | [png](png/textgen/console.png) | [png](before/textgen/console.png) | [png](png/textgen/ansi.png) | [png](png/textgen/narrow.png) | [docs/verification/textgen-tui](../../../docs/verification/textgen-tui/) |
| usage | [png](png/usage/console.png) | [png](before/usage/console.png) | [png](png/usage/ansi.png) | [png](png/usage/narrow.png) | [docs/verification/usage-tui](../../../docs/verification/usage-tui/) |

`rebuildup.sessions` has no interactive TUI surface (CLI + hoxay GUI
only, per contract §3.16 / ADR-0040), so it is not listed.

Each evidence directory holds the full scenario set — selection,
filters, overlays/dialogs, mouse paths, and width sweeps (80/60/40
cols) — as `.txt` screen dumps plus raw `.typescript` ANSI captures.

## Provenance

- **After (final candidate):** PTY captures regenerated on `530`
  against the plugin payload binaries committed at `20cbc39`
  (`build.git_sha` `0ad552b`/`683dc7e` per payload, source tree
  identical for `plugins/` + `crates/`;
  `scripts/check-binary_freshness.sh` green for all 15 plugins).
  `20cbc39` is the `530` integration head after the #549
  round-3 corrective merges #613–#615 (evidence harness #610,
  shared roles/layout #611, residuals #612) on top of the
  round-2 head `7cfd6e2`.
  `plugins/*/bin/*` freshness metadata records the build SHA per
  payload; `manifest.json` binds every render to its evidence
  frame, fixture digest, and image sha256.
- **Before (same input):** captures committed at `3fc2a34`, i.e.
  pre-#578–#583 source, rendered from the same fixture snapshots,
  stub sockets, `gh` stub, and drive scenarios.
- **Fixtures:** synthetic — `spikes/socket-stub.py` herdr session
  snapshots (`/tmp/*-tui*-tui549`, `/tmp/herdr-iso-tui549`,
  `/tmp/*-tui-xdg`), seeded plugin state dirs (`/tmp/*-tui-state`),
  `spikes/git-tui/stub` canned `gh` JSON, `/tmp/gitv2-fixture` git
  fixture, `/tmp/conv-tui-state` conversations fixture.
- **Dimensions:** console captures at each surface's native wide
  size (100–120 cols × 30–36 rows per the drive defaults); narrow
  captures at ~40–48 cols; ANSI renders replay the `main.typescript`
  up to the named stable frame recorded in `main.frames.json` at the
  same geometry.
- **Renderers:** `render-tui.py` (text grid → PNG via headless
  Chrome), `render-ansi.py` (ANSI typescript → pyte styled cells →
  PNG via headless Chrome).

## Machine-checkable coverage

- **Styled-cell fixture assertions** exist per plugin (`hoxay_tui::
  testkit` cell fg/bg/modifier helpers + `TestBackend`): group
  ordering, row anatomy (title-primary, badges, metadata), selected-
  only affordances, narrow degradation, master/detail ≥92 boundary,
  duplicate-strip/echo absence — see each plugin's `#[cfg(test)]`
  module.
- **Width matrix:** contract widths 40 / 56–60 / 92 / 120 are
  covered by `WidthMode::for_width` boundary tests in
  `crates/tui` plus per-surface narrow/wide fixture tests; PTY
  `narrow` scenarios sweep 120→40 cols for every surface.
- **CJK / long names:** `crates/tui::text` tests assert
  `clip`/`ellipsize`/`wrap_text`/`pad_end` stay within cell width for
  Japanese/Chinese strings, unbroken long tokens, mixed emoji, and
  combining marks at 40/56/60/92/120 cols — this matrix caught and
  now guards the `wrap_text` line-start hard-split fix.
- **Theme floors (§2.7):** resolved fg/bg pairs are asserted in
  `crates/tui::theme` tests on canvas and raised/selected surfaces;
  the `ansi.png` renders make the dark palette inspectable per surface.

## Review checklist (against tui-visual-v2)

- Content-first rows: human title/label leads; IDs, pane ids, SHAs,
  and absolute paths are demoted to detail or secondary metadata.
- Domain grouping: missing/stale before healthy (artifacts),
  invalid/reserved before valid (secrets), attention before
  working/idle (controls/inbox), scheduled/event/disabled
  (automations), repo groups (checkpoints), status groups
  (handoff), open/merged/closed (git-forge).
- ≥92 cols: master/detail or domain report layouts per §3
  wireframes; 56–91 stacked/compact; 40–55 title and critical state
  survive before secondary metadata is shed.
- Actions follow the four-tier model (context chips → tier-2 menu →
  canvas/detail → destructive confirms); one persistent footer.
- Narrow captures show documented degradation: chips shed
  rightmost-first, labels shorten, hit regions stay cell-measured.

## Known gaps

- **Real-terminal light/dark pixels:** the round-1 corpus (32 PNGs)
  was **invalidated** by the #549 round-2 review — its runner
  exported `COLORFGBG` unquoted, so every window showed a shell
  error. The files are retained under
  [`real-pixels/superseded/`](../../verification/tui-visual-v2/tui-visual-v2-549/real-pixels/superseded/)
  for audit only. The validated replacement corpus — 32 PNGs, all
  surfaces × dark/light, every capture gated on window ownership,
  child liveness, alt-screen state, ready anchors, error absence,
  and timeouts — lives in
  [`real-pixels/`](../../verification/tui-visual-v2/tui-visual-v2-549/real-pixels/)
  with per-capture provenance sidecars, produced by the committed
  [`capture/`](../../verification/tui-visual-v2/tui-visual-v2-549/capture/) toolkit.
  The git/inbox README pixel captures under
  `docs/readme-assets/{git,inbox}/` still depict the pre-v2 UI.
- **Host-specific flake:** `tests/mcp/native.test.ts` reconnect test
  fails under load on the verification host (pre-existing, unrelated
  to v2 — see the convergence record's Gates section).
- Fixture data is synthetic (scratch repos/state under `/tmp`,
  socket-stub herdr responses); it exercises layout, not live
  backend content.
