# Git TUI v2 — IA mapping (#430, `tui-surfaces/v2` reference implementation)

Status: implemented; evidence below. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). GUI counterpart:
`rebuildup/hoxay` `src/components/GitSurface.tsx` (+ `src/shell/git.ts`,
`PaneContextCard` Version Control section).

## 1. GUI counterpart and placement

The GUI "Source Control" surface is a **single scrollable panel with a
segmented section switcher** — not a master-detail browser:

- `Repository` status section (branch/upstream/counts + refresh action)
- Segmented tabs: `changes | commit | history | compare | sync`
  (PR operations live on the separate `tui forge` surface, not here)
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
| Sync: fetch/push buttons, remote list, upstream field, new-branch action | **action** chips `[fetch]` `[push]` `[remotes]` `[new branch]` + upstream **field** + `[set upstream]` chip |
| PR list + state filter + head filter + repo override | out of scope for this surface — owned by `git tui forge` (`tui_forge.rs`, still v1) |
| New PR collapsible form | out of scope — forge surface |
| PR detail (checks/reviews) | out of scope — forge surface |
| Refresh icons | `[⟳]` action chips |
| Confirm dialogs | **overlay** confirm (existing PendingMutation flow, restyled) |
| Diff/commit/compare pagers | **expanded** overlay pager (existing PagerScreen machinery, promoted to first-class expanded element) |

## 3. Per-section composition (narrow-first)

- **changes** (default): state strip → group sections → file rows with
  inline action chips → status/hint line. Chips degrade by width
  (≥72 all three, 52–71 stage+unstage, <52 diff only); `s`/`u`/`d`/`Enter`
  keys cover every verb at every width.
- **commit**: message **field** + options toggles + `[commit]`/`[amend]`
  actions; unsafe states disable with reason.
- **history**: compact log rows (sha glyph, subject, author, age) +
  `[more]`; Enter → expanded pager.
- **compare**: base/head **fields** + `[compare]` → expanded pager.
- **sync**: `[fetch]` `[push]` `[remotes]` `[new branch]` action
  chips + upstream **field** + `[set upstream]` chip; branch rows show
  current/remote markers. Pull and force-push-lease have no TUI verb —
  recorded as a coverage gap, not silently dropped.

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

- Coexistence: DONE — `docs/research/tui-v2-coexistence/` records
  `plugin pane open --placement split` beside a repo shell pane
  (changes/commit/compare sections at split width).
- Transitions: real-screen evidence of section switches, stage/unstage,
  commit flow, diff pager, sync action, PR section — before/after frames.
- Independent design review: `composition-review`/`visual-review`
  skill + vision-model pass on captured frames (same method as #298).
- Perf: key→render p95/p99 + first-frame probes vs v1 baselines
  (`docs/research/native-performance-baseline/*-397-*`).
- Coverage: `tui_surface` v2 fields (`placements`, `elements`,
  `narrow_mode`, `coexistence_evidence`).

## 7. Implementation notes (as built)

- `plugins/git/src/tui.rs` rewritten around `Screen::Surface` — a
  single sectioned console replacing the v1 Home/files/log/branches
  screen stack. Base of stack is always `Surface`; overlays
  (`Pager`/`Prompt`/`Confirm`/`Select`/`Help`) float above it.
- Information architecture mirrors `GitSurface.tsx`: state strip
  (repo/branch/counts/refresh chip) → section tab strip
  (`1-5`/`Tab`/`Shift-Tab`, click hits) → section body → status hint.
- Direct-operation elements (`crates/tui::elements` +
  `hoxay_tui::elements`): `action_chip` `[ label ]` buttons with real
  hit rects, `FieldState` inline-editable fields (commit subject/body,
  compare base/head, history filter, upstream), `SelectScreen` menu
  overlay for remote pick, `Confirm` overlay with clickable
  `[y] confirm`/`[n] cancel`, state badges for staged/unstaged/
  untracked/ahead-behind.
- Every pointer op has a keyboard equivalent (contract §5): chips ↔
  section keys, field clicks ↔ `i`/`b`/`h`/`/`, menu rows ↔ `j/k`+Enter,
  confirm buttons ↔ `y`/`n`, row clicks ↔ cursor+Enter.
- Hit ids live in `GitHit` (`FileRow`/`FileAction`/`HistoryRow`/
  `BranchRow`/`BranchSwitch`/`Tab`/`Field`/`Confirm*`/`SelectItem`);
  surface+tab hits are only registered while `Surface` is the top
  screen so overlays cannot be click-through-ed.
- Mutations remain confirm-gated with stale-target pinning; `q`/`Esc`
  at root cancels the top background task before quitting (v1 parity).
- Width modes: tab labels abbreviate below 56 cols; rows ellipsize;
  no horizontal scroll. Pager overlays keep v1 near-full-body geometry.

## 8. Evidence

- `spikes/git-tui/evidence/` — PTY+pyte drive harness, scenarios:
  `main` (all five sections + pager + help), `fields` (inline field
  edit, compare run, pager rebase prompt, history filter), `mouse`
  (tab/row/chip/confirm-button clicks), `narrow` (70/48/110 cols),
  `mutations` (stage-all → confirm → staged; commit → confirm →
  committed). All exits clean.
- Perf: `native-performance-baseline/138-430-git-tui-v2-key.json` —
  key→render settled p95 0.44ms / p99 0.50ms (budget 16/33ms), 0
  misses; vs v1 `102-397` p95 4.88ms — no regression.
- Known cosmetic: overlay floats leave underlying surface text visible
  in the side margins (by design — overlay, not full-screen swap).
