# Git TUI v2 — IA mapping (#430, `tui-surfaces/v2` reference implementation)

Status: design + implementation in progress. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). GUI counterpart:
`rebuildup/hoxay` `src/components/GitSurface.tsx` (+ `src/shell/git.ts`,
`PaneContextCard` Version Control section).

## 1. GUI counterpart and placement

The GUI "Source Control" surface is a **single scrollable panel with a
segmented section switcher** — not a master-detail browser:

- `Repository` status section (branch/upstream/counts + refresh action)
- Segmented tabs: `changes | commit | history | compare | sync | pr`
- Each tab is an independent operations section with its own groups,
  buttons, inputs, and empty/error states

Placement decision: the git surface is contextual per-pane capability
(the GUI opens it for a selected pane's repo). TUI placements:

- **`split` (primary target)** — auxiliary panel beside the agent/work
  pane, direction `right`, `focus=false` on open so agent work is not
  interrupted. Narrow widths (40–80 cols) are the design target.
- **`tab` (kept)** — full workspace-scale use keeps working unchanged.

Entry points: existing `open` action keeps `tab`; add/adjust guidance so
auxiliary use is `herdr plugin pane open --placement split`. The surface
itself is placement-agnostic — it renders honestly at any width.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI element (v2 §3.1) |
| --- | --- |
| Segmented section tabs | **section tab strip** — clickable row of section names at top; `Tab`/`]`/`[` or `1`–`6` cycles; current section highlighted; on narrow widths collapses to `«section»` + `Tab` hint |
| Repository status block | **state strip** — repo/branch/upstream glyphs + change counts + `[⟳]` refresh action + notice line |
| File rows with stage/unstage/discard buttons | **action chips** `[stage]` `[unstage]` `[diff]` inline on each row; mouse-clickable; `s`/`u`/`d`/`Enter` keyboard equivalents on the focused row; disabled shows reason in status line |
| Staged/unstaged/untracked groups | **sections** with group headers + per-group `[stage all]`/`[unstage all]` actions |
| Commit message textarea + commit button | **field** (multi-line commit subject/body via existing two-step prompt flow → upgraded to inline field where width allows; otherwise prompt overlay) + `[commit]` action |
| History list + load-more | **list rows** + `[more]` action; row opens **expanded** commit pager |
| Compare ref inputs + run | two **fields** + `[compare]` action → **expanded** diff pager |
| Sync: fetch/pull/push buttons, remote select, upstream field, force-push-lease checkbox | **action** buttons + remote **menu** + upstream **field** + toggle **state** |
| PR list + state filter + head filter + repo override | rows with **state** badges (open/draft/merged/closed glyph+label), filter **menu**/**field** |
| New PR collapsible form | **overlay** form: title/body **fields**, base/head **menus**, draft **toggle**, `[create]` action |
| PR detail (checks/reviews) | **expanded** view with section groups |
| Refresh icons | `[⟳]` action chips |
| Confirm dialogs | **overlay** confirm (existing PendingMutation flow, restyled) |
| Diff/commit/compare pagers | **expanded** overlay pager (existing PagerScreen machinery, promoted to first-class expanded element) |

## 3. Per-section composition (narrow-first)

- **changes** (default): state strip → group sections → file rows with
  inline action chips → status/hint line. At <56 cols action chips move
  to a per-row context **menu** (`m`/right-click) and `s`/`u`/`d` keys.
- **commit**: message **field** + options toggles + `[commit]`/`[amend]`
  actions; unsafe states disable with reason.
- **history**: compact log rows (sha glyph, subject, author, age) +
  `[more]`; Enter → expanded pager.
- **compare**: base/head **fields** + `[compare]` → expanded pager.
- **sync**: remote **menu** + `[fetch]` `[pull]` `[push]` actions +
  upstream **field** + `[set upstream]` + force-push-lease **state**
  toggle.
- **pr**: filter row (state **menu**, head **field**) + PR rows with
  state badges + `[new]` action → form overlay; Enter → expanded detail.

## 4. Deviations from GUI grouping (justified)

- GUI `Repository` status is a collapsible section; TUI promotes it to a
  persistent **state strip** because at split widths a collapsed status
  hides the branch/dirty state that every other section depends on.
- GUI per-file buttons sit right of each row; at ≤55 cols they move to
  context menu/keys to keep path readable — same actions, different
  placement (contract §3.2 allows this).
- Commit message stays a two-step prompt overlay rather than a
  always-visible multi-line field: the surface is narrow-first and the
  prompt overlay gives full editing without sacrificing list space.
  (Revisit if evidence shows friction.)
- Forge (`tui_forge.rs`) is a **separate surface** in both GUI (its own
  panel) and TUI (own pane entrypoint); it migrates under its own
  ticket, not #430.

## 5. State representations

- Branch: `⎇ name` + upstream `↑/↓` ahead/behind glyphs + `!` dirty
  marker — colors + glyphs, never color alone.
- File status: XY tag (`M `, ` M`, `??`, `A ` …) preserved from
  porcelain semantics.
- PR state: `● open` / `◐ draft` / `✓ merged` / `✕ closed` glyph+label.
- Attention: `!` on failed mutation/refresh, notice line for transient
  results; stale repo identity shows honest error block (unchanged).

## 6. Proof plan

- Coexistence: isolated herdr session, agent pane + `plugin pane open
  --placement split --direction right` git pane; screenshots/PTY capture
  of both panes live.
- Transitions: real-screen evidence of section switches, stage/unstage,
  commit flow, diff pager, sync action, PR section — before/after frames.
- Independent design review: `composition-review`/`visual-review`
  skill + vision-model pass on captured frames (same method as #298).
- Perf: key→render p95/p99 + first-frame probes vs v1 baselines
  (`docs/research/native-performance-baseline/*-397-*`).
- Coverage: `tui_surface` v2 fields (`placements`, `elements`,
  `narrow_mode`, `coexistence_evidence`).
