# textgen

Generate candidate text for six agent tasks — titles, branch names,
commit messages, PR content, review guides, next prompts — and let the
caller decide what to do with it. `rebuildup.textgen` never runs git
or forge operations and never applies results: generation and
application stay separated.

- Plugin ID: `rebuildup.textgen` · contract
  `herdr-plugins.textgen/v1` (stable, v0.6.0)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/textgen`
- Runtime: committed prebuilt native binary (`bin/textgen`, Rust);
  herdr ≥ 0.9.0. The `agent` path needs a herdr agent kind installed;
  the `api` path is opt-in via config.

## Two execution paths, one validated contract

![Textgen paths](../../docs/readme-assets/textgen/generate.svg)

*Model diagram — six tasks over `agent` (a dedicated herdr pane runs
the provider — visible, interruptible, herdr owns the PTY) or `api`
(opt-in HTTPS, strict credential boundary). Input is a per-task JSON
allowlist; output is validated before return.*

- **agent** (default): `agent.start` → prompt → read → cleanup in a
  dedicated pane. Quota guard can probe `rebuildup.usage` first and
  blocks at `maxUsedPercent` (absent usage plugin degrades to a
  warning, never a hard dependency).
- **api**: opt-in OpenAI/Anthropic/compatible endpoints; keys come
  from env vars or `<config>/keys/<id>.key` — never logged or
  persisted (ADR-0018).
- Input: strict per-task JSON allowlist + credential-pattern guard.
  Output: validated (empty/length/control-char/fence checks).
- Git tasks (`branch_name`, `commit_message`, `pr_content`) collect
  read-only context via `rebuildup.git` (`--git-pane`): diffs, commit
  lists, PR state, convention files. `--input` fields override.

## Guards worth knowing

- `review_guide` requires `--allow-expensive` (or
  `guards.expensiveTaskOptIn`) — it runs a multi-step read-only
  investigation.
- `watch-next-prompt` watches a pane and emits JSONL
  `next_prompt.triggered|generated|error` events + pane metadata
  `textgen_next_prompt` when a turn finishes; composer insertion is
  the caller's job.

## Try it

```bash
./bin/textgen generate --task commit_message --provider agent:claude \
  --git-pane w1:p1
./bin/textgen generate --task thread_title --provider api:openai \
  --input payload.json --raw
./bin/textgen watch-next-prompt --pane w1:p2 --once
```

Results are not retained (contract persists nothing) — the TUI states
this plainly and has no apply/adopt action by design.

Full contract: `docs/contracts/generation/textgen-v1.md` · spec
`docs/specs/generation/textgen.md`.

## Surfaces

- **Interactive TUI**: `rebuildup.textgen.open` — task picker →
  contract input fields (`@/path` for long values) → optional
  provider/model + `--git-pane` context preview → confirm → generate.
  `review_guide` asks per-run opt-in; provider problems render their
  real error kind, never a fabricated success.
