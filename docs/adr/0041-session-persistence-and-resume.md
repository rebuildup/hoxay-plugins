# ADR-0041: Session persistence, fail-closed adopt, and resume composition

Status: Accepted (design ticket #492 / program #491)

## Context

Program #472 delivered `herdr-plugins.session/v1` (ADR-0040): durable
logical session identity with native bindings, executions, lineage,
and external refs. RC verification (#479) proved the contract on a
real herdr session, but three defects surfaced when the foundation
met actual continued use (program #491):

1. **Pinned-session fail-open.** The Agent Router pins a logical
   session per task (`TaskDescriptor.sessionId`). `adopt --into`
   deduplicated external refs against *any* session and returned it —
   so a task whose refs already lived elsewhere silently resolved to
   that other session, and a failed `adopt --into` let the router
   proceed under the pinned id anyway. An explicit operator binding
   was substituted without error.
2. **Parallel adopt duplicates.** `cmd_adopt` classified dedup and
   binding ownership on an unlocked `load_state` read; the agent-router
   path (external refs only, no bindings) had no in-lock dedup at
   all, so concurrent adopts of the same task/attempt minted
   duplicate sessions.
3. **Retention destroyed identity.** `max_sessions` eviction
   `shift_remove`d records outright. Session ids recorded in Router
   attempts, handoff records, and GUI state dangled permanently —
   the oldest (most-referenced) sessions vanished first.

The program also asks for the foundation to become *usable*: native
resume from the Agent Router, cross-harness context transfer, and
GUI/TUI session management.

## Decision

All changes are additive within `herdr-plugins.session/v1` (the
contract's own versioning rule); no v2 is needed.

### 1. Archive, not delete (`archive.json`)

Cap eviction moves full Session records to `<state dir>/archive.json`
(`{version:1, sessions:{…}, dropped_total}`) inside the same
single-writer critical section. `max_archived: 5000` bounds the cold
tier; beyond it the oldest archived records drop with an honest
`dropped` count (pre-#491 evictions were permanent and stay counted).

Reads resolve archived sessions transparently: `show`, `history`,
`continue-plan`, and the `list --external`/`--binding` reverse
lookups return the record with `archived: true`. `list --archived`
enumerates the cold tier. Every mutation refuses archived records
with `session_archived` (new error kind); `fork` treats an archived
parent as `not_found`. Rationale: a session id is a durable
identifier — persistence is the point of the layer; a second file
keeps the live working set (and therefore mutation latency) bounded.

Rejected alternatives: tombstoning inside `state.json` (live file
grows unboundedly and every mutation rewrites it); never evicting
referenced sessions (cap becomes advisory and unbounded in the worst
case); a daemon/index (violates the no-daemon invariant).

### 2. Fail-closed `adopt --into`

When `--into SES_ID` is present, ALL dedup and conflict classification
is scoped to that session. Refs already carried by a different
session → `binding_conflict`; refs already on the target →
`deduplicated: true`. The command can never return a session other
than the requested target. Rationale: `--into` is how pinned
consumers attach identity; silently resolving elsewhere breaks the
operator's explicit binding (contract: honest reporting, never
fabricate success).

### 3. Adopt classification inside the lock

`cmd_adopt` performs dedup detection, ownership classification, and
mutation in ONE `update_state` critical section, returning
`{session, deduplicated}`. Parallel adopts of identical refs now
converge: the loser observes the winner's committed state and
deduplicates. Rationale: check-then-act across an unlocked read is a
TOCTOU duplicate-minting bug; the lock already exists for exactly
this.

### 4. Native resume stays caller-composed

`continue-plan` already emits per-binding resume hints; the contract
now documents the composition: caller maps `session_ref` → provider
native id → `handoff resume-info --provider P` argv template
(`native_resume=supported` only — never a guessed resume) → launches
via its own adapter → `observe`s the new execution on the same
`ses_` id. The sessions layer still never launches, routes, or owns
argv spellings (ADR-0040 non-goal preserved); `handoff` already owns
the provider resume capability table. `dormant` remains a reserved
status: session status is identity lifecycle, never liveness — a dead
worker does not transition the record.

### 5. Context transfer stays ref-based

`portable_context_refs` (`handoff_record`/`conversation_session`) are
listed by `continue-plan`; materialization is owned by `handoff` and
the caller. No payload ever enters the session record (ADR-0040).

### 6. Human surface = hoxay GUI; TUI stays n/a

Session management for humans converges on the hoxay GUI consumer
(`plugin_call`; mutation allowlist per hoxay-side policy, CAS-guarded).
The herdr TUI remains `n/a` for this plugin per ADR-0040 — the layer
is agent/CLI-facing; `tui-coverage.json` records the decision.

## Consequences

- `state.json` schema stays `version: 1` (additive `archive.json` is a
  new file, not a schema break). `archive.json` shares the lock and
  tmp+rename discipline.
- `capability.limits` gains `max_archived`; reads may report
  `archived_total`/`dropped`; `list` gains `--archived`; error kinds
  gain `session_archived`.
- Consumers pinning session ids gain a durability guarantee: ids
  survive the live cap for up to `max_archived` additional records.
- Implementation tickets: #493 (plugin), dotfiles#279 (router
  fail-closed + native resume), #494 (context transfer), hoxay#990
  (GUI mutations), #495 (RC verification).
