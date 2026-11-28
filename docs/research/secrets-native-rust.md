# Research: native Rust port of rebuildup.secrets (Issue #327)

Implementation + verification record for porting `plugins/secrets`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`artifacts-native-rust.md` (#325), `controls-native-rust.md` (#324),
`machines-native-rust.md` (#326).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315). The socket transport itself is
cross-platform (`crates/herdr-client` maps the logical socket path to a
Windows named pipe on win32).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/secrets/bin/secrets` (committed, macOS arm64, ~1.1 MB) | manifest argv is `./bin/secrets`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/secrets/src/{cli,config,model,provider,inject}.rs` | contract `herdr-plugins.secrets/v1` (unchanged); version `0.2.0` |
| TUI | `plugins/secrets/src/{tui,tui}.rs` + `lib.rs`/`main.rs` | contract `herdr-plugins.tui/v1`; reads/mutations run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation; `run` still hands off to a real `secrets run …` subprocess with inherited stdio (ADR-0027 sink), then respawns `tui main` via `current_exe` |
| shared socket/client helpers | `crates/herdr-client` | target resolution, NDJSON RPC, snapshot normalization |
| shared TUI safety | `crates/tui` | `sanitize_display`/`bound_text` on untrusted render paths |
| TS implementation | deleted (`plugins/secrets/src/*.ts`, `package.json`, 3 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`) run
`./bin/secrets tui main|open`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.secrets/v1`
is unchanged; `plugins/secrets/README.md` was updated to the
`./bin/secrets` invocation.

## 2. Contract parity evidence

- `tests/secrets-native.test.ts` — 23 spawn-based contract tests:
  capability shape (provider/bindings/invalid_bindings metadata, no
  values), usage errors, the resolve status matrix
  (`resolved`/`unresolved`/`provider_unreachable`/`auth_missing`/
  `provider_error`/`config_error`), `run` env hand-off + spawn
  failure, `inject` surface creation against
  `tests/helpers/fake-herdr.ts` (extended with
  `workspace.create`/`tab.create`/`pane.split` — wire `env` params
  asserted server-side, names-only in output), `config --init`,
  `tui` non-TTY fallback, `tui open` (`plugin.pane.open`, ambient
  target required), and the #209 provider-stderr sanitization suite
  (leak marker asserted absent from every output surface).
- `scripts/diff-secrets.ts` — TS↔Rust parity harness modeled on
  `diff-artifacts.ts`. `git archive`s `plugins/secrets` + `packages`
  at the pinned pre-removal commit (auto-detected via
  `--diff-filter=D`, overridable with `--ts-commit`), runs both
  implementations against the SAME stub `infisical` (PATH) and
  per-side fake herdr sockets with isolated config/state dirs, and
  deep-compares normalized stdout/stderr, exit codes, the recorded
  `{method, params}` socket-call sequence, and `run` marker-file
  contents (child stdio is inherited by contract — the file is the
  comparable evidence that resolved env reached the child).
  Result: **73/73 comparisons identical** across 8 scenarios
  (usage-errors, capability-config, config-init, resolve-matrix,
  run, inject, tui-non-tty). Re-run: `bun scripts/diff-secrets.ts`.
- `cargo build/clippy -p secrets` — clean, zero warnings.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help/fallback text names `secrets`
   instead of `bun run src/cli.ts` (normalized by the harness).
2. **Transport/spawn error text**: node `connect ENOENT <path>` /
   `posix_spawn` vs Rust `io:`/`os error 2` wording — runtime-specific,
   normalized; structured `kind:` fields are the contract surface.
3. **Transport-failure `kind` in `tui open`**: node leaks the errno
   name (`ENOENT`) while the Rust port reports the generic
   `pane_open_failed` for non-RPC failures — normalized in the harness
   (`<transport>`); RPC error codes pass through verbatim on both.
4. **JSON parse diagnostics**: bun `JSON Parse error: …` vs serde
   `… at line N column M` — normalized; the `is not valid JSON`
   framing is contract.
5. **TUI mutation path**: in-process CLI domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes (ADR-0036 pattern, same as artifacts #325).

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`HERDR_` env-name guard off-by-one**: the Rust port sliced 5
   chars for the 6-char `HERDR_` prefix, so `HERDR_X` was wrongly
   accepted as a binding env name. Fixed to a case-insensitive 6-char
   check matching the TS `/^HERDR_/i`.
2. **USAGE indentation eaten**: Rust `\`-continued string literals
   strip leading whitespace on the next line, collapsing the
   two-space command indent and the 30-space continuation alignment.
   Rewritten as a plain multi-line literal (controls pattern).
3. **`declared` list order**: the unknown-binding error enumerated
   `declared` from `HashMap` keys — nondeterministic. Now emitted in
   config declaration order (TS parity).
4. **`inject` target resolution divergence**: TS `panes.ts` has its own
   `socketFor` (`options.socketPath ?? resolveSocketPath({session})`)
   that returns an explicit `--socket` **verbatim** — no
   flag-vs-flag or flag-vs-ambient consistency checks — while
   `commands.ts` uses full `resolveTarget`. The Rust port initially
   applied `resolveTarget` semantics to surface creation, producing
   `target_conflict` where TS succeeds. `inject.rs::socket_for` now
   mirrors `panes.ts` exactly; parity scenarios pin both the
   `--socket`-wins and `--session`-consistency cases.
5. **`inject` error envelope**: herdr call failures are not
   `SecretsError` in TS, so `kind` is omitted and the message carries
   no `code:` prefix (`TargetResolutionError.message`, not its
   Display). The Rust port leaked `kind:"error"` and the prefixed
   message — fixed in `call_error`/`cmd_inject`.
6. **Unix connect error context**: `crates/herdr-client` unix connect
   errors lacked the `connect <endpoint>:` context the windows branch
   already had; added for parity of error text and better diagnostics
   (shared-crate change, benefits all native plugins).

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/secrets` |
| Linux | not verified | no binary; `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315; named-pipe transport path exists but is unexercised |
| live herdr session | not exercised | all evidence is fake-socket; live verification is a #295/#298 RC item |
| live Infisical | not exercised | provider is a stub CLI in every test; real-provider behavior is unchanged code-path parity, not live verification |

## 5. Performance

secrets is provider+socket bound: every `resolve`/`run`/`inject`
invocation shells out to the `infisical` CLI per binding (20s default
timeout, 1MB stdout / 64KB stderr caps — identical to TS), and `inject`
makes one surface-create RPC. The port removes the Bun startup per
invocation and — inside the TUI — the per-operation CLI subprocess
spawn the TS implementation paid for every read/mutation (now
in-process `cli::run_args`). `run` still spawns the wrapped command by
design (the legal env sink). No absolute-budget claim is made here;
Wave-2 gate assessment is #295/#298.

## 6. Known limitations / follow-ups

- Linux/Windows binaries, signing, arch selection: #315.
- Committed-binary freshness / reproducible-build identity: #316
  (overlaps #322 CI gate).
- `panes.ts` vs `commands.ts` socket-resolution inconsistency is an
  upstream TS wart the port mirrors per-callsite; a future
  herdr-client cleanup should reconcile both sides deliberately.
- Provider-stderr sanitization (#209) is preserved by construction:
  `classify_failure` emits only exit/signal facts — the negative
  fixture suite asserts the leak marker never reaches any output.

## 7. Rollback

`herdr plugin install … --ref release-0-12-0` restores the TS
generation. Config schema and the `herdr-plugins.secrets/v1` contract
are unchanged, so bindings written under either implementation remain
readable; the TS sources remain recoverable at the parent commit of
the removal commit on this branch.
