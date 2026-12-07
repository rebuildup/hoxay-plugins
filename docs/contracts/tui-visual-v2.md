# Contract: `herdr-plugins.tui-visual/v2`

Version: v2 (normative for all interactive plugin TUI surfaces;
**supersedes `herdr-plugins.tui-visual/v1`** — v1 remains as the
historical record of the first migration and its OpenCode study)

Status: canonical design specification. This document is the Git
source of truth for TUI information architecture, visual hierarchy,
and the operation model. It complements, and does not replace:

- `docs/contracts/tui-surfaces/v2.md` — placement, element vocabulary,
  safety, keyboard/pointer parity, width modes (still authoritative)
- `docs/contracts/tui-v1.md` — entrypoints, identity passing, state
  ownership, safety checklist (still authoritative)
- `docs/contracts/tui-visual-v1.md` — superseded; kept for history

Program context: #530 (TUI program), #549 (convergence/review).
OpenCode study record: `docs/research/tui-visual-v1-532.md` §1
(source study at `anomalyco/opencode` commit `88e5f304`, docs
re-verified 2026-12-05, real-pixel reference capture
`docs/research/tui-visual-v1-549/real-pixels/opencode-main-clean.png`,
OpenCode 2.4.4).

## 0. Why v2

v1 specified *roles and components* but left screen composition to
each ticket. The result was fifteen surfaces that share a skeleton —
context strip, tab row, chip buttons, summary row, `▌` list, footer
hints — while differing only in strings. That is exactly the
"same skeleton, different strings" outcome `tui-surfaces/v2` §7
prohibits, and it produced the review findings that #549 could not
close with local fixes: rows that lead with IDs, actions divorced
from their objects, redundant state encoding, and theme residuals
that each plugin patched differently.

v2 changes three things:

1. **A canonical console grammar** (§2) — the four-band anatomy,
   row anatomy, badge vocabulary, and the four-tier action model are
   normative, not exemplary.
2. **Per-screen finished designs** (§3) — every screen of every
   plugin is specified to wireframe level. Implementation tickets
   implement these designs; they do not re-derive them. Deviations
   require a recorded reason in the ticket's IA mapping.
3. **Theme contrast floors** (§2.6) — semantic roles carry minimum
   legibility requirements in both light and dark themes, closing the
   per-plugin `legible_theme` patch class of fixes.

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

Explicitly not adopted: OpenCode branding, agent/session product
concepts, OpenTUI/SolidJS renderer, its keymap (herdr key
reservations stand), its theme file format, its exact colors.

## 2. Shared design system — the console grammar

Every interactive surface is a composition of the bands and elements
below inside whatever rectangle herdr assigns (tab or split). There
is no mandated pixel layout; the *information order and element
roles* are normative.

### 2.1 Console anatomy (four bands)

```
row 0   context strip   — identity · key counts · notices · surface actions
row 1   scope strip     — section/scope tabs (or filter field when no tabs)
row 2…n body            — grouped rows / canvas content / form fields
last   status strip     — contextual key hints · scroll position · mode
```

- **Context strip** answers "where am I and what is the state":
  plugin name + target (repo/project/session/pane), primary counts,
  active notices (stale/error/disabled reason). Surface-level actions
  (refresh, capture, new…) render right-aligned as composed buttons;
  they shed right-to-left by declared priority at narrow widths.
- **Scope strip** answers "which slice am I looking at": mutually
  exclusive tabs/sections derived from real state, plus the inline
  filter field where the surface has one. The active tab uses
  `foreground`+bold; inactive `muted`; a tab is never both "active"
  and merely "selected".
- **Body** is the work area. List bodies use §2.3 rows; reading
  bodies (diffs, logs, details, results) use the chromeless canvas
  (§2.5.4); form bodies use §2.5.3 fields.
- **Status strip** is one line, contextual: it shows the key hints
  valid *right now* (selection-dependent where relevant), the
  `n/total` position when the body scrolls, and transient notices.
  It never repeats static legends and never duplicates a hint
  already shown in a dialog footer.

