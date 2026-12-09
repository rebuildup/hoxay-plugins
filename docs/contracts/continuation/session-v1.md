# Contract: `herdr-plugins.session/v1`

Versioned structured interface for the `rebuildup.sessions` plugin —
durable, harness/provider/execution-environment-independent **logical
session identity**: one `ses_<ulid>` per unit of agent work or
conversation, with explicit bindings to provider/harness native
sessions, append-only execution observations, lineage (fork/branch),
and opaque external references (Agent Router tasks/attempts, handoff
records, conversation sessions).

External clients — hoxay, agents, scripts, the Agent Router (dotfiles
`script/agent/*`) — MUST depend only on this contract, never on the
plugin's internal state file layout beyond the documented schema.

Design record: ADR-0040 (`docs/adr/0040-logical-session-identity.md`),
model/command spec `docs/specs/continuation/session.md`, program issue #472.
Implementation ticket: #474.

Convergence amendments (program #491, additive-only): archive-based
retention so session ids never silently disappear (§Record cap),
fail-closed `adopt --into` semantics (§`adopt`), `session_archived`
error kind, `list --archived`, and archived-session resolution on
reads. Design record: ADR-0041
(`docs/adr/0041-session-persistence-and-resume.md`).

Spill-tier amendment (program #503, additive-only): the archive's
hot tier (`archive.json`, `max_archived`) is now backed by an
unbounded per-record spill tier (`archive.d/<session-id>.json`) so
storage caps can never permanently lose a persistent session id
(§Record cap, archive, and retention). `archived_total` counts both
tiers; `dropped` semantics are unchanged (it reports only
pre-#503 losses).

## Scope and non-goals

The layer owns **identity, bindings, lineage, and migration records
only**. It does not:

- route, evaluate quota, preflight, or launch anything
  (`continue-plan` returns instructions; the caller executes them —
  that stays with the Agent Router, herdr, or the harness);
- own PTYs, agents, workspaces, or transcripts (herdr / Rex / harnesses
  / `rebuildup.conversations` — refs only, never inline payloads);
- implement Marker-grade governance (ownership epochs, terms/leases,
  mailbox) — that is Mace's domain; vocabulary is aligned only;
- require herdr, a specific harness, or any daemon. The CLI + JSON +
  state file IS the contract.

## Invocation and discovery

```bash
herdr plugin install rebuildup/hoxay-plugins/plugins/sessions
# pre-release / pinned: herdr plugin install rebuildup/hoxay-plugins/plugins/sessions --ref <branch|tag|sha>
# development: herdr plugin link <repo>/plugins/sessions
# external clients may also invoke the binary directly:
#   <plugin_root>/bin/sessions <command> [flags]
```

An external client resolves the CLI as follows:

1. `herdr plugin list` → installed plugin entry with `plugin_root`;
   run `<plugin_root>/bin/sessions`.
2. `capability` returns machine-readable discovery:

```json
{
  "contract": "herdr-plugins.session/v1",
  "plugin": "rebuildup.sessions",
  "version": "0.1.0",
  "build": { "git_sha": "…", "rustc": "…" },
  "commands": [
    "capability", "create", "adopt", "bind", "observe",
    "continue-plan", "fork", "transfer", "close",
    "list", "show", "history"
  ],
  "mutation_commands": ["create", "adopt", "bind", "observe", "fork", "transfer", "close"],
  "read_only_commands": ["capability", "continue-plan", "list", "show", "history"],
  "limits": {
    "max_sessions": 2000,
    "max_archived": 5000,
    "max_bindings_per_session": 64,
    "max_executions_per_session": 512,
    "max_external_refs": 32,
    "max_objective_refs": 32,
    "max_string_chars": 500
  },
  "state_dir": "…resolved…",
  "herdr_required": false
}
```

`mutation_commands` follows the shared advertisement policy
(`docs/contracts/README.md`): `adopt` is listed because it can mint or
extend records; `bind`/`observe`/`fork`/`transfer`/`close` always
mutate. `continue-plan`, `list`, `show`, `history`, `capability` never
write.

## State directory resolution

Every command accepts `--state-dir PATH`. Resolution order:

1. `--state-dir PATH`
2. `SESSION_STATE_DIR` environment variable
3. platform default: `$XDG_STATE_HOME/hoxay/session` or
   `~/.local/state/hoxay/session` (macOS/Linux);
   `%LOCALAPPDATA%\hoxay\session` (Windows)

`HERDR_PLUGIN_STATE_DIR` is **deliberately not honored**. herdr sets it
per plugin invocation, so honoring it would split the ledger between
plugin-runtime callers (`plugin_call`, e.g. the hoxay GUI) and direct
CLI callers (the Agent Router, handoff resolution, scripts). The
logical-session store MUST resolve identically for every caller;
callers needing an isolated store use `--state-dir` or
`SESSION_STATE_DIR`.

The state file is `<state dir>/state.json`, schema `version: 1`.
Writes are serialized through an exclusive `state.json.lock`
(create-new + 30 s stale reclaim + 10 s timeout) and committed via
tmp-file + rename — the same single-writer discipline as
inbox/projects/handoff/checkpoints. There is no daemon, index service,
or background process.

Retention uses a second file, `<state dir>/archive.json` (same
envelope discipline and lock — it is written only inside the same
critical section as `state.json`): sessions evicted from the live set
by the record cap are moved there intact, never deleted (see
§Record cap, archive, and retention). When the archive itself exceeds
its bound, the oldest records spill to per-record files under
`<state dir>/archive.d/<session-id>.json` — written atomically,
read-only like the hot tier, and resolved on every read/lookup path
(see §Record cap, archive, and retention).

## Model

```text
Session {
  contract: "herdr-plugins.session/v1",
  id: "ses_<ulid>",                  // minted once, never reused
  revision: 3,                       // CAS counter, +1 per mutation
  status: "active" | "dormant" | "closed",
  created_at, updated_at,            // ISO-8601 UTC milliseconds
  origin: "created" | "adopted" | "forked" | "imported",
  objective: { refs: [≤32 strings ≤500 chars], note?: string ≤500 },
  parent: { session_id, relationship } | null,
  bindings: NativeBinding[],
  executions: ExecutionRef[],        // append-only observations
  external_refs: ExternalRef[]       // ≤32
}

NativeBinding {
  binding_id: "bnb_<ulid>",
  kind: "provider_session" | "harness_session" | "native_run",
  session_namespace: string,         // true uniqueness scope, ≤500
  session_ref: string,               // native id within namespace, ≤500
  run_ref?: string,                  // run incarnation, ≤500
  cwd?: string,
  first_seen_at, last_seen_at,
  status: "active" | "superseded",
  source: "declared" | "observed" | "adopted"
}

ExecutionRef {
  seq: number,                       // per-session monotonic, 1-based
  observed_at,
  runtime: string,                   // "herdr"|"rex"|"process"|"ssh"|<other>
  host?: string,
  surface: { kind: string, refs: {k: v} },   // opaque runtime pointers
  route?: string,                    // "harness.provider" opaque
  cwd?: string,
  generation?: { agent_session?, seq? },     // echoed runtime signals
  external: [{ kind, value }],       // opaque pointers
  intent?: "observe" | "transfer",   // default "observe"
  note?: string
}

ExternalRef { kind, value }          // both ≤500 chars
```

Field semantics:

- `session_namespace` is the true uniqueness scope of the native id
  space (provider store, OS user, tenant, machine). Two bindings may
  share `session_ref` only across different namespaces. This adopts
  Mace `NativeRef{session_namespace, session_ref}` semantics.
- `ExecutionRef` records **observations, never claims of liveness**.
  The "current" execution is whichever observation a consumer chooses
  to trust (normally the latest `intent:"observe"` or `"transfer"`
  entry); the layer does not fabricate status. `generation` echoes
  runtime-supplied signals (`agent_session`, `state_change_seq`, …)
  so consumers apply their own staleness rules — the same pattern as
  `handoff status` `checkTransfer`.
- `objective.refs`, `external_refs`, `surface.refs` are bounded
  reference-only pointers (≤ 32 entries, ≤ 500 chars per string).
  Payloads — transcripts, diffs, prompts — travel through
  `handoff`/`conversations`/`checkpoints`, never inline.
- `status: "dormant"` is reserved in the schema; v1 writers produce
  only `active` and `closed`. Session status is identity lifecycle,
  never liveness: a vanished worker or dead native session does NOT
  transition the record — consumers own liveness checks (the same
  rule as `resolution.state:"unchecked"`).

## Identity rules (invariants)

1. **Binding uniqueness.** A `(session_namespace, session_ref)` pair
   may be `active` on at most one Session across the whole state file.
   Binding the same pair to a second Session is refused with
   `binding_conflict` — unless the existing binding is `superseded`
   (only `transfer --release-binding` sets that, explicitly).
2. **Revision CAS.** Every mutation of an existing Session requires
   `--expected-revision N` matching the current `revision`; mismatch
   → `stale_revision`, nothing written. `create`/`fork`/`adopt` minting
   a NEW session need no expected revision; `adopt --into` /
   `bind --into`-style extension of an existing record does.
   All mutations hold the single-writer lock for the whole
   read-modify-write.
3. **Lineage is explicit and non-destructive.** `fork` never mutates
   the parent; the child gets a new `ses_` id and a `parent` link.
   `transfer` appends an `intent:"transfer"` ExecutionRef on the SAME
   Session; it never copies, moves, or re-points NativeBindings
   implicitly (`--release-binding` is the only explicit supersede).
4. **`continue-plan` is advisory.** It returns resume/continue
   instructions (native binding hints, portable-context refs, target
   suggestions) for a caller to execute. It never launches, prompts,
   routes, or evaluates quota.
5. **Honest reporting.** Unsupported, unreachable, or unverifiable
   state is reported as such (`unchecked`, structured errors) — never
   as success. Reads never mutate.

## Commands

| Command | Mutation | Description |
| --- | --- | --- |
| `capability` | no | Discovery document (above). |
| `create` | yes | Mint a Session; `--native`/`--objective-ref`/`--note`/`--parent` optional. |
| `adopt` | yes | Attach an existing native/external identity → Session. Idempotent: re-adopting a bound ref returns the existing Session (`deduplicated: true`). |
| `bind` | yes | Attach a NativeBinding to an existing Session (continue on another harness/provider). |
| `observe` | yes | Append an ExecutionRef observation. |
| `continue-plan` | no | Resume/continue instructions for a caller to execute. |
| `fork` | yes | New child Session with parent link + bounded refs. |
| `transfer` | yes | Record execution-transfer intent on the SAME Session; optionally `--release-binding` to supersede a binding. |
| `close` | yes | Terminal status; no new bindings/observations afterwards (`session_closed`). |
| `list` | no | Enumerate sessions, newest `updated_at` first. `--status`, `--limit` (default 100, max 500). |
| `show` | no | Full record + per-binding resolution + `conflict` flag. |
| `history` | no | Chronological view: bindings + executions merged by timestamp. |

Global flags: `--state-dir PATH` (above), `--session NAME` /
`--socket PATH` (only meaningful for `--from herdr` session-key
resolution — core commands never require a reachable herdr),
`--timeout MS` (accepted for CLI parity; no socket calls are made by
core commands).

### `create`

```bash
sessions create [--native NS=REF ...] [--binding-kind KIND]
    [--native-run RUN] [--cwd PATH]
    [--objective-ref REF ...] [--note TEXT]
    [--parent SES_ID --relationship fork|branch|continue]
    [--source declared|observed|adopted]
```

- `--native NS=REF` (repeatable, ≤ `max_bindings_per_session`):
  `NS` is the `session_namespace`, `REF` the `session_ref`. `NS` and
  `REF` are opaque non-empty strings ≤ 500 chars; `=` is the separator
  (namespaces may contain `:`).
- `--native-run RUN` sets `run_ref` on every `--native` binding of this
  invocation.
- `--parent` requires `--relationship`; the parent must exist and must
  not be `closed`. The new session's `origin` is `forked` when a parent
  is given, else `created`.
- Output: `{contract, ok:true, command:"create", session: {...}}`.

### `adopt`

```bash
sessions adopt (--native NS=REF ... | --from conversations ... |
    --from herdr ... | --from agent-router ...)
    [--into SES_ID --expected-revision N]   # --into requires --expected-revision
    [--objective-ref REF ...] [--note TEXT] [--cwd PATH]
    [--session NAME] [--socket PATH]
```

`--from` helpers resolve well-known id shapes into NativeBindings /
ExternalRefs (never rewriting the source store):

- `--from conversations --provider P --session-id ID`
  → binding `{kind:"provider_session",
  session_namespace:"conversations:<P>", session_ref:"<ID>",
  source:"adopted"}`. (`conversations:<provider>` is the fixed
  namespace for index-key adoption; the provider's own store
  namespace, when known, is attached separately via `bind --native`.)
- `--from herdr --agent A --kind K --value V`
  → binding `{session_namespace:
  "herdr.agent_session:<hostname> <canonical socket path>",
  session_ref:"<A>:<K>:<V>", source:"adopted"}` with `kind` =
  `provider_session` when `K` is a session-id kind
  (`session`, `session_id`, `sessionid`, `conversation`, `thread`,
  `id`, `path`), else `harness_session`. `id`/`path` are the only
  kinds herdr emits (`AgentSessionRefKind` in herdr `agent_resume.rs`)
  and both reference the provider's own session store. The session key uses
  the shared `hostname + canonical socket path` convention
  (`docs/contracts/README.md`), resolved from `--session`/`--socket`/
  ambient herdr env exactly like inbox.
- `--from agent-router --task T [--attempt KEY] [--runtime R]`
  → no native binding; instead `external_refs` entries
  `{kind:"agent_router_task", value:T}` /
  `{kind:"agent_router_attempt", value:KEY}` and one ExecutionRef
  `{runtime: R|"other", surface:{kind:"agent_router",
  refs:{task,attempt}}, intent:"observe"}`. Attempt keys are stored
  opaque — never parsed into session identity.

Adopt semantics — all classification happens under the single-writer
lock, so concurrent `adopt` invocations cannot mint duplicates:

- `--into` scoping: when `--into SES_ID` is given, dedup and conflict
  checks are evaluated **against that session only**. External refs or
  native bindings already carried by a DIFFERENT session produce
  `binding_conflict` — the command never silently returns a session
  other than the requested target. This is the fail-closed rule for
  pinned-session consumers (Agent Router `sessionId`): an explicit
  target that cannot be satisfied is an error, not a substitution.
- Agent-router dedup: `adopt --from agent-router` deduplicates on the
  presented `agent_router_task`/`agent_router_attempt` external refs.
  With `--into`, the match must live on the target session (a match on
  another session is `binding_conflict`); without `--into`, a match on
  any session returns it with `deduplicated: true` (idempotent re-run;
  no write). Parallel adopts of the same refs converge on one session
  because the dedup check and the insert share the lock.
- Native-binding dedup: if ALL presented `(namespace, ref)` pairs are
  already `active` on the SAME session → return that session with
  `deduplicated: true`. With `--into` the owning session must BE the
  target, else `binding_conflict`.
- If any ref is bound to a DIFFERENT session → `binding_conflict`
  (partial coverage is not silently completed; use `bind` or
  `adopt --into` for the remainder). `adopt --into` the owning session
  itself drops already-bound duplicates and attaches only the new
  refs — or deduplicates when nothing new remains.
- Otherwise mint a new Session (`origin:"adopted"`) — or, with
  `--into SES_ID --expected-revision N`, attach the bindings/refs to
  that existing session (revision +1). `--into` on a `closed` or
  `archived` session fails (`session_closed` / `session_archived`).

### `bind`

```bash
sessions bind SES_ID --native NS=REF [--binding-kind KIND]
    [--native-run RUN] [--cwd PATH] [--source declared|observed|adopted]
    --expected-revision N
```

Attaches one NativeBinding. Refuses `session_closed`,
`stale_revision`, `binding_conflict` (pair active on a DIFFERENT
session), and `invalid_argument` (session id malformed). Re-binding a
pair already `active` on the SAME session is idempotent: the existing
binding's `last_seen_at` (and `cwd` when supplied) is refreshed and no
duplicate row is minted. `--source` defaults to `declared`.

### `observe`

```bash
sessions observe SES_ID --runtime R
    [--host H] [--surface KIND] [--surface-ref K=V ...]
    [--route ROUTE] [--cwd PATH]
    [--agent-session V] [--seq N]   # generation echo, not exec seq
    [--external KIND=VALUE ...] [--note TEXT]
    --expected-revision N
```

Appends an ExecutionRef (`intent:"observe"`, `seq` = next per-session
index). `--surface-ref K=V` populates `surface.refs` (repeatable, ≤32).
`--external KIND=VALUE` appends to that observation's `external` list
(kinds: `agent_router_task`, `agent_router_attempt`,
`handoff_record`, `conversation_session`, `external`).

### `continue-plan`

```bash
sessions continue-plan SES_ID [--target-runtime R] [--target-host H]
```

Read-only. Returns a plan document:

```json
{
  "contract": "herdr-plugins.session/v1",
  "command": "continue-plan",
  "ok": true,
  "session_id": "ses_…",
  "revision": 3,
  "status": "active",
  "resume": [
    {
      "binding_id": "bnb_…",
      "kind": "provider_session",
      "session_namespace": "…",
      "session_ref": "…",
      "resume_hint": {
        "strategy": "native_resume",
        "argv_hint": null,
        "notes": "caller maps session_ref to the provider's resume mechanism"
      },
      "portable_context_refs": []
    }
  ],
  "portable_context_refs": [],
  "suggested_target": { "runtime": "…", "host": "…" } | null,
  "external_refs": [],
  "warnings": []
}
```

Top-level `portable_context_refs` lists the session's
`handoff_record`/`conversation_session` external refs regardless of
bindings — `resume` is empty for a binding-less session, and portable
context must stay reachable exactly then (cross-harness transfer).

`resume_hint.argv_hint` is `null` in v1 — the layer does not bake
harness CLI spellings into the contract; consumers (Agent Router,
harness adapters) own argv construction. The intended composition for
native resume (program #491): the caller reads `resume[]` bindings,
maps `session_namespace`/`session_ref` to the provider's native
session id, obtains the resume argv template from `handoff
resume-info --provider P` (`native_resume=supported` providers only —
never a guessed resume), launches the worker through its own adapter,
then records the new execution with `observe` on the SAME session id.
`portable_context_refs` collects
`handoff_record`/`conversation_session` external refs a caller may use
for cross-harness context transfer (materialization stays with
`handoff`/the caller — the layer lists refs only).
`suggested_target` echoes the latest transfer/observe target when
present.

### `fork`

```bash
sessions fork PARENT_ID [--relationship fork|branch|continue]
    [--native NS=REF ...] [--objective-ref REF ...] [--note TEXT]
    [--cwd PATH] [--runtime R] [--host H]
```

Mints a child Session (`origin:"forked"`, `parent:{session_id,
relationship}`, default relationship `fork`). The parent is NOT
mutated. Child inherits NO bindings implicitly — pass `--native` to
bind the child's own native session(s). `--cwd` applies to the child's
bindings; `--runtime`/`--host` optionally record one opening
`intent:"observe"` ExecutionRef (seq 1) naming where the fork starts —
observational only, never a launch. Bounded `objective.refs` may be
copied from the parent via `--objective-ref` (the caller decides;
the layer does not auto-copy payloads).

### `transfer`

```bash
sessions transfer SES_ID --runtime R [--host H]
    [--surface KIND] [--surface-ref K=V ...] [--route ROUTE]
    [--cwd PATH] [--release-binding BINDING_ID ...]
    [--note TEXT] --expected-revision N
```

Appends an ExecutionRef with `intent:"transfer"` recording where the
session SHOULD execute next. Each `--release-binding` marks that
binding `superseded` on this session (explicit; frees the
`(namespace, ref)` pair for re-binding elsewhere). Payload/context
migration stays with `handoff`/Mace — transfer records intent only.

### `close`

```bash
sessions close SES_ID [--note TEXT] --expected-revision N
```

Sets `status:"closed"`, `updated_at`. Afterwards `bind`, `observe`,
`transfer`, `adopt --into`, and `close` are refused with
`session_closed`; reads still work. `closed` sessions are the first
archived when the live cap is reached.

### `list` / `show` / `history`

- `list [--status S] [--external KIND=VALUE ...] [--binding NS=REF ...]
  [--archived] [--limit N]` → `{sessions:[…summaries…], total,
  archived_total?, dropped?, generated_at}` newest `updated_at` first.
  `--external`/`--binding` (each repeatable, AND semantics within and
  across flags) are reverse lookups that search **live and archived**
  sessions — a pinned `sessionId` recorded before archival must still
  resolve. Matching archived sessions appear in `sessions` with
  `archived: true` (and count toward `total`); `--archived` instead
  lists ONLY archived sessions (`{sessions, total}` over the archive).
  Summary = id, status, revision, origin, parent, updated_at,
  binding count, last runtime, `archived` (when true).
- `show SES_ID` → the full Session record plus `resolution`:
  per-binding `{binding_id, status, conflict: bool}` where `conflict`
  is true when the same `(namespace, ref)` is claimed active by a
  different session (reported, never auto-resolved), and
  `state:"unchecked"` fields where a live check was not possible.
  Sessions resident in the archive resolve identically and carry
  top-level `"archived": true` — archived sessions are fully readable,
  never silently `not_found`.
- `history SES_ID` → `{events:[…]}` merging bindings
  (`first_seen_at`/`last_seen_at`, status changes are not tracked
  beyond current status — documented limitation) and executions
  (`seq`, `observed_at`, `intent`, `runtime`, `host`) sorted by
  timestamp then seq. History is derived, not a separate log.
  Archived sessions return their history plus `"archived": true`.
- `continue-plan SES_ID` resolves archived sessions the same way
  (plan + `"archived": true`); the plan's resume hints remain valid —
  archival is a storage tier, not a lifecycle state.

## Record cap, archive, and retention

`max_sessions: 2000` bounds the **live** working set. On mutation, if
the live set would exceed the cap, the eviction order is `closed`
sessions by oldest `updated_at`, then `active`/`dormant` by oldest
`updated_at` — but evicted sessions are **archived, not deleted**:
their full records move to `archive.json` in the same state dir
(`{version:1, sessions:{…}, dropped_total}`), preserving ids,
bindings, executions, external refs, and history. Persistent
identifiers — Router `sessionId` pins, handoff records, GUI rows —
therefore never dangle.

`max_archived: 5000` bounds the archive's **hot tier**
(`archive.json`). Beyond it, the oldest archived sessions are not
dropped — they spill to `archive.d/<session-id>.json`, one immutable
file per record, written atomically inside the same lock. The spill
tier is unbounded by design: no storage cap may permanently lose a
persistent session id. Spill records are read-only like hot-tier
records and resolve identically on every path — `show`, `history`,
`continue-plan`, `list`/`list --archived` (with `archived: true`),
reverse lookups (`--external`/`--binding`), and `session_archived`
mutation refusal. A missing or corrupt spill file resolves to
`not_found` on point lookups; enumeration paths (`list --archived`)
report a `state_error` rather than silently shrinking the archived
set.

`list`/`list --archived` report `archived_total` as the combined
hot + spill count. `dropped` keeps its pre-#503 meaning — permanent
losses only (`state.evicted_total` + the archive's frozen
`dropped_total`, which stopped growing once the spill tier landed;
sessions evicted before that change remain honestly counted there).
Nothing archived since #503 is ever dropped.

Archived sessions are read-only forever: every mutation command
(`bind`/`observe`/`transfer`/`close`, and `adopt --into` /
`fork --parent`-style extension of that record) refuses them with
`session_archived`. `fork` treats an archived parent as
`not_found` — lineage links are records, not resurrection.

## Error envelope

All failures emit a single JSON document on stderr and exit non-zero:

```json
{ "contract": "herdr-plugins.session/v1", "ok": false,
  "error": { "code": "error|usage", "message": "…", "kind": "…" } }
```

`kind` values: `usage` (exit 2, bad args), `not_found`,
`stale_revision`, `binding_conflict`, `session_closed`,
`session_archived`, `invalid_argument`, `state_error`. Exit codes:
`0` success, `1` handled error, `2` usage. Partial-failure honesty:
a command never reports `ok:true` for a subset of intended mutations.

## Versioning

v1 is frozen at plugin `0.1.0` once #474 lands. Changes are additive
only (new optional fields, new commands, new enum values consumers may
ignore). Breaking changes require `herdr-plugins.session/v2` running
alongside. The state file `version` field bumps only on breaking
schema changes; additive fields do not bump it.

## Performance

Reads are O(records) over a single JSON file; mutations are
single-file-write scale under the lock. No daemon, no background index,
no transcript scanning. `list` default limit 100 (max 500); `history`
is bounded by per-session record caps
(`max_executions_per_session: 512`, `max_bindings_per_session: 64`).
Non-regression vs. existing plugin CLI latency is proven by the #479
RC verification.
