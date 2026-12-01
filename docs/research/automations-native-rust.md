# Research: native Rust port of rebuildup.automations (Issue #329)

Implementation + verification record for porting `plugins/automations`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`secrets-native-rust.md` (#327), `checkpoints-native-rust.md` (#328),
`artifacts-native-rust.md` (#325), `controls-native-rust.md` (#324),
`machines-native-rust.md` (#326).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315). The launchd/systemd/schtasks adapter
code is ported for all three OS families, but only the launchd path is
exercised end-to-end (and only its read-only `status` probe against the
real OS — see §2).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/automations/bin/automations` (committed, macOS arm64) | manifest argv is `./bin/automations`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/automations/src/{cli,model,state,registry,execute,scheduler,hook,events}.rs` | contract `herdr-plugins.automations/v1` (unchanged); version `0.8.0` |
| TUI | `plugins/automations/src/tui.rs` (~5.2k lines, monolithic ratatui app) | contract `herdr-plugins.tui/v1`; reads/mutations run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation |
| shared socket/client helpers | `crates/herdr-client` | target resolution, NDJSON RPC, snapshot normalization |
| TS implementation | deleted (`plugins/automations/src/*.ts` ×11, `package.json`, 4 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`, and all 22
`[[events]]` hooks) run `./bin/automations …`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract
`herdr-plugins.automations/v1` is unchanged;
`plugins/automations/README.md` was updated to the
`./bin/automations` invocation.

`capability.hook_entrypoint` now advertises `"./bin/automations hook"`
(the full manifest argv) instead of the TS `"src/hook.ts"` file path —
a runtime-mechanical change normalized by the parity harness; the
field's contract role ("what herdr invokes per `[[events]]`") is
preserved.

## 2. Contract parity evidence

- `tests/automations-native.test.ts` — 21 spawn-based contract tests:
  capability/usage envelopes, task CRUD + validation matrix
  (`unsupported_schedule` for webhook/event-reserved shapes, interval
  floor, once-must-be-future, fixed_time zone rules), enable/disable +
  `set-enabled` no-op honesty, `run-now` manual delivery via
  `agent.prompt`, pane-destination vs launch-destination delivery
  (`workspace.create`/`tab.create`/`pane.split`/`agent.start`),
  unreachable-socket honesty (`socket_unavailable`, no fabricated run),
  `fire` occurrence semantics (`invalid_occurrence`, dedup returning
  the full stored run), `tick` summary shape, misfire `skip` declining
  late fires while `reconcile` materializes `missed` runs idempotently,
  hook → pending-mark → tick-drain event runs, `agent_status_changed`
  observed-status folding, `schedule status` honest reporting without
  install, `watch` arg validation, non-TTY `tui` plain list, `tui open`
  `plugin.pane.open` pinning + transport-failure honesty, and
  session/socket namespacing.
- `scripts/diff-automations.ts` — TS↔Rust parity harness. `git archive`s
  `plugins/automations` + `packages` at the pinned pre-removal commit
  (auto-detected via `--diff-filter=D`, overridable with `--ts-commit`),
  builds per-side state dirs seeded with identical registries (once /
  interval-missed / event tasks plus a pre-existing run history record),
  runs identical argv against per-side fake herdr sockets, and
  deep-compares exit/stdout/stderr/socket-call sequences after
  normalizing volatile values (task/run ids, timestamps, tmp paths,
  session-key canonicalization differences, transport error kinds,
  `hook_entrypoint`). Result: **183/183 comparisons identical** across
  usage errors, capability, CRUD, update validation, enable/disable,
  delete, runs listing (stored + derived missed), reconcile, fire
  (execute + dedup + invalid occurrence), tick, watch validation,
  schedule status, hook event marks, agent-status folding, tui open /
  plain-list, and the error matrix. Re-run:
  `bun scripts/diff-automations.ts`.
- `cargo test -p automations` — scheduler adapter unit tests via the
  `CommandRunner` fn-pointer seam (restores the fake-runner coverage
  the retired TS suite had): launchd plist contents + bootstrap call +
  loaded/stale/missing status, systemd service+timer units +
  `enable --now`, schtasks `/create /sc minute`, unsupported-platform
  honesty. `cargo build/clippy -p automations` — clean, zero warnings.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help text names `automations` instead
   of `bun run src/cli.ts` (normalized by the harness).
2. **`hook_entrypoint` capability value**: `"./bin/automations hook"`
   replaces `"src/hook.ts"` — same role, new runtime (normalized).
3. **Transport/spawn error text**: node `connect ENOENT <path>` /
   `posix_spawn` vs Rust `io:`/`os error 2` wording — runtime-specific,
   normalized; structured `kind:` fields are the contract surface.
4. **Transport-failure `kind` in `tui open`**: node leaks the errno name
   while the Rust port reports the generic `pane_open_failed` for
   non-RPC failures — normalized in the harness; RPC error codes pass
   through verbatim on both.
5. **Session-key canonicalization**: TS `sessionKeyFor` falls back to
   `path.resolve` when `realpathSync` fails on the socket inode under
   Bun; Rust `canonicalize` resolves `/var` → `/private/var` on macOS.
   The session *namespacing contract* is identical (hostname +
   canonical socket path); per-side keys legitimately differ and each
   side's state is seeded under its own key — normalized in harness
   fixtures.
6. **TUI mutation path**: in-process CLI domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes (ADR-0036 pattern, same as secrets #327 /
   checkpoints #328).

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`set_task_enabled` materialized the wrong scope**: the Rust port
   called `materialize_missed(registry, None, …)` — materializing
   missed occurrences for **all** tasks — where TS scopes to
   `{taskId}`; it also ran materialization before the no-op
   early-return where TS returns first. Caught by the `runs`/`list`
   parity scenarios (a `missed` run appeared stored where TS only ever
   derived it lazily). Fixed in `registry.rs`; parity scenarios pin
   both the scoping and the early-return order.
2. **Test-side assertion mismatches (not port bugs)**: error envelopes
   go to **stderr** (not stdout `json`), `run-now`/`fire` execute paths
   return only the `{run_id, task_id, status}` delivery report (the
   full `RunRecord` appears on the deduplicated path and via `runs`),
   the seeded session key must match Rust `canonicalize`
   (`/private/var/…` on macOS) rather than the TS `path.resolve`
   fallback, `--session` must not pair with an ambient
   `HERDR_SOCKET_PATH` (fail-closed target resolution), and `tui open`
   transport failures surface on stderr. All corrected in
   `tests/automations-native.test.ts`.

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/automations`; launchd `schedule status` probe exercised read-only |
| Linux | not verified | no binary; systemd adapter code ported + unit-tested via fake runner, but `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315; schtasks adapter code ported + unit-tested via fake runner |
| `schedule install`/`uninstall` | intentionally not exercised | they mutate the real OS scheduler; parity covers `status` (read-only) and adapter internals via the injected `CommandRunner` seam |
| live herdr session | not exercised | all evidence is fake-socket; live verification is a #295/#298 RC item |

## 5. Performance

automations is I/O-bound by design: the plugin holds no clock and no
daemon — OS schedulers / opt-in `watch` call the idempotent
`tick`/`fire` path, and herdr calls `hook` per lifecycle event (mark
recording only, no socket work). The port removes the Bun startup per
CLI/hook invocation and — inside the TUI — the per-operation CLI
subprocess spawn (now in-process `cli::run_args`). Hook latency matters
most (22 manifest events fire it per herdr event); a native binary
strictly reduces that cost versus `bun run src/hook.ts`. The scheduler
adapters keep their external calls (`launchctl`/`systemctl`/`schtasks`)
unchanged — they are the no-daemon mechanism itself, not overhead. No
absolute-budget claim is made here; Wave-2 gate assessment is
#295/#298.

## 6. Known limitations / follow-ups

- Linux/Windows binaries, signing, arch selection: #315.
- Committed-binary freshness / reproducible-build identity: #316
  (overlaps #322 CI gate).
- The TUI is a single ~5.2k-line `tui.rs`; a `tui_model.rs`-style split
  (controls #324 pattern) is a candidate cleanup if it grows further —
  recorded here rather than as a new ticket since behavior is
  parity-verified.
- `schedule install`/`uninstall` remain unexercised against a real OS
  scheduler on any platform (by design — they mutate host state);
  first real install verification belongs to the #295/#298 RC pass.
- `webhook` schedules stay `unsupported_schedule` — upstream gap,
  ADR-0026, unchanged by the port.

## 7. Rollback

`herdr plugin install … --ref release-0-12-0` restores the TS
generation. Config schema, `state.json` schema, and the
`herdr-plugins.automations/v1` contract are unchanged, so task/run
state written under either implementation remains readable; the TS
sources remain recoverable at the parent commit of the removal commit
on this branch.
