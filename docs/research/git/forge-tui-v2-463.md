# Git Forge TUI v2 — IA mapping (#463, `tui-surfaces/v2`)

Status: implemented; evidence below. Contract:
`docs/contracts/tui/surfaces-v2.md` (ADR-0039). This is the last v1
surface left by the #392 rollout — `git tui` main went v2 in #430;
`git tui forge` was explicitly deferred in the coverage ledger.

GUI counterpart: `rebuildup/hoxay` `src/components/GitSurface.tsx`,
`pr` section (`ForgePrSection`, ~L1560–1900): a "Current branch"
status card plus a "Pull requests" section with reload button, state
`Select`, head-branch filter `Input`, repo-override `Input`, PR rows
that open a detail view with view tabs (comments/reviews/checks/logs)
and confirm-gated mutation buttons; issues mirror it.

## 1. Placement

Unchanged from v1: the forge surface pins a herdr pane (origin pane +
repo override) and is placement-agnostic — `tab` today, `split` works
because the console is width-adaptive (chips degrade, never clip).

## 2. Element mapping (GUI → TUI v2)

| GUI element | TUI element |
| --- | --- |
| Surface picker (PRs / Issues / PR-for-branch) | **Home console** — three selectable rows + `[ pane ]` `[ repo ]` target chips (pane id / repo override prompts) |
| Section reload icon | `[ refresh ]` chip (rightmost — survives narrowest widths) |
| PR/issue state `Select` | `[ state ]` chip — cycles the filter exactly like the `s` key |
| Label filter input (issues) | `[ labels ]` chip → prompt overlay (same as `l`) |
| Head-branch/text filter `Input` | `[ filter ]` chip → inline `/filter` draft row (same as `/`) |
| "New PR" / "New issue" buttons | `[ new ]` chip — capability-gated (`mutation_allowed("pr"/"issue")`, dimmed with reason via status line when disabled) |
| Comments list reply affordance | `[ reply ]` chip on the comments console (line comments only, same rule as `r`) |
| PR rows / issue rows / comment rows / log rows | **hit-region rows** — click selects (cursor), `Enter` opens; selected row shows `❯` + summary line above the list |
| PR detail action buttons (comment/review/reviewers/merge/url) | **detail chips** inside the expanded border: `[ comments ] [ reviews ] [ checks ] [ logs ] [ comment ] [ review ] [ merge ] [ url ] [ refresh ] [ back ]` — ordered least→most resilient so navigation + back/refresh survive narrow widths; mutation chips dim when the capability denies them |
| Issue detail actions (comment/edit/close/url) | `[ comment ] [ edit ] [ close ] [ url ] [ refresh ] [ back ]` |
| Payload viewers (reviews/checks/logs payloads, comment detail) | expanded overlay with `[ back ]` chip only |
| Confirm dialogs (every mutation) | bordered **overlay** with `[ Cancel ]` `[ Post ]`-style button chips — clickable, danger styled red |
| Select dialogs (flow steps: base/head/reviewer picks) | bordered **overlay**, rows clickable (`SelectItem` hits) |
| Text prompts (pane id, repo override, label filter, flow inputs) | bordered **overlay** prompt — keyboard-driven (text entry has no meaningful pointer op) |

## 3. What changed vs v1

- Removed: `Focus`/`PanelRects`/`context_card`/`context_sheet`/
  `toggle_focus`/`panel_key`/`scroll_context`, docked context panel +
  narrow sheet, panel border focus styles, `· ctx` header marker.
- Added: `ForgeHit` id namespace + `HitMap` recorded per frame;
  `render_chip_row` (right-aligned, width-tier degradation identical
  to secrets/mcp consoles); Home/List consoles; detail chip rows;
  modal hit regions; `dispatch_hit`/`dispatch_detail_hit` mapping every
  chip to the same code path as its key.
- Kept: screen stack (`Home`/`List`/`Detail`/`Prompt`/`Confirm`/
  `Select`), `Flow` state machines, `BgTask` loaders, freshness
  revalidation (`--expect-head`), mutation gating, honest error
  surfaces, non-TTY plain-list fallback.
- Guard: base-view hits are inert while a modal overlay is current
  (previously a stray base hit could fire under a prompt).

## 4. Keymap (unchanged)

`j/k/↑/↓` move · `Enter` open · `/` filter · `s` state · `n` new ·
`l` labels (issues) · `r` reply/refresh-context · `R` reload ·
`p`/`o` pane/repo · `c/v/t/l/m/r/e/g/u` PR detail actions ·
`c/e/x/u` issue detail actions · `Tab`-focus removed (v1-only) ·
`Esc`/`q` back · `q` at root quits.

## 5. Evidence

- `docs/verification/git-forge-tui/` — `main` (11 snaps: home console,
  list console, filter draft/commit/clear, detail chips, comments
  console, prompt + confirm overlays), `narrow` (56 cols: chip
  degradation, no clipped controls), `mouse` (9 snaps: home-row click
  → issues console, `[ state ]` chip → open→closed, row click →
  select, `[ filter ]` chip → `/stale`, issue-detail `[ comment ]`
  chip → prompt, `[ Post ]` confirm click → mutation dispatched,
  honest `issue comment requires --body` error surfaced).
- Perf: `docs/verification/performance-baseline/native-performance-baseline/151-463_git_forge_tui_v2_key.json`
  — key→render p95 0.47ms / p99 0.53ms / 0 misses (budget 16/33ms),
  5 runs × 60 samples on the Home console.
- `cargo clippy -p git` clean; `bun run validate:fast` 319/319.

## 6. Honest gaps

- Prompt overlays remain keyboard-only by design (text entry); every
  prompt still has Enter/Esc equivalents and the surrounding
  confirm/select surfaces are fully clickable.
- The `PR for current branch` home row opens the same PR-status list
  machinery; it is a row (not a chip) because it is a navigation
  destination, matching the other two surfaces.
