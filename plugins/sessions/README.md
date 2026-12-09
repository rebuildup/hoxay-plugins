# sessions

Keep working on the same task when the harness, worker, or machine
changes. `rebuildup.sessions` gives every logical task a durable `ses_`
id — independent of which agent runtime executed it — so the Agent
Router, `rebuildup.handoff`, the hoxay GUI, and you can all refer to
"the same work" across providers.

- Plugin ID: `rebuildup.sessions` · contract `herdr-plugins.session/v1`
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/sessions`
  (pre-release: append `--ref release-0-13-0` or a commit SHA;
  development: `herdr plugin link <repo>/plugins/sessions`)
- Runtime: committed prebuilt native binary (`bin/sessions`, Rust).
  No daemon, no background index, no transcript scanning — CLI + file
  state only.

## The problem this solves

![Continuing the same work across harnesses](../../docs/readme-assets/sessions/continue-across_harnesses.svg)

*Model diagram — native harness sessions stay harness-owned; the
`ses_` id is the durable layer that survives a harness switch.*

Without a shared id, a task's context lives inside one harness-native
session and is lost when that harness is replaced. With `sessions`,
each harness session becomes a **binding** on one durable id, so the
same work continues via native resume or a portable-context transfer.

## What a session id actually holds

![What a logical session id contains](../../docs/readme-assets/sessions/session-anatomy.svg)

*Model diagram — bindings say *how* to resume each harness;
executions record *what ran*; external refs are pointers the plugin
never dereferences; lineage keeps fork parents intact.*

## Lifecycle: dispatch → continue / transfer → settle → close

![Logical session lifecycle](../../docs/readme-assets/sessions/lifecycle.svg)

*Model diagram — `settle` (a handoff delivery verdict), a finished
model turn, and `close` (end of the session identity) are three
distinct events; only `close` produces `session_closed`.*

## The ledger in practice (CLI)

Captured against an isolated `SESSION_STATE_DIR` with the committed
`bin/sessions` binary — direct CLI operations demonstrating the
contract, not an Agent-Router-orchestrated run (fixture task/ids;
full transcripts and the regeneration scripts live in
[`docs/readme-assets/sessions/`](../../docs/readme-assets/sessions/README.md)).

```bash
# 1. The Agent Router adopts the task at dispatch — ses_ minted once.
sessions adopt --from agent-router \
  --task task-2026-12-03T09-12-44-101Z-a1b2c3d4 \
  --attempt 'omp.groq#openai/gpt-oss-120b##task-…' \
  --runtime herdr --route omp.groq
# → "id": "ses_01M8WT1M1YTSJ4YKNCT3ANJW9P", "revision": 1, "status": "active"

# 2. A native resume is observed → the harness binding is recorded.
sessions bind ses_01M8WT1M… --native omp=omp-sess-9f2c1d4e7a \
  --source observed --expected-revision 1
# → "revision": 2, bindings: [omp = omp-sess-9f2c1d4e7a]

# 3. Later — ask what can continue this work.
sessions continue-plan ses_01M8WT1M…
# → resume[0]: strategy native_resume via the omp binding,
#   portable_context_refs: [] — advisory only; sessions never launches work
```

Transfer to another harness keeps the **same** `ses_` id — the
Router records the handoff payload as an external ref, observes the
new execution, and binds the second harness:

```bash
sessions observe ses_01M8WT1M… --runtime herdr --route claude \
  --external handoff_record=ho-mx6f6dvo-057b2543 \
  --expected-revision 3
sessions bind ses_01M8WT1M… --native claude=4f8a2c1e-9b7d-… \
  --source observed --expected-revision 5
