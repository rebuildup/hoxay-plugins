import { afterAll, describe, expect, test } from "bun:test";
import { spawnSync, type Subprocess } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { herdrSocketEndpoint, testEnv } from "./helpers/test-env";
import { mcpBinary } from "./helpers/mcp-bin";

/**
 * Contract tests for the NATIVE rebuildup.mcp plugin (Issue #332,
 * ADR-0035). The binary under test is resolved by {@link mcpBinary}:
 * committed `plugins/mcp/bin/mcp` prebuilt, then cargo
 * `target/{debug,release}` outputs.
 *
 * Coverage mirrors the retired TS suites (mcp-server.test.ts,
 * mcp-events.test.ts, mcp-mutations.test.ts, mcp-tui.test.ts) at the
 * public-CLI/stdio boundary: capability/usage, the newline JSON-RPC
 * server (initialize/ping/tools/resources), read tools over a fake
 * herdr socket, sibling-plugin tools over echo fixtures, access-level
 * gating, the in-process events hub (subscribe/poll/wait/unsubscribe,
 * gap+resync notices), and the non-TTY `tui` fallback + `open` action.
 * No real herdr session is touched.
 */

const dirs: string[] = [];
const cleanups: (() => Promise<void> | void)[] = [];

function tempDir(): string {
  const dir = mkdtempSync(path.join(tmpdir(), "mcp-native-"));
  dirs.push(dir);
  return dir;
}

afterAll(async () => {
  for (const c of cleanups.splice(0)) await c();
  for (const dir of dirs) rmSync(dir, { recursive: true, force: true });
});

// --- fixture sibling plugins -------------------------------------------------
//
// mcp resolves siblings at ../<dir> relative to HERDR_PLUGIN_ROOT. Each
// fixture echoes its argv so the tools/* → CLI flag mapping is asserted
// verbatim; HERDR_FIXTURE_FAIL switches a fixture into the stderr-failure
// mode (inherited by the child — not a HERDR_PLUGIN_* var).

const FIXTURE_NAMES: Array<[string, string]> = [
  ["conversations", "rebuildup.conversations"],
  ["git", "rebuildup.git"],
  ["projects", "rebuildup.projects"],
  ["usage", "rebuildup.usage"],
  ["controls", "rebuildup.controls"],
  ["handoff", "rebuildup.handoff"],
];

function fixtureSource(name: string): string {
  return `#!/usr/bin/env bun
const name = ${JSON.stringify(name)};
const argv = process.argv.slice(2);
if (process.env.HERDR_FIXTURE_FAIL === name) {
  process.stderr.write(JSON.stringify({ ok: false, error: { kind: "fixture_stderr", message: name + " stderr failure" } }) + "\\n");
  process.exit(3);
}
process.stdout.write(JSON.stringify({ ok: true, fixture: name, argv }) + "\\n");
`;
}

function writeFixturePlugin(
  pluginsDir: string,
  dir: string,
  pluginId: string,
): void {
  const root = path.join(pluginsDir, dir);
  mkdirSync(path.join(root, "src"), { recursive: true });
  writeFileSync(
    path.join(root, "herdr-plugin.toml"),
    `id = "${pluginId}"\nname = "${dir} fixture"\nversion = "0.0.0"\n`,
  );
  const cliPath = path.join(root, "src", "cli.ts");
  writeFileSync(cliPath, fixtureSource(dir));
  chmodSync(cliPath, 0o755);
}

/** `<tmp>/plugroot/mcp` (HERDR_PLUGIN_ROOT) + sibling fixture plugins. */
function makePlugRoot(): { plugroot: string; mcpRoot: string } {
  const plugroot = path.join(tempDir(), "plugroot");
  const mcpRoot = path.join(plugroot, "mcp");
  mkdirSync(mcpRoot, { recursive: true });
  for (const [dir, id] of FIXTURE_NAMES) {
    writeFixturePlugin(plugroot, dir, id);
  }
  return { plugroot: mcpRoot, mcpRoot };
}

// --- fake herdr socket ---------------------------------------------------------

interface FakeCall {
  method: string;
  params: Record<string, unknown>;
}

interface SubConn {
  id: string;
  subscriptions: Array<Record<string, unknown>>;
  conn: net.Socket;
}