Console surfaces MUST materialize all four bands in this order. A
console with no tabs still uses the scope strip for its active scope,
filter field, or honest result scope (for example `all · 8 items`);
the band never disappears merely because there is only one scope.
Bands compress by width/height (§2.7), but their *order and ownership*
never change. Reading canvases and modal dialogs are not consoles:
they use the specialized anatomy in §2.5.3/§2.5.4 while keeping the
same element rules.

### 2.2 Information hierarchy (normative ordering)

Every row and every screen answers, in this priority order:

1. **What is it** — the human label (title, name, path, subject).
   Internal IDs (pane ids, artifact hashes, checkpoint ids, session
   uuids, socket paths) NEVER lead a row; they appear as muted
   metadata, in detail views, or as an honest fallback label.
2. **What state is it in** — badges/tags from the real state
   vocabulary (§2.4), glyph+label, never color-only.
3. **What can I do** — the tier-1 action hints on the row or the
   contextual status-strip hints; secondary actions in the menu.

A screen MUST NOT encode the same fact twice (e.g. a state badge and
an identical muted word, or a group header count and a repeated
per-row count). If two representations disagree, one is removed.

### 2.3 Row anatomy

```
[marker] [primary text]                    [badge] [badge] [action?]
         [muted metadata, right-aligned or trailing]
```

- **Marker column** (2 cells): `▌` on the selected row (with the
  `selected` full-row surface), `●`/`!`/`⚠` etc. for the `current`
  value or attention flags. Markers are redundant cues; the surface
  fill and badges carry the meaning.
- **Primary text**: the human label, foreground role. It clips with
  an ellipsis before any badge/action zone is touched.
- **Badges**: compact `glyph+label` or short-label chips on the
  right, ordered by semantic priority (attention/health first,
  counts last). They shed right-to-left at narrow widths; the title
  clips only after badges that fit are placed.
- **Trailing action**: at most ONE composed button per row, reserved
  for the single most frequent operation on that row type (e.g.
  `diff` on a changed file, `open` on a record). Its hit region is
  the painted cells. All other row operations live in the row menu.
- **Muted metadata**: agent/status/project/age/counters — one muted
  span, never repeated as badges.

Group headers are non-selectable bold/muted lines with a real count:
`open (4)`, `staged (2)`. Empty groups are omitted, never faked.

### 2.4 Badge and state vocabulary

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
| time/age | `2h`/`3d`, `muted` role |

Plugins MAY add domain badges (e.g. `pinned`, `snoozed`, `linked`,
`OPT-IN`) using the same glyph+label rule; plugin-organize states
must remain visually distinct from agent/execution states (invariant
from `tui-surfaces/v2` §3.1).

### 2.5 Element contracts

#### 2.5.1 Button / action affordance

