# Research: native Rust port of rebuildup.handoff (Issue #330)

Implementation + verification record for porting `plugins/handoff`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`secrets-native-rust.md` (#327), `checkpoints-native-rust.md` (#328),
`automations-native-rust.md` (#329), `artifacts-native-rust.md` (#325),
`controls-native-rust.md` (#324), `machines-native-rust.md` (#326).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/handoff/bin/handoff` (committed, macOS arm64) | manifest argv is `./bin/handoff`; no Bun/toolchain needed at install or run time |
| CLI | `plugins/handoff/src/{cli,model,state,resume,refs,remote,execute,lineage}.rs` | contract `herdr-plugins.handoff/v1` (unchanged); version `0.7.0` |
| TUI | `plugins/handoff/src/tui.rs` (~4.3k lines, monolithic ratatui app) | contract `herdr-plugins.tui/v1`; reads/mutations run the CLI domain cores **in-process** (`cli::run_args`) — the TS implementation spawned `src/cli.ts` per operation |
| shared socket/client helpers | `crates/herdr-client` | target resolution, NDJSON RPC, snapshot normalization; `PaneInfo.focused` became `Option<bool>` so snapshot panes round-trip verbatim (TS passed the raw object through) |
| TS implementation | deleted (`plugins/handoff/src/*.ts` ×10, `package.json`, 5 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`) run
`./bin/handoff …`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.handoff/v1` is
unchanged; `plugins/handoff/README.md` was updated to the
`./bin/handoff` invocation.

Sibling-plugin ref resolution (`refs.rs`) keeps the TS discovery order:
`siblings of HERDR_PLUGIN_ROOT` → `plugin_cli_path` = `bin/` →
`src/cli.ts` → `target/{debug,release}`, so `rebuildup.conversations`
and `rebuildup.checkpoints` resolve identically whether they are still
TypeScript or already native.

## 2. Contract parity evidence

- `tests/handoff-native.test.ts` — 16 spawn-based contract tests:
  capability/usage envelopes, create dry-run vs persisted record,
  list/status read-back with `transfer_check.state = "ok"`,
  `agent_session_changed` staleness after the source generation
  moves, unknown-pane/invalid-strategy rejection, execute dry-run
  target plans (`existing_pane`/`tab`/`workspace`/`worktree`),
  `target_busy`/`target_not_found` honesty, real execute delivery via
  `agent.prompt`, delegate `--no-execute`/`--dry-run` child records
  (`subagent_spawn` lineage, `child_count`), merge-back
  `child_not_executed` honesty then recorded result link,
  sibling-plugin ref resolution through canned owner CLIs
  (`payload_resolution` states `resolved`/`external`), resume-info,
  remote-probe without machines, and the non-TTY `tui` plain-list
  fallback.
- `scripts/diff-handoff.ts` — TS↔Rust parity harness. `git archive`s
  `plugins/handoff` + `packages` at the pinned pre-removal commit
  (auto-detected via `--diff-filter=D`, overridable with
  `--ts-commit`), builds per-side state dirs seeded with identical
  record sets (pending/delivered/done/failed/superseded, lineage,
  foreign-session, manual strategy), runs identical argv against
  per-side fake herdr sockets plus a fake `herdr` CLI for the remote
  path, and deep-compares exit/stdout/stderr/socket-call sequences
after normalizing volatile values (record ids, timestamps, tmp paths,
transport error kinds). Result: **75/75 comparisons identical**
across capability/help/usage errors, list/status matrix, create
validation, execute dry-run plans + real delivery + remote
probe/execute, delegate/merge-back, resume-info, and the TUI
plain-list fallback. Re-run: `bun scripts/diff-handoff.ts`.
- `cargo build/clippy -p handoff` — clean, zero warnings.
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help text names `handoff` instead of
   `bun run src/cli.ts` (normalized by the harness).
2. **Transport/spawn error text**: node `connect ENOENT <path>` vs
   Rust `io:`/`os error 2` wording — runtime-specific, normalized;
   structured `kind:` fields are the contract surface.
3. **Transport-failure `kind`**: node leaks the errno name while the
   Rust port reports snake_case kinds for non-RPC failures —
   normalized in the harness; RPC error codes pass through verbatim.
4. **Session-key canonicalization**: TS `sessionKeyFor` falls back to
   `path.resolve` when `realpathSync` fails on the socket inode under
   Bun; Rust `canonicalize` resolves `/var` → `/private/var` on macOS.
   The session *namespacing contract* is identical (hostname +
   canonical socket path); per-side keys legitimately differ and each
   side's state is seeded under its own key — normalized in harness
   fixtures.
5. **TUI mutation path**: in-process CLI domain calls replace the TS
   CLI-subprocess bridge — same argv → same payload/failure, strictly
   fewer processes (ADR-0036 pattern, same as secrets #327 /
   checkpoints #328 / automations #329).
6. **Timestamp normalizer**: the parity harness versions timestamps
   per JSON path by value (`<ts:path#n>`) instead of one global
   first-appearance counter. Both runtimes call `now()` independently
   per field, so whether two timestamps collide within a
   millisecond is wall-clock noise — a global counter desynchronizes
   on that noise (observed: TS emitted two distinct values where Rust
   emitted one at `delegate --dry-run`). Per-path value versioning
   preserves the real semantics — a mutated field gets a new version,
   an unchanged field keeps its label — without depending on clock
   granularity. This does not hide state incompatibility: stored
   timestamps that change when they should (or persist when they
   should not) still produce different version sequences.

## 3. Bugs found by parity/testing (all fixed before landing)

1. **`cli.rs` positional parsing skipped flag values**: `positional()`
   advanced `i += 1` for value flags, landing on the flag's value
   which was then collected as a positional — `create` failed with
   "requires exactly one <pane_id>". Fixed to `i += 2`.
2. **`list` dropped the `target` key when null**: Rust inserted
   `"target"` only for `Some`, while TS always emits the key
   (`record.target` → `null`). Fixed to always serialize with
   `Value::Null` fallback.
3. **`PaneInfo.focused` materialized `false`**: the shared snapshot
   struct had `#[serde(default)]` without `skip_serializing_if`, so
   re-serialized panes gained `"focused": false` the raw snapshot
   never carried (TS passes pane objects through verbatim). Changed
   to `Option<bool>` — absent stays absent, explicit `false`/`true`
   round-trip exactly.
4. **TUI TS-side plugin root**: the parity harness initially pointed
   `HERDR_PLUGIN_ROOT` at the fixture plugroot for both runtimes; the
   TS TUI's `pluginRoot()` honors that env var and then looked for
   `<fixture>/src/cli.ts`. The harness now overrides
   `HERDR_PLUGIN_ROOT` to the extracted plugin root for the TS TUI
   step only — harness fix, not a port divergence.
5. **Test-side assertion mismatches (not port bugs)**: `--note`
   maps to `payload.excerpt{ text, source: "note" }` (there is no
   `payload.note` field); execute `--dry-run` emits `dry_run: true` +
   `plan`/`prompt_text` (no `outcome`); `merge-back` refuses a child
   that was never executed (`child_not_executed`) — the contract test
   executes the child first; status ref resolution lives under
   `payload_resolution` with `{ref, state, detail}` entries; fixture
   owner plugins must carry the real plugin ids
   (`rebuildup.conversations`/`rebuildup.checkpoints`) for sibling
   discovery.

## 4. OS / environment verification matrix

| target | status | evidence |
| --- | --- | --- |
| macOS arm64 | verified | this doc's harness + tests on the dev host; committed `bin/handoff` |
| Linux | not verified | no binary; `platforms` excludes it honestly — #315 |
| Windows | not verified | same — #315 |
| remote machines (`--remote`) | fake-CLI verified | `herdr machine list`/`herdr --machine` exercised via a canned `HERDR_BIN_PATH` shim in the parity harness; no real SSH target touched |
| live herdr session | not exercised | all evidence is fake-socket; live verification is a #295/#298 RC item |
