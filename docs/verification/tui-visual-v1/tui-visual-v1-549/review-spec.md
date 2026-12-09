Review these terminal UI (TUI) screenshots from a Rust ratatui plugin suite and report concrete visual defects a reviewer would act on. All images are headless renders of captured terminal text (monospace, dark background); colors appear only as ANSI-styled spans flattened to the theme palette.

Each image is one plugin console or dialog. Look for:

- Selection/active-row failures: per the canonical contract, the selected row must have a visible full-row surface treatment (background highlight). A leading marker such as ▌ alone is NOT sufficient. Where the flattened render makes the background ambiguous, cross-check the companion `.txt` snapshot's `bg_rows` markers, which record the actual selected rows; a surface whose only selection cue is the marker fails this criterion.
- Bracket-button walls: rows or footers crammed with many `[ label ]` chips that read as decoration rather than a small set of real actions. Legitimate action buttons use a filled/subtle button style, not literal square brackets.
- ID-only lists: list rows that show only opaque identifiers with no human-readable title, status, or context.
- Duplicated raw headers: the same header line (e.g. a diff/file/path header) repeated verbatim in adjacent rows.
- Border-only menus: dialogs that are just a box outline with unstructured text; proper dialogs have a clear title/header, body, and footer hints.
- Truncated hints: footer keybinding hints clipped mid-word or overlapping the position/scroll indicator. Contextual prioritization (showing the keys relevant to the current surface/state) is expected and acceptable; flag only when essential hints are lost or unreadable.
- Layout structure: dead regions, unbalanced columns, content that ignores available width, rows that overflow or wrap awkwardly.
- Readability: cramped type, poor hierarchy, muted text used for essential information, state (error/warning/success) not differentiated.
- Alignment: elements that do not share left/right key lines; jagged columns.
- Occlusion: floating elements or dialogs covering essential content without clear boundaries.

Rules:

- Report only what is visibly present. Do not assume hidden state, hover, or content outside the capture.
- Monospace terminal rendering with ANSI colors flattened is expected; do not flag the font or color depth itself.
- A row of a few clearly-labeled action buttons is not a "bracket wall"; flag only when brackets dominate the surface.
- Long IDs alongside titles are acceptable if a human-readable label is also present.
- Truncated data rows with ellipsis (…) at narrow widths are acceptable degradation, not defects.

For each finding report: image name, observation, impact (blocker/major/minor/note), and confidence. If a surface is clean, say so explicitly rather than inventing findings.
