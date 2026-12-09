import { afterAll, describe, expect, test } from "bun:test";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { pluginBinary } from "../harness/plugin-bin";
import { herdrSocketEndpoint, testEnv } from "../harness/test-env";

/**
 * MCP stdio conformance harness — Phase A (#297/C2, wave3 doc §2.3).
 *
 * Black-box over the `serve` argv/stdio contract so it survives
 * implementation changes: newline-delimited JSON-RPC 2.0 against the
 * shipped native binary with a minimal fake herdr socket. Covers the
 * official `modelcontextprotocol/conformance` scenario classes that
 * apply to a stdio server:
 *
 *  - initialize / version negotiation matrix (every supported revision
 *    + honest negotiate-down for unsupported ones)
 *  - ping, tools/list, tools/call, resources/list, resources/read
 *  - JSON-RPC wire schema on every response (jsonrpc/id/result|error)
 *  - protocol error codes (-32700/-32601/-32602)
 *  - tools/list hygiene vs spec rules: name format, deterministic
 *    ordering, inputSchema shape (G3)
 *  - access-level denial (read-only refuses mutations pre-dispatch)
 *  - committed tool catalog drift check (G4):
 *    `plugins/mcp/tool-catalog.json` must equal live `tools/list`
 *
 * Phase B (official `modelcontextprotocol/conformance` runner in CI)
 * remains a follow-up; this suite is the in-repo anchor it builds on.
 */

const dirs: string[] = [];
const cleanups: (() => Promise<void> | void)[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "mcp-conf-"));
  dirs.push(dir);
  return dir;
}

afterAll(async () => {
  for (const c of cleanups.splice(0)) await c();
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

// --- minimal fake herdr -------------------------------------------------------
// Only the methods the conformance legs touch: session.snapshot (read
// tools), agent.list, events.subscribe (hub startup). Everything else
// answers an empty result — honest "no data", never fabricated.

interface FakeHerdr {
  socketPath: string;
  close: () => Promise<void>;
}

async function fakeHerdr(): Promise<FakeHerdr> {
  const socketPath = path.join(tempDir(), "fake-herdr.sock");
  const snapshot = {
    snapshot: {
      session: { name: "mcp-conformance" },
      workspaces: [],
      tabs: [],
      panes: [],
      agents: [],
    },
  };
  const server = net.createServer((conn) => {
    conn.on("error", () => {});
    let buffer = "";
    conn.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      let newline = buffer.indexOf("\n");
      while (newline !== -1) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        newline = buffer.indexOf("\n");
        if (!line.trim()) continue;
        let message: { id?: unknown; method?: string };
        try {
          message = JSON.parse(line);
        } catch {
          continue;
        }
        if (message.id === undefined || message.id === null) continue;
        let result: unknown = {};
        switch (message.method) {
          case "session.snapshot":
            result = snapshot;
            break;
          case "agent.list":
            result = { agents: [] };
            break;
          case "events.subscribe":
            result = { started: true };
            break;
          default:
            result = {};
        }
        conn.write(`${JSON.stringify({ id: message.id, result })}\n`);
      }
    });
  });
  await new Promise<void>((resolveListen, rejectListen) => {
    server.once("error", rejectListen);
    server.listen(herdrSocketEndpoint(socketPath), () => resolveListen());
  });
  cleanups.push(async () => {
    await new Promise<void>((r) => server.close(() => r()));
  });
  return {
    socketPath,
    close: () => new Promise((r) => server.close(() => r())),
  };
}

// --- JSON-RPC stdio client -----------------------------------------------------

interface RpcResponse {
  jsonrpc?: string;
  id?: number | string | null;
  result?: unknown;
  error?: { code: number; message: string; data?: unknown };
}

