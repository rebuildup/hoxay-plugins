# Real-pixel capture corpus (#549 acceptance evidence)

These PNGs are **genuine terminal pixels**, not PTY transcript re-renders.
Each was captured with `screencapture -l<windowid>` against a real
[Ghostty](https://ghostty.org) window running the committed plugin binary,
driven by AppleScript keystroke injection (`text:` actions). Window chrome,
font rasterization, colors, selection backgrounds, and dialog surfaces are
all real — unlike the sibling `*.png` files one level up, which are
headless renders of captured terminal text and cannot prove semantic
backgrounds or surface treatment.

## Provenance

- **Capture date:** 2026-12-04
- **Binaries:** `plugins/{git,inbox,usage}/bin/<name>` at commit
  `627d43f` (payloads refreshed for the round-3 review fixes:
  `selected_muted`, inbox filter copy, git Enter hint, confirm-footer
  contrast, usage footer hints). README-bound assets and all
  new-design captures are from this revision; `*-old-*.png` are
  historical by definition and `opencode-main.png`/`herdr/*` predate
  the fg-only `selected_muted` change (noted, not re-captured).
- **Launcher/toolkit:** `/tmp/tui-capture/cap.py` (Ghostty AppleScript +
  `screencapture`); not committed — method described here is sufficient
  to reproduce. Round-5 `*-clean.png` captures used a simpler variant:
  a dedicated Ghostty instance per capture launched via
  `open --env XDG_CONFIG_HOME=/tmp/ghostty-xdg -na Ghostty.app --args
  -e <runner>` where the runner script pins the isolated env and execs
  the TUI; the clean config sets only `background = #1e1e2e` (no
  `background-image`), verified opaque by pixel sampling
- **Terminal:** Ghostty 1.4.0, font size 13, `TERM=xterm-256color`,
  `COLORTERM=truecolor`, window 960×650 pt
- **Fixtures (honest labels):**
  - git lane: scratch repo `/tmp/git-fixture-549` (3 modified files,
    1 untracked; `src/auth/token.rs` staged during capture)
  - forge lane: `spikes/git-tui/gh-stub` fixture, isolated herdr session
    `tui394` socket
  - inbox lane: isolated herdr session `tui394`
    (`/tmp/herdr-iso-tui394/.../herdr.sock`, never the user's live
    session), panes `w1:p1`–`w1:p8`
  - `*-old-*.png`: pre-redesign binaries extracted from commit
    `697bf9a^1` (`plugins/*/bin/*-aarch64-apple-darwin`) for old/new
    comparison
  - `opencode-main.png`: OpenCode 2.4.3 TUI reference capture
  - `herdr/`: plugin TUIs running as panes inside the real herdr TUI
    (session `tui394`), split/tab coexistence evidence

## Contents

| File | Surface / state |
| --- | --- |
| `git-main.png` | git repo lane console (changes tab) |
| `git-main-clean.png` | git repo lane console, **clean opaque profile** — round-5 review fix evidence: `diff` row actions as composed buttons, no redundant per-row state text, brighter muted/disabled roles. Captured 2026-12-05 in a dedicated Ghostty instance launched with `XDG_CONFIG_HOME=/tmp/ghostty-xdg` (background `#1e1e2e`, no `background-image`), same `/tmp/git-fixture-549` fixture, binaries at the round-5 source commit |
| `git-selection.png` | cursor moved — full-row selection surface |
| `git-diff-check.png` | worktree diff pager |
| `git-commit-edit.png` | commit tab, subject field being edited |
| `git-stage-outcome.png` | after staging — staged/unstaged sections updated |
| `git-forge-home.png` | forge home surface |
| `git-forge-prlist.png` | forge PR list |
| `git-forge-prdetail.png` | forge PR detail |
| `git-old-main.png` | pre-redesign git TUI (comparison baseline) |
| `inbox-main.png` | inbox console |
| `inbox-main-clean.png` | inbox console, **clean opaque profile** — round-5 review fix evidence: session-name header (no socket path), real titles + `agent · status` + project labels, composed row actions, un-clipped footer hint. Same `XDG_CONFIG_HOME` override method as `git-main-clean.png`; fixture is isolated herdr session `tui549` (7 panes: blocked/working/idle agents, settled/snoozed/pinned/link seeded via herdr reporting APIs + inbox CLI) |
| `opencode-main-clean.png` | OpenCode 2.4.4 reference TUI, same clean opaque profile |
| `herdr/split-clean.png` | plugin TUIs (`rebuildup.inbox` + `rebuildup.git` main panes) opened via `herdr plugin pane open --placement split` inside the real herdr TUI on isolated session `tui549`, clean opaque profile — actual split-placement coexistence evidence |
| `inbox-selection.png` | cursor on second row |
| `inbox-filter-edit.png` | filter `attention` with zero matches — "no panes match the filter" empty state |
| `inbox-actions.png` | actions menu dialog |
| `inbox-detail.png` | item detail canvas |
| `inbox-settle-outcome.png` | settle confirm dialog (pre-apply) |
| `inbox-old-main.png` | pre-redesign inbox TUI (comparison baseline) |
| `opencode-main.png` | OpenCode 2.4.3 reference TUI |
| `usage-main.png` | usage console (totals/providers/coverage; sparse fixture data — `events=0`, honest empty metrics) |
| `herdr/split-coexist.png` | plugin panes alongside agent panes, unzoomed |
| `herdr/inbox-tab.png` | inbox TUI as a dedicated herdr tab |

## Known limits

- Captures show macOS/Ghostty only; Linux/Windows rendering is covered
  by the PTY transcript suite, not by pixels.
- `inbox-settle-outcome.png` is the confirm dialog, not the post-apply
  state; the applied state was verified via the status strip (`settled`)
  and is not separately captured.
- The herdr-context shots prove coexistence/layout, not plugin-internal
  detail (panes are small); plugin detail is covered by the standalone
  captures above.
