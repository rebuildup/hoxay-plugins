# Real-pixel capture corpus — tui-visual-v2 corrective candidate (#549)

> **STATUS: SUPERSEDED — corpus invalidated by the #549 round-2
> independent review** ([comment](https://github.com/rebuildup/hoxay-plugins/issues/549#issuecomment-7502426709)).
>
> All 32 PNGs previously in this directory were captured by a runner
> script containing `export COLORFGBG=0;0` **unquoted**: the shell
> split it into `export COLORFGBG=0` plus a bogus `0` command, so
> every window showed a shell error instead of the TUI. The images
> under [`superseded/`](superseded/) are retained for audit only and
> MUST NOT be cited as visual evidence.
>
> A validated replacement toolkit now lives in
> [`../capture/`](../capture/) (`cap.py` + `ptylog.py` + `anchors.json`
> + `run-all.sh` + `selftest.sh`). It records the child PTY stream
> unbuffered, replays it through pyte, and refuses to write pixels
> unless window ownership, child liveness, alt-screen state,
> per-surface ready anchors, startup-error absence, and timeouts all
> pass. A fresh corpus will be generated from the final candidate SHA
> once the round-2 residual tickets land.

## What was wrong (round-1 method, for the record)

- Runner scripts exported `COLORFGBG=0;0` / `0;15` unquoted →
  `0: command not found` on every capture.
- No validation: captures were written after a fixed sleep regardless
  of what the window actually showed.
- The toolkit lived only in `/tmp` and was never committed.

## Replacement method (summary — see `../capture/README.md`)

- One dedicated Ghostty OS process per capture; window resolved by
  `kCGWindowOwnerPID`; geometry read back from the child PTY.
- TUI runs under `ptylog.py` (PTY passthrough + unbuffered
  typescript), not BSD `script` (whose log is block-buffered).
- Capture is rejected — non-zero exit, no PNG — on: missing
  process/window, dead or exited child, no alt-screen, missing
  ready-state anchors, startup-error text, or timeout.
- `selftest.sh` proves rejection of: early exit, startup-error text,
  wrong-state anchors, and missing fixture; plus a positive git
  fixture control.

## Provenance of the superseded set (historical)

- Captured 2026-12-08 on branch `592`, binaries `8eb067e` built from
  `35ab9dd`; Ghostty dark `#1e1e2e` / light `#fdfdfc`, 960×650 pt.
- The earlier corpus at
  [`../../tui-visual-v1-549/real-pixels/`](../../tui-visual-v1-549/real-pixels/)
  was produced by the pre-#592 method and is outside the scope of
  this invalidation; its validity is the reviewer's call, not ours.
