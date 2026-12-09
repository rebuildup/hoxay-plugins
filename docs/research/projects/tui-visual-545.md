# Projects TUI — tui-visual-v1 migration (#545)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to both `rebuildup.projects`
interactive surfaces: the registry surface (`projects tui main`) and
the scripts surface (`projects tui-scripts main`). They share
`tui_support.rs` (themed `SelectList`, confirm/prompt dialogs, chip
row), so the migration lands once in the shared layer and once per
surface renderer. Domain behavior — screen stack, key dispatch, hit
regions, mutation gates, CLI fallbacks — is unchanged; only
presentation moved onto theme roles and composed primitives.

## What changed

- Both `App`s own a `theme: Theme` resolved once via
  `Theme::for_terminal()`; hardcoded `Color`/`Style`, `Modifier`
  literals, `action_chip`-era bracket chips, and bordered list
  overlays are gone from `tui.rs`, `tui_scripts.rs`, and
  `tui_support.rs`.
- **`SelectList` (shared)** renders themed rows everywhere it is
  used: `▌`/`theme.primary` marker, `theme.selected` full-width pad
  row, `theme.disabled` + muted reason for gated items, `/` filter
  line with `theme.primary` `/` + `▏` cursor, muted `n/m` position
  footer, and the optional trailing detail column (`│` separator +
  bold title + wrapped muted body) at width ≥ 60.
- **Registry console**: ` projects n/m ` title, `button()` chips
  (`register`, `discover`, `archived`, `refresh`), grouped project
  rows with muted `title — N repos · badges` summary lines, muted
  footer hint, `HIT_ITEM_BASE + pos` row hits.
- **Project detail** renders as a chromeless canvas: ` project `
  primary tag + bold clipped title, `button()` action chips
  (`edit`/`pin`/`archive`/`+repo`/`-repo`/`scripts`/`settings`/
  `reload`), wrapped foreground body, muted `n/m` position line —
  replacing the bordered expanded overlay.
- **Scripts console**: ` scripts — <target> n/m ` title, `button()`
  chips (`run`/`runs`/`refresh` or `refresh` on runs), muted selected
  summary (`name — command (source)`), themed list rows, footer hint.
- **Script detail / run detail / run logs** render as chromeless
  canvases: ` script <name> ` / ` run <id> ` / `logs — <id>` primary
  tag headers, `─` rule under titled pages, `button()` chips
  (`stop`/`logs`/`refresh`) on run detail, wrapped body, `n/m`
  footer.
- **Dialogs** all use the shared raised chrome —
  `shell::dialog_rect` + `Block` (`theme.raised` fill,
  `theme.border` boundary), `dialog_header`/`dialog_footer`, real
  `button()` footer chips with hit rects:
  - repo picker (`pick repo for scripts target`) and discover picker
    (`pick repo to register`) render the themed `SelectList` with its
    detail column inside the dialog;
  - run confirm (`Run script "…"?`) shows target/consequence lines and
    `Cancel`/`Run` buttons — header label is the generic `confirm`,
    matching the automations/checkpoints convention (the bold title
    stays as the first body line, not duplicated in the header);
  - repo-path prompt shows label header + `draft▏` input + hint
    footer.
- **Status strip** themed via `theme.muted` on both surfaces.

## Fixture and evidence

`docs/verification/projects-tui/drive.py` and `spikes/projects-scripts-tui/` drive the
binaries under a real PTY (pyte snapshots in `evidence/`). Both share
the scratch registry `/tmp/projects-tui-state` (projects `hoxay`
pinned with two repos, `web`, archived `legacy`; `runs.json` with
three run records; `settings/hoxay.json` with
`defaultProjectScripts`) and repo roots under
`/tmp/projects-tui-repos` (`hoxay-plugins` carries a valid `t3.json`
with `check`/`test`/`build`). `HERDR_SOCKET_PATH` is pinned to the
isolated `tui542` session via `PROJECTS_TUI_HERDR_SOCKET` — reads and
the `discover` picker resolve against isolated data only.

- `projects-tui`: `main` (console → `j` → `/` filter draft/commit →
  Enter detail canvas → Esc), `subviews` (detail → `s` settings
  console → `j` scripts console → back), `overlay` (`n` register
  prompt draft/cancel → `d` discover select modal), `narrow`
  (§5.8 width matrix 120/80/60/40 + PageDown detail scroll at w40),
  `mouse` (row click, wheel, ` settings ` chip click).
- `projects-scripts-tui`: `main` (target console → Enter hoxay →
  repo-pick dialog → Enter first repo → script list → `j` → Enter
  detail canvas → Esc → `x` run confirm → Esc → `R` runs console →
  Enter run detail → `l` logs canvas), `allruns` (target picker →
  `all runs` → runs console → selection), `overlay` (repo-path
  prompt), `narrow` (width matrix + repo-pick and script list at
  w40), `mouse` (row click on `(hoxay)`, wheel nudge, repo-pick,
  detail canvas scroll at 100×14, ` logs ` chip click).

## Notes

- Multi-repo projects open the repo-pick dialog before the script
  list; single-repo and repo-path targets go straight to the list.
  Evidence picks the first repo (`hoxay-plugins`, the one with
  `t3.json`); picking `api-server` honestly shows `no scripts
  resolved`.
- Mutation confirm dialogs open but are never accepted in evidence;
  `capability` resolves against the isolated session.
- A stray dialog-corner glyph can linger in pyte snapshots after a
  modal closes (seen identically in merged checkpoints evidence);
  it is a harness/diff artifact, not a render regression.
- The projects crate's unit tests are unchanged; verification is the
  PTY evidence plus `cargo test -p projects` and
  `cargo clippy -p projects --all-targets` (clean).
