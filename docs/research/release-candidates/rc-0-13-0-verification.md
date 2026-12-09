# RC verification — v0.13.0 (Native Performance Program, `#286`/`#298`)

Verification record for the v0.13.0 release candidate — the final RC gate
of the Native Performance Program (Issue #286), executed under Issue #298.
This is the first release whose plugin surface is fully native Rust
(ADR-0035 prebuilt binaries; the TypeScript implementations were retired
during the wave migrations and remain reachable only through the pinned
diff harnesses).

Fixed target:

- Code under test: `release-0-13-0` @
  `a8ff95ef14805c7d75df805b8ca7a933b922069e`
  (merge of PR #374 — Windows spawn shim; functional content identical
  to `ab29a6e`/PR #372 merge)
- Evidence SHAs: perf re-measurement and diff harnesses at `f28e7cb`
  (payload commit on `release-0-13-0`; plugin CLI/TUI sources unchanged
  between `f28e7cb` and `a8ff95e` except the #371 TUI init fix at
  `ba222a0`, which does not touch measured CLI paths); live verification
  payloads report `build.git_sha = ba222a0` (macOS/Linux) and
  `ba222a0`/`a8ff95e` checkouts on Windows
- herdr: `0.9.5` everywhere (macOS mise binary, WSL2 mise binary,
  Windows `0.9.5-x86_64-pc-windows-msvc` standalone package)
- Rust toolchain pinned `1.100.1` (`rust-toolchain.toml`)
- Platforms exercised: macOS arm64 (host), Linux x86_64 (WSL2 live
  session), Windows x86_64 (device-windows live session)

## Environment

| Env | Host | Session | Isolation |
| --- | --- | --- | --- |
| macOS | local (arm64) | `rc298t` | `scripts/herdr-isolated.sh` (#368/#369): ambient `HERDR_*` stripped, XDG roots + `HERDR_SOCKET_PATH` pinned under `/tmp/herdr-rc298t`; headless `herdr --session rc298t server` |
| WSL2 | `device-wsl` | `rcw` | same wrapper, `HERDR_ISO_ROOT=$HOME/herdr-iso-rcw` (survives `/tmp` cleaning); plugins `plugin link`ed from `~/hp-371` worktree @ `ba222a0` |
| Windows | `device-windows` | `rcw` | XDG + socket pinned under `C:\Users\rebui\rcw`; plugins `plugin install`ed from GitHub @ `release-0-13-0` |

Incident note (carried from earlier round, still applicable): plugin CLI
calls without `HERDR_SOCKET_PATH` reach the user's live session — the
`herdr-isolated.sh` wrapper (#369) now makes the safe path the default
and is mandated by AGENTS.md §4.

WSL2 incident this round: the Windows host C: drive reached 0 bytes
free, corrupting the WSL VHDX (bus errors on all binaries). ~15 GB was
reclaimed from Temp/npm/pnpm caches, `wsl --shutdown` + restart
recovered the distro; `/tmp` state was lost and the session was
rebuilt under `$HOME`. No user data was deleted.

## Static gates (on RC tree, via CI on `release-0-13-0`)

| Gate | Result |
| --- | --- |
| `bun run validate:fast` | PASS — CI `check` job green on every merge through `a8ff95e` |
| `cargo clippy --workspace --all-targets -D warnings` | PASS — CI `rust` job |
| `cargo test --workspace` | PASS — CI `rust` job |
| `scripts/check-binary_freshness.sh` | PASS — all 14 launchers; changed plugins report `git_sha=ba222a0`, unchanged `18bef69`; drift-free vs `a8ff95e` |
| Diff harnesses `tests/*/diff.ts` (14/14) | PASS @ `f28e7cb` — pinned-TS vs Rust parity; `diff-automations` timestamp-normalization flake fixed in `64e2cbb` (shared/volatile ISO timestamp classification) |
| Manifest tests (`tests/repo/manifests.test.ts`) | PASS — payload enumeration covers `<name>.exe` (#370) |

## Live verification

### Install / update / capability

- **macOS**: all 14 `plugin link`ed into `rc298t`; `capability`
  reports `git_sha=18bef69` for the eight unchanged plugins and
  `ba222a0` for the six TUI-fixed ones (rebuilt payloads).
- **Linux (WSL2)**: all 14 `plugin link`ed from `~/hp-371` @ `ba222a0`;
  payloads `capability` → `git_sha=ba222a02` for the six rebuilt
  plugins.
- **Windows**: all 14 `plugin install rebuildup/hoxay-plugins/plugins/
  <name> --ref release-0-13-0` + `plugin update`; `plugin log` shows
  the `[[build]]` shim (`cmd /c copy /y bin\<name>.exe bin\<name>`)
  executed per install (#373). `plugin action invoke status --plugin
  rebuildup.git` → exit 0 with real git-status JSON.

### TUI render + interaction (the #371 fix)

Defect found and fixed this round: seven `tui_main` entrypoints
(automations, checkpoints, handoff, mcp, projects ×2, textgen) created
a ratatui `Terminal` without raw mode or the alternate screen, then
called `terminal.clear()` — a DSR cursor-position query that stalls
~2 s or fails on herdr panes — so key events arrived as literal text
and the TUIs were effectively read-only. Fixed by porting the inbox
pattern (`enable_raw_mode` → `EnterAlternateScreen` → no
`terminal.clear()` → restore on exit), PR #372.

Post-fix interaction evidence (`pane send-keys` + `pane read`):

| OS | Session | Verified keys |
| --- | --- | --- |
| macOS arm64 | `rc298t` | automations `d` (drivers pager), `n` (create form); projects `n` (register form); checkpoints `c` (capture confirm); handoff `c` (pane picker); textgen `j` (selection move); mcp `j`/`t` (scroll/tools view) |
| Linux x86_64 | `rcw` (WSL2) | automations `d`, `n`; mcp `t`; projects `n`; checkpoints `c`; handoff `c`; textgen `j` — all drive the UI |
| Windows x86_64 | `rcw` | all 14 `plugin pane open` render real content; mcp `j` scrolls (1/291 pager) |

Text-frame captures for all 14 plugins: `docs/verification/rc-0-13-0-tui/`
(some files predate the #371 fix and show the literal-key defect —
kept as defect evidence; `fullwidth/` holds tab-placement recaptures
at normal width). An independent review of the capture set: all
list/detail/overlay patterns coherent, no garbled escapes or broken
box-drawing; the only findings were the expected pre-fix key echoes,
narrow-pane truncation in the original git/git-forge captures
(resolved by the `fullwidth/` recaptures), and absent always-visible
footer hints on machines/secrets/textgen/projects-scripts (help remains
available via `?`; minor inconsistency, not a contract violation —
tui-v1 §6 mandates the help surface, not a persistent footer). One
cosmetic artifact noted: git-forge leaves a stray ` Git Forge`
fragment on the bottom row. Pixel screenshots and video were not
captured headlessly (no attached herdr client → no pixel surface
exists) — flagged for the human-acceptance pass, which is a separate
step per #298.

### Windows spawn path (#373)

ADR-0037 assumed CreateProcess `.exe` appending; disproven on real
hardware — the extensionless `bin/<name>` sh launcher shadows the
search (`os error 193`) for **every** manifest command, not just
panes. Fix: per-plugin `[[build]]` scoped `platforms=["windows"]`
copies `bin/<name>.exe` over `bin/<name>` at install. Verified
end-to-end: install @ `a8ff95e` → pane open ×14 → TUI render →
action invoke. `plugin link` skips build commands — linked checkouts
on Windows need a manual copy (documented in manifests + ADR-0037).

### Lifecycle

- `plugin disable`/`enable`: verified earlier round on inbox; pane
  open refused while disabled.
- Rollback: `plugin uninstall` → `plugin install --ref <prev>` →
  reinstall at `release-0-13-0` verified earlier round; herdr retains
  multiple install generations side by side (observed `33116-0`,
  `43412-0`, `54588-0` coexisting on Windows) — version coexistence
  is herdr-native.
- `plugin update`: all 14 updated to `release-0-13-0` on Windows.

## Performance re-measurement (`f28e7cb`, warm cache, `scripts/perf/measure.ts`)

Raw JSON: `docs/verification/performance-baseline/native-performance-baseline/92–96-*.json`.

| Probe | p50 | p95 | p99 | Budget | Verdict |
| --- | --- | --- | --- | --- | --- |
| secrets capability | 9 | 11 | 11 | — | PASS (was 35 — detect-cache fix #365) |
| conversations search (hit) | 11 | 13 | 13 | ≤50 indexed | PASS |
| conversations search (miss) | 13 | 15 | 18 | ≤50 indexed | PASS (was 91 — memchr prefilter #365; **deviation resolved**) |
| usage full (10k events) | 99 | 120 | 121 | — | PASS |
| inbox list | 11 | 13 | 13 | — | PASS |

Both deviations recorded at the `27dd8c0` gate (secrets capability
p95 35 ms, search-miss p95 91 ms) are **resolved** by the #365 perf
fixes and re-measured under budget. TUI `data_usable` figures from the
earlier round stand (inbox 18.8 ms, conversations 27.8 ms, usage
~1.0–1.3 s including a fixed 800 ms probe delay); the #371 init change
adds only raw-mode/alt-screen setup (~µs) before first frame.

## Platform coverage

- **macOS arm64**: full verification (install/link, CLI, TUI render +
  keys, lifecycle).
- **Linux x86_64**: WSL2 live session — install/link, TUI render +
  keys on the six #371-fixed plugins; `validate:fast` parity from
  earlier round; payloads freshness-verified.
- **Windows x86_64**: device-windows live session — install ×14 with
  `[[build]]` shim, pane open ×14 with TUI render, action invoke,
  key input on mcp. Payloads built via cargo-xwin
  (x86_64-pc-windows-msvc) since `binaries.yml` is not dispatchable
  (absent from `main`).

## Known gaps / honest deviations

- Pixel screenshots / video of TUI screens were not captured (headless
  panes have no pixel surface); evidence is `pane read` text frames +
  PTY probes. Human acceptance pass should include real-screen
  review — recorded as an acceptance-step item, not a verification
  failure.
- Key→render latency harness was absent at first freeze; built and run
  post-merge as `scripts/perf/key-latency_probe.py` (PTY, alternating
  j/k, 60 samples/plugin). **All 14 TUIs PASS the p95≤16 ms/p99≤33 ms
  budget on macOS arm64 AND Linux x86_64 (WSL2)** — macOS worst p95
  3.98 ms (checkpoints) / p99 26.0 ms (automations); WSL2 worst p95
  0.65 ms, p99 ≤10.9 ms. Raw JSON `../../verification/performance-baseline/native-performance-baseline/kl-*.json`
  (macOS) and `linux-kl-*.json` (WSL2 @ `ba222a0` payloads).
  WSL2 projects showed one non-reproducing 334 ms p99 outlier in the
  first sweep; two 100-sample confirmations max ≤0.9 ms — recorded as
  environmental tail, not a defect. Windows leg not measured
  (functional TUI verification only). Probe caveat: measures the
  plugin's own render loop under a direct PTY, not herdr's pane
  compositing layer.
- `plugin link` on Windows does not run `[[build]]` — manual shim copy
  required (documented).
- `device-lab-win` (100.84.109.16) remained unreachable — external,
  isolated; device-windows covered the Windows leg.
- conversations search-miss and secrets-capability budget deviations
  from the earlier gate are resolved (see perf table).
- Idle soak (post-merge addition): 4 representative TUIs (inbox,
  conversations, usage, git) held 90 s under PTY — RSS flat
  (~7–8 MB each, no growth), CPU 0.0 % after settle. Raw:
  `../../verification/performance-baseline/native-performance-baseline/idle-soak.json`.
- Long-run soak (post-#378 candidate): same 4 TUIs held **30 min**
  under PTY via `scripts/perf/idle-soak_probe.py`, 30 samples @ 60 s —
  RSS stable at ~5.8–6.8 MB after startup (max delta within startup
  noise, no monotonic growth), mean CPU 0.18–0.40 %, max 0.51 %.
  Raw: `../../verification/performance-baseline/native-performance-baseline/idle-soak_30m.json`. Scope:
  30 min idle on macOS arm64; multi-hour and Windows legs not run.

## Verdict

RC `a8ff95e` passes static gates (CI), all 14 diff harnesses, live
install/update/lifecycle on three OSes, interactive TUI verification
on three OSes (post-#371), Windows spawn-path verification (post-#373),
and perf budgets with **zero open deviations**. Ready for maintainer
acceptance; release→main merge (PR #304) still awaits explicit
approval per operating model.

## Post-#378 update — new candidate `fdd0d14`

#378 (post-RC hardening, wave-1 independent review findings) was pulled
into scope for this RC per maintainer direction — freeze was not used
as a deferral reason. PR #383 merged as `fdd0d14`; this is the current
release candidate.

### What changed

- `plugins/usage/src/source.rs` — `run_conversations_cli` env scrub
  extended to the full 6-variable plugin-identity set
  (`HERDR_PLUGIN_STATE_DIR/CONFIG_DIR/ID/ROOT/CONTEXT_JSON/PANE_ID`),
  matching inbox/git; `run_with_timeout` pipe drains are byte-capped.
- `plugins/git/src/{git,gh,inboxlink}.rs` — `spawn_bounded`, `run_gh`,
  `run_stream_bounded` (stderr), and inboxlink plugin-CLI calls now
  drain stdout/stderr through `read_capped` (cap+drain): the 16 MiB
  `max_buffer` is enforced mid-stream instead of only after an
  unbounded `read_to_end`; stderr is capped too (was unbounded).
- `crates/herdr-client/src/socket.rs` — Windows named-pipe reads now
  honor the ack-phase timeout via `WinPipeReader`
  (`PeekNamedPipe` poll + `ReadFile`), replacing the no-op
  `set_read_timeout`; `request`/`subscribe` can no longer block
  indefinitely on win32. Unix path is behavior-identical
  (`try_clone` + `BufReader`, same timeout semantics).

### Re-verification at the new candidate (minimal sufficient scope)

| Gate | Result |
| --- | --- |
| `cargo check` macOS + `x86_64-pc-windows-msvc` | PASS |
| `cargo test -p hoxay-herdr-client -p git -p usage` | PASS |
| `bun run validate:fast` | PASS — CI `check`/`rust` green on PR #383; 319 tests |
| Payload rebuild | 14 plugins × 3 OSes rebuilt @ `aae6c16` (macOS arm64 local, WSL2 Linux, cargo-xwin Windows); `check-binary_freshness.sh` 14/14 OK, drift-free vs `fdd0d14` |
| Diff harnesses `tests/*/diff.ts` (14/14) | PASS on the new payloads — 100% identical (automations 183/183) |
| Key→render latency re-measure (`key-latency_probe.py`, 60 samples/plugin, macOS arm64) | **14/14 PASS** — worst p95 1.17 ms (mcp), worst p99 3.72 ms (artifacts) vs budget 16/33 ms. Raw: `../../verification/performance-baseline/native-performance-baseline/kl-*-tui-key.json` (re-measured @ `aae6c16` payloads) |

Unix socket semantics are unchanged, so the earlier 3-OS live
verification (install/lifecycle/TUI keys) and perf tables above remain
valid evidence for the shared code paths; the delta-specific checks
above cover the changed surfaces.

Windows named-pipe timeout — **live-verified on device-windows**
(2026-12-01): a test named-pipe server (`NamedPipeServerStream`, byte
mode) accepts the client and drains request bytes but never responds.
Shipped `mcp.exe` (`aae6c16`) running `capability --socket <pipe>`
returned in **2070 ms** with
`session.reachable=false, "herdr request session.snapshot timed out
after 2000ms"` — the `WinPipeReader` deadline fired exactly as
designed (pre-fix this path blocked indefinitely). A minimal
`sockprobe` reproduction confirmed the same at the `socket::request`
layer. Note: an earlier test-server variant that stopped reading after
the first `Read` blocked the client's *second* `WriteFile` — a .NET
pipe artifact, not a client defect; against a continuously-draining
pipe (as herdr's real server behaves) both writes complete normally.

### Real-screen evidence (new)

`docs/verification/rc-0-13-0-screen/` — 14 JPEG captures of the actual
herdr TUI in Terminal.app on the isolated `rc298t` session, taken via
the normal usage path (`plugin pane open --entrypoint main` →
`session attach` → `tab focus`). Agent-side pixel review is impossible
in this environment (no vision model), so each capture was verified by
OCR text extraction — all 14 show the expected plugin TUI
header/empty-state/key-hint content (see the directory README for the
per-file mapping). Human pixel review remains an acceptance step.

Observed lifecycle note (recorded in the screen README): three panes
opened via CLI before the TUI client attached rendered blank until
re-opened — a herdr pane-size/attach-timing behavior, not a plugin
defect (same binaries render correctly standalone and on reopen).

### Acceptance prep status for #298

- Agent-verifiable criteria: all converged at `fdd0d14` (this section
  + sections above).
- Remaining for maintainer acceptance: human pixel review of
  `rc-0-13-0-screen/`, normal-usage-path interactive pass, and the
  explicit `release-0-13-0 → main` approval (PR #304).

## Final convergence update — `8686178` (2026-12-01)

Post-`8686178` the branch carries docs/evidence-only changes (PR #390);
payload binaries remain built from `aae6c16` with zero source drift
(`check-binary_freshness.sh` 14/14 OK re-run at this HEAD).

### Real-screen evidence — systematic review

`docs/verification/rc-0-13-0-screen/` holds 14 JPEG captures + a 10 s video
of the real herdr TUI (Terminal.app, isolated `rc298t`). The earlier
OCR spot-check was upgraded to a per-file systematic cross-check: all
14 JPEGs were upscaled and OCR'd, and each was matched against the
plugin's expected header/empty-state/key-hint content and the
`rc-0-13-0-tui/` text frames — **14/14 consistent**. The single
`git.jpg` difference vs the text frames is explained: the screenshot
session's repo was on `release-0-13-0` with uncommitted changes, and
the TUI correctly rendered that real state (`unstaged 14 / untracked 1`).
Pixel statistics confirm no blank/broken frames (non-white ≈99.8 %,
mean luminance 47–52 on every file). Agent-side vision review remains
impossible in this environment (no vision-capable model); human pixel
sign-off stays an acceptance step. An upstream Issue draft for the
pre-attach blank-pane observation is recorded in the screen README
(posting is a maintainer decision; related upstream #5530 noted).

### Acceptance prep

`docs/research/release-candidates/rc-0-13-0-acceptance.md` — maintainer-facing normal-path
install (`herdr plugin install ... --ref release-0-13-0`), per-plugin
TUI checklist keyed to the screen captures, known observations, and
rollback steps.

### Idle soak — Windows leg (new)

`scripts/perf/windows-idle_soak_probe.py` (ConPTY via pywinpty +
psutil RSS/CPU sampling) ran the same 4 TUIs — inbox, conversations,
usage, git — on **device-windows** for **1800 s**, 30 samples @ 60 s,
against the `aae6c16` `.exe` payloads. Result
(`../../verification/performance-baseline/native-performance-baseline/idle-soak_30m_windows.json`):

- RSS stable ~5–12 MB per TUI, no monotonic growth (inbox decreased
  7024→5448 KB; max deltas within startup noise)
- steady-state CPU ~0.2–0.5 %; mean incl. the t=0 startup sample
  0.5–1.2 %; single 15.8 % spike was the usage startup sample only

This closes the "Windows soak leg" gap; the multi-hour leg is covered
by the macOS run below.

### Idle soak — multi-hour leg (new)

The same 4 TUIs were held **2 h** under PTY on macOS arm64
(`idle-soak_probe.py`, 60 samples @ 120 s; raw
`../../verification/performance-baseline/native-performance-baseline/idle-soak_2h.json`):

- RSS stable ~5.5–6.8 MB per TUI after startup; no monotonic growth
  (first-sample deltas are pre-init noise, same pattern as the 30 min leg)
- mean CPU 0.19–0.42 %, max 0.81 % — no timer spin or leak over 2 h

With the Windows 30 min leg above, the long-run/idle criterion now has
macOS multi-hour + Windows coverage; a Windows multi-hour leg remains
out of scope (recorded honestly).

## Screen evidence v2 — recapture after contamination finding (2026-12-01)

Maintainer review rejected the v1 screen evidence
(`rc-0-13-0-screen/` first capture set): all 14 JPEGs contained
After Effects windows/dialogs and real user session metadata. The set
was fully replaced.

### What was exposed in v1 (assessment)

- After Effects application windows and project filenames
  (`Crash_101.aep`, `.ae-a8n-verify`, `After Effects OS`) — captured
  because v1 used region/full captures while AE windows were frontmost.
- Real conversation session metadata in `conversations.jpg`/`mcp.jpg`:
  provider session IDs, cwds under `rebui/Documents/...`, and project
  codenames — the conversations plugin resolves transcripts from the
  real `~/.claude` because `HOME` is not isolated (only XDG dirs are).
- No credentials, tokens, or secret values were observed in the frames.
- Exposure scope: the images were committed to the **public**
  `release-0-13-0` branch (not yet merged to `main`; PR #304 pending).
  Git history on the release branch retains the v1 blobs. Whether to
  rewrite branch history before `release-0-13-0 → main` is a maintainer
  decision — recorded here, not acted on unilaterally.

### v2 recapture

- New isolated session `rc298v` (`/tmp/herdr-rc298v`), 14 plugins
  `plugin link`ed from the RC payload tree (`aae6c16` binaries).
- Representative fixture data injected per plugin (see screen README
  table): fixture git repo, a real `claude` agent turn in the fixture
  repo indexed by conversations (6 events), registered project/
  artifact/automation/checkpoint/handoff/secrets-binding entries.
  No real user transcripts, paths, or secrets appear in any frame.
- Capture method fixed: `screencapture -l<windowid>` (per-window
  capture) instead of region capture — overlapping applications cannot
  appear. Video `rc298v-screen.mp4` recaptured the same way.
- Agent-side OCR re-verified all 14 frames: no foreign-app content,
  fixture data visible in each plugin's main screen.
- Independent vision review: performed 2026-12-01 by an image-capable
  agent (opencode CLI + `nemotron-3.5-super-vl-free`, separate context
  from the capture author). First pass flagged the herdr welcome modal
  overlay on several frames and After Effects bleed-through in the
  first video cut; all 14 JPEGs were recaptured after dismissing the
  modal and the video was re-recorded window-only
  (`screencapture -V13 -l<windowid>`). Final result: 14/14 ALL_PASS,
  video frames CLEAN. Details in `rc-0-13-0-screen/README.md`.

## Post-panel-TUI re-verification — `d66b9c0` (2026-12-02)

After the `8686178` convergence, program #392 (panel-centric TUI,
ADR-0038 / `tui-surfaces/v1`) merged in full: tickets #393–#413
(PRs #395–#426) rewrote every plugin TUI surface — primary list +
docked context panel (sheet fallback <92 cols), expanded views,
overlay modals, and SGR mouse parity — and updated
`docs/program/tui-coverage.json`/`.md` as the coverage ledger.
New fixed candidate: `release-0-13-0` @
`d66b9c00cf5c5f60d986631a8db8fed7cd61de48`.

### Delta vs the previously verified candidate

Non-TUI source changes since `f28e7cb`/`a8ff95e` are limited to
`aae6c16` (#378 subprocess/env/pipe hardening — already re-verified
in the "Post-#378 update" section) plus docs/evidence. Everything
else is `tui*.rs` presentation code, payload rebuilds, and the
coverage ledger. CLI dispatch, manifest, distribution, and public
contracts are unchanged by the rollout.

### Static gates at `d66b9c0`

| Gate | Result |
| --- | --- |
| `bun run validate:fast` | PASS — 319 tests, re-run locally at this HEAD |
| `cargo clippy --workspace --all-targets` | PASS — clean |
| `scripts/check-binary_freshness.sh` | PASS — 14/14 launchers at `d66b9c0` |
| CI (`check` + `rust`) | PASS — green on every merge through PR #426 |

### CLI perf re-measurement (`d66b9c0`, np287 fixtures, `measure.ts`)

Raw JSON: `../../verification/performance-baseline/native-performance-baseline/129–133-d66b9c0-*.json`.

| Probe | p50 | p95 | p99 | f28e7cb p95 | Budget | Verdict |
| --- | --- | --- | --- | --- | --- | --- |
| secrets capability | 9 | 9 | 9 | 11 | — | PASS |
| conversations search (hit) | 11 | 11 | 11 | 13 | ≤50 indexed | PASS |
| conversations search (miss) | 11 | 12 | 12 | 15 | ≤50 indexed | PASS |
| usage full (10k events) | 67 | 70 | 70 | 120 | — | PASS (improved) |
| inbox list | 10 | 10 | 10 | 13 | — | PASS |

(inbox list first sweep showed p95 26 ms on a cold rc298v socket;
a 10-warmup confirmation settled at p95 10 ms — recorded as
startup noise, JSON `133` is the confirmed run.)

### TUI key→render at `d66b9c0`

Spot re-run of `key-latency_probe.py` on the four surfaces touched
by later rebuilds (inbox, git main, projects registry, usage),
60 samples each against the isolated `rc298v` session. Raw JSON:
`../../verification/performance-baseline/native-performance-baseline/134–137-d66b9c0-*-tui-key.json`.

| Probe | p50 | p95 | p99 | Budget (16/33 ms) |
| --- | --- | --- | --- | --- |
| inbox | 0.73 | 0.91 | 0.92 | PASS |
| git | 0.51 | 0.58 | 0.69 | PASS |
| projects | 0.27 | 1.01 | 1.43 | PASS |
| usage | 0.31 | 0.62 | 0.66 | PASS |

The remaining 10 surfaces keep their per-ticket baselines
(`97–128-*.json`, recorded at each rollout commit). Those payloads
are byte-identical to the `d66b9c0` binaries for untouched plugins
(freshness gate verifies per-plugin `git_sha`), so the ticket
measurements carry over unchanged.

### Real-screen evidence (new candidate)

`docs/verification/rc-0-13-0-screen-panel/` — 14 JPEG + 14 s video
(`rc298w-screen.mp4`) captured at `d66b9c0` payloads on the reused
isolated session `rc298v` (`/tmp/herdr-rc298v`), inheriting the v2
fixture state (no re-seeding needed). Method identical to v2:
Terminal.app attach, per-tab `herdr tab focus`,
`screencapture -l<windowid>` window-unit capture.

- OCR (tesseract): all 14 frames show the panel TUI with fixture
  data; no foreign-app or real-user content.
- Independent vision review (opencode + `nemotron-3.5-super-vl-free`,
  separate context from the capture author): **14/14 PASS**;
  video frames t=1/5/9/13 s **4/4 CLEAN**.
- `rc-0-13-0-screen/` (v2, payload `aae6c16`) is retained for
  history but shows the pre-rollout UI — the panel directory is the
  current candidate's screen evidence.

TUI operation-transition evidence (panel/overlay/expanded/narrow
sheet/mouse) lives in `docs/verification/<plugin>-tui*/` per rollout
ticket; `docs/program/tui-coverage.json` maps every surface to its
evidence and records click+wheel parity and the <92-col sheet
fallback. The RC payloads are the same binaries those scenarios
exercised.

### Idle soak — panel TUIs (new leg)

`scripts/perf/idle-soak_probe.py --duration-s 1800 --interval-s 120`
held **all 14 panel TUIs** under PTY simultaneously against the
isolated `rc298v` env (30 samples @ 120 s). Result:
`../../verification/performance-baseline/native-performance-baseline/idle-soak_panel_30m.json`:

- RSS settles at ~5.8–6.2 MB per TUI after startup; first-sample
  deltas (e.g. handoff/mcp/projects/secrets/textgen ~2.4–5.9 MB)
  are pre-init noise identical to the earlier legs — last-vs-max
  shows no monotonic growth on any surface.
- Mean CPU 0.23–0.50 %, max 0.67 % across all 14 — no timer spin
  or leak over 30 min.

With the earlier legs (2 h macOS + 30 min Windows on the
pre-rollout TUIs), idle/resource stability now also covers the
panel surfaces on macOS arm64; Windows/WSL panel legs remain an
acceptance-prep option (see gaps).

### Honest gaps carried forward

- Windows (device-windows) and WSL2 (device-wsl) live legs predate
  the rollout: payloads are freshness-verified for all three OSes,
  but the new panel TUIs were exercised live only on macOS arm64.
  A Windows/WSL spot re-check of 1–2 TUIs is a reasonable
  pre-acceptance step if the maintainer wants cross-OS TUI
  confidence; recorded as an acceptance-prep option, not a
  verification failure.
- Idle soak is 30 min on macOS only; the earlier 2 h macOS + 30 min
  Windows legs covered the pre-rollout TUIs.
- Human pixel sign-off and `release-0-13-0 → main` (PR #304) remain
  maintainer decisions, unchanged.
