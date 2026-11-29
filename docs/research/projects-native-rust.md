# Research: native Rust port of rebuildup.projects (Issue #333)

Implementation + verification record for porting `plugins/projects`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`handoff-native-rust.md` (#330), `textgen-native-rust.md` (#331),
`mcp-native-rust.md` (#332), `checkpoints-native-rust.md` (#328),
`automations-native-rust.md` (#329), `artifacts-native-rust.md` (#325),
`controls-native-rust.md` (#324), `machines-native-rust.md` (#326).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/projects/bin/projects` (committed, macOS arm64) | manifest argv is `./bin/projects`; no Bun/toolchain needed at install or run time |
| CLI + domain | `plugins/projects/src/{cli,model,state,runs,scripts,t3json,worktrees,runner,plugincli,git,hook,triggers}.rs` | contract `herdr-plugins.projects/v1` (unchanged); version `0.4.0` |
| TUI (registry) | `plugins/projects/src/tui.rs` + `tui_support.rs` | contract `herdr-plugins.tui/v1`; reads/mutations run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation |
| TUI (scripts) | `plugins/projects/src/tui_scripts.rs` | dedicated script browser surface (`[[panes]] scripts`, action `open-scripts`) |
| event hook | `plugins/projects/src/hook.rs` | `projects hook` — `worktree.created` pending-mark append, no socket/git work |
| TS implementation | deleted (`plugins/projects/src/*.ts` ×17, `package.json`, 8 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main|scripts`, `[[actions]]
open|open-scripts`, `[[events]] worktree.created`) run
`./bin/projects …`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.projects/v1` is
unchanged; `plugins/projects/README.md` was updated to the
`./bin/projects` invocation.

Sibling-plugin resolution (`plugincli.rs`) keeps the TS discovery
order: `HERDR_PROJECTS_ROOT_GIT` env → siblings of
`HERDR_PLUGIN_ROOT` → `herdr plugin list --json` CLI fallback, so
`rebuildup.git`/`rebuildup.inbox` resolve identically whether they are
still TypeScript or already native.

## 2. Contract parity evidence

- `tests/projects-native.test.ts` — 10 spawn-based contract tests:
  capability/usage envelopes, registry lifecycle
  (register→list→show→update→pin/archive), repos add/list/remove,
  settings allow-list (`defaultProjectScripts`,
  `defaultThreadEnvMode`, `worktreeSubmodules`, `worktreeCleanup`,
  `display.title`, `display.iconPath` — `defaultScripts` is NOT
  allow-listed), `scripts list` `t3.json` resolution, `scripts
  results`/`logs` honest errors, `hook` worktree.created mark drain,
  `discover` empty-snapshot honesty, non-TTY TUI fallbacks for both
  surfaces.
- `scripts/diff-projects.ts` — TS↔Rust parity harness modeled on
  `diff-handoff.ts`. `git archive`s `plugins/projects` +
  `packages` at the pinned pre-removal commit (auto-detected via
  `--diff-filter=D`, overridable with `--ts-commit`), seeds identical
  `state.json`/`settings`/`runs.json`/`runs/*.log` per side, runs the
  same argv against per-side fake herdr sockets (newline-delimited
  JSON, runner-pane lifecycle + `session.snapshot` cwds) and a fake
  `herdr plugin list --json` CLI for sibling resolution, with three
  fixture git repos A/B/C. `hook.ts` is a separate TS entrypoint —
  the harness drives it via `tsScript: "hook"`. Result: **67/67
  comparisons identical** across capability/help/usage errors,
  registry lifecycle, repos, settings, scripts list/run/stop/
  results/logs/tick (seeded run records incl. sparse v1 rows),
  `repos list` worktree association, `discover`, hook drain, and
  both non-TTY TUI fallbacks. Re-run: `bun scripts/diff-projects.ts`.
- `cargo build/clippy -p projects` — clean, zero warnings.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help text names `projects` instead
   of `bun run src/cli.ts` (normalized by the harness; the non-TTY
   hint line is self-referential and normalized to `<cli>`).
2. **Run-record sparsity**: TS emits stored run records verbatim —
   keys absent in storage (`tab_id`, `script_path`, `finished_at`,
   `exit_code`, `log_path`, `error`) stay absent on the wire; `null`s
   appear only where the field was written. Rust `ScriptRun` gained an
   `absent: BTreeSet<String>` tracking storage-absent keys
   (`SPARSE_OPTION_FIELDS`), filtered by `script_run_json` and
   reconciled by `update_runs` when fields are newly set — matching
   the verbatim-record semantics exactly.
3. **Timestamp normalizer**: the parity harness versions timestamps
   per JSON path by value (`<ts:path#n>`) instead of one global
   first-appearance counter — same rationale as handoff (#330):
   per-field `now()` calls make millisecond collisions wall-clock
   noise.
4. **TUI mutation path**: in-process CLI domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure (ADR-0036
   pattern).

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`ScriptRun` null-materialization** (above): Rust `Option`
   fields serialized as `null` even when the stored record never
   carried the key; fixed via absent-key tracking.
2. **Harness async I/O**: `spawnSync` blocked the event loop so the
   in-process fake sockets could not respond — converted both
   runtimes to `Bun.spawn`; harness fix, not a port divergence.
3. **`hook` entrypoint shape**: `hook.ts` is a separate TS
   entrypoint, not a `cli.ts` subcommand — harness drives it
   directly; manifest maps `[[events]]` to `./bin/projects hook`.
4. **Per-side path scrubbing**: `stateDir`/`configDir`/`socketPath`/
   fixture roots are normalized per side; `triggers.skipped` carries
   the socket path and needed explicit scrubbing.
5. **`{rN}` placeholders**: `scripts results`/`logs` steps reference
   run ids emitted by earlier steps — resolved per side from that
   side's own `scripts results` output in a second pass.

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/projects` |
| Linux | not verified | no binary; `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315 |
| live herdr session | not exercised | all evidence is fake-socket; live verification is a #295/#298 RC item |