Composed surface (` Label ` padded), variants `primary` (accent,
reserved for the surface's main mutation — commit, run, confirm),
`secondary`, `disabled` (reason discoverable via status/detail),
`focused`. Never rendered as literal `[ label ]`. Every button has a
keyboard equivalent shown as `key label` in the nearest hint band.

#### 2.5.2 Field

`label: value▏` with visible cursor, `muted` placeholder when empty,
`error` role on invalid. Focused/unfocused render distinctly. While
focused it owns its documented keys; Esc restores the pre-edit value.

#### 2.5.3 Menu / palette / dialog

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
- Select lists inside dialogs keep the §2.3 row anatomy plus the
  optional inline detail column at ≥60 cols.

#### 2.5.4 Canvas (reading surface)

Chromeless full-body surface for diffs, logs, details, results:
` <kind> <title> ` header line, content, muted footer
`<hints> · <n/total>`. No border box floating over the console; the
canvas replaces the body while on top and hit regions are cleared so
nothing falls through.

### 2.6 Theme roles v2 and contrast floors

Roles (resolved once per frame via `Theme::for_terminal()`):

`canvas` (terminal default, unpainted), `surface`, `raised`,
`raised_high`, `selected`, `current`, `primary`, `foreground`,
`muted`, `disabled`, `success`, `warning`, `error`, `info`,
`diff_add`, `diff_del`, `border`, `link` (OSC-8 validated URLs only).

Normative floors, both light and dark themes, on `canvas`:

- `foreground` ≥ 7:1 (primary reading text)
- `muted` ≥ 4.5:1 (labels, metadata, hints — hints are operable
  information, not decoration)
- `disabled` ≥ 3:1 AND always paired with a discoverable reason;
  disabled is a state, not an invitation to be unreadable
- `selected` surface must contrast with both `foreground` and
  `muted` rows by a clearly visible boundary (not a subtle tint)
- status roles (`success/warning/error/info`) ≥ 3:1 plus mandatory
  glyph carrier

`NO_COLOR`/`TERM=dumb` degrade to attribute-only (bold/dim/reverse
carry the same roles); limited color maps to nearest ANSI role.
Light/dark follows terminal report. These floors are why per-plugin
`legible_theme`-style patches are prohibited: fix the shared theme,
not the call site.

### 2.7 Width modes (normative collapse order)

| width | mode | rules |
| --- | --- | --- |
| ≥92 | wide | full row anatomy; domain content uses width (diff line numbers, two-column detail, meters); never stretch or pad |
| 56–91 | standard | single-column body; badges shed by priority; detail columns may drop |
| 40–55 | narrow | context strip keeps identity+counts only; scope tabs abbreviate to short labels; the trailing row affordance and secondary header buttons drop first; ONE footer hint line, group-truncated |
| <40 | minimal | primary list/state + direct actions only; explicit resize hint if honesty is impossible |

Height <24 rows = minimal: critical state + top actions + resize
hint. Height is re-read every frame; hit regions recompute every
render.

### 2.8 Operation model (normative tiers)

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
keyboard-only operations are defects. The status strip advertises
tiers 0–1 for the current selection; `?` generates help from the
live keymap.

### 2.9 Honest states (templates)

- **Empty**: ` <what is absent> — <next valid action> ` in `muted`,
  e.g. `inbox is clear — nothing needs attention`.
- **Loading**: `loading…` in place; never a fake populated frame.
- **Error**: `✗ <sanitized message>` in `error` + retry hint.
- **Stale/disconnected/unsupported**: explicit notice with reason and
  CLI fallback; never reported as success.

## 3. Per-surface finished designs

Wireframes show the ≥92-col (or canonical split ~72-col where noted)
finished form. `▌` = selected row surface, `●` = current marker,
`!`/`⚠`/`✗`/`✓`/`…` = §2.4 badges. Annotations in *italics* are not
rendered. `‹ label ›` in a wireframe denotes a composed painted
button/control boundary; the angle brackets are notation, not literal
terminal text. Checkbox notation such as `[x]` is literal. Console
wireframes show all four bands; subsection wireframes for a tabbed
console depict the active section's body inside that console's
invariant frame unless they explicitly include the frame. Screens
marked **canvas** use §2.5.4.

### 3.1 `rebuildup.git tui` — repo console (workflow archetype)

Tasks: what changed → stage/commit → inspect diff → branch standing.

#### 3.1.1 `changes` section (default)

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

- Groups: `conflicted` → `staged` → `unstaged` → `untracked`, real
  counts, omitted when empty. Bulk action is a composed secondary
  button in the group header row (`stage all`/`unstage all`).
- Row: 2-cell state tag (`M`/`A`/`?`/`D`, colored + letter) + path +
  muted diffstat + trailing `diff` button. No per-row state words —
  the group header carries the state.
- `a` menu: stage/unstage/discard-view, open-in-editor, copy path.
- Narrow (44): groups keep short headers, diffstat drops, `diff`
  button drops (Enter still diffs), hints truncate at `·`.

#### 3.1.2 `commit` section

```
 commit — 3 files staged · +131 −12
 subject  Fix session refresh race▏
 body     ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
 [x] amend last commit
──────────────────────────────────────────────────────────────────────────
   amend                       ‹ Commit ›  ⏎
 ↑↓ fields · i subject · B body · c commit · a actions · esc changes
```

- Subject/body are real fields with visible cursor; body shows a
  one-line preview that expands on focus (`B`).
- `Commit` is the single `primary` button; disabled (nothing staged)
  shows the reason in the status strip.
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
  last fetch  2026-12-05 14:02 · remote reachable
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
not in a dialog. Remaining dialogs follow §2.5.3: branch-name prompt,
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
  mergeable/conflicts/draft) + muted author/age. Groups by real
  state with counts; `s` cycles the state filter.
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
  plus `log` (transition log, read-only).
