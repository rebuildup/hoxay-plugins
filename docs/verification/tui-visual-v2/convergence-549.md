# tui-visual-v2 convergence record (#549)

Convergence record for the `herdr-plugins.tui-visual/v2` migration,
including the independent-review corrective phase. The canonical
specification is `docs/contracts/tui/visual-v2.md` (added in `9a063bb`,
amended by the #549-review corrective requirements via #584), which
supersedes `tui/visual-v1.md`; the v1 convergence record remains at
`docs/verification/tui-visual-v1/convergence-549.md`.

## Scope and authority

Every interactive plugin TUI console was migrated to the v2 console
grammar: per-screen §3 wireframes, the four-tier action model, badge
vocabulary, §2.6/§2.7 theme contrast floors, and — after the corrective
amendment — **content-first rows, domain grouping, master/detail at
≥92 cols, documented narrow degradation, and no compulsory four-band
skeleton** (layout composition is per-surface). Shared primitives live
in `crates/tui/src/console.rs` (`console_bands`, `context_strip`,
`render_list_row`, `console_group_header`, `fit_hint_text`,
`fit_console_hint_text`, `master_detail`); surfaces keep their own
composition — the primitives are not a shared screen template.

`rebuildup.sessions` stays CLI + hoxay GUI only per §3.16 / ADR-0040;
no interactive surface exists to migrate.

## Corrective phase (#549 independent review → #584–#593)

The independent visual review
([#549 comment](https://github.com/rebuildup/hoxay-plugins/issues/549#issuecomment-7481479773))
fixed per-surface corrective requirements. They were reflected into the
contract and decomposed into tickets on `530`:

| PR | Ticket | Scope |
| --- | --- | --- |
| #584 | #577 | contract amendment — corrective requirements canonized, four-band uniformity dropped |
| #585 | #578 | shared `master_detail` layout helper, `selected_row` promotion, §2.7-aligned floors, testkit styled-cell assertions |
| #587 | #579 | git repo console + forge consoles: master/detail split, aligned diffstat, section headers, row-status suppression, terminal-width (not pane-width) `WidthMode` |
| #588 | #580 | inbox: attention-first groups, title-priority rows, snooze relative time, selected-only settle |
| #589 | #581 | usage: structured overview (totals/cost/coverage/provider bars), `d` raw-detail key |
| #590 | #582 | artifacts/secrets/machines/mcp: health/invalid-first grouping, human-label rows, endpoint-only metadata, conditional outer status row |
| #591 | #583 | automations/checkpoints/controls/conversations/handoff/projects/projects-scripts/textgen: group headers, label-first rows, echo-strip removal, conditional footers |
| #593 | #592 | RC evidence: PTY recapture at final payloads, index renders (`png/`/`ansi/`/`before/`), real-terminal light/dark pixel corpus |

Notable corrective fixes found during evidence regeneration:

- `crates/tui::text::wrap_text` never hard-split an over-wide word at
  line start, so unbroken long strings (CJK without spaces, URLs)
  overflowed the width — fixed in `35ab9dd` and guarded by the
  `crates/tui::text` width-matrix tests.
- git-forge evidence `mouse` scenario retargeted to the new
  master/detail chip geometry; in-process `run_domain` loads need
  longer settles than the old subprocess path.
- All 15 plugin payloads rebuilt across darwin/linux/windows at each
  ticket HEAD; final payloads committed at `8eb067e` (source
  `35ab9dd`), `scripts/check-binary_freshness.sh` OK for all plugins.

## Round-2 corrective phase (#549 second review → #596–#602)

The second independent visual review
([#549 comment](https://github.com/rebuildup/hoxay-plugins/issues/549#issuecomment-7502426709))
found the round-1 evidence invalid (real-pixel captures were shell
errors, ANSI renders mixed post-alt-screen output, evidence was not
bound to SHA/fixtures) plus residual per-surface UI defects. Tickets
on `530`:

| PR | Ticket | Scope |
| --- | --- | --- |
| #603 | #596 | evidence harness: `capture/` toolkit (cap.py/ptylog.py/anchors.json/run-all.sh/selftest.sh) with rejection gates; named stable frames in `frames.json`; ANSI renderer replays only up to the named frame and rejects non-alt-screen output |
| #604 | #597 | git TUI: shared gutter/diff contrast, theme contrast floors, master/detail diff-action suppression, persisted multi-hunk fixture |
| #605 | #598 | inbox: wide two-line row anatomy, group-common footer dedup, title-priority metadata |
| #606 | #599 | usage: structured overview corrections |
| #607 | #600 | artifacts/machines/mcp/secrets: footer merge, probe-badge dedup, ID demotion, contract amendments |
| #608 | #601 | remaining surfaces: projects wide repo detail pane, controls scope-strip fix, conversations session-label fallback, handoff badge suppression, forge/textgen/automations/checkpoints dedup and human labels |
| pending | #602 | final RC recapture bound to `46ef81e`: 32 validated real-pixel PNGs + provenance sidecars, PTY evidence regenerated for all 16 surfaces, index renders (`png/`/`ansi/`) re-rendered, README provenance updated |

Round-2 evidence notes:

- `capture/run-all.sh` fixes: `--cwd` moved before the `--`
  separator (git), explicit `--` separators so env tokens cannot be
  misparsed, and `HERDR_USAGE_CONVERSATIONS_ROOT` repointed to the
  plugin root (`plugins/conversations`), which requires
  `bin/conversations` or `src/cli.ts` + `herdr-plugin.toml`.
- `docs/verification/artifacts-tui/drive.py` must not pin `ARTIFACTS_TUI_SESSION`
  for the socket-stub fixture: the named-session resolver conflicts
  with the ambient `HERDR_SOCKET_PATH`.
- Final payloads: all 15 plugins rebuilt at the merged `530` tree
  (commit `34ed1fc`, payload `build.git_sha` `2d82922`);
  `scripts/check-binary_freshness.sh` OK for all plugins at `46ef81e`.
- Real-pixel corpus regenerated under `tui-visual-v2-549/real-pixels/` (round-1 set
  retained in `tui-visual-v2-549/real-pixels/superseded/` for audit only).

## Round-3 corrective phase (#549 third review → #610–#612, #616)

The third independent visual review
([#549 comment](https://github.com/rebuildup/hoxay-plugins/issues/549#issuecomment-7517892935))
confirmed residual evidence-integrity defects (ambient `HERDR_*`
leakage into captures, unasserted grids, control-fragment echo,
chrome-only captures passing, no fixture/SHA binding) plus bounded
UI residuals (selected-row status contrast, unbounded wide list
regions, muted diff fills, duplicated footers, raw labels, unnamed
fallbacks). Tickets on `530`:

| PR | Ticket | Scope |
| --- | --- | --- |
| #613 | #610 | contract §2.7/§4 amendment + evidence hardening: data-bearing anchors, env isolation, asserted grids, echo-leak fix, `anchors_split` per-grid anchors, `manifest.py` binding scenario+frame+grid+fixture digest+SHA+image sha256 |
| #614 | #611 | shared roles/layout: `selected_*` status roles + `selected_row` promotion, muted tinted diff fills with colored +/- gutter, ≤100-cell list bound at ≥120 cols, usage summary band + fixed ≥16-cell provider bars + explicit scale |
| #615 | #612 | residuals: machines/secrets pushed-view footer merge (one footer at all widths), controls agent-echo removal, conversations untitled fallback dedup, handoff human relationship labels, automations missed→warning badge, checkpoints `unnamed checkpoint · <age>`, render-ansi default-fg fix, stacked-bar geometry assertion |
| pending | #616 | final RC recapture bound to `20cbc39`: 38 validated real-pixel PNGs (16 surfaces × dark/light + git/inbox/usage split grids) + sidecars + `manifest.json`, PTY evidence regenerated for all 16 surfaces, index renders (`png/`/`ansi/`) re-rendered, README/convergence provenance updated |

Round-3 evidence notes:

- Ambient-identity leaks the round-2 corpus silently depended on are
  now explicit fixture pins: `git tui --cwd /tmp/git-tui-repo`,
  `automations` via `HERDR_SOCKET_PATH=/tmp/auto-tui549/herdr.sock`
  (state fixture carries both the pinned and the default session
  keys so the socket-less PTY drive and the pinned real-pixel
  capture see identical data).
- `cap.py` rejects captures whose replayed grid differs from the
  asserted `--cols`/`--rows`; `ptylog.py` disables echo on both the
  window-side and child-side PTYs so pre-raw-mode input can never
  paint control fragments.
- Final payloads: all 15 plugins rebuilt at the merged `530` tree
  (611 payloads `build.git_sha` `0ad552b`, 612 payloads `683dc7e`);
  `scripts/check-binary_freshness.sh` OK for all plugins at
  `20cbc39`.

## Commit map (oldest → newest)

| Commit | Surface |
| --- | --- |
| `2287b91` | v2 console foundation: shared primitives, theme contrast floors, git/inbox/usage reference surfaces, spec contradiction fixes |
| `b0cdb32` | hint ellipsis width fix |
| `c4e4f6b` | git repo console: bands, tier model, in-body compare (§3.1) |
| `fdee028` | mcp console |
| `bf5bb1b` | machines console |
| `068df64` | secrets console |
| `5a3e873` | artifacts console |
| `138c9bf` | conversations console |
| `be07407` | textgen console |
| `0fc651b` | projects + projects-scripts consoles |
| `2d163d2` | checkpoints console |
| `289df5c` | automations console |
| `cb238d0` | controls console |
| `32c4f3d` | handoff console |
| `ed225d2` | git forge consoles (home + list/detail) |
| `7bc9215` | inbox console chrome |
| `2dd45a5` | usage console chrome |
| `0bb5cc6` | git-tui spike evidence regenerated on the v2 layout (all five scenarios, single fixture `/tmp/gitv2-fixture`) |

## Evidence

Per-surface PTY evidence lives in `spikes/<name>-tui/evidence/`
(`.txt` screen snapshots with `bg_rows` selection markers +
`.typescript` raw ANSI). Drivers: `spikes/<name>-tui/drive.py`.
Fixtures are scratch repos/state under `/tmp` (documented per driver);
`spikes/socket-stub.py` serves the herdr socket methods the consoles
need for pane-driven surfaces. A browsable per-surface render index
(console + narrow + same-input before/after + ANSI style captures as
PNGs) for visual acceptance review is
`docs/readme-assets/tui-visual-v2/README.md`; its Provenance section
records the final source SHA (`46ef81e`), payload build sha
(`2d82922`), fixtures, dimensions, and renderers.

Real-terminal pixels: `docs/verification/tui-visual-v2/tui-visual-v2-549/real-pixels/`
holds validated captures of all 16 surfaces in dedicated Ghostty
windows at the final payloads — dark (`#1e1e2e`) and light
(`#fdfdfc`) profiles, 960×650 pt, each gated by `capture/cap.py`
on window ownership, child liveness, alt-screen state, ready
anchors, and error absence. The invalidated round-1 set is retained
under `tui-visual-v2-549/real-pixels/superseded/`; the pre-correction corpus remains at
`docs/verification/tui-visual-v1/tui-visual-v1-549/real-pixels/` for old/new comparison.

Machine-checkable contract coverage: every touched plugin carries
styled-cell fixture assertions (`hoxay_tui::testkit` cell fg/bg/
modifier helpers + `TestBackend`) for group ordering, row anatomy,
selected-only affordances, narrow degradation, the ≥92 master/detail
boundary, and duplicate-strip/echo absence; `crates/tui::text` width-
matrix tests cover CJK/long-name clipping at 40/56/60/92/120 cols and
guard the `wrap_text` hard-split fix; `crates/tui::theme` tests assert
§2.7 resolved-pair contrast floors on canvas and raised/selected
surfaces in both themes.

Notable evidence work in this convergence:

- **git-tui**: the pre-v2 `mouse`/`mutations`/`fields`/`narrow`
  captures predated the migration and referenced a deleted fixture;
  all five scenarios were re-run against `/tmp/gitv2-fixture`. Mouse
  coordinates were retargeted to real band geometry — tab clicks now
  land on the scope strip and actually switch sections, the
  commit-row click opens the pager, and the diff-chip click prefers
  the unstaged file so the pager shows a real worktree diff. Fixture
  state is restored after mutating scenarios; initial settle raised
  to 3 s because repo-status resolution exceeds 1.5 s under load.
- **inbox**: chip clicks retargeted after the actions row became
  context-strip RowActions; narrow-mode group headers abbreviate
  (`attention→attn`, `organized→org`).
- **git-forge**: evidence driver made env-overridable
  (`GIT_FORGE_SOCKET`/`GIT_FORGE_PANE`/`GIT_FORGE_HERDR_BIN`); socket
  stub serves `session.snapshot`, `agent.list/get`, `pane.read`,
  `agent.read`.
- **usage**: fixture reproduces the committed report totals exactly
  (7 events, in=8,518 out=2,218 cache_read=56,000 cache_write=2,800,
  total=69,536, cost $0.258-class, sessions_with_usage=2; coverage
  issues=3, stale=0).

## Deviations and decisions

- **Compare results render in-body** (git §3.1.4): summary + file
  rows with a per-file diff affordance; the raw patch stays one
  `diff` away. The diff/commit/history pagers remain canvas surfaces.
- **Tier-2 actions menu** (`a`) per section carries disabled reasons;
  stage-all remaps to `S`, commit jump on `c`, diff-vs-parent on `d`.
- **Context strip shows aggregate state once**: per-group counts live
  only in body group headers (§2.2 — the same fact is never encoded
  twice on one screen).
- **Scope strip carries tabs/filters only**; navigation hints and
  section position moved to the status strip (§2.1).
- **Narrow-width degradation**: chips shed rightmost-first, context
  labels shorten, group headers abbreviate; hit regions are measured
  in cells, not chars.
- **`fit_hint_text`** splits hint groups only on spaced middle dots so
  compact pairs like `stage·unstage` never split mid-group.

## Gates

- `cargo clippy` / `cargo test -p hoxay-tui`: clean through each
  surface commit.
- `bun run validate:fast`: typecheck + lint pass; 374/375 tests pass.
  The single failure is `tests/mcp/native.test.ts` "stream drop emits
  gap + resync notices" — a timing-sensitive reconnect test (fixed
  1200 ms wait vs 500 ms backoff base) that fails under host load
  (load average ~15–19 during verification). `plugins/mcp/src/events.rs`
  and `crates/herdr-client` are untouched on this branch, so this is
  not a v2 regression; recorded as a pre-existing flake candidate.
- `scripts/check-binary_freshness.sh`: all plugin payloads rebuilt at
  the final source revision — aarch64-apple-darwin and
  x86_64-pc-windows-msvc (cargo-xwin) as local release builds,
  x86_64-unknown-linux-gnu via a zig-cc cross link
  (`x86_64-linux-gnu` target query; ring's `--target=` rewritten
  accordingly; `AR`/`ranlib` must point at `zig ar` because host macOS
  `ranlib` silently produces empty ELF archives). Final payloads
  committed at `8eb067e` encode `build.git_sha` `35ab9dd`; freshness
  gate reports OK for all 15 plugins and `freshness-windows` CI is
  green on every merged PR. Note: on the verification host,
  exec/mmap of the `artifacts`/`conversations` arm64 payloads is killed
  by the local sandbox policy (same bytes run fine from `/tmp`); the
  freshness gate is unaffected in CI.

## Performance

v2 is presentation-layer only: same event loops, hit maps, and
widget-tree shapes; `Theme` resolves once per app and console
primitives are O(rows × width). No perf-relevant paths changed.

Key-latency was measured on the three priority surfaces with
`scripts/perf/key-latency_probe.py` (real PTY, 120x40, 60 samples,
j/k alternation, isolated XDG + socket-stub fixtures; host load
average ~13–15 during measurement). Raw probe output:
`docs/verification/tui-visual-v2/{git,inbox,usage}-key_latency.json`.

| Surface | first_byte p50 | first_byte p95 | first_byte p99 | misses |
| --- | --- | --- | --- | --- |
| git repo console (`git tui`) | 0.50 ms | 2.53 ms | 4.27 ms | 0 |
| inbox console (`inbox tui`) | 0.53 ms | 0.65 ms | 4.14 ms | 0 |
| usage console (`usage tui`) | 0.80 ms | 1.18 ms | 5.13 ms | 0 |

`first_byte` (key write → first response byte) is the probe's
key→render metric and sits well inside the `tui-surfaces/v2` budget
(p95 ≤ 16 ms / p99 ≤ 33 ms) on every surface. `settled_ms` (key write
→ last byte of the post-key burst) reads ~0.4–2.0 s because
selection changes schedule async follow-up work (status refresh,
diff/detail loads) whose frames land seconds later; that is data
latency, not render latency, and matches pre-v2 behavior. Per-surface
v2 key-latency probes for every migrated console also already exist
in `docs/verification/performance-baseline/native-performance-baseline/` (`kl-*-tui-key.json`,
`NNN-*-tui-v2-key.json`; e.g. git p95 0.72 ms, inbox 0.79 ms,
usage 0.54 ms on a quieter host) — today's spot-checks are the same
order of magnitude, so nothing regressed under load. Remaining
surfaces share the same `console.rs` render path and event-loop
structure; consolidated numbers stay aggregated at the #298 RC
boundary per program scope.

## Release boundary

- All work lands on `530` (the release integration branch); ticket PRs
  #584–#593, the round-2 corrective PRs #603–#608, and the round-3
  corrective PRs #613–#615 merged in dependency order. `530` → `main`
  still requires explicit maintainer authorization.
- #549 stays open pending **external independent visual acceptance** —
  the agent-side evidence package (contract, merged PRs, styled-cell
  assertions incl. composed-cell contrast, PTY before/after, ANSI
  style renders, validated real-terminal light/dark pixels bound to
  `20cbc39` with `manifest.json`) is complete and indexed for the
  reviewer.
- Binary payloads are committed per ADR-0037 (self-referential sha is
  impossible by construction); the final set records build shas
  `0ad552b`/`683dc7e` (source tree identical to `20cbc39` for
  `plugins/` + `crates/`).