function serveClient(args: string[]): {
  request: (method: string, params?: unknown, id?: number | string) => Promise<RpcResponse>;
  notify: (method: string, params?: unknown) => void;
  raw: (line: string) => Promise<RpcResponse | null>;
  close: () => Promise<void>;
} {
  const proc = Bun.spawn([pluginBinary("mcp"), "serve", ...args], {
    env: testEnv(),
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  const stdin = proc.stdin as unknown as { write(d: string): void; end(): void };
  let buffer = "";
  const waiters = new Map<number | string, (res: RpcResponse) => void>();
  const rawWaiters: Array<(res: RpcResponse | null) => void> = [];
  let nextId = 1;
  void (async () => {
    const reader = proc.stdout.getReader();
    const decoder = new TextDecoder();
    for (;;) {
      const { done, value } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      let newline = buffer.indexOf("\n");
      while (newline !== -1) {
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        newline = buffer.indexOf("\n");
        if (!line) continue;
        let message: RpcResponse;
        try {
          message = JSON.parse(line);
        } catch {
          continue;
        }
        const waiter = waiters.get(message.id ?? -1);
        if (waiter) {
          waiters.delete(message.id ?? -1);
          waiter(message);
          continue;
        }
        const raw = rawWaiters.shift();
        if (raw) raw(message);
      }
    }
    for (const w of waiters.values()) w({ error: { code: -1, message: "server closed" } });
    waiters.clear();
    for (const w of rawWaiters.splice(0)) w(null);
  })();
  const send = (line: string) => stdin.write(`${line}\n`);
  return {
    request(method, params, id) {
      const requestId = id ?? nextId++;
      const promise = new Promise<RpcResponse>((resolvePromise) => {
        waiters.set(requestId, resolvePromise);
      });
      send(JSON.stringify({ jsonrpc: "2.0", id: requestId, method, params }));
      return promise;
    },
    notify(method, params) {
      send(JSON.stringify({ jsonrpc: "2.0", method, params }));
    },
    raw(line) {
      return new Promise<RpcResponse | null>((resolvePromise) => {
        rawWaiters.push(resolvePromise);
        send(line);
      });
    },
    async close() {
      stdin.end();
      await proc.exited;
    },
  };
}

// --- wire-schema assertions -----------------------------------------------------

const JSONRPC_ID = /^[A-Za-z0-9_.-]{1,128}$/;

function expectWireShape(res: RpcResponse, sentId: number | string) {
  expect(res.jsonrpc).toBe("2.0");
  expect(res.id).toBe(sentId);
  const hasResult = res.result !== undefined;
  const hasError = res.error !== undefined;
  expect(hasResult !== hasError).toBe(true);
  if (hasError) {
    expect(typeof res.error?.code).toBe("number");
    expect(typeof res.error?.message).toBe("string");
  }
}

interface McpTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  annotations?: Record<string, unknown>;
}

async function toolsList(client: ReturnType<typeof serveClient>): Promise<McpTool[]> {
  const res = await client.request("tools/list", {}, "tl");
  expectWireShape(res, "tl");
  const result = res.result as { tools?: McpTool[] };
  expect(Array.isArray(result.tools)).toBe(true);
  return result.tools ?? [];
}

// --- suite -----------------------------------------------------------------------

describe("mcp stdio conformance (#297/C2 Phase A)", () => {
  test("initialize negotiates every supported protocol revision", async () => {
    const fake = await fakeHerdr();
    const supported = ["2024-10-07", "2024-11-05", "2025-03-26", "2025-06-18"];
    for (const version of supported) {
      const client = serveClient(["--socket", fake.socketPath]);
      const res = await client.request(
        "initialize",
        {
          protocolVersion: version,
          capabilities: {},
          clientInfo: { name: "conformance", version: "0.0.0" },
        },
        `init-${version}`,
      );
      expectWireShape(res, `init-${version}`);
      const result = res.result as {
        protocolVersion?: string;
        serverInfo?: { name?: string };
        capabilities?: { tools?: unknown };
      };
      expect(result.protocolVersion).toBe(version);
      expect(result.serverInfo?.name).toBe("rebuildup.mcp");
      expect(result.capabilities?.tools).toBeDefined();
      await client.close();
    }
  });

  test("initialize negotiates down honestly for unsupported revisions", async () => {
    const fake = await fakeHerdr();
    for (const requested of ["2025-11-25", "2026-07-28", "bogus", ""]) {
      const client = serveClient(["--socket", fake.socketPath]);
      const res = await client.request(
        "initialize",
        { protocolVersion: requested, capabilities: {} },
        `init-${requested || "empty"}`,
      );
      expectWireShape(res, `init-${requested || "empty"}`);
      const result = res.result as { protocolVersion?: string };
      expect(result.protocolVersion).toBe("2025-06-18");
      await client.close();
    }
    // Missing protocolVersion falls back to newest supported.
    const client = serveClient(["--socket", fake.socketPath]);
    const res = await client.request("initialize", { capabilities: {} }, "init-none");
    expectWireShape(res, "init-none");
    expect((res.result as { protocolVersion?: string }).protocolVersion).toBe("2025-06-18");
    await client.close();
  });

  test("ping returns an empty result", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const res = await client.request("ping", {}, "ping-1");
    expectWireShape(res, "ping-1");
    expect(res.result).toEqual({});
    await client.close();
  });

  test("tools/list is deterministic and spec-hygienic", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const first = await toolsList(client);
    const second = await toolsList(client);
    expect(second).toEqual(first);
    expect(first.length).toBeGreaterThan(0);
    for (const tool of first) {
      expect(tool.name).toMatch(JSONRPC_ID);
      expect(typeof tool.description).toBe("string");
      expect(tool.description.length).toBeGreaterThan(0);
      const schema = tool.inputSchema as Record<string, unknown>;
      expect(schema.type).toBe("object");
      expect(schema.properties).toBeTypeOf("object");
      expect(Array.isArray(schema.required)).toBe(true);
      expect(schema.additionalProperties).toBe(false);
    }
    await client.close();
  });

  test("tools/list matches the committed tool catalog", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const live = await toolsList(client);
    await client.close();
    const catalogPath = path.join(
      import.meta.dir,
      "..",
      "..",
      "plugins",
      "mcp",
      "tool-catalog.json",
    );
    expect(existsSync(catalogPath)).toBe(true);
    const catalog = JSON.parse(readFileSync(catalogPath, "utf8")) as {
      tools?: McpTool[];
    };
    // Regenerate with: bun scripts/mcp-tool_catalog.ts
    expect(catalog.tools).toEqual(live);
  });

  test("tools/call herdr_capability returns the contract envelope", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const res = await client.request(
      "tools/call",
      { name: "herdr_capability", arguments: {} },
      "call-cap",
    );
    expectWireShape(res, "call-cap");
    const result = res.result as {
      isError?: boolean;
      structuredContent?: { ok?: boolean; result?: { contract?: string; plugin?: string } };
      content?: Array<{ type: string; text: string }>;
    };
    expect(result.isError).not.toBe(true);
    const sc = result.structuredContent;
    expect(sc?.ok).toBe(true);
    expect(sc?.result?.contract).toBe("herdr-plugins.mcp/v1");
    expect(sc?.result?.plugin).toBe("rebuildup.mcp");
    // content[0].text is the JSON rendering of the same document.
    expect(result.content?.[0]?.type).toBe("text");
    const rendered = JSON.parse(result.content?.[0]?.text ?? "{}") as {
      ok?: boolean;
      result?: { plugin?: string };
    };
    expect(rendered.ok).toBe(true);
    expect(rendered.result?.plugin).toBe("rebuildup.mcp");
    await client.close();
  });

  test("tools/call read tool over the fake socket", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const res = await client.request(
      "tools/call",
      { name: "session_snapshot", arguments: {} },
      "call-snap",
    );
    expectWireShape(res, "call-snap");
    const result = res.result as {
      isError?: boolean;
      structuredContent?: { ok?: boolean; result?: { snapshot?: { session?: { name?: string } } } };
    };
    expect(result.isError).not.toBe(true);
    expect(result.structuredContent?.ok).toBe(true);
    expect(result.structuredContent?.result?.snapshot?.session?.name).toBe("mcp-conformance");
    await client.close();
  });

  test("read-only access level denies mutations before dispatch", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const res = await client.request(
      "tools/call",
      { name: "agent_prompt", arguments: { target: "pane-1", text: "hi" } },
      "call-denied",
    );
    expectWireShape(res, "call-denied");
    const result = res.result as {
      isError?: boolean;
      structuredContent?: {
        ok?: boolean;
        error?: { code?: string; details?: { required?: string; negotiated?: string } };
      };
    };
    expect(result.isError).toBe(true);
    expect(result.structuredContent?.ok).toBe(false);
    expect(result.structuredContent?.error?.code).toBe("capability_denied");
    expect(result.structuredContent?.error?.details?.required).toBe("supervised");
    expect(result.structuredContent?.error?.details?.negotiated).toBe("read-only");
    await client.close();
  });

  test("tools/call unknown tool and bad arguments are tool-level errors", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const unknown = await client.request(
      "tools/call",
      { name: "no_such_tool", arguments: {} },
      "call-unknown",
    );
    expectWireShape(unknown, "call-unknown");
    const unknownResult = unknown.result as {
      isError?: boolean;
      structuredContent?: { ok?: boolean; error?: { code?: string } };
    };
    expect(unknownResult.isError).toBe(true);
    expect(unknownResult.structuredContent?.error?.code).toBe("invalid_params");

    const badArgs = await client.request(
      "tools/call",
      { name: "session_snapshot", arguments: "not-an-object" },
      "call-badargs",
    );
    expectWireShape(badArgs, "call-badargs");
    const badArgsResult = badArgs.result as {
      isError?: boolean;
      structuredContent?: { error?: { code?: string } };
    };
    expect(badArgsResult.isError).toBe(true);
    expect(badArgsResult.structuredContent?.error?.code).toBe("invalid_params");
    await client.close();
  });

  test("resources surface is honestly empty", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    const list = await client.request("resources/list", {}, "res-list");
    expectWireShape(list, "res-list");
    expect((list.result as { resources?: unknown[] }).resources).toEqual([]);

    const read = await client.request(
      "resources/read",
      { uri: "rebuildup.mcp://anything" },
      "res-read",
    );
    expectWireShape(read, "res-read");
    expect(read.error?.code).toBe(-32602);
    await client.close();
  });

  test("protocol errors: parse, invalid request, method not found, bad params", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);

    const parse = await client.raw("{not json");
    expect(parse?.error?.code).toBe(-32700);

    // Request with no `method` field → -32600 invalid request.
    const noMethod = await client.raw(JSON.stringify({ jsonrpc: "2.0", id: "m-nomethod" }));
    expectWireShape(noMethod as RpcResponse, "m-nomethod");
    expect(noMethod?.error?.code).toBe(-32600);

    const unknown = await client.request("bogus/method", {}, "m-404");
    expectWireShape(unknown, "m-404");
    expect(unknown.error?.code).toBe(-32601);

    const missingName = await client.request("tools/call", { arguments: {} }, "m-noname");
    expectWireShape(missingName, "m-noname");
    expect(missingName.error?.code).toBe(-32602);

    const notObject = await client.raw(
      JSON.stringify({ jsonrpc: "2.0", id: "m-arr", method: "ping", params: [1] }),
    );
    // params non-object is tolerated as {} by the server → ping result.
    expectWireShape(notObject as RpcResponse, "m-arr");
    await client.close();
  });

  test("notifications get no response and do not corrupt the stream", async () => {
    const fake = await fakeHerdr();
    const client = serveClient(["--socket", fake.socketPath]);
    // notifications/initialized is ignored per contract; the next
    // response on the wire must belong to the following request id.
    client.notify("notifications/initialized", {});
    client.notify("notifications/cancelled", { requestId: 999 });
    const res = await client.request("ping", {}, "after-notify");
    expectWireShape(res, "after-notify");
    await client.close();
  });
});
