# Research: native Rust port of rebuildup.checkpoints (Issue #328)

Implementation + verification record for porting `plugins/checkpoints`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`secrets-native-rust.md` (#327), `artifacts-native-rust.md` (#325),
`controls-native-rust.md` (#324), `machines-native-rust.md` (#326).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315). The socket transport and git subprocess
layer are cross-platform (`crates/herdr-client` maps the logical socket
path to a Windows named pipe on win32).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/checkpoints/bin/checkpoints` (committed, macOS arm64) | manifest argv is `./bin/checkpoints`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/checkpoints/src/{cli,git,capture,state,restore,auto,hook}.rs` | contract `herdr-plugins.checkpoints/v1` (unchanged); version `0.4.0` |
| TUI | `plugins/checkpoints/src/tui.rs` (~4k lines, monolithic ratatui app) | contract `herdr-plugins.tui/v1`; reads/mutations run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation |
| shared socket/client helpers | `crates/herdr-client` | target resolution, NDJSON RPC, snapshot normalization |
| shared git helpers | `plugins/checkpoints/src/git.rs` | argv spawn, env sanitization, bounded output (port of `packages/git-core` surface the plugin used) |
| TS implementation | deleted (`plugins/checkpoints/src/*.ts` ×9, `package.json`, 4 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open|create`,
`[[events]] pane.agent_status_changed|pane.closed`) run
`./bin/checkpoints …`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract
`herdr-plugins.checkpoints/v1` is unchanged;
`plugins/checkpoints/README.md` was updated to the `./bin/checkpoints`
invocation.

## 2. Contract parity evidence

- `tests/checkpoints-native.test.ts` — 31 spawn-based contract tests:
  capability/usage envelopes, the create error matrix
  (`repo_target_required`, `not_a_repo`, `bare_repo`, `empty_repo`),
  index-untouched capture, `files_summary` honoring `.gitignore`,
  list/show/diff/plan round-trips, restore safety (`pre_restore`
  capture, `shared_worktree` refusal, `--force`, `unknown_checkpoint`,
  foreign `--repo`), pane-id repo resolution + `pane.report_metadata`
  tokens, state under `HERDR_PLUGIN_STATE_DIR`, `save` groups (explicit
  `--repo` list, live pane-cwd discovery, per-repo partial failure),
  `restore-group` honesty (`ok:false`, exit 1 on partial),
  `gc`/`prune` retention + `unreachable_repos`, the hook → lazy
  auto-capture drain (`working→idle` pending mark, generation guard,
  `pane.closed` drop, `--no-drain`), and the non-TTY `tui` fallback +
  `tui open` against an in-process fake herdr socket.
- `scripts/diff-checkpoints.ts` — TS↔Rust parity harness. `git archive`s
  `plugins/checkpoints` + `packages` at the pinned pre-removal commit
  (auto-detected via `--diff-filter=D`, overridable with `--ts-commit`),
  builds per-side git repo fixtures (repo1/repo2/repo3/bare/other) and
  per-side fake herdr sockets (newline-JSON `session.snapshot`,
  `pane.report_metadata`, `plugin.pane.open`), then deep-compares
  exit/stdout/stderr/socket-call sequences after normalizing volatile
  values (ids, SHAs, timestamps, tmp paths, transport error kinds).
  Result: **143/143 comparisons identical** across the full command
  surface (usage errors, create/list/show/diff/plan, save,
  restore-group, hook, auto-drain, `--no-drain`, gc/prune, restore,
  tui modes, error kinds). Re-run: `bun scripts/diff-checkpoints.ts`.
- `cargo build/clippy -p checkpoints` — clean, zero warnings.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help/fallback text names `checkpoints`
   instead of `bun run src/cli.ts` (normalized by the harness).
2. **Transport/spawn error text**: node `connect ENOENT <path>` /
   `posix_spawn` vs Rust `io:`/`os error 2` wording — runtime-specific,
   normalized; structured `kind:` fields are the contract surface.
3. **Transport-failure `kind` in `tui open`**: node leaks the errno name
   while the Rust port reports the generic `pane_open_failed` for
   non-RPC failures — normalized in the harness; RPC error codes pass
   through verbatim on both.
4. **TUI mutation path**: in-process CLI domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes (ADR-0036 pattern, same as secrets #327 /
   artifacts #325).

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`positionals()` skipped the flag but not its value**: option
   parsing advanced one argv slot for value-taking flags, so the flag's
   value was misread as a positional (e.g. `--repo PATH` consumed PATH
   as a pane id). Cascaded through every command that takes `--repo`/
   `--socket`/`--session`/`--label`/`--limit`/etc. Fixed to `i += 2`;
   parity scenarios pin it.
2. **`CheckpointEntry.ref_` serde rename**: state.json persists the
   hidden-ref name under `"ref"`; without `#[serde(rename = "ref")]`
   deserialization silently dropped every stored entry. Caught in
   review before the parity run.
3. **Test-side spawnSync deadlock (not a port bug)**: the contract
   tests' in-process fake socket cannot answer while the test runner's
   event loop is blocked by `spawnSync` — the hook's `session.snapshot`
   timed out and no pending mark was ever recorded (auto-capture tests
   passed vacuously on the negative paths). Socket-touching invocations
   now use the async `spawn` runner (`runCliAsync`/`runHookAsync`),
   matching the pane-resolution tests.

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/checkpoints` |
| Linux | not verified | no binary; `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315; named-pipe transport path exists but is unexercised |
| live herdr session | not exercised | all evidence is fake-socket; live verification is a #295/#298 RC item |

## 5. Performance

checkpoints is git-subprocess bound: every capture/restore shells out
to `git` (bounded output, sanitized env — identical to TS), and the TUI
previously spawned a fresh `bun run src/cli.ts` per read/mutation. The
port removes the Bun startup per CLI invocation and — inside the TUI —
the per-operation CLI subprocess spawn (now in-process `cli::run_args`,
same argv → same payload). Auto-capture remains lazy by design (hook
does no git work; drain runs on the next CLI invocation). No
absolute-budget claim is made here; Wave-2 gate assessment is
#295/#298.

## 6. Known limitations / follow-ups

- Linux/Windows binaries, signing, arch selection: #315.
- Committed-binary freshness / reproducible-build identity: #316
  (overlaps #322 CI gate).
- The TUI is a single ~4k-line `tui.rs`; a `tui_model.rs`-style split
  (controls #324 pattern) is a candidate cleanup if it grows further —
  recorded here rather than as a new ticket since behavior is
  parity-verified.
- `save` discovery covers only repos reachable from pane cwds in the
  current session (unchanged v1 limit).

## 7. Rollback

`herdr plugin install … --ref release-0-12-0` restores the TS
generation. Config schema and the `herdr-plugins.checkpoints/v1`
contract are unchanged, so checkpoint state written under either
implementation remains readable (state.json schema is identical);
the TS sources remain recoverable at the parent commit of the removal
commit on this branch.
