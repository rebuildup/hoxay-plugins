# ADR-0039: Auxiliary-panel placement + GUI operation-model IA (`tui-surfaces/v2`)

## Status

Accepted (program #392 scope revision, canon ticket #429)

## Context

ADR-0038 (`tui-surfaces/v1`) fixed a *frame model*: primary/context/
expanded/overlay panels inside a dedicated full-screen tab, delivered by
PRs #396–#426 across all 14 plugin surfaces. Review of that generation
judged it **unmet** against the program goal — "hoxay GUI の代替として
成立する TUI" — for two reasons:

1. **Placement was never a design variable.** Every surface assumed
   `placement = "tab"` and a full frame. The hoxay GUI instead presents
   plugin capability as an *auxiliary surface beside the work canvas*
   (`PaneContextCard`, `RightPanel`) — the user keeps watching and
   driving agent panes while consulting plugin state. A plugin TUI that
   can only take over a whole tab cannot substitute for that.
2. **The interior was a CLI list/detail shape, not a GUI operation
   model.** v1 standardized *roles* (discovery/context/reference/
   operation/transient/diagnostics) but left each plugin to invent
   widgets, and the shipped result drifted toward master-detail lists.
   The hoxay GUI operation model — direct buttons, input fields,
   menus, state representations (`info-architecture.md`,
   `app-shell.md`, `interaction.md`) — was never mapped onto terminal
   elements.

`plugin pane open --placement split|overlay|zoomed` already exists in
herdr 0.9.5 (ADR-0031); nothing in the plugin contract required or
guided its use for auxiliary capability.

## Decision

Adopt `docs/contracts/tui/surfaces-v2.md` as the normative surface
contract for new work and migrations:

- **Two layers, explicitly separated.** *Placement* (tab vs split vs
  overlay/zoomed, coexistence with agent panes, narrow-first widths)
  and *surface IA* (terminal elements: action buttons, input fields,
  menus, state representations, sections, expanded views, overlays).
- **Auxiliary `split` placement is first-class.** Surfaces MUST remain
  fully operable at 40–80 columns beside a live agent pane; widths
  ≥92 columns are the enhanced mode, not the assumption. `tab` remains
  correct for workspace-scale browsers; the choice is per-surface and
  recorded in the plugin spec.
- **Element model replaces the frame model.** A surface is a
  composition of operable elements inside whatever rectangle herdr
  gives it; the v1 band/panel-kind frame is demoted to optional
  structure, not mandated anatomy.
- **Per-plugin IA, mechanically-uniform application prohibited.** Each
  surface writes an IA mapping from its hoxay GUI counterpart
  (PaneContextCard section / RightPanel / dialog / attention shelf) to
  chosen elements, with deviations justified. Git (#430) and Inbox
#431 are the reference implementations that must prove the model
before rollout.
- **Honesty, safety, keyboard↔pointer parity, performance budgets are
  inherited unchanged** from `tui-v1`/v1 §8.
- v1 is not revoked; surfaces migrate per-program and report their
  contract version honestly in `tui-coverage.json` (schema v2 fields
  added).

## Consequences

- All v1 surfaces (#397–#413) are *superseded-in-direction* but not
  broken; they keep working and keep reporting v1 until migrated.
- The next release's TUI evidence must cover coexistence (split beside
  agent pane), per-surface transitions, independent design review, and
  perf non-regression — the #392 proof bar.
- Windows/WSL legs affected by the new surfaces converge under #298
  before any release claim.
- Formal release still requires explicit maintainer authorization
  (release-* -> main unchanged).
