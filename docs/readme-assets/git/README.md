# README evidence assets — rebuildup.git

Visual evidence referenced by `plugins/git/README.md`. This directory
lives under `docs/readme-assets/` per
`docs/contracts/readme-visual-v1.md`.

## `git-*.png`, `inbox-*.png` style real captures — Actual

Pixel screenshots (`screencapture -l<window>` of Terminal.app windows
running the committed `bin/git` launcher) of the real TUI binaries —
no transcript re-rendering.

| File | Surface | Environment |
| --- | --- | --- |
| `git-main.png` | repo lane — unstaged/untracked with per-file chips | real git worktree, no herdr needed |
| `git-diff.png` | worktree diff console | same |
| `git-forge-home.png` | forge surface picker | isolated herdr session (`herdr-isolated.sh`), pane `w1:p1` pinned to the worktree, `gh` stubbed via `spikes/git-tui/gh-stub` |
| `git-forge-prlist.png` | forge PR list | same — fixture PR data, real UI |
| `git-forge-prdetail.png` | forge expanded PR detail + action chips | same |

The forge lane UI is the real product surface; its `gh` backend data
is fixture (`spikes/git-tui/gh-stub` canned JSON). The repo lane is
fully real.

## `tui-changes.png`, `tui-forge-pr.png` — transcript illustrations

Faithful re-renders of recorded PTY sessions (`spikes/git-tui`,
`spikes/git-forge-tui` typescripts via `render-tui.py`) — technical
evidence, not pixel screenshots.
