# Secrets TUI — tui-visual-v1 migration (#546)

Ticket of program #530 (`docs/contracts/tui/visual-v1.md`, design record
`docs/verification/tui-visual-v1/review-532.md`). Applies the shared semantic
`Theme` and `crates/tui` primitives (#533) to the
`rebuildup.secrets` interactive surface (`secrets tui main`). The
plugin keeps its own local `SelectList`/`SelectItem` (unlike
projects, which shares `tui_support.rs`), so the themed row renderer
is ported in place; the console, scroll views, and all three modal
kinds move onto theme roles and composed primitives. Domain behavior
— screen stack, key dispatch, hit regions, mutation gates, CLI
fallbacks — is unchanged; only presentation moved.

## What changed

- `App` owns a `theme: Theme` resolved once via
  `Theme::for_terminal()`; hardcoded `Color`/`Style`, `Modifier`
  literals, `action_chip`-era bracket chips, and bordered overlay
  blocks are gone from `tui.rs`.
- **`SelectList`** renders themed rows everywhere it is used
  (console binding list, binding picker, inject surface/direction
  pickers): `▌`/`theme.primary` marker, `theme.selected` full-width
  pad row, `theme.disabled` for gated items, `/` filter line with
  `theme.primary` `/` + `▏` cursor, muted `n/m` position footer, and
  the optional inline detail column (`│` separator + bold title +
  wrapped muted body) at width ≥ 60.
- **Console**: ` secrets — <target> n/m ` title in
  `theme.foreground`+bold, `button()` chips (`resolve`/`run`/
  `inject`/`capability`/`init`/`refresh`) with the same
  right-to-left min-width shedding (refresh survives longest), muted
  config-meta and warning lines, muted selected-binding summary row
  (`▸ name · ENV → ref`), themed binding rows, muted footer hint.
- **Scroll views** (binding detail, resolve/inject/capability
  results, help) render as chromeless canvases instead of the
  bordered `expanded` overlay floating over the console: bold title,
  `theme.border` `─` rule, wrapped `theme.foreground` body, and a
  footer row with the key hint left and the `n/m` scroll position
  right. The canvas replaces the console while a view is on top,
  matching the other migrated plugins' stacked-surface model.
- **Dialogs** use the shared raised chrome —
  `shell::dialog_rect` + `Block` (`theme.raised` fill,
  `theme.border` boundary), `dialog_header`/`dialog_footer`, real
  `button()` footer chips with hit rects:
  - prompt (`inject` cwd etc.) is a content-sized Medium dialog with
    label header, `draft▏` input line (placeholder muted when empty)
    and a hint footer;
  - the select picker is a compact Large dialog sized to the
    filtered list, filled by the themed `SelectList` (detail column
    preserved), header `select bindings — esc`;
  - confirm is a content-sized Medium dialog — bold title (error
    color when `danger`), target lines, muted consequence, and
    `Cancel`/`<action>` `button()` chips with `n esc`/`y` key hints.
    Hit rects return `(confirm, cancel)` so pointer clicks match the
    rendered buttons.
- **Status strip** themed via `theme.muted`.

## Fixture and evidence

`docs/verification/secrets-tui/drive.py` spawns the binary under a real PTY
(pyte snapshots in `evidence/`). The child env is scrubbed of ambient
`HERDR_*`, then `HERDR_SOCKET_PATH` is pinned to the isolated `tui542`
session, `HERDR_PLUGIN_STATE_DIR` to `/tmp/secrets-tui-state`, and
`HERDR_PLUGIN_CONFIG_DIR` to `/tmp/secrets-tui-config` — a seeded
`config.json` declaring eight bindings, two of them invalid
(`bad-ref` → `op://` reference, `herdr-env` → reserved `HERDR_*`
env), which surface as config warnings and `?` env labels.

- `main`: console → `j` → `/` filter draft/commit → Enter binding
  detail canvas → Esc → `r` resolve select dialog → Esc → `w` init
  picker → pick → `done` → confirm dialog → Esc → `?` help canvas.
- `narrow`: §5.8 width matrix 120/80/60/40 — chips shed
  least-important-first (`resolve` drops at 60, only
  `run`/`init`/`refresh` survive at 40), list/footer degrade
  cleanly, `j` navigation still works at 40 cols.
- `mouse`: text-driven clicks — row click selects, wheel nudges the
  console cursor, ` init ` chip opens the picker, `stripe-key` row
  toggles a pick (picker re-opens with `done — 1 binding(s)`),
  `done` opens the confirm dialog, `Write config` click accepts it
  (`config --init` honestly fails: the seeded config exists —
  overwrite is refused by design), row click + Enter opens the
  detail canvas, wheel dispatched (content fits — honest no-op).

## Notes

- `config --init` refuses to overwrite an existing `config.json`, so
  the accepted-confirm evidence ends in the `config_error` status —
  the failure path is the honest outcome for a seeded fixture.
- The secrets crate has no unit tests for the TUI; verification is
  the PTY evidence plus `cargo test -p secrets` and
  `cargo clippy -p secrets --all-targets` (clean).
- While porting, a hit-rect ordering bug was found in the shared
  confirm-dialog pattern copied from #545 (`render_confirm_box`
  returned `(cancel, confirm)` while callers bound `(yes, no)`);
  the secrets copy returns `(confirm, cancel)` correctly, and the
  #545 fix lands on its own branch.
