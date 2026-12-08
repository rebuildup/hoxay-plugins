# Validated real-pixel capture toolkit (#596)

Tooling that produced the `../real-pixels/` corpus for the #549
round-2 corrective requirements. Unlike the round-1 toolkit (which
lived only in `/tmp` and shipped runner scripts with an unquoted
`COLORFGBG=0;0` that killed every capture at a shell error), this
toolkit is committed, validates every capture before writing pixels,
and ships rejection tests for the failure modes the reviewer found.

## Files

- `cap.py` — single-capture tool. Launches one dedicated Ghostty
  process per capture, `exec`s `ptylog.py` so the TUI runs under a
  PTY whose output is teed unbuffered to a typescript, replays it
  through pyte, and only then writes the PNG.
- `ptylog.py` — stdlib-only PTY passthrough/logger: forwards stdio,
  tees output bytes to the typescript immediately, propagates
  winsize (incl. SIGWINCH), and records the child exit status.
  Replaces BSD `script`, whose typescript is block-buffered and
  unusable for live validation.
- `run-all.sh` — batch driver for all 16 surfaces × dark/light.
  Writes `<name>-<theme>.png` plus a `<name>-<theme>.capture.json`
  provenance sidecar (grid size, anchors, pids, typescript path).
- `anchors.json` — per-surface ready-state anchors (substrings that
  must appear in the replayed screen) and extra forbidden patterns.
- `selftest.sh` — rejection tests: early exit, startup-error text,
  wrong-state anchors, and missing fixture must all be refused, and
  a real git fixture capture must pass.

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
   surface must appear in the replayed screen text (this is also the
   fixture-specific state proof, e.g. `gitv2-fixture`,
   `all time · 2 providers reporting`).
5. **Startup-error absence** — no `command not found`, shell
   diagnostics, missing-interpreter, or `No such file or directory`
   text may appear.
6. **Timeout** — `--settle` bounds the ready wait, `--timeout` the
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

- The PTY evidence fixtures used by `spikes/*-tui/drive.py`
  (`spikes/socket-stub.py` snapshots, seeded plugin state dirs,
  `spikes/git-tui/gh-stub`, `/tmp/gitv2-fixture`, …). `run-all.sh`
  documents the env each surface needs; see
  `../real-pixels/README.md` → *Fixtures* for the provisioning notes.

## Usage

```sh
CAP_PY=/tmp/tui-capture-venv/bin/python \
REPO=/path/to/hoxay-plugins \
  docs/research/tui-visual-v2-549/capture/run-all.sh            # all
  docs/research/tui-visual-v2-549/capture/run-all.sh git usage  # subset

# rejection tests
CAP_PY=... REPO=... docs/research/tui-visual-v2-549/capture/selftest.sh
```

## Known limits

- Captures show the initial console state only; interactive states
  remain covered by the PTY `.typescript` evidence.
- The ready-state check reads the recorded byte stream, not the
  window pixels — pixel-level verification is the independent
  reviewer's job, per the goal's no-self-judgement rule.
