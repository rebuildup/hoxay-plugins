# TUI visual v1 — representative design record (#532)

Status: design record for program #530. Normative visual/interaction
requirements live in `docs/contracts/tui-visual-v1.md` (PR #531); surface
placement/semantics/safety stay with `docs/contracts/tui-surfaces-v2.md`
and `tui-v1.md`. This document fixes the representative task/role
hierarchy, placement, and concrete visual design for the Git main, Git
forge, and Inbox surfaces that #534/#535/#536 implement, plus the shared
semantic theme and component contracts that #533 lands in `crates/tui`.

Skills applied: `design-refinement`, `design-discipline`,
`composition-review` (structure audit of the mockups below),
`system-quality`, `quality-gate`. Vendored skill revisions are pinned in
`skills-lock.json` (design-skills @ `5ca210a1b8`, aude-skills @
`bb839f2fcf`/`bb2e80b902`, writing-skills @ `c631933e57` — verified
current against upstream HEAD on 2026-12-03).

## 1. OpenCode reference evidence

Reference target: OpenCode terminal UI, studied from source, not from
memory. Not a dependency, not a branding source.

- Repository: `anomalyco/opencode`, default branch `dev`, studied at
  commit `88e5f30455441605a1cedc4bc49485154100e54d` (clone of 2026-12-03).
- Docs consulted: `https://opencode.ai/docs/cli/tui`,
  `https://opencode.ai/docs/themes`.
- What was read in source:
  - `packages/tui/src/theme/assets/v2/opencode.json` — the shipped theme
    document: a `base` token tree (`text`, `background`, `border`,
    `scrollbar`, `diff`, `syntax`, `markdown`, `categorical` hues) plus
    per-mode `light`/`dark` hue palettes and contextual surfaces
    (`@dialog`, `@footer`). Tokens resolve through `$hue.<name>.<step>`
    and state keys (`$hovered`, `$focused`, `$selected`, `$disabled`,
    `$pressed`).
  - `packages/tui/src/ui/dialog.tsx` — `DialogLayout` (header / body /
    footer with one blank row between bands and shared side inset),
    `DialogHeader` (title left, `esc` hint right), `DialogFooter` (a
    raised band bleeding to the dialog edge; `secondary` actions left,
    `primary` right; wraps on narrow widths), `DialogButtons`
    (confirm/cancel row where the active button carries the primary
    focused background), `DialogBleed`.
  - `packages/tui/src/ui/dialog-select.tsx` — the shared select/palette
    used by the command palette (`Ctrl+P`), session list, model picker:
    optional search input (either below the title or *in* the title row),
    category headers, rows of `title + muted description + right-aligned
    footer metadata`, a full-row background fill on the active row (new
    designs add a `┃` bar), a distinct `●`/`▪` marker for the *current*
    (non-selected) value, per-option `details` line, reserved detail area
    so the dialog does not resize while moving, footer actions with
    resolved key hints that hide when unbound, mouse hover-move + click
    select, Esc/backdrop close.
  - `packages/tui/src/ui/dialog-confirm.tsx`, `dialog-prompt.tsx` —
    confirm = title + muted message + button row with arrow/tab
    toggling; prompt = textarea with placeholder, busy state, optional
    extra actions.
  - `packages/tui/src/component/dialog-session-list.tsx` — real list IA:
    options grouped into `Pinned` then date categories (`Today`, dates),
    gutter reserved for status/attention markers, footer = project
    directory, two-step inline delete confirmation rendered *in the row*
    with destructive colors, `current` marker separate from selection.
  - `packages/tui/src/component/command-palette.tsx` — palette =
    `DialogSelect` with `searchInTitle`, grouped `Suggested`/command
    categories, `searchFooter` showing `group · key`.

What we take from it (mapped to hoxay constraints):

- **Semantic tokens, not palette copying.** OpenCode's token *structure*
  (text/background/border/diff roles, state keys, raised surfaces,
  contextual `@dialog`) is the reference; hoxay defines its own values in
  `crates/tui` (§3).
- **Selection is a surface, not a glyph.** The active row gets a
  full-width background fill; "current value" is a separate marker.
  This directly answers the #528 "arrow cursor only" failure.
- **Actions live in aligned footer bands**, grouped secondary-left /
  primary-right, with real key hints; row-level repetition is reserved
  for the one or two frequent actions.
- **Dialogs are bounded, content-sized, raised surfaces** with header,
  optional search, body, and a footer band — never a full-screen
  bordered box.
- **Grouped lists use category headers** and per-row muted metadata,
  matching how users already read grouped inventories.

What we explicitly do not take: OpenCode's agent/session product
concepts, branding, OpenTUI/SolidJS renderer, its keymap, its theme file
format, or its exact color values.

## 2. Task/role hierarchy (meaning before layout)

Design-discipline reconstruction: the surfaces are re-ordered by what
the user is trying to do, not by the internal model (sections list,
chips, pane IDs).

### 2.1 Git main surface (`rebuildup.git tui`)

User tasks, in priority order:

1. **What changed, and what do I commit?** — changed files grouped by
   state (conflicted / staged / unstaged / untracked), human-readable
   paths, per-file state tag, diff stats where cheap, one frequent
   action (view diff) plus selection-scoped stage/unstage.
2. **What did I do / what is about to land?** — commit subject/body
   entry that is actually editable, amend toggle, commit action.
3. **What does this diff look like?** — pager with file path, scope,
   hunk headers, line numbers, +/- lines; raw `diff --git`/`index`
   headers demoted to a detail/raw view.
4. **Where does this branch stand?** — branch/ahead/behind in the state
   strip; history, compare, sync as secondary sections.

Role hierarchy per row: **path (primary) → state tag + diffstat →
muted metadata → actions**. Internal IDs (sha abbreviations beyond the
short sha, remote names) move to muted metadata or detail.

### 2.2 Git forge surface (`rebuildup.git forge tui`)

User tasks: scan open PRs → pick one → read state/checks → act.

1. **PR list**: title first, repo/number + author muted right, status
   and checks as compact badges, next-action hint.
2. **PR detail**: title/status/checks/next action header, then body,
   then metadata; actions as buttons/hints, not chip walls.

### 2.3 Inbox surface (`rebuildup.inbox tui`)

User tasks: **what needs me right now** → organize the pane → verify.

1. **Grouped inventory**: items grouped by real state — attention /
   working / inbox(unorganized) / organized — within the selected scope
   tab. Attention is never hidden by organize state (invariant).
2. **Row = work item**: agent/pane title (fallback: honest pane id) as
   primary text, agent status + workspace/cwd muted, organize/pin/link
   badges as compact glyph+label chips on the right.
3. **Operations**: frequent ops (settle / snooze / restore / detail)
   discoverable as aligned footer hints for the selected row; the rest
   in the `a` context menu. Confirmations stay semantic, unchanged.

### 2.4 Placement (unchanged from tui-surfaces/v2)

- `split` auxiliary panel is the design target at 40–80 cols; `tab` at
  92–120+ cols. Surfaces never require herdr state they cannot verify;
  honest empty/error states are part of the design (§6).

## 3. Semantic theme (`crates/tui::theme`, ticket #533)

One `Theme` value per surface render, resolved once per frame from
terminal capabilities. Roles, not colors:

| Role | Use |
| --- | --- |
| `canvas` | terminal default background (we do not paint it) |
| `surface` | auxiliary panel background tint (subtle, optional) |
| `raised` / `raised_high` | menus, palettes, dialogs, footer bands |
| `selected` | full-row selection background (list rows, menu rows) |
| `current` | marker for the current (non-selected) value |
| `primary` | primary action accent (commit, confirm) |
| `foreground` / `muted` / `disabled` | text hierarchy; disabled always paired with a discoverable reason |
| `success` / `warning` / `error` / `info` | status; never color-only (glyph/label always present) |
| `diff_add` / `diff_del` | diff line foregrounds + subtle row backgrounds |
| `border` | only where a boundary is semantically required |

- `Theme::dark()` / `Theme::light()` ship coherent defaults; values are
  hoxay's own (OpenCode structure, not palette).
- `Theme::for_terminal()` degrades: `NO_COLOR` / `TERM=dumb` →
  attributes-only theme (bold/dim/reverse carry the same roles);
  limited color (8/16) → nearest ANSI role. Light/dark follows
  `COLORFGBG`/terminal report where available, else dark.
- Status is never color-only: every colored role has a text/glyph
  carrier already required by the domain model (tags, badges, labels).

## 4. Shared components (`crates/tui`, ticket #533)

Components own *behavior and state rendering*, not screen composition.
All keep cell-accurate `HitMap` regions and keyboard equivalents
(tui-surfaces/v2 §5).

### 4.1 `Button` / action affordance

Replaces `action_chip`'s `[ Label ]`. Variants: `primary`, `secondary`,
`disabled` (reason surfaced via detail/status, discoverable), `focused`.
Rendering: padded label (` Label `) — primary uses the `primary` role
(filled or accented per theme), secondary uses `muted`→`foreground` on
focus, disabled uses `disabled` + dim. Hit region = exact label cells.

### 4.2 `Menu` / command palette (`MenuModel` evolution)

Overlay surface (`raised` background, bounded width ~ min(60, body-4)),
optional title + filter `Field`, grouped options with category headers
(bold `muted`→`foreground`), rows = `title` + muted `description`/
right-aligned `footer` metadata. Active row = `selected` background
full-width + `▌` marker; disabled rows dimmed with `— reason`.
`current` value (e.g. active scope) gets the `current` marker, distinct
from selection. Esc/outside-close semantics stay with the caller's
overlay stack (unchanged contract).

### 4.3 `Dialog`

Centered bounded rect (width tiers ~ 50/70/88 cols clamped to body−2),
`raised` background, header = title left + `esc` right-aligned muted,
optional muted description line, body, footer = `raised_high` band with
secondary actions left / primary right and aligned `key label` hints.
Confirm variant = `DialogButtons` row: padded labels, active button
highlighted, ←/→/Tab/Enter semantics preserved from current confirm
flows. Prompt variant = `Field` (multiline where required) + actions.

### 4.4 `Field` (evolves `FieldState`)

Renders `label: value▏` with visible cursor, placeholder in `muted`,
error state in `error` role. Focus is a caller-owned concept; the
component renders focused/unfocused distinctly (formfield role).

### 4.5 `ListRow` / selection model

Row anatomy: `[marker col 2] [primary text] [muted meta right]`.
Selected row = `selected` background across full width; the `▸ ` arrow
is removed as the *sole* indicator (a `▌`/`❯` marker may remain as a
redundant cue). `current` marker (`●`) is independent of selection.
Group headers are non-selectable bold/muted lines.

## 5. Representative screen designs

ASCII mockups show structure and roles; colors come from §3. `▌` marks
the selected-row surface edge in text form; in the real render the whole
row width carries `selected`.

### 5.1 Git main — changes section, 92 cols (tab)

```
 myrepo  ⎇ main ↑2 ↓1        +3 ~1 ?12 !1              ⟳
 changes  commit  history  compare  sync     filter: fix auth▏
───────────────────────────────────────────────────────────────────────────────
 staged (2)                                                     unstage all
  M  src/auth/session.ts                    +12 −3        diff
  A  src/auth/token.rs                      +88 −0        diff
 unstaged (5)                                                    stage all
  M  src/ui/dialog.tsx                       +4 −4        diff
  M  src/ui/theme.ts                        +31 −9        diff
  ?  src/auth/oauth.rs                                    diff
  … 3 more
───────────────────────────────────────────────────────────────────────────────
 ↑↓ select · enter diff · s stage · u unstage · c commit · a actions · ? help
```

- Row = `state tag` (colored + letter, never color-only) + path +
  muted diffstat + right-aligned `diff` affordance (the one frequent
  action). Stage/unstage stay keyboard-first (`s`/`u`/`S`/`U`) and in the
  `a` menu; per-row chip repetition is removed.
- Group headers carry the bulk action as a `Button`-style affordance
  (`stage all`), not a chip.
- The `▸`-only cursor is replaced by the selected-row fill; hover/click
  on a row selects it (existing hit regions preserved).
- The duplicated status rows collapse: branch/counts live in row 0,
  busy/notice in the same band; the old 3-line header becomes 1 state
  line + 1 tab/filter line.

### 5.2 Git main — changes section, 48 cols (split)

```
 myrepo ⎇ main ↑2 ↓1  +3 ~1 ?12
 changes commit hist sync     filter:▏
────────────────────────────────────────
 staged (2)              unstage all
  M src/auth/session.ts
  A src/auth/token.rs
 unstaged (5)            stage all
  M src/ui/dialog.tsx
  M src/ui/theme.ts
  ? src/auth/oauth.rs
  … 3 more
────────────────────────────────────────
 ↑↓ · enter diff · s/u · c · a · ?
```

Essential state and operations survive; diffstat/meta drop first,
then per-row `diff` text (Enter still diffs). No clipped controls —
hints truncate as a group, never mid-label.

### 5.3 Git commit section (tab, wide)

```
 commit
 3 files staged · +131 −12
 subject  Fix session refresh race▏
 body     (empty — `B` to edit)
 [x] amend last commit
───────────────────────────────────────────────
   amend    [ Commit ]  ⏎
 ↑↓ fields · i subject · B body · c commit · esc back
```

Subject/body are real `Field`s with visible cursor; amend is a toggle
button; `Commit` is the single `primary` button with its key hint in the
footer band. Disabled commit (nothing staged) shows the reason in the
status line, matching current semantics.

### 5.4 Git diff pager (tab)

```
 diff — src/auth/session.ts          scope: staged ▾
──────────────────────────────────────────────────────────
  18   const token = await refresh()        context
  19                                    
  20 -  return oldSession(token)            removed
  21 +  return session.refresh(token)       added
  22 +  await audit.log("refresh")          added
  23                                    
──────────────────────────────────────────────────────────
 ←/→ scope · n/p file · b back · / find
```

Line numbers in a muted gutter, `+`/`-` rows carry diff roles plus a
subtle row background, hunk `@@` headers muted, context plain.
`diff --git`/`index`/`---`/`+++` raw headers are not repeated per file —
they live in a `raw` scope/detail toggle for the rare need.

### 5.5 Git forge — PR list (tab)

```
 forge · github.com/acme/widgets          filter: auth▏
──────────────────────────────────────────────────────────
 open (4)
  #128  Retry session refresh on 401      checks ✓  mergeable
  #121  Add oauth device flow             checks …  draft
  #119  Bump ratatui                      checks ✓  conflicts
 merged (12)
  #115  Inbox settle snooze restore       merged 2d
──────────────────────────────────────────────────────────
 ↑↓ select · enter detail · r refresh · n new · ? help
```

Row = PR title (primary) + `#n` + muted repo/author right; status and
checks are glyph+label badges (`✓`/`…`/`✗`, never color-only). Group
headers `open`/`merged`/`closed` replace the current flat list.

### 5.6 Git forge — PR detail

```
 #128  Retry session refresh on 401        open · checks ✓
 acme/widgets · by @dev · updated 2h
──────────────────────────────────────────────────────────
 Adds bounded retry with jittered backoff… (body excerpt, 6 lines)
──────────────────────────────────────────────────────────
 files changed 4 · +212 −38        commits 3
──────────────────────────────────────────────────────────
   [ Merge ]  [ Comment ]  [ Close ]        secondary: refresh · files
```

Actions are `Button`s in a footer band (primary right-aligned group,
secondary left), each with its key hint; destructive actions keep their
existing confirm semantics.

### 5.7 Inbox — scope `inbox`, 72 cols (split)

```
 inbox — rc298t            2/14          ⟳
 inbox  all  hidden  attention  log    filter:▏
──────────────────────────────────────────────────────────
 attention (1)
 !  Fix flaky retry test         devin · working   ⚠ blocked
 working (3)
    Implement TUI theme          claude · idle     ● current
    Review PR #531               codex · working
 inbox (2)
    ▌ Migrate git surface        devin · idle      settle snooze
 organized (8)
    Settled pane w1:p3           — settled 2h
──────────────────────────────────────────────────────────
 ↑↓ select · enter detail · s settle · n snooze · r restore · a actions
```

- Groups derive only from real fields (`attention`, `agent_status`,
  `organize`/`in_inbox`); empty groups are omitted, never faked.
- Row = title-or-pane-id (primary, honest fallback) + agent/status +
  workspace/cwd muted + right-side badges (`!` attention, pin, organize
  kind, snooze-until, link count) as glyph+label.
- Selected row gets the full-width `selected` fill; the two-step
  destructive confirms (settle etc.) keep their existing semantic
  confirm dialogs — now rendered as §4.3 dialogs.
- At ≥92 cols the selected item's detail docks as a context pane
  (title/status/organize/links/cwd), reusing `shell::context_layout`.

### 5.8 Inbox — 44 cols (narrow split)

```
 inbox rc298t  2/14
 inbox all hid attn log  filter:▏
────────────────────────────
 ! Fix flaky test   blocked
   ▌ Migrate git    idle
   Review PR #531   work
────────────────────────────
 ↑↓ · enter · s/n/r · a · ?
```

Badges compress to glyphs with the label moved to detail/status; group
headers keep short forms (`attn`). Nothing clips mid-label.

## 6. Honest states (all surfaces)

- **Empty**: one muted line stating what is absent + the next valid
  action (e.g. `inbox is clear — nothing needs attention`), not a
  bordered void.
- **Loading**: `loading…` in place, never a fake populated frame.
- **Error**: `✗ <sanitized message>` in `error` role + retry hint;
  resolve/target errors keep their dedicated strip treatment.
- **Stale/disconnected**: explicit stale notice; never reported as
  success (invariant).

## 7. Width-mode rules

| Width | Mode | Rule |
| --- | --- | --- |
| <56 cols | narrow split | single column; metadata/badges compress before labels; hints truncate as a group |
| 56–91 | split | full row anatomy; per-row affordances limited to the frequent action |
| ≥92 | tab / docked | domain content uses the width: diff line numbers, forge detail columns, inbox docked detail pane; never stretch a row or pad with invented data |

Resize reflows per frame; hit regions are recomputed every render, so
no stale clickable cells survive a resize.

## 8. Sessions decision (recorded per #530)

`sessions` remains **CLI-only**: ADR-0040/session-v1 and
`docs/program/tui-coverage.json` already record the explicit decision
that logical-session management ships CLI + hoxay GUI surfaces, not a
plugin TUI. No interactive surface is added by this program. If a future
ticket wants session picker/dialog UX inside other surfaces (e.g. a
`/session` palette entry), that is a separate coverage decision recorded
against `tui-coverage.json` at that time — not silently introduced here.

## 9. Boundary with later tickets

- #533 lands `theme` + the §4 components in `crates/tui` with unit tests;
  plugin render code is untouched there.
- #534/#535/#536 apply §5 to git main, forge, inbox respectively and
  produce the PTY/pyte evidence (40/60/80/120 cols, selection, palette,
  editing, outcomes, errors) via the existing `spikes/*-tui/drive.py`
  harnesses.
- #537–#548 migrate remaining surfaces onto the same theme/components
  with their own task IA; #549 closes with independent visual review,
  README assets, coverage/manifest reconciliation, and perf checks.
- Old rendering (`action_chip` `[ label ]`, `▸`-only selection,
  `MenuModel::render_lines` visuals) is removed as consumers migrate;
  nothing superseded remains at program end (#549 verifies).
