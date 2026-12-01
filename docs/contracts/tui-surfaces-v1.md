# Contract: `herdr-plugins.tui-surfaces/v1`

Versioned contract for the **internal information architecture** of
`hoxay-plugins` interactive terminal surfaces (program #392, contract
ticket #393, ADR-0038). It defines *what goes where inside the screen*:
surface roles, layout bands, panel kinds, focus, pointer operation,
narrow-width behavior, and visual/state honesty.

This contract **complements** `herdr-plugins.tui/v1` and does not
replace it. Entrypoint manifest shape, placement policy, action naming,
target-identity passing, state ownership, the safety checklist, and the
reserved-key conventions of `tui-v1` remain normative and unchanged.
Where the two documents could be read as conflicting, `tui-v1` wins on
entrypoint/identity/safety/keymap-reservation matters and this document
wins on in-surface information architecture.

Design basis: the hoxay GUI information architecture
(`rebuildup/hoxay` `docs/design/info-architecture.md`,
`docs/design/app-shell.md`) and its docked right-panel implementation
(`crates/herdr-ui/src/right_panel.rs`). The GUI is the reference for
*roles and priorities*, not for pixels: terminal surfaces re-express the
same roles with bands, panels, overlays, and expanded views instead of
sidebar/canvas/dialog widgets.

## Scope

- IN: surface taxonomy, layout bands, panel kinds and their selection/
  focus semantics, pointer (mouse) capability boundary, narrow-width
  degradation, state/visual honesty rules, coverage-ledger recording.
- OUT: per-plugin data contracts, CLI/MCP/GUI behavior, herdr core
  concepts, new manifest fields, new action ids, persistent UI state,
  and any change to the `tui-v1` safety or identity contracts.

## 1. Surface roles

Every interactive surface is composed from a small set of **roles**.
Roles describe *why information is on screen*, not which widget draws
it. A plugin maps its domain content onto roles; it does not invent new
role names per screen.

| Role | Question it answers | TUI expression | GUI analogue |
| --- | --- | --- | --- |
| Discovery | "What is there / what needs attention?" | `primary` list/table panel, optionally grouped/filtered | sidebar item list, agent shelves |
| Context | "What is selected, and what can I do to it?" | `context` panel docked beside primary, or detail section in expanded view | right panel, pane context card |
| Reference | "What exactly is this item?" | `expanded` full-body view, `help`/`details` overlay | dialog-routed detail, tooltip/details |
| Operation | "How do I act on it?" | header action band + in-panel verbs + `command` surface | header buttons, context menus, palette |
| Transient flow | "Am I in the middle of a guarded step?" | `overlay` modal (confirm/prompt/picker) | dialog/sheet/popover |
| Diagnostics | "Why is this unavailable/slow/failed?" | status band message + `help`/details surface | toast, settings, diagnostics |

Normative mappings from the GUI design:

- **一覧は発見、詳細は参照、操作は header/toolbar、transient は
  overlay** — the GUI's "list discovers, detail references, header
  operates, transient flows overlay" rule applies verbatim.
- Internal identifiers (`workspace_id`, `pane_id`, session fingerprints,
  file paths suitable only for copy) are **not** printed in discovery or
  context bands by default; they live in `expanded` views, `help`/
  `details` surfaces, and copy affordances — the TUI analogue of the GUI
  rule "internal IDs live in details/diagnostics surfaces".
- Status/attention aggregation (blocked > working > done > idle >
  unknown semantics) keeps the herdr `AgentStatus` vocabulary; surfaces
  never invent state names.

## 2. Layout bands

Every surface has up to three horizontal bands, top to bottom:

1. **Header band** — surface title, pinned-target breadcrumb
   (machine/workspace/pane scope when relevant), and the primary action
   hints for the focused region. Height 1–2 rows. It MUST NOT scroll.
2. **Body region** — one or more panels (§3). This is the only region
   that scrolls or hosts overlays' backdrop.
3. **Status band** — transient message, error, progress, and the
   contextual key-hint line. Height 1–2 rows. It MUST NOT scroll.

Rules:

- Bands are layout regions, not widgets: a plugin may implement them
  with ratatui `Block`/`Paragraph` or any equivalent, but the *roles*
  above are fixed.
- On terminals shorter than ~10 rows or narrower than ~40 columns the
  surface MUST still render honestly: bands collapse (status merges into
  header line, context panel becomes a sheet) rather than producing an
  unusable 0-height region. Truly unusable sizes show one honest
  "terminal too small — resize" frame instead of garbage.
- The status band is the only place transient mutation results
  (success/stale/partial) appear; they MUST NOT be silently dropped and
  MUST NOT require dismissing a modal to be seen.

## 3. Panel kinds

A **panel** is a rectangular body region with a single focus owner. The
contract defines five kinds; a surface uses the subset its information
needs — it is not required to use all five.

| Kind | Role served | Behavior |
| --- | --- | --- |
| `primary` | discovery | Main list/table. Owns the default focus. Selection, scroll, and filter state live here. Exactly one per surface unless the domain genuinely has two peer lists (rare; justify in help). |
| `context` | context | Docked secondary panel bound to the primary selection: details, related actions, counts. Read-mostly; mutations still route through the same confirm/stale gates as everywhere else. Bounded width (recommended 28–44 cols or 30–45% of body, whichever the plugin's content needs). |
| `expanded` | reference | Full-body takeover for deep inspection, comparison, or multi-field editing. MUST display an origin breadcrumb (what it expanded from) and a visible way back (`Esc`/`q` per keymap). Returning MUST restore primary selection, scroll, and filters. |
| `overlay` | transient flow | Modal dialog over the body: confirm, prompt, picker, help. Singleton — at most one overlay open. Traps focus, `Esc` cancels, no background interaction. `popup`-placement TUIs still use overlays internally for the same flows. |
| `command` | operation | Optional `/`-invoked or key-invoked searchable action list (the terminal analogue of the GUI command palette / goto dialog). Filter-as-you-type; `Enter` executes the highlighted action through the normal mutation path (confirm gates still apply). |

Selection and activation semantics:

- **Selection** (highlighted row/item) and **focus** (which panel owns
  keys) are distinct. Clicking or focusing the context panel does not
  change the primary selection; activating an item in context applies
  to the primary selection unless the context panel offers its own
  per-item actions, which MUST be labeled as such.
- Every panel kind MUST be reachable and operable by keyboard alone.
  Pointer input is an accelerator, never the only path (§5).

## 4. Focus model

- Exactly one region holds focus at a time: header actions, a body
  panel, or an overlay. The focused region is always visually
  distinguishable (border, title emphasis, or reverse video).
- Recommended cycle order: `primary` → `context` → header actions →
  (overlay when open). Plugins MAY adjust order but MUST document the
  actual order in the in-TUI help generated from the keymap table.
- `Tab`/`Shift-Tab` (or the plugin's documented equivalent) move focus
  between body panels and the action band; they MUST NOT cycle into an
  overlay — overlays are entered explicitly and exited via `Esc`/cancel.
- Focus loss on resize/overlay-close returns to the previously focused
  region when it still exists; otherwise to `primary`.
- Mouse click on a panel both focuses it and, for list panels, selects
  the clicked item — matching GUI click semantics.

## 5. Pointer (mouse) contract

The shared runtime is ratatui + crossterm (ADR-0036), which supports
mouse capture on unix and Windows. This contract defines the boundary;
it does not require every plugin to implement every event.

- **Capability**: a surface that handles mouse events MUST enable mouse
  capture for its lifetime and MUST disable it on exit (paired with the
  existing raw-mode/alt-screen enter-exit discipline). A surface that
  does not handle mouse MUST NOT capture it — plugins must not capture
  events they ignore.
- **Required-equivalent rule**: every pointer operation MUST have a
  keyboard equivalent that reaches the same state. Pointer adds speed,
  never capability.
- **Event scope** (plugins implement the subset their panels need and
  declare it in coverage):
  - *click*: select item / activate control / focus panel.
  - *wheel*: scroll the hovered or focused scrollable panel.
  - *hover*: optional preview/highlight; MUST NOT trigger mutations,
    network reads, or focus changes.
  - *drag*: optional, only for panel resize or scroll-by-drag; if
    implemented the dragged state and result MUST be keyboard-reachable
    (e.g., preset widths via keys) or the drag MUST be a convenience
    duplicate of a keyboard path.
- **Honesty**: pointer affordances follow the same honest-state rules —
  disabled controls show why, unsupported surfaces say so; no clickable
  region may pretend to do something it cannot.
- Terminal capability degradation (e.g., `TERM=dumb`, tmux without
  mouse passthrough, SSH without `TERM` support) MUST fall back to
  keyboard-only cleanly: the surface still works, help notes pointer
  support is unavailable when detected.

## 6. Narrow-width and resize behavior

The GUI reference collapses its docked right panel into a sheet below a
~980px breakpoint (`right_panel.rs`); the TUI equivalent is column-based:

- **Wide** (body width comfortably fits primary + context): render the
  docked `context` panel beside `primary`.
- **Narrow** (below the plugin's declared breakpoint, or context panel
  would drop below its minimum readable width): collapse `context` into
  a `sheet` — a body-region panel opened on demand (`Tab`-family key,
  dedicated key, or click on a "details" affordance) showing the same
  content, closed by `Esc`/toggle returning focus to `primary`.
- **Expanded** views remain full-body at every width; they are the
  narrow-width escape hatch for content that needs room.
- **Resize**: every panel re-lays out on `SIGWINCH`/resize events;
  scroll position, selection, filters, and open overlays survive.
  Overlays that no longer fit center within the new body or degrade to
  a bounded sheet — never clip controls off-screen.
- Width breakpoints and minimum panel widths are plugin-declared in the
  keymap/help surface and recorded in coverage; there is no global
  pixel value because terminal cells ≠ GUI pixels.

## 7. State and content honesty

Inherits `tui-v1` §5 wholesale and adds surface-level rules:

- `primary` lists render explicit **empty** ("no items — why"),
  **loading** (bounded skeleton/spinner text, cancellable where the
  load is user-triggered), **error** (message + retry affordance), and
  **stale** (last-good data marked stale with refresh action) states.
  A surface MUST NOT render a fabricated empty-success for a failed
  read.
- Long content truncates with an ellipsis *and* remains reachable via
  `expanded`/wrap — truncation never destroys information.
- Untrusted strings (filenames, agent output, remote data, errors)
  pass through `hoxay_tui::safety::sanitize_display` before render
  (unchanged from `tui-v1`); width-aware clipping uses
  `crates/tui/src/text.rs` helpers so CJK/ambiguous-width/emoji measure
  correctly.
- The same information MUST NOT be printed in two bands simultaneously
  (the GUI's no-duplicate-display rule): if the header shows the target
  breadcrumb, the primary panel does not repeat it as a title row.

## 8. Keymap additions

`tui-v1` §6 reserved keys are unchanged (`q`/`Esc` back-close,
`?`/`h` help, `Ctrl-C` cancel, `/` search/filter where a list exists).
This contract adds **conventional, non-reserved** keys plugins SHOULD
adopt so surfaces feel uniform:

| Key | Convention |
| --- | --- |
| `Tab` / `Shift-Tab` | cycle panel focus (body panels + action band) |
| `Enter` | activate selected item / open its context or expanded view |
| `Space` | toggle selection where multi-select exists |
| `←`/`→` or `h`/`l` within panels | horizontal panel switch where plugin defines it (document actual keys in help) |

Plugins MUST keep per-plugin verb keys (settle/snooze/…) unchanged and
MUST surface the effective keymap through the generated help overlay.
Single-keystroke mutations remain forbidden (`tui-v1` §5 item 5).

## 9. Coverage recording

`docs/program/tui-coverage.json` gains an optional per-plugin
`tui_surface` object (additive; absent = legacy `tui-v1`-only surface):

```json
"tui_surface": {
  "contract": "herdr-plugins.tui-surfaces/v1",
  "status": "implemented:#394 | planned:#NNN | legacy",
  "panels": ["primary", "context", "expanded", "overlay", "command"],
  "pointer": "none | click | click+wheel | click+wheel+hover | click+wheel+drag",
  "narrow": "sheet | stacked | expanded-only",
  "breakpoint_cols": 96,
  "evidence": ["docs/research/..."]
}
```

`pointer` records the implemented event scope (§5); `narrow` records the
degradation strategy (§6); `breakpoint_cols` is the plugin's declared
context-panel collapse threshold. `docs/program/tui-coverage.md` indexes
the same fields in human-readable form.

## 10. Versioning

`herdr-plugins.tui-surfaces/v1` is additive-stable like `tui-v1`:
new panel kinds, optional pointer events, and additional honest states
extend v1; changes to focus semantics, the band model, narrow-width
obligations, or coverage schema semantics require `/v2` with migration
notes. Implementation tickets MUST cite this contract and record
per-surface coverage per §9.
