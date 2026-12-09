# Verification evidence — session-v1 RC (Issue #479, Program #472)

Release-candidate verification for `herdr-plugins.session/v1` /
`rebuildup.sessions` v0.1.0: TUI coverage assessment, isolated-herdr
real-machine run, Agent Router interop e2e, wrong-session-operation
prevention, and performance non-regression.

Environment: macOS arm64, Bun 1.4.4, `sessions` debug build of this
branch (`cargo build -p sessions`), herdr 0.9.5 isolated named session
`scripts/herdr-isolated.sh verify479`, Agent Router bridge
`dotfiles script/agent/sessions.ts` @ `fc5c205` (dotfiles#275 merged).

All session state lived under `XDG_STATE_HOME=/tmp/ses-verify479/xdg`
(→ platform default `…/hoxay/session`); the user's real store was never
touched (an earlier draft of this run leaked six test records into
`~/.local/state/hoxay/session` before `XDG_STATE_HOME` was pinned; the
directory was created by that run and removed afterwards — the store
holds no pre-existing data).

## RC findings fixed in this ticket

Two defects were found by this verification and fixed before RC:

1. **State-dir split between caller classes.** `resolve_state_dir`
   honored `HERDR_PLUGIN_STATE_DIR` (rank 3). herdr injects that var
   per plugin invocation (`src/app/api/plugins/runtime.rs`
   `plugin_path_env` → `plugin_state_dir(plugin_id)`), so
   `plugin_call` callers (hoxay GUI) resolved
   `~/.local/state/herdr/plugins/rebuildup.sessions` while direct CLI
   callers (Agent Router, handoff, scripts) resolved the platform
   default `~/.local/state/hoxay/session` — two disjoint ledgers.
   Reproduced: `HERDR_PLUGIN_STATE_DIR=$P sessions create` wrote
   `$P/state.json`; `sessions list` without the var reported
   `total: 0`. **Fix:** `HERDR_PLUGIN_STATE_DIR` is no longer honored
   (`--state-dir` → `SESSION_STATE_DIR` → platform default); contract
   `session-v1.md` §State directory resolution, `cli.rs` usage, spec,
   and a regression test document the caller-independence requirement.
2. **Same-session duplicate bindings.** `bind` of a `(namespace, ref)`
   pair already `active` on the SAME session minted a second binding
   row (the uniqueness fence only rejects cross-session conflicts).
   **Fix:** re-bind refreshes `last_seen_at`/`cwd` in place —
   idempotent, no duplicate row; contract `bind` section updated
   (additive clarification, contract stays v1).

## Proof: 識別 (cross-harness / cross-environment identity)

One `ses_01M8V6988YPWPNGRHYXM93NGAM` carries:

- two provider native bindings at create
  (`provider_session=claude:uuid-aaa`, `provider_session=codex:thread-bbb`);
- an `observe` execution on `runtime=herdr, host=local` bound to the
  REAL isolated pane (`pane_id=w1:p1`, `workspace_id=w1`,
  `terminal_id=term_661a…` from `herdr pane list` under
  `verify479`);
- an `observe` execution on `runtime=rex, host=worker-01`
  (`surface.kind=agent_router`);
- `transfer` recording the move to the rex surface;
- `fork --relationship continue` → `ses_01M8V69PVM75SF8W01XQ0KXS44`
  with `parent{session_id, relationship:"continue"}` lineage.

`continue-plan` returns `resume[]` instructions only (native_resume
hints); the layer never launches — routing stays with the caller.

## Proof: 既存履歴の移行 (already evidenced, re-confirmed)

`docs/research/sessions/adopt-migration-verification.md` (#475): 230
real Agent Router task records adopted, idempotent re-run 230/230
dedup, sources untouched; conversations index entry adopted. Re-run
in this verification: `bun scripts/session-migrate.ts --apply`
against the same real stores → `applied: 230, deduplicated: 1`
(the conversations record from the earlier run), `total: 235`
sessions in the verify store.

## Proof: Agent Router 相互運用 (e2e)

`bun` script driving the REAL `dotfiles script/agent/sessions.ts`
bridge (`adoptTaskSession` / `observeTaskExecution`) against the
built `sessions` binary and the shared store:

```
adopt T1 -> ses_01M8V6CTEJC26ZDHZJ3YXYP2D4 valid: true
re-adopt T1 -> ses_01M8V6CTEJC26ZDHZJ3YXYP2D4 same: true
observe fallback -> true            # rex/worker-01 execution appended
adopt T2 pinned -> ses_01M8V6CTEJC26ZDHZJ3YXYP2D4 same session: true
ghost pin rejected: ContractError "pinned logical session … is not resolvable"
```

`show` confirms opaque `external_refs`
(`agent_router_task`/`agent_router_attempt` = task id / attemptKey
verbatim) and three executions (`herdr` local, `rex` worker-01,
`herdr` local). `sessions list --external agent_router_task=e2e-task-001`
and `--external agent_router_attempt=<key>` both reverse-resolve to
the session — the lookup hoxay/handoff rely on.

`adopt --from herdr --agent w1:p1 --kind id --value claude-native-xyz
--session verify479 --socket <isolated sock>` produced binding
`herdr.agent_session:mac /private/tmp/herdr-iso-verify479/…/herdr.sock`
→ `w1:p1:id:claude-native-xyz` (`source:"adopted"`); immediate re-adopt
returned `deduplicated: true` with the same session id.

## Proof: 誤セッション操作防止

All rejections verified against the live CLI (isolated store):

| attempt | result |
| --- | --- |
| `observe` with `--expected-revision 1` while at rev 3 | `stale_revision` (current_revision echoed) |
| `bind` a pair active on another session | `binding_conflict` (names owner session) |
| `observe`/`bind` after `close` | `session_closed` |
| router pinned `sessionId` that does not resolve | `ContractError`, fail closed (no substitute session) |
| re-`adopt` of identical refs | `deduplicated: true`, same session, no write |
| same-session re-`bind` of active pair | in-place refresh, no duplicate row |

Contract tests `tests/sessions/native.test.ts` (29 tests) cover the
same matrix plus malformed ids, caps, and state-dir resolution.

## Proof: 性能非劣化

Store: 235 sessions / 384,701-byte `state.json` (real migrated Agent
Router history + verification records). Median of 30 runs,
debug build:

| command | median |
| --- | --- |
| `list --limit 500` | 14.0 ms |
| `show` | 11.0 ms |
| `history` | 10.9 ms |
| `capability` | 3.3 ms |
| `observe` (mutating, lock+rename) | 12.2 ms |

Latency is process-spawn bound; there is no daemon, index service, or
background process. ≈1.6 KB/session → the 2000-record cap bounds the
file at ~3.3 MB, still trivial for whole-file reads. Non-regression
for existing plugins: sessions is a standalone crate with its own
state file; the only cross-plugin change on this train was handoff's
additive `logical_session` payload kind (#477) — no shared state,
lock, or hot path. `bun run validate:fast` green (see PR).

## TUI coverage assessment (#479 record)

`rebuildup.sessions` is an **agent/CLI contract surface** (ADR-0040):
its consumers are the Agent Router, sibling plugins (handoff payload
resolution), migration scripts, and the hoxay GUI (`plugin_call`,
hoxay#981/PR#982 merged). v1 spec scopes "TUI/human surfaces" to this
assessment. Human inspection paths that exist today: CLI
`list`/`show`/`history` and the hoxay Sessions surface.

Recorded in `docs/program/tui-coverage.json`: `tui_action: none`,
`interactive_tui: n/a` for all 12 commands — `n/a` per the ledger
legend means "not a human-interactive surface" (agent-facing ledger;
no interactive TUI planned for v1). GUI consumption is recorded as
`consumer:hoxay (#981)`. If a herdr-TUI browser is wanted later it is
a new ticket, not a v1 gap.

## RC determination

All program #472 proofs now have recorded evidence: 識別 ✓,
履歴移行 ✓ (#475 doc + re-run), Router 相互運用 ✓ (e2e above),
誤セッション防止 ✓, 性能非劣化 ✓. `tui-coverage.json`
`contract_status` → `stable`; feature-ledger `session-management`
verification updated and classification → `plugin`.
