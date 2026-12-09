# Contract: herdr-plugins.tui-surfaces/v2

Version: v2 (supersedes `herdr-plugins.tui-surfaces/v1` for new work; v1
remains the recorded contract for already-shipped surfaces until each is
migrated — see §9 Migration)

Status: proposed (program #392 scope revision; canon ticket #429)

Audience: plugin authors implementing or migrating a TUI surface, and
reviewers checking a surface against the contract. This contract covers
**terminal UI information architecture only**. Public CLI / MCP / manifest
/ herdr JSON API contracts remain governed by `docs/contracts/tui/v1.md`,
the per-plugin specs under `docs/specs/`, and ADRs 0031–0037.

## 0. Why v2

The v1 contract produced full-screen, two-column "primary list + context
panel + expanded + overlay" surfaces. That model was judged **unmet**
against the program requirement that plugin TUIs substitute for the hoxay
GUI: it assumed a dedicated full-screen tab and a uniform master-detail
layout, and it never addressed how a plugin pane coexists with the agent
work screen the user is actually watching.

v2 splits the problem in two:

1. **Placement** — where and how the plugin pane lives on herdr relative
   to agent work panes (§2).
2. **Surface IA** — what the pane's interior looks like and how it is
   operated (§3–§7). The interior follows the **hoxay GUI operation
   model**: directly operable buttons, input fields, menus, and state
   representations — not a mandated two-column layout.

Applying one common layout mechanically across plugins is explicitly
**prohibited** (§7). Each plugin maps its own GUI surface
(`PaneContextCard` sections, `RightPanel`, dialogs, attention shelves)
onto terminal elements appropriate to its information character.

Reference material (canonical, in `rebuildup/hoxay`):
`docs/design/info-architecture.md`, `docs/design/app-shell.md`,
`docs/design/interaction.md`, `crates/herdr-ui/src/right_panel.rs`.

## 1. Scope and non-goals

In scope:

- How a plugin TUI pane is placed and sized on herdr (tab / split /
  overlay / zoomed) and the obligations that placement imposes on the
  surface.
- Terminal-native equivalents of GUI operation primitives: action
  buttons, input fields, menus, state representations, and transient
  overlays.
- Honest degradation across pane widths, terminal capabilities, and
  platform differences (incl. Windows/WSL).
- Pointer (mouse) and keyboard parity for every operable element.
- Per-plugin information architecture derived from the hoxay GUI
  operation model for that capability.

Non-goals (unchanged from v1):

- No changes to herdr core, PTY ownership, agent state ownership, or
  plugin public contracts.
- No fabricated states: every displayed state traces to herdr/plugin
  data or is labeled as plugin-organize state.
- No requirement that every plugin use every primitive. A surface uses
  the elements its information needs.

## 2. Placement layer — auxiliary panel on herdr

The v1 contract implicitly assumed `placement = "tab"`: a dedicated
full-screen surface. v2 treats **auxiliary placement beside agent work**
as a first-class, co-equal mode.

### 2.1 Placement vocabulary (herdr 0.9.5, ADR-0031)

| placement | role for plugin TUIs |
| --- | --- |
| `tab` | workspace-scale browser / primary work surface (e.g. inbox, projects registry) |
| `split` | **auxiliary panel** beside the calling/active pane — the GUI `RightPanel`/context-card analogue |
| `overlay` / `zoomed` | transient focused inspection; must restore prior focus on close |
| `popup` | compact picker/dialog only; no `HERDR_PANE_ID`, no pane lifecycle events |

### 2.2 Obligations

- **Coexistence**: a surface MUST remain fully operable when placed as
  `split` beside a live agent pane. The agent pane keeps its own
  keyboard/mouse input; the plugin surface must not require exclusive
  terminal modes that break the sibling pane, and must not steal focus
  on a timer.
- **Narrow-first**: split panes are narrow. Widths of **40–80 columns**
  are the *primary* design target for auxiliary surfaces, not an edge
  case. A surface MUST render honestly (no clipped controls, no
  unreachable actions, no fake "more" affordances) at 40 columns and
  SHOULD remain useful down to herdr's practical minimum. Widths ≥92
  columns are the *enhanced* mode, not the assumed mode.
- **Height**: auxiliary surfaces must tolerate short panes (24–40
  rows); scrolling is expected and must be visible and keyboard/mouse
  operable.
- **Entry points**: plugins SHOULD expose auxiliary entry points with
  `split` placement (manifest `[[panes]]` entry or `plugin pane open
  --placement split --direction right|down`) for contextual operations,
  while keeping `tab` entry points for workspace-scale browsing. The
  choice is per-surface and MUST be recorded in the plugin spec.
- **Focus handoff**: opening an auxiliary surface must not yank focus
  away from an agent mid-operation unless the user explicitly invoked
  the open action on that pane. `focus = false` splits preserve the
  agent pane's focus.
- **Close semantics**: closing an auxiliary surface restores the prior
  layout/focus (herdr guarantees this for `overlay`/`zoomed`; for
  `split` the pane simply closes — surfaces must not depend on a
  "return to previous screen" stack surviving across process restarts).

### 2.3 What changes vs v1

- v1's "primary/context/expanded" panel kinds assumed a full frame.
  v2 replaces the *frame model* with the *element model* (§3): a surface
  is a composition of operable elements inside whatever rectangle herdr
  gives it. There is no mandated header/body/status band trio; bands are
  used only where a surface's own IA calls for them.
- v1's <92-col "sheet" fallback is promoted to a first-class layout
  mode with its own design rules (§6), not a degraded variant of the
  wide layout.

## 3. Surface IA — the GUI operation model in terminal form

hoxay GUI surfaces are composed of a small set of operable primitives.
The TUI equivalents below are the **only** interaction vocabulary a v2
surface may use; composing them is per-plugin (§7).

### 3.1 Elements

| GUI primitive | TUI element | Contract |
| --- | --- | --- |
| Button / direct action | **action** — rendered `[ Label ]` or `Label` chip, clickable via SGR mouse AND reachable by keyboard (focus + Enter, or documented single-key shortcut shown in hint/status) | every action MUST have a keyboard path; disabled actions MUST render as disabled and say why on demand (status line or detail), never silently vanish |
| Text field / input | **field** — inline editable region (filter box, commit message, rename, prompt answer) | cursor visible, editing keys work, Esc cancels to pre-edit value, Enter commits; a field MUST NOT trap keys belonging to the surface (document which keys it owns while focused) |
| Menu / picker / context menu | **menu** — transient overlay listing options, opened by key or click on `…`/right-click equivalent | options show disabled state + reason; Esc/outside-click closes; selection executes or drills in; menus never mutate on open |
| Context menu (right-click) | **context menu** on list rows/cards via mouse right-click or `m`/`Menu` key | exposes the row's full action set; must be a superset-or-equal of the row's direct affordances |
| Status badge / glyph | **state** — compact status representation: glyph + optional color + short label | MUST use herdr `AgentStatus` vocabulary (`blocked`/`working`/`done`/`idle`/`unknown`) where agent state is shown; plugin-organize states (settled/snoozed/pinned) MUST be visually distinct from agent states; color is never the sole carrier |
| Card / section | **section** — titled group of related elements with its own mini-header | sections may scroll independently only if each shows its own scroll affordance; prefer whole-surface scroll |
| Detail view / drill-down | **expanded** — a larger rendering of one item/surface, opened on demand | entered via explicit action; Esc/pop returns to origin; MUST NOT be the only way to see primary info |
| Dialog / transient overlay | **overlay** — modal-ish transient surface (confirm, prompt, picker, help) | suspends underlying surface; Esc cancels; underlying state preserved; overlays MUST fit narrow widths |
| Command entry | **command line** — `/`-prefixed or prefix-mode text entry for low-frequency commands | discoverable via `?`/hint; history where the surface already had it |

### 3.2 Composition rules

- A surface's IA is derived from **its hoxay GUI counterpart**: the same
  information grouped the same way, the same primary actions exposed
  directly, secondary actions in menus. Where the GUI uses a floating
  `PaneContextCard`, the TUI analogue is a compact section stack; where
  the GUI uses `RightPanel`, the TUI analogue is the split-pane surface
  itself.
- **Direct manipulation first**: the most frequent operation on any
  item MUST be a direct action (button/key on the item), not "select →
  navigate to a detail screen → act". Master-detail navigation is
  permitted for *reference* (diffs, logs, details) but MUST NOT be the
  only path to *operations*.
- Every operable element answers four questions visibly or on demand:
  what it is, what state it's in, what happens on activation, why it's
  unavailable.
- Status/hint area: surfaces SHOULD keep a one-line status/hint region
  (position is per-surface) showing mode, focus, counts, and the
  contextual key hints for the *current* state — not a static legend.

## 4. State, honesty, and safety (inherited, restated)

All `tui/v1.md` honesty rules apply unchanged:

- Empty / loading / error / stale / unsupported states are explicit and
  visually distinct; never render fabricated rows.
- Mutations show pending state and report failure honestly; no optimistic
  success display.
- Stale-data and generation guards for organize state are unchanged.
- Destructive operations require explicit confirmation (overlay or
  two-step) unless the per-plugin spec already defines a safe undo.
- Terminal escape sequences in remote/plugin-supplied text MUST be
  sanitized; OSC-8 links only for validated URLs.
- Mouse reporting is enabled only while the surface runs and disabled
  on exit; keyboard-only operation is complete without mouse.

## 5. Keyboard and pointer contract

- Every pointer action has a keyboard equivalent reachable without
  mouse; every keyboard action is discoverable (hint/status/`?`).
- Focus model is per-surface: a surface MAY have internal focus regions
  (list vs field vs menu) but MUST show which region has focus.
- SGR mouse (1006) is the baseline; surfaces MUST degrade to
  keyboard-only on terminals without mouse.
- Click targets SHOULD be ≥1 cell and never overlap; hit regions are
  computed from the rendered layout, not assumed.

## 6. Width modes

| width | mode | rules |
| --- | --- | --- |
| ≥92 cols | **wide** | full section layout, multi-column *within a section* permitted where it aids scanning (not mandated) |
| 56–91 cols | **standard** | single-column section stack; sections may use 2-line rows |
| 40–55 cols | **narrow** | compact rows, essential actions only inline; secondary actions move to menu/overlay; NO horizontal scrolling for primary content |
| <40 cols | **minimal** | herdr practical minimum; surface MUST still render its primary list/state and direct actions; MAY collapse sections but MUST NOT drop operable elements silently |

Height modes: ≥40 rows full; 24–39 compact (fewer visible rows, scroll
hints mandatory); <24 minimal (critical state + top actions only, with
an explicit "resize" hint if the surface cannot be honest).

A surface MUST pick its mode from actual rendered width/height each
frame — never from a cached or assumed terminal size.

## 7. Per-plugin IA requirement (anti-mechanical-application)

Before implementing or migrating a surface, the author MUST write a
short **IA mapping** (in the ticket or research doc) that:

1. Names the hoxay GUI surfaces this plugin corresponds to
   (PaneContextCard section / RightPanel / dialog / attention shelf).
2. Lists the information groups and, for each, the chosen TUI elements
   (section/action/field/menu/state/expanded/overlay).
3. Justifies any deviation from the GUI grouping — e.g. terminal width
   forces a different order, or a GUI-only concept (hover affordance)
   maps to click/`m`-menu.
4. States which placement(s) the surface targets (tab / split / both)
   and the narrow-mode behavior.

Two plugins with similar data MAY still produce different layouts when
their operation frequency or information character differs. Reviewers
MUST reject "same skeleton, different strings" migrations.

## 8. Performance budget (unchanged)

- Keypress → next rendered frame: p95 ≤ 16 ms, p99 ≤ 33 ms on the
  reference host (same methodology as v1: `spikes/*/measure.ts`-style
  probes or the per-plugin harness).
- First usable frame after launch: unchanged per-plugin budgets;
  auxiliary surfaces SHOULD NOT add startup work vs v1.
- Idle CPU/RSS: no regression vs the v1 soak baseline
  (`docs/verification/performance-baseline/native-performance-baseline/idle-soak_panel_30m.json`).
- Layout/hit-test computation MUST be O(visible rows), not O(data).

## 9. Migration

- v1 surfaces remain valid until migrated; `tui-surfaces/v1` is NOT
  revoked.
- Migration order is per-program: Git (#430) and Inbox (#431) are the
  reference implementations; remaining plugins follow only after the
  reference IA is proven (coexistence + transitions + independent
  design review + perf non-regression).
- Each migrated surface updates `docs/program/tui-coverage.json`
  (`tui_contract` → `herdr-plugins.tui-surfaces/v2`, plus the v2
  element-kind coverage fields defined in §10) and its research doc.
- Surfaces not yet migrated keep reporting v1 honestly; coverage MUST
  NOT claim v2 conformance early.

## 10. Coverage schema v2

`tui-coverage.json` gains, per surface:

```json
{
  "tui_contract": "herdr-plugins.tui-surfaces/v2",
  "placements": ["tab", "split"],
  "elements": {
    "action": "implemented|partial|none",
    "field": "...",
    "menu": "...",
    "state": "...",
    "expanded": "...",
    "overlay": "..."
  },
  "narrow_mode": "40-55|56-91|>=92 verified widths",
  "coexistence_evidence": "path or null"
}
```

Exact JSON shape is finalized in the coverage-ledger update within this
ticket; the fields above are the required information.

## 11. Acceptance checklist (per surface)

- [ ] IA mapping written and reviewed (GUI counterpart named, elements chosen, deviations justified)
- [ ] Placement(s) declared; auxiliary `split` placement verified live beside an agent pane where claimed
- [ ] All operable elements have keyboard + pointer paths; disabled states explain themselves
- [ ] Honest at 40 cols and at short heights; wide mode is enhancement not assumption
- [ ] State representations use herdr vocabulary; plugin-organize states visually distinct
- [ ] No mechanical reuse of another plugin's skeleton
- [ ] Perf budgets met; evidence recorded
- [ ] Research doc + coverage ledger updated
