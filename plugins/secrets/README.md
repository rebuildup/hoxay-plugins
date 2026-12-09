# secrets

Give agents the secrets they need — without ever seeing them in logs,
argv, or plugin state. `rebuildup.secrets` resolves declared bindings
to Infisical references and injects values into exactly two sinks:
a wrapped child's environment (`run`) and herdr surface-creation
`env` params (`inject`).

- Plugin ID: `rebuildup.secrets` · contract
  `herdr-plugins.secrets/v1` (Issue #160, ADR-0027)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/secrets`
- Runtime: committed prebuilt native binary (`bin/secrets`, Rust);
  macOS arm64 verified. Prereqs: official `infisical` CLI on PATH
  (authenticated by the user — the plugin stores no credentials),
  herdr ≥ 0.9.0 for `inject`.

## Bindings resolve to two sinks only

![Secrets resolution](../../docs/readme-assets/secrets/sinks.svg)

*Model diagram — declared `name → env → infisical:…` bindings; every
action names bindings explicitly and resolved values have exactly two
sinks.*

- `config.json` (under `HERDR_PLUGIN_CONFIG_DIR`) holds `bindings`:
  `name`, `env`, `ref` (`infisical:<env>:<path>:<secret>`). No
  wildcards, no ambient-env harvesting; `HERDR_*` env names rejected.
- `resolve` emits metadata only; `run --binding … -- cmd` injects
  into the child env; `inject --binding … --surface workspace|tab|pane`
  passes env names to herdr surface creation.
- Values are **never** persisted, logged, placed in argv, or emitted —
  enforced by a metadata-whitelisting view model (ADR-0027).

## Try it

```bash
./bin/secrets config --init          # starter config.json
./bin/secrets resolve --binding deepseek
./bin/secrets run --binding deepseek -- ./script/needs-key.sh
./bin/secrets inject --binding deepseek --surface pane --cwd /repo
```

## Surfaces

- **Interactive TUI**: `rebuildup.secrets.open` — binding list +
  detail, metadata-only resolve preview, confirm-gated `run`/`inject`
  (exact bindings + env names + target shown; Esc cancels). Non-TTY
  stdin degrades to a plain-text binding-metadata list.

Full contract: `docs/contracts/access/secrets-v1.md` · spec
`docs/specs/access/secrets.md`.