const AGENT = {
  pane_id: "pane-1",
  workspace_id: "ws-1",
  tab_id: "tab-1",
  agent: "claude",
  agent_status: "idle",
  state_change_seq: 7,
  agent_session: { source: "test", agent: "claude", kind: "id", value: "sess-1" },
  cwd: "/tmp/fake-repo",
};

const PANES = [
  { pane_id: "pane-1", workspace_id: "ws-1", tab_id: "tab-1", cwd: "/tmp/fake-repo" },
  { pane_id: "pane-2", workspace_id: "ws-1", tab_id: "tab-1", cwd: "/tmp/fake-repo" },
  { pane_id: "pane-3", workspace_id: "ws-2", tab_id: "tab-2", cwd: "/tmp/fake-repo2" },
];

interface FakeHerdr {
  socketPath: string;
  calls: FakeCall[];
  subs: SubConn[];
  push: (event: string, data: unknown) => void;
  dropAll: () => void;
  sendSubscriptionError: (code: string, message: string) => void;
  close: () => Promise<void>;
}

async function fakeHerdr(): Promise<FakeHerdr> {
  const socketPath = path.join(tempDir(), "fake-herdr.sock");
  const calls: FakeCall[] = [];
  const subs: SubConn[] = [];
  const conns = new Set<net.Socket>();
  const snapshotPayload = () => ({
    snapshot: {
      session: { name: "mcp-native-session" },
      workspaces: [
        { workspace_id: "ws-1", title: "main" },
        { workspace_id: "ws-2", title: "side" },
      ],
      tabs: [
        { tab_id: "tab-1", workspace_id: "ws-1" },
        { tab_id: "tab-2", workspace_id: "ws-2" },
      ],
      panes: PANES,
      agents: [AGENT],
    },
  });
  const server = net.createServer((conn) => {
    conns.add(conn);
    conn.on("error", () => {});
    conn.on("close", () => conns.delete(conn));
    let buffer = "";
    conn.on("data", (chunk: Buffer) => {
      buffer += chunk.toString("utf8");
      let newline = buffer.indexOf("\n");
      while (newline !== -1) {
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        newline = buffer.indexOf("\n");
        if (!line.trim()) continue;
        const message = JSON.parse(line) as {
          id?: string;
          method?: string;
          params?: Record<string, unknown>;
        };
        const params = message.params ?? {};
        if (message.method === "events.subscribe") {
          subs.push({
            id: message.id ?? "",
            subscriptions: (params.subscriptions ?? []) as Array<
              Record<string, unknown>
            >,
            conn,
          });
          conn.write(
            `${JSON.stringify({ id: message.id, result: { started: true } })}\n`,
          );
          continue;
        }
        calls.push({ method: message.method ?? "", params });
        let result: unknown = {};
        let error: { code: string; message: string } | undefined;
        switch (message.method) {
          case "session.snapshot":
            result = snapshotPayload();
            break;
          case "agent.list":
            result = { agents: [AGENT] };
            break;
          case "agent.get": {
            const target = String(params.target ?? "");
            if (target !== "pane-1" && target !== "claude") {
              error = {
                code: "agent_not_found",
                message: `no agent for target: ${params.target}`,
              };
            } else {
              result = { type: "agent_info", agent: AGENT };
            }
            break;
          }
          case "agent.read":
            result = {
              type: "agent_read",
              read: {
                pane_id: params.target,
                source: params.source ?? "recent",
                format: params.format ?? "text",
                text: "fake scrollback",
                truncated: false,
              },
            };
            break;
          case "plugin.pane.open":
            result = {
              type: "pane_opened",
              pane: { pane_id: "pane-tui-1", plugin_id: params.plugin_id },
            };
            break;
          case "workspace.list":
            result = { workspaces: snapshotPayload().snapshot.workspaces };
            break;
          case "pane.list":
            result = { panes: PANES };
            break;
          default:
            result = {};
        }
        conn.write(
          `${JSON.stringify(error ? { id: message.id, error } : { id: message.id, result })}\n`,
        );
      }
    });
  });
  await new Promise<void>((resolveListen, rejectListen) => {
    server.once("error", rejectListen);
    server.listen(herdrSocketEndpoint(socketPath), () => resolveListen());
  });
  cleanups.push(async () => {
    // Long-lived events.subscribe connections keep server.close()
    // pending; destroy them first.
    for (const conn of conns) conn.destroy();
    await new Promise((r) => server.close(() => r()));
  });
  return {
    socketPath,
    calls,
    subs,
    push(event, data) {
      const line = `${JSON.stringify({ event, data })}\n`;
      for (const sub of subs) {
        if (!sub.conn.destroyed) sub.conn.write(line);
      }
    },
    dropAll() {
      for (const sub of subs.splice(0)) sub.conn.destroy();
    },
    sendSubscriptionError(code, message) {
      for (const sub of subs) {
        if (!sub.conn.destroyed) {
          sub.conn.write(
            `${JSON.stringify({ id: sub.id, error: { code, message } })}\n`,
          );
        }
      }
    },
    close: () => new Promise((resolveClose) => server.close(() => resolveClose())),
  };
}

