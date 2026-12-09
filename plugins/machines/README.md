# machines

Know your remote fleet before you delegate to it.
`rebuildup.machines` answers "which saved machines exist, are they
reachable, what herdr version/protocol do they run, and do they
expose a plugin surface" through one versioned, read-only contract —
so hoxay, the MCP server, and automations never re-implement probe
logic.

- Plugin ID: `rebuildup.machines` · contract
  `herdr-plugins.machines/v1` (draft; ADR-0028)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/machines`
- Runtime: committed prebuilt native binary (`bin/machines`, Rust);
  macOS arm64 verified. Prereqs: herdr ≥ 0.9.0, `herdr` CLI on PATH.

## List is cached, probe is live and honest

![Machines probe](../../docs/readme-assets/machines/probe.svg)

*Model diagram — `list` merges herdr's saved machines with last-known
probe metadata and never probes; `probe` runs fresh `herdr` spawns
with ambient context stripped and reports unsupported surfaces
honestly.*

- `list` — `herdr machine list --json` + cached `last_probe`
  (`null` when never probed).
- `probe <id|label>` / `--all` — per call: remote `api snapshot`
  (reachability, `version`, `protocol`) then remote `plugin list`.
  Disabled machines report `disabled` with **no SSH attempt**;
  remotes without `plugin.list` report `unsupported`, not failure.
- Transport: fresh `herdr` CLI spawn, 45s timeout, ambient `HERDR_*`
  stripped (ADR-0020 `SavedSshApiBridge` path); explicit
  `--socket`/`--session` flags re-inject as env for the **local**
  instance.

## Deliberately out of scope

No machine lifecycle (add/remove/enable stays with `herdr machine`),
no credentials (SSH auth is OpenSSH-owned; target strings go to argv
only). Probe metadata caches under `HERDR_PLUGIN_STATE_DIR`.

## Try it

```bash
./bin/machines list
./bin/machines probe build-server
./bin/machines probe --all
```

## Surfaces

- **Interactive TUI**: `rebuildup.machines.open` — read-only machine
  browser (list + per-machine detail, `p`robe selected/`a`ll on a
  worker thread with cooperative cancel). No mutating affordances.

Full contract: `docs/contracts/access/machines-v1.md` · spec
`docs/specs/access/machines.md` · ADR-0020/0028.
