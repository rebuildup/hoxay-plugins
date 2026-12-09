# usage

See what your agents actually cost — in tokens, quota windows, and
honestly-labeled estimates. `rebuildup.usage` aggregates the
provider-reported usage events in the `rebuildup.conversations` index
and answers four questions: how many tokens, how much subscription
quota remains, what would list-price API cost be, and do quota and
measured usage even agree.

- Plugin ID: `rebuildup.usage` · contract `herdr-plugins.usage/v1`
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/usage`
- Runtime: committed prebuilt native binary (`bin/usage`, Rust).
  No Bun required. Verified platform: macOS arm64.
- Prereqs: herdr ≥ 0.9.0 + `rebuildup.conversations` installed and
  indexed. `usage`, `quota`, `divergence`, `cost` read indexed/local state — no live agent session needed.

## Four surfaces, each labeled for what it is

![Usage sources and surfaces](../../docs/readme-assets/usage/sources.svg)

*Model diagram — aggregation reads the conversations contract, never
state files; every figure carries an honesty label.*

- **`usage`** — sums `input`/`output`/`cache_read`/`cache_creation`/
  `thinking` tokens, deduplicated on `(session_key, event_id)`, with
  breakdowns by provider / model / host / project / session / pane
  and `--from`/`--to` windows.
- **`quota`** — subscription usage windows from provider quota
  endpoints (Claude OAuth/Keychain, Codex `auth.json`), cached 300s.
  Credentials are read in memory only — never logged, persisted,
  cached, or emitted (ADR-0014/0015). CLIProxyAPI-compatible hubs via
  `quotaHubs` config.
- **`cost`** — an *estimate* (`estimate: true` + disclaimer) from a
  LiteLLM rate table; `provider_reported_cost_usd` stays a separate
  field and unpriced models report `unpriced`, never a guess.
- **`divergence`** — places quota windows next to measured token sums
  and reports `different_units` / `quota_unavailable` / `no_data`.
  The two are never reconciled.

Missing or stale index coverage is counted separately — absent usage
is reported, never zero-fabricated.

## Try it

```bash
./bin/usage usage --from 2026-01-01 --provider claude
./bin/usage quota --provider codex
./bin/usage cost --since 7d
./bin/usage divergence --provider claude
```

Full contract: `docs/contracts/activity/usage-v1.md` · spec
`docs/specs/activity/usage.md` · ADR-0013/0014/0015/0016.

## Surfaces

- **Interactive TUI**: `rebuildup.usage.open` — read-only report
  browser (usage / quota / cost / divergence) with period and provider
  cycling; `f` refreshes sources only on explicit keypress; credential-
  shaped fields are redacted before display.