// --- CLI + MCP stdio helpers ----------------------------------------------------

function cliEnv(extra: Record<string, string> = {}): Record<string, string> {
  return testEnv(extra, { keepEnvPrefixes: ["HERDR_MCP_ROOT_"] });
}

function runCli(args: string[], env: Record<string, string> = {}) {
  return spawnSync(mcpBinary(), args, {
    encoding: "utf8",
    env: cliEnv(env),
    timeout: 30_000,
  });
}

/** Async CLI runner — required when a fake socket server shares this
 * process's event loop (spawnSync would starve it). */
async function runCliAsync(
  args: string[],
  env: Record<string, string> = {},
): Promise<{ status: number | null; stdout: string; stderr: string }> {
  const proc = Bun.spawn([mcpBinary(), ...args], {
    env: cliEnv(env),
    stdin: "ignore",
    stdout: "pipe",
    stderr: "pipe",
  });
  const [stdout, stderr, status] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
    proc.exited,
  ]);
  return { status, stdout, stderr };
}

interface RpcResponse {
  jsonrpc: string;
  id: number | string | null;
  result?: Record<string, unknown>;
  error?: { code: number; message: string; data?: unknown };
}

interface StdinSink {
  write(data: string): void;
  end(): void;
}

/** Spawn `mcp serve` and speak newline-delimited JSON-RPC over stdio. */
function serveClient(
  args: string[],
  env: Record<string, string> = {},
): {
  proc: Subprocess;
  stdin: StdinSink;
  request: (method: string, params?: unknown, id?: number | string) => Promise<RpcResponse>;
  notify: (method: string, params?: unknown) => void;
  raw: (line: string) => void;
  close: () => Promise<void>;
} {
  const proc = Bun.spawn([mcpBinary(), "serve", ...args], {
    env: cliEnv(env),
    stdin: "pipe",
    stdout: "pipe",
    stderr: "pipe",
  });
  const stdin = proc.stdin as unknown as StdinSink;
  let buffer = "";
  const waiters = new Map<number | string, (res: RpcResponse) => void>();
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
        try {
          const message = JSON.parse(line) as RpcResponse;
          const waiter = waiters.get(message.id ?? -1);
          if (waiter) {
            waiters.delete(message.id ?? -1);
            waiter(message);
          }
        } catch {
          /* non-JSON stdout is a protocol violation; surfaced via raw reads */
        }
      }
    }
  })();
  return {
    proc,
    stdin,
    request(method, params, id) {
      const requestId = id ?? nextId++;
      const promise = new Promise<RpcResponse>((resolvePromise) => {
        waiters.set(requestId, resolvePromise);
      });
      stdin.write(
        `${JSON.stringify({ jsonrpc: "2.0", id: requestId, method, params })}\n`,
      );
      return promise;
    },
    notify(method, params) {
      stdin.write(`${JSON.stringify({ jsonrpc: "2.0", method, params })}\n`);
    },
    raw(line) {
      stdin.write(`${line}\n`);
    },
    async close() {
      stdin.end();
      await proc.exited;
    },
  };
}

interface ToolCallResult {
  isError?: boolean;
  structuredContent?: Record<string, unknown>;
  content?: Array<{ type: string; text: string }>;
}

function toolPayload(response: RpcResponse): ToolCallResult {
  expect(response.error).toBeUndefined();
  return response.result as unknown as ToolCallResult;
}

