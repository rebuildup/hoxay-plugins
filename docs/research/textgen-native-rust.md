# Research: native Rust port of rebuildup.textgen (Issue #331)

Implementation + verification record for porting `plugins/textgen`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`secrets-native-rust.md` (#327), `checkpoints-native-rust.md` (#328),
`automations-native-rust.md` (#329), `artifacts-native-rust.md` (#325),
`controls-native-rust.md` (#324), `machines-native-rust.md` (#326),
`handoff-native-rust.md` (#330).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/textgen/bin/textgen` (committed, macOS arm64) | manifest argv is `./bin/textgen`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/textgen/src/{cli,model,config,input,output,prompts,providers,pluginroot,quota,agent,guards,generate,api,gitcontext,watch}.rs` | contract `herdr-plugins.textgen/v1` (unchanged); version `0.8.0` |
| TUI | `plugins/textgen/src/tui.rs` | contract `herdr-plugins.tui/v1`; flows run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation |
| shared socket/client helpers | `crates/herdr-client` | `next_metadata_seq` fix (see §3.7) benefits every plugin calling `pane.report_metadata` |
| TS implementation | deleted (`plugins/textgen/src/*.ts` ×13, `package.json`, 4 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`) run
`./bin/textgen …`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.textgen/v1` is
unchanged; `plugins/textgen/README.md` was updated to the
`./bin/textgen` invocation.

Sibling-plugin resolution keeps the TS discovery order via the shared
`pluginroot` module (#337): explicit override → sibling of
`HERDR_PLUGIN_ROOT` → `herdr plugin list`. `rebuildup.git` (git-context
adapter, `herdr-plugins.git/v1`) and `rebuildup.usage` (soft quota
dependency, `herdr-plugins.usage/v1`) resolve identically whether they
are still TypeScript or already native; sibling CLIs are spawned with
`--socket`/`--session` forwarded.

## 2. Contract parity evidence

- `tests/textgen-native.test.ts` — 21 spawn-based contract tests:
  capability envelope (contract/tasks/providers/integrations/config),
  help/usage errors, agent-path generate (workspace.create →
  agent.start → agent.prompt `wait.until:[idle,done,blocked]` →
  agent.read `recent`/`strip_ansi` → workspace.close, marker
  extraction), `agent_blocked`/`agent_read_failed` honesty,
  `input_missing_field`/`input_unknown_field` validation, `--raw`,
  api path over a loopback HTTP fixture + non-loopback endpoint
  rejection, git-context via the sibling git fixture (+ structured
  `git_unavailable`), config show/set/add/remove roundtrips, watch
  JSONL (trigger→generate→metadata, subscribe-error deferral,
  target-conflict sync failure), quota guard block/pass, and the
  non-TTY `tui` plain-list fallback.
- `scripts/diff-textgen.ts` — TS↔Rust parity harness. `git archive`s
  `plugins/textgen` + `packages` at the pinned pre-removal commit
  (auto-detected via `--diff-filter=D`, overridable with
  `--ts-commit`), builds per-side config/state dirs seeded with
  identical `config.json`, runs identical argv against per-side fake
  herdr sockets (agent manifests, workspace/agent lifecycle, pane.read,
  pane.report_metadata, plugin.pane.open, events.subscribe with scripted
  event streams), fixture sibling plugins (`rebuildup.git`,
  `rebuildup.usage`), a shared fixture git repo, and a loopback HTTP
  server for the api path. Deep-compares exit/stdout/stderr/socket-call
  sequences after normalizing volatile values (timestamps, tmp paths,
  generated agent names, `seq`, elapsed_ms). Result: **104/104
  comparisons identical** across meta/help, config, generate-errors,
  generate-agent, generate-api, git-context, generate-git, watch,
  quota, and tui scenarios. Re-run: `bun scripts/diff-textgen.ts`
  (`--only <label>` filters steps before execution).
- `cargo build/clippy -p textgen` — clean, zero warnings.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help text names `textgen` instead of
   `bun run src/cli.ts` (normalized by the harness).
2. **TUI mutation path**: in-process CLI domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes (ADR-0036 pattern, same as secrets #327 /
   checkpoints #328 / automations #329 / handoff #330).
3. **Transport-failure text**: node `connect ENOENT <path>` vs Rust
   `io:`/`os error 2` wording — runtime-specific, normalized; RPC
   error codes pass through verbatim.
4. **Timestamp normalizer**: timestamps are occurrence-indexed per
   JSON path (`<ts:path#n>`), not value-versioned like the handoff
   harness. Every emitted timestamp field is a fresh `now()` on both
   runtimes; value-versioning desynchronizes when one side's two emits
   collide within the same millisecond while the other's do not
   (observed in `watch-next-prompt`). Occurrence indexing keeps the
   real semantics — the nth emission must carry the nth label —
   without depending on clock granularity, and still catches missing,
   extra, or reordered emissions.
5. **`pane.report_metadata` `seq`**: wall-clock-derived per side;
   normalized to `<volatile>` (same treatment as the checkpoints
   harness).

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`SocketTransport` over-resolved the target**: the Rust port ran
   the strict `resolve_target` even when `--socket` was explicit, so
   `--socket X` + ambient `HERDR_SOCKET_PATH=Y` failed with
   `target_conflict` where TS `options.socketPath ??
   resolveSocketPath({session})` uses the explicit path verbatim and
   only resolves (without the mutation flag) when unset. Fixed in
   `agent.rs`.
2. **Agent error envelopes dropped detail fields**: TS `fail()` extras
   carry `{kind}` on `agent_start_failed` and `{agent}` on prompt /
   blocked / read failures; the Rust port emitted bare
   `{code,kind,message}`. Fixed via `agent_fail_details`.
3. **Help text indent**: the `tasks:` line carried two leading spaces
   vs TS column 0.
4. **`js_path_resolve` emitted `//`**: the RootDir component was pushed
   as a `"/"` element then joined with `/`, producing `//var/…` in the
   `git_unavailable` message. Rewritten to track absoluteness
   separately.
5. **Watch scope-join deadlock**: the signal-watcher thread only
   exited when `WATCH_STOP_REQUESTED` was set (SIGINT/SIGTERM); normal
   exits (stream end, `--once`, `--max-triggers`) parked forever in
   `std::thread::scope` join. Added a `loop_done` flag the watcher also
   honors.
6. **Subscribe ack failure was a CLI failure**: TS
   `subscribeAgentEvents` returns the subscription synchronously and
   ack errors surface inside `watchNextPrompt` as a `watch.error`
   event (exit 0); the Rust port propagated `subscribe_agent_events`
   errors as CLI failures. Target *resolution* stays synchronous
   (TS `socketFor` throws before subscribing) — the port now resolves
   eagerly, then defers subscribe errors into the
   `watch.error`/`watch.stopped` emit path.
7. **`next_metadata_seq` returned the previous seq** (shared
   `crates/herdr-client`): `AtomicU64::try_update` resolves to the old
   value, so the first `pane.report_metadata` sent `seq: 0` on every
   Rust plugin. Now loads the stored value after the update. This is
   a cross-plugin fix — any plugin calling `report_pane_metadata`
   benefits.
8. **`CommandError::Target` message prefix**: Rust `Display` emits
   `code: message`; TS `err.message` is the bare message (the code is
   a separate field). `cli.rs` now maps target errors to `.message`
   for watch subscribe/metadata paths.
9. **Harness-side fixes (not port bugs)**: `--only` now filters steps
   *before* execution (previously ran the whole suite including
   long-lived watch scenarios); the generated-agent-name scrubber is
   scoped to the six task slugs so doc paths like
   `0018-textgen-api-credential-boundary.md` no longer match; fixture
   git plugin carries the real `herdr-plugins.git/v1` contract shapes.

## 4. OS / environment verification matrix

| surface | macOS arm64 | Linux | Windows |
| --- | --- | --- | --- |
| CLI contract tests (21) | verified | unverified | unverified |
| TS↔Rust parity (104) | verified | unverified | unverified |
| clippy | clean | clean (cross-check in PR gates) | n/a |
| committed binary | `plugins/textgen/bin/textgen` | none yet (#315) | none yet (#315) |

Real-herdr verification is deferred to the fixed-RC comprehensive pass
(#298); all socket interactions in tests go through fakes.
