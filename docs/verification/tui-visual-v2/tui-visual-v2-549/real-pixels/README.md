# Real-pixel capture corpus — tui-visual-v2 round-4 corrective candidate (#549, #619)

Validated real-terminal captures of all 17 interactive TUI surfaces,
produced by the committed toolkit in [`../capture/`](../capture/)
(`cap.py` + `ptylog.py` + `anchors.json` + `seed.sh` + `run-all.sh` +
`selftest.sh` + `manifest.py`) against the round-4 corrective
binaries on `530` (tickets #618/#619 on top of the #586 restructure).

## Corpus

- **46 PNGs** — every surface × Ghostty dark (`#1e1e2e`) and light
  (`#fdfdfc`) at the asserted `realpixels` grid (default 120×36),
  `git`/`inbox`/`usage` `-split-` captures at their asserted `split`
  grids (48×30), and populated-scenario captures:
  `git-forge-pr-list`/`git-forge-pr-detail` and
  `projects-scripts-list`/`projects-scripts-detail` per theme.
- For every capture the actual Ghostty window is resized until the
  OUTER PTY winsize equals the asserted grid; cap.py then requires
  outer == child == requested before any pixel is written, so the
  screenshot shows the real resized viewport rather than a pinned
  child grid inside a large window (#549 R4).
- Scenario captures inject real keystrokes into the child PTY
  through the `ptylog.py` inject fifo and require data-bearing
  final-state anchors (PR rows, script detail fields) before the
  PNG is written.
- Each `<name>[-split].png` has a matching
  `<name>[-split].capture.json` provenance sidecar recording the
  PTY grid, outer winsize, verified ready-state and final-state
  anchors, injected sends, window/ghostty/child pids, and the
  typescript path.
- `manifest.json` binds every capture to scenario + frame + actual
  cell grid + committed fixture digest + executed-binary path /
  content digest / payload `build.git_sha` + source-drift proof +
  image sha256 (generated and re-validated offline by
  `capture/manifest.py --validate`).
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
- the requested `--cols`/`--rows` grid matches the replayed screen
  AND, after the real window resize, the outer PTY winsize equals
  the child winsize equals the requested grid,
- ambient `HERDR_*` is stripped and session-pinned surfaces get
  their fixture env via `XDG_CONFIG_HOME`/explicit socket paths,
- every data-bearing ready-state anchor in `anchors.json` appears
  (per-grid `anchors_split` for narrow layouts) and no
  startup-error pattern appears (`session_unreachable`,
  `list failed`, `failed to load`, …),
- scenario captures additionally require every `--send-anchor`
  substring on the final screen after the injected keystrokes,
- no control-fragment echo leaks into the typescript (ptylog runs
  both the window-side and child-side line disciplines without
  echo/canonical until the TUI takes raw mode),
- capture completes within the timeout.

`selftest.sh` proves rejection of: early child exit, startup-error
text, wrong-state anchors, a missing fixture, a populated
error-screen, a chrome-only screen missing data anchors, a ptylog
echo leak, `--send` without `--send-anchor`, and a tampered
manifest digest — plus positive controls on the git fixture, the
inject fifo, and the committed manifests.

## Provenance

- Captured 2026-12-09 on the `530` integration head `3c4f9ef`
  (post-#618 merge). Plugin payload binaries are the committed
  `plugins/*/bin/*` set built at `385b8a6` (the #618 payload
  commit); `manifest.json` records each payload's content sha256,
  `build.git_sha`, and verifies zero source drift against HEAD over
  binary-relevant paths (`scripts/check-binary_freshness.sh`
  pathspec).
- Fixtures: committed under `capture/fixtures/` and provisioned
  into `/tmp` by `seed.sh` (run automatically by `run-all.sh`) —
  herdr session snapshots, seeded plugin state/config dirs,
  project repos, and the `git-tui-repo` worktree + `commits.patch`
  replay. `spikes/socket-stub.py` serves the snapshots and
  `spikes/git-tui/stub` serves the canned `gh` JSON; `manifest.py`
  digests every fixture path so offline validation fails on drift.
- Two captures rely on explicit target pinning rather than ambient
  identity: `git` passes `--cwd /tmp/git-tui-repo` and
  `automations` pins `HERDR_SOCKET_PATH=/tmp/auto-tui549/herdr.sock`
  whose session key duplicates the state fixture — ambient
  `HERDR_*` leakage is what made the round-2 corpus partially
  invalid and is now stripped by `cap.py`.
- Runner scripts, per-capture typescripts, and inject fifos live
  under `/tmp/tui-capture/` (ephemeral by design); the committed
  `run-all.sh` + `seed.sh` + `anchors.json` + `manifest.py`
  reproduce and bind the corpus.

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
[`../../../tui-visual-v1/tui-visual-v1-549/real-pixels/`](../../../tui-visual-v1/tui-visual-v1-549/real-pixels/)
was produced by the pre-#592 method and is outside the scope of the
round-2 invalidation; its validity is the reviewer's call, not ours.
