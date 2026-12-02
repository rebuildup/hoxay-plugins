# Session convergence RC verification (program #491 / issue #495)

Real-machine verification of the converged persistent session management
(`herdr-plugins.session/v1` + `rebuildup.sessions`) across hoxay-plugins,
dotfiles Agent Router, and hoxay GUI. All real-herdr evidence was produced
inside the isolated herdr session `rc495`
(`scripts/herdr-isolated.sh rc495`, root `/tmp/herdr-iso-rc495`, plugin
state under its `xdg-state`), never against the live session.

Binaries under test: `sessions`/`handoff` debug builds from the
`hoxay-plugins-495` worktree (`target/debug`), Agent Router from
dotfiles worktrees `283`/`285`/`287` (the RC found and fixed three real
defects — see "Defects found").

## Proof matrix

| Proof item | Result | Evidence |
| --- | --- | --- |
| 実セッションの継続 (native resume) | PASS | task `task-2026-12-02T16-52-16-469Z-10c4f02c`: worker lost → `continue-plan` native binding (`omp` namespace, herdr `agent_session`) → `omp --resume` worker `worker-10c4f02c-omp-rb2022` completed generation 2 on the SAME `ses_01M8VTQRGVP812PYZ6KXWF1MXE` (sessions `show` execution seq 2, `note: native resume of task …`) |
| ハーネス間移管 (portable transfer) | PASS (mechanism) | task `task-2026-12-02T17-12-41-089Z-dc07989f` / `ses_01M8VVX342EWF60QKKBQ60WHQC` (0 bindings): `continue-plan` → top-level `portable_context_refs` → `handoff create` (`portable_context`) → fresh worker `worker-dc07989f-omp-t327dc` received the materialized preamble + continue prompt on screen; handoff record `ho-mx6f6dvo-057b2543` settled `delivered`. The provider then rejected the turn with HTTP 413 → task classified `context` and failed closed (see "Known limitation") |
| 並列 adopt | PASS | 12 concurrent `sessions adopt` calls on identical external refs → exactly one `ses_01M8VRQ6EZAGJK4VKAC982MN2Y`, 11 responses `deduplicated: true` |
| 誤操作拒否 (fail-closed) | PASS | `adopt --into` missing id / well-formed-but-absent id / stale revision (999 → `stale_revision`) / binding conflict / `session_closed` all rejected; archived sessions reject mutations with `session_archived`; Router-side pinned-adopt contract violation now raises `ContractError` instead of silently re-dispatching (dotfiles#279) |
| 長期保存 (archive) | PASS | 2010-session synthetic store: cap enforced at 2000 live / 5000 archived; `show`/`history`/reverse lookups resolve archived ids; 5012 archive run reported `dropped_total: 13` honestly; `list` 0.03 s, `list --archived` 0.12 s, `adopt` 0.18 s at 2000 sessions |
| 既存履歴互換性 | PASS | `scripts/session-migrate.ts --apply` adopted 234 router tasks; re-run deduplicated all 234; pre-#493 `state.json`/`archive.json` read paths unchanged for live sessions |
| 性能非劣化 | PASS | read latencies at 2000 sessions are spawn-bound (~10–200 ms), no daemon added; state file stays a single JSON document per tier |

## Journal / fencing behavior observed

- A portable transfer whose prompt could not be confirmed left the
  `prompt-send` journal effect pending; `agent task resume` refused replay
  with "unreconciled side effect(s) … UNKNOWN — reconcile externally"
  (fail-closed by design). External reconciliation via
  `journalPostEffect(outcome=failed)` — justified because the prompt was
  typed into omp's onboarding wizard, not an agent turn — unblocked the
  next resume.
- After a failed transfer the attempt record pointed at the dead transfer
  pane (`w9:p3`); `handoff create` requires a live source pane, so the
  retry failed closed until the pane ref was restored to the surviving
  source pane (`w9:p1`). Noted as an edge case: repeated portable retries
  after worker-pane loss need the original surface pane to survive.

## Defects found by this RC (all fixed)

1. **dotfiles#283 → PR #284 (merged)**: resume/transfer worker names were
   35–36 chars (`worker-${taskId.slice(0,8)}-…` used the shared
   `task-202…` prefix, not the unique uuid tail) → herdr
   `invalid_agent_name` → both resume paths silently fell through to
   fail-closed "worker not present". Fixed with `taskWorkerName()` =
   uuid tail + 1-char kind + 5-char rand (≤31 chars).
2. **hoxay-plugins#495 (this branch)**: `continue-plan` only emitted
   `portable_context_refs` inside `resume[]` entries, so a binding-less
   session (`resume: []`) made portable context unreachable exactly when
   cross-harness transfer is needed. Fixed by also emitting a top-level
   `portable_context_refs` (session `handoff_record`/
   `conversation_session` external refs); contract §continue-plan
   documents it; dotfiles consumer fix is dotfiles#285 → PR #286.
3. **dotfiles#287 → PR #288**: `startCandidateWorker` dropped `spec.env`
   for herdr resume workers — `agent start` has no env channel and the
   pane split is the only place worker env can be set, so resume-spawned
   omp workers ran without `OMP_SKIP_SETUP` and stopped at the
   first-run onboarding wizard. Fixed by passing `env` through
   `createPane` (rex adapter intentionally ignores pane env).

## Known limitation

- The portable-transfer turn itself was rejected by the provider
  (groq `openai/gpt-oss-120b`, HTTP 413 request-too-large / proxy body
  limit) after successful delivery. The Router classified it `context`
  and failed the task honestly — delivery semantics are proven; very
  large portable contexts may exceed provider body limits. No contract
  change implied; consumers should treat provider capacity as orthogonal
  to transfer correctness.

## Environment notes

- `omp.openrouter-free`/`openrouter-free` routes reject task dispatch
  (ambient credential in argv); `omp.kilo` failed "No API key found"
  (profile/credential resolution); `omp.groq` via Infisical
  `GROQ_API_KEY` (`infisical-key.sh`) worked end-to-end.
- opencode adapter is not supported by `agent task run` (omp adapter
  only); cross-HARNESS transfer in the strictest sense (omp → claude
  etc.) remains covered by contract/tests but was not exercised with a
  second live harness in this RC — only omp→omp-across-workers portable
  transfer ran on real machines.
