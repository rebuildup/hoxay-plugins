# artifacts

Give generated files a durable, findable identity. `rebuildup.
artifacts` registers references to files agents and scripts produce —
HTML pages, images, PDFs, anything — indexes them honestly, and
delivers their stable path to whoever needs them. It never executes,
renders, or proxies content: that stays with hoxay (ADR-0024).

- Plugin ID: `rebuildup.artifacts` · contract
  `herdr-plugins.artifacts/v1` (stable)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/artifacts`
- Runtime: committed prebuilt native binary (`bin/artifacts`, Rust);
  macOS arm64 verified. Session-bound commands need a reachable herdr
  session; `gc` runs offline.

## Try it

```bash
<plugin_root>/bin/artifacts register --path ./report.pdf --title "Q3 report"
<plugin_root>/bin/artifacts list
<plugin_root>/bin/artifacts verify art-…   # re-check stored integrity
```

## Register → index → deliver path (never content)

![Artifacts model](../../docs/readme-assets/artifacts/register.svg)

*Model diagram — `state_copy` snapshots into plugin state,
`path_ref` records an external path; `deliver` sends the stable
absolute path via `agent.prompt`/`pane.send_text` — the v1 attachment
definition, since herdr protocol 22 has no structured attachment API.*

- `register --path f --title T` → `state_copy` (default) or opt-in
  `path_ref`; `list`/`get`/`search`/`verify` re-check integrity.
- Honest staleness: `missing_ref`, `owner_stale`, `oversize` are
  reported, never hidden; mutations re-validate via `get` — vanished
  artifact → `stale`, changed sha256/path → asks first.
- `deliver --agent|--pane <id> art-…` sends the absolute path (+note).
- `gc --older-than …` collects unreferenced records — `--dry-run`
  previews; external `path_ref` files are never deleted.
- `export` emits the complete annotated index — hoxay's read surface.
- `delete` needs `--force` when `refs` exist.

## Surfaces

- **Interactive TUI**: `rebuildup.artifacts.open` — searchable list,
  per-artifact detail, `v`erify, `n` register, `l` deliver,
  `d` elete (double-confirm when referenced), `g`c dry-run-first,
  `o` open externally via the OS handler. The plugin never renders
  payload bytes.

Full contract: `docs/contracts/access/artifacts-v1.md` · spec
`docs/specs/access/artifacts.md` · ADR-0024.
