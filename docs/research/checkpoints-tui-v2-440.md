# Checkpoints TUI v2 — IA mapping (#440, `tui-surfaces/v2` rollout)

Status: mapping; implementation follows. Contract:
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

(filled in at implementation time)

## 8. Evidence

(filled in at implementation time)
