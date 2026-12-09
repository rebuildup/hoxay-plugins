# Validated real-pixel capture toolkit (#596, hardened #549 R3-01)

Tooling that produced the `../real-pixels/` corpus for the #549
corrective requirements. Unlike the round-1 toolkit (which
lived only in `/tmp` and shipped runner scripts with an unquoted
`COLORFGBG=0;0` that killed every capture at a shell error), this
toolkit is committed, validates every capture before writing pixels,
and ships rejection tests for the failure modes the reviewers found.

## Files

- `cap.py` — single-capture tool. Launches one dedicated Ghostty
  process per capture, `exec`s `ptylog.py` so the TUI runs under a
  PTY whose output is teed unbuffered to a typescript, replays it
  through pyte, and only then writes the PNG. `--cols`/`--rows`
  assert the actual replayed grid against the requested geometry;
  ambient `HERDR_*` variables are unset before the TUI runs.
- `ptylog.py` — stdlib-only PTY passthrough/logger: forwards stdio,
  tees output bytes to the typescript immediately, propagates
  winsize (incl. SIGWINCH) or pins `PTYLOG_ROWS`/`PTYLOG_COLS`,
  records the child exit status, and starts both PTYs with
  ECHO|ICANON cleared so SGR mouse reports can never echo back as
  painted control fragments.
- `run-all.sh` — batch driver for all 16 surfaces × dark/light ×
  wide grid (+ a constrained split-width capture for the
  master/detail surfaces). Writes `<name>-<theme>[-split].png` plus
  a `<name>-<theme>[-split].capture.json` provenance sidecar (grid
  size, anchors, pids, typescript path). Session-pinned surfaces get
  an isolated `XDG_CONFIG_HOME`.
- `anchors.json` — per-surface ready-state anchors. Anchors are
  **data-bearing** (fixture item names, counts, provider rows) and
  must never be chrome-only strings; `fixture` lists the paths whose
  contents the anchors depend on, `realpixels`/`split` pin the grids,
  `xdg_config_home` marks surfaces that need config isolation.
- `manifest.py` — writes `manifest.json` next to the real-pixels
  corpus and the `docs/readme-assets/tui-visual-v2/` index, binding
  every asset to scenario + frame + grid + fixture digest + source
  SHA + payload SHA + image sha256.
- `selftest.sh` — rejection tests: early exit, startup-error text,
  wrong-state anchors, missing fixture, populated-scenario error
  screens (`session_unreachable`, `list failed`), chrome-only
  screens missing data anchors, and a ptylog echo-leak regression
  must all be refused; a real git fixture capture must pass.

## Validation gates (all must pass or no PNG is written)

1. **Window ownership** — the captured window's `kCGWindowOwnerPID`
   equals the Ghostty pid spawned for this capture.
2. **Child liveness/identity** — a descendant of that pid whose argv
   starts with the TUI binary path must be alive; if `ptylog.py`
   records an exit status first, the capture fails with
   `child exited early, status=N`.
3. **Alternate screen** — the recorded stream must be inside the
   alt-screen buffer at capture time (no post-exit shell pollution).
4. **Ready-state anchors** — every `anchors.json` substring for the
   surface must appear in the replayed screen text. Anchors are
   data-bearing fixture strings, so an error screen that renders
   only chrome (header/actions/hints) cannot pass.
5. **Populated-scenario errors** — `session_unreachable`,
   `list failed`, and `failed to load` on screen fail the capture
   even when anchors would otherwise match.
6. **Startup-error absence** — no `command not found`, shell
   diagnostics, missing-interpreter, or `No such file or directory`
   text may appear.
7. **Geometry** — `--cols`/`--rows` are asserted against the
   replayed grid; a mismatch fails the capture (the reviewer found
   unconstrained PTY geometry producing non-representative frames).
8. **Timeout** — `--settle` bounds the ready wait, `--timeout` the
   whole capture; expiry is a non-zero exit.

## Requirements

- macOS with Ghostty at `/Applications/Ghostty.app` (the committed
  profiles under `/tmp/ghostty-xdg{,-light}` pin `background`,
  `foreground`, and `window-width/height = 960×650`; recreate them
  from `../real-pixels/README.md` if absent).
- Python with `pyte` and `pyobjc-framework-Quartz`:

  ```sh
  python3 -m venv /tmp/tui-capture-venv
  /tmp/tui-capture-venv/bin/pip install pyte pyobjc-framework-Quartz
  CAP_PY=/tmp/tui-capture-venv/bin/python
  ```

- The PTY evidence fixtures used by `spikes/*-tui-drive.py` and the `drive.py` drivers still inside `spikes/*-tui/`
  (`spikes/socket-stub.py` snapshots, seeded plugin state dirs,
  `spikes/git-tui/stub`, `/tmp/gitv2-fixture`, …). `run-all.sh`
  documents the env each surface needs; see
  `../real-pixels/README.md` → *Fixtures* for the provisioning notes.

## Usage

```sh
CAP_PY=/tmp/tui-capture-venv/bin/python \
REPO=/path/to/hoxay-plugins \
  docs/verification/tui-visual-v2/tui-visual-v2-549/capture/run-all.sh            # all
  docs/verification/tui-visual-v2/tui-visual-v2-549/capture/run-all.sh git usage  # subset

# rejection tests
CAP_PY=... REPO=... docs/verification/tui-visual-v2/tui-visual-v2-549/capture/selftest.sh
```

## Known limits

- Captures show the initial console state only; interactive states
  remain covered by the PTY `.typescript` evidence.
- The ready-state check reads the recorded byte stream, not the
  window pixels — pixel-level verification is the independent
  reviewer's job, per the goal's no-self-judgement rule.