- Row: title-or-pane-id (honest fallback, `muted` when it IS the
  pane id) + `agent · status` + project label (cwd basename) muted +
  right badges (`!` attention, pin, organize kind, snooze-until,
  link count). Actionable unorganized rows show at most one trailing
  reference action (`settle`); snooze stays the tier-0 `n` key and
  everything else lives in `a`.
- `a` menu (palette): restore, pin/unpin, archive/unarchive,
  snooze presets, link/unlink, order, watch, transitions — grouped,
  disabled rows show reasons.
- Narrow (44): badges → glyphs only, project drops, group headers
  abbreviate (`attn`), the trailing affordance drops (keys remain).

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
  Actions stay reachable from the canvas footer.

#### 3.3.3 Dialogs

Settle/snooze/archive confirms = §2.5.3 dialog (target line = item
label, consequence muted, `Cancel`/`Settle` buttons). Snooze preset
= select dialog with preset rows + custom option. Filter = inline
field on the scope strip (`/` also focuses it). Help = keymap dialog.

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
- Row: name (primary) + title muted + `N repos` + badges right.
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

- Row: name (primary) + command muted + source tag + last-run
  status badge. `x` opens the run confirm (§2.5.3); `R` the runs
  console.

#### 3.4.5 Run detail / logs (canvas)

```
 run 8f3a — check · hoxay-plugins
 status  ✓ ok · 42s · 2026-12-05 14:02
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
 checkpoints — /Users/…/hoxay-plugins       ⟳
──────────────────────────────────────────────────────────────────────────
 repo: hoxay-plugins▏   group: all ▾   ‹ limit 50 ›        filter:▏
──────────────────────────────────────────────────────────────────────────
  nightly pair · grp-mx7z          2 repos · saved 1d      group
  pre-refactor        ck-9f2       main · a1b2c3d · 2h
  wip experiments     ck-77aa      feat/x · d4e5f6g · 5h   ⚠ dirty
  auto · every 30m    ck-31bb      main · 8h
  … 46 more
──────────────────────────────────────────────────────────────────────────
 ‹ capture ›  ‹ save group ›  ‹ groups ›  ‹ maint ›  ‹ drain 3 ›
 ↑↓ select · enter detail · d diff · g groups · ? help
```

- Rows: label (primary) + repo/ref/commit muted + age + badges
  (`group`, `⚠ dirty`, kind tag). Group rows and checkpoint rows
  share the list; `enter` routes to the right detail.
- Inline fields `repo:`/`group:` are real fields; `limit` is a
  select chip. Header buttons shed by priority <56 cols.

#### 3.5.2 Detail / diff / groups / retention (canvases)

```
 checkpoint pre-refactor — ck-9f2
 kind manual · repo hoxay-plugins · ref main · commit a1b2c3d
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
  nightly-sync     every day 02:00   next 2h   last ✓ ok 1d
  pr-poll          every 15m         next 4m   last … running
  deploy-staging   fixed 18:00       next 6h   last ✗ fail 2d  ⚠
  cleanup-tmp      once · disabled   —         never run      draft
──────────────────────────────────────────────────────────────────────────
 ‹ actions ›  ‹ drivers ›  ‹ new ›  ‹ reconcile ›  ‹ refresh ›
 ↑↓ select · enter detail · a actions · n new · R runs · ? help
```

