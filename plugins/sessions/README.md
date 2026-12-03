# rebuildup.sessions

Harness/provider/execution-environment-independent **logical session
identity** — contract `herdr-plugins.session/v1`.

One durable `ses_<ulid>` names one unit of agent work. It survives
harness switches, provider changes, host moves, and runtime restarts —
so "continue this work", "move it to another harness", and "is this the
same task?" always have a stable answer.

See [`docs/contracts/session-v1.md`](../../docs/contracts/session-v1.md),
the model spec [`docs/specs/session.md`](../../docs/specs/session.md),
and the decision records
[`docs/adr/0040-logical-session-identity.md`](../../docs/adr/0040-logical-session-identity.md)
and
[`docs/adr/0041-session-persistence-and-resume.md`](../../docs/adr/0041-session-persistence-and-resume.md)
(program #472, convergence program #491).

## What it does for you

- **Dispatch records identity automatically.** The Agent Router
  (dotfiles `agent task run`) adopts each task into a logical session;
  repeated dispatches and fallback attempts deduplicate onto the same
  `ses_` id instead of scattering state.
- **Resume survives worker loss.** When a worker dies, `continue-plan`
  returns the native binding; the caller relaunches the provider's own
  resume mechanism and records the new execution on the *same* session.
- **Transfer crosses harnesses.** Portable context refs
  (`handoff_record`, `conversation_session`) let a task continue on a
  different harness — context travels as references through the
  `handoff` plugin, never as transcript copies.
- **You can see it.** The hoxay GUI lists logical sessions per machine
  and jumps from a binding to the live pane; the CLI covers agents and
  scripts.
- **Wrong-session operations are refused.** Uniqueness fences, CAS
  revisions, and fail-closed `adopt --into` mean a stale or mismatched
  identity is an error, never a silent substitution.

## Architecture

```mermaid
flowchart LR
  subgraph Callers
    AR["Agent Router<br/>(dotfiles script/agent)"]
    HX["hoxay GUI<br/>(right panel: Sessions)"]
    CLI["agents / scripts<br/>(direct CLI)"]
  end

  subgraph Execution["Execution layer (not owned here)"]
    HERDR["herdr<br/>PTYs · workspaces · panes · agents"]
    HARN["Harnesses<br/>omp · claude · codex · opencode · …"]
  end

  subgraph Plugins["hoxay-plugins"]
    SES["rebuildup.sessions<br/><b>logical identity</b><br/>ses_ id · bindings · lineage"]
    HOF["rebuildup.handoff<br/>context payloads · delivery verdicts"]
    CV["rebuildup.conversations<br/>transcript index"]
  end

  AR -->|adopt · bind · observe<br/>continue-plan| SES
  HX -->|plugin_call: list · show| SES
  CLI -->|sessions COMMAND| SES
  AR --> HERDR --> HARN
  HX --> HERDR
  SES -.-> HOF
  SES -.-> CV
```

Dotted edges are reference-only pointers (`external_refs`) — sessions
never calls into handoff or conversations.

`sessions` owns **identity, bindings, lineage, and migration records
only**. It never launches work, never routes, never stores transcripts,
and runs no daemon — a single `state.json` plus CLI calls.

## Session id vs. bindings vs. executions

```mermaid
flowchart TB
  SES["Session<br/>ses_01M8WT1M1YTSJ4YKNCT3ANJW9P<br/>durable logical identity — minted once, never reused"]
  SES --> B1["NativeBinding<br/>kind=provider_session<br/>namespace=omp<br/>ref=omp-sess-9f2c1d4e7a"]
  SES --> B2["NativeBinding<br/>kind=provider_session<br/>namespace=claude<br/>ref=4f8a2c1e-…"]
  SES --> E["ExecutionRef ×4<br/>append-only observations:<br/>runtime · host · surface · route · generation"]
  SES --> X["external_refs<br/>agent_router_task / agent_router_attempt<br/>handoff_record · conversation_session"]
```

- The **Session** is the answer to "which work is this?".
- A **NativeBinding** is a pointer to one provider/harness-native
  session (`session_namespace` + `session_ref`). One Session may hold
  several bindings — that is what makes cross-harness continuation
  possible.
- An **ExecutionRef** records *where the session was observed running*
  (herdr pane, rex block, ssh host, …). It is an observation, never a
  liveness claim — the layer reports `last_observed`, not "alive".

Real capture — the Agent Router's dispatch-time `adopt` minting a
session (isolated demo state dir; `jq` views omitted here, full output
in [`assets/cli-01-dispatch.png`](assets/cli-01-dispatch.png)):

![adopt --from agent-router output](assets/cli-01-dispatch.png)

## Daily flows

### Continue — same harness, worker restarted

Worker dies → Router calls `continue-plan`, maps the `omp` binding to
`omp --resume <ref>`, starts a new worker, then `observe`s the new
execution on the same `ses_` id. The session's history now shows both
generations.

```mermaid
sequenceDiagram
  participant R as Agent Router
  participant S as sessions
  participant H as herdr + harness
  R->>S: continue-plan ses_…
  S-->>R: resume[] → binding namespace=omp
  R->>H: omp --resume REF (fresh worker)
  H-->>R: worker running (generation 2)
  R->>S: observe (seq n+1) — SAME ses_ id
```

![bind + observe + continue-plan](assets/cli-02-continue.png)

### Transfer — different harness, context as references

No native resume exists for the target harness → Router reads
`portable_context_refs` (`handoff_record` / `conversation_session`),
materializes them through `handoff` (`portable_context` strategy),
starts a fresh worker on the new harness, delivers the prompt, settles
the handoff record `delivered`/`failed`, then `observe`s + `bind`s the
new native session — again on the SAME `ses_` id, which now carries
both `omp` and `claude` bindings.

```mermaid
sequenceDiagram
  participant R as Agent Router
  participant S as sessions
  participant HF as rebuildup.handoff
  participant H as herdr + harness
  R->>S: continue-plan ses_…
  S-->>R: portable_context_refs
  R->>HF: create --session-id ses_… (portable_context)
  HF-->>R: ho_…
  R->>HF: execute --dry-run → prompt preamble
  R->>H: fresh worker on target harness + prompt
  H-->>R: prompt accepted?
  R->>HF: settle --outcome delivered | failed
  R->>S: observe + bind native session — SAME ses_ id
```

![portable_context_refs in continue-plan](assets/cli-03-transfer-plan.png)
![transfer observe + second-harness bind](assets/cli-04-transfer-bind.png)

### Settle — close the logical session, keep the record

When the work lands, `close` ends the lifecycle: reads (`show`,
`history`, `list`, `continue-plan`) keep working, every further
mutation is refused with `session_closed`. `fork` had already minted a
child `ses_` for a follow-up branch — parent untouched, lineage
recorded.

```mermaid
flowchart LR
  W["worker turn ends"] --> V{"prompt accepted?"}
  V -->|"yes"| D["handoff settle: delivered"]
  V -->|"no / unknown"| F["handoff settle: failed"]
  D --> C["sessions close ses_…"]
  F --> C
  C --> G["reads still resolve;<br/>mutations → session_closed"]
```

![fork + close + list + history](assets/cli-05-settle.png)
![session_closed and stale_revision refusals](assets/cli-06-fail-closed.png)

State preservation: the live store caps at 2000 sessions, but cap
eviction **archives** full records rather than deleting them.
`archive.json` holds up to 5000; beyond that, records spill to
unbounded `archive.d/<id>.json` files, so nothing archived is ever
dropped. Ids pinned by the Router, handoff records, or the GUI keep
resolving (`archived: true`) instead of dangling.

Every mutation also lands in an append-only event log — `sessions
history` reconstructs the full lineage of a `ses_` id:

![append-only event history](assets/cli-07-history.png)

## See it in hoxay

The hoxay GUI consumes the same contract read-only (`plugin_call`):
a right-panel **Sessions** surface lists logical sessions per machine,
expands bindings/executions/external refs, and jumps to the live pane
when a `herdr.agent_session:` binding still resolves. Mutation
commands stay gated behind an empty allowlist — the GUI can browse and
navigate, agents and the CLI own changes.

![hoxay Sessions surface](assets/gui-sessions-surface.png)

## Responsibility boundaries

| Component | Owns | Does not own |
| --- | --- | --- |
| **rebuildup.sessions** (this plugin) | `ses_` identity, native bindings, execution observations, fork/transfer lineage, adopt/migration records | routing, execution, transcripts, payloads, liveness verdicts |
| **herdr** | PTYs, workspaces, tabs, panes, agents, worktrees — the only execution truth | logical session identity |
| **Agent Router** (dotfiles `script/agent`) | route selection, task/attempt records, dispatch, resume/transfer orchestration, pinned `sessionId` | session identity itself — it *consumes* `ses_` ids |
| **rebuildup.handoff** | context payload references, transfer records, delivery settle (`delivered`/`failed`) | session identity |
| **rebuildup.conversations** | provider transcript indexing/search | session identity (its keys are adoptable refs) |
| **hoxay** | GUI consumption of the contract (list/show, pane navigation) | sessions, providers, orchestration |
| **Mace** (optional, future) | marker-grade governance: ownership epochs, terms/leases, mailbox | nothing yet — pre-M0; sessions vocabulary is aligned so a later mapping needs no v1 break |

## Install / invoke

```bash
herdr plugin install rebuildup/hoxay-plugins/plugins/sessions
# pre-release: append --ref release-0-13-0 (or a commit SHA)
# development:   herdr plugin link <repo>/plugins/sessions

# external clients invoke the binary directly — no herdr required:
<plugin_root>/bin/sessions capability
sessions create --native claude=<uuid> --objective-ref ticket://123
sessions adopt --from conversations --provider claude --session-id <uuid>
sessions show ses_01J…
```

Normal install paths that already work:

- `herdr plugin install` / `herdr plugin link` — the plugin root's
  `bin/sessions` is directly callable.
- `pc-setup` `components/hoxay/plugin-set.sh` installs a pinned plugin
  set on managed machines; `sessions` joins that pin set through the
  pc-setup release flow.
- The Agent Router resolves the CLI automatically
  (`AGENT_SESSIONS_CLI` → PATH → plugin root `bin/`, `.exe` preferred
  on Windows) — session recording starts working on `agent task run`
  with no extra configuration. When the CLI is absent, unpinned
  dispatch proceeds without a session record; pinned `sessionId`
  dispatch still fails closed.
- hoxay discovers the plugin through `plugin_list`/`plugin_call`.

State lives in `<state dir>/state.json` + `archive.json` (+ `archive.d/`
spill files), resolution `--state-dir` → `SESSION_STATE_DIR` →
`$XDG_STATE_HOME/hoxay/session` → `~/.local/state/hoxay/session`
(`%LOCALAPPDATA%\hoxay\session` on Windows). `HERDR_PLUGIN_STATE_DIR` is
deliberately not honored — the
ledger must resolve identically for plugin-runtime and direct-CLI
callers. No daemon, no background index, no transcript scanning.

Contract tests: `tests/sessions-native.test.ts` (isolated state dir
only — no herdr session is touched). Real-machine RC evidence:
`docs/research/session-v1-rc-verification.md`,
`docs/research/session-convergence-rc-verification.md`,
`docs/research/session-residual-rc-verification.md`,
`docs/research/session-platform-verification.md`.

## Migrating existing history (#475)

`scripts/session-migrate.ts` bulk-drives `adopt` over the Agent Router
task store (`~/.local/state/agent/tasks`) and the conversations index
— dry-run by default, `--apply` to execute, safe to re-run
(deduplicates). herdr `agent_session` values are adopted per session
with `adopt --from herdr`. Evidence:
`docs/research/session-adopt-migration-verification.md`.
