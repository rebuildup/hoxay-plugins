# Git main TUI — panel-centric surface verification (#397)

Third rollout ticket of the panel-centric TUI program (#392), after
the inbox proof (#394) and the mcp diagnostics surface (#409). The
`git tui main` repository surface was migrated to
`herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

Scope note: `git tui forge` (the GitHub PR/issue browser,
`tui_forge.rs`) is a separate surface and is NOT covered by this
ticket — tracked as a follow-up under program #392.

## What changed

`plugins/git/src/tui.rs` keeps its screen-stack controller and
background-task model (long ops stay on worker threads; mutations
remain confirm-gated with pinned-target revalidation), but rendering
and input now follow the contract's panel kinds:

| Contract kind | Git main surface |
| --- | --- |
| `primary` | current list screen — home actions (13 verbs), changed files, commit history, branches; `/` filter, position indicator, disabled-with-reason rows |
| `context` | docked right-hand inspector for the base list's selection (wide) or a right-edge sheet (narrow, < 92 cols): repo strip (repo/HEAD/branch/changes) + per-kind card — action detail, file porcelain + diff scope, commit author/parents, branch upstream/track — with verb hints; long lines wrapped, never clipped |
| `expanded` | the pager — file diff, whole diff (worktree/staged/HEAD cycle), commit show, compare, remotes, honest error/stale pages — now a bordered full-body view with position indicator |
| `overlay` | centered modals via `hoxay_tui::shell::overlay_rect`: text prompts (commit subject/body, base revision, branch name, upstream), confirm (consequence wrapped), remote select, help keymap |
| `command` | not used; recorded as absent in `tui_surface.panels` |

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `list ↔ context`; on narrow widths Tab
  toggles the context sheet instead.
- Context-focused keys (`j/k/pgup/pgdn/home/end`) scroll the context
  panel; list-focused keys move the selection. Verbs (`enter`, `d`,
  `s`, `u`, `n`, `b`, `r/R`, `/`) always act on the primary selection
  regardless of focus.
- `Esc`/`q` step back one level: sheet → unfocus → pop screen →
  cancel task → quit at top level.
- Mouse (SGR 1006): left click selects a list row or focuses the
  context panel; wheel scrolls the focused panel (or the expanded
  pager). Modal overlays ignore the pointer.
- The help overlay is now truly modal — previously unhandled keys
  fell through and could quit the app; they are swallowed.

Shared layout primitives come from `hoxay-tui::shell`
(`context_layout`/`sheet_rect`/`overlay_rect`). Plugin-declared
breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`, `CONTEXT_COLS = 38`.

## Real-screen evidence

Driven by `spikes/git-tui/drive.py` (pyte PTY driver; scenarios
`main`, `confirm`, `narrow`, `mouse`) against a scratch repo
(`/tmp/git-tui-repo`: 1 modified + 1 untracked file, 1 commit) via
`git tui --cwd` — no herdr socket or pane required for the read
paths. Rendered screens and raw PTY transcripts are committed under
`docs/verification/git-tui/`:

- `main-01..10`: docked panels on home, selection move, files list +
  per-file context card, expanded file diff (honest "no diff" for
  untracked), Esc step-back ×2, help overlay, context focus (`· ctx`
  header marker) + context scroll.
- `confirm-01..02`: stage-file confirm overlay (exact target +
  consequence) floated over the panels; Esc cancels — no mutation.
- `narrow-01..04`: 70-col no-sheet, sheet open via Tab, sheet closed,
  re-widened to 120 cols → docked context restored.
- `mouse-01..04`: click selects row 3 (`Commit history`), wheel moves
  selection, context-panel click focuses it (`· ctx`).

pyte snapshots show the same occasional `�` cell artifacts accepted
in the #394/#409 evidence (ratatui cell-diff vs pyte); the raw
typescripts confirm correct emission.

## Performance non-regression

- `101-397_git_tui_panel.json` — PTY first-frame/data-usable probe,
  10 runs @ 120x40 against this repo: data_usable p50 46 ms. This is
  dominated by real `git status`/`for-each-ref` collection on worker
  threads — unchanged from the legacy surface (no first-frame
  baseline JSON exists for git; the load path is untouched).
- `102-397_git_tui_key.json` — key→render latency, 60 samples:
  settled p95 4.88 ms, p99 10.23 ms vs the #298 budget p95 ≤ 16 ms,
  p99 ≤ 33 ms — PASS, 0 misses. Higher than the legacy
  `kl-git-tui-key` p95 0.72 ms because every frame now renders two
  panels plus a wrapped context card; still far inside budget.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.git"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#397`, panels `primary|context|expanded|overlay`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated. The `forge`
surface remains legacy pending its own rollout ticket.

## Known limitations

- `git tui forge` is not yet panel-centric (separate surface,
  follow-up under #392).
- No `command` palette panel (contract-legal subset).
- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- Remaining 11 plugins still ship legacy fullscreen-tab TUIs; rollout
  is tracked by program #392 (#398–#408).
