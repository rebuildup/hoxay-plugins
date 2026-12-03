# README evidence assets — rebuildup.inbox

Visual evidence referenced by `plugins/inbox/README.md`. This
directory lives under `docs/readme-assets/` per
`docs/contracts/readme-visual-v1.md`.

## `inbox-*.png` — real terminal captures (Actual)

Pixel screenshots (`screencapture -l<window>` of a Terminal.app
window) of the committed `bin/inbox` TUI running against an isolated
herdr session started via `scripts/herdr-isolated.sh`. Panes were
created with `herdr workspace create`; agent detection used real
`claude`/`codex`/`omp` binaries in panes (auth screens — statuses
read `idle`); organize state (pin / link / order / settle / snooze)
was seeded through the plugin's own CLI. No transcript re-rendering.

| File | Shows |
| --- | --- |
| `inbox-main.png` | sectioned console — pinned/linked badges, action chips, filters |
| `inbox-actions.png` | actions menu open on `w3:p1` — settle/snooze/restore/unpin/archive/move/link |
| `inbox-detail.png` | pane detail view for `w3:p1` |

## `tui-actions.png` — transcript illustration

Faithful re-render of the recorded PTY session (`spikes/inbox-tui`
typescript via `render-tui.py`) — technical evidence, not a pixel
screenshot.
