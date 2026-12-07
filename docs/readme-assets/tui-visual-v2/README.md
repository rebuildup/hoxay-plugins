# tui-visual/v2 — per-surface render comparison (#549)

Visual acceptance index for the `herdr-plugins.tui-visual/v2`
migration. Every interactive plugin console was migrated to the v2
four-band grammar defined in
[`docs/contracts/tui-visual-v2.md`](../../contracts/tui-visual-v2.md)
(context / scope / body / status bands, four-tier action model,
per-screen §3 wireframes, §2.6 theme contrast floors).

The convergence record — commit map, recorded deviations, gate and
performance status — is
[`docs/research/tui-visual-v2-convergence-549.md`](../../research/tui-visual-v2-convergence-549.md).

## What these images are

Each PNG is a faithful render of a recorded PTY screen capture
(`spikes/<name>-tui/evidence/*.txt`, produced by
`spikes/<name>-tui/drive.py` against fixture state and the
`spikes/socket-stub.py` herdr socket stub) via
[`render-tui.py`](../render-tui.py). They show **layout, bands, row
anatomy, badges, and hint placement** — the v2 grammar — but not
colors: the evidence dumps are text grids, so theme palette review
needs the real-pixel captures noted under
[Known gaps](#known-gaps).

`bg_rows` in each capture's metadata marks the row that carried the
terminal selection background at capture time.

## Surfaces

| Surface | Console (wide) | Narrow (~40–48 cols) | Full evidence |
| --- | --- | --- | --- |
| artifacts | [png](png/artifacts/console.png) | [png](png/artifacts/narrow.png) | [spikes/artifacts-tui/evidence](../../../spikes/artifacts-tui/evidence/) |
| automations | [png](png/automations/console.png) | [png](png/automations/narrow.png) | [spikes/automations-tui/evidence](../../../spikes/automations-tui/evidence/) |
| checkpoints | [png](png/checkpoints/console.png) | [png](png/checkpoints/narrow.png) | [spikes/checkpoints-tui/evidence](../../../spikes/checkpoints-tui/evidence/) |
| controls | [png](png/controls/console.png) | [png](png/controls/narrow.png) | [spikes/controls-tui/evidence](../../../spikes/controls-tui/evidence/) |
| conversations | [png](png/conversations/console.png) | [png](png/conversations/narrow.png) | [spikes/conversations-tui/evidence](../../../spikes/conversations-tui/evidence/) |
| git (repo) | [png](png/git/console.png) | [png](png/git/narrow.png) | [spikes/git-tui/evidence](../../../spikes/git-tui/evidence/) |
| git — in-body compare | [png](png/git/compare.png) | — | same as above (`main-05-compare.txt`) |
| git-forge | [png](png/git-forge/console.png) | [png](png/git-forge/narrow.png) | [spikes/git-forge-tui/evidence](../../../spikes/git-forge-tui/evidence/) |
| handoff | [png](png/handoff/console.png) | [png](png/handoff/narrow.png) | [spikes/handoff-tui/evidence](../../../spikes/handoff-tui/evidence/) |
| inbox | [png](png/inbox/console.png) | [png](png/inbox/narrow.png) | [spikes/inbox-tui/evidence](../../../spikes/inbox-tui/evidence/) |
| machines | [png](png/machines/console.png) | [png](png/machines/narrow.png) | [spikes/machines-tui/evidence](../../../spikes/machines-tui/evidence/) |
| mcp | [png](png/mcp/console.png) | [png](png/mcp/narrow.png) | [spikes/mcp-tui/evidence](../../../spikes/mcp-tui/evidence/) |
| projects | [png](png/projects/console.png) | [png](png/projects/narrow.png) | [spikes/projects-tui/evidence](../../../spikes/projects-tui/evidence/) |
| projects-scripts | [png](png/projects-scripts/console.png) | [png](png/projects-scripts/narrow.png) | [spikes/projects-scripts-tui/evidence](../../../spikes/projects-scripts-tui/evidence/) |
| secrets | [png](png/secrets/console.png) | [png](png/secrets/narrow.png) | [spikes/secrets-tui/evidence](../../../spikes/secrets-tui/evidence/) |
| textgen | [png](png/textgen/console.png) | [png](png/textgen/narrow.png) | [spikes/textgen-tui/evidence](../../../spikes/textgen-tui/evidence/) |
| usage | [png](png/usage/console.png) | [png](png/usage/narrow.png) | [spikes/usage-tui/evidence](../../../spikes/usage-tui/evidence/) |

`rebuildup.sessions` has no interactive TUI surface (CLI + hoxay GUI
only, per contract §3.16 / ADR-0040), so it is not listed.

Each evidence directory holds the full scenario set — selection,
filters, overlays/dialogs, mouse paths, and width sweeps (80/60/40
cols) — as `.txt` screen dumps plus raw `.typescript` ANSI captures.

## Review checklist (against tui-visual-v2)

- Four-band anatomy on every console: context strip, scope strip,
  body, status strip — no orphan hints or duplicate state encoding.
- Rows lead with content, not IDs; badges use the §2 vocabulary;
  selection is a full-width surface, not a `▌`-only cue.
- Actions follow the four-tier model (context chips → tier-2 `a`
  menu → canvas/detail → destructive confirms).
- Narrow captures show the documented degradation: chips shed
  rightmost-first, labels shorten, hit regions stay cell-measured.

## Known gaps

- **Colors are not in these renders.** §2.6 contrast floors and the
  light/dark themes need real-pixel verification; the git/inbox
  README pixel captures under `docs/readme-assets/{git,inbox}/`
  still depict the pre-v2 UI and must be re-captured during human
  acceptance.
- **Host-specific flake:** `tests/mcp-native.test.ts` reconnect test
  fails under load on the verification host (pre-existing, unrelated
  to v2 — see the convergence record's Gates section).
- Fixture data is synthetic (scratch repos/state under `/tmp`,
  socket-stub herdr responses); it exercises layout, not live
  backend content.
