# projects

Group repos into projects and run their scripts — with run records
you can trust. `rebuildup.projects` is the project registry for herdr
panes: multi-repo grouping, pin/archive, settings overrides, and
project-defined scripts executed in dedicated panes with structured,
honestly-reported completion.

- Plugin ID: `rebuildup.projects` · contract
  `herdr-plugins.projects/v1`
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/projects`
- Runtime: committed prebuilt native binary (`bin/projects`, Rust).
- Prereqs: herdr ≥ 0.9.0, `git` on PATH; `discover` needs a reachable
  session.

## Try it

```bash
<plugin_root>/bin/projects discover                  # repos in this session
<plugin_root>/bin/projects register <repo-path> --title MyApp
<plugin_root>/bin/projects scripts list <project>
```

## Repos → project → scripts → honest runs

![Projects model](../../docs/readme-assets/projects/grouping.svg)

*Model diagram — scripts run in a dedicated herdr pane; completion is
a durable scrollback marker (`exit 0/1`, `timeout`, `stopped`,
`unknown`) that is never fabricated.*

- **Registry**: `register`/`discover`/`update`/`archive`/`pin` +
  `settings` over allow-listed keys. Multi-repo projects take `--repo`
  for `run`.
- **Scripts**: `scripts list` resolves `t3.json` + settings/env/
  builtin layers; `run` executes in a dedicated pane with
  auto-detected shell family (POSIX/cmd/PowerShell); `stop` interrupts
  the recorded pane; `results`/`logs` expose run records.
- **Triggers (lazy)**: `runOnWorktreeCreate` marks drain on the next
  scripts command; `runOnSettle`/`stopOnSettle` drain the installed
  `rebuildup.inbox` `transitions` log (ADR-0029) — settled panes fire
  scripts, and stop flags halt only same-worktree runs. Reads never
  mutate implicitly.
- **Worktrees**: `repos list` reports repo↔worktree association via
  read-only `worktree.list` + `git-common-dir` verification; pane-less
  worktrees report path/branch/dirty only — no diff data fabricated.
  The plugin never creates worktrees or panes.

Script commands are trusted repo content executed with user
privileges.

## Surfaces

- **Interactive TUI**: `rebuildup.projects.open` (project browser:
  list/search, register/discover, detail with live repos+worktrees,
  settings, scripts) and `rebuildup.projects.open-scripts`
  (script-first browser runnable against bare repo paths too). Every
  mutation confirm-gated, capability-gated, and re-validates the
  project via `show` before writing — vanished → `stale`, changed
  `updated_at` → asks first.

Full contract: `docs/contracts/integrity/projects-v1.md` · spec
`docs/specs/integrity/projects.md` · ADR-0009/0010/0029.
