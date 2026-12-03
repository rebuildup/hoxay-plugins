# hoxay-plugins

Independent, installable plugins for [herdr](https://github.com/herdrdev/herdr)
— the terminal workspace manager for AI coding agents. Each plugin adds
one capability herdr core doesn't cover, speaks one versioned contract,
and installs on its own:

```bash
herdr plugin install rebuildup/hoxay-plugins/plugins/<name>
```

## What you can do with them

![Plugin overview](docs/readme-assets/root/overview.svg)

*Model diagram — plugins grouped by the daily question they answer;
herdr remains the sole authority for execution state.*

Every plugin's README leads with its value, includes a labeled model
diagram, and links its contract (`docs/contracts/`) and spec
(`docs/specs/`). Captured CLI output and labeled fixture renders live
under `docs/readme-assets/<plugin>/` (sessions is the worked example).

## Plugins

| Plugin | Description |
| --- | --- |
| [inbox](plugins/inbox/) `rebuildup.inbox` | Organize agent panes — settle / snooze / restore without touching execution. |
| [conversations](plugins/conversations/) `rebuildup.conversations` | Searchable events from provider transcripts — never PTY scraping. |
| [usage](plugins/usage/) `rebuildup.usage` | Token/quota/cost sums over the conversations index, honestly labeled. |
| [controls](plugins/controls/) `rebuildup.controls` | Guarded agent.* operations with identity echo and stale-generation checks. |
| [handoff](plugins/handoff/) `rebuildup.handoff` | Transfer work between agents with recorded lineage and honest status. |
| [textgen](plugins/textgen/) `rebuildup.textgen` | Validated candidate text for six tasks — generated, never applied. |
| [mcp](plugins/mcp/) `rebuildup.mcp` | stdio MCP server exposing herdr sessions to outside agents. |
| [machines](plugins/machines/) `rebuildup.machines` | Read-only inventory and probe of saved remote machines. |
| [secrets](plugins/secrets/) `rebuildup.secrets` | Declared bindings resolve into env sinks — never persisted. |
| [git](plugins/git/) `rebuildup.git` | Repo status/diff/history for panes plus guarded forge operations. |
| [projects](plugins/projects/) `rebuildup.projects` | Repo grouping, settings, scripts, and honest run records. |
| [checkpoints](plugins/checkpoints/) `rebuildup.checkpoints` | Worktree snapshots as hidden git refs with safe restore. |
| [automations](plugins/automations/) `rebuildup.automations` | Agent runs fired by OS schedulers and herdr events — no daemon. |
| [artifacts](plugins/artifacts/) `rebuildup.artifacts` | Register, verify, and deliver references to generated files. |
| [sessions](plugins/sessions/) `rebuildup.sessions` | Durable ses_ identities with bindings and lineage across harnesses. |

## Invariants worth knowing

herdr remains the sole authority for PTYs, workspaces, tabs, panes,
agents, and worktrees — plugins own only feature-specific state and
operations, install/update/disable independently, and keep config +
durable state under herdr-provided plugin directories. Attention
signals are never hidden by organize state; stale identity is reported,
never applied; unsupported or missing data is never reported as
success.

## Development

```bash
mise install
bun install
bun run validate:fast
```

See [AGENTS.md](AGENTS.md) for the agent contract, delivery workflow,
and project-local skills. Design and research notes live under `docs/`.

## License

MIT — see [LICENSE](LICENSE).
