# checkpoints

Snapshot a worktree and come back — safely. `rebuildup.checkpoints`
captures tracked modifications, staged content, and untracked files
into synthetic commits stored under hidden git refs, and restores
them only after taking a mandatory evacuation checkpoint and passing
shared-worktree isolation checks.

- Plugin ID: `rebuildup.checkpoints` · contract
  `herdr-plugins.checkpoints/v1` (ADR-0011)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/checkpoints`
- Runtime: committed prebuilt native binary (`bin/checkpoints`, Rust);
  macOS arm64 verified. Needs `git` on PATH.

## Try it

```bash
<plugin_root>/bin/checkpoints create --repo . --label "before-refactor"
<plugin_root>/bin/checkpoints list
<plugin_root>/bin/checkpoints plan <checkpoint-id>   # preview a restore
```

## Capture never touches your index

![Checkpoints model](../../docs/readme-assets/checkpoints/refs.svg)

*Model diagram — capture runs through a temporary `GIT_INDEX_FILE`;
restore always captures `pre_restore` first and refuses shared
worktrees unless forced.*

- `create`/`save` → synthetic commit at
  `refs/herdr-plugins/checkpoints/<repo-key>/<id>`; `save` groups
  multiple repos under one `group_id`. Your real index, staging area,
  and worktree are never modified.
- `list`/`show`/`diff`/`plan` — read-only; `plan` previews restore
  counts without mutating.
- `restore`/`restore-group` — mandatory `pre_restore` checkpoint →
  shared-worktree isolation (≥2 live panes → refuse unless `--force`)
  → tracked+staged restore + post-checkpoint untracked deletion.
- **Auto-capture**: `working → idle|done` transitions record a
  capture-pending mark (no git in the hook); the next CLI invocation
  lazily captures a `kind:"auto"` checkpoint.
- **Retention**: `gc` (count/age, `pre_restore` protection) and
  `prune` (state-unreferenced refs) — both `--dry-run` first.

v1 limits: unborn HEAD → `empty_repo`; sparse checkout refused;
submodule contents not captured; checkpoint objects stay in the repo
ODB — `git gc` remains git's job.

## Surfaces

- **Interactive TUI**: `rebuildup.checkpoints.open` — searchable
  browser with kind badges, diff viewer, guarded mutations (restore
  always evacuates first), and dry-run-first gc/prune views. Open is
  read-only (`--no-drain`); pending marks drain only via explicit `a`
  or inside mutations.

Full contract: `docs/contracts/integrity/checkpoints-v1.md` · spec
`docs/specs/integrity/checkpoints.md`.