function toolResult(response: RpcResponse): Record<string, unknown> {
  const payload = toolPayload(response);
  expect(payload.isError).not.toBe(true);
  const sc = payload.structuredContent as Record<string, unknown>;
  expect(sc.ok).toBe(true);
  return sc.result as Record<string, unknown>;
}

function toolError(response: RpcResponse): {
  code: string;
  message: string;
  details?: Record<string, unknown>;
} {
  const payload = toolPayload(response);
  expect(payload.isError).toBe(true);
  const sc = payload.structuredContent as {
    ok: boolean;
    error: { code: string; message: string; details?: Record<string, unknown> };
  };
  expect(sc.ok).toBe(false);
  return sc.error;
}

function callTool(
  client: ReturnType<typeof serveClient>,
  name: string,
  args?: Record<string, unknown>,
) {
  return client.request("tools/call", { name, arguments: args ?? {} });
}

// --- Tests -----------------------------------------------------------------------

describe("rebuildup.mcp native CLI", () => {
  test("capability emits the v1 contract envelope", () => {
    const { plugroot } = makePlugRoot();
    const res = runCli(["capability"], { HERDR_PLUGIN_ROOT: plugroot });
    expect(res.status).toBe(0);
    const doc = JSON.parse(res.stdout) as Record<string, unknown>;
    expect(doc.contract).toBe("herdr-plugins.mcp/v1");
    expect(doc.plugin).toBe("rebuildup.mcp");
    expect(doc.version).toBe("0.7.0");
    const tools = doc.tools as Array<Record<string, unknown>>;
    expect(tools.length).toBeGreaterThanOrEqual(20);
    const names = tools.map((t) => t.name);
    expect(names.sort()).toEqual(
      [
        "agent_get",
        "agent_interrupt",
        "agent_list",
        "agent_prompt",
        "agent_read",
        "agent_start",
        "agent_wait",
        "conversations_search",
        "conversations_show",
        "events_poll",
        "events_subscribe",
        "events_unsubscribe",
        "events_wait",
        "git_files",
        "git_log",
        "git_status",
        "handoff_invoke",
        "herdr_capability",
        "pane_list",
        "projects_list",
        "session_snapshot",
        "usage_report",
        "workspace_create",
        "workspace_list",
      ].sort(),
    );
  });

  test("help prints usage; unknown command exits 2", () => {
    const help = runCli(["help"]);
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("mcp capability");
    expect(help.stdout).toContain("mcp serve");
    const bogus = runCli(["bogus"]);
    expect(bogus.status).toBe(2);
    const err = JSON.parse(bogus.stderr) as Record<string, unknown>;
    expect(err.ok).toBe(false);
  });
});

