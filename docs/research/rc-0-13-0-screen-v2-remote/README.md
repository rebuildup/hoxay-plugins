# rc-0-13-0 TUI screen captures — Windows / WSL legs (tui-surfaces/v2)

Remote-machine counterparts of `../rc-0-13-0-screen-v2/` (macOS leg).
Live `herdr pane read` text captures of all 16 plugin TUI entrypoints
on the two remote platforms, taken against `release-0-13-0` payloads
after the tui-surfaces/v2 migration (#392 rollout incl. forge via
#463/PR #464 and the projects Windows payload fix #467/PR #468).

## Environments

| Leg | Host | Session | Isolation | Payload source |
|---|---|---|---|---|
| WSL2 | `device-wsl` (SSH, Ubuntu on WSL2 x86_64) | `rc298w` | `~/herdr-iso-rc298w` XDG/socket pins, headless `herdr --session rc298w server`; herdr 0.9.5 mise binary | `git clone --depth 1 -b release-0-13-0` → `~/hp-rc298` @ `4f6c6a0`; 14× `plugin link` |
| Windows | `device-windows` (SSH, Windows 11 x86_64) | `rcw` | `C:\Users\rebui\rcw` XDG/socket pins (reused from the previous RC round); herdr 0.9.5 | codeload tarball @ `4f6c6a0` → `C:\Users\rebui\hp-rc298`; manual `bin\<name>.exe → bin\<name>` shim copy per plugin (`plugin link` does not run `[[build]]`, ADR-0037/#373); 14× `plugin link` |

Both sessions are isolated from the users' live herdr sessions
(AGENTS.md §4). `device-lab-win` was unreachable (SSH timeout) and not
used.

## Files

`wsl/<surface>.txt`, `windows/<surface>.txt` — 16 surfaces each,
same surface set as the macOS leg: artifacts, automations, checkpoints,
controls, conversations, git, git-forge, handoff, inbox, machines, mcp,
projects, projects-scripts, secrets, textgen, usage.

All 32 captures show tui-surfaces/v2 consoles (header chips, section
rows, footer hints) with honest empty states where the fixture has no
data. Interaction proof: inbox `j` moved the row cursor and mcp keys
drove the UI on both platforms.

## Findings recorded during verification

- **Stale Windows payload (real defect, fixed)**: `projects.exe` had
  not been rebuilt after the #451 v2 migration — the #451 payload
  commit stored the windows artifact under a target-triple filename
  instead of the shim-consumed `projects.exe`. Caught because the
  projects panes rendered the v1 two-panel layout. Fixed by #467 /
  PR #468; panes re-verified on the corrected payload.
- **Freshness gate gap (follow-up #469)**: `check-binary-freshness.sh`
  only exercises the extensionless launcher, so on Linux CI it
  validates the linux payload only — `.exe` payloads are unverified.
- Windows pane `read` output needed `[Console]::OutputEncoding=UTF8`
  in the remote Power→herdr pipeline (Japanese-locale host mangles
  UTF-8 otherwise); captures here are normalized to UTF-8/LF.

## Notes

- Text captures evidence rendered console structure, not pixels —
  same caveat as the macOS leg and the reviewed JPEG set.
- The WSL leg ran on the committed linux payloads; the Windows leg on
  the committed `.exe` payloads (post-#468 for projects).
