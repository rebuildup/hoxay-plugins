# Research: native Rust port of rebuildup.mcp (Issue #332)

Implementation + verification record for porting `plugins/mcp`
from TypeScript (Bun) to a committed native binary (Rust), per ADR-0035
(native plugin distribution) and ADR-0036 (native TUI runtime).
Wave-2 child of program #286 / plan
`docs/research/wave2-native-migration-plan.md`. Sibling records:
`secrets-native-rust.md` (#327), `checkpoints-native-rust.md` (#328),
`automations-native-rust.md` (#329), `artifacts-native-rust.md` (#325),
`controls-native-rust.md` (#324), `machines-native-rust.md` (#326),
`handoff-native-rust.md` (#330), `textgen-native-rust.md` (#331).

Verification host: macOS arm64 (Apple M5), shared development machine.
Linux and Windows are **unverified** — `platforms = ["macos"]` in the
manifest is the honest scope until binaries for other targets exist and
are verified (tracked by #315).

## 1. What shipped

| piece | location | notes |
| --- | --- | --- |
| plugin binary | `plugins/mcp/bin/mcp` (committed, macOS arm64) | manifest argv is `./bin/mcp`; no Bun/toolchain needed at install or run time |
| CLI + serve | `plugins/mcp/src/{cli,model,session,plugincli,server,tools,events,time}.rs` | contract `herdr-plugins.mcp/v1` (unchanged); version `0.7.0` |
| TUI | `plugins/mcp/src/tui.rs` | contract `herdr-plugins.tui/v1`; capability reads go through the in-process `cli::capability_payload` (ADR-0036 pattern — the TS implementation spawned `src/cli.ts capability` per load) |
| TS implementation | deleted (`plugins/mcp/src/*.ts` ×10, `package.json`, 5 retired test files) | recoverable at the parent of the removal commit |

Manifest entrypoints (`[[panes]] main`, `[[actions]] open`) run
`./bin/mcp tui …`. `platforms` narrowed from
`["linux","macos","windows"]` to `["macos"]` — honest until per-OS
binaries exist (#315). Public contract `herdr-plugins.mcp/v1` is
unchanged; `plugins/mcp/README.md` was updated to the `./bin/mcp`
invocation.

Sibling-plugin resolution keeps the TS discovery order via the shared
`pluginroot` module (#337): `HERDR_MCP_ROOT_<NAME>` override → sibling
of `HERDR_PLUGIN_ROOT` → `herdr plugin list`. Read tools
(conversations/git/projects/usage) and mutation tools
(agent_prompt/workspace_create/handoff_invoke/…) dispatch through the
same `plugincli` spawn path with `--socket`/`--session` forwarded and
their declared `herdr-plugins.<name>/v1` contracts enforced.

## 2. Contract parity evidence

- `tests/mcp-native.test.ts` — 18 spawn-based contract tests: the
  `capability` envelope (contract/tools/plugins/access levels), help
  and usage errors, stdio `initialize`/`ping`/`tools/list`/
  `resources` over a fake herdr socket, read tools returning snapshot
  data + identity echo, sibling-plugin dispatch to echo fixtures,
  honest tool errors on fixture CLI failure and missing
  `HERDR_MCP_ROOT_*` roots, read-only `capability_denied` vs
  `--access-level supervised` dispatch (incl. `handoff_invoke`
  operation allowlist), malformed-line/unknown-tool protocol errors,
  unreachable-socket `session_unreachable`-style errors, explicit
  `--socket` vs ambient `HERDR_SOCKET_PATH` conflict, the events hub
  subscribe/poll/wait/unsubscribe lifecycle + validation + stream-drop
  gap/resync notices with `events_lost` classification, and the TUI
  (`main` non-TTY summary, `tui` default/help, `open` →
  `plugin.pane.open` with pinned `HERDR_TUI_*` env, unreachable-socket
  error envelope).
- `scripts/diff-mcp.ts` — TS↔Rust parity harness. Extracts the retired
  TS implementation via `git archive` at the parent of the removal
  commit, runs identical argv against per-side fake herdr sockets
  (session.snapshot, agent.list/get/read, pane.list, workspace.list,
  plugin.pane.open, events.subscribe with scripted event/drop/error
  streams) and identical fixture sibling plugins (argv echo), then
  deep-compares stdout/stderr/exit and the socket-call sequence after
  normalizing volatile values (timestamps, tmp paths, subscription
  ids, socket paths). Result: **34/34 comparisons identical** across
  meta, serve-readonly, serve-supervised, serve-events, and tui
  scenarios. Re-run: `bun scripts/diff-mcp.ts` (`--only <label>`
  filters steps before execution; `--ts-commit <sha>` overrides the
  snapshot).
- `cargo build/clippy -p mcp` — clean, zero warnings (macOS + Linux
  cross-check in PR gates).
- `bun run validate:fast` — see PR checks.

### Documented intentional divergences

1. **Invocation strings**: usage/help text names `mcp` instead of
   `bun run src/cli.ts` / `src/tui.ts` (normalized by the harness).
2. **TUI capability reads**: in-process `cli::capability_payload`
   replaces the TS CLI-subprocess bridge — same document, strictly
   fewer processes (ADR-0036 pattern, same as the sibling ports).
3. **Transport-failure text**: node `connect ENOENT <path>` vs Rust
   `io:`/`os error 2` wording — runtime-specific, normalized; RPC
   error codes pass through verbatim.
4. **Timestamp normalizer**: timestamps are occurrence-indexed per
   JSON path (`<ts:path#n>`), not value-versioned. Both runtimes emit
   a fresh `new Date()`/`Utc::now()` per field (verified in
   `events.ts`/`events.rs` — `resync.at` and `baseline.captured_at`
   are independent calls), so cross-field timestamp equality is
   incidental and millisecond collisions in burst-emitted notice
   timestamps are timing noise. Counting occurrences keeps the real
   semantics — the nth emission at a path must carry the nth label —
   immune to clock granularity while still catching missing, extra,
   or reordered emissions.
5. **`state_change_seq` serialization**: TS emits the raw snapshot
   JSON value (`7`, not `7.0`); the Rust port keeps the raw `Value`
   through `build_baseline` rather than round-tripping `as_f64`.

## 3. Bugs found by parity/testing (all fixed before landing)

1. **Mutex self-deadlock in `resolve_pane_ids`** (`events.rs`): two
   `self.inner.lock()` temporaries in one tuple expression deadlocked
   on the non-reentrant `Mutex` — `events_subscribe` with pane specs
   hung forever. Fixed by binding the guard inside a scoped block.
2. **`state_change_seq` f64 drift**: `build_baseline` converted the
   seq through `as_f64()`, serializing `7` as `7.0` in the baseline
   doc. Now keeps the raw JSON `Value` (null-filtered), matching TS
   pass-through.
3. **Gap-notice classification** (`events.rs` `drain`): the Rust
   reader yielded `Err(Closed)` on EOF and `Err(Rpc)` on terminal
   error frames; TS maps both through `streamGapReason`/`terminalError`
   → `events_lost`, `stream_closed` + upstream detail, or bare
   `stream_closed`. Fixed by classifying `Closed | Rpc` through
   `stream_gap_reason` and other errors as `stream_closed`.
4. **`arguments: null` divergence**: TS `callTool` treats null
   arguments as `{}`; Rust returned `invalid_params`. Fixed.
5. **`--socket` vs ambient `HERDR_SOCKET_PATH` conflict**: TS's shared
   `socketFor`/`resolveTarget` throws `TargetResolutionError` on
   explicit-vs-ambient conflict; Rust `request()` bypassed it. The
   conflict check is now applied at all three call sites
   (`tools.rs request()`, `events.rs snapshot_request`,
   `cli.rs probe_session`) matching `resolve_target` re-validation.
6. **`tui open` transport-error kinds**: TS `runOpen` surfaces
   `TargetResolutionError`/`ClientError` kinds verbatim in the error
   envelope; the port now maps them identically instead of flattening
   to a generic `transport` kind.
7. **`hostname()` Linux build failure** (shared `crates/herdr-client`):
   the `gethostname` buffer was `[0i8; 256]`, which only matches
   `libc::c_char` on platforms where char is signed (macOS); Linux
   defines `c_char = u8` and failed to compile. The buffer is now
   `[u8; 256]` with a pointer cast — portable across signedness —
   benefiting every plugin calling `session_key_for`/`hostname`.
8. **Harness-side fixes (not port bugs)**: `{sub}` placeholder
   resolution for subscription ids (random per side); TS-side TUI
   `HERDR_PLUGIN_ROOT` pinned to the extracted snapshot root (the TS
   `pluginRoot()` honors the env var, so the fixture plugroot broke
   `src/tui.ts` resolution); serve steps run under `runCliAsync`
   because `spawnSync` starved the in-process fake socket.

## 4. OS / environment verification matrix

| surface | macOS arm64 | Linux | Windows |
| --- | --- | --- | --- |
| CLI contract tests (18) | verified | unverified | unverified |
| TS↔Rust parity (34) | verified | unverified | unverified |
| clippy | clean | clean (cross-check in PR gates) | n/a |
| committed binary | `plugins/mcp/bin/mcp` | none yet (#315) | none yet (#315) |

Real-herdr verification is deferred to the fixed-RC comprehensive pass
(#298); all socket interactions in tests go through fakes.
