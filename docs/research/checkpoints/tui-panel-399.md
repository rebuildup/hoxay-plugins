# Checkpoints TUI — panel-centric surface verification (#399)

Fifth rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394), the mcp diagnostics surface (#409), the git
main surface (#397), and the projects registry surface (#398). The
`checkpoints tui main` browser was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/checkpoints/src/tui.rs` keeps its screen-stack controller,
in-process CLI task runner, revalidation, pending-restore/delete
confirm flow, and capability-gated mutations, but rendering and input
now follow the contract's panel kinds:

| Contract kind | Checkpoints surface |
| --- | --- |
| `primary` | the top list screen — checkpoint list (`List`), checkpoint `groups` (`GroupList`), and group member list (`GroupDetail`); `/` filter, position indicator, kind/group/label badges |
| `context` | docked right-hand inspector for the top screen's selection (wide) or a right-edge sheet (narrow, < 92 cols): checkpoint card (id/kind/repo/ref/commit/branch/created/group/files), group card (id/latest/repos/members), or group-detail card (group header + selected member detail); list header facts (repo filter, pending auto-captures, pinned target) ride at the top of the list card; long lines wrapped, never clipped |
| `expanded` | `Detail` (checkpoint header + `show` payload), `Diff`, `Retention` (gc/prune dry-run + apply), and `Scroll` read-only pages — now bordered full-body `expanded —` frames with position indicator |
| `overlay` | centered modals: text prompts (create repo path, optional label, repo filter) and confirm/select boxes (consequence wrapped, danger styling, focus toggle) — rendered over the panels |
| `command` | not used; recorded as absent in `tui_surface.panels` |

The built-in two-column detail pane inside `SelectList::render` is
bypassed on panel surfaces via the new `render_list_only` (the
`context` panel carries the selection detail instead); the modal
diff-side picker keeps the classic render. The local `SelectList`
gained the accessors mouse hit-testing needs (`scroll_top`,
`filtered_len`, `filter_line_visible`, `set_cursor_filtered`,
`nudge_clamped`, `filtering`).

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context panel; primary-focused keys move the selection. Verbs
  (`enter`, `p/d/o/r/x/g`, `c/w/s/G/p/a/f`, `R`) always act on the
  primary selection regardless of focus.
- `Esc` steps back one level: sheet → unfocus → pop screen → quit at
  the root list.
- SGR mouse: left click selects a list row or focuses the context
  panel; wheel scrolls the focused panel (or any expanded scroll
  view). Modal overlays ignore the pointer.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

Bug fix folded in: `G`/`p` pushed the retention screen but never
started the dry-run — the TS view runs `dryRun()` from its constructor,
so the Rust port left the screen parked at "… dry-run…" until `r`.
`PushRetention` now starts the `RetentionRun` dry-run task on push,
matching TS parity.

## Real-screen evidence

Driven by `docs/verification/checkpoints-tui/drive.py` (pyte PTY driver;
scenarios `main`, `subviews`, `overlay`, `narrow`, `mouse`) against a
scratch state dir (`/tmp/ckpt-tui-state/state.json`: 5 checkpoints
across 2 repos + 1 save-group, created via real `checkpoints
create --repo`/`save` runs against throwaway git repos;
`HERDR_PLUGIN_STATE_DIR` / `HERDR_PLUGIN_CONFIG_DIR` pointed at
throwaway dirs, no herdr socket). Reads are state-file + local-git
backed; `capability` fails closed so mutations stay gated — the
create-by-repo prompt overlay opens but is never submitted.
Rendered screens and raw PTY transcripts are committed under
`docs/verification/checkpoints-tui/`:

- `main-01..06`: docked panels on the checkpoint list, selection
  move, context focus (`· ctx` status marker) + context scroll
  (`3/3` position hint), expanded checkpoint detail with real `show`
  payload, Esc step-back.
- `subviews-01..03`: `g` → group list panels → group detail panels
  (member list + group/member context card) → `G` → retention
  dry-run expanded view with real per-repo totals.
- `overlay-01..03`: create-by-repo path prompt floats centered over
  the panels; typed draft renders; Esc cancels — no mutation.
- `narrow-01..04`: 70-col no-sheet, sheet open via Tab (`· ctx`
  marker), sheet closed via Esc, re-widened to 120 cols → docked
  context restored.
- `mouse-01..04`: click selects the third checkpoint row, wheel moves
  the selection (clamped at the end), context-panel click focuses it
  (`· ctx`).

## Performance non-regression

- `105-399_checkpoints_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 4.8 ms, data_usable p50
  ~108 ms (dominated by the startup `capability` document probe —
  the same cost the legacy surface paid).
- `106-399_checkpoints_tui_key.json` — key→render latency, 60 samples:
  settled p95 0.35 ms, p99 0.49 ms vs the #298 budget p95 ≤ 16 ms,
  p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.checkpoints"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#399`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- No `command` palette panel (contract-legal subset).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- The `Select` modal (diff-side picker) keeps the classic two-column
  list render inside its overlay — overlays are exempt from the
  primary/context split.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked by program #392 (#400–#408, #412, #413).
