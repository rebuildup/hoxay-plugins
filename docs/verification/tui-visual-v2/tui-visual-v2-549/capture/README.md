# Validated real-pixel capture toolkit (#596, hardened #549 R3-01, #619)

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
  With `--cols`/`--rows`, cap.py first resizes the real Ghostty
  window until the OUTER PTY winsize equals the requested grid,
  then asserts outer == child == requested — the screenshot shows
  an honestly resized viewport, not a pinned child inside a large
  window (#549 R4). `--send`/`--send-wait`/`--send-anchor` inject
  keystrokes through the ptylog fifo after the ready-state anchors
  pass and require data-bearing final-state anchors before any
  pixel is written (populated-scenario captures).
- `ptylog.py` — stdlib-only PTY passthrough/logger: forwards stdio,
  tees output bytes to the typescript immediately, propagates
  winsize (incl. SIGWINCH) or pins `PTYLOG_ROWS`/`PTYLOG_COLS`,
  forwards `PTYLOG_INJECT` fifo bytes into the child PTY input
  (the keystroke channel — TIOCSTI is denied on the child tty),
  records the child exit status, and starts both PTYs with
  ECHO|ICANON cleared so SGR mouse reports can never echo back as
  painted control fragments.
- `seed.sh` — provisions the committed `fixtures/` tree into `/tmp`
  and starts any missing socket-stub servers, so `run-all.sh` is
  reproducible from a clean machine state (#619: fixtures are
  committed and digest-bound, not ephemeral `/tmp` state).
- `run-all.sh` — batch driver for all surfaces × dark/light ×
  wide grid (+ a constrained split-width capture for the
  master/detail surfaces, + populated-scenario captures for
  git-forge PR list/detail and projects-scripts list/detail).
  Writes `<name>-<theme>[-split].png` plus a
  `<name>-<theme>[-split].capture.json` provenance sidecar (grid
  size, anchors, outer winsize, pids, typescript path, injected
  sends). Session-pinned surfaces get an isolated
  `XDG_CONFIG_HOME`.
- `anchors.json` — per-surface ready-state anchors. Anchors are
  **data-bearing** (fixture item names, counts, provider rows) and
  must never be chrome-only strings; `fixture` lists the paths whose
  contents the anchors depend on, `realpixels`/`split` pin the grids,
  `xdg_config_home` marks surfaces that need config isolation.
- `manifest.py` — writes `manifest.json` next to the real-pixels
  corpus and the `docs/readme-assets/tui-visual-v2/` index, binding
  every asset to scenario + frame + grid + fixture digest + source
  SHA (`source_sha` = executed payload's `build.git_sha`, distinct
  from `generated_at_commit` = evidence HEAD) + payload SHA +
  image sha256 + per-entry `binary` provenance and `source_drift`.
  `--validate [REPO]` re-checks committed manifests offline
  (missing/stale/duplicate/unexpected assets fail non-zero);
  `--validate --assets-only <manifest>` checks a single manifest
  against its sibling assets.
- `selftest.sh` — rejection tests: early exit, startup-error text,
  wrong-state anchors, missing fixture, populated-scenario error
  screens (`session_unreachable`, `list failed`), chrome-only
  screens missing data anchors, a ptylog echo-leak regression,
  the inject-fifo keystroke channel, `--send` without
  `--send-anchor`, and manifest tamper rejection must all be
  refused; a real git fixture capture must pass.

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

- The PTY evidence fixtures are committed under `fixtures/` and
  provisioned by `seed.sh` (run automatically by `run-all.sh`);
  `spikes/git-tui/stub` serves the forge fixture data and
  `spikes/socket-stub.py` serves the herdr snapshots. `run-all.sh`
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

- Wide/split captures show the initial console state; populated
  scenario states (forge PR list/detail, script list/detail) are
  covered by the `--send` captures, and deeper interactive flows
  remain covered by the PTY `.typescript` evidence.
- The ready-state check reads the recorded byte stream, not the
  window pixels — pixel-level verification is the independent
  reviewer's job, per the goal's no-self-judgement rule.
