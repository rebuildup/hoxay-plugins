# Research: native Rust port of rebuildup.artifacts (Issue #325)

Implementation + verification record for porting `plugins/artifacts`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/native/wave2-migration-plan.md`. Wave-1/Wave-2
references: `inbox-native-rust.md`, `machines-native-rust.md`,
`controls-native-rust.md`.

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315). The socket transport itself is
cross-platform (`crates/herdr-client` maps the logical socket path to a
Windows named pipe on win32).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/artifacts/bin/artifacts` (committed, macOS arm64, ~1.4 MB) | manifest argv is `./bin/artifacts`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/artifacts/src/{cli,model,registry,state}.rs` | contract `herdr-plugins.artifacts/v1` (unchanged, STABLE); version `0.2.0` |
| TUI | `plugins/artifacts/src/{tui,tui_model}.rs` | contract `herdr-plugins.tui/v1`; mutations run the CLI domain cores **in-process** (`cli::run_cli`/`dispatch`) — the TS implementation spawned `src/cli.ts` per operation, the self-respawn pattern flagged for removal in #312's class of defects |
| shared socket/client helpers | `crates/herdr-client` | target resolution, NDJSON RPC, snapshot normalization |
| shared TUI safety | `crates/tui` | `sanitize_display`/`bound_text` on untrusted render paths |
| TS implementation | deleted (`plugins/artifacts/src/*.ts`, `package.json`, 5 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`) run
`./bin/artifacts tui main|open`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.artifacts/v1`
is unchanged; `docs/contracts/access/artifacts-v1.md` references and
`plugins/artifacts/README.md` were updated to the `./bin/artifacts`
invocation.

## 2. Contract parity evidence

- `tests/artifacts/native.test.ts` — 16 spawn-based contract tests
  against `tests/harness/fake-herdr.ts` (extended with `pane.send_text`
  for the deliver surface): capability shape, usage/arity errors for
  every command, register (`--stdin`/`--path`, kind sniffing, storage
  modes, owner pane/agent_session resolution, mime warnings),
  list/get/search/verify/export, deliver wire params
  (`agent.prompt` vs `pane.send_text`), stale-target and
  `artifact_not_found` honesty, offline `gc`, `session_unreachable`,
  and the non-TTY `tui` fallback.
- `tests/artifacts/diff.ts` — TS↔Rust parity harness modeled on
  `diff-controls.ts`/`diff-machines.ts`. `git archive`s
  `plugins/artifacts` + `packages` at the pinned pre-removal commit
  (auto-detected via `--diff-filter=D`, overridable with
  `--ts-commit`), runs both implementations against the SAME fake
  herdr socket with per-side isolated state/config dirs, and
  deep-compares normalized stdout/stderr, exit codes, and the recorded
  `{method, params}` socket-call sequence. Result: **114/114
  comparisons identical** across 12 scenarios (usage-errors,
  capability-help, register-matrix, list-get-search-verify, export,
  deliver, delete, gc, target-flags, session-unreachable, tui-non-tty).
  Re-run: `bun tests/artifacts/diff.ts`.
- `cargo build/clippy -p artifacts` — clean (9 dead-code warnings
  remain for contract-reserved variants, same posture as controls).
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help/fallback text names `artifacts`
   instead of `bun run src/cli.ts` (normalized by the harness).
2. **Transport-error text**: `connect ENOENT/EINVAL <path>` and
   `No such file or directory (os error 2)` (node/Rust wording) —
   runtime-specific, normalized; `kind: session_unreachable` is the
   contract surface.
3. **Index ordering**: the on-disk index is a `BTreeMap` (deterministic
   id order) where the TS writer preserved insertion order; this only
   matters for exact `created_at` ties in list ordering — documented
   in `state.rs` and accepted (no observable contract change).
4. **TUI mutation path**: in-process domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes.

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`export --filters` echo keys**: the Rust port echoed flag names
   (`agent`, `created-by`); the TS contract echoes the parsed
   ListOptions-shaped object (`agentSession`, `createdBy`, `paneId`).
   Fixed in `cmd_export`.
2. **`target_conflict` prefix**: `TargetResolutionError::Display`
   prints `target_conflict: <msg>` while the TS error text carries no
   code prefix; `command_error_message` now surfaces the raw message.
3. **Snapshot-order sensitivity in `{latest}` resolution**: the
   harness initially harvested "latest artifact" from any command
   output; restricted to `register` payloads (list/search/verify order
   by `created_at`/id, not recency of registration).
4. **Socket-path length**: derived named-session socket paths under
   deep tmp dirs exceed `SUN_LEN`; the harness pins short XDG homes —
   an environment constraint, not a product bug.

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/artifacts` |
| Linux | not verified | no binary; `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315; named-pipe transport path exists but is unexercised |
| live herdr session | not exercised | all evidence is fake-socket; live verification is a #295/#298 RC item |

## 5. Performance

artifacts is state+socket bound: `register` hashes and copies payload
bytes (sha256, per-kind caps), reads/writes a single-writer-locked
JSON index with atomic rename. The port removes the Bun startup per
invocation (~hundreds of ms) and — inside the TUI — the per-operation
CLI subprocess spawn the TS implementation paid for every mutation.
No absolute-budget claim is made here; Wave-2 gate assessment is
#295/#298.

## 6. Known limitations / follow-ups

- Linux/Windows binaries, signing, arch selection: #315.
- Committed-binary freshness / reproducible-build identity: #316
  (overlaps #322 CI gate).
- Cross-plugin CLI resolution must become platform-aware for every
  consumer (the `plugincli.ts` fix in #324 is the reference; siblings
  tracked by #337).
- Structured attachment delivery remains the v1 path-text definition —
  upstream protocol gap candidate (ADR-0024).

## 7. Rollback

`herdr plugin install … --ref release-0-12-0` restores the TS
generation. The on-disk state schema is unchanged (v1 index +
`state_copy` payload tree), so artifacts registered under either
implementation remain readable; the TS sources remain recoverable at
the parent commit of the removal commit on this branch.