- Row: name (primary) + schedule muted + `next`/`last` status badges.
  `a` menu: enable/disable, run now, update, delete (confirm), view
  runs. `new` opens the create wizard (prompt/select chain).

#### 3.6.2 Task detail / runs / drivers (canvases)

```
 task nightly-sync — aut-3f2
 schedule  cron 0 2 * * * · enabled · driver local-shell
 next run 2026-12-06 02:00 · last run ✓ ok 1d · consecutive fails 0
──────────────────────────────────────────────────────────────────────────
 <definition: command, env names, conditions, recent run summaries>
──────────────────────────────────────────────────────────────────────────
   ‹ run now ›  ‹ runs ›  ‹ edit ›  ‹ disable ›   j/k scroll · esc back
```

- Runs canvas keeps its two-column list+detail anatomy (run rows
  left, selected run output right ≥60 cols; single column narrow).
- Drivers canvas = read-only inventory of schedule drivers.

### 3.7 `rebuildup.conversations tui` (report archetype)

Tasks: which session → what happened → inspect events.

#### 3.7.1 Sessions console

```
 conversations — 5 sessions                     ⟳
──────────────────────────────────────────────────────────────────────────
  ▌ Fix flaky retry test      devin · working   42 events · 2h · api-svc
    Implement TUI theme       claude · idle     118 events · 1d · hoxay
    Review PR #531            codex · done      9 events · 3d · hoxay
    Old migration             pi · missing      ⚠ no transcript
    Scratch notes             opencode · idle   3 events · 5d
──────────────────────────────────────────────────────────────────────────
 ‹ search ›  ‹ index ›  ‹ refresh ›              filter:▏
 ↑↓ select · enter events · / filter · i index · ? help
```

- Row: session label (primary; pane/title fallback muted when it is
  an id) + `agent · status` + `N events · age · project` muted.
  `⚠` marks missing/stale transcript honestly.
- `index` renders disabled with reason when capability-gated.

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

- Read-only. Search prompt and reindex confirm are §2.5.3 dialogs.

### 3.8 `rebuildup.usage tui` (report archetype)

Tasks: which provider/window → how much used → drill into numbers.

#### 3.8.1 Console (quota shown; usage/cost/divergence same grammar)

```
 usage — quota · 5h window            ⟳
──────────────────────────────────────────────────────────────────────────
 claude     5h    ████████░░  78%   resets 3h
 codex      5h    ███░░░░░░░  31%   resets 1h   ⚠ credential_expired
 opencode   —     unsupported on this host          info
──────────────────────────────────────────────────────────────────────────
 provider: all▏   window: 5h ▾        ‹ reload ›  ‹ force ›
 ↑↓ select · enter detail · tab sections · w window · ? help
```

- `meter` element (new, §2.4-adjacent): `█`/`░` bar + percent, always
  with the numeric label — never color-only, never bar-without-number.
- Provider field is a real field; window is a select chip; `force`
  refresh only on refreshable reports, disabled with reason else.
- `usage`/`cost` sections render aligned text tables (same row
  anatomy, no meters unless the metric is a ratio).

#### 3.8.2 Select dialogs & detail

Breakdown/window/dimension pickers = §2.5.3 select dialogs sized to
content. Item detail = canvas (` item <name> ` + `─` rule + JSON-ish
aligned fields + `n/m` footer).

### 3.9 `rebuildup.controls tui` (queue archetype — agents)

Tasks: which agent needs me → act on it → watch output.

#### 3.9.1 Console

