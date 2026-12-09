# Research: native Rust port of rebuildup.controls (Issue #324)

Implementation + verification record for porting `plugins/controls`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan `docs/research/native/wave2-migration-plan.md`
(§3.1, W2-A tranche, C1). Wave-1 references: `inbox-native-rust.md`,
`machines-native-rust.md`.

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315). The socket transport itself is
cross-platform (`crates/herdr-client` maps the logical socket path to a
Windows named pipe on win32).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/controls/bin/controls` (committed, macOS arm64) | manifest argv is `./bin/controls`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/controls/src/{cli,agentapi,commands,identity,launch,capability}.rs` | contract `herdr-plugins.controls/v1` (unchanged); version `0.6.0` |
| TUI | `plugins/controls/src/{tui,tui_model}.rs` | contract `herdr-plugins.tui/v1`; mutations run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation, the self-respawn pattern flagged for removal in #312's class of defects |
| shared socket/client helpers | `crates/herdr-client` | target resolution, NDJSON RPC, snapshot normalization |
| shared TUI safety | `crates/tui` (`safety.rs`) | `sanitize_display`/`bound_text` on untrusted render paths |
| TS implementation | deleted (`plugins/controls/src/*.ts`, `package.json`, 4 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`) run
`./bin/controls tui main|open`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.controls/v1` is
unchanged; `docs/contracts/integrity/controls-v1.md`, `docs/specs/integrity/controls.md`
references, and `plugins/controls/README.md` were updated to the
`./bin/controls` invocation.

## 2. Contract parity evidence

- `tests/controls/native.test.ts` — 24 spawn-based contract tests
  against `tests/harness/fake-herdr.ts` (in-process NDJSON socket
  server recording every request): capability shape, usage errors,
  every `agent.*` command's wire params (`wait.until`/`timeout_ms`,
  `send_keys.keys`, `read.strip_ansi`, `agent.start` args), generation
  guards (`stale_generation` before mutation), blocked-agent honesty
  (`requires_interactive_input`, prompt never sent), launch-option
  failures before `agent.start`, RPC/transport error kinds, and the
  non-TTY `tui` fallback + `open` → `plugin.pane.open`.
- `tests/controls/diff.ts` — TS↔Rust parity harness modeled on
  `diff-machines.ts`. `git archive`s `plugins/controls` + `packages`
  at the pinned pre-removal commit, runs both implementations against
  the SAME fake herdr socket with per-side isolated state/config dirs,
  and deep-compares normalized stdout **and stderr**, exit codes, and
  the recorded `{method, params}` socket-call sequence (wire-level
  parity, not just rendered output). Result: **92/92 comparisons
  identical** across 17 scenarios (usage-errors ×33, capability,
  send/command/wait/interrupt/read/rename, start incl. resume paths,
  RPC/snapshot/prompt/start error injection, unreachable socket,
  tui-non-tty ×3). Re-run: `bun tests/controls/diff.ts`.
- `cargo test/clippy/fmt -p controls` — clean.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **`read --no-strip-ansi`**: the pinned TS listed the flag in
   `parseCommandArgs`' value-flags set, so it could never land in
   `flags` — the flag always exited 2 ("requires a value") or was
   silently ignored, contradicting `docs/contracts/integrity/controls-v1.md`
   ("`--no-strip-ansi` forces `strip_ansi` off"). The Rust port
   implements the documented boolean flag (`strip_ansi:false` on the
   wire). Parity steps for it are excluded; contract coverage lives in
   `tests/controls/native.test.ts`.
2. **Invocation strings**: usage/help/fallback text names `controls`
   instead of `bun run src/cli.ts` (normalized by the harness).
3. **Transport-error text**: `connect ENOENT <path>` (node) vs
   `io: …` (Rust) — runtime-specific, normalized; `kind:
   session_unreachable` is the contract surface.
4. **TUI mutation path**: in-process domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes (the #312-class improvement, not a divergence in
   observable contract).

## 3. Bugs found by review/parity (all fixed before landing)

1. **RPC error message prefix.** TS `HerdrRpcError.message` is
   `"<code>: <message>"`; the first Rust cut emitted the bare upstream
   message. `agent_failure` now formats `code: message` — stderr text
   matches the pinned contract (found by the diff harness).
2. Dead code (`payload_str`, `as_record`) and clippy warnings
   (collapsible match, needless range loop, redundant closure) cleaned.

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/controls` |
| Linux | not verified | no binary; `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315; named-pipe transport path exists but is unexercised |
| live herdr session | not exercised | all evidence is fake-socket; live `agent.*` verification is a #298 RC item (same gap the TS implementation had) |

## 5. Performance

controls is socket-bound: every command is `agent.get` +
`session.snapshot` + one `agent.*` call (plus `agent.start`'s internal
readiness wait). The port removes the Bun startup (~hundreds of ms per
invocation) and — inside the TUI — the per-operation CLI subprocess
spawn the TS implementation paid for every mutation. No absolute-budget
claim is made here; Wave-2 gate assessment is #295/#298.

## 6. Known limitations / follow-ups

- Linux/Windows binaries, signing, arch selection: #315.
- Committed-binary freshness / reproducible-build identity: #316
  (overlaps #322 CI gate).
- Structured dialogs remain honestly `unsupported` (herdr#6196) — the
  `capability.dialogs` table is unchanged.
- `--no-strip-ansi` divergence above is a contract-doc-faithful fix,
  not a regression; noted for reviewers.

## 7. Rollback

`herdr plugin install … --ref release-0-12-0` restores the TS
generation. The plugin keeps no durable state, so there is no on-disk
schema to migrate; the TS sources remain recoverable at the parent
commit of the removal commit on this branch.
