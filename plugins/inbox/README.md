# inbox

Keep the agent-pane list focused on what needs you — without closing,
stopping, or losing anything. `rebuildup.inbox` is the work-inbox
organize layer for herdr panes: settle, snooze, archive, pin, order,
and restore are **user-side UI state** that never touches agent
execution.

- Plugin ID: `rebuildup.inbox` · contract `herdr-plugins.inbox/v1`
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/inbox`
- Runtime: committed prebuilt native binary (`bin/inbox`, Rust,
  macOS arm64 verified). No Bun required.

## What organizing actually does

![Organizing agent panes](../../docs/readme-assets/inbox/organize.svg)

*Model diagram — organize marks hide panes from the inbox view only.
Attention states such as `blocked` are never hidden, and every mark
has a contract-defined wake condition.*

- `settle` hides a pane until its `state_change_seq` advances or its
  agent session identity changes — it resurfaces exactly when the
  agent makes progress again.
- `snooze` hides a pane until `--until` (ISO-8601 or `+30m`/`+2h`/`+1d`),
  waking early on the same generation signals.
- `archive` files a pane away — it never closes the pane, stops the
  agent, or touches the PTY.
- `pin` floats a pane to the top; `order` sets manual rank
  (`--first`/`--last`/`--before`/`--after`).
- `restore` returns a pane and clears all organize state.
- `link`/`unlink`/`links` manage declared PR/Issue references per
  pane; `watch-pr` (opt-in) polls them through `rebuildup.git` and
  restores attention on merge/close, failing checks, conflicts, or
  new review comments.

## Try it

```bash
./bin/inbox list --attention --organize settled
./bin/inbox settle <pane_id>
./bin/inbox snooze <pane_id> --until +2h
./bin/inbox archive <pane_id> && ./bin/inbox restore <pane_id>
```

Full command reference: `docs/contracts/inbox-v1.md`,
`docs/specs/inbox.md`.

## See it running

Terminal transcript illustration of the organize actions menu —
settle, snooze, restore, archive, pin/order — re-rendered from the
recorded PTY session (`spikes/inbox-tui` via
`docs/readme-assets/render-tui.py`), not a pixel screenshot:

![inbox TUI — actions menu](../../docs/readme-assets/inbox/tui-actions.png)

*Every menu action is confirm-gated in the TUI and revalidates agent
generation before writing organize state.*

## Surfaces

- **Interactive TUI**: `rebuildup.inbox.open` opens an inbox browser
  (filters, pin/order/archive, link management, transition log,
  explicit `reconcile`) as a herdr tab. Opening is read-only; every
  mutation is confirm-gated and revalidates agent generation first.
- **hoxay**: the sidebar consumes `list` (the `herdr-plugins.inbox/v1`
  JSON contract) for organize badges and ordering.

## State and guarantees

Organize state lives only under herdr's plugin state dir,
namespaced per session (hostname + socket path) so it never leaks
across sessions or hosts. `transitions` exposes an append-only
organize log that `rebuildup.projects` drains for `runOnSettle` /
`stopOnSettle` triggers. Schema-v2 state written by the previous
TypeScript implementation carries over unchanged.