```
 controls — session tui549 · 3 agents               ⟳
──────────────────────────────────────────────────────────────────────────
 ▸ w1:p2  claude   working   Fix flaky retry test      api-svc
   w1:p3  codex    blocked   ⚠ permission prompt       hoxay
   w1:p5  pi       idle      —                         scratch
──────────────────────────────────────────────────────────────────────────
 ‹ start ›  ‹ refresh ›                       filter:▏
 ↑↓ select · enter detail · / filter · t start · ? help
```

- Row: pane id badge (identity, not the label) + agent kind + status
  badge + task title muted + project. `start` launches the agent-
  start flow (capability-gated, disabled with reason).
- Selected agent summary line sits between scope strip and list.

#### 3.9.2 Agent detail (canvas)

```
 agent w1:p3 — codex · blocked
 pane w1:p3 · session tui549 · project hoxay
──────────────────────────────────────────────────────────────────────────
 <recent output tail, wrapped>
──────────────────────────────────────────────────────────────────────────
   ‹ send ›  ‹ command ›  ‹ wait ›  ‹ interrupt ›  ‹ read ›  ‹ rename ›
 j/k scroll · esc back · s send · i interrupt · ? help
```

- Footer buttons = the GUI mutation row, gated per capability;
  hidden <72 cols with keys still live in the status strip.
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
  hf-3f2a  session handoff    open      created 2h · src w1:p2 → dst w2:p1
  hf-91bc  plan continuation  merged    1d · auto-merged
  hf-77de  context pack       failed    3d · ⚠ remote unreachable
  hf-12ff  review bundle      settled   5d
──────────────────────────────────────────────────────────────────────────
 ‹ create ›  ‹ filter ›  ‹ refresh ›
 ↑↓ select · enter detail · n create · f filter · ? help
```

- Row: record id badge + kind label (primary) + status badge +
  muted route/age. Status filter is a scope control.

#### 3.10.2 Detail / scroll (canvases)

```
 handoff hf-3f2a — session handoff        ● open
 status open · strategy merge-back · created 2h · src w1:p2 → dst w2:p1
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
  summarize-diff    git diff → summary        cheap
  commit-message    staged diff → message     cheap
  pr-description    branch → pr body          OPT-IN (expensive)
  rename-session    title → better title      cheap
  … 2 more
──────────────────────────────────────────────────────────────────────────
 ‹ generate ›  ‹ refresh ›                       filter:▏
 ↑↓ select · enter preview · g generate · ? help
```

- Row: task name (primary) + description muted + cost badge
  (`OPT-IN (expensive)`, `disabled`+reason). Capability-missing
  shows the warning banner instead of the console.
- `g`/`enter` opens the generate flow: provider select dialog →
  prompt dialogs for overrides → opt-in/final confirms (§2.5.3).

#### 3.11.2 Result (canvas)

```
 result — commit-message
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
  report-page     html   10 B   refs:2
  gone-file       bin    4 KB   ✗ missing
  api-spec        yaml   2 KB   ! stale   refs:1
  logo.svg        svg    1 KB
  … 3 more
──────────────────────────────────────────────────────────────────────────
 ‹ register ›  ‹ gc ›  ‹ verify ›  ‹ search ›  ‹ refresh ›
 ↑↓ select · enter detail · / search · ? help
```

- Row: title (primary; full id only when untitled, as muted suffix)
  + `kind · size` muted + right badges (`refs:n`, `! stale`,
  `✗ missing`, `warn:n`). Health badges shed before the title clips.
- Mutation chips capability-gated via `mutation_allowed`.

#### 3.12.2 Detail / result canvases

```
 artifact art-9f2a — report-page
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
 config /tmp/…/config.json · ⚠ 2 invalid bindings
  stripe-key      STRIPE_KEY → op://prod/stripe    ✓
  db-pass         DB_PASS    → op://prod/db        ? env (unresolved)
  bad-ref         LEGACY     → op://…              ✗ invalid ref
  herdr-env       HERDR_X    → env:HERDR_X         ✗ reserved
  … 4 more
