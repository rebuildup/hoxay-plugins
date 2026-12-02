rebuildup.sessions

Harness/provider/execution-environment-independent **logical session
identity** — contract `herdr-plugins.session/v1`.

See [`docs/contracts/session-v1.md`](../../docs/contracts/session-v1.md),
the model spec [`docs/specs/session.md`](../../docs/specs/session.md),
and the decision record
[`docs/adr/0040-logical-session-identity.md`](../../docs/adr/0040-logical-session-identity.md)
(program #472, ticket #474).

## What it does

A Session (`ses_<ulid>`) is the durable logical identity for one unit
of agent work or conversation. It survives harness, provider, host,
and runtime changes. The layer owns **identity, bindings, lineage, and
migration records only** — no routing (Agent Router), no execution
(herdr/Rex/harnesses), no transcripts (conversations), no daemon.

- `create` mints a session; `--native NS=REF` attaches provider/
  harness native session bindings.
- `adopt` idempotently imports existing identities —
  `--from conversations|herdr|agent-router` helpers plus explicit
  `--native` refs — without rewriting source stores.
- `bind` attaches another native binding (continue on another
  harness/provider); `observe` appends execution observations;
  `transfer` records execution intent and can explicitly supersede a
  binding; `fork` mints a child with parent lineage; `close` is
  terminal.
- `continue-plan` returns resume instructions for a caller to
  execute — it never launches anything.
- `list` / `show` / `history` / `capability` are read-only.

## Invariants (enforced, not advisory)

- `(session_namespace, session_ref)` is unique across all sessions —
  a second active claim is refused `binding_conflict`.
- Every mutation on an existing session requires
  `--expected-revision N`; mismatch → `stale_revision`, nothing
  written. All mutations hold a single-writer lock + tmp+rename.
- `fork` never mutates the parent; `transfer` never moves bindings
  implicitly.
- Unsupported/unverifiable state is reported honestly (`unchecked`,
  structured errors) — never as success.

## State

`<state dir>/state.json`, schema `version: 1`, record cap 2000
(closed-first eviction, `dropped` reported on reads). Resolution:
`--state-dir` → `SESSION_STATE_DIR` → platform default
(`~/.local/state/hoxay/session`, `%LOCALAPPDATA%\hoxay\session` on
Windows). `HERDR_PLUGIN_STATE_DIR` is deliberately not honored — the
ledger must resolve identically for plugin-runtime (`plugin_call`)
and direct-CLI callers. No herdr installation is required; herdr
plugin packaging is one distribution channel.

## Install / invoke

```bash
herdr plugin install rebuildup/hoxay-plugins/plugins/sessions
# external clients: <plugin_root>/bin/sessions <command> [flags]
sessions capability
sessions create --native claude=<uuid> --objective-ref ticket://123
sessions adopt --from conversations --provider claude --session-id <uuid>
sessions show ses_01J…
```

Contract tests: `tests/sessions-native.test.ts` (fake state dir only —
no herdr session is touched).

## Migrating existing history (#475)

`scripts/session-migrate.ts` bulk-drives `adopt` over the Agent Router
task store (`~/.local/state/agent/tasks`) and the conversations index
— dry-run by default, `--apply` to execute, safe to re-run
(deduplicates). herdr `agent_session` values are adopted per session
with `adopt --from herdr`. Evidence:
`docs/research/session-adopt-migration-verification.md`.
