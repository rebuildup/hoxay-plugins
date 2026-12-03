# hoxay-plugins

Hoxay Plugins — independent, installable plugins for [herdr](https://github.com/herdrdev/herdr)
— the terminal workspace manager for AI coding agents.

Each plugin in `plugins/` is distributed on its own through the official
herdr plugin installer:

```bash
herdr plugin install rebuildup/hoxay-plugins/plugins/<name>
```

Plugins share capabilities that herdr core and existing plugins do not
provide, and stay usable from the herdr TUI, the CLI, AI agents, and external
clients through one versioned contract.

## Plugins

| Plugin | ID | Description |
| --- | --- | --- |
| [inbox](plugins/inbox/) | `rebuildup.inbox` | Work inbox for agent panes: settle / snooze / restore with persistent user-side organize state, structured CLI, and TUI/CLI parity. |
| [conversations](plugins/conversations/) | `rebuildup.conversations` | Provider transcript indexer: normalizes claude/codex/opencode session transcripts into structured conversation events (turn/user/assistant/tool/usage) — never PTY scraping. |
| [usage](plugins/usage/) | `rebuildup.usage` | Token usage aggregation over the conversations index: per provider/model/host/project/session/pane totals with honest missing-data reporting. |
| [controls](plugins/controls/) | `rebuildup.controls` | Agent operation core over the herdr `agent.*` API: send / command / wait / interrupt / read / rename / start with identity echo, stale-generation guards, and per-provider launch tables (`herdr-plugins.controls/v1`). |
| [handoff](plugins/handoff/) | `rebuildup.handoff` | Handoff/delegation records + execution: source pane/agent identity + reference payload + `native_resume`/`portable_context` strategies, cross-machine `--remote`, delegation lineage (`delegate`/`merge-back`, worktree targets) with honest status lifecycle (`herdr-plugins.handoff/v1` stable, #6 T1–T4). |
| [textgen](plugins/textgen/) | `rebuildup.textgen` | Text generation (`herdr-plugins.textgen/v1`): six tasks over dedicated agent panes or opt-in API generators, with strict input/output boundaries. Generation only — execution stays with the caller. |
| [mcp](plugins/mcp/) | `rebuildup.mcp` | Outside-agent MCP surface (`herdr-plugins.mcp/v1`, draft): local stdio MCP server exposing herdr sessions + plugin contracts with read-only/supervised/full access levels; remote HTTP/OAuth is upstream gap herdrdev/herdr#6199 (#30 T1). |
| [machines](plugins/machines/) | `rebuildup.machines` | Remote machines inventory (`herdr-plugins.machines/v1`, draft): read-only `list`/`probe`/`capability` over herdr saved machines — reachability, remote version/protocol, plugin surface via the `SavedSshApiBridge` path. Lifecycle stays with `herdr machine`; no credentials (ADR-0028, #161). |
| [secrets](plugins/secrets/) | `rebuildup.secrets` | Secret reference resolution and env injection (`herdr-plugins.secrets/v1`): Infisical-only declared bindings resolved per invocation into child-process env (`run`) or surface-create `env` params (`inject`) — values never persisted, logged, or emitted (ADR-0027). |
| [git](plugins/git/) | `rebuildup.git` | Git status/diff/history for agent panes plus the forge surface (PR/issue read, mutation, merge) under versioned contracts. |
| [projects](plugins/projects/) | `rebuildup.projects` | Project registry: multi-repo grouping, pin/archive, settings overrides, project-defined scripts, and settle/worktree triggers (`herdr-plugins.projects/v1`). |
| [checkpoints](plugins/checkpoints/) | `rebuildup.checkpoints` | Worktree checkpoints as hidden git refs: capture, list, diff, plan, safe restore, groups, retention GC. |
| [automations](plugins/automations/) | `rebuildup.automations` | Scheduled and triggered agent runs fired by OS schedulers or an opt-in watch process, plus event schedules via herdr lifecycle hooks (`herdr-plugins.automations/v1`). |
| [artifacts](plugins/artifacts/) | `rebuildup.artifacts` | Artifact registry: registers, validates, indexes, and delivers references to generated files under `herdr-plugins.artifacts/v1`. |
| [sessions](plugins/sessions/) | `rebuildup.sessions` | Logical session identity (`herdr-plugins.session/v1`): durable `ses_` ids with native bindings, execution observations, fork/transfer lineage — harness/provider/host independent, CLI + file state only. |

## Development

```bash
mise install
bun install
bun run validate:fast
```

See [AGENTS.md](AGENTS.md) for the agent contract, delivery workflow, and
project-local skills. Design and research notes live under `docs/`.

## License

MIT — see [LICENSE](LICENSE).
