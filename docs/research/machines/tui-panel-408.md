# Machines TUI — panel-centric surface verification (#408)

Fourteenth rollout ticket of the panel-centric TUI program (#392),
after the inbox proof (#394), the mcp diagnostics surface (#409), the
git main surface (#397), the projects registry surface (#398), the
checkpoints browser (#399), the automations browser (#400), the
conversations browser (#401), the usage reports surface (#402), the
controls agent browser (#403), the handoff browser (#404), the
textgen console (#405), the artifacts browser (#406), and the
secrets bindings browser (#407). The `machines tui` surface was
migrated to `herdr-plugins.tui-surfaces/v1`
(`docs/contracts/tui/surfaces-v1.md`, ADR-0038).

## What changed

`plugins/machines/src/tui.rs` uses the same views-stack architecture
as secrets: the root surface is a `SelectList` over saved SSH
machines, and `Detail` / `Info` / `Help` / `ProbeResult` are
read-only pushed views — there is no modal type (the plugin is
read-only; probe flows run as background tasks, not overlays).
Rendering and input now follow the contract's panel kinds:

| Contract kind | Machines surface |
| --- | --- |
| `primary` | the machines inventory — bordered `machines v… — N` frame, list-only rows (no inline detail column); loading/error phase lines render inside the same panel while not `Ready` |
| `context` | docked right-hand inspector for the selected machine (wide) or a right-edge sheet (narrow, < 92 cols): target/session/enabled/selected, last-probe summary (state, server/protocol, plugin surface, timestamp), and key hints; non-Ready phases show target/status lines |
| `expanded` | pushed views — `machine <label> (<id>)` detail (header + last-probe metadata + remote plugin list), capability info, `help — keymap`, probe results — bordered full-body `expanded —` frames |
| `overlay` | not used; recorded as absent in `tui_surface.panels` (probe progress is a status/task state, not a modal) |
| `command` | not used |

The panel surface is "root": `views.is_empty()`. `MachinesApp` gained
`focus`, `context_scroll`, `context_sheet`, and
`panels: Option<PanelRects>`; `push_view()`/`pop_view()` wrap every
`views` mutation (detail open, probe-result push, help, capability
info, Esc/q back) and reset the panel state so a stale sheet cannot
leak across views. The legacy root render (header + full-area list +
status row) was replaced by `render_panels` / `render_primary` /
`phase_lines` / `render_context_panel`; the target label moved into
the non-Ready context card and the status line keeps the task label
plus the `· ctx` focus marker. Expanded views lost their redundant
inner title header — the `expanded —` border carries it — while
keeping the `n/max` position footer.

`SelectList::render` was refactored into `render_impl(width, height,
show_detail)` returning `(lines, scroll_top, chrome_rows,
item_rows)` — the same recipe as secrets/textgen/handoff — with
`render_panel`, `is_filtering`, `nudge`, `select_filtered_position`,
and `filtered_len` helpers. The unused `render()` wrapper (the
legacy two-pane list) was removed; no modal `Select` exists in this
plugin, so the detail-column branch is retained only inside
`render_impl` for parity.

Interaction model (every pointer op has a keyboard equivalent):

- `Tab`/`BackTab` cycle focus `primary ↔ context`; on narrow widths
  Tab toggles the context sheet instead.
- Context-focused keys (`j/k/↑/↓/pgup/pgdn/home/end`) scroll the
  context card; primary-focused keys keep their existing meaning
  (selection move, `/` filter, `enter` detail, `p` probe selected,
  `a` probe all, `i` capability, `R` refresh, `?` help). `Esc` steps
  back one level: sheet → unfocus → the list's own cancel/quit
  handling; inside a pushed view `Esc`/`q` pops it.
- SGR mouse: left click selects a list row (filtered-position
  hit-test) or focuses the context panel; wheel scrolls the pushed
  view when one is open, else the focused panel (context card or
  list selection). Clicks are ignored while a background task runs.
- `/` filter editing swallows all keys including Tab — panel
  navigation resumes after the filter commits or cancels.

Plugin-declared breakpoint: `CONTEXT_BREAKPOINT_COLS = 92`,
`CONTEXT_COLS = 36`.

## Real-screen evidence

Driven by `spikes/machines-tui/drive.py` (pyte PTY driver; scenarios
`main`, `narrow`, `mouse`) with the isolated herdr session `tui394`
state dirs: four saved machines were seeded into the isolated
`XDG_STATE_HOME/herdr/client/endpoints.json` (ids are 32-hex profile
ids, as `herdr machine list` requires) and last-probe metadata into
`HERDR_PLUGIN_STATE_DIR=/tmp/machines-tui-state/state.json` (Alpha =
`ok` with two remote plugins, Bravo = `unreachable`, Charlie =
disabled, Delta = never probed). `HERDR_BIN_PATH` pins the spawned
`herdr machine list` child to the resolved herdr binary so the
isolated XDG state is read. Probe keys (`p`/`a`) were deliberately
not exercised — they would attempt real SSH to fixture hosts; the
probe code path is unchanged. Rendered screens and raw PTY
transcripts are committed under `docs/verification/machines-tui/`:

- `main-01..08`: docked `machines`+`context` panels, selection move
  updating the card (Alpha → Bravo probe summary), context focus
  (`· ctx` status marker), `/bravo` filter draft + filtered result,
  Enter → `expanded — Bravo (…)` detail with `1/13` scroll
  position, `i` → capability info expanded view (`1/24`), `?` →
  `expanded — help — keymap` (`1/17`).
- `narrow-01..05`: 70×16 primary-only list, context sheet via Tab,
  `j` scroll inside the sheet (`1/2`→`2/2` position hint), Esc sheet
  close, re-widened to 100×30 → docked context restored.
- `mouse-01..06`: SGR click selects Alpha, wheel nudges the list
  selection to Delta Lab, click on the context panel focuses it
  (`· ctx`), click+Enter opens the expanded Alpha detail, wheel
  scrolls the expanded view.

## Performance non-regression

- `123-408_machines_tui_panel.json` — PTY first-frame/data-usable
  probe, 10 runs @ 120x40: first_byte p50 5.9 ms, data_usable p50
  57.8 ms, p95 61.1 ms (the marker covers the spawned
  `herdr machine list --json` child — a local endpoints.json read —
  plus state merge; render itself is panel drawing only), 10/10
  markers, all exits 0.
- `124-408_machines_tui_key.json` — key→render latency, 60 samples
  alternating `j`/`k`: settled p95 3.4 ms, p99 8.61 ms vs the #298
  budget p95 ≤ 16 ms, p99 ≤ 33 ms — PASS, 0 misses.

## Coverage record

`docs/program/tui-coverage.json` → `plugins["rebuildup.machines"]
.tui_surface` records `contract: herdr-plugins.tui-surfaces/v1`,
`status: implemented:#408`, panels `primary|context|expanded`,
`pointer: click+wheel`, `narrow: sheet`, `breakpoint_cols: 92`;
`docs/program/tui-coverage.md` plugin table updated.

## Known limitations

- `hover`/`drag` pointer scopes not implemented; `click+wheel` is the
  declared scope.
- The narrow-width context sheet is transient, not a persistent split.
- There is no `overlay` panel kind: the plugin is read-only and probe
  progress/cancel lives in the status line + task channel, matching
  the pre-existing interaction model.
- Probe flows (`p`/`a`) were not exercised in the PTY evidence because
  they spawn real SSH; their key handling, cancel path, and result
  views are unchanged apart from the expanded-frame chrome.
- Pointer clicks are ignored while a background task runs; the wheel
  still scrolls a pushed view.
- Remaining plugins still ship legacy fullscreen-tab TUIs; rollout is
  tracked per-ticket under #392.