# → one ses_ id, two native bindings, full execution history
```

## See it running

The continue/transfer path above, executed for real against an
isolated ledger (`SESSION_STATE_DIR`, fixture Router ids): dispatch
adopts the task as a `ses_` id, `continue-plan` resumes through the
`omp` binding, the handoff record lands as an external ref, and
`bind` attaches the `claude` harness — one `ses_` id, two bindings:

![sessions show after transfer](../../docs/readme-assets/sessions/show_compact.png)

*Actual `bin/sessions` run — `show` reports both native bindings and
the full execution history on the same logical session.*

Settle closes the ledger entry while `fork` keeps a branch open —
`list` shows the closed parent (2 bindings, 4 executions) beside its
active fork:

![settle, fork and list](../../docs/readme-assets/sessions/settle.png)

The fail-closed guards that make the ledger safe to trust
(`expected-revision` is the compare-and-swap revision):

![session_closed and stale_revision refusals](../../docs/readme-assets/sessions/guards.png)

*Actual CLI output — real `bin/sessions` run, fixture state.*

The hoxay GUI consumes the same contract via `plugin_call`: a
right-panel **Sessions** surface lists logical sessions per machine,
expands bindings/executions/external refs, and jumps to the live pane
when a `herdr.agent_session:` binding still resolves. GUI mutations
are limited to a local allowlist — `close` and `fork` — each gated by
the plugin's advertised `mutation_commands` ∩ `commands`, confirmed
in-dialog, and CAS-guarded where the contract requires it (`close`
carries `--expected-revision`; `fork` is create-class). Everything
else stays read-only: agents and the CLI own the rest.

![hoxay Sessions surface](../../docs/readme-assets/sessions/gui_surface.png)

*Fixture render of the real `SessionsSurface` component (hoxay story
harness, fixture data) — not a live application workflow. A live
hoxay capture driving the real `plugin_call` path is unverified.*

Longer CLI transcripts (`cli-01`…`cli-07`) are terminal-text
re-renders kept as technical evidence under
`docs/readme-assets/sessions/`; they regenerate via `capture.sh` +
`render.py` in that directory.

## Install / invoke

```bash
herdr plugin install rebuildup/hoxay-plugins/plugins/sessions
<plugin_root>/bin/sessions capability        # external clients: no herdr needed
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
  on Windows). Session recording starts on `agent task run` with no
  extra configuration; when the CLI is absent, unpinned dispatch
  proceeds without a session record while pinned `sessionId` dispatch
  still fails closed.
- hoxay discovers the plugin through `plugin_list`/`plugin_call`.

State lives in `<state dir>/state.json` + `archive.json` (+ `archive.d/`
spill files), resolution `--state-dir` → `SESSION_STATE_DIR` →
`$XDG_STATE_HOME/hoxay/session` → `~/.local/state/hoxay/session`
(`%LOCALAPPDATA%\hoxay\session` on Windows). `HERDR_PLUGIN_STATE_DIR`
is deliberately not honored — the ledger must resolve identically for
plugin-runtime and direct-CLI callers.

## State preservation and fail-closed

The live store caps at 2000 sessions, but cap eviction **archives**
full records rather than deleting them. `archive.json` holds up to
5000; beyond that, records spill to unbounded `archive.d/<id>.json`
files, so nothing archived is ever dropped. Ids pinned by the Router,
handoff records, or the GUI keep resolving (`archived: true`) instead
of dangling. Every mutation also lands in an append-only event log —
`sessions history` reconstructs the full lineage of a `ses_` id.

Every mutation carries `--expected-revision` (compare-and-swap): a
stale writer gets `stale_revision`, a second binding for the same
harness slot gets `binding_conflict`, and any write after `close`
gets `session_closed`. Reads always resolve; only mutations refuse.
`sessions` records intent and identity — it never verifies that a
harness is still alive, never launches work, and never stores
transcripts or payloads.

## Responsibility boundaries

| Component | Owns | Does not own |
| --- | --- | --- |
| **sessions** (this plugin) | `ses_` identity, native bindings, execution observations, fork/transfer lineage, adopt/migration records | routing, execution, transcripts, payloads, liveness verdicts |
| **herdr** | PTYs, workspaces, tabs, panes, agents, worktrees — the only execution truth | logical session identity |
| **Agent Router** (dotfiles) | route selection, task/attempt records, dispatch, resume/transfer orchestration, pinned `sessionId` | session identity itself — it *consumes* `ses_` ids |
| **handoff** | context payload references, transfer records, delivery settle (`delivered`/`failed`) | session identity |
| **conversations** | provider transcript indexing/search | session identity (its keys are adoptable refs) |
| **hoxay** | GUI consumption of the contract (list/show, pane navigation, allowlisted `close`/`fork` mutations) | sessions, providers, orchestration |
| **Mace** (optional, future) | marker-grade governance: ownership epochs, terms/leases, mailbox | nothing yet — pre-M0; sessions vocabulary is aligned so a later mapping needs no v1 break |

## Contract, spec, and evidence

- Contract: [`docs/contracts/continuation/session-v1.md`](../../docs/contracts/continuation/session-v1.md)
- Spec: [`docs/specs/continuation/session.md`](../../docs/specs/continuation/session.md) ·
  ADR-0040 (identity model), ADR-0041 (persistence/resume)
- Contract tests: `tests/sessions-native.test.ts` (isolated state
  dir only — no herdr session is touched)
- Real-machine RC evidence:
  `docs/research/sessions/v1-rc-verification.md`,
  `session-convergence-rc-verification.md`,
  `session-residual-rc-verification.md`,
  `session-platform-verification.md`

## Migrating existing history

`scripts/session-migrate.ts` bulk-drives `adopt` over the Agent Router
task store (`~/.local/state/agent/tasks`) and the conversations index
— dry-run by default, `--apply` to execute, safe to re-run
(deduplicates). herdr `agent_session` values are adopted per session
with `adopt --from herdr`. Evidence:
`docs/research/sessions/adopt-migration-verification.md`.
