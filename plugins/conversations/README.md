# conversations

Turn provider transcripts into searchable conversation data — without
touching PTY text. `rebuildup.conversations` indexes the transcripts
that claude, codex, and opencode already write, normalizes them into
structured events bound to herdr pane identity, and serves
history / search / usage reads. Every plugin that needs "what did this
agent actually say" reads this index.

- Plugin ID: `rebuildup.conversations` · contract
  `herdr-plugins.conversations/v1`
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/conversations`
- Runtime: committed prebuilt native binary (`bin/conversations`, Rust).
  No Bun required. Verified platform: macOS arm64.
- Prereqs: herdr ≥ 0.9.0. `index`/`refresh` need a reachable herdr
  session; `sessions --offline`, `history`, `search`, `usage`, `show`
  work without one (live-binding checks degrade to `live: null`).

## How transcripts become events

![Conversations pipeline](../../docs/readme-assets/conversations/pipeline.svg)

*Model diagram — provider-owned transcript stores are read, never PTY
scrollback; indexing is incremental and skipped transcripts report
explicit reasons.*

- Sources: claude `~/.claude/projects/**.jsonl`, codex rollout JSONL
  under `$CODEX_HOME/sessions`, opencode SQLite opened read-only.
- Resolution follows the T3 `usageTranscriptReader` model:
  `agent_session` id + pane `cwd` + provider-known directories.
- Incremental: byte-offset cursor + FNV-1a rewrite guard; only
  newline-terminated lines commit. State lives only under
  `HERDR_PLUGIN_STATE_DIR` (single-writer lock + atomic rename).
- Every event carries host/session/pane identity, `agent_session`,
  `state_change_seq`, `turn_index`; assistant events carry `model` +
  `usage` fields for downstream consumers like `rebuildup.usage`.

## Try it

```bash
./bin/conversations index          # or refresh (alias)
./bin/conversations sessions       # indexed transcripts + live binding
./bin/conversations history --pane PANE --limit 50
./bin/conversations search "deploy" --provider claude
./bin/conversations usage --pane PANE   # usage-carrying events
./bin/conversations show <event-id>
```

`index` reports `{indexed, skipped}` — skipped entries carry explicit
reasons (`unsupported_provider`, `transcript_missing`, …). `sessions`
flags `stale`/`stale_reason` when a pane id was reused by a different
agent generation. All reads page with opaque cursors and never
fabricate missing data.

Full contract: `docs/contracts/activity/conversations-v1.md` · spec
`docs/specs/activity/conversations.md` · ADR-0012.

## Surfaces

- **Interactive TUI**: `rebuildup.conversations.open` — a read-mostly
  browser (sessions → history, search, reload). `i` reindexes, gated
  on `capability.mutation_commands` + confirm dialog.
- **Consumers**: `rebuildup.usage` aggregates this index through the
  public contract; `rebuildup.handoff` payloads reference
  conversation sessions.
