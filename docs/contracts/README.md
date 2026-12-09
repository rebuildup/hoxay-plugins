# Plugin contracts (`herdr-plugins.<name>/vN`)

One Markdown document per plugin contract. Contracts are versioned;
breaking changes require a new contract id (`/v2`), additive fields
and commands extend v1 in place.

Cross-plugin surface contracts that are not tied to a single plugin's
data live here too: `tui/v1.md` (`herdr-plugins.tui/v1`) is the shared
interactive-terminal-surface contract for program #228 (ADRs
0031–0033), and `tui/surfaces-v1.md` (`herdr-plugins.tui-surfaces/v1`)
norms the in-screen information architecture — panel kinds, bands,
focus, pointer operation, narrow-width degradation — for program #392
(ADR-0038). `tui/surfaces-v2.md` (`herdr-plugins.tui-surfaces/v2`)
supersedes it for new work and migrations: it separates herdr auxiliary
placement (split beside agent panes, narrow-first) from the in-surface
IA, which follows the hoxay GUI operation model (direct buttons, input
fields, menus, state representations) with per-plugin composition —
program #392 scope revision (ADR-0039). `tui/visual-v2.md` is the
canonical TUI visual/IA/operation specification: per-surface
composition archetypes, shared semantic elements and measurement
rules, theme contrast floors on all painted surfaces, and normative
per-screen wireframes for every plugin surface (supersedes
`tui/visual-v1.md`; amended to v2.1 by the #549 independent visual
review).

## Shared conventions

### Session key (`hostname + canonical socket path`)

Plugins that namespace per-session state (inbox organize marks,
projects run records, handoff staleness, automations schedules, …)
discriminate sessions by `<hostname> <canonical socket path>`, where
the canonical socket path resolves every symlink in the path
(`std::fs::canonicalize` semantics: `/var/tmp/…` and
`/private/var/tmp/…` are the same key on macOS). A socket path that
does not exist falls back to lexical absolute normalization.

Runtime note (#321): the shared `canonicalSocketPath`
(`crates/herdr-client`; the legacy TS `packages/herdr-client` was
retired in #376) canonicalizes the parent directory and
re-appends the basename — byte-identical output for socket paths,
which are never symlinks themselves.

Consequence: session-keyed state is only visible to implementations
that canonicalize identically. The frozen `release-0-12-0` TS rollback
target predates this fix and keeps the lexical spelling on symlinked
prefixes, so organize/tracker state written there is not visible to
canonicalizing implementations (and vice versa) in those environments.
Normal `~/.config`/`~/.local/state` prefixes without symlinks are
unaffected.

## Capability advertisement policy

Every CLI plugin's `capability` document advertises its command
surface in `commands` and, since #224, the subset that mutates state
in `mutation_commands` — commands that write herdr state, plugin
state, or external systems (read-only queries are excluded; daemon
commands like `watch`/`tick` are included because they mutate on
every pass). Subcommand-scoped mutations use the `"<cmd> <sub>"`
form (e.g. `"repos add"`, `"config set-default-model"`). Clients
must treat `mutation_commands` as a conservative superset: a listed
command may still be read-mostly (`handoff status` reconciles only
when a `delivered` record exists), and an unlisted command never
mutates. Plugins whose surface is not a per-feature CLI (currently
`mcp`, a stdio MCP server) document their equivalent gating fields
instead — see `mcp-v1.md`.

### `command_metadata` (additive, #263 → shared policy #297/C1)

CLI plugins SHOULD advertise per-command metadata in the capability
document's `command_metadata` object, keyed by the same command names
as `commands`/`mutation_commands` (subcommand-scoped mutations use the
`"<cmd> <sub>"` form, e.g. `"repos add"`). Each entry is
`{ kind, idempotent?, coalesce?, freshness?, invalidation? }`:

- `kind`: `"read"` or `"mutation"` — MUST agree with
  `mutation_commands` membership (`mutation` ⇔ listed).
- `idempotent`: `true` when a repeated identical invocation converges
  to the same state. **Daemon-class commands omit the field** —
  long-running/watch commands are excluded from retry semantics.
- `coalesce`: `true` when concurrent identical invocations may be
  merged (pure reads, cheap recomputes).
- `freshness`: `"event-driven"` (state changes arrive via events) or
  `"snapshot-consistent"` (each call re-reads a consistent snapshot).
- `invalidation`: `"pull"` when consumers should re-read after a
  `transitions`-style event feed rather than cache.

Consumers MUST treat the whole section as optional: absent ⇒
conservative defaults (`kind` from `mutation_commands`, no
idempotent/coalesce/freshness guarantees). Plugins adopt the field
per-ticket; an adopting plugin MUST cover every `commands` entry
(including `"<cmd> <sub>"` keys for subcommand-scoped mutations) and
assert coverage in its contract test. `mcp` has no per-feature CLI
and documents its equivalent gating per tool (`access`/`read_only`)
in `mcp-v1.md` instead — consumers must not expect
`command_metadata` there.
