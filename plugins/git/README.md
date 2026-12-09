# git

Ask a pane's repository anything — and change it safely. `rebuildup.git`
answers "what is the state of the repo this agent is working in?" with
structured reads, applies an allow-listed set of local mutations, and
reaches GitHub PRs/issues through the host's `gh` CLI behind a
stale-head guard.

- Plugin ID: `rebuildup.git` · contracts `herdr-plugins.git/v1` (+ forge)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/git`
- Runtime: committed prebuilt native binary (`bin/git`). Prereqs:
  herdr ≥ 0.9.0, `git` on PATH; forge commands need `gh` ≥ 2.81.0 +
  `gh auth login`.

## Three lanes, one pane target

![Git plugin lanes](../../docs/readme-assets/git/lanes.svg)

*Model diagram — reads never fabricate, local mutations are
allow-listed, and every forge write re-verifies the PR head before
applying.*

- **Read**: `status`, `files`, `diff` (byte-capped, `--stat`/
  `--numstat`), `log` (paged), `compare` (merge-base diff), `remote`,
  `project` — plus pane metadata tokens `git_branch`,
  `git_changes`, `git_ahead_behind`.
- **Local mutation**: `stage`, `unstage`, `commit`, `branch`,
  `upstream`, `fetch`, `push` (`--force-with-lease` only for force).
  No destructive operations (ADR-0007).
- **Forge**: `pr list|view|create|reviews|comments|checks|logs`,
  `pr review|comment|reply|reviewers|merge`, `issue
  list|view|create|edit|comment|close`, `issue link|unlink|links`
  (delegated to `rebuildup.inbox`). Every forge mutation requires
  `--expect-head <full sha>`; a moved head fails `stale_head`, an
  unmergeable PR fails `merge_blocked`, and release-train head
  branches are refused with `release_boundary` — release approval
  stays a maintainer decision (ADR-0030).

## Try it

```bash
./bin/git status <pane_id>
./bin/git diff <pane_id> --stat
./bin/git commit <pane_id> -m "msg"
./bin/git pr view <pane_id> 12 --repo owner/name
./bin/git pr merge <pane_id> 12 \
  --squash --expect-head <sha>
```

Full command reference: `docs/contracts/integrity/git-v1.md`,
`docs/specs/integrity/git.md`.

## See it running

Real terminal captures of the plugin's interactive surfaces — the
actual `git` TUI binary, no re-rendering.

Repo lane — a real worktree with unstaged and untracked changes:

![git TUI — repo lane](../../docs/readme-assets/git/main.png)

*Actual — per-file stage/unstage/diff actions on the repo's own
status.*

![git TUI — worktree diff](../../docs/readme-assets/git/diff.png)

*Actual — the diff console renders the real `git diff` output for the
selected file.*

Forge lane — the PR list and expanded detail with the guarded action
chips (`--expect-head` is required for every mutation). Captured
against an isolated herdr session with a stubbed `gh`: the UI is the
real product surface, the PR data is fixture:

![git-forge TUI — PR list](../../docs/readme-assets/git/forge_prlist.png)

![git-forge TUI — PR detail](../../docs/readme-assets/git/forge_prdetail.png)

*Actual UI, fixture forge data — PR state, checks/mergeability, and
the guarded action chips.*

Earlier terminal transcript illustrations of the same surfaces
(re-rendered PTY recordings, not pixel screenshots) remain as
technical evidence: `tui-changes.png`, `tui-forge_pr.png` under
`docs/readme-assets/git/`.

## Surfaces

- **Interactive TUI**: two tab-placed UIs — `rebuildup.git.open`
  (repo status/files/diff/commit/branch/fetch/push) and
  `rebuildup.git.open-forge` (PR/issue browser with confirm-gated,
  freshness-revalidated mutations). Both consume the plugin's own CLI.
- **hoxay**: `GitSurface` consumes the read contract per machine.
- **`rebuildup.inbox`**: `issue link|unlink|links` delegate pane↔issue
  associations to inbox, which owns link state and staleness rules.
