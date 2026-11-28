import { mkdtempSync } from "node:fs";
import net from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { herdrSocketEndpoint } from "./test-env";

/**
 * Fake herdr socket server for native-plugin contract tests (Issue #324).
 *
 * Newline-delimited JSON, one request per connection — the same wire
 * contract as `packages/herdr-client`. Agents/snapshot/errors are
 * configured per test; every request is recorded in `calls` so tests
 * can assert wire params (e.g. `strip_ansi`, `wait.until`).
 */

export interface FakeAgent {
  pane_id: string;
  workspace_id: string;
  tab_id: string;
  agent: string;
  agent_status: string;
  state_change_seq: number;
  agent_session: { source: string; agent: string; kind: string; value: string } | null;
  interactive_ready: boolean;
  launch_pending: boolean;
  [key: string]: unknown;
}

export interface RecordedCall {
  method: string;
  params: Record<string, unknown>;
}

export interface FakeHerdrState {
  agents: FakeAgent[];
  sessionName?: string;
  snapshotError?: { code: string; message: string };
  agentGetError?: { code: string; message: string };
  promptError?: { code: string; message: string };
  sendTextError?: { code: string; message: string };
  waitError?: { code: string; message: string };
  startError?: { code: string; message: string };
  paneOpenError?: { code: string; message: string };
  startedAgent?: FakeAgent;
}

export function fakeAgent(over: Partial<FakeAgent> = {}): FakeAgent {
  return {
    pane_id: "pane-1",
    workspace_id: "ws-1",
    tab_id: "tab-1",
    agent: "claude",
    agent_status: "idle",
    state_change_seq: 7,
    agent_session: { source: "test", agent: "claude", kind: "id", value: "sess-1" },
    interactive_ready: true,
    launch_pending: false,
    ...over,
  };
}

export interface FakeHerdr {
  socketPath: string;
  calls: RecordedCall[];
  setState(patch: Partial<FakeHerdrState>): void;
  close(): Promise<void>;
}

export async function startFakeHerdr(state: Partial<FakeHerdrState> = {}): Promise<FakeHerdr> {
  const dir = mkdtempSync(path.join(tmpdir(), "fake-herdr-"));
  const socketPath = path.join(dir, "fake-herdr.sock");
  const calls: RecordedCall[] = [];
  let current: FakeHerdrState = { agents: [fakeAgent()], ...state };

  const findAgent = (target: string): FakeAgent | undefined =>
    current.agents.find((a) => a.pane_id === target || a.agent === target);

  const handle = (
    method: string | undefined,
    params: Record<string, unknown>,
  ): { result?: unknown; error?: { code: string; message: string } } => {
    switch (method) {
      case "session.snapshot": {
        if (current.snapshotError) return { error: current.snapshotError };
        const agentsMap: Record<string, FakeAgent> = {};
        for (const a of current.agents) agentsMap[a.pane_id] = a;
        return {
          result: {
            snapshot: {
              session: { name: current.sessionName ?? "test-session" },
              panes: current.agents.map((a) => ({
                pane_id: a.pane_id,
                workspace_id: a.workspace_id,
                tab_id: a.tab_id,
              })),
              agents: agentsMap,
            },
          },
        };
      }
      case "agent.get": {
        if (current.agentGetError) return { error: current.agentGetError };
        const agent = findAgent(String(params.target ?? ""));
        if (!agent) {
          return {
            error: {
              code: "agent_not_found",
              message: `no agent for target: ${params.target}`,
            },
          };
        }
        return { result: { type: "agent_info", agent } };
      }
      case "agent.prompt": {
        if (current.promptError) return { error: current.promptError };
        const agent = findAgent(String(params.target ?? ""));
        if (agent?.agent_status === "blocked") {
          return { error: { code: "agent_blocked", message: "agent is blocked" } };
        }
        return {
          result: { type: "agent_prompted", target: params.target, accepted: true },
        };
      }
      case "pane.send_text": {
        if (current.sendTextError) return { error: current.sendTextError };
        return {
          result: { type: "text_sent", pane_id: params.pane_id, accepted: true },
        };
      }
      case "agent.wait": {
        if (current.waitError) return { error: current.waitError };
        return { result: { type: "agent_waited", agent_status: "idle" } };
      }
      case "agent.send_keys":
        return { result: { type: "agent_keys_sent" } };
      case "agent.read":
        return {
          result: {
            type: "agent_read",
            read: {
              pane_id: params.target,
              source: params.source,
              format: params.format ?? "text",
              text: "fake scrollback",
              truncated: false,
            },
          },
        };
      case "agent.rename":
        return { result: { type: "agent_renamed", name: params.name ?? null } };
      case "agent.start": {
        if (current.startError) return { error: current.startError };
        return {
          result: {
            type: "agent_started",
            agent: current.startedAgent ?? fakeAgent({ pane_id: "pane-9", agent: "codex" }),
            argv: params.args ?? [],
          },
        };
      }
      case "workspace.create": {
        return {
          result: {
            workspace: { workspace_id: "ws-new-1" },
            tab: { tab_id: "tab-new-1", workspace_id: "ws-new-1" },
            root_pane: { pane_id: "pane-new-1", workspace_id: "ws-new-1" },
          },
        };
      }
      case "tab.create": {
        const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
        return {
          result: {
            tab: { tab_id: "tab-new-2", workspace_id: ws },
            root_pane: { pane_id: "pane-new-2", workspace_id: ws },
          },
        };
      }
      case "pane.split": {
        const ws = typeof params.workspace_id === "string" ? params.workspace_id : "ws-1";
        return {
          result: {
            pane: { pane_id: "pane-new-3", workspace_id: ws },
          },
        };
      }
      case "plugin.pane.open": {
        if (current.paneOpenError) return { error: current.paneOpenError };
        return {
          result: {
            type: "pane_opened",
            pane: { pane_id: "pane-tui-1", plugin_id: params.plugin_id },
          },
        };
      }
      default:
        return { error: { code: "method_not_found", message: `unknown method: ${method}` } };
    }
  };

  const server = net.createServer((conn) => {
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
        calls.push({ method: message.method ?? "", params });
        const { result, error } = handle(message.method, params);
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

  return {
    socketPath,
    calls,
    setState(patch) {
      current = { ...current, ...patch };
    },
    close: () => new Promise((resolveClose) => server.close(() => resolveClose())),
  };
}
