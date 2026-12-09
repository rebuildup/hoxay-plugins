# Contract: `herdr-plugins.tui-visual/v2`

Version: v2 (normative for all interactive plugin TUI surfaces;
**supersedes `herdr-plugins.tui-visual/v1`** — v1 remains as the
historical record of the first migration and its OpenCode study)

Amendment: v2.1 — revised after the independent visual review of
PR #576 (`#549` comment 7481479773). Where this document and the
pre-amendment v2 text conflict, this amended text is authoritative.
The amendment removes the compulsory four-band skeleton (layout
composition belongs to each surface), extends theme contrast floors
to selected/raised surfaces, and rewrites every §3 wireframe to the
reviewed corrective requirements.

Status: canonical design specification. This document is the Git
source of truth for TUI information architecture, visual hierarchy,
and the operation model. It complements, and does not replace:

- `docs/contracts/tui/surfaces-v2.md` — placement, element vocabulary,
  safety, keyboard/pointer parity, width modes (still authoritative)
- `docs/contracts/tui/v1.md` — entrypoints, identity passing, state
  ownership, safety checklist (still authoritative)
- `docs/contracts/tui/visual-v1.md` — superseded; kept for history

Program context: #530 (TUI program), #549 (convergence/review),
corrective tickets #577–#583.
OpenCode study record: `docs/verification/tui-visual-v1/review-532.md` §1
(source study at `anomalyco/opencode` commit `88e5f304`, docs
re-verified 2026-12-05, real-pixel reference capture
`docs/verification/tui-visual-v1/tui-visual-v1-549/real-pixels/opencode-main_clean.png`,
OpenCode 2.4.4).

## 0. Why v2

v1 specified *roles and components* but left screen composition to
each ticket. The result was fifteen surfaces that share a skeleton —
context strip, tab row, chip buttons, summary row, `▌` list, footer
hints — while differing only in strings. That is exactly the
"same skeleton, different strings" outcome `tui-surfaces/v2` §7
prohibits.

v2.0 added a canonical console grammar and per-screen wireframes,
but the independent review found the four-band grammar itself had
become a new uniform skeleton: sparse screens stretched to fill
height, selected-row echo strips repeated row content, footer hints
and group status duplicated, and actions floated to the extreme
right of wide sparse screens. The review's corrective requirements
are normative here: **layout composition belongs to each surface**;
the shared contract fixes theme, input, hit-map, semantic elements,
measurement, and honesty — not a mandatory band structure.

## 1. Design reference — what OpenCode teaches (normative reading)

From the #532 source study and the 2.4.4 docs re-check, the following
are adopted as **rules**, not inspiration:

- **R1 Semantic roles, not palettes.** Surfaces resolve theme roles
  (`canvas/surface/raised/selected/current/primary/muted/disabled/
  success/warning/error/diff_add/diff_del/border`); values differ per
  theme, roles never do.
- **R2 Selection is a surface.** The active row carries a
  full-width background (`selected`); a `▌` marker is a redundant
  cue, never the sole indicator. The *current value* (e.g. active
  scope, applied filter) is a separate marker (`current`), never
  confused with selection.
- **R3 Actions are tiered.** Frequent operations are direct keys
  with aligned hints. At most one primary reference action may also
  appear as the row's trailing affordance; everything else lives in a
  searchable, grouped menu/palette. Row-level action text is reserved
  for that single frequent reference action — never a chip wall per
  row.
- **R4 Dialogs are bounded and banded.** Overlays are content-sized
  raised surfaces: header (title left, `esc` right), optional body,
  footer band with secondary actions left and the primary action
  right, each with its resolved key hint. No full-screen bordered
  boxes for pickers and confirms.
- **R5 Grouped lists use real group headers** with counts derived
  from data; per-row metadata is muted and right-aligned; nothing is
  repeated between header, row, and footer.
- **R6 Command entry is first-class.** `/` filters lists, `?`/`h`
  opens help generated from the same keymap, and a per-surface
  actions menu/palette holds the long tail. Hints are contextual to
  the current state, truncated at `·`-separated group boundaries —
  never mid-label.
- **R7 Status is never color-only.** Every semantic color has a
  glyph or text carrier.
- **R8 Narrow-first honesty.** The 40–55 col split is a designed
  mode, not a degraded wide mode: elements drop in a declared order,
  labels clip only at group boundaries, and no operable element
  becomes unreachable.
- **R9 Composition serves the domain.** A screen's layout is chosen
  for its information shape (queue, catalog, report, workflow,
  master/detail, canvas) — not inherited from a shared skeleton.
  Empty space is left empty; nothing is stretched or padded to
  occupy it.

Explicitly not adopted: OpenCode branding, agent/session product
concepts, OpenTUI/SolidJS renderer, its keymap (herdr key
reservations stand), its theme file format, its exact colors.

## 2. Shared design system

Every interactive surface composes the shared elements below inside
whatever rectangle herdr assigns (tab or split). **There is no
mandatory band structure.** A surface chooses its composition from
the archetypes in §2.1 and the per-screen designs in §3; the
normative requirements are information order (§2.2), measurement
and spacing (§2.3), row anatomy and badges (§2.4–§2.5), element
contracts (§2.6), theme floors (§2.7), width behavior (§2.8), the
operation model (§2.9), and honest states (§2.10).

### 2.1 Composition archetypes

Surfaces pick the arrangement that fits their information shape.
These are archetypes, not templates — the §3 wireframe is canonical
for each screen.

- **Master/detail** (≥92 cols where specified): a navigable list on
  the left, a detail pane on the right showing information or
  actions that the row alone cannot carry. Used where the review
  requires a selected-item detail that adds value (git diff
  preview, projects repository detail).
- **Domain report/workflow**: the screen is organized around the
  domain's own structure — comparison bars, aligned numeric tables,
  schedule groups, diff gutters — not a generic list.
- **Stacked / compact single-column** (56–91 cols, and the narrow
  mode of wide screens): sections and rows flow vertically; detail
  moves behind existing navigation (Enter, `a` menu, pushed canvas).
- **Queue / catalog / canvas**: the v2.0 list/canvas/menu/dialog
  element contracts apply unchanged inside whichever composition
  the surface chose.

A surface MUST NOT keep a selected-row echo strip that merely
repeats the selected row's content. A detail pane or summary line is
permitted only when it adds information or actions not already on
the row. There is exactly **one persistent footer/hint line** per
screen; a discoverable help/action menu (`?`/`a`/`m`) MUST remain
reachable at every supported width, and no partial key-hint groups
may render (a hint either fits whole at a `·`-separated boundary or
drops entirely).

### 2.2 Information hierarchy (normative ordering)

Every row and every screen answers, in this priority order:

1. **What is it** — the human label (title, name, path, subject).
   Internal IDs (pane ids, artifact hashes, checkpoint ids, session
   uuids, socket paths) NEVER lead a row; they appear as muted
   metadata, in detail views, or as an honest fallback label.
2. **What state is it in** — badges/tags from the real state
   vocabulary (§2.5), glyph+label, never color-only.
3. **What can I do** — the tier-1 action hints on the row or the
   contextual hint line; secondary actions in the menu.

A screen MUST NOT encode the same fact twice (e.g. a state badge and
an identical muted word, a group header count and a repeated
per-row count, or a header count and a row count for the same
set). If two representations disagree, one is removed. Group status
is stated once — in the group header — never again in a footer or a
selected-row strip.

