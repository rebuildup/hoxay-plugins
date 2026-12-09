# handoff

Move work between agents without losing context — as a recorded,
auditable transfer, not a copy-paste. `rebuildup.handoff` creates
versioned handoff records that bind a source pane/agent generation to
a payload of *references* (conversation sessions, checkpoints,
bounded excerpts, external specs) plus a transfer strategy, then
executes the handoff through herdr's API only and tracks an honest
status lifecycle.

- Plugin ID: `rebuildup.handoff` · contract
  `herdr-plugins.handoff/v1` (stable schema, v0.6.0)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/handoff`
  (pre-release until merged to the default branch: append `--ref release-0-13-0`)
- Runtime: committed prebuilt native binary (`bin/handoff`, Rust).
  Verified platform: macOS arm64.

## Record → strategy → execute → lifecycle

![Handoff lifecycle](../../docs/readme-assets/handoff/lifecycle.svg)

*Model diagram — payloads are references plus bounded excerpts, never
transcript copies; execute creates surfaces through the herdr socket
API and reports done/failed honestly.*

- **Record**: `create` binds source identity + payload refs +
  strategy; `--parent`/`--relationship` builds delegation lineage.
- **Strategies**: `native_resume` (preferred), `portable_context`
  (fallback), `checkpoint_ref`, `manual`. `provider_hint` stays an
  opaque label — Agent Router routing is never reimplemented
  (ADR-0017/0018).
- **Execute**: `workspace.create`/`tab.create` + `agent.start` +
  `agent.prompt` injection; `--cleanup-on-failure`; same-host or
  cross-machine `--remote` with portable bundle + `remote-probe`.
- **Lifecycle**: `pending → ready → delivered → done/failed/
  superseded` — tracked, never assumed.
- **Delegation**: `delegate` spawns a child record;
  `merge-back` delivers the child's result into the parent's existing
  pane.

## Try it

```bash
./bin/handoff create pane-1 --strategy native_resume \
  --conversation ses_… --note "continue the migration"
./bin/handoff execute ho-… --dry-run     # preview the plan
./bin/handoff execute ho-… --new-workspace --wait-ms 60000
./bin/handoff delegate ho-… --worktree
./bin/handoff merge-back ho-child-…
./bin/handoff status ho-… --remote
```

Full contract: `docs/contracts/continuation/handoff-v1.md` · spec
`docs/specs/continuation/handoff.md` · ADR-0017/0018/0020/0021.

## Boundaries

herdr remains sole authority for PTYs/panes/agents — this plugin
creates surfaces only through the socket API and never owns a PTY.
Stale identity (pane reuse, `agent_session`/`state_change_seq`
mismatch) is reported, never applied. No scheduled/triggered handoff:
automations own automation and may invoke this CLI (ADR-0021).

## Surfaces

- **Interactive TUI**: `rebuildup.handoff.open` — record browser with
  status filter, create composer, detail view (transfer identity,
  lineage, execution target, honest checks), `--dry-run` plan preview
  before every mutation.
