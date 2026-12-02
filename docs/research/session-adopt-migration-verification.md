# Verification evidence — session-v1 adopt/import migration (Issue #475)

Verification that the three existing identity stores migrate into
logical Sessions (`ses_<ulid>`, contract `herdr-plugins.session/v1`,
ADR-0040) **idempotently, without rewriting any source data**.

Environment: macOS arm64, Bun 1.4.4, `sessions` debug build from this
branch (`cargo build -p sessions`), real user stores read-only:

- Agent Router task store: `~/.local/state/agent/tasks/*.json`
  (dotfiles `script/agent/task.ts`, `AGENT_STATE_DIR`/`XDG_STATE_HOME`
  resolution mirrored).
- conversations index: `~/.local/state/herdr/plugins/
  rebuildup.conversations/state.json`.
- herdr `agent_session`: adopted against the **isolated** socket path
  convention only (`scripts/herdr-isolated.sh verify475
  --print-env`); the plugin performs no herdr RPC for adopt — the
  session key is `hostname + canonical socket path` resolved purely
  from `--socket`/`--session`/env (same convention as inbox).

## Code change in this ticket

`adopt --from herdr` kind mapping fix: herdr's
`AgentSessionRefKind` (`src/agent_resume.rs`) emits exactly `id` and
`path`; the v1 mapping only recognized synthetic kinds
(`session|session_id|sessionid|conversation|thread`), so real
`agent_session{kind:"id"}` values would have been recorded as
`harness_session` instead of `provider_session`. `id`/`path` now map
to `provider_session` (contract `session-v1.md` enumeration updated —
additive clarification, contract stays v1). Covered by
`tests/sessions-native.test.ts` "adopt --from herdr maps
agent_session kinds id/path to provider_session".

## Migration driver

`scripts/session-migrate.ts` — read-only-on-sources bulk adopt driver.
Default is dry-run (prints the exact `sessions adopt` commands);
`--apply` executes them. Unreadable/incomplete source records are
skipped and reported on stderr, never fabricated.

## Evidence

### Agent Router → sessions (real store, 232 task records)

```
$ bun scripts/session-migrate.ts            # dry-run
skipped 3 unreadable/incomplete record(s): gen-test-*.json (descriptor lacks route/model)
planned: 230 adopt(s)

$ bun scripts/session-migrate.ts --apply --state-dir $SD
applied: 230 adopt(s), ok=230 deduplicated=0 failed=0
```

- Attempt identity recorded opaquely as the canonical fencing key
  `route#model##taskId` (empty machine segment, dotfiles
  `taskAttemptKey`), e.g.
  `omp.kilo#nvidia/nemotron-3-ultra-550b-a55b:free##0d8db442-…`.
- `runtime` taken from attempt records (`herdr`/`rex`; absent =
  `herdr` per ADR-0021); 10 rex-runtime tasks verified
  (`surface.kind="agent_router"`, `intent="observe"`,
  `external_refs` = `agent_router_task` + `agent_router_attempt`).
- `route` recorded as `harness.provider` string (e.g. `omp.kilo`).

### Idempotent re-run (no duplicate sessions, no lost history)

```
$ bun scripts/session-migrate.ts --apply --state-dir $SD   # second run
applied: 230 adopt(s), ok=230 deduplicated=230 failed=0
$ sessions list --state-dir $SD → total: 230
```

### conversations index → sessions (real entry)

`claude:f2da40f1-10d4-44cb-bf1f-b5bbfddb8774` → binding
`{kind:"provider_session", session_namespace:"conversations:claude",
session_ref:"f2da40f1-…", source:"adopted", cwd:"/Users/rebui/work/
herdr-t3"}`. Source `state.json` untouched (read-only open).

### herdr agent_session → sessions (isolated socket path)

```
$ sessions adopt --from herdr --agent claude --kind id \
    --value f2da40f1-… --socket /tmp/herdr-iso-verify475/xdg-config/herdr/sessions/verify475/herdr.sock
→ provider_session binding, namespace
  "herdr.agent_session:mac /tmp/herdr-iso-verify475/…/herdr.sock",
  session_ref "claude:id:f2da40f1-…"

# same provider session id under a DIFFERENT herdr session socket
→ separate logical session (namespace scoping prevents
  cross-session collision — wrong-session binding impossible)

# re-adopt identical args → deduplicated:true, same ses_ id
```

## Non-goals confirmed

- No source store was modified: Agent Router `tasks/*.json`,
  conversations `state.json`, and herdr session state were only read.
- No daemon/router/orchestrator added; migration is a one-shot CLI
  driver over the existing `adopt` command.
- `list`/`show` report `liveness:"unchecked"` — the layer never
  claims native-session liveness it did not verify.