### 2.3 Measurement and spacing (normative)

- All column widths are **cell-measured** (East-Asian wide chars
  count 2 cells); no byte- or char-count truncation.
- Shared rhythm: **1-cell inset** at body edges where the surface
  paints a background, and **1-cell gaps** between sibling
  elements. Surfaces that paint no background may use the terminal
  edge directly but keep the same gap rhythm.
- Related metadata aligns on shared column boundaries; do not
  scatter right-aligned fragments at arbitrary positions.
- **One blank line** separates meaningful sections when height
  allows; it collapses first under height pressure.
- Row actions sit **next to bounded content** (trailing the row's
  own text block, or in the detail pane), never isolated at the
  extreme right of a sparse wide screen.
- **No unconditional arbitrary half-width truncation** while cells
  remain. Truncate only at element boundaries (§2.8 collapse
  order), with an ellipsis, and only when the clipped element is
  secondary metadata — never a title, number, unit, or state badge.
- **Bounded list region on wide standalone views**: at ≥120 cols, a
  sparse list's content region (rows + trailing badges/actions +
  selection fill) is bounded to a maximum of 100 cells unless the
  surface's primary content is a real table/reading layout that
  needs more. Row status and actions stay inside the list region;
  the selection fill covers the list region, not the whole
  terminal. Below 120 cols the list uses the available width. No
  filler or mandatory card walls are added to occupy the remainder.
- **Section rhythm**: one blank line separates meaningful sections
  where height permits; key hints and status fragments align by
  semantic grouping, not scattered right-edge placement.
- **Master/detail gutter**: the wide master/detail split keeps a
  ≥2-cell gutter between panes; separation uses a subtle surface
  role, not decorative borders.
- Labels and units are human-readable (`1h`, `09:30`, `$0.04`,
  `78%`). Raw identifiers, ISO timestamps, millisecond durations,
  and full paths live in detail/raw views or muted metadata —
  never as the primary label.

### 2.4 Row anatomy

```
[marker] [primary text]                    [badge] [badge] [action?]
         [muted metadata, aligned or trailing the text block]
```

- **Marker column** (2 cells): `▌` on the selected row (with the
  `selected` full-row surface), `●`/`!`/`⚠` etc. for the `current`
  value or attention flags. Markers are redundant cues; the surface
  fill and badges carry the meaning.
- **Primary text**: the human label, foreground role. It clips with
  an ellipsis only after badges/actions that fit are placed, and
  only at element boundaries.
- **Badges**: compact `glyph+label` or short-label chips, ordered by
  semantic priority (attention/health first, counts last). They shed
  right-to-left at narrow widths.
- **Trailing action**: at most ONE composed button per row, reserved
  for the single most frequent operation on that row type. Its hit
  region is the painted cells. All other row operations live in the
  row menu.
- **Muted metadata**: agent/status/project/age/counters — one muted
  span, never repeated as badges.

Group headers are non-selectable bold/muted lines with a real count:
`open (4)`, `staged (2)`. Empty groups are omitted, never faked.

### 2.5 Badge, state, and meter vocabulary

Standard carriers (glyph is mandatory; color is reinforcement):

| Meaning | Carrier |
| --- | --- |
| attention needed / blocked | `!` + `blocked`/`attention` label, `warning`/`error` role |
| working / running | `●` + `working`, `info` role |
| done / idle | `○` + label, `muted`/`success` role |
| selected/current value | `▌` marker + `selected` surface / `●` + `current` role |
| healthy / ok | `✓` + label, `success` role |
| degraded / warning | `▲`/`…` + label, `warning` role |
| failed / error | `✗` + label, `error` role |
| draft / disabled / gated | `draft` label or `disabled` role + discoverable reason |
| counts | `n` numeral, `muted` role |
| diff stat | `+n −n`, `diff_add`/`diff_del` roles |
| time/age | `2h`/`3d`, `muted` role; absolute times only in detail |
| quota/ratio | `meter` element (§2.5.1) or `n%` numeral |

Plugins MAY add domain badges (e.g. `pinned`, `snoozed`, `linked`,
`OPT-IN`) using the same glyph+label rule; plugin-organize states
must remain visually distinct from agent/execution states (invariant
from `tui-surfaces/v2` §3.1).

#### 2.5.1 Meter element

`meter` renders a `█`/`░` (or theme-equivalent) bar **plus the
numeric label** (`78%`, `3.2/5h`). The bar alone is never the
carrier; unknown/unset limits render as an honest `unknown`/`—`
state, never as an empty bar that reads as zero.

### 2.6 Element contracts

#### 2.6.1 Button / action affordance