──────────────────────────────────────────────────────────────────────────
 ‹ resolve ›  ‹ run ›  ‹ inject ›  ‹ capability ›  ‹ init ›  ‹ refresh ›
 ↑↓ select · enter detail · / filter · w init · ? help
```

- Row: name (primary) + `ENV → ref` muted + validity badge
  (`✓`/`?`/`✗` + reason). Invalid bindings are never hidden.
- `run` keeps the terminal hand-off semantics; `inject` opens the
  surface/direction pickers; all behind capability gates with
  disabled reasons.

#### 3.13.2 Detail / flow canvases & dialogs

Binding detail, resolve/inject/capability results, help = canvases
(` <kind> <title> ` header + `─` rule + body + `n/m` footer).
Prompts (cwd etc.), selects (bindings/surfaces/directions), and the
write-config confirm are §2.5.3 dialogs. ADR-0027 metadata-only
boundary unchanged — no secret value ever renders.

### 3.14 `rebuildup.machines tui` (catalog archetype, read-only+probe)

#### 3.14.1 Console

```
 machines — session tui549 · 4                     ⟳
──────────────────────────────────────────────────────────────────────────
  Alpha        local-mac   → ssh alpha    enabled   probe ✓ ok 2h
  Bravo        build-box   → ssh bravo    enabled   probe ✗ unreachable
  Charlie      old-vps     → ssh charlie  disabled  probe — skipped
  Delta Lab    gpu-node    → ssh delta    enabled   never probed
──────────────────────────────────────────────────────────────────────────
 ‹ info ›  ‹ probe ›  ‹ probe all ›  ‹ refresh ›
 ↑↓ select · enter detail · p probe · i info · ? help
```

- Row: label (primary) + `id → target` muted + enabled/disabled tag +
  probe-state badge (from cached state, honestly `never probed`).
- `probe`/`probe all` keep cooperative cancel; read-only otherwise.

#### 3.14.2 Detail / info / probe-result / help (canvases)

```
 machine Alpha — local-mac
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
  tool  pane.list        list panes in session       ✓ available
  tool  agent.send       send input to agent         ✓ available
  tool  secrets.resolve  resolve a secret ref        ⚠ capability-gated
  plugin rebuildup.inbox inbox plugin                ✓ loaded
  plugin rebuildup.git   git plugin                  ✓ loaded
  … 8 more
──────────────────────────────────────────────────────────────────────────
 ‹ kind:all ›  ‹ overview ›  ‹ reference ›  ‹ raw ›  ‹ refresh ›
 ↑↓ select · enter detail · k kind · ? help
```

- Row: `tool|plugin` kind tag muted + name (primary) + summary muted
  + right status badge. `kind` chip cycles the filter.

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
- Shared work lands in `crates/tui` first: theme floors (§2.6), the
  `meter` element, and any component gaps the wireframes expose —
  extracted only where two plugins evidence the need.
- Per-surface acceptance adds to `tui-surfaces/v2` §11:
  - [ ] rendered output matches the §3 wireframe for the screen's
        canonical state (fixture data explicitly labeled)
  - [ ] no fact is encoded twice; no ID leads a human-facing row
  - [ ] theme floors verified in light AND dark captures
  - [ ] collapse order verified at 40/56/92 cols for the primary
        screen of each plugin
- Independent visual review compares candidate renders against the
  §3 wireframes and the OpenCode reference under comparable
  conditions; the #528/#549 failure list remains the reject floor.
- `docs/program/tui-coverage.json` continues to track per-surface
  contract/evidence; this spec does not change placement or safety
  contracts.
- Key hints shown in §3 wireframes express the tier model and
  grouping, not final bindings. The authoritative key set is each
  surface's live keymap (`tui-v1` §6); where a wireframe implies a
  binding change, the implementing ticket updates the keymap, its
  tests, and the `?` help in the same change — hints are generated
  from the keymap, never hardcoded.
