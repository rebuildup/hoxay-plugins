# Spec: Logical session layer (`herdr-plugins.session/v1`)

Harness/provider/execution-environment-independent session identity —
program #472, design ticket #473, decision records
`docs/adr/0040-logical-session-identity.md` and (convergence,
program #491 / #492) `docs/adr/0041-session-persistence-and-resume.md`.
This spec fixes the model,
command surface, state discipline, and acceptance direction; the
normative wire contract is `docs/contracts/continuation/session-v1.md`, published by
#474.

## Sources

- Agent Router (`~/.dotfiles/script/agent/*`, read-only survey):
  `contract.ts` route ids `harness.provider` and `AttemptIdentity`
  (`route#model#machine#attempt`); `attempts.ts` durable records +
  generation leases/fencing; `task.ts` `TaskDescriptor`/`TaskAttempt`
  with `runtime: herdr|rex`.
- hoxay-plugins contracts: `conversations-v1` session keys
  `<provider>:<session-id>`; `handoff-v1` transfer identity
  (Host + herdr session + Workspace/Pane + `agent_session` +
  `state_change_seq`); `inbox`/`projects` `session_key`
  (hostname + canonical socket path) convention.
- Mace `docs/design/TECHNICAL-DESIGN-v1.0.md` §4/§7/§17:
  `NativeRef{binding_kind, session_namespace, session_ref, run_ref?,
  process_identity?}`, Target/Execution separation, and
  `(session_namespace, session_ref)` uniqueness with released-at
  fencing — adopted as vocabulary, not as governance.
- T3 Code `docs/internals/context-handoffs.md` and
  `docs/orchestration-v2/thread-lineage-and-context-transfer.md`
  @ `9cc4018c` (via handoff spec): bounded payload references and
  explicit lineage kinds.

## Model

A **Session** is the durable logical identity for one unit of agent
work or conversation. It is minted once (`ses_<ulid>`), never reused,
and survives harness, provider, host, and runtime changes. It owns no
PTY, transcript, route decision, or governance state.

```text
Session {
  contract: "herdr-plugins.session/v1",
  id: "ses_01J…",
  revision: 3,                    // CAS counter, +1 per mutation
  status: "active|dormant|closed",
  created_at, updated_at,
  origin: "created|adopted|forked|imported",
  objective: { refs: [...], note? },   // bounded external pointers only
  parent: { session_id, relationship } | null,   // fork/branch lineage
  bindings: NativeBinding[],
  executions: ExecutionRef[],            // append-only observations
  external_refs: ExternalRef[],          // opaque Task/Attempt pointers
}

NativeBinding {
  binding_id, kind: "provider_session|harness_session|native_run",
  session_namespace, session_ref, run_ref?,
  cwd?, first_seen_at, last_seen_at,
  status: "active|superseded",
  source: "declared|observed|adopted"
}

ExecutionRef {
  observed_at, runtime: "herdr|rex|process|ssh|<other>",
  host, surface: { kind, refs: {...} },   // opaque runtime pointers
  route?,                                  // "harness.provider" opaque
  cwd?, generation?: { agent_session?, seq? },
  external: [{ kind: "agent_router_task|agent_router_attempt|
                     "handoff_record|conversation_session|external",
               value }]
}
```

Field semantics:

- `session_namespace` is the true uniqueness scope of the native id
  space (e.g. provider store, OS user, tenant, machine). Two bindings
  may share `session_ref` only across different namespaces.
- `ExecutionRef` records observations, never claims of liveness. The
  "current" execution is the latest observation a consumer chooses to
  trust; the layer does not fabricate status.
- `generation` echoes runtime-supplied signals (herdr
  `agent_session`/`state_change_seq`, Rex block ids) so consumers can
  apply their own staleness rules — same pattern as handoff's
  `checkTransfer`.
- `objective.refs` and `external_refs` are bounded (≤ 32 each,
  ≤ 500 chars per string) and reference-only; payloads travel through
  `handoff`/`conversations`/`checkpoints`, never inline transcripts.

## Identity rules (invariants)

1. `(session_namespace, session_ref)` is unique across all Sessions —
   a native session binds to at most one logical Session. Binding the
   same pair to a second Session is refused (`binding_conflict`)
   unless the first binding is `superseded` via explicit `transfer`.
2. Every mutation carries `expected_revision`; mismatch →
   `stale_revision`, nothing written. All mutations hold the
   single-writer lock for the read-modify-write.
3. `fork` never mutates the parent; the child gets a new `ses_` id and
   a `parent` link. `transfer` changes execution intent/observations
   on the SAME Session; it never copies or moves native bindings
   implicitly.
4. `continue-plan` returns instructions only (native resume argv hints,
   portable-context refs, target suggestions). It never launches,
   prompts, or evaluates route/quota — that stays with the caller
   (Agent Router, herdr, harness).
5. Unsupported, unreachable, or unverifiable state is reported
   honestly (`unchecked`, structured errors) — never as success.

## Commands (contract-level; normative form in session-v1.md)

| Command | Mutation | Description |
| --- | --- | --- |
| `capability` | no | Discovery document: contract version, commands, `mutation_commands`, limits, state dir. |
| `create` | yes | Mint a Session; `--native`/`--objective`/`--parent` optional. |
| `adopt` | yes | Attach an existing native session ref → Session (idempotent; `--from conversations|herdr|agent-router` helpers resolve well-known id shapes; `--into` is fail-closed — refs owned elsewhere are `binding_conflict`, never a silent substitute). |
| `bind` | yes | Attach a NativeBinding to an existing Session (continue on another harness/provider). |
| `observe` | yes | Append an ExecutionRef observation. |
| `continue-plan` | no | Resume/continue instructions for a caller to execute. |
| `fork` | yes | New child Session with parent link + bounded refs. |
| `transfer` | yes | Record execution-transfer intent (`intent:"transfer"`) on the SAME Session; `--release-binding` explicitly supersedes bindings. |
| `close` | yes | Terminal status; no new bindings/observations accepted afterwards. |
| `list` / `show` / `history` | no | Reads; `show` resolves bindings/executions/refs with honest `unchecked` states. |

Global flags follow plugin convention: `--session NAME`, `--socket
PATH` (only meaningful when a herdr surface is consulted — the core
commands never require it), `--timeout MS`, `--state-dir PATH`.

## State

`<state dir>/state.json`, schema versioned, single-writer
`lock` + write-tmp-then-rename (inbox/projects/handoff discipline).
State dir resolution: `--state-dir` → `SESSION_STATE_DIR` →
platform default (`~/.local/state/hoxay/session/` on
macOS/Linux, `%LOCALAPPDATA%\hoxay\session\` on Windows).
`HERDR_PLUGIN_STATE_DIR` is deliberately not honored — herdr sets it
per plugin invocation and honoring it would split the shared ledger
between plugin-runtime and direct-CLI callers (RC finding, #479).
Cap records (2000 live sessions; terminal `closed` evict first, then
oldest `updated_at`) — but eviction **archives**: full records move to
`archive.json` in the same state dir (cap 5000, oldest archived truly
dropped beyond that with `dropped` reporting). Session ids, bindings,
history, and external refs therefore survive the live cap; reads
(`show`/`history`/`continue-plan`/`list` reverse lookups) resolve
archived sessions and mark them `archived: true`, and every mutation
on an archived record fails `session_archived`. Pre-#491 evictions
were permanent and stay counted in `evicted_total`/`dropped`.

## Migration / compatibility

`adopt` is the only import path; it never rewrites source stores:

- conversations index keys `<provider>:<session-id>` →
  `session_namespace = "conversations:<provider>"` (or the provider's
  native store namespace — fixed in session-v1.md), `session_ref =
  <session-id>`.
- herdr `agent_session{agent,kind,value}` → namespace scoped by
  `session_key` (hostname + canonical socket path, inbox convention)
  so the same provider id on different herdr sessions cannot collide.
- Agent Router attempt keys / task ids → `external_refs` + an
  ExecutionRef with `runtime` and opaque surface refs; the attempt key
  itself is never parsed into session identity.
- handoff record ids → `external_refs` (`handoff_record`).

Adopting an already-bound native ref returns the existing Session
(`origin: adopted`, `deduplicated: true`) — migration is safe to re-run.
Bulk migration of the file-based stores is driven by
`scripts/session-migrate.ts` (#475); herdr `agent_session` values are
adopted per live session. Verified against the real stores in
`docs/research/sessions/adopt-migration-verification.md`.

## Staleness and wrong-session prevention

- Binding-level: uniqueness fence (invariant 1) + `expected_revision`
  CAS (invariant 2) + exact namespace/ref matching on every
  native-ref-presenting operation.
- Execution-level: `ExecutionRef.generation` carries runtime signals;
  consumers apply their own staleness verdicts (handoff's
  `checkTransfer` precedent). The layer reports `last_observed`, never
  infers liveness.
- Cross-store: the same `(namespace, ref)` adopted from two different
  sources resolves to one Session; conflicting claims (same ref,
  different declared cwd/host without explanation) are recorded but
  flagged `conflict: true` on `show` — reported, not auto-resolved.
- Pinned consumers (Agent Router `sessionId`): `adopt --into` scopes
  dedup/conflict to the named session; a mismatch is an error the
  caller must surface, never a substituted session id. All adopt
  classification runs inside the single-writer lock, so parallel
  adopts of identical refs converge on one Session (program #491).

## Convergence operations (program #491)

- **Native resume**: `continue-plan` `resume[]` bindings +
  `handoff resume-info --provider P` argv templates → caller launches
  the provider's native resume, then `observe`s the new execution on
  the same `ses_` id. The layer still never launches.
- **Cross-harness context transfer**: `portable_context_refs`
  (`handoff_record`/`conversation_session`) are listed by
  `continue-plan`; materialization into the target harness is owned
  by `handoff`/the caller, not this layer.
- **GUI/TUI**: the human surface is the hoxay GUI consumer
  (`plugin_call`, read + safe mutations per its allowlist); the herdr
  TUI stays `n/a` per ADR-0040 — the layer is agent/CLI-facing and
  records that decision in `tui-coverage.json`.

## Performance

Reads are O(records) over a single JSON file with an in-memory index
rebuilt per invocation; no daemon, no background index, no transcript
scanning. `archive.json` is read only when a lookup misses the live
set or `--archived`/reverse-lookup filters run — the live working set
stays ≤ `max_sessions` so mutation latency is unaffected by archive
depth. Budgets: `list` default limit 100, `history` bounded by
record count; mutation latency target is single-file-write scale
(<10 ms local SSD) — the proof ticket #479 measures non-regression
against existing plugin CLI latency, re-measured at #495.

## Out of scope (v1)

- Routing, quota, fallback, preflight — Agent Router.
- PTY/agent/workspace lifecycle — herdr, Rex, harnesses.
- Transcript indexing/search — conversations plugin (refs only).
- Marker-grade governance: ownership epochs, terms/leases, mailbox,
  advisory — Mace's domain; vocabulary aligned only.
- Payload transfer mechanics — handoff plugin (`continue-plan` may
  reference handoff records as external refs).
- TUI/human surfaces — assessed and recorded in
  `docs/program/tui-coverage.json` at #479; v1 is agent/CLI-facing.
