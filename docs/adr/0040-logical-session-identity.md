# ADR-0040: Harness-independent logical session identity

Status: Proposed (design ticket #473 / program #472)

## Context

Program #472 asks for session management that is independent of the
harness, provider, and execution environment, usable from both
hoxay-plugins and the Agent Router (dotfiles `script/agent/*`), with a
public contract that requires neither herdr nor a specific harness.

The four canonical sources were surveyed read-only on 2026-12-02:

- **hoxay-plugins**: every existing contract (`inbox`, `conversations`,
  `handoff`, `controls`, …) keys agent identity to herdr's
  Host/Session/Workspace/Pane plus `agent_session` generation signals.
  `conversations` indexes provider transcripts under
  `<provider>:<session-id>`; `handoff` binds a source pane/agent
  generation to payload references. Neither owns a durable identity for
  "the same work continuing on a different harness or host".
- **Agent Router (dotfiles)**: owns route identity
  (`harness.provider`), `AttemptIdentity`
  (`route#model#machine#attempt`), durable attempts with generation
  leases and fencing, and `Task`/`TaskAttempt` records whose
  `runtime` is `herdr` or `rex`. It deliberately has no routing RPC and
  no provider-native session registry — resume today means re-prompting
  a recorded worker (ADR-0017 boundary, surveyed again in
  `0017-handoff-agent-router-boundary.md`).
- **hoxay**: consumes plugin contracts only; owns no sessions,
  providers, or orchestration (its AGENTS §3/§5 boundary).
- **Mace** (`docs/design/TECHNICAL-DESIGN-v1.0.md`, pre-M0): defines
  Marker (work identity surviving owner/location change), Target,
  Execution, `NativeRef{binding_kind, session_namespace, session_ref,
  run_ref?, process_identity?}`, ownership generations, terms/leases,
  and a mailbox. It is the heavyweight coordination foundation; its
  evidence gates have not passed and it is unimplemented.

The gap: today "session" means three different things — a herdr server
session (socket), a provider-native session id (claude uuid, codex
rollout, opencode `ses_…`), and an Agent Router task/attempt. Nothing
durable names "the same logical work" across a provider switch, a host
move, or a harness change, so continue/fork/transfer decisions cannot
be recorded, audited, or guarded against wrong-session operations.

## Decision

Introduce a **logical session layer** as a new shared contract,
`herdr-plugins.session/v1` (document: `docs/contracts/continuation/session-v1.md`,
published by the implementation ticket #474), implemented first as a
CLI + file-state surface — no daemon, no router, no orchestrator.

1. **Three identities are separated.**
   - `Session` — the durable, harness-independent logical identity
     (`ses_<ulid>`). Minted once, never reused, never rewritten by
     consumers.
   - `NativeBinding` — a pointer from a Session to a provider/harness
     native session: `{session_namespace, session_ref, run_ref?}`.
     `session_namespace` carries the true uniqueness scope of the
     native id space (user/store/tenant/machine), adopting Mace's
     NativeRef semantics so the same entity resolves identically
     across access paths.
   - `ExecutionRef` — an observation of where the Session was executed:
     runtime kind (`herdr`, `rex`, `process`, `ssh`, …), host/machine,
     runtime-specific surface references (pane/block/worker ids as
     opaque strings), route (`harness.provider`, opaque), cwd, and
     optional generation signals (`agent_session`, seq) echoed for
     staleness checks. Task/Attempt identities (Agent Router attempt
     keys, task ids; future Mace execution ids) are stored as opaque
     `external_refs`, never interpreted.
2. **Lifecycle operations are explicit.** `create` (optionally with a
   native binding), `adopt`/`import` (attach an existing native session
   to a logical Session, idempotent), `bind` (attach another native
   binding — the continue-on-another-harness case), `observe` (record
   an ExecutionRef), `continue-plan` (return resume instructions for a
   caller to execute — the layer never launches anything),
   `fork`/`branch` (new Session with a parent link and bounded
   reference payload), `transfer` (re-point the execution target —
   records intent and observations only; payload migration stays with
   `handoff`/Mace), `close`. Reads: `list`, `show`, `history`,
   `capability`.
3. **State ownership.** One `state.json` per state directory,
   single-writer lock + tmp+rename (inbox/projects/handoff
   discipline), `revision` CAS on every mutation, and a uniqueness
   fence: a `(session_namespace, session_ref)` pair may be bound to at
   most one Session. Operations that present a native ref must match
   namespace + ref exactly; mismatches, stale revisions, and reused
   surfaces are refused with structured errors — never silently
   rebound. This is the wrong-session guard the program requires,
   at identity level (execution-level staleness remains the
   responsibility of the runtime surfaces, echoed via generation
   signals).
4. **herdr is not required.** The contract is CLI + JSON + a
   well-known state directory (`SESSION_STATE_DIR` env override, then
   platform default). herdr plugin packaging is one distribution
   channel for hoxay-plugins consumers; Agent Router and other external
   clients invoke the same CLI/state contract directly, per the
   "resolved equivalently for external clients" rule in AGENTS §4.
5. **Boundaries.** The layer owns identity, bindings, lineage, and
   migration records only. It does not route (Agent Router), does not
   execute or own PTYs/agents (herdr, Rex, harnesses), does not store
   transcripts (conversations plugin; refs only), and does not implement
   Marker-grade governance — ownership epochs, terms/leases, mailbox —
   which remains Mace's domain. Vocabulary is aligned with Mace
   (Session≈work identity substrate, NativeBinding≈NativeRef,
   ExecutionRef≈Execution) so a future Mace binding can adopt Session
   ids without a schema break; until then no Bearer/Term semantics are
   claimed.
6. **Compatibility.** `adopt` imports existing identities without
   rewriting them: conversations `<provider>:<session-id>` keys, herdr
   `agent_session` values, Agent Router attempt keys / task ids (as
   execution refs), and handoff record ids (as external refs). Adopt is
   idempotent — re-adopting the same native ref returns the existing
   Session.

## Alternatives considered

- **Extend the `handoff` plugin.** Rejected: handoff records are
  pane/generation-scoped transfer intents, not a durable cross-harness
  identity; making them the session store would couple session
  identity to herdr plugin state and pane semantics (ADR-0017/0021
  boundaries).
- **Wait for Mace.** Rejected: Mace is pre-M0 with unpassed evidence
  gates; the identity/binding need exists today in Agent Router and
  plugin consumers. The session layer is deliberately thinner — it can
  later be adopted *by* Mace rather than duplicated.
- **Per-plugin session maps (status quo).** Rejected: each consumer
  would keep private, incomparable identifiers — exactly the gap this
  program exists to close.
- **A daemon/registry service.** Rejected per program constraint
  (不要な常駐基盤は作らない): file state + CLI gives the same single-
  writer guarantees without a resident process.

## Consequences

- `docs/contracts/continuation/session-v1.md` becomes a new public contract;
  breaking changes require `/v2` (contracts README policy).
- `rebuildup.sessions` (working name) becomes a new installable
  plugin; each plugin still installs/updates/disables independently.
- Agent Router adoption is a dotfiles-side ticket (#476 tracks
  coordination); hoxay consumption is a hoxay-side ticket (#478).
- TUI coverage must be recorded in `docs/program/tui-coverage.json`
  per AGENTS §4 (likely CLI/agent-facing first; human surfaces assessed
  at #479).
- If Mace later defines Marker identity, a mapping ADR will decide
  whether Session ids become Marker ids, external refs, or are
  superseded — the contract is designed so none of those requires a
  v1 break.
