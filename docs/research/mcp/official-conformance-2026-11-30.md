# MCP official conformance runner — Phase B result (Issue #297, RC `a8ff95e`+)

Date: 2026-11-30. Runner: `@modelcontextprotocol/conformance@0.1.16`
(`npx`), server under test: real `plugins/mcp/bin/mcp serve`
(`rebuildup.mcp` v0.7.0, contract `herdr-plugins.mcp/v1`).

## Transport gap and shim

The official runner only supports **Streamable HTTP** (`server --url`);
stdio support is an open upstream request
(`modelcontextprotocol/conformance#258`). `rebuildup.mcp serve` is
stdio-only by contract (mcp-v1: "local stdio only, no bespoke public
server"), so Phase B required a transport adapter.

`scripts/mcp-http_shim.ts` is a **test-only** shim: a minimal
Streamable HTTP endpoint that forwards every JSON-RPC message
verbatim to a persistent `mcp serve` process and relays responses.
It implements no MCP semantics itself and is not shipped in any
payload. Reproduce:

```bash
bun scripts/mcp-http_shim.ts --port 3939
npx @modelcontextprotocol/conformance@latest server \
  --url http://127.0.0.1:3939/mcp --suite active --spec-version 2025-06-18
```

## Result — negotiated version 2025-06-18

`--spec-version 2025-06-18` (our newest supported revision per
`SUPPORTED_PROTOCOL_VERSIONS`): **6 scenario groups pass, 20 fail**.
Unfiltered `--suite active` additionally runs 2025-11-25/draft
scenarios: 7 pass / 23 fail (the delta is out-of-version scenarios).

### Passing (implemented surface — all green)

| Scenario | Covers |
| --- | --- |
| server-initialize | initialize handshake, protocolVersion negotiation, serverInfo |
| ping | `ping` → `{}` |
| tools-list | tool catalog shape (name/description/inputSchema/annotations) |
| tools-call-simple-text | `tools/call` content shape (passes via error-path text content — see note) |
| tools-call-error | `isError: true` + text content on tool failure |
| resources-list | empty resource list is spec-valid |

Note: `tools-call-simple-text`/`tools-call-error` call fixture tools
(`test_simple_text`, `test_error_handling`) the server does not
implement; both pass because our unknown-tool path returns a
spec-shaped `isError` tool result with text content — coincidental
but honest evidence of the error contract.

### Failing — all attributable to intentionally undeclared capabilities or fixture tools

Every failure is a scenario that requires a capability our v1
contract deliberately does not declare (`capabilities` advertises
`tools` only) or a fixture tool the suite assumes SDK reference
servers provide:

- **Undeclared capability methods** → `-32601 method not found`:
  `logging/setLevel` (no logging capability), `completion/complete`
  (no completions), `prompts/list`+`prompts/get-*` (no prompts).
  Per MCP spec, servers implement only declared capabilities;
  method-not-found is the correct response.
- **Fixture resources**: `resources-read-*`, `resources-templates-*`,
  `resources-subscribe/unsubscribe` expect `test://` fixture
  resources; we expose none (`resources/list` → `[]` passed).
- **Fixture tools / advanced tool features**:
  `tools-call-image|audio|embedded-resource|mixed-content` (rich
  content fixtures), `tools-call-with-logging|progress|sampling|
  elicitation` (server→client requests we do not implement).
- **2025-11-25+ only** (excluded by `--spec-version`): elicitation
  SEP scenarios, SSE streaming scenarios, `dns-rebinding-protection`,
  `json-schema-2020-12` — outside our version matrix by design
  (mcp-v1 decision record).

**No failure indicates a defect in the implemented protocol
surface.** All checks covering initialize negotiation, ping,
tools/list schema, tools/call result/error shaping, and
resources/list pass.

## Decision record

- Phase B is **executed**: official runner against the real server
  via the test-only HTTP shim. Raw results reproducible via the
  command above; per-check JSON under the runner's `results/` output.
- The suite is fixture-oriented (SDK conformance model): scenarios
  assume reference `test_*` tools and full capability surface. For a
  domain server with a deliberately narrow v1 contract (tools only,
  read-only default, no prompts/resources/completions/logging),
  capability-scoped failures are expected and are **not** interop
  defects. Our in-repo harness (`tests/mcp/conformance.test.ts`,
  12 scenarios incl. version matrix / wire schema / error codes /
  access-level denial / catalog drift) remains the authoritative
  contract gate in CI.
- Adding fixture tools or optional capabilities solely to satisfy
  the official suite was **rejected**: it would widen the shipped
  surface for test cosmetics and violate the v1 minimal-contract
  decision (mcp-v1, wave3 doc G5 zero-dep posture).
- If a future contract revision adopts prompts/resources/logging or
  2025-11-25+ transport features, re-run this procedure; the shim
  remains valid for stdio servers.
