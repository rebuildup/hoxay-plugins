# Spec: Automations plugin (`rebuildup.automations`)

Scheduled and event-triggered agent runs for herdr — the
standalone-plugin port of T3 Code's scheduled tasks / webhook
automations, adapted to herdr's no-daemon constraint.

Parent: #32 (Automations) / #22. Decomposition: #137 (T1, this doc +
ADR-0022/0023 + contract skeleton), #144 (T2 registry — implemented),
#145 (T3 firing/delivery — implemented), #146 (T4 event triggers —
implemented), #147 (T5 webhook — resolved as upstream gap, ADR-0026;
contract v1 finalized STABLE).

## Sources (upstream inventory — confirmed at t3code @ `9cc4018c`)

Verified against the pinned checkout during #137; the #32 research
comment's inventory is confirmed accurate:

- `packages/contracts/src/scheduledTask.ts` — schedule union
  (`interval`/`fixed_time`/`once`/`webhook`),
  `MIN_SCHEDULED_TASK_INTERVAL_MS = 60_000`, `TimeOfDay` HH:MM,
  `weekdays` 0=Sunday..6=Saturday, `once.runAt` ISO-with-offset,
  `ScheduledTaskThreadMode = new_thread | continue | fresh_session`,
  task fields (`enabled`, `nextRunAt`, `lastRunStatus`, `runCount`,
  `webhook` endpoint), run statuses
  (`never|running|succeeded|failed`), webhook signature
  (header/encoding hex|base64/prefix, HMAC-SHA256), filters ≤ 16,
  dedupe (replayKey 7-day, coalesceKey + window 10–3600 s default
  120 s), `maxDeliveryAgeMinutes` ≤ 24 h.
- `apps/server/src/scheduledTasks/` — `Schedule.ts`
  (`nextScheduledRunAt`: interval advances elapsed time incl. DST;
  fixed_time scans ≤ 7 days for weekday match; once must be future),
  `ScheduledTaskService.ts` (event-sourced runs, thread binding on
  first run), `webhook{Route,Filter,Template,Verification,Dedupe}.ts`,
  `RelayDeliveryProof.ts` (offline hold lives relay-side).
- MCP surface (`apps/server/src/mcp/toolkits/orchestrator/tools.ts`):
  `schedule_task` (create/update), `list_scheduled_tasks`,
  `delete_scheduled_task`, `run_scheduled_task_now`; webhook URLs
  returned only to run-authorized callers; read-only clients
  rejected.
- `docs/user/project-settings.md` — Scheduled tasks / Webhook
  automations sections (the issue's `docs/user/workflows.md`
  reference does not exist at the pinned revision).

## Model

### Task