Composed surface (` Label ` padded), variants `primary` (accent,
reserved for the surface's main mutation — commit, run, confirm),
`secondary`, `disabled` (reason discoverable via status/detail),
`focused`. Never rendered as literal `[ label ]`. Every button has a
keyboard equivalent shown as `key label` in the nearest hint line.

#### 2.6.2 Field

`label: value▏` with visible cursor, `muted` placeholder when empty,
`error` role on invalid. Focused/unfocused render distinctly. While
focused it owns its documented keys; Esc restores the pre-edit value.

#### 2.6.3 Menu / palette / dialog

- **Menu/palette**: transient raised surface, bounded width
  (~min(60, body−4)), optional title + filter field, grouped options
  with category headers, rows = title + muted description +
  right-aligned metadata. Active row = `selected` surface + `▌`.
  Disabled rows dimmed with `— reason`. Esc/outside-click closes.
- **Dialog** (confirm/prompt/select): centered bounded rect
  (content-sized, width tiers), `raised` fill, `border` edge,
  header `title — esc`, body, footer band (`raised_high`) with
  secondary actions left / primary right. Confirm = title + muted
  consequence + `Cancel`/`<action>` buttons; destructive confirms
  keep their existing two-step semantics.
- Select lists inside dialogs keep the §2.4 row anatomy plus the
  optional inline detail column at ≥60 cols.

#### 2.6.4 Canvas (reading surface)

Chromeless full-body surface for diffs, logs, details, results:
` <kind> <title> ` header line, content, muted footer
`<hints> · <n/total>`. No border box floating over the console; the
canvas replaces the body while on top and hit regions are cleared so
nothing falls through.

### 2.7 Theme roles and contrast floors

Roles (resolved once per frame via `Theme::for_terminal()`):

`canvas` (terminal default, unpainted), `surface`, `raised`,
`raised_high`, `selected`, `current`, `primary`, `foreground`,
`muted`, `disabled`, `success`, `warning`, `error`, `info`,
`diff_add`, `diff_del`, `border`, `link` (OSC-8 validated URLs only).

Normative floors apply to **resolved foreground/background pairs on
`canvas` AND on every painted surface** (`raised`, `raised_high`,
`selected`) — verified from actual ANSI style cells or real terminal
captures, never monochrome re-renders. For each text role used on a
given background, the theme MUST satisfy:

- `foreground` (normal text) ≥ 7:1 on `canvas`; ≥ 4.5:1 on any
  painted surface
- `muted` ≥ 4.5:1 on `canvas` and on every painted surface it can
  appear on (labels, metadata, hints — hints are operable
  information, not decoration)
- `primary` (accent actions/tabs) ≥ 7:1 on `canvas`
- `disabled` ≥ 3:1 on every surface AND always paired with a
  discoverable reason; disabled is a state, not an invitation to be
  unreadable
- `selected` background vs adjacent `canvas`/`surface` background
  ≥ 1.5:1, OR an independently measurable non-color cue (e.g.
  border/marker) plus an explicit selected fill; selected rows must
  remain distinguishable from merely-hovered or current rows
- status roles (`success`/`warning`/`error`/`info`) keep their
  mandatory glyph+label carrier (R7); they are reinforcement, not
  the sole carrier, so they are exempt from the text floors but MUST
  remain distinguishable from `muted`

Floors are evaluated on the **actually composed cell** — the theme
MUST resolve each role's style against the background it will be
painted on (`canvas`, `surface`, `raised`, `raised_high`,
`selected`, and any dim/disabled modifier combination), not against
the token's nominal canvas pairing. In particular, a status role
rendered on the `selected` surface MUST still satisfy ≥ 3:1
contrast (and remain glyph+label distinguishable); a status role
that cannot meet its floor on a given surface MUST be resolved to a
compliant semantic role or paired with a redundant non-color cue —
it MUST NOT be dimmed into unreadability. Regression tests assert
rendered cell fg/bg pairs (not token definitions) on both themes
across normal, selected, raised, diff, and dialog/button contexts.

`NO_COLOR`/`TERM=dumb` degrade to attribute-only (bold/dim/reverse
carry the same roles); limited color maps to nearest ANSI role.
Light/dark follows terminal report. These floors are why
per-plugin `legible_theme`-style patches and per-plugin theme
overrides are prohibited: fix the shared theme, not the call site.
Contrast evidence must come from **actual ANSI style cells** (or
real terminal captures), not monochrome re-renders.

### 2.8 Width modes (normative collapse order)

| width | mode | rules |
| --- | --- | --- |
| ≥92 | wide | the §3 composition applies: master/detail or domain-specific arrangement where specified; content uses the width (diff gutters, aligned numeric columns, meters, detail panes); never stretch or pad |
| 56–91 | standard | stacked or compact single-column; detail moves behind existing navigation; secondary columns may drop |
| 40–55 | narrow | prioritize the human title and critical state; hide secondary IDs/paths/counts *before* the title clips; detail reachable via existing navigation; no filler |
| <40 | minimal | primary list/state + direct actions only; explicit resize hint if honesty is impossible |

Within each mode, elements shed in the order each §3 screen
declares. Height <24 rows collapses to critical state + top actions
+ resize hint. Height is re-read every frame; hit regions recompute
every render.

### 2.9 Operation model (normative tiers)

1. **Tier 0 — direct key**: the most frequent op on the focused
   object (`j/k`, `Enter`=open/diff, `s`=stage…). Single keystroke,
   no mutation without its defined confirm semantics.
2. **Tier 1 — row affordance**: the single trailing button /
   `Enter` path for the row's primary reference action.
3. **Tier 2 — row/surface menu** (`a`/`m` or right-click): all
   remaining actions on the object, grouped, with disabled reasons.
4. **Tier 3 — dialog**: prompts, selects, confirms. Footer buttons
   carry `key label` hints; Esc always cancels to pre-edit state.

Every tier has a keyboard path and a pointer path; pointer-only or
keyboard-only operations are defects. The single persistent hint
line advertises tiers 0–1 for the current selection; `?` generates
help from the live keymap and remains reachable at all widths.

### 2.10 Honest states (templates)

- **Empty**: ` <what is absent> — <next valid action> ` in `muted`,
  e.g. `inbox is clear — nothing needs attention`.
- **Loading**: `loading…` in place; never a fake populated frame.
- **Error**: `✗ <sanitized message>` in `error` + retry hint.
- **Stale/disconnected/unsupported**: explicit notice with reason and
  CLI fallback; never reported as success. `unknown`/`unsupported`
  metrics are visually distinct from `0`/empty.

## 3. Per-surface finished designs

Wireframes show the canonical finished form at the width noted per
screen. `▌` = selected row surface, `●` = current marker,
`!`/`⚠`/`✗`/`✓`/`…` = §2.5 badges. Annotations in *italics* are not
rendered. `‹ label ›` in a wireframe denotes a composed painted
button/control boundary; the angle brackets are notation, not literal
terminal text. Checkbox notation such as `[x]` is literal.

### 3.1 `rebuildup.git tui` — repo console (workflow archetype)

Tasks: what changed → stage/commit → inspect diff → branch standing.

#### 3.1.1 `changes` section — master/detail at ≥92

```
 myrepo  ⎇ main ↑2 ↓1 · clean tree            ⟳
 changes  commit  history  compare  sync          filter: auth▏
──────────────────────────────────────────────────────────────────────────
 staged (2)                                              unstage all
  M  src/auth/session.ts              +12 −3          diff
  A  src/auth/token.rs                +88 −0          diff
 unstaged (4)                                              stage all
  M  src/ui/dialog.tsx                 +4 −4          diff
  M  src/ui/theme.ts                  +31 −9          diff
  ?  src/auth/oauth.rs                              diff
  … 1 more
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter diff · s/u stage·unstage · S/U all · c commit · a actions
```

At ≥92 cols the selected file's diff preview renders in a detail
pane to the right of the file list (reusing §3.1.6 pager content);
the list keeps aligned `+/−` counts and each row keeps its `diff`
affordance next to the bounded path text. Group actions
(`stage all`/`unstage all`) attach to their group header row — never
pinned to the far right of a sparse screen. Groups:
`conflicted` → `staged` → `unstaged` → `untracked`, real counts,
omitted when empty. Row: 2-cell state tag + path + muted diffstat +
trailing `diff`. No per-row state words.

Narrow (44): staged/unstaged list with Enter→diff; diffstat and the
`diff` button drop (Enter still diffs); hints truncate at `·`.
56–91: single-column list; the diff preview is reachable via Enter
on the selected file (detail canvas), not a side pane.

#### 3.1.2 `commit` section

```
 commit — 3 files staged · +131 −12
 subject  Fix session refresh race▏
 body     ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
 [x] amend last commit
   ‹ Commit ›                                    ⏎
 ↑↓ fields · i subject · B body · c commit · a actions · esc changes
```

- Subject/body are real fields with visible cursor; body shows a
  one-line preview that expands on focus (`B`).
- `Commit` is the single `primary` button; disabled (nothing staged)
  shows the reason in the hint line.
- `a` menu: amend toggle, sign-off, template, last-commit-message.

#### 3.1.3 `history` section

```
 history — all branches            filter: auth▏
──────────────────────────────────────────────────────────────────────────
  a1b2c3d  Fix session refresh race        you · 2h   ⎇ main
  e4f5g6h  Merge pull request #88           bot · 1d   ⎇ main, dev
  i7j8k9l  Add oauth device flow            you · 3d
  … 12 more
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter show · d diff vs parent · b branch · / filter · ? help
```

- Row: short sha badge + subject (primary) + author/age muted +
  branch tags right. `enter` opens the commit detail canvas (§3.1.6
  pager scoped to that commit); `d` diffs against parent.

#### 3.1.4 `compare` section

```
 compare  main...dev                swap ⇄ · pick refs…
──────────────────────────────────────────────────────────────────────────
  ahead 2 · behind 1 · 4 files · +58 −12
  M  src/auth/session.ts              +12 −3          diff
  A  src/auth/token.rs                +88 −0          diff
  M  src/ui/theme.ts                  +31 −9          diff
  D  src/old.rs                        +0 −14         diff
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter diff · r refs · f fetch · ? help
```

- Ref pair is shown as editable fields (`r` opens a select of local/
  remote branches); the file list reuses the changes row anatomy.

#### 3.1.5 `sync` section

```
 sync — origin/main                    ⟳ fetched 2m
──────────────────────────────────────────────────────────────────────────
  ↑2 ↓1   ahead 2 · behind 1
  ‹ Pull ›  ‹ Push ›  ‹ Fetch ›
  last fetch  2m ago · remote reachable
  unpushed: a1b2c3d Fix session refresh race
           e4f5g6h Merge pull request #88
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · p push · f fetch · P pull · ? help
```

- Actions are composed buttons with key hints; unpushed commits list
  under the state. Push/pull keep their existing confirm semantics.

#### 3.1.6 Diff pager (canvas, all scopes)

```
 diff — src/auth/session.ts          scope: worktree ▾
──────────────────────────────────────────────────────────────────────────
   18   const token = await refresh()          context
   19
   20 −  return oldSession(token)              removed
   21 +  return session.refresh(token)         added
   22 +  await audit.log("refresh")            added
   23
──────────────────────────────────────────────────────────────────────────
 ←/→ scope · n/p file · b back · / find · ? help
```

- Scope selector (worktree / staged / commit / branch) is a real
  control, not a hint-only cycle.
- Line numbers in a muted gutter; `+`/`-` rows carry `diff_add`/
  `diff_del` foreground + subtle row background; `@@` hunk headers
  muted; context plain.
- Raw `diff --git`/`index`/`---`/`+++` headers never render per file;
  a `raw` toggle in the scope menu exposes them for the rare need.
- Reached from changes/history/compare/forge — same pager, scoped.

#### 3.1.7 Git modals (shared shape)

Commit-message editing happens inline on the commit tab (§3.1.2),
not in a dialog. Remaining dialogs follow §2.6.3: branch-name prompt,
reset/discard confirm (danger styling, typed consequence), ref
select. Help = bounded keymap dialog.

### 3.2 `rebuildup.git tui forge` — forge console (catalog+workflow)

Tasks: scan open work → pick item → read state → act.

#### 3.2.1 Home

```
 forge — github.com/acme/widgets       ⟳
──────────────────────────────────────────────────────────────────────────
  pull requests (4 open)          →
  issues (7 open)                 →
  comments (2 unread)             →
  logs                            →
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter open · r refresh · ? help
```

- Home is a small navigation console: one row per forge surface with
  a live count badge; `enter` drills in. No fake rows.

#### 3.2.2 List console (PRs shown; issues/comments/logs same anatomy)

```
 forge · pull requests — acme/widgets     state: all ▾   filter: auth▏
──────────────────────────────────────────────────────────────────────────
 open (4)
  #128  Retry session refresh on 401     ✓ checks · mergeable   you · 2h
  #121  Add oauth device flow            … checks · draft       bot · 1d
  #119  Bump ratatui                     ✗ checks · conflicts   you · 3d
 merged (12)
  #115  Inbox settle snooze restore      ✓ merged · 2d
 closed (3)
  #110  Old approach                     ✗ closed · 9d
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter detail · s state · n new · / filter · r refresh · ?
```

- Row: `#n` badge + title (primary) + right badges (checks glyph,
  mergeable/conflicts/draft) + muted author/age. The `#number` is
  secondary metadata next to the title, not the lead. Groups by real
  state with counts; `s` cycles the state filter. Group state
  (`open`/`merged`/`closed`) is stated once in the header — rows
  under `merged`/`closed` do not repeat the word.
- Exactly one header line for the console (forge · section · repo);
  no duplicated surface header. One footer hint line.
- `n` opens the new-PR/issue prompt flow; `r` refreshes.

#### 3.2.3 Detail (PR shown; issue same anatomy)

```
 #128  Retry session refresh on 401          ● open · ✓ checks
 acme/widgets · by @you · head→main · +212 −38 · 4 files · 2h
──────────────────────────────────────────────────────────────────────────
 Adds bounded retry with jittered backoff for 401s…
 (body, up to ~8 lines, scrollable)
──────────────────────────────────────────────────────────────────────────
 files changed 4 · commits 3 · reviewers 1
──────────────────────────────────────────────────────────────────────────
   ‹ Merge ›  ‹ Comment ›  ‹ Close ›      refresh · files · checks
```

- Header carries identity+state+checks; meta line muted; body
  scrolls; footer band holds composed buttons — primary mutation
  group right, secondary left, each `key label`.
- Merge/close/comment keep existing mutation gating + confirm
  dialogs; `files`/`checks`/`commits` drill into canvas views.
- Comments/logs lists reuse §3.2.2 row anatomy (author avatar-less
  text, body preview, time).

### 3.3 `rebuildup.inbox tui` — work queue (queue archetype)

Tasks: what needs me → organize the pane → verify.

#### 3.3.1 Console

```
inbox — rc298t · 2/14 need attention         ⟳
 inbox  all  hidden  attention  log            filter:▏
──────────────────────────────────────────────────────────────────────────
 attention (1)
 !  Fix flaky retry test          devin · working   ⚠ blocked · api-svc
 working (3)
    Implement TUI theme           claude · idle     ● current · hoxay
    Review PR #531                codex · working   · hoxay
    Migrate git surface           devin · idle      settle
 inbox (2)
    ▌ Polish docs page            pi · idle         settle
 organized (8)
    Settled pane w1:p3            — settled 2h
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter detail · s settle · n snooze · r restore · a actions
```

- Groups derive only from real state: `attention` (blocked/needs
  you), `working`, `inbox` (unorganized), `organized` (settled/
  snoozed/pinned/linked). Scope tabs mirror the GUI organize scopes
  plus `log` (transition log, read-only). Groups are
  **attention-first**: `attention` precedes all others regardless of
  data volume.
- Row: title (gets remaining width after badges/metadata) +
  compact secondary line elements `agent · state · project` (may be
  a second muted row or trailing muted span — one encoding only) +
  right badges. The attention group's leading `!` is omitted when
  the group header and the `⚠ blocked` badge already carry the fact;
  it stays only when it marks a *distinct* per-row fact.
  Actionable unorganized rows show at most one trailing reference
  action (`settle`); snooze stays tier-0 `n` and relative local
  time (`in 2h`, `until 18:00` — never ISO).
- `a` menu (palette): restore, pin/unpin, archive/unarchive,
  snooze presets, link/unlink, order, watch, transitions — grouped,
  disabled rows show reasons.
- Narrow (44): badges → glyphs only, project drops, group headers
  abbreviate (`attn`), the trailing affordance drops (keys remain).
  At 40–55 the human title and critical state survive before any ID
  or path does.

#### 3.3.2 Item detail (canvas)

```
 pane w1:p3 — Migrate git surface
──────────────────────────────────────────────────────────────────────────
 agent    devin · idle · pane w1:p3
 project  hoxay-plugins · /Users/…/hoxay-plugins
 cwd      …/plugins/git
 organize inbox · pinned · linked×2 · snoozed until 18:00
 links    #531 review thread · slack #eng
 attention none — last blocked 12m ago (resolved)
──────────────────────────────────────────────────────────────────────────
 j/k scroll · esc back · s settle · n snooze · a actions
```

- Full metadata the row compresses; attention history honest.
  Actions stay reachable from the canvas footer. The detail adds
  information the row cannot carry — it is not an echo.

#### 3.3.3 Dialogs

Settle/snooze/archive confirms = §2.6.3 dialog (target line = item
label, consequence muted, `Cancel`/`Settle` buttons). Snooze preset
= select dialog with preset rows + custom option. Filter = inline
field on the scope tab row (`/` also focuses it). Help = keymap dialog.

### 3.4 `rebuildup.projects` + `projects tui-scripts` (catalog+workflow)

#### 3.4.1 Registry console

```
 projects — 6                          ⟳
──────────────────────────────────────────────────────────────────────────
 pinned (1)
  ● hoxay        hoxay-plugins · 2 repos · default scripts
 active (3)
    web          marketing site · 1 repo
    api          payments api · 3 repos · ⚠ drift
 archived (2)
    legacy       old admin · archived 30d
──────────────────────────────────────────────────────────────────────────
 ‹ register ›  ‹ discover ›  ‹ archived ›        filter:▏
 ↑↓ select · enter detail · n register · d discover · ? help
```

- Groups pinned/active/archived (archived group hidden unless the
  `archived` toggle is on — it is a scope control, not a filter).
- Row: name (primary) + title muted + `N repos` secondary; the
  pinned group header already says pinned — rows do not repeat a
  `pinned` badge.
- At ≥92 cols the selected project shows a detail pane listing its
  repositories (name, path, per-repo script state); below that,
  `enter` drills into the project detail canvas.
- Header buttons are surface actions; `n`/`d` are their key paths.

#### 3.4.2 Project detail (canvas)

```
 project hoxay — hoxay-plugins
──────────────────────────────────────────────────────────────────────────
 repos (2)
  hoxay-plugins   /Users/…/hoxay-plugins   default scripts ✓
  api-server      /Users/…/api-server      no scripts
 scripts   check · test · build (defaultProjectScripts)
 settings  theme=dark · notifications=on
──────────────────────────────────────────────────────────────────────────
   ‹ edit ›  ‹ pin ›  ‹ archive ›  ‹ +repo ›  ‹ -repo ›  ‹ scripts ›
 j/k scroll · esc back · ? help
```

- Aligned `label  value` rows; repos list with per-repo script
  state; footer buttons mirror the GUI flag/repo actions.
- `scripts` pushes the scripts console scoped to this project.

#### 3.4.3 Settings console (pushed surface)

```
 settings — hoxay
──────────────────────────────────────────────────────────────────────────
  theme            dark ▾
  notifications    on  ▾
  defaultProjectScripts  check, test, build
──────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter edit · s save · esc back · ? help
```

- Key-value rows; `enter` opens the value editor (field or select).

#### 3.4.4 Scripts console (`projects tui-scripts`)

```
 scripts — hoxay / hoxay-plugins          ⟳
──────────────────────────────────────────────────────────────────────────
  check     bun run check      repo    last: ok 2h
  test      bun run test       repo    last: fail 1d   ⚠
  build     bun run build      repo    never run
──────────────────────────────────────────────────────────────────────────
 ‹ run ›  ‹ runs ›  ‹ refresh ›                    filter:▏
 ↑↓ select · enter detail · x run · R runs · ? help
```

- Row: script name (primary) + command preview muted (full command
  in detail) + source tag + last-run status badge. When scripts
  share a common `t3.json` source it is stated once in the header,
  not per row. `x` opens the run confirm (§2.6.3); `R` the runs
  console. No selected-row echo.

#### 3.4.5 Run detail / logs (canvas)

```
 run 8f3a — check · hoxay-plugins
 status  ✓ ok · 42s · 2h ago
──────────────────────────────────────────────────────────────────────────
 <output lines, wrapped, scrollable>
──────────────────────────────────────────────────────────────────────────
   ‹ stop ›  ‹ logs ›  ‹ refresh ›        j/k scroll · esc back · 1/3
```

- Same canvas for run detail, run logs, and script detail
  (` script <name> ` header, metadata rows, recent runs tail).

### 3.5 `rebuildup.checkpoints tui` (workflow archetype)

Tasks: capture now → find a point → inspect diff → restore/delete.

#### 3.5.1 Console

```
 checkpoints — hoxay-plugins       ⟳
──────────────────────────────────────────────────────────────────────────
 repo: hoxay-plugins▏   group: all ▾   ‹ limit 50 ›        filter:▏
──────────────────────────────────────────────────────────────────────────
 hoxay-plugins
  nightly pair        2 repos · saved 1d      group
  pre-refactor        main · 2h
  wip experiments     feat/x · 5h   ⚠ dirty
  auto · every 30m    main · 8h
  … 46 more
──────────────────────────────────────────────────────────────────────────
 ‹ capture ›  ‹ save group ›  ‹ groups ›  ‹ maint ›  ‹ drain 3 ›
 ↑↓ select · enter detail · d diff · g groups · ? help
```

- Rows group by repo (or the real checkpoint group when one
  exists): human label first, branch/time secondary, ID and SHA in
  detail only. Unnamed checkpoints fall back to `repo + time`, not
  a bare ID. The group ID is not repeated on every member row.
- Inline fields `repo:`/`group:` are real fields; `limit` is a
  select chip. Header buttons shed by priority <56 cols.

#### 3.5.2 Detail / diff / groups / retention (canvases)

```
 checkpoint pre-refactor
 repo hoxay-plugins · ref main · commit a1b2c3d · id ck-9f2
 created 2h ago · files 14 · +402 −87
──────────────────────────────────────────────────────────────────────────
 <show payload: file list with per-file +/- stats>
──────────────────────────────────────────────────────────────────────────
   ‹ restore ›  ‹ diff ›  ‹ delete ›     j/k scroll · esc back
```

- `diff` pushes the diff canvas (same line-number anatomy as §3.1.6,
  scoped checkpoint-vs-worktree).
- `groups` console lists named sets; group detail lists members with
  per-member restore; `retention` canvas shows the gc plan with
  dry-run/apply gating.

### 3.6 `rebuildup.automations tui` (catalog+workflow)

#### 3.6.1 Task console

```
 automations — local                        ⟳
──────────────────────────────────────────────────────────────────────────
 scheduled (2)
  nightly-sync     every day 02:00   next in 2h   last ✓ ok 1d
  pr-poll          every 15m         next in 4m   last … running
 event (1)
  deploy-staging   on push · main    next —        last ✗ fail 2d  ⚠
 disabled (1)
  cleanup-tmp      once              —             never run      draft
──────────────────────────────────────────────────────────────────────────
 ‹ actions ›  ‹ drivers ›  ‹ new ›  ‹ reconcile ›  ‹ refresh ›
 ↑↓ select · enter detail · a actions · n new · R runs · ? help
```

- **Schedule-first groups**: `scheduled` / `event` / `disabled`,
  derived from real trigger state. Schedules render human-readable:
  `every 1h` (never `3600000ms`), `weekdays 09:30`, `every day
  02:00`; `next`/`last` use relative or local time.
- Row: name (primary) + schedule muted + status badges. `a` menu:
  enable/disable, run now, update, delete (confirm), view runs.
  `new` opens the create wizard (prompt/select chain). No echo.

#### 3.6.2 Task detail / runs / drivers (canvases)

```
 task nightly-sync — aut-3f2
 schedule  every day 02:00 · enabled · driver local-shell
 next run 2026-12-06 02:00 (in 2h) · last run ✓ ok 1d · consecutive fails 0
 trigger   cron 0 2 * * * (raw, muted)
──────────────────────────────────────────────────────────────────────────
 <definition: command, env names, conditions, recent run summaries>
──────────────────────────────────────────────────────────────────────────
   ‹ run now ›  ‹ runs ›  ‹ edit ›  ‹ disable ›   j/k scroll · esc back
```

- Selected detail carries the exact timestamp, trigger, and run
  history the row compresses.
- Runs canvas keeps its two-column list+detail anatomy (run rows
  left, selected run output right ≥60 cols; single column narrow).
- Drivers canvas = read-only inventory of schedule drivers.

### 3.7 `rebuildup.conversations tui` (report archetype)

Tasks: which session → what happened → inspect events.

#### 3.7.1 Sessions console

```
 conversations — 5 sessions                     ⟳
──────────────────────────────────────────────────────────────────────────
  ▌ Fix flaky retry test      devin · working   2h · api-svc
    Implement TUI theme       claude · idle     1d · hoxay
    Review PR #531            codex · done      3d · hoxay
    Old migration             pi · missing      ⚠ no transcript
    Scratch notes             opencode · idle   5d
──────────────────────────────────────────────────────────────────────────
 ‹ search ›  ‹ index ›  ‹ refresh ›              filter:▏
 ↑↓ select · enter events · / filter · i index · ? help
```

- Row: session title when available, otherwise a meaningful
  session/project label (pane id only as muted fallback) +
  `agent · status` + last-activity age + project. Event counters
  and transcript paths live in detail, not the row. `⚠` marks
  missing/stale transcript honestly; stale and missing are
  distinguishable states.
- No selected-row summary echo: selection state is the row surface
  only. `index` renders disabled with reason when capability-gated.

#### 3.7.2 Events browser (canvas, history|search)

```
 events — Fix flaky retry test        history · page 2/5
──────────────────────────────────────────────────────────────────────────
 [14:02] user        retry the flaky test in ci
 [14:02] assistant   looking at the retry logic…
 [14:03] tool        ran bun test (12 pass / 1 fail)
 [14:04] user        bump the timeout to 30s
 …
──────────────────────────────────────────────────────────────────────────
 j/k scroll · enter detail · / search · pgup/pgdn · esc back · 12/58
```

- Rows: `[time]` muted + `[type]` badge + preview foreground.
  Search mode reuses the same canvas with the query in the header.

#### 3.7.3 Event detail (canvas)

```
 event tool · evt-9f2 — ran bun test
──────────────────────────────────────────────────────────────────────────
 <sanitized, wrapped full payload/preview>
──────────────────────────────────────────────────────────────────────────
 j/k scroll · esc back · 1/1
```

- Read-only. Search prompt and reindex confirm are §2.6.3 dialogs.

### 3.8 `rebuildup.usage tui` (report archetype)

Tasks: which provider/window → how much used → drill into numbers.

#### 3.8.1 Overview console (quota section shown)

```
 usage — quota · 5h window            ⟳
──────────────────────────────────────────────────────────────────────────
 5h window · 3 providers reporting
 total tokens   1.24M   cost reported $3.18 · coverage 3/5 providers
──────────────────────────────────────────────────────────────────────────
 claude    ████████░░ 78%   in 12.4M  out 340k  cache 88M   resets 3h
 codex     ███░░░░░░░ 31%   in 3.1M   out 96k   cache 12M   resets 1h  ⚠ credential_expired
 opencode  —          unsupported on this host                    info
──────────────────────────────────────────────────────────────────────────
 provider: all▏   window: 5h ▾        ‹ reload ›  ‹ force ›
 ↑↓ select · enter detail · tab sections · w window · ? help
```

- Overview header states total tokens, **reported** cost (labeled
  `cost reported`, never `bill`), and coverage counts.
- Provider comparison bars are proportional to known totals and
  always carry the numeric label; input/output/cache are aligned
  columns with units.
- `meter` (§2.5.1) renders only where the limit is known;
  `unsupported`/`unknown` are distinct from `0`.
- Totals get their own summary band (separated by a rule line),
  distinct from the per-provider rows. Provider comparison bars use
  a shared fixed width at a given geometry (≥16 cells at ≥92 cols
  where feasible) so bars are directly comparable; values and the
  scale are aligned and explicit. Underlying rendered cells — bar
  start/end positions — are asserted, not just glyph counts.
- At 40 cols the label/value pairs stack and wrap; digits and units
  are never cropped. Raw source/debug fields move to detail.
- `usage`/`cost`/`divergence` sections keep the same aligned-table
  grammar without meters unless the metric is a ratio.

#### 3.8.2 Select dialogs & detail

Breakdown/window/dimension pickers = §2.6.3 select dialogs sized to
content. Item detail = canvas (` item <name> ` + `─` rule + aligned
fields + raw source/debug + `n/m` footer).

### 3.9 `rebuildup.controls tui` (queue archetype — agents)

Tasks: which agent needs me → act on it → watch output.

#### 3.9.1 Console

```
 controls — session tui549 · 3 agents               ⟳
──────────────────────────────────────────────────────────────────────────
  ! w1:p2  claude   blocked   ⚠ permission prompt       hoxay
    w1:p3  codex    working   Fix flaky retry test      api-svc
    w1:p5  pi       idle      —                         scratch
──────────────────────────────────────────────────────────────────────────
 ‹ start ›  ‹ refresh ›                       filter:▏
 ↑↓ select · enter detail · / filter · t start · ? help
```

- **Blocked first, then working, then idle** — attention ordering
  is normative. Task title precedes the pane ID; the pane id is
  muted secondary identity. Project label muted trailing.
- Selected-agent summary, when shown, must add information (cwd,
  last output line) — never echo the row.
- `start` launches the agent-start flow (capability-gated,
  disabled with reason).

#### 3.9.2 Agent detail (canvas)

```
 agent w1:p3 — codex · blocked
 cwd /Users/…/hoxay-plugins · session tui549 · project hoxay
 pane w1:p3
──────────────────────────────────────────────────────────────────────────
 <recent output tail, wrapped>
──────────────────────────────────────────────────────────────────────────
   ‹ send ›  ‹ command ›  ‹ wait ›  ‹ interrupt ›  ‹ read ›  ‹ rename ›
 j/k scroll · esc back · s send · i interrupt · ? help
```

- Detail shows cwd and the available (capability-gated) controls;
  no selected echo. Footer buttons = the GUI mutation row, gated
  per capability; hidden <72 cols with keys still live in the hint
  line.
- `send`/`command`/`wait` open prompt/select dialogs; `read` pushes
  the scrollback canvas; `focus` is a mutation with confirm-free
  semantics per existing contract.

#### 3.9.3 Scrollback (canvas)

```
 scrollback w1:p3 — recent
──────────────────────────────────────────────────────────────────────────
 <bounded pane.read output>
──────────────────────────────────────────────────────────────────────────
 j/k scroll · esc back · 1/14
```

### 3.10 `rebuildup.handoff tui` (queue archetype — records)

#### 3.10.1 Console

```
 handoff — 4 records                     status: open ▾   ⟳
──────────────────────────────────────────────────────────────────────────
 pending (1)
  session handoff     src w1:p2 → dst w2:p1   created 2h
 ready (1)
  plan continuation   auto-merged · 1d
 completed (1)
  context pack        settled · 5d
 failed (1)
  review bundle       ⚠ remote unreachable · 3d
──────────────────────────────────────────────────────────────────────────
 ‹ create ›  ‹ filter ›  ‹ refresh ›
 ↑↓ select · enter detail · n create · f filter · ? help
```

- **Operation/type is the title** (e.g. `session handoff`), and
  `src → dst` renders as an explicit relationship, not concatenated
  IDs. Groups follow the actual record states
  (`pending`/`ready`/`completed`/`failed` — mapped from real state,
  never invented). Record IDs (`hf-…`) and linked record IDs live in
  detail only. Status filter is a scope control. No echo.

#### 3.10.2 Detail / scroll (canvases)

```
 handoff hf-3f2a — session handoff        ● open
 status open · strategy merge-back · created 2h · src w1:p2 → dst w2:p1
 linked #531 · session tui549
──────────────────────────────────────────────────────────────────────────
 <record payload: summary, files, resume info>
──────────────────────────────────────────────────────────────────────────
   ‹ execute ›  ‹ delegate ›  ‹ merge ›  ‹ reload ›
 j/k scroll · esc back · e execute · ? help
```

- Mutation buttons capability-gated; execute/delegate/merge keep
  their confirm dialogs. `resume-info`/`scroll` push read-only
  canvases.

### 3.11 `rebuildup.textgen tui` (catalog→result)

#### 3.11.1 Tasks console

```
 textgen — 6 tasks                     capability ✓   ⟳
──────────────────────────────────────────────────────────────────────────
  Thread title        session → short title       cheap
  Branch name         change → branch slug        cheap
  Commit message      diff → commit text          cheap
  PR content          branch → pr body            OPT-IN (expensive)
  Review guide        diff → review notes         cheap
  Next prompt         context → follow-up         cheap
──────────────────────────────────────────────────────────────────────────
 ‹ generate ›  ‹ refresh ›                       filter:▏
 ↑↓ select · enter preview · g generate · ? help
```

- Rows use **display labels** (`Thread title`, `Branch name`,
  `Commit message`, `PR content`, `Review guide`, `Next prompt`), a
  short purpose, and the cost badge (`OPT-IN (expensive)`,
  `disabled`+reason). Internal enum keys appear only in
  detail/raw views. Capability-missing shows the warning banner
  instead of the console.
- Selected task detail (right pane ≥92, or the preview canvas)
  carries the full purpose and the generate action.
- `g`/`enter` opens the generate flow: provider select dialog →
  prompt dialogs for overrides → opt-in/final confirms (§2.6.3).

#### 3.11.2 Result (canvas)

```
 result — Commit message
──────────────────────────────────────────────────────────────────────────
 Fix session refresh race condition in token rotation

 The refresh path could return a stale session when two callers…
 <generated text, wrapped, scrollable>
──────────────────────────────────────────────────────────────────────────
   ‹ copy ›        j/k scroll · esc back · c copy · 1/4
```

- Display+copy only (generation ≠ application — safety contract).
  `copy` is a real button + `c` key; read-only previews honestly
  show no copy button.

### 3.12 `rebuildup.artifacts tui` (catalog archetype)

#### 3.12.1 Registry console

```
 artifacts — hoxay-plugins · 7               ⟳
──────────────────────────────────────────────────────────────────────────
 missing (1)
  gone-file       bin    4 KB   ✗ missing
 stale (1)
  api-spec        yaml   2 KB   ! stale   refs:1
 healthy (5)
  report-page     html   10 B   refs:2
  logo.svg        svg    1 KB
  … 3 more
──────────────────────────────────────────────────────────────────────────
 ‹ register ›  ‹ gc ›  ‹ verify ›  ‹ search ›  ‹ refresh ›
 ↑↓ select · enter detail · / search · ? help
```

- **Health groups ordered missing/stale before healthy** — problems
  surface first. Row: name (primary; filename fallback before the
  artifact id when available) + `kind · size` muted + refs badge.
  The artifact id never repeats in the list when a human label
  exists — it lives in the detail pane. Health state is carried by
  the group header; rows keep only exceptional per-row badges, and
  warnings render as a human label (`N warnings`) with the raw
  codes in detail.
- At ≥92 cols the selected artifact shows a detail pane (full path,
  refs, warnings); below that `enter` opens the detail canvas.
  No selected-row echo strip.
- Mutation chips capability-gated via `mutation_allowed`.

#### 3.12.2 Detail / result canvases

```
 artifact report-page — art-9f2a
 kind html · 10 B · mime text/html · refs 2
 state healthy · registered 3d · path artifacts/report-page.html
──────────────────────────────────────────────────────────────────────────
 refs
  session hf-3f2a · deliverable
  issue #531 · attachment
 warnings none — metadata only, content not stored (ADR-0024)
──────────────────────────────────────────────────────────────────────────
   ‹ open ›  ‹ verify ›  ‹ deliver ›  ‹ delete ›   j/k · esc back
```

- Verify/gc/deliver results = chromeless canvases with `n/m`
  footer; delete keeps the typed-consequence confirm.

### 3.13 `rebuildup.secrets tui` (catalog+workflow, metadata-only)

#### 3.13.1 Bindings console

```
 secrets — session tui549 · 8 bindings         ⟳
──────────────────────────────────────────────────────────────────────────
 invalid / reserved (3)
  bad-ref         LEGACY     ✗ invalid ref
  herdr-env       HERDR_X    ✗ reserved
  legacy-token    OLD_KEY    ? unresolved
 valid (5)
  stripe-key      STRIPE_KEY ✓
  db-pass         DB_PASS    ✓
  … 3 more
──────────────────────────────────────────────────────────────────────────
 ‹ resolve ›  ‹ run ›  ‹ inject ›  ‹ capability ›  ‹ init ›  ‹ refresh ›
 ↑↓ select · enter detail · / filter · w init · ? help
```

- **Invalid and reserved bindings group before valid** — problems
  are never buried. Row: binding name (primary) + `ENV` muted +
  validity badge with reason. The raw secret `ref` never appears in
  the list — it lives in the binding detail view. Config source
  stated once in the header when shared.
- Exactly one footer/hint line; capability-gated actions render
  disabled with reasons.
- `run` keeps the terminal hand-off semantics; `inject` opens the
  surface/direction pickers; all behind capability gates.

#### 3.13.2 Detail / flow canvases & dialogs

Binding detail, resolve/inject/capability results, help = canvases
(` <kind> <title> ` header + `─` rule + body + `n/m` footer).
Prompts (cwd etc.), selects (bindings/surfaces/directions), and the
write-config confirm are §2.6.3 dialogs. ADR-0027 metadata-only
boundary unchanged — no secret value ever renders.

### 3.14 `rebuildup.machines tui` (catalog archetype, read-only+probe)

#### 3.14.1 Console

```
 machines — session tui549 · 4                     ⟳
──────────────────────────────────────────────────────────────────────────
  Alpha        local-mac   ✓ healthy
  Bravo        build-box   ▲ unreachable
  Charlie      old-vps     ○ disabled  — skipped
  Delta Lab    gpu-node    never probed
──────────────────────────────────────────────────────────────────────────
 ‹ info ›  ‹ probe ›  ‹ probe all ›  ‹ refresh ›
 ↑↓ select · enter detail · p probe · i info · ? help
```

- Row: name (primary) + health/probe state as ONE badge — `probe
  ok` collapses into `healthy`, a failed probe shows its raw state
  (`unreachable`, …) since degraded health is derived from it, and
  `never probed` stands alone — plus endpoint/target as muted
  secondary (shown when space permits; full target in detail).
  Machine IDs appear in detail only.
- One footer line — no duplicate hint/legend rows. Narrow widths
  keep name+health before any ID.
- `probe`/`probe all` keep cooperative cancel; read-only otherwise.

#### 3.14.2 Detail / info / probe-result / help (canvases)

```
 machine Alpha — local-mac · id m-01
 target ssh alpha · session tui549 · enabled
 probe ✓ ok · server 0.14.2 · protocol 3 · plugins 2
──────────────────────────────────────────────────────────────────────────
 <capability/detail fields>
──────────────────────────────────────────────────────────────────────────
   ‹ probe ›  ‹ info ›          j/k scroll · p probe · esc back
```

### 3.15 `rebuildup.mcp tui` (catalog archetype, read-only diagnostics)

#### 3.15.1 Console

```
 mcp — session tui549 · 12 tools · 3 plugins          kind: all ▾  ⟳
──────────────────────────────────────────────────────────────────────────
 tools · read-only (7)
  pane.list        list panes in session
  agent.status     read agent state
  … 5 more
 tools · mutations (3)
  agent.send       send input to agent         ⚠ capability-gated
  secrets.resolve  resolve a secret ref        ⚠ capability-gated
  pane.close       close a pane                ⚠ supervised
 plugins (2)
  rebuildup.inbox  inbox plugin                ✓ loaded
  rebuildup.git    git plugin                  ✓ loaded
──────────────────────────────────────────────────────────────────────────
 ‹ kind:all ›  ‹ overview ›  ‹ reference ›  ‹ raw ›  ‹ refresh ›
 ↑↓ select · enter detail · k kind · ? help
```

- Groups derive from **real access metadata**: `tools · read-only`,
  `tools · mutations` (supervised), `plugins`. Group headers carry
  the common state; rows show a status badge only for *exceptional*
  availability, never repeating the group's state.
- Row: tool/plugin name (primary, full name whenever it fits — at
  40 cols a lone full name beats truncated repeated columns) +
  short summary muted carrying only per-item distinguishing facts
  (`backs onto …`) — group-common metadata (kind, common status,
  access floor, negotiated level) never repeats down the list.
  Full reference/schema lives in detail. Kind chip cycles the
  filter. One footer line.

#### 3.15.2 Expanded views (canvases)

Item detail, `overview`, contract `reference`, and `raw` JSON are
canvases (` <kind> <title> ` header + body + `n/m` footer); doc-view
chips hide <64 cols. Help = bounded keymap dialog.

### 3.16 `rebuildup.sessions` — CLI-only (decision stands)

`sessions` remains CLI + hoxay GUI only per ADR-0040/session-v1 and
the recorded coverage decision; this program adds no TUI surface.
If a future ticket wants session pickers inside other surfaces
(e.g. an inbox `/session` palette entry), that is a new coverage
decision recorded in `tui-coverage.json` at that time.

## 4. Migration and acceptance

- Implementation tickets implement §3 wireframes per plugin; they do
  not re-derive IA. A deviation requires a written reason in the
  ticket's IA mapping (`tui-surfaces/v2` §7) AND a spec amendment.
- Shared work lands in `crates/tui` first: theme floors on painted
  surfaces (§2.7), cell-measured layout helpers (§2.3), the `meter`
  element (§2.5.1), and any component gaps the wireframes expose —
  extracted only where two plugins evidence the need.
- Per-surface acceptance adds to `tui-surfaces/v2` §11:
  - [ ] rendered output matches the §3 wireframe for the screen's
        canonical state (fixture data explicitly labeled)
  - [ ] **styled-cell fixture assertions**: deterministic checks
        against the rendered cell grid covering text, coordinates,
        foreground/background, attributes, and hit regions — not
        text-only snapshots. Assert absence of duplicate strips,
        echo strips, raw formats in primary positions, clipped
        numeric values, and title starvation with concrete fixtures
  - [ ] width coverage: 40 / 56–60 / 92 / 120 cols for the primary
        screen of each plugin, plus populated and sparse datasets
        and long CJK paths/names where the surface handles them
  - [ ] selected/detail/overlay states covered where the surface
        supports them
  - [ ] no fact is encoded twice; no ID leads a human-facing row;
        one persistent footer; help reachable at all widths
  - [ ] theme floors (§2.7) verified as resolved fg/bg pairs on
        canvas AND selected/raised surfaces, in light AND dark,
        from actual ANSI style cells or real terminal captures —
        never monochrome re-renders
- Independent visual review compares candidate renders against the
  §3 wireframes and the OpenCode reference under comparable
  conditions; the #528/#549 failure list remains the reject floor.
  Implementation agents do not self-issue visual PASS; they return
  evidence links for independent review.
- Evidence updates: `docs/readme-assets/tui-visual-v2/` is
  regenerated with same-input before/after renders (ANSI-style
  preserving), plus real terminal light/dark captures at the
  integration candidate; provenance records final source SHA,
  fixture, dimensions, and renderer.
- Evidence integrity (added after the #549 round-2 review):
  - capture tooling is committed with the corpus and must validate
    each capture before writing pixels — window ownership, child
    liveness/exit status, ready-state anchors, startup-error
    absence, and timeout; abnormal captures (broken runner, early
    exit, wrong state, missing fixture) are rejected by committed
    negative tests
  - style-preserving ANSI renders are bound to a named stable frame
    recorded at capture time; output after the alternate-screen
    exit must never leak into a TUI render
  - every evidence image carries provenance binding it to scenario,
    frame, dimensions, fixture, and source SHA
  - invalidated artifacts are marked superseded, not silently
    replaced or left citeable
- Evidence integrity (added after the #549 round-3 review):
  - ready-state anchors MUST require data-bearing content (fixture
    item names, expected group labels/counts), not only chrome
    (titles, action hints). Populated scenarios MUST reject
    `loading`, `list failed`, `session_unreachable`, and equivalent
    error text; intentional error scenarios are labeled as such
  - capture runners isolate child env (fixture sockets/state) from
    the terminal emulator's own profile dirs — a named-session
    resolution MUST NOT conflict with an ambient socket path
  - real-terminal captures assert the actual PTY cell grid
    (e.g. 120×36 and a documented split geometry such as 48×30),
    not merely the pixel window size; sidecars record cols×rows
  - evidence must not contain leaked terminal control fragments
    (SGR mouse sequences, partial escape sequences, TTY echo);
    capture/replay distinguishes owned-PTY/raw-mode handling from
    renderer bugs — no screenshot filtering
  - narrow-width evidence MUST be regenerated from the same
    semantic fixture/state as the wide capture it is compared
    against; a width-specific code path and a stale capture are
    never conflated
  - populated-state captures are required where a surface's first
    frame is only a chooser/landing (e.g. git-forge PR list/detail,
    projects-scripts list/detail) — driven by the existing
    scenario drivers, not ad-hoc screenshots
  - the evidence manifest binds every index asset to scenario +
    frame + actual cell dimensions + fixture digest + source/payload
    SHA + image digest
- `docs/program/tui-coverage.json` continues to track per-surface
  contract/evidence; this spec does not change placement or safety
  contracts.
- Key hints shown in §3 wireframes express the tier model and
  grouping, not final bindings. The authoritative key set is each
  surface's live keymap (`tui-v1` §6); where a wireframe implies a
  binding change, the implementing ticket updates the keymap, its
  tests, and the `?` help in the same change — hints are generated
  from the keymap, never hardcoded.