describe("rebuildup.mcp stdio server", () => {
  test("initialize/ping/tools-list/resources over fake socket", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    const init = await client.request("initialize", {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "native-test", version: "0" },
    });
    const initResult = init.result as Record<string, unknown>;
    expect(initResult.protocolVersion).toBe("2025-06-18");
    expect((initResult.serverInfo as Record<string, unknown>).name).toBe(
      "rebuildup.mcp",
    );
    expect(typeof initResult.instructions).toBe("string");

    client.notify("notifications/initialized");
    const ping = await client.request("ping");
    expect(ping.result).toEqual({});

    const tools = await client.request("tools/list");
    const toolList = (tools.result as Record<string, unknown>).tools as Array<
      Record<string, unknown>
    >;
    expect(toolList.length).toBe(24);
    expect(toolList.every((t) => typeof t.name === "string")).toBe(true);

    const resources = await client.request("resources/list");
    expect((resources.result as Record<string, unknown>).resources).toEqual([]);

    const bogus = await client.request("bogus/method");
    expect(bogus.error?.code).toBe(-32601);
  });

  test("read tools return snapshot data + identity", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    const snap = toolResult(await callTool(client, "session_snapshot"));
    const snapshot = snap.snapshot as Record<string, unknown>;
    expect((snapshot.session as Record<string, unknown>).name).toBe(
      "mcp-native-session",
    );
    const identity = snap.identity as Record<string, unknown>;
    expect(identity.host).toBe("mac");

    const agents = toolResult(await callTool(client, "agent_list"));
    expect((agents.agents as unknown[]).length).toBe(1);

    const got = toolResult(
      await callTool(client, "agent_get", { target: "pane-1" }),
    );
    const agent = got.agent as Record<string, unknown>;
    expect(agent.pane_id).toBe("pane-1");
    expect(agent.state_change_seq).toBe(7);

    const missing = toolError(
      await callTool(client, "agent_get", { target: "ghost" }),
    );
    expect(missing.code).toBe("not_found");

    const stale = toolError(
      await callTool(client, "agent_get", {
        target: "pane-1",
        expect_state_seq: 8,
      }),
    );
    expect(stale.code).toBe("stale_generation");

    const fresh = toolResult(
      await callTool(client, "agent_get", {
        target: "pane-1",
        expect_state_seq: 7,
        expect_agent_session: "sess-1",
        expect_pane: "pane-1",
      }),
    );
    expect((fresh.agent as Record<string, unknown>).pane_id).toBe("pane-1");

    const read = toolResult(
      await callTool(client, "agent_read", { target: "pane-1" }),
    );
    expect(JSON.stringify(read)).toContain("fake scrollback");

    const workspaces = toolResult(await callTool(client, "workspace_list"));
    expect((workspaces.workspaces as unknown[]).length).toBe(2);
    const panes = toolResult(await callTool(client, "pane_list"));
    expect((panes.panes as unknown[]).length).toBe(3);

    const cap = toolResult(await callTool(client, "herdr_capability"));
    expect(cap.contract).toBe("herdr-plugins.mcp/v1");
    expect(cap.access_level).toBe("read-only");
  });

  test("sibling plugin tools dispatch to fixture CLIs", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    const search = toolResult(
      await callTool(client, "conversations_search", {
        query: "needle",
        pane: "pane-1",
        session_id: "sess-1",
        limit: 5,
      }),
    );
    expect(search.plugin).toBe("rebuildup.conversations");
    const searchDoc = search.result as Record<string, unknown>;
    expect(searchDoc.fixture).toBe("conversations");
    const argv = searchDoc.argv as string[];
    expect(argv).toContain("sess-1");

    const git = toolResult(
      await callTool(client, "git_status", { pane_id: "pane-1" }),
    );
    expect((git.result as Record<string, unknown>).fixture).toBe("git");

    const projects = toolResult(await callTool(client, "projects_list"));
    expect((projects.result as Record<string, unknown>).fixture).toBe(
      "projects",
    );

    const usage = toolResult(await callTool(client, "usage_report"));
    expect((usage.result as Record<string, unknown>).fixture).toBe("usage");
  });

  test("plugin CLI failure surfaces as an honest tool error", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
      HERDR_FIXTURE_FAIL: "git",
    });
    cleanups.push(() => client.close());
    const err = toolError(
      await callTool(client, "git_status", { pane_id: "pane-1" }),
    );
    expect(err.code).toBeTruthy();
    expect(err.message).toContain("git");
  });

  test("HERDR_MCP_ROOT_* override missing root fails honestly", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
      HERDR_MCP_ROOT_GIT: "/nonexistent/mcp-fixture-root",
    });
    cleanups.push(() => client.close());
    const err = toolError(
      await callTool(client, "git_status", { pane_id: "pane-1" }),
    );
    expect(err.code).toBeTruthy();
  });

  test("read-only access denies mutations; supervised dispatches", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();

    const ro = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => ro.close());
    const denied = toolError(
      await callTool(ro, "agent_prompt", { target: "pane-1", text: "hi" }),
    );
    expect(denied.code).toBe("capability_denied");
    const deniedWs = toolError(
      await callTool(ro, "workspace_create", { cwd: "/tmp/x" }),
    );
    expect(deniedWs.code).toBe("capability_denied");

    const sup = serveClient(
      ["--socket", fake.socketPath, "--access-level", "supervised"],
      { HERDR_PLUGIN_ROOT: plugroot },
    );
    cleanups.push(() => sup.close());
    const prompted = toolResult(
      await callTool(sup, "agent_prompt", { target: "pane-1", text: "hi" }),
    );
    expect(prompted.plugin).toBe("rebuildup.controls");
    expect((prompted.result as Record<string, unknown>).fixture).toBe(
      "controls",
    );

    const handoff = toolResult(
      await callTool(sup, "handoff_invoke", {
        operation: "execute",
        id: "ho-1",
      }),
    );
    expect((handoff.result as Record<string, unknown>).fixture).toBe(
      "handoff",
    );
  });

  test("malformed lines and unknown tools produce protocol errors", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    client.raw("this is not json");
    const notJson = await client.request("ping", undefined, "raw-2");
    expect(notJson.result).toEqual({});

    // Unknown tool names surface as a tool-level error result, not a
    // JSON-RPC error.
    const missing = toolError(await callTool(client, "no_such_tool"));
    expect(missing.code).toBe("invalid_params");

    const noArgs = await client.request("tools/call", {});
    expect(noArgs.error).toBeDefined();
  });

  test("unreachable socket surfaces session_unreachable-style errors", async () => {
    const { plugroot } = makePlugRoot();
    const missing = path.join(tempDir(), "missing", "herdr.sock");
    const client = serveClient(["--socket", missing], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());
    const err = toolError(await callTool(client, "session_snapshot"));
    expect(err.code).toBeTruthy();
  });

  test("explicit --socket conflicts with ambient HERDR_SOCKET_PATH", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const ambient = path.join(tempDir(), "ambient.sock");
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
      HERDR_SOCKET_PATH: ambient,
    });
    cleanups.push(() => client.close());
    const err = toolError(await callTool(client, "session_snapshot"));
    expect(err.message).toContain("conflicts with ambient HERDR_SOCKET_PATH");
  });
});

