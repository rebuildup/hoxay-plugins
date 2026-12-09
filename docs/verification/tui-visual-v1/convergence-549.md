# tui-visual-v1 convergence review (#549)

Convergence ticket of program #530 (`docs/contracts/tui/visual-v1.md`,
design record `docs/verification/tui-visual-v1/review-532.md`, OpenCode reference
`anomalyco/opencode @ 88e5f304`, `packages/tui`). All surface migrations
(#534–#548) are merged on `530`; this record closes the program's
acceptance review.

**Final input revision reviewed:** `530` @
`6ed75f9b370c358155e78105dca072d15ffdf1ec` (merge of #568) plus the
convergence fixes recorded below, committed on branch `549`.

## Independent image-capable review — status

A representative corpus of 17 rendered PNGs was produced from the
committed PTY evidence (`docs/verification/*-tui/*.txt` →
`docs/readme-assets/render-tui.py`) covering every migrated surface's
console plus dialog/compare states, with the review spec at
`docs/verification/tui-visual-v1/tui-visual-v1-549/review-spec.md` (grounded in the
contract and the #528 failure modes). The images are committed under
`docs/verification/tui-visual-v1/` so a later image-capable reviewer can
re-run against the same inputs.

The automated reviewer harness (`agent review run`, dotfiles visual
review harness) was attempted and is **blocked by quota/auth, not by
the artifacts**:

- `local` executor (agy / Gemini): `RESOURCE_EXHAUSTED` — weekly quota
  at 0%, resets ~2026-12-08.
- `herdr` executor: sandboxed `mise` install of the agy CLI fails with
  `Operation not permitted`.
- `agent task run` alternates: `omp.kilo` and `omp.modelscope` returned
  credential/authorization failures; `omp.openrouter`, `omp.minimax`,
  `claude.*` routes reject `task run` (ambient credentials / adapter
  restrictions); remaining managed routes expose no vision-capable
  model.

Per the visual-review skill, an unavailable screenshot review is
recorded as **not performed** rather than simulated. The review below
was executed by the implementing agent against the PTY text snapshots
(including `bg_rows` selection markers) and the rendered PNG corpus —
it is a self-review, explicitly weaker than the independent
image-capable pass the ticket asks for. The PNGs + spec are committed
so the independent pass can run once reviewer quota recovers; this is
the one acceptance item left open.

## Findings and fixes applied in this ticket

Self-review of the full evidence corpus against the contract surfaced
two real residuals, both fixed and re-evidenced:

1. **checkpoints `limit` chip rendered `[[ limit 500 ]]`** —
   `plugins/checkpoints/src/tui.rs` wrapped the label in literal
   brackets inside `button()`, which already supplies the chip
   affordance. Fixed to `limit N`; all five evidence scenarios
   regenerated (`docs/verification/checkpoints-tui/`).
2. **usage section tabs used `[ label ]` brackets for the active tab** —
   diverged from the git reference convention (` label ` +
   `theme.primary`). Fixed in `render_section_tabs`; all three
   scenarios regenerated (`docs/verification/usage-tui/`).

## #528 failure-mode audit (all surfaces)

| Failure mode | Result |
| --- | --- |
| Arrow-only selection | Reject — every list surface renders `▌`/`theme.selected` pad rows or bg highlight; `bg_rows` markers verified in evidence headers across all 15 surfaces |
| Bracket-button walls | Reject after fix — action clusters use `button()` chips (bounded sets: reload/force, capture/save group, etc.); the two literal-bracket residuals above were the only violations and are fixed |
| ID-only list | Reject — artifacts rows are title-first with badges; other lists carry title/status/context columns (checkpoints rows show kind+label+group, not bare ids) |
| Duplicated raw diff headers | Reject — git diff/compare surfaces render parsed hunks under a single titled dialog header; no `diff --git` lines in evidence |
| Border-only menus | Reject — all overlays use raised dialog chrome (`dialog_header` + body + footer hints); border-only boxes remain only where a titled dialog is intended |
| Truncated hints | Reject — footer hints clip at the right edge while the position indicator stays visible; verified at w40 in narrow scenarios |

## Superseded visual removal

`crates/tui/src/elements.rs`: dead pre-contract primitives removed —
`action_chip`, `MenuModel`/`MenuOption` (`render_lines`,
`render_styled`), `state_badge`, and their tests. `HitMap`/`HitId`,
`FieldState`, `button`, `dialog_header`, `dialog_footer`, `pad_row`,
`selected_row` remain as the supported vocabulary. `cargo test -p
hoxay-tui` passes (26 tests); no plugin references the removed items.

## Coverage / manifest / help consistency

- `docs/program/tui-coverage.json` tracks the `tui-surfaces/v2`
  surface-model migration (program #392), a different axis from
  `tui-visual-v1` styling; per-command `interactive_tui` entries are
  unchanged by this program and were spot-checked against manifests —
  consistent.
- `plugins/*/herdr-plugin.toml` describe functional TUI surfaces
  (commands, panes, actions); none reference visual styling —
  consistent.
- In-TUI help footers were regenerated with each plugin's evidence and
  match the implemented keybindings.

## README assets

`docs/readme-assets/rendered/` regenerated via
`scripts/capture-readme_evidence.ts` (GitHub markdown API + headless
Chrome; `manifest.json` binds captures to input sha256).

**Correction (maintainer review, candidate `23a9946`):** the earlier
claim that git/inbox TUI PNGs were captured under the new visual
system was wrong. `git-main.png` and `inbox-main.png` are
byte-identical to pre-redesign commit `b72fea0` — the #528 captures
(`ca9231a`) predate the tui-visual-v1 migrations. The rendered
Markdown captures do not establish UI capture freshness. Genuine
pixel recapture of the final binaries is required (see below).

Other plugin READMEs intentionally use composed SVG diagrams only.
`render-tui.py` output and the `docs/verification/tui-visual-v1/`
PNGs are transcript illustrations — they cannot establish semantic
backgrounds/selection/surface treatment and are not screenshot
proof.

## Performance

`tui-visual-v1` is presentation-only: same event loops, hit maps, and
widget-tree shapes; `Theme` resolves once per app. Quantitative
re-measurement against `docs/verification/performance-baseline/README.md`
budgets (p95 ≤ 16 ms / p99 ≤ 33 ms key latency) requires release
builds; per the ticket, heavy cross-platform verification aggregates
at the #298 RC boundary. No perf-relevant code paths changed; debug
builds used for evidence showed no latency anomalies.

## Dependencies / release boundary

- #298 (native performance RC) and #286 (program) unaffected; perf
  aggregation deferred there as scoped.
- `release-0-13-0` merge of `530` still requires explicit maintainer
  authorization.

## Independent image review — round 2

The provider-quota-blocked independent review was substituted by a
vision-capable CLI reviewer (codex, gpt-6.2-sol) run against the
committed PNG corpus + `review-spec.md`. Findings and dispositions:

- **Fixed (7):** conversations/handoff/machines/checkpoints footer
  hints completed to full contextual key lists; controls summary row
  prefers the `cwd:` detail line (no duplicated label fields);
  artifacts list gained a shared right-aligned size column (badge
  removed from the rotating cluster); usage provider field renders
  `(all)` when empty, matching the checkpoints convention.
- **Accepted as design (documented):** `secrets ?` missing-data
  state is honest by design; git-forge `pane:` shows the effective
  pane (settable via `p`), distinct from the pinned origin pane.
- **False positives of the flattening renderer:** ANSI background
  flattening hides selection surfaces (proven by `bg_rows` +
  typescript `48;5;*` spans), tab-strip primary color, and dialog
  borders — recorded so they are not re-flagged.

`review-spec.md` was corrected per maintainer review: selection now
requires the canonical full-row surface treatment (leading ▌ marker
alone is insufficient; `bg_rows` in companion `.txt` snapshots is
the ground truth), and footer hints allow contextual prioritization.

## Real-pixel capture and README assets (round 3)

Genuine terminal pixels were captured with `screencapture -l` against
real Ghostty 1.4.0 windows running the committed `plugins/*/bin/*`
payloads (AppleScript `text:` keystroke injection; fixtures: scratch
repo `/tmp/git-fixture-549`, isolated herdr session `tui394`,
`spikes/git-tui/stub`; pre-redesign binaries from `697bf9a^1` for
old/new comparison; OpenCode 2.4.3 reference). Corpus + per-image
provenance: `docs/verification/tui-visual-v1/tui-visual-v1-549/real-pixels/`.

Captured states: git repo lane console/selection/diff/commit-edit/
stage-outcome, forge home/PR list/PR detail, inbox console/selection/
filter/actions menu/detail/settle-confirm, plugin panes inside the
herdr TUI (split coexistence + dedicated tab), old-design git+inbox,
and the OpenCode reference. `docs/readme-assets/git/*.png` and
`docs/readme-assets/inbox/*.png` were replaced with these captures —
the byte-identical-to-`b72fea0` assets are gone. Other plugin READMEs
use composed SVG diagrams only (verified: only git/inbox/sessions
embed PNGs; sessions assets are CLI/GUI captures unrelated to this
program).

## Independent pixel review — round 3

The same vision-capable reviewer (codex, gpt-6.2-sol) ran against the
real-pixel corpus. It confirmed both redesigns are clear improvements
with genuine full-row selection, and reported findings invisible to
transcript renders:

- **Fixed — selected-row secondary contrast (major, all surfaces):**
  `muted` (DarkGray) secondary text nearly disappeared on the
  `selected` fill. `Theme` gained `selected_muted`; `selected_row`
  now promotes muted spans (dimmed/disabled spans keep their
  treatment). One shared fix covers every plugin.
- **Fixed — inbox filter-empty copy:** a filter with zero matches
  claimed "inbox is clear — nothing needs attention" while attention
  items existed; now "no panes match the filter".
- **Fixed — git commit Enter ambiguity:** the section hint read
  `Enter=commit` while a field was being edited (footer correctly
  said `Enter done`); the hint now reads `Enter=done` in edit mode.
- **Fixed — inbox confirm cancel contrast:** `no`/key hints used
  `muted` on the `raised_high` footer band; now `foreground`.
- **Usage console pixel review:** the report surfaces have no
  selectable row by design (`bg_rows=[]`; they scroll). The shared
  footer advertised `enter detail` on non-list views — report views
  now show `j/k scroll`. Sparse fixture data (`events=0`) is honest;
  `cache: reported · read=0` reflects provider-reported zeros.
- **Accepted/deferred (documented):** forge PR-detail second footer
  row repeats operations as dim text labels (minor, consistent with
  the actions-row convention); narrow herdr-split panes degrade
  footers by design (contextual prioritization); remaining items are
  `[suggestion]` notes, not defects.

Honest limits recorded in `tui-visual-v1-549/real-pixels/README.md`: macOS/Ghostty
pixels only; the settle-confirm shot is pre-apply; herdr-context
shots prove coexistence, not plugin internals. Spike `.typescript`
evidence for plugins other than git/inbox carries pre-`selected_muted`
fg codes (the `.txt` snapshots and all rendered review PNGs are
unchanged — the fix is fg-only on selected rows).

## Maintainer review findings (candidate `23a9946`) — disposition

1. **Stale README pixel assets** — *Done:* genuine Ghostty pixel
   captures of the final payloads replace all git/inbox README PNGs
   (repo lane, worktree diff, forge home/PR list/PR detail, inbox
   console/selection/filter/actions/detail/settle-confirm, herdr
   split+tab contexts, real selection, editing, action outcome,
   honest fixture labels, old/new + OpenCode comparison). Provenance
   bound to payloads @ `627d43f`; corpus under
   `docs/verification/tui-visual-v1/tui-visual-v1-549/real-pixels/`.
2. **Transcript renders are not pixel proof** — acknowledged above;
   `docs/verification/tui-visual-v1/` relabeled as technical
   evidence, canonical acceptance criteria restored in
   `review-spec.md`, and the authoritative review now runs on the
   real-pixel corpus (round 3 above).
3. **IA findings in genuine pixels** — inbox rows lead with pane ID +
   state glyph + cwd context; the reviewer noted panes sharing a cwd
   still need the pane ID (accepted — identity requires it, and the
   detail canvas surfaces full context). Git console keeps files and
   actions in one column flow per the reference layout; no genuine-
   pixel defect confirmed. Usage console was pixel-captured
   (`tui-visual-v1-549/real-pixels/usage-main.png`) and reviewed — report surfaces are
   scroll-only by design; the only confirmed gap (inapplicable
   `enter detail` hint) is fixed above.
4. **Quantitative perf non-regression** — still deferred to #298 RC
   aggregation per ticket scope; no perf-relevant paths changed.

## Rendered README evidence refresh (round 4)

Devin Review on the merged candidate flagged that
`docs/readme-assets/rendered/inbox/800.png` was still byte-identical to
the pre-redesign capture — `--verify` bound input hashes but never
checked that a rendered capture existed or that theme pairs agreed.

- All 64 rendered captures (16 READMEs × 800/375 × light/dark) were
  regenerated against the final inputs with
  `bun scripts/capture-readme_evidence.ts`; `manifest.json` re-bound.
- `--verify` now fails on a missing rendered capture, a non-PNG
  capture, or a light/dark dimension mismatch for the same slug — the
  stale-`inbox-800.png` class of drift can no longer pass silently.
  PNG validation parses the full chunk stream (length/type/CRC, IEND
  termination) via `scripts/png-size.ts`, so a capture truncated
  mid-write cannot pass on a surviving IHDR header; a regression test
  covers the truncated case.
- Biome `useTemplate` lint in the script fixed; `bunx biome check` and
  `bun scripts/capture-readme_evidence.ts --verify` pass.

An independent image review of the regenerated inbox/git rendered
captures (codex `gpt-6.2-sol`, same reviewer class as round 3) reported:

- **Fixed — narrow code-block cutoff:** the inbox `Try it` block could
  clip `--organize settled` / `restore` at 375px; commands are now
  split/wrapped, and the git `pr merge` example uses a line
  continuation.
- **Fixed — caption overclaims:** the inbox console caption no longer
  claims pinned/linked badges that the capture does not show, and the
  forge detail caption no longer names `reviewDecision` (the detail
  header shows state + mergeable). The `organize.svg` chip text that
  touched its card border was shortened.
- **Accepted/documented — TUI-level items, unchanged by this round:**
  muted secondary text uses the semantic `muted` role (selected rows
  were already promoted to `selected_muted` in round 3), and the inbox
  footer advertises a static prioritized hint list rather than git's
  group-truncated `fit_status_hint`; both predate the rendered-refresh
  and are recorded here as follow-up candidates rather than README
  evidence regressions. SVG fine print scales with the diagram; the
  wake-condition meaning is also carried by the prose caption.

## Round 5 — maintainer review at `4477560` (Git/Inbox IA + theme residuals)

The maintainer's latest review narrowed scope to the Git and Inbox
information architecture plus shared-theme residuals, and required
wallpaper-free real-terminal proof (the round-3/4 captures ran under a
Ghostty `background-image` profile, so they could not prove true
surface contrast).

### Changes (payloads rebuilt for all committed targets)

- Scoped legibility pass (`legible_theme()` in each plugin's TUI
  entry): on dark color terminals `muted`/`disabled` rise to
  `Indexed(245)` so footer hints, secondary labels, and disabled
  actions keep contrast. Light/monochrome themes and the shared
  `crates/tui` palette are untouched — other plugins' payloads stay
  fresh.
- Git changes list: the per-file action is now a composed `diff`
  button (same affordance as group bulk actions); the redundant
  `modified·staged` detail text was removed because the group header
  and XY tag already encode the state.
- Inbox header: session label resolves payload session name → env
  session → socket parent directory; the raw socket path is never
  shown as header text.
- Inbox rows: muted tail shows `agent · status` plus a short project
  label (cwd basename) instead of the absolute path (full path stays
  in the detail view); pane-id fallbacks render muted so an opaque
  identifier never reads as a title.
- Inbox status hint now truncates at `·` group boundaries like the
  git surface — no more mid-word clips (`/ fi`).

### Clean-profile real-pixel evidence

All round-5 captures ran in dedicated Ghostty instances launched with
`XDG_CONFIG_HOME=/tmp/ghostty-xdg` (config: `background = #1e1e2e`, no
`background-image`), verified opaque by pixel sampling — the user's
wallpaper profile was not modified:

- `tui-visual-v1-549/real-pixels/git-main_clean.png` — git changes console, new IA.
- `tui-visual-v1-549/real-pixels/inbox-main_clean.png` — inbox console on isolated
  session `tui549` (7 panes; agent states via `pane report-agent`,
  titles via `pane report-metadata`, organize state via inbox CLI).
- `tui-visual-v1-549/real-pixels/opencode-main_clean.png` — OpenCode 2.4.4 reference.
- `tui-visual-v1-549/real-pixels/herdr/split-clean.png` — inbox + git plugin panes in
  actual split placement inside the real herdr TUI
  (`plugin pane open --placement split` on `tui549`).

Method note appended to `tui-visual-v1-549/real-pixels/README.md`; fixture/provenance
recorded there. Perf validation remains deferred to #298 per ticket
scope; no perf-relevant paths changed.
