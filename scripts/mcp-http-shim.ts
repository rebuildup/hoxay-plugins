#!/usr/bin/env bun
// Test-only Streamable-HTTP -> stdio JSON-RPC shim (#297 Phase B).
//
// `rebuildup.mcp serve` speaks newline-delimited JSON-RPC on stdio
// (contract herdr-plugins.mcp/v1). The official
// modelcontextprotocol/conformance runner only speaks Streamable HTTP
// (`server --url`), and its stdio support is an open upstream request
// (modelcontextprotocol/conformance#258). This shim exposes the real
// `serve` process over a minimal Streamable HTTP endpoint so the
// official suite can exercise the actual shipped protocol handler.
//
// It is dev tooling only: not shipped, not a plugin payload, and it
// implements no MCP semantics of its own — every request is forwarded
// verbatim to `bin/mcp serve` and every response is relayed back.
//
// Usage:
//   bun scripts/mcp-http-shim.ts [--port 3939] [--socket PATH]
//   npx @modelcontextprotocol/conformance server \
//     --url http://127.0.0.1:3939/mcp --suite active

const PLUGIN_BIN = new URL("../plugins/mcp/bin/mcp", import.meta.url).pathname;

function arg(flag: string, fallback: string): string {
  const i = process.argv.indexOf(flag);
  return i >= 0 ? (process.argv[i + 1] ?? fallback) : fallback;
}

const port = Number(arg("--port", "3939"));
const socketPath = arg("--socket", "");
const accessLevel = arg("--access-level", "read-only");

// One persistent serve process = one MCP "session". The server is
// stateless across requests (session target fixed at start), so a
// single process covers the whole conformance run.
const child = Bun.spawn(
  [
    PLUGIN_BIN,
    "serve",
    "--access-level",
    accessLevel,
    ...(socketPath ? ["--socket", socketPath] : []),
  ],
  {
    stdin: "pipe",
    stdout: "pipe",
    stderr: "inherit",
  },
);

// Response correlation: JSON-RPC ids may be string or number.
type Pending = { resolve: (v: unknown) => void; timer: Timer };
const pending = new Map<string, Pending>();

const reader = child.stdout.getReader();
const decoder = new TextDecoder();
let buf = "";

function keyOf(id: unknown): string {
  return typeof id === "string" ? `s:${id}` : `n:${String(id)}`;
}

(async () => {
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    buf += decoder.decode(value, { stream: true });
    for (;;) {
      const nl = buf.indexOf("\n");
      if (nl < 0) break;
      const line = buf.slice(0, nl).trim();
      buf = buf.slice(nl + 1);
      if (!line) continue;
      let msg: { id?: unknown };
      try {
        msg = JSON.parse(line);
      } catch {
        continue; // protocol-only stdout; non-JSON lines are diagnostics
      }
      if (msg.id === undefined || msg.id === null) continue; // notification
      const p = pending.get(keyOf(msg.id));
      if (p) {
        pending.delete(keyOf(msg.id));
        clearTimeout(p.timer);
        p.resolve(msg);
      }
      // Server-initiated requests (sampling etc.) are not expected; the
      // server does not implement them, so unmatched ids are dropped.
    }
  }
  // Child exited: fail all pending.
  for (const [k, p] of pending) {
    pending.delete(k);
    clearTimeout(p.timer);
    p.resolve({
      jsonrpc: "2.0",
      id: null,
      error: { code: -32603, message: "serve process exited" },
    });
  }
})();

function forward(line: string): Promise<unknown> {
  return new Promise((resolve) => {
    // Parse just enough to correlate the response.
    let id: unknown;
    try {
      id = JSON.parse(line).id;
    } catch {
      resolve(null);
      return;
    }
    if (id === undefined || id === null) {
      // Notification/response: forward, no reply expected.
      child.stdin.write(line + "\n");
      child.stdin.flush();
      resolve(null);
      return;
    }
    const k = keyOf(id);
    const timer = setTimeout(() => {
      if (pending.delete(k)) resolve(null);
    }, 15000);
    pending.set(k, { resolve, timer });
    child.stdin.write(line + "\n");
    child.stdin.flush();
  });
}

const json = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  });

Bun.serve({
  port,
  async fetch(req) {
    const url = new URL(req.url);
    if (url.pathname !== "/mcp") return new Response("not found", { status: 404 });

    if (req.method === "GET") {
      // Standalone SSE stream: our server never initiates messages.
      return new Response("method not allowed", { status: 405 });
    }
    if (req.method === "DELETE") {
      return new Response(null, { status: 200 });
    }
    if (req.method !== "POST") {
      return new Response("method not allowed", { status: 405 });
    }

    let payload: unknown;
    try {
      payload = await req.json();
    } catch {
      return json(
        { jsonrpc: "2.0", id: null, error: { code: -32700, message: "parse error" } },
        400,
      );
    }

    const messages = Array.isArray(payload) ? payload : [payload];
    const isBatch = Array.isArray(payload);
    const replies = await Promise.all(messages.map((m) => forward(JSON.stringify(m))));
    const responses = replies.filter((r) => r !== null);

    if (responses.length === 0) {
      return new Response(null, { status: 202 });
    }
    return json(isBatch ? responses : responses[0]);
  },
});

console.log(`[mcp-http-shim] http://127.0.0.1:${port}/mcp -> ${PLUGIN_BIN} serve (stdio)`);
