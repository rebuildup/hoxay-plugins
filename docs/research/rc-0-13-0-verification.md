# RC verification — v0.13.0 (Native Performance Program, `#286`/`#298`)

Verification record for the v0.13.0 release candidate — the final RC gate
of the Native Performance Program (Issue #286), executed under Issue #298.
This is the first release whose plugin surface is fully native Rust
(ADR-0035 prebuilt binaries; the TypeScript implementations were retired
during the wave migrations and remain reachable only through the pinned
diff harnesses).

Fixed target:

- Code under test: `release-0-13-0` @
  `27dd8c092f4b763c5dee7422f09686eff1380a14`
  (merge of PR #362 — diff-harness normalization, test-only delta on top
  of the functional freeze `c5f14e2`; `plugins/` and `packages/` are
  byte-identical between the two SHAs, verified via `git diff`)
- All 14 plugins installed into the isolated session with
  `herdr plugin install rebuildup/hoxay-plugins/plugins/<name>
  --ref release-0-13-0`; checkouts verified at the RC tree
- herdr: `0.9.5` (real binary
  `~/.local/share/mise/installs/herdr/0.9.5/herdr`), Rust toolchain via
  mise, Bun `1.4.4` (test harness only — no plugin runtime dependency)
- Platforms exercised: macOS arm64 (host), Linux x86_64 (WSL2 clone +
  `bun run validate:fast` 477/477), Windows (source checkout verified;
  see "Platform coverage" — no Windows binary payload ships in this
  release by design)

## Environment

| Env | Host | Session | Isolation |
| --- | --- | --- | --- |
| macOS | local (arm64) | `rc298` | dedicated `XDG_CONFIG_HOME`/`XDG_STATE_HOME`/`XDG_DATA_HOME`/`HERDR_CONFIG_PATH` under `/tmp/herdr-rc298`, headless `herdr --session rc298 server`; mise dirs symlinked into the isolated XDG roots so agent CLIs still resolve |
| WSL2 | remote | — | clean clone of `release-0-13-0` @ `27dd8c0`, `bun install && bun run validate:fast` |
| Windows | remote (`device-windows`) | — | clean clone of `release-0-13-0` @ `27dd8c0` (source-level verification only) |

Ambient `HERDR_*` variables were stripped for every plugin invocation
(`env -u HERDR_SOCKET_PATH -u HERDR_SESSION -u HERDR_PANE_ID -u
HERDR_TAB_ID -u HERDR_WORKSPACE_ID -u HERDR_PLUGIN_CONTEXT_JSON -u
HERDR_ENV`), with `HERDR_SOCKET_PATH` re-added only where a live socket
was required. Perf fixtures reuse the canonical `/var/tmp/np287-fixtures`
corpus (25 sessions / 10k events, 5k-file git repo) under the np295rc
state layout; `tui-probe.py` drives a real PTY at 120x40.

Incident note: early in the session two `herdr plugin` CLI calls
(`plugin list`, `plugin update`, `plugin disable`/`enable` on
`rebuildup.inbox`) were issued without `HERDR_SOCKET_PATH` and reached
the user's live session instead of `rc298`. The only mutation was a
disable→enable cycle on `rebuildup.inbox` (legacy TS install); the plugin
was re-enabled immediately and `plugin update` reported all plugins
already up to date. No state was lost. All subsequent calls pinned
`HERDR_SOCKET_PATH=$RC/xdg-config/herdr/sessions/rc298/herdr.sock`.

## Static gates (on RC tree)

| Gate | Result |
| --- | --- |
| `bun run validate:fast` | PASS — 477 tests, 0 fail (macOS host) |
| `bun run validate:fast` | PASS — 477 tests, 0 fail (WSL2 Linux) |
| `cargo clippy --workspace --all-targets -D warnings` | PASS |
| `cargo test --workspace` | PASS |
| `scripts/check-binary-freshness.sh` | PASS — all 14 plugins, payloads built from `1e823e9` (11 plugins), `b36e554` (inbox), `2783e00` (mcp), `e357b83` (conversations/usage); freshness verified against `27dd8c0` tree |
| Diff harnesses `scripts/diff-*.ts` (14/14) | PASS — pinned-TS vs Rust parity after normalizing intentionally additive fields (`command_metadata` #263, `build` provenance ADR-0037) and the `session_unreachable` message detail; reconciled in PR #362 |

## Live verification (isolated session `rc298`)

- **Install**: all 14 plugins installed from
  `rebuildup/hoxay-plugins` @ `release-0-13-0`; every checkout resolves to
  the RC tree.
- **CLI smoke**: `capability` succeeds for all 14 plugins; the 12 CLI
  plugins emit `command_metadata` (#263), `mcp` intentionally does not
  (stdio server, no CLI surface). Sample read commands (inbox list, git
  status/files/diff-stat, projects list, machines list) return correct
  envelopes against live fixtures.
- **TUI smoke**: `herdr plugin pane open --plugin rebuildup.<name>
  --entrypoint main` succeeded for all 13 pane-capable plugins (mcp is
  stdio-only). `pane read` captures confirm each TUI rendered real
  content — inbox scope list, conversations sessions view, usage report
  (`totals:`/`coverage:`/`providers:`), git status header, projects
  list, machines/secrets/handoff empty states, artifacts listing,
  automations/checkpoints/controls/textgen screens. Captures retained
  under `/tmp/rc298-tui-captures/` during verification.
- **Lifecycle**: `plugin disable`/`enable` verified on `rebuildup.inbox`
  (enabled flag flips, pane open refused while disabled, re-enable
  restores). **Rollback** verified end-to-end: `plugin uninstall` →
  `plugin install --ref c5f14e2…` (previous RC) → reinstall at
  `release-0-13-0`; plugin content is identical across the two SHAs.
  `plugin update` reports all plugins up to date.

## Performance re-measurement (RC tree, warm cache, n=30–40)

CLI wall-clock p95 (ms), fixtures = np287 canonical corpus:

| Probe | p50 | p95 | Budget | Verdict |
| --- | --- | --- | --- | --- |
| capability ×11 CLI plugins | 8–10 | 9–14 | — | PASS |
| secrets capability | 33 | 35 | — | PASS (highest; reachability probe) |
| conversations sessions | 17 | 38 | — | PASS |
| conversations search (hit) | 15 | 34 | ≤50 indexed | PASS |
| conversations search (miss) | 58 | 91 | ≤50 indexed | see note |
| conversations history | 12 | 19 | — | PASS |
| git status / files / diff-stat | 39–47 | 43–53 | — | PASS |
| usage capability | 9 | 10 | — | PASS |
| usage full (10k events) | 82 | 85 | — | PASS (TS baseline: non-terminating >30s) |
| usage small / opencode | 45–49 | 50–51 | — | PASS |
| inbox list | 9 | 11 | — | PASS |

TUI `data_usable` p95 (PTY, marker-gated): inbox **18.8 ms**,
conversations **27.8 ms**, usage report **1038 ms** (small fixture) /
**1299 ms** (10k-event fixture) — the usage figure includes a fixed
800 ms probe advance delay for the menu→report `Enter`, so post-advance
render is ≈240–500 ms; first_byte p95 43–74 ms (n=10 each).

Wave-1 budget reconciliation (carried from `wave1-rc-gate.md`):

- Simple CLI p95 ≤15 ms: measured p95 is 9–14 ms for capability-class
  commands on this host; secrets capability p95 35 ms exceeds 15 ms —
  it performs a reachability probe and was already flagged at the
  Wave-1 gate. Maintainer decision recorded on #298.
- Indexed search p95 ≤50 ms: hit path 34 ms PASS; miss path 91 ms —
  miss scans unindexed providers by design (no false-negative index
  hits); recorded as accepted deviation pending maintainer sign-off.
- key→render harness: still absent; TUI numbers above come from
  `tui-probe.py` PTY measurement (first_byte + marker-gated
  data_usable), which is the strongest available evidence short of a
  dedicated render benchmark. Ratatui spike evidence stands.

## Platform coverage

- **macOS arm64**: full verification above.
- **Linux x86_64**: WSL2 `validate:fast` 477/477; `x86_64-unknown-linux-gnu`
  payloads built and freshness-checked; installed-plugin smoke was
  macOS-only (no Linux herdr session exercised this round — recorded as
  residual risk, binaries are the same artifacts CI builds).
- **Windows**: manifests declare `["linux","macos"]` only — no Windows
  payload ships by design (see `plugins/*/herdr-plugin.toml` comments,
  ADR-0035 honest-platform rule). Source checkout verified at RC SHA;
  no runtime claim made.

## Known gaps / honest deviations

- Usage TUI `data_usable` was measured with marker `complete=true`
  (the report footer); the literal `totals:` label is drawn split by
  cursor-positioning escapes and is not contiguous in the raw PTY
  stream, which is why earlier probe attempts missed it. Report-screen
  correctness is additionally covered by `pane read` captures and the
  diff harness `tui-fallback` checks.
- `session_unreachable` error text differs in detail between pinned TS
  and Rust (Rust carries socket/os-error context) — intentional,
  normalized in diff harnesses, covered by contract tests.
- conversations search-miss p95 91 ms vs 50 ms budget — see budget
  reconciliation; needs explicit maintainer acceptance or a follow-up
  ticket.

## Verdict

RC `27dd8c0` passes all static gates, all 14 diff harnesses, live
install/CLI/TUI/lifecycle verification on macOS, WSL2 test parity, and
perf budgets with two recorded deviations (secrets capability p95,
search-miss p95). Ready for maintainer
acceptance; release→main merge (PR #304) still awaits explicit
approval per operating model.
