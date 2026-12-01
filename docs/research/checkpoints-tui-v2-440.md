# Checkpoints TUI v2 — IA mapping (#440, `tui-surfaces/v2` rollout)

Status: implemented. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). Reference
implementations: `plugins/git/src/tui.rs` (#430),
`plugins/inbox/src/tui.rs` (#431), `plugins/usage/src/tui.rs` (#438).
GUI counterpart: `rebuildup/hoxay`
`src/components/CheckpointsSurface.tsx`.

## 1. GUI counterpart and placement

The GUI checkpoints surface is an **operations console**, not a
master-detail browser:

- Left column: `New checkpoint` form (target select pane/repo, repo
  path input, label input, switch), `Save group` form (repo-set
  select, repo paths textarea, label), and the `Checkpoints` browser
  (repo filter input, group filter input, limit select, refresh
  button, auto-captures note, checkpoint rows with kind badges).
- Right column: `Checkpoint` detail section for the selected entry
  (plan preview, diff selectors, restore / delete / restore-group
  actions) and a `Diff` section (A/B checkpoint pickers + diff body).
- `Maintenance…` button opens a dialog with per-machine GC / prune
  sections; delete and restore-group open confirm dialogs.

Placement decision (same as git #430 / usage #438): the surface is
contextual per-pane capability — auxiliary `split` panel beside the
agent/work pane is the primary target (`focus=false` on open), `tab`
kept for workspace-scale use. The console renders honestly at any
width.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI element (v2 §3.1) |
| --- | --- |
| Checkpoint list rows + kind badges | **list rows** with cursor; kind shown as glyph+label (`KindBadge` → `● manual` / `◐ auto` / group marker), never color alone |
| Repo filter input | **field** — `repo:` inline-editable on the filter row; commit reloads the list |
| Group filter input | **field** — `group:` inline-editable; hidden below 56 cols (key still works) |
| Limit select (25/50/100/…) | **action chip** `[ limit 100 ▾ ]` → **menu** overlay |
| Refresh icon button | **action chip** `[ refresh ]` + `r`-style reload key; pending-capture count shown as state |
| Auto-captures note | dim note line above the list (unchanged semantics) |
| New checkpoint form | **action chip** `[ capture ]` → **menu** (pane / repo path) → existing confirm+prompt overlay flow (multi-field form stays an overlay — same deviation as git commit message) |
| Save group form | **action chip** `[ save group ]` → existing confirm overlay flow |
| Selected checkpoint detail | **section tab** `detail` — header fields, source lines scroll, action chips `[ plan ]` `[ diff ]` `[ restore ]` `[ delete ]` `[ group ]` |
| Diff A/B pickers | **fields/chips** `[ side A ]` `[ side B ]` → **menu** (checkpoint picker, existing SelectModal machinery) + scrollable diff body in `diff` section |
| Restore / delete confirms | **overlay** confirm with clickable `[y]`/`[n]` (existing ConfirmModal, gains hit rects) |
| Restore-group dialog | **overlay** confirm listing member count (existing flow) |
| Maintenance dialog (GC/prune) | **overlay** screen — `[ maintenance ]` chip opens GC/Prune action rows per machine |
| Group browsing (v1 GroupList/GroupDetail) | **section tab** `groups` — group summary rows; Enter → group members as **expanded** overlay. Justified deviation: groups are first-class in the plugin data model; GUI reaches them only through detail actions |
| Pending-capture drain | **action chip** `[ drain ]` shown only when `pending_count > 0` (state-driven visibility) |

## 3. Per-section composition (narrow-first)

- Header row: `checkpoints — <target label>` + `[ refresh ]`
  `[ capture ]` `[ save group ]` `[ maintenance ]` chips
  right-aligned (chips degrade by width: maintenance hidden <72,
  save-group hidden <56 — keys still work).
- Tab row: `list · groups · detail · diff` section tabs; `repo:`
  field inline after tabs; `group:` field + `limit` chip right side
  (hidden <56).
- `list` body: auto-captures note → checkpoint rows (kind glyph,
  title, repo basename, age) → footer hints.
- `detail` body: checkpoint header (id/ref/kind/label/created/repo)
  → source lines scroll → action chip row.
- `diff` body: `A:`/`B:` picker chips → diff lines scroll.
- `groups` body: group summary rows (id, member count, repos).

## 4. Deviations from GUI grouping (justified)

- GUI two-column layout collapses to a **section tab strip**: at
  auxiliary widths (40–80 cols) a persistent detail column would
  leave the list ~30 cols. Detail/diff become sections reachable by
  `Tab` or `Enter` on a row — same information, sequential focus.
- Multi-field forms (create/save-group) stay **prompt/confirm
  overlays** rather than always-visible forms (git #430 precedent):
  capture is a destructive-ish snapshot, a confirm step is already
  required, and overlays keep list space intact.
- GC/prune becomes an **overlay** (GUI dialog equivalent) instead of
  a pushed screen — matches `overlay` element semantics.
- Group list kept as a section (GUI has no equivalent browse view);
  recorded as plugin-specific information characteristic.

## 5. State representations

- Checkpoint kind: glyph+label (`●` manual / `◐` auto / `≡` group
  member) + kind text — never color alone.
- Pending captures: `[ drain N ]` chip only when N > 0.
- Mutation gates: unsupported commands render disabled chips with the
  reason in the status line (existing `mutation_allowed` semantics).
- Errors: `!` notice line + honest error block in the section body
  (v1 loader semantics preserved).

## 6. Proof plan

- Coexistence: `split` placement beside an agent pane — same mechanism
  as `docs/research/tui-v2-coexistence/`.
- Transitions: PTY evidence — tab cycle, filter field commit, capture
  menu→confirm, detail actions, diff pickers, groups section,
  maintenance overlay, delete confirm clicks.
- Independent design review: vision-model pass on captured frames.
- Perf: key→render probe vs v1 baseline.
- Coverage: `tui_surface` v2 fields.

## 7. Implementation notes (as built)

The console keeps the v1 screen stack but re-roots it on the v2
contract: `Screen::List` is always rendered as the console body and
every pushed screen (`Detail`, `Diff`, `GroupList`, `GroupDetail`,
`Retention`, `Scroll`) floats above it as an `expanded` overlay —
the same mechanism git #430 / usage #438 use. There are **no section
tabs**: detail/diff/groups are reached by row actions (`Enter`,
`d`, `g`, `G`) exactly as the mapping's deviation note anticipated,
but they render as expanded overlays over the still-visible console
rather than replacing it, which keeps filter/limit state visible.

As-built element inventory:

- Header row: bold title `checkpoints — <target> · <repo filter|all
  repos> · pend:N` + right-aligned chips `[ refresh ]` `[ capture ]`
  `[ save group ]` `[ groups ]` `[ maint ]`, plus `[ drain N ]` only
  when `pending_count > 0`. Chips are width-tiered (`maint`/`drain`
  hidden <72, `save group`/`groups` hidden <56); the title ellipsizes
  before the chip zone so chips never overdraw it.
- Controls row: `repo:` and `group:` inline fields (`f`/`F`, click
  to focus, Enter commits → reload, Esc blurs) + `[ limit N ]` chip
  → select-menu overlay (`l`/click). Group field and limit chip hide
  below 56 cols; keys remain live at every width.
- List body: checkpoint rows (kind glyph+label, title, repo, age)
  with cursor; row actions `p plan · d diff · o side · r restore ·
  x delete · c/w/s/g/m/a` shown in the footer hints.
- Overlays: select menus (capture target, limit, maintenance,
  restore-group, diff-side pickers) render as bordered Clear-backed
  modals with clickable rows (`HIT_MODAL_ITEM_BASE+`); confirm
  modals draw `[label]`/`[Esc] cancel` buttons with hit rects
  (`HIT_MODAL_YES`/`HIT_MODAL_NO`); prompt modals keep the boxed
  draft editor. All hit ids are gated to the topmost rendered layer.
- Mouse: click selects rows/chips/fields/menu items/buttons, wheel
  scrolls the console list; every pointer op has a keyboard
  equivalent (tui-surfaces/v2 §5).

Mapping deltas vs §2/§3 (recorded honestly): the `detail`/`diff`/
`groups` "section tabs" became expanded overlays over the console
(same information architecture, less chrome); `[ maintenance ]`
shrank to `[ maint ]`; the limit menu reuses the existing
`SelectModal` machinery rather than `MenuModel`, matching the
plugin's established overlay stack.

## 8. Evidence

- PTY scenarios (`spikes/checkpoints-tui/drive.py`, pyte harness,
  `CKPT_TUI_STATE=/tmp/ckpt-tui-state` seeded fixture): `main` (9
  snaps — console, selection, detail overlay, repo-field focus +
  commit, limit menu, groups overlay, group-detail overlay),
  `menus` (capture/maintenance menus + retention overlay),
  `overlay` (repo-path prompt draft/cancel), `narrow` (70/48/40/wide
  again), `mouse` (row click, wheel, field focus+type, limit-chip
  click). 32 snapshot files under `spikes/checkpoints-tui/evidence/`.
- Perf: `docs/research/native-performance-baseline/
  139-440-checkpoints-tui-v2-key.json` — key→render settled p95
  1.29 ms / p99 1.46 ms, 0 misses / 60 samples (budget 16/33 ms).
- Coverage: `docs/program/tui-coverage.json` `rebuildup.checkpoints`
  `tui_surface` migrated to the v2 schema.
