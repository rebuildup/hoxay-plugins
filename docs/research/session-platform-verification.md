# sessions plugin: cross-platform install-path verification (#511)

Date: 2026-12-02. Scope: program #510 child #511 — prove the committed
`sessions` payloads install and run through the normal
`herdr plugin install` path on each declared platform, then declare
`platforms` honestly. Closes the platform half of the distribution
residual; the `.exe` freshness blind spot is #469 (fixed in the same
change via `scripts/check-binary-freshness-windows.sh` + a
`windows-latest` CI job).

## Method

Normal install path only — no source-tree invocation, no env
overrides:

```
herdr plugin install rebuildup/hoxay-plugins/plugins/sessions \
  --ref 6bce500e99ca8aa58f980cce8bd63e9e1f18a8bb -y
herdr plugin list --json   # -> plugin_root
<plugin_root>/bin/<cli> capability
```

`--ref` is the `release-0-13-0` head at verification time. Plugin
state/config landed under each machine's herdr plugin directories;
no existing plugins, sessions, or auth state were touched (install is
additive per plugin, per AGENTS.md §4).

## Results

| Machine | OS / arch | plugin_root binary | `capability` |
| --- | --- | --- | --- |
| local macOS (arm64) | macOS / aarch64 | `bin/sessions` → `sessions-aarch64-apple-darwin` | ok, `build.git_sha=3c75f9cd…`, contract `herdr-plugins.session/v1` |
| device-wsl (WSL2) | Linux / x86_64 | `bin/sessions` → `sessions-x86_64-unknown-linux-gnu` | ok, same provenance |
| device-windows | Windows / x86_64 | `bin/sessions.exe` (direct — POSIX launcher cannot exec under CreateProcessW) | ok, same provenance |

All three report `build.git_sha =
3c75f9cd399803249a8141cbbf042259db7760ee`, rustc 1.100.1 — binaries
built from the same source revision as the other native plugins.

## Findings

- `herdr plugin install` (0.9.5) does not hard-gate on manifest
  `platforms`; it installed and reported `platforms=["macos"]` on
  Linux/Windows. The manifest declaration is therefore a honesty /
  discovery contract, not an install blocker — which is exactly why
  the "declare only verified platforms" policy matters.
- Windows has no POSIX launcher path: callers must resolve
  `<plugin_root>/bin/sessions.exe` (Agent Router does this via
  `process.platform` — dotfiles#293). The sh launcher inside `bin/`
  is inert on Windows by design; `sessions.exe` is the real binary.
- Linux aarch64 has no committed payload (same as every other native
  plugin — payload set is darwin-arm64 / linux-x86_64 / windows-x86_64).
  `platforms=["linux"]` therefore means Linux x86_64 in practice,
  matching the sibling plugins' declaration and comment.

## Manifest change

`plugins/sessions/herdr-plugin.toml`: `platforms` now
`["linux", "macos", "windows"]` with the verified-platforms comment
updated to match the ADR-0037 policy used by inbox/handoff/controls.

## Freshness residual (#469)

`scripts/check-binary-freshness.sh` exercises only the payload for the
runner's platform (launcher dispatch), so `.exe` payloads could go
stale unnoticed (#467 shipped a ~2-week-stale `projects.exe`). Added
`scripts/check-binary-freshness-windows.sh` — same git_sha ancestry +
source-drift logic, iterates `plugins/*/bin/*.exe` and runs each
natively under git-bash — plus a `freshness-windows` job
(`windows-latest`) in `ci.yml`, gated to PR/push like the POSIX gate.
