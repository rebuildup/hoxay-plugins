# automations

Run agents on a schedule or on herdr events — without a daemon.
`rebuildup.automations` holds no clock: external schedulers and herdr
event hooks call in, and every fire goes through one idempotent,
honestly-reported path.

- Plugin ID: `rebuildup.automations` · contract
  `herdr-plugins.automations/v1` (stable; ADR-0022/0023/0026)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/automations`
  (pre-release until merged to the default branch: append `--ref release-0-7-0`)
- Runtime: committed prebuilt native binary (`bin/automations`, Rust);
  macOS arm64 verified.

## Try it

```bash
<plugin_root>/bin/automations list
<plugin_root>/bin/automations schedule status   # launchd/systemd/schtasks state
<plugin_root>/bin/automations runs              # run records
```

## No daemon — clocks and hooks call in

![Automations fire path](../../docs/readme-assets/automations/fire.svg)

*Model diagram — `schedule install` adapts to launchd/systemd/
schtasks; `[[events]]` hooks only record marks; `tick`/`watch` drain
them; delivery is `agent.prompt`/`agent.start` with `[automations]`
provenance.*

- **Schedules**: `interval`, `fixed_time` (HH:MM + weekdays + IANA
  tz), `once`, `event`. `webhook` is schema-reserved →
  `unsupported_schedule` permanently (herdr has no inbound HTTP —
  ADR-0026 upstream gap).
- **Event schedules**: `on` + `filter` over 22 hook-eligible event
  names; `debounce_ms` collapses bursts, `cooldown_ms`/`max_fires`
  decline into honest `skipped` runs. Events herdr never delivers
  never fire.
- **Firing**: idempotent per occurrence (`--scheduled-for` key),
  misfire `skip|run_once`, enabled-window aware — missed occurrences
  are *derived* as `missed` at read time, never reported as run.
- **Delivery**: `agent.prompt` to a pane or `agent.start` launch;
  run records + honest `driver.state`. `reconcile` materializes
  missed runs.
- **State**: session-namespaced under `HERDR_PLUGIN_STATE_DIR`,
  single-writer lock + atomic rename (ADR-0001).

## Surfaces

- **Interactive TUI**: `rebuildup.automations.open` — task list,
  guided create/edit (webhook renders disabled), per-task runs,
  driver diagnostics with explicit `tick`/`schedule status|install|
  uninstall`/`watch` keys. Opening is read-only; mutations
  confirm-gated and re-validate via `get`. GUI-less operation works:
  every CLI call carries the resolved `--socket`.

Full contract: `docs/contracts/generation/automations-v1.md` · spec
`docs/specs/generation/automations.md`.