`task_id`, `name`, `prompt`, `schedule`, `enabled`, `misfire`
(`skip`|`run_once`), `destination` (`pane` prompt-target or `launch`
surface+agent), `created_by`, timestamps, derived `next_run_at`,
`last_run_at`, `run_count`, `driver` coverage state. T2 adds the
enabled-window bookkeeping `enabled_at`/`disabled_at` (occurrences are
owed only while enabled; pause materializes owed missed runs before
the window closes) and `schedule_anchor_at` (interval grid origin —
`created_at`, advanced by #145 fires, reset on schedule `update`).
Full schema: `docs/contracts/generation/automations-v1.md`.

### Run

`run_id`, `task_id`, `trigger` (`schedule|manual|event|webhook`),
`scheduled_for` (occurrence instant; `null` for manual), `status`
lifecycle `scheduled → running → success|failed|skipped|cancelled|
missed`, timestamps, `destination_snapshot`, observed-only `result`,
`error`. Idempotency key `task_id + scheduled_for`.

### Schedules (v1)

| Type | v1 | Notes |
| --- | --- | --- |
| `interval` `every_ms ≥ 60000` | in | occurrences anchored at last fired; ≤60 s driver jitter |
| `fixed_time` `time_of_day` + `weekdays?` + `time_zone?` | in | zone defaults to host-local at evaluation, recorded on run |
| `once` `run_at` ISO+offset | in | past `run_at` at create → `invalid_schedule` |
| `webhook` | unsupported (ADR-0026) | rejected `unsupported_schedule` permanently in v1 — herdr has no inbound HTTP path; opt-in `serve` rejected (ADR-0002) |
| `event` | in (#146) | `on` + `filter` + `debounce_ms`/`cooldown_ms`/`max_fires`; fired by `[[events]]` hook marks drained on `tick`/`watch` |

### Firing architecture (ADR-0022) — implemented #145

The plugin holds no clock. Drivers invoke `tick` (scan due
occurrences → apply `misfire` → `fire` each) or `fire` directly:

- `schedule install|uninstall|status` — OS scheduler adapter,
  ONE entry per plugin → `automations tick --socket <abs>`:
  launchd `StartInterval=60` (`~/Library/LaunchAgents/
  rebuildup.automations.tick.plist` + `launchctl bootstrap`),
  systemd --user timer (`~/.config/systemd/user/
  rebuildup.automations.tick.{service,timer}`,
  `OnUnitActiveSec=1min`, `Persistent=true`), schtasks
  (`/sc minute /mo 1`). Unsupported platforms report
  `unsupported_platform`/`error` honestly — `watch` is the fallback.
- `watch [--interval SEC]` — opt-in foreground process: registers a
  pid-checked `watch` driver record, then loops the `tick` logic,
  sleeping until the next due occurrence capped at `--interval`
  (default 60 s, matching the OS tick floor). JSONL events; clean
  stop removes the driver record.
- `fire <task-id> --scheduled-for <ts>` — idempotent single-
  occurrence entrypoint; `ts` is validated against the schedule
  (`invalid_occurrence`), never trusted.

`tick` partitions unresolved due occurrences at the `deriveMissed`
cutoff (`now - MISSED_GRACE_MS`): inside grace → fire; past grace →
`misfire:"skip"` materializes `missed`, `misfire:"run_once"` fires
the most recent late occurrence once. The interval
`schedule_anchor_at` advances to the last fired occurrence only
after all earlier owed occurrences are resolved (missed
materialization runs first, excepting the firing key) — pre-anchor
occurrences can never silently drop out of the owed/missed
derivation.

### Delivery (ADR-0023) — implemented #145

- `destination.kind = "pane"` → `agent.get` liveness check +
  `agent.prompt` to the pane's live agent (T3 `continue` analogue);
  missing agent/pane → `destination_unavailable`.
- `destination.kind = "launch"` → surface resolves to a fresh shell
  pane (`new_workspace` → `workspace.create`, `workspace_id` →
  `tab.create`, `tab_id` → `pane.split` of the tab's first pane),
  then `agent.start` (`kind=destination.agent`,
  `args=launch_args`, 60 s readiness timeout) + `agent.prompt` with
  a brief prompt-registry retry (same race handoff execute handles).
  Optional `handoff_record_id` resolves context via
  `rebuildup.handoff` (invoke, never reimplement; no auto-handoff —
  ADR-0021 §6); `via:"handoff-execute"` is schema-reserved and fails
  `unsupported_destination` until implemented.
- Prompts carry the `[automations] scheduled task <task_id> ("<name>")
  run <run_id> — scheduled_for <iso>|manual run` provenance prefix.
- Run status observes API/agent-status results only; no PTY-text
  success fabrication. `destination_snapshot` records resolved
  fire-time identities.
- Preflight: `fire`/`tick`/`run-now` probe `session.snapshot` before
  creating run records — transport failure → `socket_unavailable`,
  no record fabricated. Post-record failures become honest `failed`
  runs (`destination_unavailable`, server error codes,
  `socket_unavailable`).
- `run-now` executes synchronously through the same delivery path
  (`scheduled` → `running` → terminal); manual runs always execute —
  they are the override for `misfire:"skip"` tasks.

### Event triggers (#146) — implemented

herdr `[[events]]` manifest hooks (the 22 hook-eligible dotted event
names in `PLUGIN_HOOK_EVENT_KINDS`, pinned upstream @ `e8d7d97`)
invoke `src/hook.ts` once per delivered event. The hook does no
socket work and no delivery — same contract as
`plugins/checkpoints/src/hook.ts` (ADR-0002): it appends a pending
mark (`event`, `received_at`, raw `data`) to the session registry,
capped at 500 with oldest-dropped counted in
`pending_events_dropped`. `pane.agent_status_changed` additionally
folds the observed `agent_status` into the latest delivered run on
that pane (`result.agent_status`/`agent_status_at` — observed only).

Marks drain lazily inside `tick`/`watch` (`prepareEventTick`):
matching marks (`on` + exact-match `filter` on extracted
`pane_id`/`tab_id`/`workspace_id`/`agent`/`agent_status` dimensions,
inside the task's enabled window) group into debounce bursts
anchored at the first mark; each burst fires one run with
`trigger:"event"` and `scheduled_for` = burst anchor — the same
`task_id + scheduled_for` idempotency key as clock occurrences.
`cooldown_ms`/`max_fires` decline bursts into honest terminal
`skipped` runs (`error.code` `cooldown`/`max_fires`). Event tasks
owe no clock occurrences (never `missed`, `fire --scheduled-for`
rejects them `invalid_occurrence`). Events herdr never delivers
never exist — `tick` reports `events.fired:0`, nothing is invented.

### Driver reporting (#145)

`driver.state` on task views derives from persisted driver records:
live `watch` pid → `watch`; installed OS entry → `os-scheduler`;
failed install → `install_failed`; dead pid/missing entry →
`stale`; none → `none`.

## v1 scope confirmation

**In**: interval/fixed_time/once schedules; task CRUD +
pause/resume (`set-enabled`)/run-now/delete/runs; idempotent fire,
misfire policy, missed-run lazy resolution; OS-scheduler + watch
drivers; pane/launch destinations; `event` schedules via manifest
`[[events]]` hooks (#146); CLI surface — implemented through #146,
contract finalized STABLE by #147.

**T2 registry semantics (#144, implemented)**:

- Occurrence math is deterministic and clock-injected
  (`plugins/automations/src/model.ts`): interval occurrences are
  `schedule_anchor_at + k·every_ms`; `fixed_time` resolves
  `HH:MM`+`weekdays`+IANA `time_zone` (host-local when absent) via
  `Intl`; `once` is a single ISO+offset instant that must be future
  at write time.
- Owed window = `[enabled_at, disabled_at ?? now]`; occurrences
  inside disabled periods are never owed. An occurrence becomes
  `missed` only after `MISSED_GRACE_MS` = 60 s — the documented
  driver jitter bound, so a just-passed occurrence a `tick` can
  still fire is not pre-judged.
- Reads (`list`/`get`/`runs`) derive missed occurrences lazily
  (`run_id:null`, `derived:true`, capped at 200/task with
  `missed_truncated`); `reconcile` and `set-enabled false`
  materialize them into real `missed` run records (idempotent).
- `run-now` records `trigger:"manual"`, `scheduled_for:null` and
  delivers synchronously (#145); manual runs never collide with the
  `task_id + scheduled_for` idempotency key.
- `delete` removes the task and all its run records; state is
  session-namespaced (`hostname + canonical socket path`) under
  `HERDR_PLUGIN_STATE_DIR/state.json` with the standard
  single-writer lock + atomic rename.

**Unsupported (schema reserved, rejected permanently in v1)**:
`webhook` (#147 / ADR-0026 — herdr has no inbound HTTP or tunnel
equivalent of T3 Connect, and an opt-in foreground `serve` listener
would violate the ADR-0002 no-daemon invariant; upstream gap
recorded, filing deferred — see §Upstream gap candidates). If herdr
ships an inbound path, `webhook` schedules can be designed without a
contract break.

**Out of v1**: multi-stage durable workflows and question/approval
orchestration (T3 orchestrator is a separate system; herdr composes
via explicit handoff `delegate`/`merge-back` invocations — revisit
only with a demonstrated unmet requirement). Autonomous, self-driving
multi-agent coordination is owned by rebuildup/mace (Concept v1.0 /
Technical Design v1.0); automations remains scheduled/triggered
individual operations and any mace interop is optional, never a
dependency; Issue/PR forge events
(requires polling clock or webhook inbound — both blocked/deferred);
inbound webhook triggers (`webhook` schedules and any `serve`-like
listener — upstream gap, ADR-0026); MCP `schedule_task` surface
(CLI-only v1; #30 decides exposure, soft non-blocking dependency);
automatic retry; store-and-forward offline queue.

## Honesty invariants

- No fabricated runs: transport failure at fire → error exit, no run
  record; occurrence resolves `missed` at next read.
- Driver coverage is reported (`driver.state` on tasks,
  `schedule status`): `none`/`install_failed`/`stale` are visible,
  never implied-armed (#145).
- `missed` is derived deterministically from schedule + run records +
  the enabled window; reads and writes agree (ADR-0002 path 1).
  Derived entries carry `run_id:null`/`derived:true`; materialized
  entries are real `missed` records — never `success`.
- Unsupported platform schedule expressions → `unsupported_schedule`
  per task in `schedule status`, not silent skipping.

## State, identity, locking

`HERDR_PLUGIN_STATE_DIR/state.json` + single-writer file lock +
atomic rename (ADR-0001). Session-namespaced like inbox (hostname +
socket path). Config under `HERDR_PLUGIN_CONFIG_DIR`. Nothing inside
the installed source tree.

## #60 / #30 boundaries (ADR-0023)

- project-scripts triggers run **scripts** in dedicated panes
  (ADR-0010); automations run **agent prompts/launches** — including
  `event` schedules, which observe agent/lifecycle status
  (`pane.agent_status_changed` → observed `agent_status` on runs)
  but never parse PTY text or fabricate statuses. Shared
  trigger-source gap (structured worktree/settle events) is one
  upstream candidate Issue serving both.
- MCP: CLI-only v1; `herdr-plugins.automations/v1` is the contract a
  future #30 `schedule_task` tool would consume.

## Upstream gap candidates (filing decided in #147 / ADR-0026)

1. herdr timer/scheduled plugin hook (retires OS/watch drivers).
2. Inbound webhook HTTP path / tunnel equivalent (blocks `webhook`;
   classified upstream-blocked in the feature ledger).
3. Structured worktree/settle events (shared with #60, #146).

**Filing decision (#147): none filed.** Prior herdrdev/herdr feature
requests — including #6199 (remote MCP / inbound HTTP) — were closed
by the rate-limit bot without maintainer review, so filing is
currently futile. The gaps remain recorded as known-declined; revisit
when upstream shows maintainer engagement or a concrete blocked use
case is demonstrated. ADR-0026 is the pointer of record.

## Non-goals

- Reimplementing herdr agent lifecycle, provider runtimes, Agent
  Router, or orchestration (AGENTS §1/§4).
- PTY-text parsing for run outcomes.
- Resident processes of any kind beyond user-started `watch`.