describe("rebuildup.mcp events hub", () => {
  test("subscribe/poll/wait/unsubscribe lifecycle", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    const sub = toolResult(await callTool(client, "events_subscribe", {}));
    expect(sub.status).toBe("live");
    const subId = sub.id as string;
    expect(subId).toMatch(/^sub-\d+-[0-9a-z]+$/);
    expect(sub.pane_count).toBe(3);
    expect(sub.upstream_subscriptions).toBe(3);
    const baseline = sub.baseline as Record<string, unknown>;
    expect(baseline.pane_count).toBe(3);
    expect(fake.subs.length).toBe(1);
    // Parameterized expansion: one upstream sub per pane.
    expect(fake.subs[0].subscriptions.length).toBe(3);

    const empty = toolResult(
      await callTool(client, "events_poll", { subscription_id: subId }),
    );
    expect(empty.events).toEqual([]);
    expect(empty.notices).toEqual([]);

    fake.push("pane.agent_status_changed", {
      pane_id: "pane-1",
      agent_status: "working",
      state_change_seq: 8,
    });
    // Push is async over the socket; give the pump a beat.
    await new Promise((r) => setTimeout(r, 150));

    const polled = toolResult(
      await callTool(client, "events_poll", { subscription_id: subId }),
    );
    const events = polled.events as Array<Record<string, unknown>>;
    expect(events.length).toBe(1);
    expect(events[0].event).toBe("pane.agent_status_changed");
    expect((events[0].data as Record<string, unknown>).pane_id).toBe("pane-1");

    fake.push("pane.created", { pane_id: "pane-9" });
    await new Promise((r) => setTimeout(r, 150));
    const waited = toolResult(
      await callTool(client, "events_wait", {
        subscription_id: subId,
        timeout_ms: 2000,
      }),
    );
    expect((waited.events as unknown[]).length).toBeGreaterThanOrEqual(1);

    const unsub = toolResult(
      await callTool(client, "events_unsubscribe", {
        subscription_id: subId,
      }),
    );
    expect(unsub.closed).toBe(true);

    const gone = toolError(
      await callTool(client, "events_poll", { subscription_id: subId }),
    );
    expect(gone.code).toBe("not_found");
  });

  test("subscribe validation errors", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    const badType = toolError(
      await callTool(client, "events_subscribe", { types: ["bogus.type"] }),
    );
    expect(badType.code).toBe("invalid_params");

    const badFilter = toolError(
      await callTool(client, "events_subscribe", {
        types: ["pane.agent_status_changed"],
        agent_status: "bogus",
      }),
    );
    expect(badFilter.code).toBe("invalid_params");

    const missingPane = toolError(
      await callTool(client, "events_subscribe", { pane_id: "ghost" }),
    );
    expect(missingPane.code).toBe("not_found");

    const outputNoMatch = toolError(
      await callTool(client, "events_subscribe", {
        types: ["pane.output_matched"],
      }),
    );
    expect(outputNoMatch.code).toBe("invalid_params");
  });

  test("stream drop emits gap + resync notices; events_lost is classified", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const client = serveClient(["--socket", fake.socketPath], {
      HERDR_PLUGIN_ROOT: plugroot,
    });
    cleanups.push(() => client.close());

    const sub = toolResult(await callTool(client, "events_subscribe", {}));
    const subId = sub.id as string;

    fake.dropAll();
    // Reconnect backoff base is 500ms; the resubscribe lands shortly after.
    await new Promise((r) => setTimeout(r, 1200));
    expect(fake.subs.length).toBeGreaterThanOrEqual(1);

    fake.sendSubscriptionError("events_lost", "upstream lost events");
    await new Promise((r) => setTimeout(r, 300));

    const waited = toolResult(
      await callTool(client, "events_wait", {
        subscription_id: subId,
        timeout_ms: 3000,
      }),
    );
    const notices = waited.notices as Array<Record<string, unknown>>;
    const kinds = notices.map((n) => `${n.notice}:${n.reason}`);
    expect(kinds).toContain("gap:stream_closed");
    expect(kinds).toContain("resync:reconnect");
    expect(kinds).toContain("gap:events_lost");
    const lost = notices.find((n) => n.reason === "events_lost");
    const detail = lost?.detail as Record<string, unknown> | undefined;
    expect((detail?.upstream as Record<string, unknown>)?.code).toBe(
      "events_lost",
    );
  });
});

