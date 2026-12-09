# README evidence assets — rebuildup.git

Visual evidence referenced by `plugins/git/README.md`. This directory
lives under `docs/readme-assets/` per
`docs/contracts/readme-visual-v1.md`.

## `git-*.png` — real terminal captures (Actual)

Pixel screenshots (`screencapture -l<window>` of Terminal.app windows
running the committed `bin/git` launcher) of the real TUI binaries —
no transcript re-rendering.

| File | Surface | Environment |
| --- | --- | --- |
| `main.png` | repo lane — unstaged/untracked with per-file chips | real git worktree, no herdr needed |
| `diff.png` | worktree diff console | same |
| `forge_home.png` | forge surface picker | isolated herdr session (`herdr-isolated.sh`), pane `w1:p1` pinned to the worktree, `gh` stubbed via `spikes/git-tui/stub` |
| `forge_prlist.png` | forge PR list | same — fixture PR data, real UI |
| `forge_prdetail.png` | forge expanded PR detail + action chips | same |

The forge lane UI is the real product surface; its `gh` backend data
is fixture (`spikes/git-tui/stub` canned JSON). The repo lane is
fully real.

## `tui-changes.png`, `tui-forge_pr.png` — transcript illustrations

Faithful re-renders of recorded PTY sessions (`docs/verification/git-tui`,
`docs/verification/git-forge-tui` typescripts via `render-tui.py`) — technical
evidence, not pixel screenshots.
