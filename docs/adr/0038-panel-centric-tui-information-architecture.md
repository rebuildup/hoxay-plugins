# ADR-0038: Panel-centric TUI information architecture (`tui-surfaces/v1`)

## Status

Accepted (program #392, contract ticket #393)

## Context

All 14 plugins now ship native ratatui TUI surfaces (ADR-0036) that
satisfy `tui-v1`: entrypoints, placements, identity pinning, safety,
and reserved keys are contract-covered and RC-verified (#298). What is
not covered is the *inside* of the screen. Every plugin independently
arrived at the same shape — a full-screen list with a detail sub-screen
— because `tui-v1` specifies the shell contract but no information
architecture. The result is a set of CLI-flavored fullscreen
transitions, not the panel/overlay/expanded model that makes the hoxay
GUI usable without a browser.

The goal (#392) is GUI-parity *information design* on the terminal:
discovery, context, reference, operation, transient flow, and
diagnostics must each have a defined surface expression, operable by
mouse and keyboard, degrading honestly on narrow terminals — without
changing any public contract, the Rust stack, independent binary
distribution, or the herdr/Mace responsibility boundary.

Facts established during #393 design:

- `tui-v1` already reserves the extension point: it governs
  entrypoint/placement/identity/safety/keymap and explicitly leaves
  per-surface internals to plugins. Panel kinds, focus, pointer, and
  narrow-width behavior are new normative territory, not amendments to
  existing clauses.
- hoxay's GUI IA (`docs/design/info-architecture.md`, `app-shell.md`)
  already separates roles — 一覧は発見、詳細は参照、操作は
  header/toolbar、transient は overlay — and its docked right panel
  (`crates/herdr-ui/src/right_panel.rs`) demonstrates the context-panel
  pattern including the narrow→sheet breakpoint.
- No plugin TUI currently handles mouse events; crossterm mouse capture
  is available but unused. All current surfaces are keyboard-only
  screen-stacks (`enum Screen` + match-render), which is a workable
  substrate for panels without a retained-mode rewrite.
- `crates/tui` deliberately holds only safety/text helpers today; its
  own docs defer a shared shell "until a second native consumer
  exists". The panel contract creates that second consumer class, but
  extraction stays minimal — layout/focus/pointer primitives only after
  the representative proof (#394), per the AGENTS.md
  genuinely-shared-code rule.

## Decision

1. **New contract `herdr-plugins.tui-surfaces/v1`**
   (`docs/contracts/tui/surfaces-v1.md`) rather than amending
   `tui-v1`. The two contracts version on different axes: `tui-v1`
   pins the external interface (manifest, identity, safety, reserved
   keys); `tui-surfaces/v1` pins in-screen IA that will iterate as
   plugins adopt it. Keeping them separate lets surface rules evolve
   without a `/v2` on the stable entrypoint contract.
2. **Role-based taxonomy, not widget prescription.** Surfaces compose
   `primary` / `context` / `expanded` / `overlay` / `command` panels
   inside header/body/status bands. The contract fixes roles, focus,
   and degradation semantics; plugins keep owning their ratatui widget
   trees. This preserves the existing per-plugin `Screen`-stack
   implementations as a valid rendering strategy.
3. **Context panel docks beside primary; collapses to a sheet on
   narrow widths.** Direct analogue of the GUI right panel and its
   breakpoint behavior, expressed in terminal columns. `expanded`
   full-body views remain the universal narrow-width escape hatch and
   the home of internal identifiers.
4. **Pointer is capability, keyboard is guarantee.** Mouse events
   (click/wheel, optional hover/drag) are contract-defined with a
   required keyboard equivalent for every operation. Plugins declare
   implemented event scope in the coverage ledger; capture is enabled
   only while handled.
5. **Shared code stays minimal.** `crates/tui` gains panel/shell
   primitives only where the representative proof (#394) demonstrates
   real reuse; no speculative framework. Safety/text helpers are
   unchanged.
6. **Coverage is recorded, not assumed.** `tui-coverage.json` gains an
   additive per-plugin `tui_surface` object (contract, status, panels,
   pointer scope, narrow strategy, breakpoint, evidence). Absent means
   legacy `tui-v1`-only.

## Alternatives considered

- **Extend `tui-v1` in place.** Rejected: IA rules will churn during
  plugin rollout; coupling them to the stable entrypoint contract
  forces `/v2` versioning pressure on unrelated clauses.
- **Retained-mode GUI-like framework (e.g., a ratatui app framework
  rewrite).** Rejected for now: all 14 TUIs already work as
  immediate-mode screen-stacks; a framework rewrite is cost without
  proven need. Layout/focus/pointer helpers are extracted
  incrementally instead.
- **Mandate a single canonical layout for all plugins.** Rejected:
  plugin information differs (a registry browser ≠ a forge workflow ≠
  a usage report). The contract fixes roles and degradation, not pixel
  layouts.
- **Defer mouse support entirely.** Rejected: the program goal
  explicitly requires mouse+keyboard parity with GUI-equivalent IA;
  crossterm support exists and the contract bounds the cost by making
  pointer optional-per-event with keyboard equivalence mandatory.

## Consequences

- Plugin TUIs gain a normative target for redesign; #394 proves it on
  inbox, a rollout ticket applies it per-plugin with per-surface
  judgment (not mechanical uniformity).
- `tui-coverage` consumers see a new optional field; existing data and
  tooling remain valid (additive schema).
- Reserved keys, safety checklist, identity pinning, stale-generation
  rules, honest-unsupported requirements, Rust stack, independent
  binaries, and Mace separation are explicitly preserved — this ADR
  changes none of them.
- Release-0-13-0 RC evidence describes the *previous* fullscreen TUI
  generation; panel-centric surfaces require fresh real-screen/transition/
  narrow/input/visual/perf evidence before any release claim (#394 and
  the rollout ticket own that).
