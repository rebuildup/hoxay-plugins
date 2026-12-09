# mcp

Let agents that herdr did not start — terminal Claude Code, IDE
agents, bots — work with your herdr sessions. `rebuildup.mcp` is a
local stdio MCP server exposing herdr sessions, plugin contracts,
tools, and events, gated by explicit access levels (ADR-0025).

- Plugin ID: `rebuildup.mcp` · contract `herdr-plugins.mcp/v1` (stable)
- Install: `herdr plugin install rebuildup/hoxay-plugins/plugins/mcp`
- Runtime: committed prebuilt native binary (`bin/mcp`, Rust);
  macOS arm64 verified. Prereqs: herdr ≥ 0.9.0.

## Client spawns server; access level gates everything

![MCP access model](../../docs/readme-assets/mcp/access.svg)

*Model diagram — the MCP client selects a session explicitly and
negotiates `read-only < supervised < full`; below-level calls fail
`capability_denied` before dispatch.*

- Protocol: newline-delimited JSON-RPC 2.0 over stdio —
  `initialize`/`tools/list`/`tools/call`/`resources/*` plus
  `events_subscribe`/`events_poll`/`events_wait`/`events_unsubscribe`
  (in-process subscriptions over herdr `events.subscribe`, with
  structured `gap`/`resync` notices).
- stdout is protocol-only; diagnostics go to stderr; exits on stdin
  EOF.
- Session resolution: `--socket` > `--session`/`HERDR_SESSION` >
  `HERDR_SOCKET_PATH` > default socket. Pane env vars are ignored —
  an MCP client is not a pane.
- Remote/HTTP/OAuth: out of v1 scope — herdr has no inbound surface
  (herdrdev/herdr#6199); no bespoke public server is built.

## Try it

```json
{
  "mcpServers": {
    "herdr": {
      "command": "/path/to/plugins/mcp/bin/mcp",
      "args": ["serve", "--session", "my-session", "--access-level", "read-only"]
    }
  }
}
```

```bash
./bin/mcp capability --session my-session
./bin/mcp serve --session my-session --access-level supervised
```

`capability` reports `resolved_session`, surfaces, tools with
per-level availability, per-plugin availability, and upstream gaps.

## Surfaces

- **Interactive TUI**: `rebuildup.mcp.open` — **diagnostics only**;
  the stdio server is never screen-ified (ADR-0025/0033). Renders the
  capability document: session resolution + reachability, access
  levels, tool table with per-level availability, plugin availability,
  error codes, upstream gaps. Every read goes through the plugin's own
  `capability` CLI so CLI/MCP/TUI cannot drift.

Full contract: `docs/contracts/access/mcp-v1.md` · spec `docs/specs/access/mcp.md` ·
upstream inventory `docs/research/mcp/upstream-inventory.md`.
