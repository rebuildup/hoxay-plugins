# controls

Drive herdr agents from scripts and other plugins — safely. 
`rebuildup.controls` is the thin, stateless wrapper over herdr's
`agent.*` socket API: send prompts, run provider slash commands, wait
for states, interrupt, read scrollback, rename, and launch agents
with per-provider options — all behind generation guards that refuse
to act on a stale agent.

- Plugin ID: `rebuildup.controls` · contract
  `herdr-plugins.controls/v1`
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/controls`
- Runtime: committed prebuilt native binary (`bin/controls`, Rust).
  Prereqs: herdr ≥ 0.9.0 + reachable session (all commands except
  `capability`).

## One path: resolve → guard → agent.*

![Controls guard pipeline](../../docs/readme-assets/controls/guards.svg)

*Model diagram — every operation resolves the target through
`agent.get`, echoes full identity, and applies optional
`--expect-pane`/`--expect-state-seq`/`--expect-agent-session` guards
that abort `stale_generation` before any mutation.*

- `send` — `agent.prompt`; a `blocked` agent fails
  `requires_interactive_input` and the prompt is **never sent**.
- `command` — provider slash-command passthrough (literal text;
  fragile by nature, support is per-provider in `capability`).
- `wait` / `interrupt` / `read` / `rename` — `agent.wait`,
  PTY-level `send_keys`, bounded scrollback, `agent.rename`.
  Interrupt/read are labeled PTY fallbacks: herdr has no structured
  dialog or interrupt API (ADR-0019).
- `start` — launch-time controls: `--model`, `--reasoning`,
  `--permission-mode`, `--resume`/`--resume-from`, repeatable
  `--arg` (privilege-flag denylist; `--unsafe-args` opt-out).
  Unsupported provider/option pairs fail
  `unsupported_launch_option`.
- `capability` — offline discovery of providers, operations, and
  launch support; structured dialogs report `unsupported`.

## Try it

```bash
./bin/controls send pane-1 "continue" --wait-until idle --timeout-ms 60000
./bin/controls command pane-1 /compact
./bin/controls interrupt pane-1 --key ctrl+c
./bin/controls start pane-2 --agent claude --model sonnet \
  --permission-mode supervised --wait
```

Output is one JSON document on stdout; errors are
`{contract, ok:false, error:{code,message}}` on stderr.

Full contract: `docs/contracts/integrity/controls-v1.md` · spec
`docs/specs/integrity/controls.md`.

## Surfaces

- **Interactive TUI**: `rebuildup.controls.open` — an agent browser
  exposing only plugin-contract capabilities (launch args, wait-until,
  PTY interrupt, scrollback, generation guards). Open is read-only;
  every mutation is confirm-gated and revalidates the pinned
  generation signals.
