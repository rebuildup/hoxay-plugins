# tui-visual/v2 — per-surface render comparison (#549)

Visual acceptance index for the `herdr-plugins.tui-visual/v2`
migration **as amended by the #549 independent-review corrective
requirements** (contract
[`docs/contracts/tui-visual-v2.md`](../../contracts/tui-visual-v2.md);
amendment merged via #584, round-1 implementations via #585–#591,
round-2 corrective fixes via #603–#608). Every
interactive plugin console follows the per-screen §3 wireframes:
content-first rows, domain grouping, master/detail at ≥92 cols,
documented narrow degradation, and the §2.7 theme contrast floors —
with **no compulsory four-band skeleton** (layout composition is
per-surface).

The convergence record — commit map, recorded deviations, gate and
performance status — is
[`docs/research/tui-visual-v2-convergence-549.md`](../../research/tui-visual-v2-convergence-549.md).

## What these images are

All renders derive from recorded PTY captures
(`spikes/<name>-tui/evidence/*.typescript` + `.txt` screen dumps,
produced by `spikes/<name>-tui/drive.py` against fixture state and
the `spikes/socket-stub.py` herdr socket stub / `gh` stub):

- **`png/<surface>/console.png`, `narrow.png`** — text-grid renders
  via [`render-tui.py`](../render-tui.py). They show **layout, bands,
  row anatomy, badges, and hint placement** but not colors.
- **`before/<surface>/console.png`, `narrow.png`** — same-input
  renders of the **pre-correction** captures committed at `3fc2a34`
  (the `530` integration base before #585–#591), for before/after
  comparison under identical fixtures and scenarios.
- **`ansi/<surface>.png`** — style-preserving renders of a **named
  stable frame** of the `main` scenario via
  [`render-ansi.py`](../render-ansi.py) (`--frame <label>`,
  regenerated in bulk by [`render-ansi-index.sh`](../render-ansi-index.sh)).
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
| artifacts | [png](png/artifacts/console.png) | [png](before/artifacts/console.png) | [png](ansi/artifacts.png) | [png](png/artifacts/narrow.png) | [spikes/artifacts-tui/evidence](../../../spikes/artifacts-tui/evidence/) |
| automations | [png](png/automations/console.png) | [png](before/automations/console.png) | [png](ansi/automations.png) | [png](png/automations/narrow.png) | [spikes/automations-tui/evidence](../../../spikes/automations-tui/evidence/) |
| checkpoints | [png](png/checkpoints/console.png) | [png](before/checkpoints/console.png) | [png](ansi/checkpoints.png) | [png](png/checkpoints/narrow.png) | [spikes/checkpoints-tui/evidence](../../../spikes/checkpoints-tui/evidence/) |
| controls | [png](png/controls/console.png) | [png](before/controls/console.png) | [png](ansi/controls.png) | [png](png/controls/narrow.png) | [spikes/controls-tui/evidence](../../../spikes/controls-tui/evidence/) |
| conversations | [png](png/conversations/console.png) | [png](before/conversations/console.png) | [png](ansi/conversations.png) | [png](png/conversations/narrow.png) | [spikes/conversations-tui/evidence](../../../spikes/conversations-tui/evidence/) |
| git (repo) | [png](png/git/console.png) | [png](before/git/console.png) | [png](ansi/git.png) | [png](png/git/narrow.png) | [spikes/git-tui/evidence](../../../spikes/git-tui/evidence/) |
| git — in-body compare | [png](png/git/compare.png) | [png](before/git/compare.png) | — | — | same as above (`main-05-compare.txt`) |
| git-forge | [png](png/git-forge/console.png) | [png](before/git-forge/console.png) | [png](ansi/git-forge.png) | [png](png/git-forge/narrow.png) | [spikes/git-forge-tui/evidence](../../../spikes/git-forge-tui/evidence/) |
| handoff | [png](png/handoff/console.png) | [png](before/handoff/console.png) | [png](ansi/handoff.png) | [png](png/handoff/narrow.png) | [spikes/handoff-tui/evidence](../../../spikes/handoff-tui/evidence/) |
| inbox | [png](png/inbox/console.png) | [png](before/inbox/console.png) | [png](ansi/inbox.png) | [png](png/inbox/narrow.png) | [spikes/inbox-tui/evidence](../../../spikes/inbox-tui/evidence/) |
| machines | [png](png/machines/console.png) | [png](before/machines/console.png) | [png](ansi/machines.png) | [png](png/machines/narrow.png) | [spikes/machines-tui/evidence](../../../spikes/machines-tui/evidence/) |
| mcp | [png](png/mcp/console.png) | [png](before/mcp/console.png) | [png](ansi/mcp.png) | [png](png/mcp/narrow.png) | [spikes/mcp-tui/evidence](../../../spikes/mcp-tui/evidence/) |
| projects | [png](png/projects/console.png) | [png](before/projects/console.png) | [png](ansi/projects.png) | [png](png/projects/narrow.png) | [spikes/projects-tui/evidence](../../../spikes/projects-tui/evidence/) |
| projects-scripts | [png](png/projects-scripts/console.png) | [png](before/projects-scripts/console.png) | [png](ansi/projects-scripts.png) | [png](png/projects-scripts/narrow.png) | [spikes/projects-scripts-tui/evidence](../../../spikes/projects-scripts-tui/evidence/) |
| secrets | [png](png/secrets/console.png) | [png](before/secrets/console.png) | [png](ansi/secrets.png) | [png](png/secrets/narrow.png) | [spikes/secrets-tui/evidence](../../../spikes/secrets-tui/evidence/) |
| textgen | [png](png/textgen/console.png) | [png](before/textgen/console.png) | [png](ansi/textgen.png) | [png](png/textgen/narrow.png) | [spikes/textgen-tui/evidence](../../../spikes/textgen-tui/evidence/) |
| usage | [png](png/usage/console.png) | [png](before/usage/console.png) | [png](ansi/usage.png) | [png](png/usage/narrow.png) | [spikes/usage-tui/evidence](../../../spikes/usage-tui/evidence/) |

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
  `scripts/check-binary-freshness.sh` green for all 15 plugins).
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
  `spikes/git-tui/gh-stub` canned `gh` JSON, `/tmp/gitv2-fixture` git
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
  the `ansi/` renders make the dark palette inspectable per surface.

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
  [`real-pixels/superseded/`](../../research/tui-visual-v2-549/real-pixels/superseded/)
  for audit only. The validated replacement corpus — 32 PNGs, all
  surfaces × dark/light, every capture gated on window ownership,
  child liveness, alt-screen state, ready anchors, error absence,
  and timeouts — lives in
  [`real-pixels/`](../../research/tui-visual-v2-549/real-pixels/)
  with per-capture provenance sidecars, produced by the committed
  [`capture/`](../../research/tui-visual-v2-549/capture/) toolkit.
  The git/inbox README pixel captures under
  `docs/readme-assets/{git,inbox}/` still depict the pre-v2 UI.
- **Host-specific flake:** `tests/mcp-native.test.ts` reconnect test
  fails under load on the verification host (pre-existing, unrelated
  to v2 — see the convergence record's Gates section).
- Fixture data is synthetic (scratch repos/state under `/tmp`,
  socket-stub herdr responses); it exercises layout, not live
  backend content.
