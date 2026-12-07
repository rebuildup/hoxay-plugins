# Real-pixel capture corpus — tui-visual-v2 corrective candidate (#549/#592)

Genuine terminal pixels of the **post-correction** plugin TUIs, captured
for the #549 independent-review corrective requirements (contract
[`docs/contracts/tui-visual-v2.md`](../../../contracts/tui-visual-v2.md)).
Each PNG is a `screencapture -l<windowid>` of a real
[Ghostty](https://ghostty.org) window running the committed plugin
payload binary — window chrome, font rasterization, and the actual
light/dark palettes are real, unlike the headless renders under
`docs/readme-assets/tui-visual-v2/`.

## Provenance

- **Capture date:** 2026-12-08
- **Binaries:** `plugins/*/bin/*-aarch64-apple-darwin` payloads committed
  at `8eb067e` on branch `592`, built from source `35ab9dd` (the `530`
  integration head `3fc2a34` plus the #592 `wrap_text` line-start
  hard-split fix). Same binaries as the PTY evidence in
  `spikes/*-tui/evidence/`.
- **Terminal:** Ghostty 1.4.x, font size 13 (default), one dedicated
  OS process per capture via
  `open --env XDG_CONFIG_HOME=<profile> -na Ghostty.app --args -e <runner>`.
  Window resized to 960×650 pt (≈120 cols) via System Events;
  `screencapture -x -o -l<windowid>`; instance terminated afterwards.
  Window identity is resolved by `kCGWindowOwnerPID`, so the user's own
  Ghostty windows are never touched.
- **Theme proof:** two Ghostty profiles — dark `background = #1e1e2e`
  and light `background = #fdfdfc` — with `COLORFGBG=0;0` / `0;15`
  exported into the TUI process so `Theme::for_env` resolves dark/light
  deterministically (theme selection is env-driven, not queried).
  Dominant-pixel check: dark captures ≈ `#1e1e2e`, light ≈ `#fdfdfc`.
- **Fixtures:** identical to the PTY evidence — `spikes/socket-stub.py`
  herdr snapshots (`/tmp/*-tui549`, `/tmp/herdr-iso-tui549`,
  `/tmp/*-tui-xdg`), seeded plugin state dirs (`/tmp/*-tui-state`,
  `/tmp/*-tui-config`), `spikes/git-tui/gh-stub` canned `gh` JSON,
  `/tmp/gitv2-fixture` git repo (staged `src/extra.rs` + modified
  `src/main.rs` on `init`). `mcp` reads the developer's real MCP
  config (no fixture exists; same as the PTY evidence).
- **Geometry:** 1920×1300 px PNG (960×650 pt @2x Retina), ≈120 cols.

## Contents

`<surface>-dark.png` / `<surface>-light.png` for all 16 interactive
surfaces: artifacts, automations, checkpoints, controls, conversations,
git, git-forge, handoff, inbox, machines, mcp, projects,
projects-scripts, secrets, textgen, usage.

Each capture shows the surface's initial console state — context band,
rows with badges/metadata, selection surface on the focused row, and
the single footer hint strip — in both themes.

## Method notes / limits

- Toolkit: `/tmp/tui-capture/cap.py` + `run-all.sh` + `retry.sh`
  (not committed; this README plus the commands below is sufficient to
  reproduce). Runner scripts pin the same env the `drive.py` drivers
  use (`HERDR_SOCKET_PATH`, `HERDR_SESSION`, `HERDR_PLUGIN_STATE_DIR`,
  `HERDR_PLUGIN_CONFIG_DIR`, `HERDR_USAGE_CONVERSATIONS_*`,
  `HERDR_BIN_PATH`, `XDG_*`).
- Captures show initial state only; interactive states (dialogs,
  pagers, mouse paths) are covered by the PTY `.typescript` evidence,
  not by pixels.
- macOS/Ghostty only; Linux/Windows rendering remains covered by the
  PTY transcript suite.
- The pre-correction real-pixel corpus remains at
  [`../tui-visual-v1-549/real-pixels/`](../tui-visual-v1-549/real-pixels/)
  for old/new comparison.
