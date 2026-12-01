# Inbox TUI v2 — IA mapping (#431, `tui-surfaces/v2` reference implementation)

Status: implemented; evidence below. Contract:
`docs/contracts/tui-surfaces-v2.md` (ADR-0039). Sibling reference:
`docs/research/git-tui-v2-430.md` (#430). GUI counterpart: hoxay inbox /
organize surface (settle/snooze/restore/pin/archive/link cards).

## 1. GUI counterpart and placement

The GUI inbox is the herdr sidebar's organize view: panes are
grouped onto **shelves** in `WorkspaceSidebar`, each `AgentRow` carries
organize state badges and a context menu (settle / snooze / restore /
pin / archive), with a search field above the list. The TUI mirrors
that model as scope tabs + per-row action chips + menus.

Placement decision mirrors Git: the inbox is a session-level auxiliary
surface.

- **`split` (primary target)** — auxiliary panel beside agent panes,
  `focus=false` on open; narrow widths (40–80 cols) are the design
  target.
- **`tab` (kept)** — full workspace-scale use unchanged.

## 2. Element mapping (GUI → TUI)

| GUI element | TUI element (v2 §3.1) |
| --- | --- |
| Scope grouping (inbox / all / hidden / attention) | **section tab strip** — `inbox all hidden attention log`; `1`–`5`, `Tab`/`Shift-Tab`, `f` cycle, click hits; current section highlighted |
| Session/count/status header | **state strip** — ` inbox — <session> · n/m` + `[⟳]` refresh chip (clickable) + generated-at/organized/attention line |
| `/` search field | **field** — inline editable `filter:` on the tab strip; `/` focuses, typing filters live, `Enter`/`Esc` unfocuses, click focuses |
| AgentRow context-menu organize actions (settle/snooze/restore/pin/archive/…) | **action chips** `[ settle ][ snooze ][ restore ][ pin ][ actions ]` inline on each row; click = verb, keyboard = `s`/`n`/`r`/`p`/`a`/`m` |
| Card "more actions" affordance | **menu** overlay — `actions — <pane>` listing detail/settle/snooze/restore/pin/archive/move/link/unlink with disabled reasons `(already settled)`, `(no declared links)` |
| Snooze duration picker | **menu** overlay — presets `+15m +30m +1h +4h +1d +3d` + `custom…` → spec prompt field |
| Item detail card | **expanded** pager — bordered scroll view (`j/k`/`pgup`/`pgdn`/`home`/`end`) |
| Organize-transition feed | **section** `log` — read-only lines, lazy-loaded, scroll-only |
| Confirm dialogs (settle/snooze/restore/pin/archive/order/link/unlink/reconcile) | **overlay** confirm with clickable `[ yes ]`/`[ no ]` chips + `y`/`n`/`Enter`/`Esc` |
| Link/unlink spec inputs, custom snooze | **overlay** prompt (`field`-style draft + placeholder + hints) |
| `?` help | **overlay** keymap (generated from `INBOX_TUI_KEYMAP`) |
| Item state (settled/snoozed→until/pin/attention/links/hidden) | **state** badges inline before the title — glyph+text, never color-only (`item_badges`) |

## 3. Per-section composition (narrow-first)

- **inbox/all/hidden/attention**: state strip → tab+filter strip → item
  rows (badges + title + pane-id meta + right-aligned action chips) →
  status/hint line.
- **log**: same chrome; body is the read-only transition feed
  (`head_seq/oldest/dropped` header + `#seq kind pane @ at` lines).

Chip budget adapts to width: ≥84 cols all five chips; 64–83 settle +
actions; <64 actions menu only (full verb set remains on keys and in
the menu). Tab labels abbreviate below 60 cols.

## 4. Deviations from v1 / GUI grouping (justified)

- v1's docked **context panel** is removed: the GUI model has no
  persistent secondary pane — organize state lives *on the item card*.
  Item detail moved to an `expanded` pager (Enter/`detail` menu).
- Scope switching is a **section tab strip**, not a cycling `f`-only
  filter: tabs are directly clickable and numbered, matching the GUI's
  visible grouping.
- Snooze duration is a preset **menu** (GUI picker) with `custom…`
  falling back to the validated spec prompt — replaces v1's prompt-only
  flow while keeping `validate_snooze_spec` as the single validator.
- Filter moved from a modal prompt draft to an **inline field** on the
  tab strip (GUI search box); `/` focuses it.

## 5. State representations

- Organize state: `settled`, `snoozed→<until>`, `archived`, `pin`,
  `links:N`, `hidden`, attention `!` — text badges, never color-only.
- Cursor row: `▸ ` prefix; chips dim+disabled with reason in menus.
- Status line: mutation results / stale-generation aborts / counts.

## 6. Implementation notes (as built)

- `plugins/inbox/src/tui.rs` rewritten around `Screen::Surface` —
  sectioned console; overlays `Detail`/`Prompt`/`Confirm`/`Menu`/`Help`
  float above. `transitions` feed loads lazily on first `log` entry.
- Hit ids in `InboxHit`: `Refresh`, `Tab(i)`, `ItemRow(i)`,
  `ItemChip(i, action)`, `FilterFocus`, `MenuRow(i)`, `ConfirmYes/No`.
- Mutation flow unchanged: `verb`/`build_mutation` → fresh `list` +
  `stale_check` → `Screen::Confirm` → `run_confirmed` → `run_domain`
  in-process. Menu snooze presets route through `submit_snooze_spec`
  into the same confirm path.
- Fixed during bring-up: `Backspace` now calls `FieldState::backspace`
  (was `delete` = forward-delete no-op at EOL); `'r'` stays restore
  (only `'R'` refreshes); menu verbs sync cursor to the menu's pane.
- `INBOX_TUI_KEYMAP` regenerated for the v2 key set.

## 7. Evidence

- `spikes/inbox-tui/evidence/` — PTY+pyte drive harness, scenarios:
  `main` (console, sections, detail, actions/snooze menus, filter,
  settle+reconcile confirms, log section, help), `mouse` (tab/row/
  menu-row/confirm-`[yes]` clicks, wheel), `narrow` (70/48/36 cols).
  Fixture: isolated session `tui394`, 5 panes, seeded organize state
  (settled/snoozed/pinned/linked/attention).
- Perf: `native-performance-baseline/138-431-inbox-tui-key.json` —
  key→render settled p95 0.33ms / p99 0.57ms (budget 16/33ms), 0
  misses, release payload; vs v1 `98-394` p95 0.76ms — improved, no
  regression.
- Coexistence: `docs/research/tui-v2-coexistence/` — `plugin pane open
  --placement split` on isolated session tui394: inbox beside an agent
  shell pane (section switch + actions menu at ~50 cols), git beside a
  repo shell pane (commit/compare sections with inline fields). Agent
  panes unaffected; `pane read --source visible` captures.
