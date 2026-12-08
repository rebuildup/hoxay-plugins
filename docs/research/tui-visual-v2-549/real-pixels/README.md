# Real-pixel capture corpus — tui-visual-v2 round-2 corrective candidate (#549)

Validated real-terminal captures of all 16 interactive TUI surfaces,
produced by the committed toolkit in [`../capture/`](../capture/)
(`cap.py` + `ptylog.py` + `anchors.json` + `run-all.sh` +
`selftest.sh`, ticket #596 / PR #603) against the round-2 corrective
binaries on `530`.

## Corpus

- **32 PNGs** — every surface × Ghostty dark (`#1e1e2e`) and light
  (`#fdfdfc`), window 960×650 pt, one dedicated Ghostty OS process
  per capture.
- Each `<name>-<theme>.png` has a `<name>-<theme>.capture.json`
  provenance sidecar recording the PTY grid size, the ready-state
  anchors that were verified, window/ghostty/child pids, and the
  typescript path.
- The TUI child runs under `ptylog.py` (PTY passthrough + unbuffered
  typescript), not BSD `script`; the replayed screen is validated
  through pyte before any pixel is written.

## Validation gates (enforced by `cap.py`, rejection-tested by `selftest.sh`)

A capture is refused — non-zero exit, no PNG — unless all of the
following hold:

- the Ghostty process and its window exist and are owned by this
  capture's pid (`kCGWindowOwnerPID` — the user's own Ghostty
  windows are never touched),
- the TUI child process is alive under that Ghostty pid,
- the replayed screen is in the alternate screen,
- every per-surface ready-state anchor in `anchors.json` appears,
  and no startup-error pattern appears,
- capture completes within the timeout.

`selftest.sh` proves rejection of: early child exit, startup-error
text, wrong-state anchors, and a missing fixture — plus a positive
control on the git fixture.

## Provenance

- Captured 2026-12-08 on the `530` integration head `46ef81e`
  (round-2 corrective merges #604–#608 on top of #603). Plugin
  payload binaries are the committed `plugins/*/bin/*` set; their
  `build.git_sha` records `2d82922`, whose source tree is identical
  to `46ef81e` for `plugins/` + `crates/` (`scripts/check-binary-
  freshness.sh` green for all 15 plugins).
- Fixtures: synthetic — `spikes/socket-stub.py` herdr session
  snapshots (`/tmp/*-tui*-tui549`, `/tmp/herdr-iso-tui549`,
  `/tmp/*-tui-xdg`), seeded plugin state dirs (`/tmp/*-tui-state`),
  `spikes/git-tui/gh-stub` canned `gh` JSON, `/tmp/git-tui-repo`
  git fixture, `/tmp/conv-tui-state` conversations fixture.
- Runner scripts and per-capture typescripts live under
  `/tmp/tui-capture/` (ephemeral by design); the committed
  `run-all.sh` + `anchors.json` reproduce the corpus.

## Round-1 invalidation (for the record)

The previous corpus in this directory was captured by a runner
containing `export COLORFGBG=0;0` **unquoted**: the shell split it
into `export COLORFGBG=0` plus a bogus `0` command, so every window
showed a shell error instead of the TUI. Those PNGs are retained
under [`superseded/`](superseded/) for audit only and MUST NOT be
cited as visual evidence. The round-1 runner also lived only in
`/tmp`, was never committed, and performed no validation.

## Historical note

The earlier corpus at
[`../../tui-visual-v1-549/real-pixels/`](../../tui-visual-v1-549/real-pixels/)
was produced by the pre-#592 method and is outside the scope of the
round-2 invalidation; its validity is the reviewer's call, not ours.