describe("rebuildup.mcp tui", () => {
  test("non-TTY main prints the diagnostics summary", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const { plugroot } = makePlugRoot();
    const res = runCli(["tui", "main"], {
      HERDR_SOCKET_PATH: fake.socketPath,
      HERDR_PLUGIN_ROOT: plugroot,
    });
    expect(res.status).toBe(0);
    expect(res.stdout).toContain("herdr-plugins.mcp/v1");
    expect(res.stdout).toContain("rebuildup.mcp");
    expect(res.stdout).toContain("diagnostics only");
  });

  test("tui default and help behave like main/help", () => {
    const { plugroot } = makePlugRoot();
    const help = runCli(["tui", "help"], { HERDR_PLUGIN_ROOT: plugroot });
    expect(help.status).toBe(0);
    expect(help.stdout).toContain("mcp tui");
    const bogus = runCli(["tui", "bogus"], { HERDR_PLUGIN_ROOT: plugroot });
    expect(bogus.status).toBe(2);
    expect(bogus.stderr).toContain("unknown tui command");
  });

  test("tui open calls plugin.pane.open with pinned env", async () => {
    const fake = await fakeHerdr();
    cleanups.push(() => fake.close());
    const res = await runCliAsync(["tui", "open"], {
      HERDR_SOCKET_PATH: fake.socketPath,
      HERDR_TUI_WORKSPACE_ID: "ws-1",
      HERDR_TUI_TAB_ID: "tab-1",
      HERDR_TUI_PANE_ID: "pane-1",
      HERDR_TUI_CWD: "/fixture/cwd",
    });
    expect(res.status).toBe(0);
    const doc = JSON.parse(res.stdout) as Record<string, unknown>;
    expect(doc.ok).toBe(true);
    const open = fake.calls.find((c) => c.method === "plugin.pane.open");
    expect(open).toBeDefined();
    const params = open!.params as Record<string, unknown>;
    expect(params.plugin_id).toBe("rebuildup.mcp");
    expect(params.placement).toBe("tab");
    expect(params.workspace_id).toBe("ws-1");
    const env = params.env as Record<string, string>;
    expect(env.HERDR_TUI_WORKSPACE_ID).toBe("ws-1");
    expect(env.HERDR_TUI_PANE_ID).toBe("pane-1");
    expect(env.HERDR_TUI_CWD).toBe("/fixture/cwd");
  });

  test("tui open against unreachable socket emits an error envelope", () => {
    const missing = path.join(tempDir(), "missing", "herdr.sock");
    const res = runCli(["tui", "open"], { HERDR_SOCKET_PATH: missing });
    expect(res.status).toBe(1);
    const doc = JSON.parse(res.stderr) as Record<string, unknown>;
    expect(doc.ok).toBe(false);
    const error = doc.error as Record<string, unknown>;
    expect(typeof error.kind).toBe("string");
    expect(typeof error.message).toBe("string");
  });
});
