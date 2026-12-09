# Git Forge TUI — panel-centric surface verification (#412)

Fifteenth rollout ticket of the panel-centric TUI program (#392),
after the inbox proof (#394), the mcp diagnostics surface (#409), the
git main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), the usage reports surface (#402), the
controls agent browser (#403), the handoff browser (#404), the
textgen console (#405), the artifacts browser (#406), the secrets
bindings browser (#407), and the machines inventory (#408). The
`git tui forge` surface was migrated to
`herdr-plugins.tui-surfaces/v1` (`docs/contracts/tui/surfaces-v1.md`,
ADR-0038). This is the most structurally complex surface migrated so
far: unlike the earlier SelectList/views-stack plugins it combines a
screen stack (`Home` / `List` / `Detail` / `Prompt` / `Confirm` /
`Select`), mutation `Flow` state machines, and `BgTask` background
threads — all of which had to be preserved while the render/input
layer moved to panels.

## What changed

`plugins/git/src/tui_forge/` (`tui_forge.rs` module types +
`app.rs` application) now renders and handles input per the contract:

| Contract kind | Forge surface |
| --- | --- |
| `primary` | the active list — `prs (<state filter>)` or `issues (<state filter>)` bordered panel with list-only rows (no inline detail column); `Home` renders its three-entry menu in the same primary slot; loading/error phases render inside the panel |
| `context` | docked right-hand inspector (wide, ≥ 92 cols) or right-edge sheet (narrow): for lists, the selected item's key facts (number, title, state, author, labels, updated); for detail screens, the full metadata card; for `Home`, the pinned forge target (`--repo` / origin pane, host, capability state) |
| `expanded` | `Detail` screens — PR/issue detail, comments, reviews, checks, logs — render as bordered full-body `expanded —` frames with the existing `n/max` scroll position footer |
| `overlay` | `Prompt` / `Confirm` / `Select` screens render as centered `overlay_rect` modals floating over the suspended primary+context panels (e.g. comment composer over PR detail) |
| `command` | not used |

Panel state lives on `ForgeApp`: `focus` (`Primary` / `Context`),
`context_scroll`, `context_sheet`, `panels: Option<PanelRects>`.
`panel_key` intercepts Tab (focus cycling), context-panel j/k/PgUp/PgDn
scrolling, and Esc-to-unfocus before the existing screen-stack key
handling; every stack mutation (`push_screen`/`pop_screen` sites)
resets panel state so a stale sheet cannot leak across screens.
Mouse capture (`EnableMouseCapture`) was added to `forge_main`, with
SGR click-to-select / wheel-scroll / context-focus events routed
through the same `PanelRects` hit-testing as the sibling `tui.rs`
surface (#397).

Domain behavior is unchanged: target pinning (`ForgePinned` /
`ForgeTarget`), `forge_args()` in-process CLI dispatch,
`mutation_allowed` capability gating, `--expect-head` re-read for PR
mutations, `pending_label_prompt`, non-TTY `render_plain_list`
fallback, and all `Flow`/`BgTask` machinery are untouched — only the
presentation and input-routing layers moved.

## Evidence

Visual verification used the deterministic `gh` stub at
`spikes/git-tui/stub/` (fixtures: PR/issue lists, views, reviews,
comments, checks, logs, repo view, create URLs) pinned first on PATH,
plus a dedicated herdr tab/pane (`w1:t5`/`w1:p5`) as the forge target
in the isolated `tui394` session. Harness:
`docs/verification/git-forge-tui/drive.py` (pyte screen model, env-scrubbed
`HERDR_*`, release binary `target/release/git tui forge`).

- `main` — Home → PR list (docked context card tracks selection),
  issues list, filter draft `/` + commit, PR detail expanded,
  comment prompt + confirm overlays floating over the expanded
  detail, Esc back-off chain. Snaps `main-01..12`.
- `narrow` — 70x16: context collapses to a right-edge sheet;
  `1/7`→`3/7` scroll position observed; detail still reachable.
  Snaps `narrow-01..04`.
- `mouse` — click selects row, wheel nudges cursor, context-panel
  click focuses (`· ctx` status marker), click+Enter opens detail,
  Esc unfocuses/returns. Snaps `mouse-01..06`.

Note: the PR detail fixture is shorter than the viewport, so the
post-open wheel snap is byte-identical to the pre-wheel snap — wheel
scroll on expanded views is covered by the shared `scroll` path and
the list-level wheel evidence; recorded honestly rather than
manufactured.

## Performance

Probes in `docs/verification/performance-baseline/native-performance-baseline/`:

- `125-412_git_forge_tui_panel.json` — first_byte p50 4.6 ms /
  p95 8.7 ms; data_usable p50 57.7 ms / p95 114.2 ms. data_usable
  measures Enter→PR-list-items-rendered and therefore includes the
  in-process `gh pr list` call (stub latency); this is the honest
  end-to-end number for this surface. pgid peak RSS p50 ≈ 11.0 MB
  (includes the spawned `gh` child).
- `126-412_git_forge_tui_key.json` — key→render first_byte/settled
  p50 0.32 ms / p95 0.66 ms / p99 0.70 ms, 0 misses over 300 samples —
  far inside the 16 ms p95 / 33 ms p99 budget (tui-surfaces-v1 §perf).
  Keys probed on the Home screen (j/k cursor moves).

## Coverage

`docs/program/tui-coverage.json` records `tui_surface` for the
`git tui forge` entry (panels: primary/context/expanded/overlay);
`tui-coverage.md` row updated. Keyboard-only operation is preserved
(Tab/arrow navigation, all previous bindings); every pointer
operation has a keyboard equivalent.
